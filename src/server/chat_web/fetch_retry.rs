//! A refused passage query can be retried once, in a later model round.
use super::{error, FetchArgs, Result};
use crate::common::errors::HarnessError;
use crate::server::schemas::MAX_WEB_QUERY_LEN;
use std::collections::{hash_map::Entry, HashMap};

#[derive(Default)]
pub(super) struct RefusedQueries {
    // Exact URL, original focus and refresh. None means the offer was consumed.
    offered: HashMap<(String, String, Option<bool>), Option<usize>>,
}

impl RefusedQueries {
    pub(super) fn offered_in(&self, round: usize) -> bool {
        self.offered.values().any(|r| *r == Some(round))
    }

    pub(super) fn retry(&mut self, raw: &str, round: usize, refusal: HarnessError) -> Result<FetchArgs> {
        let Ok(mut request) = serde_json::from_str::<FetchArgs>(raw) else {
            return Err(refusal);
        };
        let Some(query) = request.query.take() else {
            return Err(refusal);
        };
        if query.trim().is_empty() || query.chars().count() <= MAX_WEB_QUERY_LEN {
            return Err(refusal);
        }
        match self.offered.entry((request.url.clone(), query, request.refresh)) {
            Entry::Vacant(entry) => {
                entry.insert(Some(round));
                Err(error("WEB_TOOL_ARGUMENTS", "fetch query exceeds 200 characters. Use a shorter query on the same URL; repeating the same request in a later round uses a shortened focus."))
            }
            Entry::Occupied(mut entry) if entry.get().is_some_and(|r| r < round) => {
                // Keep the trailing subquestion when the model prefixes it with article context.
                let query = entry.key().1.trim();
                let tail = crate::common::tail_chars(query, MAX_WEB_QUERY_LEN);
                let focus = if tail.len() == query.len() {
                    tail
                } else {
                    tail.split_once(char::is_whitespace)
                        .map(|(_, words)| words.trim())
                        .filter(|words| !words.is_empty())
                        .unwrap_or(tail)
                };
                request.query = Some(focus.to_owned());
                entry.insert(None);
                Ok(request)
            }
            Entry::Occupied(_) => Err(refusal),
        }
    }
}
