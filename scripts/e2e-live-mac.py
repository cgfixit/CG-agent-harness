#!/usr/bin/env python3
"""Live end-to-end run of an installed app on the operator's Mac.

The fixture suite (test-desktop-backend.py) proves the contracts with stand-in
models. This drives the same private control protocol the app's window uses,
against the Mac's real Ollama, real Chrome and the public web:

  1. first launch of a fresh, disposable home: HTTPS-only, one-time setup code,
     forced password replacement, the code refused afterwards, sign-in survives
     a restart;
  2. model selection and auto_tune: the tuned window matches Ollama's /api/ps;
  3. a pinned memory note is saved, survives a restart and is recalled by the
     model on a prompt that needs it (a random codeword it cannot guess);
  4. structured memory: a chat turn proposes a fact, applied with confirm+reason;
  5. arXiv: today's newest papers in one category, read through the harness's
     allowlisted fetch (ground truth), then by the model with its web tool;
  6. /browse: the model reacts to ten YouTube videos in Chrome. Compare the
     answer with youtube_evidence.pages in --out to check first-ten rank.

The operator's own home (~/.CGagentHarness) is never read or written; every
credential here is generated for this run and never printed. Cloud keys are
stripped from the backend's environment, so nothing leaves the Mac except the
public reads in steps 5 and 6.

Contract checks fail the run. Checks that grade what a model chose to say are
WARN unless --strict. Progress streams to stdout (GitHub shows it live); a
Markdown summary goes to $GITHUB_STEP_SUMMARY and a JSON transcript to --out.

Exit: 0 passed (WARNs allowed), 1 a check failed, 3 the Mac is not ready.
"""
import argparse
import importlib.util
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import NamedTuple

HERE = Path(__file__).resolve().parent
OLLAMA = 'http://127.0.0.1:11434'
CHROME = Path('/Applications/Google Chrome.app')
STAGES = {'structured', 'arxiv', 'browse'}
ARXIV_ID = re.compile(r'(?<![\w.])(\d{4}\.\d{4,5})(?:v\d+)?(?!\w|\.\d)')
SUMMARY_LABEL = (r'(?:(?:one[- ])?(?:plain[- ])?sentence(?: (?:summary|description))?'
                 r'|(?:paper )?summary|description|what it studies)')
LISTING_ENTRY = re.compile(r'(?m)^[ \t]*\[\d+\][ \t]+arXiv:(\d{4}\.\d{4,5})\b')
DIRECT = urllib.request.build_opener(urllib.request.ProxyHandler({}))


class NotReady(Exception):
    """The Mac cannot run this: exit 3, not a product failure."""


class Run:
    def __init__(self, strict, out):
        self.strict = strict
        self.out = out
        self.rows = []      # (stage, check, status, detail)
        self.notes = {}     # stage -> Markdown shown in the summary
        self.youtube_evidence = None
        self.secrets = []   # values never printed
        self.started = time.monotonic()
        self.stage = ''
        self.failed = False

    def redact(self, text):
        text = str(text)
        for value in self.secrets:
            if value:
                text = text.replace(value, '[redacted]')
        return text

    def log(self, message):
        elapsed = time.monotonic() - self.started
        print(f'[{elapsed:7.1f}s] {self.redact(message)}', flush=True)

    def begin(self, stage):
        if self.stage:
            print('::endgroup::', flush=True)
        self.stage = stage
        print(f'::group::{stage}', flush=True)
        self.log(f'== {stage}')

    def check(self, name, ok, detail='', soft=False):
        """Record a check. A soft one is WARN unless --strict."""
        detail = self.redact(detail)[:600]
        if ok and len(detail) > 120:
            detail = ''  # a pass needs no payload in the summary
        if ok:
            status = 'PASS'
        elif soft and not self.strict:
            status = 'WARN'
            print(f'::warning title={self.stage}::{name}: {detail}', flush=True)
        else:
            status = 'FAIL'
            self.failed = True
            print(f'::error title={self.stage}::{name}: {detail}', flush=True)
        self.rows.append((self.stage, name, status, detail))
        self.log(f'{status} {name}' + (f' -- {detail}' if detail and not ok else ''))
        return ok

    def require(self, name, ok, detail=''):
        """A failed hard check ends the run: later stages depend on it."""
        if not self.check(name, ok, detail):
            raise SystemExit(1)

    def finish(self):
        if self.stage:
            print('::endgroup::', flush=True)
        counts = {s: sum(1 for row in self.rows if row[2] == s) for s in ('PASS', 'WARN', 'FAIL')}
        lines = ['## Live Mac E2E', '',
                 (f"{counts['PASS']} passed, {counts['WARN']} warned, {counts['FAIL']} failed "
                  f'in {time.monotonic() - self.started:.0f}s.'), '',
                 '| Stage | Check | Result | Detail |', '|---|---|---|---|']
        for stage, name, status, detail in self.rows:
            cell = detail.replace('|', '\\|').replace('\n', ' ')[:200]
            lines.append(f'| {stage} | {name} | {status} | {cell} |')
        for stage, body in self.notes.items():
            lines += ['', f'### {stage}', '', self.redact(body)]
        summary = self.redact('\n'.join(lines) + '\n')
        target = os.environ.get('GITHUB_STEP_SUMMARY')
        if target:
            with open(target, 'a', encoding='utf-8') as handle:
                handle.write(summary)
        if self.out:
            transcript = {'rows': self.rows, 'notes': self.notes}
            if self.youtube_evidence is not None:
                transcript['youtube_evidence'] = self.youtube_evidence
            Path(self.out).write_text(self.redact(json.dumps(transcript, indent=2)), encoding='utf-8')
        print(summary, flush=True)


