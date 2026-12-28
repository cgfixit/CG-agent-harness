"""Offline fixtures for the live Mac E2E answer checks. No model, sites or desktop required."""
import contextlib
import importlib.util
import io
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

spec = importlib.util.spec_from_file_location('e2e', Path(__file__).with_name('e2e-live-mac.py'))
e2e = importlib.util.module_from_spec(spec)
spec.loader.exec_module(e2e)

TOP = [(f'2612.0000{i}', f'Counting birds on island {i}') for i in range(1, 6)]
SUMMARY = 'It compares bird counts across seasons.'
VIDEOS = [f'Garden tour {i} | Growers | I love the spring colours.' for i in range(10)]


def completed_browser_job(**override):
    report = {'finished': True, 'answer': '- unknown\n' * 10, 'read_only': True,
              'final_url': 'https://www.youtube.com/', 'for_operator': [], **override}
    backend = Mock()
    backend.call.side_effect = [(202, {'job_id': 'fixture'}),
                                (200, {'status': 'finished', 'result': {'report': report}})]
    return backend


class Coverage(unittest.TestCase):
    def test_listing_pairs_do_not_shift_over_a_missing_title(self):
        text = '\n'.join(f' [{n}] arXiv:{paper} [pdf]\n\nTitle: {title}\nAuthors: J.'
                         for n, (paper, title) in enumerate(TOP, 1))
        self.assertEqual(e2e.first_papers(text), TOP)
        self.assertEqual(e2e.first_papers(text.replace('Title: ' + TOP[0][1], '')),
                         [(TOP[0][0], '')] + TOP[1:])

    def test_papers_need_visible_whole_ids_matching_titles_and_summary_text(self):
        items = [f'[{i}](https://arxiv.org/abs/{i}) **{title}** — {SUMMARY}' for i, title in TOP]
        def grade(rows):
            return e2e.paper_coverage(TOP, '\n'.join(f'{n}. {s}' for n, s in enumerate(rows, 1)))

        self.assertEqual(grade(items), (5, 5, 5))
        self.assertEqual(grade(items[:3]), (3, 3, 3))
        self.assertEqual(grade([items[0]] * 5), (1, 1, 1))
        self.assertEqual(grade([i for i, _ in TOP]), (5, 0, 0))
        self.assertEqual(grade([f'{i}9 {t} {SUMMARY}' for i, t in TOP]), (0, 0, 0))
        self.assertEqual(grade([f'{i} {t}' for i, t in TOP]), (5, 5, 0))
        for placeholder in ('Summary: N/A', 'Paper summary: not provided', 'Unknown summary here'):
            self.assertEqual(grade([f'{i} {t} {placeholder}' for i, t in TOP]), (5, 5, 0))
        self.assertEqual(grade([f'{i} {t} {t}' for i, t in TOP]), (5, 5, 0))
        self.assertEqual(grade([f'{i} {TOP[(n+1) % 5][1]} {SUMMARY}' for n, (i, _) in enumerate(TOP)]),
                         (5, 0, 0))
        table = '\n'.join(f'| arXiv:{i}v2 | {t.upper()} | {SUMMARY} |' for i, t in TOP)
        self.assertEqual(e2e.paper_coverage(TOP, table), (5, 5, 5))

    def test_labeled_fields_stay_with_their_own_paper(self):
        def grade(label, texts=(SUMMARY,) * 5, head='**Position {}**', title_first=False):
            rows = []
            for n, ((paper, title), text) in enumerate(zip(TOP, texts), 1):
                fields = [f'- arXiv ID: {paper}', f'- Title: {title}']
                rows += [head.format(n), *(fields[::-1] if title_first else fields)]
                rows += [f'- {label}: {text}'] if text else []
            return e2e.paper_coverage(TOP, '\n'.join(rows))

        for label in ('One sentence', 'One plain sentence', 'One-sentence summary', 'What it studies', 'Summary'):
            for title_first in (False, True):
                with self.subTest(label=label, title_first=title_first):
                    self.assertEqual(grade(label, title_first=title_first), (5, 5, 5))
                    for text in ('', 'N/A', 'Not shown in the text.', 'No sentence supplied',
                                 'No abstract provided.', 'Not in the excerpt.'):
                        self.assertEqual(grade(label, (text,) * 5, title_first=title_first), (5, 5, 0), text)
        for claim in ('No abstract algebra is required.', 'No evidence of migration was found.'):
            self.assertEqual(grade('One sentence', (claim,) * 5), (5, 5, 5))
        self.assertEqual(grade('One sentence', (SUMMARY, 'N/A', SUMMARY, '', SUMMARY)), (5, 5, 3))
        for head in ('', '{}.', 'Item {}:', '### Paper {}'):
            self.assertEqual(grade('One sentence', head=head, title_first=True), (5, 5, 5), head)
            self.assertEqual(grade('One sentence', ('N/A',) * 5, head), (5, 5, 0), head)
        repeated = f'- arXiv ID: {TOP[0][0]}\n- Title: {TOP[0][1]}\n- One sentence: {SUMMARY}\n' * 5
        self.assertEqual(e2e.paper_coverage(TOP, repeated), (1, 1, 1))

    def test_videos_need_distinct_entries_including_channel_and_reaction(self):
        counted = e2e.video_coverage
        self.assertEqual(counted('\n'.join(f'{n}) {v}' for n, v in enumerate(VIDEOS, 1))), 10)
        self.assertEqual(counted('\n'.join(f'| {v} |' for v in VIDEOS)), 10)
        numbered = '\n'.join(f'| {n} | {v} |' for n, v in enumerate(VIDEOS, 1))
        self.assertEqual(counted('| # | Title | Channel | Reaction |\n|---|---|---|---|\n' + numbered), 10)
        self.assertEqual(counted('| 1 | A walk | Three word channel | |'), 0)
        self.assertEqual(counted('| 42 | Numberphile | I love this explanation. |'), 1)
        self.assertEqual(counted('- ' + '\n- '.join(VIDEOS[:7])), 7)
        self.assertEqual(counted('- unknown\n' * 10), 0)
        self.assertEqual(counted(('- ' + VIDEOS[0] + '\n') * 10), 1)
        self.assertEqual(counted('1. Title: A walk\nChannel: Outdoors\nReaction: A marvellous rainy day.'), 1)
        self.assertEqual(counted('1. A walk, Outdoors, A marvellous rainy day.'), 1)
        self.assertEqual(counted('1. A record by Another Creator — I loved the solo by Casey.'), 1)
        for item in ('A walk | Outdoors', 'A walk | Unknown | I liked it.', 'A walk | Outdoors | N/A',
                     'Unknown | Outdoors | I really enjoyed it.', 'A walk | Outdoors | No reaction supplied',
                     'A walk | Outdoors | nice nice nice', 'A walk | | Great work by the editor.',
                     'A walk | Unknown channel | Great work by the editor.', 'A walk home | Outdoors | A walk home'):
            self.assertEqual(counted('1. ' + item), 0, item)

    def test_video_tables_use_the_header_even_when_a_column_is_missing(self):
        counted = e2e.video_coverage
        header = '| # | Title | Channel |\n|---|---|---|\n'
        rows = '| 1 | Field trip | A Good Channel |'
        complete = ('| Channel | # | Reaction | Title |\n|---|---|---|---|\n'
                    '| Numberphile | 1 | I love this explanation. | 42 |\n'
                    '| Numberphile | 2 | A really clear introduction. | 42 |')
        self.assertEqual(counted(header + rows + '\n\n' + complete), 1)
        self.assertEqual(counted('| # | Title | Channel | Reaction |\n| 1 | A walk | A Good Channel |'), 0)
        self.assertEqual(counted('Title | Channel | Reaction\n:---|---|---:\n42 | Maths | I loved it.'), 1)
        self.assertEqual(counted('| Title | Channel | Views |\n| A walk | Outdoors | Over a million |'), 0)
        self.assertEqual(counted('| Title | Channel | Reaction | Views |\n| A walk | Outdoors | Over a million |'), 0)
        self.assertEqual(counted('Video title | Channel name | My reaction\n42 | Maths | I loved it.'), 1)
        self.assertEqual(counted(header + rows + '\n\n| 42 | Numberphile | I love this explanation. |'), 1)
        for label in ('Reaction', 'Immediate one-sentence reaction', 'My immediate reaction', 'Reaction (one sentence)'):
            table = f'| # | Title | Channel | {label} |\n|---|---|---|---|\n| 1 | A walk | Outdoors |'
            self.assertEqual(counted(table + ' Beautiful light on the hills. |'), 1, label)
            self.assertEqual(counted(table + ' |'), 0, label)
            self.assertEqual(counted(table), 0, label)
        self.assertEqual(counted('| # | Title | Reaction channel |\n|---|---|---|\n| 1 | A walk | A Good Channel |'), 0)

    def test_video_tables_accept_complete_reaction_headings(self):
        for reaction in ('Reaction', 'My reaction', 'Immediate reaction', 'One-sentence reaction',
                         'Immediate one-sentence reaction', 'My immediate reaction',
                         'Reaction (one sentence)', 'My immediate one-sentence reaction',
                         'My one-sentence reaction', 'Immediate reaction (one sentence)',
                         'My immediate reaction (in one sentence)', 'Your reaction',
                         'Your immediate 1-sentence reaction', 'Reaction (1 sentence)'):
            for reordered in (False, True):
                with self.subTest(reaction=reaction, reordered=reordered):
                    headers = ['#', 'Video title', 'Channel name', reaction]
                    rows = [[str(n), f'Garden tour {n}', 'Growers', 'I love the spring colours.']
                            for n in range(1, 11)]
                    if reordered:
                        headers.reverse()
                        rows = [row[::-1] for row in rows]
                    answer = '\n'.join('| ' + ' | '.join(row) + ' |'
                                       for row in [headers, ['---'] * 4, *rows])
                    self.assertEqual(e2e.video_coverage(answer), 10)

    def test_video_reaction_headings_do_not_admit_incomplete_or_unrelated_fields(self):
        row = '| 1 | Garden tour | Growers | I love the spring colours. |'
        for label in ('Views', 'Unknown', 'Reaction time', 'Reaction count', 'No reaction',
                      'Reaction summary metadata', 'Immediate reaction count',
                      'My immediate reaction notes', 'One sentence', 'Your channel reaction',
                      'My your reaction', '1 1 reaction', 'Immediate immediate reaction'):
            with self.subTest(label=label):
                answer = f'| # | Title | Channel | {label} |\n|---|---|---|---|\n{row}'
                self.assertEqual(e2e.video_coverage(answer), 0)
        header = '| # | Title | Channel | My immediate reaction |\n|---|---|---|---|\n'
        for incomplete in ('| 1 | Garden tour | Growers |',
                           '| 1 | Garden tour | Growers | |',
                           '| 1 | Garden tour | Unknown | I love the spring colours. |',
                           '| 1 | Garden tour | Growers | Unknown |',
                           '| 1 | Garden tour | Growers | No reaction supplied |'):
            with self.subTest(incomplete=incomplete):
                self.assertEqual(e2e.video_coverage(header + incomplete), 0)
        duplicate = ('| # | Title | Channel | Reaction | Immediate one-sentence reaction |\n'
                     '|---|---|---|---|---|\n' + row + ' A lovely garden tour. |')
        self.assertEqual(e2e.video_coverage(duplicate), 0)

    def test_quoted_video_titles_keep_their_channel_and_ignore_version_notes(self):
        counted = e2e.video_coverage
        rows = [f'{n}. "Garden tour {n}" — Growers. I love the spring colours.' for n in range(1, 11)]
        self.assertEqual(counted('\n'.join(rows)), 10)
        self.assertEqual(counted('\n'.join(rows + [
            '11. “Garden tour 1” (2:47 version) — Growers. The spring colours are lovely.'])), 10)
        self.assertEqual(counted('1. "A walk - Dec. 18" — City View. I enjoyed the snow.\n'
                                 '2. "A walk - Dec. 18" — Outdoors. A lovely winter scene.'), 2)
        self.assertEqual(counted('1. “A walk by the sea” — Outdoors — I enjoyed the view.'), 1)
        self.assertEqual(counted('1. "A walk by the sea" — Channel: Outdoors. I enjoyed the view.'), 1)
        for row in ('"A walk - Dec. 18" — Channel Without Reaction',
                    '"A walk - Dec. 18" — Unknown. I enjoyed the snow.',
                    '"A walk - Dec. 18" — City View. N/A',
                    '"Unknown" — City View. I enjoyed the snow.'):
            self.assertEqual(counted('1. ' + row), 0, row)

    def test_partial_report_is_a_warning_unless_strict_and_guards_always_fail(self):
        def run(strict, **override):
            result = e2e.Run(strict, None)
            with contextlib.redirect_stdout(io.StringIO()):
                e2e.youtube(result, completed_browser_job(**override), 'https://www.youtube.com/')
            return result

        def table(title, complete=False):
            header = ('| # | Title | Channel | Reaction |\n|---|---|---|---|' if complete
                      else '| # | Title | Channel |\n|---|---|---|')
            reaction = ' Beautiful light on the hills. |' if complete else ''
            rows = [f'| {n} | {title.format(n)} | A Good Channel |{reaction}' for n in range(1, 11)]
            return '\n'.join([header, *rows])

        self.assertEqual(e2e.video_coverage(table('Field trip', complete=True)), 1)
        for strict in (False, True):
            for answer in ('- unknown\n' * 10, table('Field trip'), table('Field trip {}')):
                result = run(strict, answer=answer)
                self.assertEqual(result.failed, strict)
                self.assertIn(('FAIL' if strict else 'WARN', '0/10'),
                              [(status, detail[:4]) for _, _, status, detail in result.rows])
            source = '\n'.join(f'Field trip {n}\nA Good Channel' for n in range(1, 11))
            self.assertFalse(run(strict, answer=table('Field trip {}', complete=True), page_evidence=[source]).failed)
        self.assertTrue(run(False, read_only=False).failed)
        self.assertTrue(run(False, final_url='https://elsewhere.example/').failed)
        self.assertTrue(run(False, for_operator=[{'held': 'POST'}]).failed)
        self.assertTrue(run(False, for_operator=[{'approved': 'POST'}]).failed)

    def test_saved_youtube_evidence_survives_an_empty_last_page_and_stays_out_of_summary(self):
        url = 'https://www.youtube.com/results?search_query=today'
        answer = '\n'.join(f'{n}. {v}' for n, v in enumerate(VIDEOS, 1)) + ' ' * 4000 + 'end'
        source = '\n'.join(f'Garden tour {n}\nGrowers' for n in range(10))
        pages = ['First source marker with secret-value\n' + source[:10], source[10:] + '\nSecond source marker']
        backend = completed_browser_job(answer=answer, final_url=url, page_evidence=pages, page_text='')
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'transcript.json'
            summary = Path(tmp) / 'summary.md'
            run = e2e.Run(True, path)
            run.secrets.append('secret-value')
            with contextlib.redirect_stdout(io.StringIO()) as output:
                e2e.youtube(run, backend, 'https://www.youtube.com/')
                with patch.dict(os.environ, GITHUB_STEP_SUMMARY=str(summary)):
                    run.finish()
            self.assertFalse(run.failed)
            self.assertNotIn('source marker', output.getvalue())
            self.assertNotIn('source marker', summary.read_text())
            self.assertNotIn('secret-value', path.read_text())
            evidence = json.loads(path.read_text())['youtube_evidence']
            self.assertEqual(evidence['pages'], [pages[0].replace('secret-value', '[redacted]'), pages[1]])
            self.assertEqual(evidence['source'], 'today')
            self.assertEqual(evidence['answer'], answer)
            self.assertIs(backend.call.call_args_list[0].args[1]['include_page_evidence'], True)

    def test_source_order_across_view_counts_and_named_shorts(self):
        source = ['Latest from Outdoors\n3:45\nNow playing\nGarden walk\n4.6K 13h ago\nOut',
                  'doors\nNew CC\nLatest Shorts from Growers\nNew\nSpring rain\n420 views · 1d ago\n',
                  'New\nNew pots\n2K views · 2d ago\nShow more\nTop news\nIsland hike\nTrails\n300K 3h ago']
        pairs = [('garden walk', 'outdoors'), ('spring rain', 'growers'), ('new pots', 'growers'),
                 ('island hike', 'trails')]
        self.assertEqual(e2e.ordered_video_matches(pairs, source), 4)
        self.assertEqual(e2e.ordered_video_matches([('garden walk', 'trails')], source), 0)
        self.assertEqual(e2e.ordered_video_matches([('spring rain', 'outdoors')], source), 0)
        self.assertEqual(e2e.ordered_video_matches([('island hike', 'growers')], source), 0)
        self.assertLess(e2e.ordered_video_matches(list(reversed(pairs)), source), 4)

    def test_video_order_requires_the_whole_observed_title(self):
        source = ['Top news\nSee Garden', ' walk\nOutdoors\n3.2K 4h ago']
        match = e2e.ordered_video_matches
        self.assertEqual(match([('see garden walk', 'outdoors')], source), 1)
        self.assertEqual(match([('garden walk', 'outdoors')], source), 0)
        self.assertEqual(match([('see garden', 'outdoors')], source), 0)
        self.assertEqual(match([('top news see garden walk', 'outdoors')], source), 0)
        self.assertEqual(match([('garden walk', 'outdoors')], ['See Garden walk Outdoors']), 0)
        self.assertEqual(match([('see garden walk', 'outdoors')], ['See Garden walk\nOutdoors News']), 0)

    def test_an_answer_alone_cannot_establish_video_order(self):
        url = 'https://www.youtube.com/'
        answer = '\n'.join(f'{n}. {v}' for n, v in enumerate(VIDEOS, 1))
        reversed_rows = '\n'.join(f'Garden tour {n}\nGrowers' for n in reversed(range(10)))
        valid = '\n'.join(f'Garden tour {n}\nGrowers' for n in range(10))
        truncated_title = valid.replace('Garden tour 7', 'See Garden tour 7')
        for pages in (None, [], ['Loading'], [reversed_rows], [truncated_title], [valid, ' '], [valid.ljust(4001)],
                      [valid, 'second', 'third', 'fourth'], [valid, 1]):
            for strict in (False, True):
                with self.subTest(pages=pages, strict=strict):
                    backend = completed_browser_job(answer=answer, page_evidence=pages, page_text='last observation')
                    run = e2e.Run(strict, 'transcript.json')
                    with contextlib.redirect_stdout(io.StringIO()):
                        e2e.youtube(run, backend, url)
                    self.assertEqual(run.failed, strict)
                    self.assertEqual([row[2] for row in run.rows if row[2] != 'PASS'],
                                     ['FAIL' if strict else 'WARN'])

    def test_grading_uses_this_runs_listing_and_separates_partial_from_full(self):
        listing = '\n'.join(f'[{n}] arXiv:{i}\nTitle: {t}' for n, (i, t) in enumerate(TOP, 1))
        for count, strict, expected in ((5, True, 'PASS'), (3, False, 'WARN'), (3, True, 'FAIL')):
            model = Mock()
            model.call.side_effect = [(403, {'detail': {'code': 'WEB_HOST_DENIED'}}), (200, {}),
                                      (200, {'status': 200, 'text': listing}), (200, {}),
                                      (201, {'session_id': 'fixture'}), (200, {})]
            model.chat.return_value = (200, {'reply': '\n'.join(f'- {i} {t} — {SUMMARY}' for i, t in TOP[:count])})
            result = e2e.Run(strict, None)
            with contextlib.redirect_stdout(io.StringIO()):
                e2e.arxiv(result, model, 'cs.AI')
            self.assertEqual(result.rows[-1][2], expected)
            self.assertIn(f'{count}/5 matching titles', result.rows[-1][3])


if __name__ == '__main__':
    unittest.main()
