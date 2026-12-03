//! Display-only attribution for a retained quotation. No page access or model input.
use super::{summary_slot, QUOTE_CONTEXT_LABEL, SUMMARY_TURN_MAX_CHARS};
use crate::server::{sessions::Session, web_policy::Policy};
use regex::Regex;
use std::sync::OnceLock;

pub(in crate::server) struct HistoricalNote<'a> {
    source: &'a str,
    excerpt: String,
}

fn source_urls() -> &'static Regex {
    static URL: OnceLock<Regex> = OnceLock::new();
    URL.get_or_init(|| Regex::new(r#"https?://[^\s<>"`]+"#).expect("static URL delimiters"))
}

// A sentence can close with punctuation; never strip part of a different path.
fn same_url(raw: &str, target: &str) -> bool {
    raw == target || raw.strip_suffix(['.', ',']) == Some(target)
}

fn matches_source(text: &str, target: &str, required: bool) -> bool {
    let mut seen = false;
    for m in source_urls().find_iter(text) {
        let raw = m.as_str();
        if !same_url(raw, target) {
            return false;
        }
        seen = true;
    }
    seen || !required
}

// Server-run loops persist their short label. Browser-driven loops persist the full prompt.
fn is_loop_continuation(question: &str, goal: &str) -> bool {
    let Some((index, framed)) = question.strip_prefix("Loop turn ").and_then(|s| s.split_once(" of ")) else {
        return false;
    };
    let Some((limit, _)) = framed.split_once('.') else {
        return false;
    };
    let Ok(turn) = index.parse::<u64>() else { return false };
    let total = match limit {
        "unlimited" => None,
        n => match n.parse::<u64>() {
            Ok(n) => Some(n),
            Err(_) => return false,
        },
    };
    question == crate::server::loop_runner::loop_turn_stored(turn, total)
        || question == crate::server::loop_runner::loop_turn_prompt(turn, total, goal)
}

impl<'a> HistoricalNote<'a> {
    /// Called on the blocking pool. Consult the current block list only after a
    /// source-specific saved excerpt is found. A historical read grants no new access.
    pub(in crate::server) fn from_session(
        session: &'a Session,
        owner: &str,
        policy: impl FnOnce() -> Option<Policy>,
    ) -> Option<Self> {
        if session.owner.as_deref() != Some(owner) || session.compactions == 0 {
            return None;
        }
        let slot = summary_slot(&session.messages)?;
        let (_, encoded) = session.messages[slot].text.rsplit_once(QUOTE_CONTEXT_LABEL)?;
        let excerpt: String = serde_json::from_str(encoded.trim()).ok()?;
        if excerpt.chars().count() > SUMMARY_TURN_MAX_CHARS
            || !excerpt.lines().any(|line| line.trim_start().starts_with("> "))
        {
            return None;
        }
        let first = source_urls().find(&excerpt)?.as_str();
        let mut matches = session
            .web_sources
            .iter()
            .filter(|s| s.tool == "web_fetch" && s.reads > 0 && s.delivered_chars > 0 && same_url(first, &s.target));
        let source = matches.next()?.target.as_str();
        if matches.next().is_some() || !matches_source(&excerpt, source, true) || policy()?.blocks_request(source) {
            return None;
        }
        Some(Self { source, excerpt })
    }

    pub(in crate::server) fn for_reply(&self, question: &str, answer: &str, goal: &str) -> Option<&str> {
        let continued = matches_source(goal, self.source, true) && is_loop_continuation(question, goal);
        // Generated loop framing restricts the turn count. The operator's stored
        // goal, rather than that framing, owns any requested answer format.
        let q = if continued { goal } else { question }.to_ascii_lowercase();
        let words = |needle: &str| q.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == needle);
        if ["only", "exactly", "just", "omit", "exclude", "format", "json", "csv"]
            .iter()
            .any(|w| words(w))
            || q.contains("nothing else")
            || q.contains("no note")
            || q.contains("without commentary")
            || !matches_source(question, self.source, false)
            || !matches_source(answer, self.source, true)
        {
            return None;
        }
        let recall = (words("earlier") || words("previous") || words("previously"))
            && (words("source") || words("passage") || words("fetched"))
            && (words("quoted") || words("quote") || words("quotations") || words("verbatim"))
            && [
                "source",
                "background",
                "context",
                "coverage",
                "attribution",
                "distinguish",
            ]
            .iter()
            .any(|w| words(w));
        if !(recall || continued) {
            return None;
        }
        self.excerpt
            .lines()
            .filter_map(|s| s.trim_start().strip_prefix("> "))
            .any(|s| !s.trim().is_empty() && answer.contains(s.trim()))
            .then_some(&self.excerpt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn historical_source_display_requires_the_owned_retained_read() {
        let source = "https://archive.example/note";
        let excerpt = format!("Earlier selections from {source}.\n\n> Recorded wind.\n\nThe opening was missing.");
        let summary = format!(
            "{}summary{QUOTE_CONTEXT_LABEL}{}",
            super::super::COMPACT_PREFIX,
            json!(excerpt)
        );
        let mut session: Session = serde_json::from_value(json!({
            "session_id": "example", "owner": "reader", "compactions": 1,
            "messages": [{"role":"user", "text":"Review wind"}, {"role":"assistant", "text":summary}],
            "web_sources": [{"tool":"web_fetch", "target":source, "reads":1, "delivered_chars":44}]
        }))
        .unwrap();
        let policy = || Policy::parse(br#"{"version":1,"rules":[]}"#, 10).ok();
        assert!(policy().unwrap().authorize(source, None).is_err());
        let note = HistoricalNote::from_session(&session, "reader", policy).unwrap();
        let prompt = "Repeat the earlier quoted source passage.";
        let answer = format!("Recorded wind. {source}");
        assert_eq!(note.for_reply(prompt, &answer, ""), Some(excerpt.as_str()));
        let goal = format!("Review wind from {source}.");
        assert!(note
            .for_reply(
                &crate::server::loop_runner::loop_turn_prompt(1, Some(1), &goal),
                &answer,
                &goal
            )
            .is_some());
        assert!(note.for_reply("Loop turn 1 of 1.", &answer, &goal).is_some());
        for excluded in [
            "Repeat only the earlier quoted source passage.",
            "Return the earlier quoted source as JSON.",
            "Repeat the earlier quoted passage verbatim.",
            "How does wind form?",
            "Repeat the earlier quoted passage from https://other.example/item.",
        ] {
            assert!(note.for_reply(excluded, &answer, "").is_none());
        }
        assert!(note
            .for_reply(prompt, &answer.replace(source, "https://archive.example/note2"), "")
            .is_none());
        assert!(note
            .for_reply(prompt, &format!("Another reading. {source}"), "")
            .is_none());
        assert!(HistoricalNote::from_session(&session, "other", policy).is_none());
        assert!(HistoricalNote::from_session(&session, "reader", || None).is_none());
        assert!(HistoricalNote::from_session(&session, "reader", || {
            let mut p = policy()?;
            p.blocked.push(Policy::block_rule(source).unwrap());
            Some(p)
        })
        .is_none());
        session.web_sources.clear();
        assert!(HistoricalNote::from_session(&session, "reader", policy).is_none());
    }
}