def load_fixture_module(binary):
    """test-desktop-backend.py's Sidecar speaks the desktop control protocol."""
    os.environ['CGAH_TEST_BINARY'] = str(binary)
    spec = importlib.util.spec_from_file_location('desktop_backend', HERE / 'test-desktop-backend.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def ollama(path, body=None, timeout=10):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(OLLAMA + path, data=data,
        headers={'Content-Type': 'application/json'} if data else {})
    with DIRECT.open(request, timeout=timeout) as response:
        return json.loads(response.read() or b'null')


def preflight(run, model, browse):
    run.begin('Preflight: this Mac is ready')
    try:
        version = ollama('/api/version')
    except (urllib.error.URLError, OSError) as error:
        raise NotReady(f'Ollama is not answering on {OLLAMA}: {error}. Start Ollama on the Mac.') from None
    run.log(f'Ollama {version.get("version")}')
    names = {m.get('name') for m in ollama('/api/tags').get('models', [])}
    if model not in names and f'{model}:latest' not in names:
        raise NotReady(f'model {model} is not installed in Ollama (installed: {sorted(names)})')
    if browse and not CHROME.is_dir():
        raise NotReady(f'{CHROME} is missing; /browse drives the installed Chrome')
    if browse and (shutil.which('node') is None or shutil.which('npm') is None):
        raise NotReady('node and npm are required for the browser sidecar')
    run.check('Ollama and the model are present' + (', with Chrome and node' if browse else ''), True)


class Backend:
    """One launch of the installed app's backend over the desktop protocol,
    with its stderr streamed into the job log (an undrained pipe would stall
    a long run)."""

    def __init__(self, run, module, home, log_path):
        self.run = run
        self.child = module.Sidecar(home)
        self.headers = None
        self.log_file = open(log_path, 'a', encoding='utf-8')
        self.reader = threading.Thread(target=self._drain, daemon=True)
        self.reader.start()

    def _drain(self):
        try:
            for raw in iter(self.child.process.stderr.readline, b''):
                line = self.run.redact(raw.decode('utf-8', 'replace').rstrip())
                self.log_file.write(line + '\n')
                self.log_file.flush()
                print(f'    [app] {line}', flush=True)
        except (ValueError, OSError):
            pass

    @property
    def hello(self):
        return self.child.hello

    def csrf_headers(self):
        status, html, _ = self.child.request('/')
        if status != 200:
            self.run.require('console page served', False, status)
        csrf = re.search(rb'<meta name="csrf-token" content="([^"]+)"', html).group(1).decode()
        return {'X-CyClaw-CSRF': csrf, 'Origin': self.child.base}

    def login(self, password):
        headers = self.csrf_headers()
        status, body, response_headers = self.child.request(
            '/api/auth/login', headers, {'username': 'admin', 'password': password})
        if status != 200:
            return status, None, None
        headers['Cookie'] = response_headers['Set-Cookie'].split(';')[0]
        self.headers = headers
        return status, json.loads(body), headers

    def call(self, path, body=None, expected=200, timeout=30, headers=None):
        status, payload, _ = self.child.request(path, headers or self.headers, body, timeout=timeout)
        try:
            data = json.loads(payload) if payload else {}
        except ValueError:
            data = {'raw': payload[:200].decode('utf-8', 'replace')}
        if expected is not None and status != expected:
            self.run.require(f'{path} answers {expected}', False, f'{status} {data}')
        return status, data

    def chat(self, message, session_id=None, timeout=1800):
        """A chat turn, waiting out CHAT_BUSY while a tune holds the model."""
        body = {'message': message}
        if session_id:
            body['session_id'] = session_id
        deadline = time.monotonic() + timeout
        while True:
            status, data = self.call('/api/chat', body, expected=None, timeout=timeout)
            busy = status == 409 and (data.get('detail') or {}).get('code') == 'CHAT_BUSY'
            if not busy or time.monotonic() > deadline:
                return status, data
            self.run.log('model busy (tuning or another turn); retrying in 5s')
            time.sleep(5)

    def close(self):
        try:
            self.child.close()
        finally:
            self.reader.join(timeout=5)
            self.log_file.close()


class HomeLogTail:
    """The desktop backend writes no stderr log: what it records goes to the
    home's content-free logs (audit.jsonl, spend.jsonl). Stream new lines
    into the job log while the run lasts, and keep a copy for the artifact."""

    def __init__(self, run, home, log_dir):
        self.run, self.home, self.log_dir = run, home, Path(log_dir)
        self.offsets = {}
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self._loop, daemon=True)
        self.thread.start()

    def _poll(self):
        for path in sorted((self.home / 'logs').glob('*.jsonl')):
            offset = self.offsets.get(path.name, 0)
            try:
                with open(path, 'rb') as handle:
                    handle.seek(offset)
                    chunk = handle.read()
            except OSError:
                continue
            complete = chunk[:chunk.rfind(b'\n') + 1]
            self.offsets[path.name] = offset + len(complete)
            for raw in complete.splitlines():
                line = self.run.redact(raw.decode('utf-8', 'replace'))
                print(f'    [{path.stem}] {line[:400]}', flush=True)
                with open(self.log_dir / path.name, 'a', encoding='utf-8') as copy:
                    copy.write(line + '\n')

    def _loop(self):
        while not self.stop.wait(1):
            self._poll()

    def close(self):
        self.stop.set()
        self.thread.join(timeout=5)
        self._poll()


