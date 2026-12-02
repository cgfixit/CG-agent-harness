//! #772 phase 4 trial settings: which turns are offered web tools
//! (`web.tool_offer`, moved here from #941) and typed evidence selection
//! (`web.typed_selection`). Both ship as before: every eligible turn is offered
//! tools, and listings carry no candidate ids.
//!
//! Typed selection gives each URL a turn's search listings return a
//! server-issued candidate id. The model answers a listing with `web_select`:
//! `read` one candidate, `skip` one, or `insufficient_signal`, which ends web
//! use for the turn so it answers with what it has. Only the server resolves
//! an id; an unknown, stale or invented one dispatches nothing.
use serde::Deserialize;
use serde_json::{json, Value};

use super::web_policy::error;
use crate::common::errors::{HarnessError, Result};

/// `web.tool_offer`, restart-only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub enum ToolOffer {
    /// Every turn the web mode allows is offered web tools (shipped).
    #[default]
    Always,
    /// A typed chat turn is offered them only when it could use them
    /// (`could_use_web`); `/loop` and goal turns always are.
    WhenAsked,
}

impl std::str::FromStr for ToolOffer {
    type Err = HarnessError;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "always" => Ok(Self::Always),
            "when_asked" => Ok(Self::WhenAsked),
            _ => Err(HarnessError::config("web.tool_offer must be always or when_asked")),
        }
    }
}

/// Whether a typed chat `message` could use web tools under `when_asked`:
/// it names an http(s) URL, asks for an outside source in words, or asks a
/// question. Mechanical by design (#941): a request phrased without any of
/// these is answered without tools under this setting.
pub fn could_use_web(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("http://")
        || lower.contains("https://")
        || message.contains('?')
        || super::chat_web::asks_for_outside_source(message)
}

pub(super) const REVIEW_LISTING: &str = "Use web_select with decision read and a candidate id when its title and snippet match a primary source the question needs. Read that source before repeating the search. If the listing is ambiguous or lacks the source, make one focused search for the missing detail. If further search cannot help, select insufficient_signal. A listing alone does not support a factual answer.";

pub(super) const SEARCHES_SPENT: &str = "No search attempts remain. If a read is available, use web_select to read a matching delivered candidate. You can skip a candidate or choose insufficient_signal if none can help. A listing alone does not support a factual answer.";

