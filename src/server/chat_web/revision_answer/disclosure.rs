//! Keep a named notice's compensation distinct from institutional funding.
use super::*;

pub(super) const NOTICE_PAY: &str = "Personal compensation reported in the notice and who paid it";

pub(super) fn compensation_topic(text: &str) -> bool {
    text.split(|c: char| !c.is_alphabetic()).any(|w| {
        matches!(
            w.to_ascii_lowercase().as_str(),
            "salary" | "remuneration" | "compensation" | "payer"
        )
    })
}

pub(super) struct NoticePay<'a> {
    record: &'a Passage,
    author: &'a str,
    quote: &'a str,
    start: usize,
    frame: &'a str,
}

pub(super) fn notice_pay<'a>(shown: &'a [Passage], question: &str) -> Option<NoticePay<'a>> {
    // A single, attributed declaration in the later record. An original-only
    // payment, second declarant or previous quotation cannot supply this row.
    static UPDATE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?m)(?:^|[.!?]\s+)The (?:updated|corrected|revised) disclosure statement from (?P<author>\p{Lu}[\p{L}’'-]+(?: \p{Lu}[\p{L}’'-]+){1,5}) (?:is|reads):[ \t]*\r?\n[ \t]*(?P<quote>[“"][^\n]{1,600}?[.!?][”"]?)(?:\s|$)"#).expect("affirmative author disclosure")
    });
    let (notice, _) = original_declarant_context(shown).ok()??;
    let record = &shown[notice];
    let addendum = record.title.split_once(" addendum on ").is_some_and(|(issuer, topic)| {
        !issuer.is_empty()
            && !topic.trim().is_empty()
            && shown.iter().any(|p| {
                same_record(p, record)
                    && p.start == 0
                    && p.text
                        .lines()
                        .next()
                        .and_then(|line| line.strip_prefix("# "))
                        .is_some_and(|title| title.trim() == record.title)
            })
            && shown
                .iter()
                .any(|p| same_record(p, record) && p.text.contains(&format!("{issuer} invited ")))
    });
    if !affiliation_addition::notice_role(record) && !addendum {
        return None;
    }
    let urls = affiliation_addition::question_urls(question);
    if !urls.is_empty() && !urls.contains(&record.url.as_str()) {
        return None;
    }
    let mut found: Option<NoticePay<'a>> = None;
    for p in shown.iter().filter(|p| same_record(p, record)) {
        for capture in UPDATE.captures_iter(&p.text) {
            let name = capture.name("author")?.as_str();
            let quote = capture.name("quote")?.as_str();
            let initials: String = name.split_whitespace().filter_map(|w| w.chars().next()).collect();
            let text = quote.trim_start_matches(['“', '"']);
            let tail = text
                .strip_prefix(name)
                .or_else(|| text.strip_prefix(&initials))?
                .to_lowercase();
            if ![
                "'s remuneration ",
                "’s remuneration ",
                "'s salary ",
                "’s salary ",
                " receives a salary ",
                " received a salary ",
                " is paid a salary ",
            ]
            .iter()
            .any(|start| tail.starts_with(start))
                || !tail.contains("salary from ")
                || !whole_excerpt(&p.text, quote, None)
            {
                return None;
            }
            let frame = capture.get(0)?;
            let start = p.start.checked_add(frame.start())?;
            if found
                .as_ref()
                .is_some_and(|f| f.author != name || f.quote != quote || f.start != start)
            {
                return None;
            }
            found = Some(NoticePay {
                record,
                author: name,
                quote,
                start,
                frame: frame.as_str(),
            });
        }
    }
    found
}

fn same_record(a: &Passage, b: &Passage) -> bool {
    a.url == b.url && !a.content_hash.is_empty() && a.content_hash == b.content_hash
}