def first_launch(run, module, home, log_path):
    run.begin('First launch: setup code and password replacement')
    backend = Backend(run, module, home, log_path)
    try:
        return _first_launch(run, backend, home)
    finally:
        backend.close()


def _first_launch(run, backend, home):
    hello = backend.hello
    run.check('backend serves HTTPS with a pinned certificate', hello.get('scheme') == 'https', hello.get('scheme'))
    run.check('fresh home has no API key configured', hello.get('key_configured') is False,
              hello.get('key_configured'))
    code_file = home / 'setup-code'
    run.require('a one-time setup code was written', code_file.is_file())
    code = code_file.read_text().strip()
    run.secrets.append(code)
    run.check('setup code file is owner-only', (code_file.stat().st_mode & 0o077) == 0, oct(code_file.stat().st_mode))
    anon = backend.csrf_headers()
    status, _ = backend.call('/api/keys', expected=None, headers=anon)
    run.check('an anonymous request is refused', status == 401, status)
    status, _, _ = backend.login('admin')
    run.check('no shipped admin/admin password', status != 200, status)
    status, account, headers = backend.login(code)
    run.require('sign-in with the setup code', status == 200, status)
    run.check('first sign-in must replace the password', account.get('must_change_password') is True, account)
    status, _ = backend.call('/api/keys', expected=None)
    run.check('admin routes refused until the password is replaced', status != 200, status)
    password = secrets.token_urlsafe(24)
    run.secrets.append(password)
    status, payload, _ = backend.child.request(
        '/api/auth/password', headers, {'current_password': code, 'password': password})
    run.require('password replaced', status == 200, f'{status} {payload[:200]!r}')
    run.check('setup code removed once used', not code_file.exists())
    status, _, _ = backend.login(code)
    run.check('the used setup code no longer signs in', status != 200, status)
    return password


def relaunch(run, module, home, log_path, password, why):
    run.log(f'restarting the backend: {why}')
    backend = Backend(run, module, home, log_path)
    status, _, _ = backend.login(password)
    run.require(f'sign-in with the new password after restart ({why})', status == 200, status)
    return backend


def configure_home(home, module, model):
    """What the operator would set in config.yaml; the app seeded it on launch."""
    config = home / 'config.yaml'
    text = config.read_text()
    for dotted, value in (
        ('models.local_llm.model', json.dumps(model)),
        ('browser.max_turns', '24'),
        ('browser.timeout_sec', '900'),
        ('structured_memory.suggestion_idle_ms', '10'),
        ('structured_memory.suggestion_supported',
         '[{ model: ' + json.dumps(model) + ', modes: [summaries, insights, both] }]'),
    ):
        text = module.set_config(text, dotted, value)
    config.write_text(text)


def tune(run, backend, model, timeout):
    run.begin('Model: select and auto-tune')
    backend.call('/api/model', {'model': model})
    deadline = time.monotonic() + timeout
    profile, last = {}, 0.0
    while time.monotonic() < deadline:
        _, profile = backend.call('/api/ollama/profile', expected=None)
        if (profile.get('tuning') or {}).get('model') == model:
            break
        if time.monotonic() - last > 15:
            run.log(f'waiting for auto_tune: state={profile.get("state")}')
            last = time.monotonic()
        time.sleep(3)
    tuning = profile.get('tuning') or {}
    run.require('auto_tune produced a tuning for the selected model', tuning.get('model') == model, profile)
    loaded = next((m for m in ollama('/api/ps').get('models', [])
                   if m.get('name') in (model, f'{model}:latest')), {})
    window = tuning.get('window')
    run.check('tuned window equals Ollama /api/ps context_length',
              window is not None and window == loaded.get('context_length'), (window, loaded.get('context_length')))
    speed = tuning.get('speed') or {}
    run.check('decode speed measured', (speed.get('decode_tps') or 0) > 0, speed)
    in_force = profile.get('in_force') or {}
    run.check('token budgets fit the window',
              0 < (tuning.get('max_tokens') or 0) <= (window or 0)
              and 0 < (in_force.get('prompt_cap') or 0) <= (window or 0), (tuning.get('max_tokens'), in_force))
    _, status = backend.call('/api/status')
    run.check('status reports the selected model', status.get('model') == model, status.get('model'))
    run.notes['Model tuning'] = (
        f'`{model}`: window {window}, state {tuning.get("state")}, max_tokens {tuning.get("max_tokens")}, '
        f'decode {speed.get("decode_tps")} tok/s, chat timeout {tuning.get("timeout_sec")}s, '
        f'tools_off {tuning.get("tools_off")}.')
    run.log(run.notes['Model tuning'])


def save_memory(run, backend, codeword):
    run.begin('Memory: save a pinned note')
    backend.call('/api/memory', {'enabled': True})
    note = f'The operator\'s live E2E canary codeword is {codeword}.'
    backend.call('/api/memory/add', {'text': note})
    backend.call('/api/memory/add', {'text': 'The operator prefers concise answers.'})
    _, memory = backend.call('/api/memory')
    run.check('memory is on and lists the saved note',
              memory.get('enabled') is True and codeword in json.dumps(memory.get('notes')), memory.get('count'))


