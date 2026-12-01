use serde::Deserialize;
use std::fmt::Write;

use crate::{
    llm::openai_chat::reply_json_text,
    server::{web_index::Passage, web_research::Citation},
};

pub(super) const INSTRUCTIONS: &str = concat!(
    "For this final publication correction, select evidence for each requested fact before answering. ",
    "Return only a JSON object with original_date, notice_date, original, changes, details, ",
    "incomplete, and actor_unverified. An excerpt is {\"id\":\"S1\",\"quote\":\"Exact source sentence.\"}. ",
    "Fill original_date and notice_date separately with their exact online date excerpts, or null if unavailable. ",
    "In original, put up to one excerpt for the original statement. In changes, put up to four excerpts ",
    "showing each specific change, with the old and new values where applicable and separate actor actions. ",
    "In details, put up to four excerpts for distinct relationships, capacity or scope qualifiers, affected ",
    "versions, and other requested details. Use arrays even when empty. Fill each group before adding context. ",
    "Copy complete source sentences or lines, up to 600 characters each, with no edits or ellipses. ",
    "An excerpt may continue into an adjacent passage of the same source. Cite where it starts. ",
    "If comparing affiliations, select evidence that distinguishes the omitted affiliation from the retained list. ",
    "When the correction leaves the actor unspecified, select its passive wording. ",
    "Set actor_unverified to true if a requested actor is unspecified. ",
    "Set incomplete to true if any other requested detail is missing. ",
    "The server will print your selected source words with their citations. Do not supply paraphrases."
);

const MAX_EXCERPT_CHARS: usize = 600;
const NO_EXCERPTS: &str = "The final answer could not verify excerpts against the retrieved passages.";
const INCOMPLETE: &str = "The retrieved passages or verified excerpts leave part of the answer unresolved.";
const ACTOR_UNVERIFIED: &str = "The actor who made at least one requested change is unverified in the cited excerpts.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevisionAnswer {
    original_date: Option<Citation>,
    notice_date: Option<Citation>,
    original: Vec<Citation>,
    changes: Vec<Citation>,
    details: Vec<Citation>,
    incomplete: bool,
    #[serde(default)]
    actor_unverified: bool,
}

struct VerifiedExcerpt<'a> {
    url: &'a str,
    first: usize,
    last: Option<usize>,
}

pub(super) fn render(text: &str, shown: &[Passage]) -> String {
    let Ok(answer) = serde_json::from_str::<RevisionAnswer>(reply_json_text(text)) else {
        return NO_EXCERPTS.into();
    };
    let mut reply = String::new();
    let mut incomplete = answer.incomplete;
    let mut seen = std::collections::HashSet::new();
    for (group, limit) in [
        (answer.original_date.as_slice(), 1),
        (answer.notice_date.as_slice(), 1),
        (answer.original.as_slice(), 1),
        (answer.changes.as_slice(), 4),
        (answer.details.as_slice(), 4),
    ] {
        incomplete |= group.len() > limit;
        for excerpt in group.iter().take(limit) {
            let Some(verified) = verify(excerpt, shown) else {
                incomplete = true;
                continue;
            };
            if seen.insert((verified.url, &excerpt.quote)) {
                for line in excerpt.quote.lines() {
                    writeln!(reply, "> {line}").expect("writing into a String");
                }
                write!(reply, "\nSource [S{}", verified.first + 1).expect("writing into a String");
                if let Some(last) = verified.last {
                    write!(reply, "+S{}", last + 1).expect("writing into a String");
                }
                writeln!(reply, "] {}\n", verified.url).expect("writing into a String");
            }
        }
    }
    if reply.is_empty() {
        return NO_EXCERPTS.into();
    }
    if answer.actor_unverified {
        writeln!(reply, "{ACTOR_UNVERIFIED}").expect("writing into a String");
    }
    if incomplete {
        reply.push_str(INCOMPLETE);
    }
    reply.trim_end().to_owned()
}

fn verify<'a>(excerpt: &Citation, shown: &'a [Passage]) -> Option<VerifiedExcerpt<'a>> {
    let digits = excerpt.id.strip_prefix('S')?;
    if digits.starts_with('0') || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let first = digits.parse::<usize>().ok()?.checked_sub(1)?;
    let here = shown.get(first)?;
    let quote = &excerpt.quote;
    if whole_excerpt(&here.text, quote, None) {
        return Some(VerifiedExcerpt {
            url: &here.url,
            first,
            last: None,
        });
    }
    let (last, next) = shown.iter().enumerate().find(|(_, next)| contiguous(here, next))?;
    let joined = format!("{}{}", here.text, next.text);
    whole_excerpt(&joined, quote, Some(here.text.len())).then_some(VerifiedExcerpt {
        url: &here.url,
        first,
        last: Some(last),
    })
}