pub(super) fn write_pay(
    reply: &mut String,
    selection: Option<FactEvidence>,
    plan: &FactPlan,
    answer: Option<&FactAnswer>,
    shown: &[Passage],
) -> bool {
    let Some(FactEvidence::Cited {
        excerpt,
        attribution: None,
    }) = selection
    else {
        return false;
    };
    let Some(pay) = notice_pay(shown, &plan.question) else {
        return false;
    };
    if !passage_index(&excerpt.id, shown).is_some_and(|i| {
        let p = &shown[i];
        same_record(p, pay.record)
            && pay
                .start
                .checked_sub(p.start)
                .and_then(|at| p.text.get(at..)?.strip_prefix(pay.frame))
                .is_some()
            && p.text.match_indices(pay.quote).count() == 1
    }) || (excerpt.quote != pay.quote
        && excerpt.quote != pay.quote.trim_start_matches(['“', '"']).trim_end_matches(['”', '"']))
    {
        return false;
    }
    let acts = plan.prompt();
    let has_action = acts
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["kind"] == "author_action")
        .any(|r| {
            let cited = r["id"]
                .as_u64()
                .and_then(|i| answer?.unique_row(i as usize))
                .and_then(parse_evidence);
            let Some(FactEvidence::Cited { excerpt, .. }) = cited else {
                return false;
            };
            let tail = excerpt.quote.strip_prefix(pay.author).unwrap_or("");
            [
                " has expanded ",
                " has updated ",
                " has revised ",
                " expanded ",
                " updated ",
                " revised ",
            ]
            .iter()
            .any(|action| tail.starts_with(action))
                && verify(&excerpt, shown).is_some_and(|v| same_record(&shown[v.first], pay.record))
        });
    if !has_action {
        return false;
    }
    let full = Citation {
        id: excerpt.id,
        quote: pay.quote.into(),
    };
    let Some(verified) = verify(&full, shown) else {
        return false;
    };
    verified.write(reply, &full);
    true
}

/// Restore the publisher's exact positive correction cue. The resulting quote
/// has to satisfy the existing whole-sentence boundary on the selected passage.
pub(super) fn corrected_quote(excerpt: &Citation, question: &str, shown: &[Passage]) -> Option<Citation> {
    let source = &shown[passage_index(&excerpt.id, shown)?];
    if !journal_notice::edition_source(true, question, shown).is_some_and(|(_, target)| same_record(source, target))
        && !doi_notice_pair(source, question, shown)
    {
        return None;
    }
    let text = &source.text;
    let quote = &excerpt.quote;
    if !quote.starts_with(['“', '"']) || !ends_sentence(quote) {
        return None;
    }
    let mut occurrences = text.match_indices(quote);
    let (start, _) = occurrences.next()?;
    if occurrences.next().is_some() {
        return None;
    }
    let before = text[..start].trim_end_matches([' ', '\t']);
    const CUE: &str = "now reads:";
    if !before.to_ascii_lowercase().ends_with(CUE) {
        return None;
    }
    let full = &text[before.len() - CUE.len()..start + quote.len()];
    whole_excerpt(text, full, None).then(|| Citation {
        id: excerpt.id.clone(),
        quote: full.into(),
    })
}

// Some publisher exports omit the titles but explicitly identify the target
// DOI in a correction header and in the article's own bibliographic metadata.
fn doi_notice_pair(notice: &Passage, question: &str, shown: &[Passage]) -> bool {
    static TARGET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?m)^Correction to: [^\n,]{0,120}?\b(10\.[0-9]{4,9}/[^\s,;)]+)").expect("notice target DOI")
    });
    static ARTICLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\bdoi:?\s+(?:https://doi.org/)?(10\.[0-9]{4,9}/[^\s,;)]+)")
            .expect("article metadata DOI")
    });
    let urls = affiliation_addition::question_urls(question);
    let originals: Vec<_> = shown
        .iter()
        .filter(|p| !same_record(p, notice) && p.start == 0)
        .collect();
    let [original] = originals.as_slice() else {
        return false;
    };
    if original.url == notice.url
        || original.content_hash.is_empty()
        || shown
            .iter()
            .any(|p| !same_record(p, original) && !same_record(p, notice))
        || !urls.iter().all(|u| *u == notice.url || *u == original.url)
    {
        return false;
    }
    let mut targets = shown
        .iter()
        .filter(|p| p.start == 0 && same_record(p, notice))
        .filter_map(|p| first_metadata(&p.text))
        .flat_map(|line| TARGET.captures_iter(line));
    let Some(target) = targets.next() else {
        return false;
    };
    let Some(header) = first_metadata(&original.text) else {
        return false;
    };
    if !header.starts_with("Authors ")
        && !header.starts_with("Authors:")
        && !header.starts_with("DOI ")
        && !header.starts_with("DOI:")
    {
        return false;
    }
    let mut ids = ARTICLE.captures_iter(header);
    let Some(id) = ids.next() else {
        return false;
    };
    targets.next().is_none()
        && ids.next().is_none()
        && target[1]
            .trim_end_matches('.')
            .eq_ignore_ascii_case(id[1].trim_end_matches('.'))
}