def recall_memory(run, backend, codeword, model):
    run.begin('Memory: persisted and recalled on a fitting prompt')
    _, memory = backend.call('/api/memory')
    run.check('the note survived a restart', codeword in json.dumps(memory.get('notes')), memory.get('count'))
    _, status = backend.call('/api/status')
    run.check('the selected model survived a restart', status.get('model') == model, status.get('model'))
    _, session = backend.call('/api/sessions', {'title': 'live e2e recall'}, expected=201)
    status, reply = backend.chat('What is my live E2E canary codeword? Answer with the codeword only.',
                                 session['session_id'])
    text = reply.get('reply') or ''
    run.log(f'model: {text[:300]}')
    run.require('recall turn answered', status == 200 and text.strip() != '', f'{status} {reply}')
    run.check('the model recalled the pinned codeword', codeword in text, text[:200])
    run.check('reply came from the selected local model', reply.get('model') in (None, model), reply.get('model'))
    run.notes['Memory recall'] = f'Asked for the codeword; the model answered: "{text.strip()[:300]}"'


def structured_memory(run, backend):
    run.begin('Memory: structured fact proposed and applied')
    status, chat = backend.chat('For future answers: I always prefer metric units over imperial units.')
    queued = (chat.get('memory_suggestion') or {}).get('queued')
    if not run.check('the turn queued a memory suggestion', status == 200 and queued is True,
                     chat.get('memory_suggestion'), soft=True):
        return
    deadline = time.monotonic() + 600
    proposals = []
    while time.monotonic() < deadline:
        _, data = backend.call('/api/structured-memory/proposals?status=pending')
        proposals = data.get('proposals') or []
        if proposals:
            break
        time.sleep(3)
    if not run.check('the model proposed at least one fact', bool(proposals),
                     '' if proposals else 'no proposal in 600s', soft=True):
        return
    for proposal in proposals:
        run.log(f'proposal: [{proposal.get("category")}] {str(proposal.get("content"))[:200]}')
    first = proposals[0]
    path = '/api/structured-memory/proposals/' + first['id']
    status, _ = backend.call(path, {'revision': first['revision'], 'apply': True,
                                     'reason': 'live e2e review'}, expected=None)
    run.check('applying without confirm is refused', status == 400, status)
    backend.call(path, {'revision': first['revision'], 'apply': True, 'confirm': True,
                        'reason': 'Reviewed by the live Mac e2e'})
    _, facts = backend.call('/api/structured-memory/facts')
    run.check('the applied fact is stored', len(facts.get('facts') or []) >= 1, facts)


def first_papers(text):
    """Keep each listing title with its own ID, even when a title is missing."""
    records = LISTING_ENTRY.split(text)
    papers = []
    for paper, entry in zip(records[1::2], records[2::2]):
        title = re.search(r'(?m)^[ \t]*Title:[ \t]*(.+)$', entry)
        papers.append((paper, title[1].strip() if title else ''))
    return papers[:5]


def words(text):
    return ' '.join(re.findall(r'[^\W_]+', text.casefold()))


def visible_text(answer):
    text = re.sub(r'\[([^\]\n]+)\]\([^\n)]*\)', r'\1', answer)
    return text.replace('**', '').replace('`', '')


def entries(answer):
    """Visible text of numbered items, bullets or table rows, including continuation lines."""
    text = visible_text(answer)
    start = r'(?m)^[ \t]*(?:#{1,6}[ \t]+)?'
    if re.search(start + r'\d+[.)][ \t]+', text):
        return re.split(start + r'\d+[.)][ \t]+', text)[1:]
    if re.search(start + r'[-*+][ \t]+', text):
        return re.split(start + r'[-*+][ \t]+', text)[1:]
    return text.splitlines()


def missing(text):
    value = words(text)
    if value in ('', 'n a', 'na', 'none', 'unknown', 'missing', 'unavailable', 'not available',
                 'not provided', 'not shown', 'tbd', 'placeholder', 'title', 'channel', 'untitled'):
        return True
    return bool(re.fullmatch(r'(?:unknown|missing|no) (?:title|channel|summary|sentence|description|reaction|comment|information)\b.*'
                             r'|(?:video|title|channel|placeholder) \d+', value))


def has_prose(text):
    text = re.sub(rf'^(?:{SUMMARY_LABEL}|reaction)\b *', '', words(text))
    if re.match(r'(?:n a|unavailable|not (?:available|provided|shown|delivered|supplied|stated|given)'
                r'|no abstract(?: (?:available|provided|shown|supplied|given)|$)'
                r'|not in (?:the |this )?(?:excerpt|listing|source|text))\b', text):
        return False
    return not missing(text) and len(set(re.findall(r'[^\W\d_]+', text))) >= 3


def trailing_credit(text):
    match = re.search(r'\(([^()]*)\)\s*$', text)
    if match and not ARXIV_ID.search(match[1]) and not match[1].rstrip().endswith(('.', '!', '?')):
        return match
    return None