fn contiguous(left: &Passage, right: &Passage) -> bool {
    left.url == right.url
        && left.source_id == right.source_id
        && !left.content_hash.is_empty()
        && left.content_hash == right.content_hash
        && left.end == right.start
        && left.start.checked_add(left.text.len()) == Some(left.end)
        && right.start.checked_add(right.text.len()) == Some(right.end)
}

fn whole_excerpt(text: &str, quote: &str, seam: Option<usize>) -> bool {
    if quote.is_empty() || quote.trim() != quote || quote.chars().count() > MAX_EXCERPT_CHARS {
        return false;
    }
    text.match_indices(quote).any(|(start, _)| {
        if seam.is_some_and(|seam| !(start < seam && seam < start + quote.len())) {
            return false;
        }
        let before = &text[..start];
        let after = &text[start + quote.len()..];
        let prefix = before.trim_end_matches([' ', '\t']);
        let starts_at_boundary =
            prefix.is_empty() || prefix.ends_with('\n') || (prefix.len() < before.len() && ends_sentence(prefix));
        let ends_at_boundary = after.trim_start_matches([' ', '\t', '\r']).starts_with('\n')
            || (ends_sentence(quote) && (after.is_empty() || after.starts_with(char::is_whitespace)));
        starts_at_boundary && ends_at_boundary
    })
}

fn ends_sentence(text: &str) -> bool {
    text.trim_end_matches(['”', '’', '"', '\'']).ends_with(['.', '!', '?'])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn passage(text: &str, start: usize) -> Passage {
        Passage {
            id: format!("test-{start}"),
            source_id: "original-source".into(),
            url: "https://example.org/notice".into(),
            title: "Correction notice".into(),
            heading: String::new(),
            text: text.into(),
            start,
            end: start + text.len(),
            fetched_at: 0.0,
            content_hash: "original-snapshot".into(),
            groups: vec![],
            score: 0.0,
        }
    }

    #[test]
    fn spanning_quote_requires_both_shown_adjacent_parts_of_one_snapshot() {
        let left = passage("The acknowledgment credited Róża and ", 37);
        let right = passage("the archive staff. It was then corrected.", left.end);
        let quote = Citation {
            id: "S2".into(),
            quote: "The acknowledgment credited Róża and the archive staff.".into(),
        };
        let shown = [right.clone(), left.clone()];
        let found = verify(&quote, &shown).unwrap();
        assert_eq!((found.first, found.last, found.url), (1, Some(0), left.url.as_str()));
        for bad in [
            Passage {
                url: "https://example.org/other".into(),
                ..right.clone()
            },
            Passage {
                content_hash: "later-snapshot".into(),
                ..right.clone()
            },
            passage(&right.text, left.end + 1),
            passage(&right.text, left.end - 1),
        ] {
            assert!(verify(&quote, &[bad, left.clone()]).is_none());
        }
        assert!(verify(
            &Citation {
                id: "S1".into(),
                ..quote
            },
            &[left]
        )
        .is_none());
    }

    #[test]
    fn facts_keep_their_own_evidence_budget() {
        let dates = passage("Published online 26 July 2024.\nPublished online 8 May 2025.", 0);
        let changes = passage("The editor invited the authors. The article added disclosures.", 0);
        let later = passage("The correction applied to both versions.", 0);
        let input = serde_json::json!({
            "original_date": {"id": "S1", "quote": "Published online 26 July 2024."},
            "notice_date": {"id": "S1", "quote": "Published online 8 May 2025."},
            "original": [],
            "changes": vec![serde_json::json!({"id":"S2", "quote":"The editor invited the authors."}); 5],
            "details": [{"id":"S3", "quote":"The correction applied to both versions."}],
            "incomplete": false
        });
        let answer = render(&input.to_string(), &[dates, changes, later]);
        assert!(answer.contains("26 July 2024."));
        assert!(answer.contains("8 May 2025."));
        assert_eq!(answer.matches("The editor invited the authors.").count(), 1);
        assert!(answer.contains("The correction applied to both versions."));
        assert!(answer.ends_with(INCOMPLETE));
    }

    #[test]
    fn excerpt_keeps_the_source_qualifier_and_rejects_truncated_tails() {
        let source = "Published online 26 July 2024\nThe committee acted in a private capacity, not as the publisher. It was reported that the";
        assert!(whole_excerpt(source, "Published online 26 July 2024", None));
        assert!(whole_excerpt(
            source,
            "The committee acted in a private capacity, not as the publisher.",
            None
        ));
        assert!(!whole_excerpt(source, "as the publisher.", None));
        assert!(!whole_excerpt(source, "It was reported that the", None));
    }

    #[test]
    fn prose_and_unknown_schema_fail_closed() {
        for text in [
            "The publisher made the correction.",
            r#"{"original":[],"changes":[],"details":[],"incomplete":false,"actor":"the publisher"}"#,
            r#"{"original":[],"changes":[{"id":"S1","quote":"The publisher made the correction."}],"details":[],"incomplete":false}"#,
        ] {
            assert_eq!(render(text, &[]), NO_EXCERPTS);
        }
    }
}