fn first_metadata(text: &str) -> Option<&str> {
    let mut lines = text.lines().map(str::trim).filter(|s| !s.is_empty());
    let first = lines.next()?;
    if first.starts_with("Title: ") || first.starts_with("# ") {
        lines.next()
    } else {
        Some(first)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::passage;
    use super::*;

    #[test]
    fn salary_requires_the_same_author_affirmative_passage_and_notice() {
        let action = "Avery Park updated the disclosure.";
        let salary = "AP receives a salary from the museum.";
        let text = format!("Nine authors signed the letter. They declared no competing interests. {action} The updated disclosure statement from Avery Park is:\n“{salary}”");
        let mut notice = passage(&text, 0);
        notice.title = "Correction: Harbor permits".into();
        let question = "What did the authors declare about competing interests before the correction?";
        let plan = r#"{"facts":[{"label":"Author action","kind":"author_action"}]}"#;
        let mut removed = passage(&format!("Withdrawn allegation:\n“{salary}”"), text.len() + 20);
        removed.title.clone_from(&notice.title);
        let mut original = passage("The original authors declared no fees.", 0);
        original.url = "https://example.org/original".into();
        original.title = "Harbor permits".into();

        for (selected, actor, title, expected) in [
            ("S1", action, "Correction: Harbor permits", true),
            ("S2", action, "Correction: Harbor permits", false),
            ("S3", action, "Correction: Harbor permits", false),
            (
                "S1",
                "Another author updated the disclosure.",
                "Correction: Harbor permits",
                false,
            ),
            ("S1", action, "Harbor permits", false),
        ] {
            let mut notice = notice.clone();
            notice.title = title.into();
            let shown = [notice, removed.clone(), original.clone()];
            let mut plan = FactPlan::parse(plan, question).unwrap();
            plan.complete_disclosure_inventory(question, &shown);
            let rows = plan.prompt();
            let pay = rows.as_array().unwrap().iter().find(|r| r["label"] == NOTICE_PAY);
            let selected_pay = pay.map(|r| r["id"].clone()).unwrap_or_default();
            let answer = serde_json::json!({"facts":[{"id":1,"result":"cited","excerpt":{"id":"S1","quote":actor}},
                {"id":selected_pay,"result":"cited","excerpt":{"id":selected,"quote":salary}}]});
            let rendered = plan.render(&answer.to_string(), &shown);
            assert_eq!(rendered.contains(salary), expected);
        }
    }

    #[test]
    fn quoted_replacement_uses_the_publishers_corrected_edition() {
        let mut original = passage("Authors A and B. DOI 10.1234/harbor.", 0);
        original.url = "https://example.org/original".into();
        let text = "Correction to: Journal 10.1234/harbor, published in 2020.\nPrevious wording.” now reads: “Avery is a director of the museum. The other disclosures stand.”";
        let notice = passage(text, 0);
        let quote = Citation {
            id: "S2".into(),
            quote: "“Avery is a director of the museum.".into(),
        };
        let shown = [original, notice];
        let fixed = corrected_quote(&quote, "", &shown).unwrap();
        assert_eq!(fixed.quote, "now reads: “Avery is a director of the museum.");
        assert!(corrected_quote(&quote, "Read https://elsewhere.example/other", &shown).is_none());
        let mut wrong = shown;
        for other in [
            "Authors A and B. DOI 10.1234/other.",
            "Unrelated report.\nReferences\n1. Separate work. DOI 10.1234/harbor.",
            "Title: Unrelated report\nBibliography\nAuthors A and B. DOI 10.1234/harbor.",
        ] {
            wrong[0].text = other.into();
            assert!(corrected_quote(&quote, "", &wrong).is_none());
        }
        wrong[0].text = "DOI 10.1234/harbor.".into();
        wrong[1].text = format!("References\n{text}");
        assert!(corrected_quote(&quote, "", &wrong).is_none());
    }
}