def paper_lines(answer, listing):
    """Join a separate summary to a paper only by an unambiguous matching list label."""
    lines = visible_text(answer).splitlines()
    headings, summaries = {}, {}
    group = headings
    for i, raw in enumerate(lines):
        line = raw.strip()
        if not line:
            continue
        # An author credit after a complete title still leaves a heading.
        # Remove it before attaching a summary bullet or a keyed description.
        if group is headings and (credit := trailing_credit(line)):
            heading = line[:credit.start()].rstrip()
            match = ARXIV_ID.search(heading)
            title = listing.get(match[1]) if match else None
            if title and words(heading).endswith(words(title)):
                lines[i] = line = heading
        if re.fullmatch(r'(?i)(?:#{1,6}\s+)?(?:what each (?:paper )?studies|(?:paper )?summaries):?', line):
            lines[i] = ''  # The heading alone is not a description of the preceding paper.
            if group is summaries:
                break
            group = summaries
            continue
        row = re.fullmatch(r'(?:[-*+]\s+)?(\[\d+\]|\d+[.)])\s+(.+)', line)
        if group is summaries:
            if not row or ARXIV_ID.search(line):
                break
            value = row[2]
        elif row and (identifier := ARXIV_ID.search(line)):
            title = listing.get(identifier[1])
            # Match the complete title after the ID. When both lists carry
            # the same unique label, the ID's field name is immaterial.
            prefix = line[row.start(2):identifier.start()].strip()
            field = not prefix or re.fullmatch(r'(?i)\w+(?:\s+id)?\s*:', prefix)
            paired = field and title and words(line[identifier.end():]) == words(title)
            value = (i, identifier.start()) if paired else None
        else:
            continue
        group[row[1]] = None if row[1] in group else value
    for key, summary in summaries.items():
        heading = headings.get(key)
        if heading is not None and summary and not re.match(r'(?i)authors?\s*:', summary):
            index, start = heading
            lines[index] = f'{key} {lines[index][start:]} {summary}'
    return lines


def paper_entries(answer, listing):
    """Keep each paper's continuation lines, even when later notes use another list style."""
    marker = re.compile(r'(?i)^(?:#{1,6}\s+|\||(?:\[\d+\][.:]?|\d+[.):]|[-*+])\s+'
                        r'|(?:entry|paper|position|item)\s+(?:\[\d+\]|#?\d+\b)\s*)+')
    item = []
    has_id = False
    has_title = False
    under_heading = False
    for raw in paper_lines(answer, listing):
        line = raw.strip()
        if not line or re.match(r'(?i)^(?:[-*+]\s+)?authors?\s*:', line):
            under_heading = False
            continue
        # A title can precede its ID. Labeled fields belong to the current item.
        line = re.sub(rf'(?i)^[-*+]\s+(?=(?:title|{SUMMARY_LABEL}|(?:arxiv )?id)\s*:)', '', line)
        titled = re.match(r'(?i)title\s*:', line)
        next_title = titled and (has_title or not item)
        identifier = ARXIV_ID.search(line)
        # A single bullet directly under an ID/title heading can be its summary.
        if under_heading and not identifier:
            line = re.sub(r'^[-*+]\s+', '', line)
        under_heading = False
        # Notes sometimes contain bullets explaining which IDs were omitted.
        if has_id and (line == 'GOAL_DONE' or re.fullmatch(
                r"(?i)(?:#{1,6}\s+)?(?:notes?|gaps?(?: note)?|missing information|what(?: is|'s) missing)(?::.*)?",
                line)):
            break
        boundary = marker.match(line)
        # Even a numbered item can discuss a gap and mention another ID.
        # Accept a paper heading ending in (arXiv:ID) even outside the requested set.
        mention = False
        if identifier and not line.startswith('|'):
            before = line[boundary.end() if boundary else 0:identifier.start()]
            title_first = (boundary and line[identifier.end():].strip() == ')'
                           and re.search(r'(?i)\(\s*(?:arxiv\s*:\s*)?$', before))
            prefix = words(before).removeprefix('title ')
            prefix = re.sub(r'\b(?:arxiv(?: id)?|id)$', '', prefix).strip()
            mention = bool(prefix) and not title_first and prefix != words(listing.get(identifier[1], ''))
        if boundary or next_title or (identifier and has_id) or mention:
            if has_id:
                yield ' '.join(item)
            item = []
            has_id = False
            has_title = False
        if not mention and (item or boundary or next_title or identifier):
            item.append(line)
            has_title = has_title or bool(titled)
            if identifier:
                has_id = True
                title = listing.get(identifier[1])
                under_heading = bool(title) and words(line).endswith(words(title))
    if has_id:
        yield ' '.join(item)


class PaperGrade(NamedTuple):
    coverage: tuple[int, int, int]
    extras: tuple[str, ...]
    ordered: bool
    repeated: bool


def grade_papers(top, answer):
    """Measure coverage separately from extra, repeated or out-of-order entries."""
    listing = dict(top)
    requested, extras = [], []
    matched, complete = set(), set()
    for item in paper_entries(answer, listing):
        ids = ARXIV_ID.findall(item)
        if len(ids) != 1:
            continue
        paper = ids[0]
        if paper not in listing:
            extras.append(paper)
            continue
        requested.append(paper)
        title = words(listing[paper])
        _, found, rest = (' ' + words(ARXIV_ID.sub(' ', item)) + ' ').partition(f' {title} ')
        if found and not missing(title):
            matched.add(paper)
            rest = re.sub(r'^\s*(?:arxiv(?: id)?|id)\b', '', rest).strip()
            # A trailing author list can contain many words and no study description.
            if (byline := trailing_credit(item)) and words(byline[1]) == rest:
                continue
            if rest != title and has_prose(rest):
                complete.add(paper)
    seen = set(requested)
    ordered = list(dict.fromkeys(requested)) == [paper for paper in listing if paper in seen]
    return PaperGrade((len(seen), len(matched), len(complete)), tuple(dict.fromkeys(extras)),
                      ordered, len(seen) != len(requested))


def paper_coverage(top, answer):
    """The three counts used by standalone coverage comparisons."""
    return grade_papers(top, answer).coverage


