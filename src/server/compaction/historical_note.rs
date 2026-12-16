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

    /// The note for one reply, display-only. A recall request or a loop
    /// continuation gets the whole excerpt. Any other answer that continues the
    /// same source discussion (it cites the source and repeats a retained quoted
    /// line) gets only the paragraphs it left out: the tie between the quoted
    /// lines and the delivered passages, and the later qualifications (#1315).
    /// Quote-only, exact and format requests, and a question naming another
    /// source, get nothing.
    pub(in crate::server) fn for_reply(&self, question: &str, answer: &str, goal: &str) -> Option<String> {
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
        let quotes_it = self
            .excerpt
            .lines()
            .filter_map(|s| s.trim_start().strip_prefix("> "))
            .any(|s| !s.trim().is_empty() && answer.contains(s.trim()));
        if !quotes_it {
            return None;
        }
        if recall || continued {
            return Some(self.excerpt.clone());
        }
        // A verbatim request asks for the quotation alone.
        if words("verbatim") {
            return None;
        }
        let missing = self.missing_qualifications(answer);
        (!missing.is_empty()).then(|| missing.join("\n\n"))
    }

    /// The excerpt's paragraphs the answer does not repeat (whitespace-insensitive),
    /// other than quotations. A paragraph before the first quotation ties the
    /// quoted lines to what the fetch delivered; restoring one also restores
    /// that first quotation, so the tie never reads as covering the
    /// qualifications that follow. Later paragraphs are where the earlier reply
    /// recorded background examples and coverage limits. A paraphrase counts as
    /// missing, so the note can repeat a statement the answer made in other words.
    fn missing_qualifications(&self, answer: &str) -> Vec<&str> {
        let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let answer = squash(answer);
        let is_quote = |p: &str| p.lines().any(|l| l.trim_start().starts_with("> "));
        let missing = |p: &&str| !p.is_empty() && !answer.contains(&squash(p));
        let paragraphs: Vec<&str> = self.excerpt.split("\n\n").map(str::trim).collect();
        let Some(first) = paragraphs.iter().position(|p| is_quote(p)) else {
            return Vec::new();
        };
        let mut note: Vec<&str> = paragraphs[..first].iter().copied().filter(missing).collect();
        if !note.is_empty() {
            note.push(paragraphs[first]);
        }
        note.extend(
            paragraphs[first + 1..]
                .iter()
                .copied()
                .filter(|p| !is_quote(p))
                .filter(missing),
        );
        note
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// #1315 post-check: a follow-up answer that continues the source
    /// discussion but drops the recorded tie to the delivered passages, a
    /// background example or a coverage limit gets those paragraphs back as a
    /// labeled, display-only note.
    #[test]
    fn a_follow_up_that_drops_a_recorded_limit_gets_it_back() {
        let source = "https://archive.example/report";
        let background = "Background examples, not returned text: `Gate: South` is my own illustration.";
        let opening = "The page opening was unavailable, so these quotations do not cover the whole page.";
        let tie = format!("The tool returned selected passages from {source}.\n\nQuoted from those returned passages:");
        let quoted = "> Gate: North\n> Bay: Seven";
        let excerpt = format!("{tie}\n\n{quoted}\n\n{background}\n\n> Gate: West\n\n{opening}");
        let note = HistoricalNote {
            source,
            excerpt: excerpt.clone(),
        };
        let ask = "Which lines did that page give, and what was missing?";
        let reply = |extra: &str| format!("{source} gave Gate: North and Bay: Seven.{extra}");
        // Everything dropped: the tie comes back with the quotation it covers,
        // then both qualifications, in order; later quotations are not repeated.
        assert_eq!(
            note.for_reply(ask, &reply(""), "").as_deref(),
            Some(format!("{tie}\n\n{quoted}\n\n{background}\n\n{opening}").as_str())
        );
        // The tie stated (whitespace-insensitive): only the qualifications come back.
        let flat_tie = tie.replace("\n\n", " ").replace(' ', "  \n");
        assert_eq!(
            note.for_reply(ask, &reply(&format!(" {flat_tie}")), "").as_deref(),
            Some(format!("{background}\n\n{opening}").as_str())
        );
        // The tie and one qualification stated: only the other comes back.
        let spaced = background.replace(' ', "  \n");
        assert_eq!(
            note.for_reply(ask, &reply(&format!(" {flat_tie} {spaced}")), "")
                .as_deref(),
            Some(opening)
        );
        // Half the tie stated: the other half returns with its quotation.
        let first_half = format!("The tool returned selected passages from {source}.");
        assert_eq!(
            note.for_reply(ask, &reply(&format!(" {first_half} {background} {opening}")), "")
                .as_deref(),
            Some(format!("Quoted from those returned passages:\n\n{quoted}").as_str())
        );
        // All stated: nothing to add.
        assert!(note
            .for_reply(ask, &reply(&format!(" {flat_tie} {background} {opening}")), "")
            .is_none());
        // A paraphrase counts as missing.
        let paraphrased = reply(" The opening of the page was not available.");
        assert!(note.for_reply(ask, &paraphrased, "").unwrap().ends_with(opening));
        // Quote-only, verbatim and format requests, another source, an answer that
        // quotes nothing retained or cites another source: no note.
        for skipped in [
            "Give only the quoted lines.",
            "Answer as JSON.",
            "Return them in CSV format.",
            "Repeat that passage verbatim.",
            "Just the lines, nothing else.",
            "Compare with https://other.example/page.",
        ] {
            assert!(note.for_reply(skipped, &reply(""), "").is_none(), "{skipped}");
        }
        assert!(note.for_reply(ask, &format!("{source} had other lines."), "").is_none());
        assert!(note
            .for_reply(ask, &reply("").replace(source, "https://other.example/page"), "")
            .is_none());
        // A recall request still gets the whole excerpt, unchanged.
        let recall = "Repeat the earlier quoted source passage with its coverage.";
        assert_eq!(
            note.for_reply(recall, &reply(""), "").as_deref(),
            Some(excerpt.as_str())
        );
    }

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
        assert_eq!(note.for_reply(prompt, &answer, "").as_deref(), Some(excerpt.as_str()));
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
            "Repeat the earlier quoted passage from https://other.example/item.",
        ] {
            assert!(note.for_reply(excluded, &answer, "").is_none());
        }
        // An answer that quotes and cites the source outside a recall request
        // gets what it left out: here the tie, its quotation and the limit.
        assert_eq!(
            note.for_reply("How does wind form?", &answer, "").as_deref(),
            Some(excerpt.as_str())
        );
        let tied = format!("Earlier selections from {source}. Recorded wind.");
        assert_eq!(
            note.for_reply("How does wind form?", &tied, "").as_deref(),
            Some("The opening was missing.")
        );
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