/// The `web_select` tool offered beside a listing when typed selection is on.
pub fn select_tool() -> Value {
    json!({"type":"function","function":{"name":"web_select","description":"Choose a candidate id from a delivered web_search listing or this active run's listed_candidates. Read a matching primary source before another search. Only choose read when the title and snippet identify a source relevant to a requested fact. If they are ambiguous, refine the search for a missing detail. decision read reads that one candidate's page; skip records that a candidate is not worth reading; insufficient_signal means no listed candidate can answer, which ends web use this turn: then answer with what you have and say what is missing. Plain chat ids expire after the turn. Loop ids expire with their run.","parameters":{"type":"object","properties":{"decision":{"type":"string","enum":["read","skip","insufficient_signal"]},"candidate":{"type":"string","maxLength":16}},"required":["decision"],"additionalProperties":false}}})
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Read,
    Skip,
    InsufficientSignal,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectArgs {
    pub decision: Decision,
    #[serde(default)]
    pub candidate: Option<String>,
}

impl SelectArgs {
    /// The JSON shape alone: a known decision, an optional string candidate
    /// and no other field. A batch holding a call that fails this is refused
    /// whole, before any of its calls runs.
    pub fn shape(args: &str) -> Result<Self> {
        serde_json::from_str(args).map_err(|_| error("WEB_TOOL_ARGUMENTS", "invalid selection arguments"))
    }

    /// The shape and what it must say: `read` and `skip` name one candidate,
    /// `insufficient_signal` names none. A well-shaped call that says
    /// otherwise fails alone, as an out-of-bound search or fetch argument does.
    pub fn parse(args: &str) -> Result<Self> {
        let parsed = Self::shape(args)?;
        match (parsed.decision, &parsed.candidate) {
            (Decision::InsufficientSignal, None) | (Decision::Read | Decision::Skip, Some(_)) => Ok(parsed),
            _ => Err(error(
                "WEB_TOOL_ARGUMENTS",
                "read and skip name one candidate; insufficient_signal names none",
            )),
        }
    }
}

/// Only IDs the model received can resolve. Loop entries keep a bounded suffix between turns.
#[derive(Clone, Debug, Default)]
pub struct Candidates {
    urls: Vec<(String, String)>,
}

impl Candidates {
    /// Add IDs before sizing the result. Only the delivered rows become selectable.
    pub fn label(&self, listing: &mut Value, loop_run: bool) {
        let Some(rows) = listing["results"].as_array_mut() else {
            return;
        };
        let mut next = self.urls.len() + 1;
        for row in rows {
            if row["url"]
                .as_str()
                .is_some_and(|raw| super::web_policy::canonical_url(raw).is_ok())
            {
                // Run-level IDs must not alias a different run's first row.
                row["candidate"] = if loop_run {
                    json!(crate::common::random_urlsafe(12))
                } else {
                    json!(format!("c{next}"))
                };
                next += 1;
            }
        }
        if next > self.urls.len() + 1 {
            listing["next_step"] = json!(REVIEW_LISTING);
        }
    }

    /// Remember only the IDs in the listing the model receives.
    pub fn remember(&mut self, listing: &Value) -> bool {
        let before = self.urls.len();
        for row in listing["results"].as_array().into_iter().flatten() {
            if let (Some(id), Some(url)) = (
                row["candidate"].as_str(),
                row["url"]
                    .as_str()
                    .and_then(|raw| super::web_policy::canonical_url(raw).ok()),
            ) {
                if !self.urls.iter().any(|(old, _)| old == id) {
                    self.urls.push((id.to_owned(), url.to_string()));
                }
            }
        }
        self.urls.len() != before
    }

    /// Keep only the newest bindings between turns. A retained ID never changes target.
    pub fn keep_latest(&mut self, max: usize) {
        self.urls.drain(..self.urls.len().saturating_sub(max));
    }

    pub fn entries(&self) -> &[(String, String)] {
        &self.urls
    }

    /// The URL a candidate id names, or `WEB_CANDIDATE_UNKNOWN`.
    pub fn resolve(&self, id: &str) -> Result<&str> {
        self.urls.iter().find(|(issued, _)| issued == id).map(|(_, url)| url.as_str()).ok_or_else(|| {
            error(
                "WEB_CANDIDATE_UNKNOWN",
                "unknown candidate id; nothing was read. Use an id from a delivered listing for this turn or active run",
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_url_a_question_or_an_outside_source_request_could_use_web() {
        for message in [
            "Reply with exactly this single word: Juniper.",
            "17 + 25",
            "Summarise our last exchange.",
        ] {
            assert!(!could_use_web(message), "{message}");
        }
        for message in [
            "What changed in the 2020 guidance?",
            "Read HTTPS://example.com/a",
            "Search the web for the retraction notice.",
        ] {
            assert!(could_use_web(message), "{message}");
        }
    }

    #[test]
    fn tool_offer_parses_only_its_two_values() {
        assert_eq!("always".parse::<ToolOffer>().unwrap(), ToolOffer::Always);
        assert_eq!("when_asked".parse::<ToolOffer>().unwrap(), ToolOffer::WhenAsked);
        for bad in ["Always", "never", ""] {
            assert!(bad.parse::<ToolOffer>().is_err(), "{bad}");
        }
    }

    #[test]
    fn selection_arguments_name_a_candidate_exactly_when_the_decision_needs_one() {
        assert_eq!(
            SelectArgs::parse(r#"{"decision":"read","candidate":"c1"}"#)
                .unwrap()
                .decision,
            Decision::Read
        );
        assert!(SelectArgs::parse(r#"{"decision":"insufficient_signal"}"#).is_ok());
        for bad in [
            r#"{"decision":"read"}"#,
            r#"{"decision":"skip"}"#,
            r#"{"decision":"insufficient_signal","candidate":"c1"}"#,
            r#"{"decision":"fetch","candidate":"c1"}"#,
            r#"{"decision":"read","candidate":"c1","url":"https://example.com/"}"#,
        ] {
            assert_eq!(SelectArgs::parse(bad).unwrap_err().code, "WEB_TOOL_ARGUMENTS", "{bad}");
        }
        // Wrongly worded but well shaped: that call's failure, not the batch's.
        for worded in [
            r#"{"decision":"read"}"#,
            r#"{"decision":"skip"}"#,
            r#"{"decision":"insufficient_signal","candidate":"c1"}"#,
        ] {
            assert!(SelectArgs::shape(worded).is_ok(), "{worded}");
        }
        // Not the tool's shape at all: the whole batch is refused.
        for misshapen in [
            r#"{"decision":"fetch","candidate":"c1"}"#,
            r#"{"decision":"read","candidate":"c1","url":"https://example.com/"}"#,
            r#"{"decision":"read","candidate":7}"#,
            "[]",
            "",
        ] {
            assert_eq!(
                SelectArgs::shape(misshapen).unwrap_err().code,
                "WEB_TOOL_ARGUMENTS",
                "{misshapen}"
            );
        }
    }

    #[test]
    fn loop_ids_survive_a_bounded_carry_without_rebinding_between_runs() {
        let listing = json!({"results":[{"url":"https://example.com/one"},{"url":"https://example.com/two"}]});
        let mut first = Candidates::default();
        let mut delivered = listing.clone();
        first.label(&mut delivered, true);
        first.remember(&delivered);
        let old = delivered["results"][0]["candidate"].as_str().unwrap();
        let kept = delivered["results"][1]["candidate"].as_str().unwrap();
        first.keep_latest(1);
        assert!(first.resolve(old).is_err());
        assert_eq!(first.resolve(kept).unwrap(), "https://example.com/two");

        let mut other = Candidates::default();
        let mut next = listing;
        other.label(&mut next, true);
        other.remember(&next);
        assert!(other.resolve(kept).is_err());
    }

    #[test]
    fn only_ids_a_listing_gave_resolve_and_each_names_its_own_row() {
        let mut candidates = Candidates::default();
        let mut first =
            json!({"results":[{"url":"https://a.example/x"},{"url":"not a url"},{"url":"HTTPS://B.example/y"}]});
        let mut second = json!({"results":[{"url":"https://c.example/z"}]});
        candidates.label(&mut first, false);
        assert!(candidates.resolve("c1").is_err(), "a row sized out is never selectable");
        assert!(candidates.remember(&first));
        candidates.label(&mut second, false);
        assert!(candidates.remember(&second));
        assert_eq!(first["results"][0]["candidate"], "c1");
        assert!(
            first["results"][1].get("candidate").is_none(),
            "an unreadable row gets no id"
        );
        assert_eq!(first["results"][2]["candidate"], "c2");
        assert_eq!(second["results"][0]["candidate"], "c3");
        assert_eq!(candidates.resolve("c2").unwrap(), "https://b.example/y");
        for unknown in ["c4", "c0", "C1", "", "https://a.example/x"] {
            assert_eq!(
                candidates.resolve(unknown).unwrap_err().code,
                "WEB_CANDIDATE_UNKNOWN",
                "{unknown}"
            );
        }
    }
}