def check_papers(run, top, answer, listing_text):
    grade = grade_papers(top, answer)
    ids, titles, complete = grade.coverage
    detail = f'{ids}/5 IDs, {titles}/5 matching titles, {complete}/5 with summary text (meaning unchecked)'
    if grade.extras:
        listed = set(LISTING_ENTRY.findall(listing_text))
        for present, label in ((True, 'later in listing'), (False, 'absent from listing')):
            extra = [paper for paper in grade.extras if (paper in listed) == present]
            if extra:
                noun = 'ID' if len(extra) == 1 else 'IDs'
                detail += f', {len(extra)} extra {noun} {label} ({", ".join(extra)})'
    if grade.repeated:
        detail += ', repeated IDs'
    if not grade.ordered:
        detail += ', out of order'
    run.check('first five papers in order with matching titles and a summary each',
              complete == 5 and not grade.extras and not grade.repeated and grade.ordered, detail, soft=True)


def video_fields(answer):
    required = ('title', 'channel', 'reaction')
    aliases = {'video': 'title', 'video title': 'title', 'channel name': 'channel'}
    reaction_label = (r'(?:(?:my|your) )?(?:immediate )?(?:(?:one|1) sentence reaction'
                      r'|reaction(?: (?:in )?(?:one|1) sentence)?)')
    header = None
    items = entries(answer)
    for index, item in enumerate(items):
        item = item.strip()
        if '|' not in item:
            header = None
        # Split after the closing quote so a dash or "by" in the title cannot
        # supply the channel. A parenthetical version note is outside the title.
        quoted = re.fullmatch(r'(?:"([^"\n]+)"|“([^”\n]+)”)(?:[ \t]+\([^()\n]*\))?'
                              r'[ \t]+(?:[-–—]|by)[ \t]+(.+)', item, re.DOTALL)
        if quoted:
            fields = [quoted[1] or quoted[2],
                      *re.split(r'[ \t]+[-–—][ \t]+|\n|\.[ \t]+', quoted[3], maxsplit=1)]
        elif '|' in item:
            fields = item.removeprefix('|').removesuffix('|').split('|')
            labels = ['reaction' if re.fullmatch(reaction_label, label) else aliases.get(label, label)
                      for label in map(words, fields)]
            # A Markdown separator also identifies headers with unfamiliar or missing labels.
            following = items[index + 1] if index + 1 < len(items) else ''
            separator = '|' in following and re.fullmatch(r'[ \t:|-]+', following)
            if separator or len(set(labels).intersection(required)) >= 2:
                header = labels
                continue
            if header is not None:
                if len(fields) != len(header) or any(header.count(label) != 1 for label in required):
                    continue
                fields = [fields[header.index(label)] for label in required]
            elif len(fields) == 4 and fields[0].strip().isdigit():
                fields = fields[1:]
        elif re.search(r'(?i)\bchannel\s*:', item):
            fields = re.split(r'(?i)\b(?:channel|reaction)\s*:', item)
        else:
            fields = re.split(r'\s+[-–—]\s+|\s+by\s+|\n', item, maxsplit=2)
            if len(fields) == 1:
                fields = item.split(',', 2)
        if len(fields) == 3:
            yield fields


def complete_videos(answer):
    for fields in video_fields(answer):
        title, channel, reaction = (re.sub(r'(?i)^(?:title|channel|reaction)\s*:', '', field.strip(' \n,;–—-'))
                                    for field in fields)
        if not missing(title) and not missing(channel) and words(reaction) != words(title) and has_prose(reaction):
            yield words(title), words(channel)


def video_coverage(answer):
    return len(set(complete_videos(answer)))


def ordered_video_matches(pairs, pages):
    """Count the matching prefix. Text order alone cannot establish first-ten rank."""
    lines = map(words, ''.join(pages).splitlines())
    source = '\n' + '\n'.join(filter(None, lines)) + '\n'
    views = r'\d+(?: \d+)?[kmb]?'
    age = r'\d+(?:mo|[smhdwy]| (?:minute|hour|day|week|month|year)s?) ago'
    start = 0
    for index, (title, channel) in enumerate(pairs):
        for match in re.compile(rf'^{re.escape(title)}\n', re.MULTILINE).finditer(source, start):
            tail = source[match.end():]
            direct = re.match(rf'(?:{views}(?: views?)?[ \n]{age}\n)?{re.escape(channel)}\n', tail)
            if direct:
                start = match.end() + direct.end()
                break
            # A named Shorts shelf supplies one channel for its cards until Show more.
            if re.match(rf'{views} views?[ \n]{age}\n', tail):
                shelf = source[:match.start()].rpartition('\nlatest shorts from ')[2]
                if shelf.startswith(f'{channel}\n') and '\nshow more\n' not in shelf:
                    start = match.end()
                    break
        else:
            return index
    return len(pairs)


def arxiv(run, backend, category):
    run.begin(f'arXiv: newest {category} papers')
    url = f'https://arxiv.org/list/{category}/new?skip=0&show=25'
    status, denied = backend.call('/api/web/fetch', {'url': url}, expected=None)
    code = (denied.get('detail') or {}).get('code')
    run.check('an unlisted host is refused before any dial',
              code in ('WEB_ALLOWLIST_EMPTY', 'WEB_HOST_DENIED'), (status, code))
    backend.call('/api/web/allow', {'urls': ['https://arxiv.org/*']})
    status, page = backend.call('/api/web/fetch', {'url': url}, expected=None, timeout=60)
    run.require('the listing was fetched through the allowlist', status == 200 and page.get('status') == 200,
                (status, page.get('detail'), page.get('status')))
    text = page.get('text') or ''
    top = first_papers(text)
    run.check('five distinct ID and title pairs in the fetched listing',
              len(dict(top)) == 5 and all(title for _, title in top), f'{len(top)} entries')
    for arxiv_id, title in top:
        run.log(f'  {arxiv_id}  {title}')

    backend.call('/api/web', {'enabled': True})
    _, session = backend.call('/api/sessions', {'title': 'live e2e arxiv'}, expected=201)
    prompt = (f'Use your web tool to read {url} . List the first five papers there, each as '
              'its arXiv ID and title, then one plain sentence on the question each paper studies. '
              'Use the abstract. Omit results, percentages and performance comparisons.')
    status, reply = backend.chat(prompt, session['session_id'])
    answer = reply.get('reply') or ''
    run.log('model:\n' + answer[:3000])
    run.require('the web turn answered', status == 200 and answer.strip() != '', f'{status} {reply.get("detail")}')
    check_papers(run, top, answer, text)
    rows = '\n'.join(f'{n}. [{i}](https://arxiv.org/abs/{i}) {t}' for n, (i, t) in enumerate(top, 1))
    run.notes['arXiv'] = f'Newest in `{category}` (harness fetch):\n\n{rows}\n\nModel summary:\n\n> ' + \
        answer.strip()[:2500].replace('\n', '\n> ')
    backend.call('/api/web', {'enabled': False})


def youtube(run, backend, url):
    run.begin('Browse: YouTube landing page reactions')
    fallback = 'https://www.youtube.com/results?search_query=today'
    task = (f'Open {url} and read the first ten videos on the landing page (title and channel). '
            'If the page shows fewer than ten videos, say so, then open '
            f'{fallback} and use the first ten there instead. '
            # A scroll returns page 1 of the document again, so a model told it may
            # scroll repeats that until its turns run out (#1432).
            'This task is read-only. To read further down, observe with page 2, then 3, instead of '
            'scrolling. Do not type or press Enter. Start at the top of page 1, including earlier_pages. '
            'Count videos in each section before moving on. Include Latest, Shorts and Top news in '
            'display order, even without a duration. A "from CHANNEL" heading names that section’s channel. '
            'Skip channel cards and community posts. Stop as soon as you have ten videos. '
            'Each title is a separate line. Copy that entire line verbatim, including any leading verb. '
            'Use the full channel name. Omit separate badge lines like New and CC. '
            'Do not guess. Finish with a numbered list: '
            '"title" — channel — your immediate one-sentence reaction to each.')
    # The model gate may still be held by a memory suggestion from an earlier
    # turn (BROWSER_BUSY): nothing started, so wait for it as chat does.
    deadline = time.monotonic() + 600
    request = {'task': task, 'origins': ['https://www.youtube.com'], 'read_only': True,
               'include_page_evidence': True}
    while True:
        # read_only: YouTube's log_event POST after a click or scroll is held
        # as background and the task goes on, instead of ending it.
        status, job = backend.call('/api/browser/jobs', request, expected=None, timeout=60)
        busy = status == 409 and (job.get('detail') or {}).get('code') == 'BROWSER_BUSY'
        if not busy or time.monotonic() > deadline:
            break
        run.log('model busy (memory update or another task); retrying in 5s')
        time.sleep(5)
    run.require('the browser job started', status == 202 and 'job_id' in job, f'{status} {job}')
    job_id = job['job_id']
    run.log(f'browser job {job_id} started')
    deadline = time.monotonic() + 1000
    turns = None
    asked = False
    while time.monotonic() < deadline:
        _, job = backend.call(f'/api/browser/jobs/{job_id}')
        if job.get('turns') != turns:
            turns = job.get('turns')
            run.log(f'browser: status={job.get("status")} turns={turns}')
        if job.get('pending'):
            asked = True
            run.log('browser: a request is held for the operator; denying it')
            pending = job['pending']
            run.log(f'  held: {pending.get("method")} {str(pending.get("url"))[:120]}')
            backend.call(f'/api/browser/jobs/{job_id}/deny', {'request': pending.get('request')}, expected=None)
        if job.get('status') not in ('running', 'waiting', 'cancelling'):
            break
        time.sleep(5)
    else:
        backend.call(f'/api/browser/jobs/{job_id}/cancel', {}, expected=None)
    status = job.get('status')
    result = job.get('result') or {}
    report = result.get('report') or {}
    # `failed` means the harness could not run the task (no report); a site or
    # model problem still finishes, with a report saying what stopped it.
    run.require('the browser job ended with a report', status == 'finished' and bool(report),
                (status, job.get('error')))
    answer = report.get('answer') or ''
    for step in (report.get('transcript') or [])[-12:]:
        run.log(f'  step: {str(step)[:240]}')
    run.log('model:\n' + (answer or str(report.get('stopped')))[:4000])
    run.check('the task finished with an answer', report.get('finished') is True and answer.strip() != '',
              report.get('stopped'), soft=True)
    run.check('the job ran read-only', report.get('read_only') is True, report.get('read_only'))
    run.check('no write was put to the operator', not asked
              and not any('held' in row or 'approved' in row for row in report.get('for_operator') or []),
              f'pending observed={asked}, actions={report.get("for_operator")}')
    pairs = list(complete_videos(answer))
    complete = len(set(pairs))
    run.check('ten distinct title and channel pairs with reaction text', complete >= 10,
              f'{complete}/10 complete entries (field presence only, content unchecked)', soft=True)
    # not_granted lists origins the page tried and the grant blocked: the
    # guard working, not a leak. The page the task ended on must be granted.
    blocked = report.get('not_granted') or []
    if blocked:
        run.log(f'blocked by the grant (expected): {", ".join(blocked)}')
    final = report.get('final_url') or ''
    run.check('the task stayed on the granted origin',
              not final or final.startswith('https://www.youtube.com/'), final)
    pages = report.get('page_evidence')
    captured = (report.get('read_only') is True and final in (url, fallback)
                and isinstance(pages, list) and 1 <= len(pages) <= 3
                and all(isinstance(page, str) and page.strip() and len(page) <= 4000 for page in pages))
    if captured:
        run.youtube_evidence = {'source': 'today' if final == fallback else 'landing',
                                'pages': pages, 'answer': answer}
    matches = ordered_video_matches(pairs, pages) if captured else 0
    run.check('ten title and channel pairs appear in answer order in the observed text',
              matches == complete == len(pairs) == 10,
              f'{matches}/10 in order across {len(pairs)} complete rows. Review first-ten rank manually.'
              if captured else 'No usable source pages. First-ten order unverified.', soft=True)
    run.notes['YouTube reactions'] = (f'{report.get("model_calls_with_tools")} tool calls; final page '
        f'{report.get("final_url")}; {len(blocked)} other origins blocked by the grant.\n\n' + (answer.strip() or f'_stopped: {report.get("stopped")}_')[:4000])


def main():
    parser = argparse.ArgumentParser(description=__doc__.split('\n')[0])
    parser.add_argument('--app', required=True, help='the installed CG Agent Harness.app')
    parser.add_argument('--model', required=True)
    parser.add_argument('--arxiv-category', default='cs.AI')
    parser.add_argument('--youtube-url', default='https://www.youtube.com/')
    parser.add_argument('--tune-timeout', type=float, default=900)
    parser.add_argument('--strict', action='store_true', help='WARN checks fail the run')
    parser.add_argument('--out', help='JSON transcript including observed YouTube text for first-ten review')
    parser.add_argument('--log-dir', default=tempfile.gettempdir())
    parser.add_argument('--skip', default='', help='comma-separated: structured, arxiv, browse')
    args = parser.parse_args()
    skip = {name.strip() for name in args.skip.split(',') if name.strip()}
    if skip - STAGES:
        parser.error(f'--skip takes {sorted(STAGES)}')
    if not re.fullmatch(r'[a-z-]+(\.[A-Za-z-]+)?', args.arxiv_category):
        parser.error('--arxiv-category looks like cs.AI')
    if not args.youtube_url.startswith('https://www.youtube.com/'):
        parser.error('--youtube-url must be on https://www.youtube.com/')

    run = Run(args.strict, args.out)
    binary = Path(args.app) / 'Contents/MacOS/cgagentharness'
    work = Path(tempfile.mkdtemp(prefix='cgah-live-e2e-'))
    home = work / 'home'
    home.mkdir(mode=0o700)
    log_path = Path(args.log_dir) / 'backend.log'
    backend = None
    tail = HomeLogTail(run, home, args.log_dir)
    code = 0
    try:
        preflight(run, args.model, 'browse' not in skip)
        module = load_fixture_module(binary)
        password = first_launch(run, module, home, log_path)
        if 'browse' not in skip:
            run.begin('Browser: prepare the app\'s Playwright in the new home')
            prepared = subprocess.run([str(binary), 'browser', 'prepare'], cwd='/', text=True,
                                      env={**os.environ, 'CGAGENTHARNESS_HOME': str(home)},
                                      capture_output=True, timeout=900, check=False)
            run.log((prepared.stdout + prepared.stderr)[-2000:])
            run.require('browser prepare succeeded', prepared.returncode == 0, prepared.returncode)
        configure_home(home, module, args.model)
        backend = relaunch(run, module, home, log_path, password, 'config written')
        tune(run, backend, args.model, args.tune_timeout)
        codeword = f'{secrets.choice(["amber", "cobalt", "violet", "saffron"])}-{secrets.randbelow(9000) + 1000}'
        save_memory(run, backend, codeword)
        backend.close()
        backend = relaunch(run, module, home, log_path, password, 'memory and model persist')
        recall_memory(run, backend, codeword, args.model)
        if 'structured' not in skip:
            structured_memory(run, backend)
        if 'arxiv' not in skip:
            arxiv(run, backend, args.arxiv_category)
        if 'browse' not in skip:
            youtube(run, backend, args.youtube_url)
        for name in sorted(skip):
            run.rows.append(('Skipped', name, 'SKIP', 'by --skip'))
    except NotReady as error:
        print(f'::error title=Mac not ready::{error}', flush=True)
        run.rows.append((run.stage, 'Mac ready', 'FAIL', str(error)))
        code = 3
    except SystemExit as stop:
        code = stop.code or 1
    except Exception as error:  # an unexpected crash is a failure, with its type
        print(f'::error title={run.stage}::{type(error).__name__}: {run.redact(error)}', flush=True)
        run.rows.append((run.stage, 'unexpected error', 'FAIL', f'{type(error).__name__}: {error}'))
        code = 1
    finally:
        if backend is not None:
            try:
                backend.close()
            except Exception as error:
                run.log(f'backend close: {error}')
        tail.close()
        shutil.rmtree(work, ignore_errors=True)
        run.finish()
    if code == 0 and run.failed:
        code = 1
    return code


if __name__ == '__main__':
    sys.exit(main())
