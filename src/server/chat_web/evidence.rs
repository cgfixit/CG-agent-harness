//! Active-goal references reuse the existing authorized cache, never a second corpus.
mod revision_passages;
use revision_passages::{set_receipts, RevisionPassages};
use serde_json::{json, Value};

use crate::common::{
    audit::Audit,
    errors::{HarnessError, Result},
};
use crate::server::{
    web_index::{passages, retrieve, Passage},
    web_policy::{canonical_url, error, Policy},
    web_research::Answer,
    web_search::{run_web_cpu, Page, RedirectStep, WebTool},
};

#[derive(Clone, Debug)]
pub(crate) struct Receipt {
    pub url: String,
    pub content_hash: String,
    passages: Vec<RetainedPassage>,
}

#[derive(Clone, Debug)]
struct RetainedPassage {
    id: String,
    start: usize,
    end: usize,
    best_rank: usize,
    anchor: bool,
    listing_id: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RunEvidence {
    pub receipts: Vec<Receipt>,
    pub(super) revision_passages: RevisionPassages,
    pub queries: Vec<String>,
    pub packet: Option<Value>,
    /// Exact URLs this run's search listings returned, when
    /// `web.search.result_reads` is on. They end with the run.
    pub granted: Vec<String>,
    /// Delivered listing references only. Each read still requires current authorization.
    pub candidates: crate::server::web_select::Candidates,
    /// Canonical URLs this run's delivered listings returned, latest last
    /// (#1346). Provenance only: a later turn's read of one is listed, not
    /// composed (#901), and still needs the URL policy or a grant. A grant
    /// holds at most `max_urls`; this keeps listings the grant did not.
    pub listed: Vec<String>,
    /// Reads that failed in a way every later read repeats, latest last
    /// (#1346). A later read of one in this run gets the failure again and
    /// sends nothing.
    refused: Vec<Refusal>,
}

#[derive(Clone, Debug)]
struct Refusal {
    /// Canonical URL.
    url: String,
    failure: HarnessError,
    /// Whether the Firecrawl fallback was on for the read that failed.
    fallback_on: bool,
}

/// The most listed URLs a run keeps for provenance: a few full listings.
const MAX_LISTED: usize = 64;
/// The most refused reads a run remembers; the oldest is forgotten first.
const MAX_REFUSED: usize = 32;

impl RunEvidence {
    /// What a browser loop may carry: what was read, never a search grant.
    pub(crate) fn receipts_only(self) -> Self {
        Self {
            receipts: self.receipts,
            queries: self.queries,
            packet: self.packet,
            ..Self::default()
        }
    }

    pub(crate) fn has_revision_passages(&self, goal: &str) -> bool {
        !self.receipts.is_empty() && Comparison::for_goal(goal).is_some_and(Comparison::uses_verbatim_answer)
    }

    pub(super) fn remember(&mut self, delivered: &[Passage], comparison: Option<Comparison<'_>>) {
        let Some(first) = delivered.first() else { return };
        // Both lists are kept in recency order and evicted from the front. A
        // page or passage delivered again moves to the back, as a new one
        // does: left in its first slot, the passage a run had just been
        // handed twice was the first one dropped.
        let known = self
            .receipts
            .iter()
            .position(|r| r.url == first.url && r.content_hash == first.content_hash);
        let receipt = match known {
            Some(index) => self.receipts.remove(index),
            None => {
                self.receipts.retain(|r| r.url != first.url);
                Receipt {
                    url: first.url.clone(),
                    content_hash: first.content_hash.clone(),
                    passages: Vec::new(),
                }
            }
        };
        self.receipts.push(receipt);
        if self.receipts.len() > 9 {
            self.receipts.remove(0);
        }
        let receipt = self.receipts.last_mut().expect("the receipt was just pushed");
        let event = comparison.and_then(|c| c.event).map(str::to_ascii_lowercase);
        let anchors: Vec<_> = comparison
            .into_iter()
            .flat_map(|_| comparison_anchors(delivered, event.as_deref()))
            .map(|passage| &passage.id)
            .collect();
        let mut anchor_count = receipt.passages.iter().filter(|p| p.anchor).count();
        for (rank, passage) in delivered.iter().enumerate() {
            let wanted_anchor = anchors.contains(&&passage.id)
                || comparison.is_some_and(|c| c.disclosure && c.publication_notice && c.event.is_none())
                    && (passage.text.chars().count() <= super::revision_answer::MAX_EXCERPT_CHARS
                        || describes_capacity(&passage.text))
                    && super::revision_answer::mentions_collaboration(&passage.text.to_ascii_lowercase());
            let mut saved = match receipt.passages.iter().position(|p| p.id == passage.id) {
                Some(index) => receipt.passages.remove(index),
                None => RetainedPassage {
                    id: passage.id.clone(),
                    start: passage.start,
                    end: passage.end,
                    best_rank: rank,
                    anchor: false,
                    listing_id: compact_listing_id(passage),
                },
            };
            saved.best_rank = saved.best_rank.min(rank);
            if !saved.anchor && wanted_anchor && anchor_count < 2 {
                saved.anchor = true;
                anchor_count += 1;
            }
            receipt.passages.push(saved);
        }
        if comparison.is_some() && event.is_none() {
            // A later low-ranked result should not replace an earlier focus.
            receipt.passages.sort_by_key(|p| (!p.anchor, p.best_rank, p.start));
            receipt.passages.truncate(3);
        } else {
            // Only compact, whole numbered headers can exceed the normal
            // three-passage window. A mixed selection keeps the usual limit.
            let limit = if receipt.passages.iter().all(|p| p.listing_id) {
                MAX_LIST_IDS
            } else {
                3
            };
            while receipt.passages.len() > limit {
                let oldest = receipt.passages.iter().position(|p| !p.anchor).unwrap();
                receipt.passages.remove(oldest);
            }
        }
    }

    /// Remembers a failed read of `url` when every later read would fail the
    /// same way: the site's answer repeats (`web_firecrawl::repeats`), and so
    /// does the Firecrawl fallback's when one ran. A fallback that may clear,
    /// such as a spent hourly cap or quota, keeps the URL readable. Returns
    /// whether it was remembered.
    pub(super) fn refused(&mut self, url: &str, failure: &HarnessError, fallback_on: bool) -> bool {
        use crate::server::web_firecrawl::repeats;
        let status = |key: &str| failure.details.get(key).and_then(Value::as_u64);
        let fallback = failure.details.get("fallback").and_then(Value::as_str);
        if !repeats(&failure.code, status("status"))
            || fallback.is_some_and(|code| !repeats(code, status("fallback_status")))
        {
            return false;
        }
        self.refused.retain(|known| known.url != url);
        self.refused.push(Refusal {
            url: url.to_string(),
            failure: failure.clone(),
            fallback_on,
        });
        let excess = self.refused.len().saturating_sub(MAX_REFUSED);
        self.refused.drain(..excess);
        true
    }

    /// The failure a read of `url` already got in this run, when a read now
    /// would repeat it. A read refused while the Firecrawl fallback was off is
    /// read again once it is on: the fallback may read what the site refused.
    pub(super) fn refusal(&self, url: &str, fallback_on: bool) -> Option<HarnessError> {
        self.refused
            .iter()
            .find(|known| known.url == url && (known.fallback_on || !fallback_on))
            .map(|known| known.failure.clone())
    }

    /// Records a delivered listing's URLs; one listed again moves to the back.
    pub(super) fn listed(&mut self, urls: impl IntoIterator<Item = String>) {
        for url in urls {
            self.listed.retain(|known| *known != url);
            self.listed.push(url);
        }
        let excess = self.listed.len().saturating_sub(MAX_LISTED);
        self.listed.drain(..excess);
    }

    pub fn searched(&mut self, query: &str) {
        if !self.queries.iter().any(|q| q == query) {
            self.queries.push(query.into());
            if self.queries.len() > 16 {
                self.queries.remove(0);
            }
        }
    }

    pub fn restore(&self, web: &WebTool) -> Result<(Vec<Passage>, Option<Value>)> {
        let policy = web.require_enabled(true)?;
        let mut anchors = Vec::new();
        let mut evidence = Vec::new();
        for receipt in &self.receipts {
            if let Ok(page) = web.read_page(&web.cache_path(&receipt.url), None) {
                if page.content_hash == receipt.content_hash && fresh(page.fetched_at, web.limits.stale_seconds) {
                    let available = passages(&page, &policy);
                    let mut saved_passages: Vec<_> = receipt.passages.iter().collect();
                    saved_passages.sort_by_key(|saved| saved.start);
                    for saved in saved_passages {
                        let passage = available.iter().find(|p| p.id == saved.id).cloned().or_else(|| {
                            source_span(&page.text, &available, saved.start, saved.end).filter(|p| p.id == saved.id)
                        });
                        if let Some(passage) = passage {
                            if saved.anchor {
                                anchors.push(passage);
                            } else {
                                evidence.push(passage);
                            }
                        }
                    }
                }
            }
        }
        anchors.append(&mut evidence);
        let evidence = anchors;
        let packet = self
            .packet
            .as_ref()
            .filter(|_| !evidence.is_empty())
            .and_then(|packet| Answer::parse(&packet.to_string(), &evidence).ok())
            .and_then(|(answer, _)| serde_json::to_value(answer).ok());
        Ok((evidence, packet))
    }
}

pub(super) fn fresh(fetched_at: f64, stale_seconds: u64) -> bool {
    let age = crate::common::now_ts() - fetched_at;
    age >= 0.0 && age <= stale_seconds as f64
}

#[derive(Clone, Copy)]
pub(super) struct Comparison<'a> {
    event: Option<&'a str>,
    publication_notice: bool,
    disclosure: bool,
    issue_date: bool,
    original_funder_role: bool,
}

impl<'a> Comparison<'a> {
    pub(super) fn uses_verbatim_answer(self) -> bool {
        self.publication_notice && self.event.is_none()
    }

    pub(super) fn for_goal(goal: &'a str) -> Option<Self> {
        let lower = goal.to_ascii_lowercase();
        let publication_notice = ["addendum", "later add", "correction", "corrected", "retract"]
            .iter()
            .any(|phrase| lower.contains(phrase));
        let revision = publication_notice || lower.contains("revis") || lower.contains("supersed");
        if !(revision || lower.contains("original") && lower.contains("updat")) {
            return None;
        }
        static EVENT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(
                r"(?i)\b(?:what|which) (?:probability|chance|likelihood)\b[^?!.]{0,100}?\b(?:of|for|to) (?:an? |the )?([^,;?.]{3,100})",
            )
            .expect("probability question pattern")
        });
        static ISSUE_DATE_REQUEST: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"\bissue[ -]+dates?\b").expect("issue date request"));
        let event = EVENT.captures(goal).and_then(|m| m.get(1)).map(|m| m.as_str().trim());
        Some(Self {
            event,
            publication_notice,
            disclosure: super::revision_answer::requests_disclosure(goal),
            issue_date: publication_notice && event.is_none() && ISSUE_DATE_REQUEST.is_match(&lower),
            original_funder_role: publication_notice
                && event.is_none()
                && lower.contains("original")
                && lower
                    .split(|c: char| !c.is_ascii_alphabetic())
                    .any(|word| matches!(word, "funder" | "funders"))
                && lower
                    .split(|c: char| !c.is_ascii_alphabetic())
                    .any(|word| matches!(word, "role" | "roles")),
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct Query<'a> {
    pub focus: &'a str,
    pub comparison: Option<Comparison<'a>>,
    pub listing: Option<(&'a str, &'a [Passage])>,
}

impl<'a> From<&'a str> for Query<'a> {
    fn from(focus: &'a str) -> Self {
        Self {
            focus,
            comparison: None,
            listing: None,
        }
    }
}

impl<'a> From<&Query<'a>> for Query<'a> {
    fn from(query: &Query<'a>) -> Self {
        *query
    }
}

fn has_publication_date(passage: &Passage) -> bool {
    passage.text.lines().any(is_publication_date_line)
}

const MONTH: &str = r"(?:jan(?:uary)?|feb(?:ruary)?|mar(?:ch)?|apr(?:il)?|may|jun(?:e)?|jul(?:y)?|aug(?:ust)?|sep(?:t(?:ember)?)?|oct(?:ober)?|nov(?:ember)?|dec(?:ember)?)";
const DAY: &str = r"(?:0?[1-9]|[12][0-9]|3[01])";

pub(super) fn is_publication_date_line(line: &str) -> bool {
    use std::sync::LazyLock;
    static DATE: LazyLock<regex::Regex> = LazyLock::new(|| {
        let date = format!(
            r"(?:[12][0-9]{{3}}-[01][0-9]-[0-3][0-9]|{DAY} +{MONTH} +[12][0-9]{{3}}|{MONTH} +(?:{DAY},? +)?[12][0-9]{{3}})"
        );
        regex::Regex::new(&format!(
            r"(?im)^[# 	]*(?:(?:(?:first )?published(?: online)?|date published|publication date|release date|issued)[ :	]+{date}|{date}[. 	]*$|\. [12][0-9]{{3}} +{MONTH} +{DAY};[0-9])"
        ))
        .expect("publication date pattern")
    });
    DATE.is_match(line)
}

fn states_probability(passage: &Passage, event: &str) -> bool {
    static EXPRESSION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"\b[0-9]+(?:\.[0-9]+)?\s*(?:%|percent)\s*(?:chance|probability|likelihood|odds)\s+(?:of|for|to|that)\s+(?:an? |the )?",
        )
        .expect("quantified probability pattern")
    });
    // Bind the measure to the named event, even if a sentence also contains
    // other outcomes or interval probabilities.
    let text = passage.text.to_ascii_lowercase();
    EXPRESSION
        .find_iter(&text)
        .any(|measure| text[measure.end()..].starts_with(event))
}

// Only PMC's numbered journal issue and article history establish a collection as
// issue metadata. A collection date elsewhere may describe a sample or a deposit.
pub(super) fn journal_issue_line(text: &str) -> Option<regex::Match<'_>> {
    static ISSUE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        let year = r"[12][0-9]{3}";
        regex::Regex::new(&format!(r"(?im)^[ \t]*issue date[ \t:]+(?:{year} +{MONTH} +{DAY}|{DAY} +{MONTH} +{year}|{MONTH} +{DAY},? +{year}|{year}-(?:0[1-9]|1[0-2])-(?:0[1-9]|[12][0-9]|3[01]))[. \t\r]*$")).expect("journal issue date")
    });
    static NUMBERED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?m)^\. [^;\n]+;[0-9]+\([0-9]+\):[^\n]+doi: 10\.").expect("numbered journal citation")
    });
    static HISTORY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        let date = format!(r"[12][0-9]{{3}} +{MONTH} +{DAY}");
        regex::Regex::new(&format!(
            r"(?im)^[ \t]*(?:(?:received|revised|accepted) +{date}; +)*collection date +{date}\.[ \t\r]*$"
        ))
        .expect("journal collection history")
    });
    let mut explicit = ISSUE.find_iter(text);
    if let Some(line) = explicit.next() {
        return explicit
            .all(|m| m.as_str().trim() == line.as_str().trim())
            .then_some(line);
    }
    let notes = text.find("\nArticle notes")?;
    let identifier = text[notes..].find("\nPMCID: PMC")? + notes;
    if !NUMBERED.is_match(&text[..notes]) {
        return None;
    }
    let mut history = HISTORY.find_iter(&text[..identifier]).filter(|m| m.start() > notes);
    let line = history.next()?;
    history.next().is_none().then_some(line)
}

fn issue_date_passage<'a>(text: &str, available: &'a [Passage]) -> Option<&'a Passage> {
    let line = journal_issue_line(text)?;
    available
        .iter()
        .find(|p| p.start <= line.start() && line.end() <= p.end)
}

fn comparison_anchors<'a>(available: &'a [Passage], event: Option<&str>) -> impl Iterator<Item = &'a Passage> {
    let date = available.iter().find(|p| has_publication_date(p));
    let measure = event.and_then(|event| available.iter().find(|p| states_probability(p, event)));
    date.into_iter()
        .chain(measure.filter(|measure| date.is_none_or(|dated| dated.id != measure.id)))
}

fn starts_with_atx_heading(text: &str) -> bool {
    let text = text.trim_start();
    let level = text.bytes().take_while(|byte| *byte == b'#').count();
    (1..=6).contains(&level)
        && text
            .as_bytes()
            .get(level)
            .is_none_or(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
}

// A focused read of a dated revision can jump from an unfinished passage
// to an appendix. Use the third slot to continue the interrupted text.
fn continue_revision_passage(selected: &mut [Passage], available: &[Passage]) {
    let [date, primary, secondary] = selected else { return };
    if !has_publication_date(date) {
        return;
    }
    let position = |passage: &Passage| available.iter().position(|p| p.id == passage.id);
    let (Some(primary_index), Some(secondary_index)) = (position(primary), position(secondary)) else {
        return;
    };
    if primary_index.abs_diff(secondary_index) > 1 {
        let next_index = if primary_index < secondary_index {
            primary_index + 1
        } else {
            primary_index - 1
        };
        let next = &available[next_index];
        let (earlier, later) = if primary_index < secondary_index {
            (&*primary, next)
        } else {
            (next, &*primary)
        };
        let tail = earlier.text.trim_end_matches([' ', '\t', '\r']);
        if next.id != date.id
            && earlier.end == later.start
            && !tail.ends_with('\n')
            && !tail
                .trim_end_matches(['"', '\'', '”', '’', ')', ']'])
                .ends_with(['.', '!', '?'])
            && !starts_with_atx_heading(&later.text)
        {
            *secondary = next.clone();
        }
    }
}

// A requested relationship can fall across two retrieval chunks. Deliver its
// complete source sentence in one existing slot, with offsets bound to the cache.
fn sentence_passage(text: &str, available: &[Passage], start: usize, end: usize) -> Option<Passage> {
    source_span(text, available, start, end)
        .filter(|p| p.text.chars().count() <= super::revision_answer::MAX_EXCERPT_CHARS || describes_capacity(&p.text))
}

// A receipt always describes one contiguous piece of the original snapshot.
fn source_span(text: &str, available: &[Passage], start: usize, end: usize) -> Option<Passage> {
    let slice = text.get(start..end)?;
    if slice.is_empty() || slice.chars().count() > crate::server::retrieval_ranking::CHUNK_CHARS {
        return None;
    }
    let mut passage = available.iter().find(|p| p.start <= start && start < p.end)?.clone();
    passage.id =
        crate::common::sha256_hex(&format!("{}:{}:{start}:{end}", passage.url, passage.content_hash))[..20].into();
    passage.start = start;
    passage.end = end;
    passage.whole_lines = crate::server::web_index::whole_lines(text, start, end);
    passage.text = slice.into();
    Some(passage)
}

fn describes_capacity(sentence: &str) -> bool {
    let lower = sentence.to_ascii_lowercase();
    [
        "private capacity",
        "personal capacity",
        "independent capacity",
        "independent expert",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

fn contains_disclosure_request(text: &str) -> bool {
    text.split(['.', '!', '?', '\n']).any(|sentence| {
        let lower = sentence.to_ascii_lowercase();
        let words = || lower.split(|c: char| !c.is_alphabetic());
        words().any(|w| matches!(w, "asked" | "invited" | "requested"))
            && words().any(|w| matches!(w, "author" | "authors"))
            && (lower.contains("competing interests")
                || lower.contains("conflict of interest")
                || lower.contains("conflicts of interest")
                || words().any(|w| matches!(w, "disclosure" | "disclosures" | "declaration" | "declarations")))
    })
}

fn include_disclosure_sentence(selected: &mut Vec<Passage>, text: &str, available: &[Passage], reserved: usize) {
    let mut start = 0;
    let mut previous_sentence = 0;
    let mut capacity_start = None;
    for (offset, ch) in text.char_indices() {
        let end = offset + ch.len_utf8();
        if ch == '.' {
            let word = text[..offset].rsplit(|c: char| !c.is_alphabetic()).next().unwrap_or("");
            if word.chars().count() == 1 || matches!(word, "Dr" | "Mr" | "Mrs" | "Ms" | "Prof") {
                continue;
            }
        }
        if ch == '\n'
            || matches!(ch, '.' | '!' | '?') && (end == text.len() || text[end..].starts_with(char::is_whitespace))
        {
            let candidate = &text[start..end];
            let lower = candidate.to_ascii_lowercase();
            if super::revision_answer::mentions_collaboration(&lower)
                && lower.split_whitespace().any(|word| word == "with")
            {
                let trimmed = candidate.trim();
                let begin = start + candidate.len() - candidate.trim_start().len();
                if trimmed.chars().count() > super::revision_answer::MAX_EXCERPT_CHARS {
                    previous_sentence = begin;
                    start = end;
                    continue;
                }
                let finish = begin + trimmed.len();
                // A capacity qualifier often refers to the actor in its preceding sentence.
                // Retain that contiguous context when it fits in a single normal passage.
                let passage = capacity_start
                    .and_then(|from| sentence_passage(text, available, from, finish))
                    .or_else(|| sentence_passage(text, available, begin, finish));
                if let Some(passage) = passage {
                    // Never present a fragment as a complete quote.
                    if trimmed.ends_with(['.', '!', '?']) {
                        if selected.iter().any(|p| p.text.contains(&passage.text)) {
                            return;
                        }
                        if selected.len() < 3 {
                            selected.push(passage);
                        } else {
                            // Recover a distinct request to update disclosures when the ranked chunk repeats
                            // the relationship. Keep a ranked tail that names another collaboration.
                            let ranked = &selected[1];
                            if reserved < 2
                                && passage.start < ranked.start
                                && ranked.start <= begin
                                && finish <= ranked.end
                                && !super::revision_answer::mentions_relationship(
                                    &text[finish..ranked.end].to_ascii_lowercase(),
                                )
                            {
                                if let Some(lead) = available.iter().find(|p| {
                                    p.start <= passage.start
                                        && p.end == ranked.start
                                        && p.id != selected[0].id
                                        && contains_disclosure_request(&text[p.start..passage.start])
                                }) {
                                    selected[1] = lead.clone();
                                }
                            }
                            selected[2] = passage;
                        }
                        return;
                    }
                }
            }
            if ch == '\n' {
                capacity_start = None;
                previous_sentence = end;
            } else {
                if describes_capacity(candidate) {
                    capacity_start = Some(previous_sentence);
                }
                previous_sentence = start + candidate.len() - candidate.trim_start().len();
            }
            start = end;
        }
    }
}

// Journal disclosures sometimes state the funding source and its exact role
// in one paragraph far from the front-matter competing-interests declaration.
fn retain_original_funder_role(selected: &mut Vec<Passage>, text: &str, available: &[Passage], reserved: usize) {
    if available.first().is_none_or(super::revision_answer::notice_role) {
        return;
    }
    static DECLARATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?im)^[ \t]*(?:Funding:[ \t]*)?Funding for (?:this|the) (?:study|research|work) [^\r\n]+?\.[ \t]+(?:The )?funders? had no role in [^\r\n]+\.",
        )
        .expect("original journal funding declaration")
    });
    let mut matches = DECLARATION.find_iter(text);
    let Some(declaration) = matches.next().filter(|_| matches.next().is_none()) else {
        return;
    };
    let start = declaration.start();
    let end = declaration.end();
    let covers = |p: &Passage| p.start <= start && end <= p.end;
    if selected.iter().any(covers) {
        return;
    }
    let Some(passage) = available
        .iter()
        .find(|p| covers(p))
        .cloned()
        .or_else(|| sentence_passage(text, available, start, end))
    else {
        return;
    };
    if selected.len() < 3 {
        selected.push(passage);
    } else if let Some(slot) = selected
        .iter_mut()
        .skip(reserved.max(1))
        .rev()
        .find(|p| !p.text.to_ascii_lowercase().contains("competing interests"))
    {
        *slot = passage;
    }
}

/// The model may omit the requested field when shortening a search query.
/// Carry forward a request for the first title or any one title on each read.
fn listing_title_request(focus: &str, request: Option<&str>) -> bool {
    let focus = focus.to_ascii_lowercase();
    let mut words = focus
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty());
    if words.clone().any(|w| matches!(w, "title" | "titles")) {
        return words.any(|w| matches!(w, "result" | "results"));
    }
    // A paper's research results are different from its search listing.
    if !words.any(|w| w == "search") || words.next() != Some("results") {
        return false;
    }
    static FIRST_OR_ANY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)(?:^|[.!?;:\n])\s*(?:please\s+)?(?:give|show|return|name|quote|find)(?:\s+me)?\s+",
            r"(?:(?:one|any|an?|the\s+first)\s+(?:(?:article|paper|publication|study)\s+)?title\s+",
            r"(?:from|in|on)\s+(?:(?:these|the|those)\s+)?(?:search\s+)?results\s*(?:[.!?;]|$)",
            r"|(?:the\s+)?(?:(?:exact|complete)\s+)?first(?:\s+and\s+[a-z0-9]+)?\s+",
            r"(?:search\s+)?result\s+titles?\s*(?:[,.!?;]|$))",
        ))
        .expect("first or unspecified result title")
    });
    request.is_some_and(|text| FIRST_OR_ANY.is_match(text))
}

fn first_listing_entry(text: &str) -> Option<regex::Match<'_>> {
    static ENTRY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?im)^[ \t]*1[.)]?[ \t]*\r?\n\s*(?:cite[ \t]*\r?\n\s*|# +|title:[ \t]+)[^\r\n]+")
            .expect("numbered listing entry")
    });
    ENTRY.find(text)
}

const MAX_LIST_IDS: usize = 10;
static HEADER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?m)^[ \t]*\[([0-9]+)\][ \t]+arXiv:([0-9]{4}\.[0-9]{4,5})(?:v[0-9]+)?\b")
        .expect("numbered arXiv listing")
});

/// Only a request for the unfiltered prefix of a listing. Topic searches and
/// single-result lookups keep their usual ranking.
fn paper_request(question: &str) -> Option<(usize, bool)> {
    static FIRST: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // Match an affirmative request at the start of a clause. A mention
        // such as "skip the first five papers" must not replace a focused query.
        regex::Regex::new(concat!(
            r"(?i)(?:^|[.!?;:,\n])\s*(?:please\s+)?",
            r"(?:list|show(?:\s+me)?|give(?:\s+me)?|summarize|for|what\s+are)\s+",
            r"(?:the\s+)?first\s+([a-z]+|[0-9]{1,2})\s+(?:arxiv\s+)?",
            r"(?:papers|submissions|preprints|entries)(?:\s+(?:there|here|listed))?\s*(?:[,.:;!?]|$)",
        ))
        .expect("ordered paper request")
    });
    let request = FIRST.captures(question)?;
    let count = request.get(1)?.as_str().to_ascii_lowercase();
    let words = ["two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"];
    let count = count
        .parse()
        .ok()
        .or_else(|| words.iter().position(|&word| word == count).map(|i| i + 2))
        .filter(|&n| n >= 2)?;
    // An explicit IDs-only list can use short, independently verifiable headers.
    static IDS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^\s*(?:with\s+)?only\s+(?:their\s+)?arxiv\s+ids\s+in\s+order\s*(?:[.!?;]|$)")
            .expect("ordered ID request")
    });
    let clause = request.get(0)?;
    let ids_only = count <= MAX_LIST_IDS && clause.as_str().ends_with(',') && IDS.is_match(&question[clause.end()..]);
    Some((count, ids_only))
}

fn compact_listing_id(passage: &Passage) -> bool {
    passage.url.starts_with("https://arxiv.org/list/")
        && HEADER
            .find(&passage.text)
            .is_some_and(|m| m.start() == 0 && m.end() == passage.text.len())
}

/// Render only a complete, explicitly requested ID list. Use the same fitted
/// ranges that reached the model, including any reauthorized carryover.
pub(super) fn ordered_id_answer(question: &str, shown: &[Passage]) -> Option<String> {
    let (count, true) = paper_request(question)? else {
        return None;
    };
    let mut urls = super::operator_urls(question);
    let url = urls.next()?;
    if urls.any(|other| other != url) {
        return None;
    }
    let first = shown.first()?;
    let mut ids = vec![None; count];
    for passage in shown {
        if passage.url != url || passage.content_hash != first.content_hash || first.content_hash.is_empty() {
            return None;
        }
        if !compact_listing_id(passage) {
            continue;
        }
        let header = HEADER.captures(&passage.text)?;
        let index = header[1].parse::<usize>().ok()?.checked_sub(1)?;
        let id = header.get(2)?.as_str();
        let slot = ids.get_mut(index)?;
        if slot.is_some_and(|old| old != id) {
            return None;
        }
        *slot = Some(id);
    }
    let mut answer = String::new();
    let mut unique = std::collections::HashSet::new();
    for (index, id) in ids.into_iter().enumerate() {
        let id = id?;
        if !unique.insert(id) {
            return None;
        }
        answer.push_str(&format!("{}. {id}\n", index + 1));
    }
    Some(answer)
}

/// These formats need the complete answer and the passages before the first
/// visible byte. Other chat replies can stream as usual.
pub(super) enum AnswerFormat {
    Positions(PositionReport),
    SourceLine(String),
}

impl AnswerFormat {
    pub(super) fn requested(question: &str) -> Option<Self> {
        if let Some(report) = PositionReport::requested(question) {
            return Some(Self::Positions(report));
        }
        static LINE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?i)\b(?:one|single|same)[\s-]+line\b").expect("single line request")
        });
        static SUPPORT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"(?i)(?:\b(?:and|with|plus|include|by|list|give|cite)\s+|[+,|:]\s*)",
                r"(?:(?:the|each|every|both|all|its|a)\s+)?(?:supporting|source|evidence)\s+",
                r"(?:(?:source|page)\s+)?(?:urls?|links?)\b"
            ))
            .expect("source URL request")
        });
        if !LINE.is_match(question) {
            return None;
        }
        let topic = &question[..SUPPORT.find(question)?.start()];
        let last = topic.split_whitespace().next_back()?.to_ascii_lowercase();
        if matches!(last.as_str(), "not" | "never" | "without") || last.ends_with("n't") {
            return None;
        }
        let mut words = String::from(" ");
        for word in topic.split_whitespace().filter(|word| !word.contains("://")) {
            words.push_str(&word.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase());
            words.push(' ');
            if word.ends_with('?') {
                break;
            }
        }
        Some(Self::SourceLine(words))
    }

    pub(super) fn render(&self, reply: &str, shown: &[Passage]) -> Option<String> {
        match self {
            Self::Positions(report) => Some(report.render(shown).unwrap_or_else(|| {
                "I cannot verify the requested positions against a single consistent listing.".into()
            })),
            Self::SourceLine(question) => source_line(question, reply, shown),
        }
    }
}

fn source_line(question: &str, reply: &str, shown: &[Passage]) -> Option<String> {
    static LINKS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)[\s,;|:–—-]+(?:(?:supporting\s+)?(?:sources?(?:\s+urls?)?|urls?|links?)",
            r"(?:\s+for\s+(?P<subject>[^:]+))?\s*:?\s*)?",
            r"(?:\[(?:source|link|\d+)\])?[<(\[]?https?://\S+",
            r"(?:[\s,;|]+(?:and\s+)?(?:\[(?:source|link|\d+)\])?[<(\[]?https?://\S+)*$"
        ))
        .expect("compact list of source URLs")
    });
    let fields = shown.iter().flat_map(|page| {
        page.text[page.whole_lines.clone()].lines().filter_map(move |line| {
            let (name, value) = line.split_once(':')?;
            let name = name.trim().trim_start_matches("- ").trim_matches('*');
            Some((name.to_lowercase(), value, page.url.as_str()))
        })
    });
    let field = fields
        .clone()
        .map(|(name, _, _)| name)
        .filter(|name| !name.is_empty() && question.contains(&format!(" {name} ")))
        .max_by_key(String::len)?;
    let mut lines = reply.lines().filter(|line| !line.trim().is_empty());
    let mut first = lines.next()?.trim();
    if let Some(from) = first.strip_prefix("From ").and_then(|rest| rest.strip_suffix(':')) {
        if shown.iter().any(|page| page.url == from) {
            first = lines.next()?.trim();
        }
    }
    let mut answer = first.to_owned();
    if !first.contains("://") {
        if let Some(next) = lines.next() {
            answer.push(' ');
            answer.push_str(next.trim());
        }
    }
    fn claim_of<'a>(line: &'a str, field: &str) -> &'a str {
        // "Source for cabinet B (Red): <url>" says more than which link it is.
        let claim = LINKS
            .captures(line)
            .filter(|links| {
                links.name("subject").is_none_or(|subject| {
                    let subject = subject.as_str().trim().to_lowercase();
                    subject.strip_prefix("the ").unwrap_or(&subject) == field
                })
            })
            .and_then(|links| links.get(0))
            .map_or(line, |links| &line[..links.start()]);
        claim
            .split_once(':')
            .filter(|(name, _)| name.trim().trim_matches('*').to_lowercase() == field)
            .map_or(claim, |(_, value)| value)
            .trim_matches('*')
            .trim()
    }
    let claim = claim_of(&answer, &field);
    if claim.is_empty() || claim.contains("://") || claim.eq_ignore_ascii_case("unavailable") {
        return None;
    }
    let mut urls = Vec::new();
    for (name, value, url) in fields {
        if name == field && value.split_whitespace().eq(claim.split_whitespace()) && !urls.contains(&url) {
            urls.push(url);
        }
    }
    if urls.is_empty() {
        return None;
    }
    let mut line = format!("{} {}", claim, urls.join(" "));
    // The credit above covers more links and repeats of this value. Whatever
    // follows them is another value or a remark: keep it as written (#1547).
    for rest in lines.skip_while(|rest| {
        let rest = format!(" {}", rest.trim());
        let other = claim_of(&rest, &field);
        other.is_empty() || other == claim
    }) {
        line.push('\n');
        line.push_str(rest);
    }
    Some(line)
}

/// An explicit position report has a fixed output contract. Keep it separate
/// from retrieval intent: a query for a subset need not cover the report.
pub(super) struct PositionReport {
    url: String,
    count: usize,
}

impl PositionReport {
    pub(super) fn requested(question: &str) -> Option<Self> {
        static REPORT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"(?i)(?:^|[.!?;\n])\s*(?:please\s+)?(?:report|list|show)\s+positions\s+1\s+",
                r"(?:through|to)\s+([0-9]{1,2})\s+in order with (?:the )?arxiv ids? and titles?",
                r"(?: for each)?\s*[.!?]?\s*$"
            ))
            .expect("ordered position report")
        });
        let count = REPORT.captures(question)?[1].parse().ok()?;
        if !(2..=MAX_LIST_IDS).contains(&count) {
            return None;
        }
        // The provenance parser yields both spellings for a sentence-ending
        // period. A numbered listing request uses the punctuation-free one.
        let mut urls = super::operator_urls(question).filter(|url| !url.ends_with('.'));
        let url = urls.next()?;
        if !url.starts_with("https://arxiv.org/list/") || urls.any(|other| other != url) {
            return None;
        }
        Some(Self { url, count })
    }

    /// Only a whole delivered header and its own title can fill a slot.
    /// Never infer a position from the order of retrieval or the ID sequence.
    pub(super) fn render(&self, shown: &[Passage]) -> Option<String> {
        let first = shown.first()?;
        if first.content_hash.is_empty()
            || shown
                .iter()
                .any(|p| p.url != self.url || p.content_hash != first.content_hash)
        {
            return None;
        }
        let mut rows = vec![None; self.count];
        for passage in shown {
            for header in HEADER.captures_iter(&passage.text) {
                let Some(index) = header[1].parse::<usize>().ok().and_then(|n| n.checked_sub(1)) else {
                    continue;
                };
                let Some(slot) = rows.get_mut(index) else { continue };
                let rest = &passage.text[header.get(0)?.end()..];
                // A passage can end halfway through a title. Require its
                // terminating newline before treating it as a complete field.
                let Some(title) = rest
                    .split_inclusive('\n')
                    .skip(1)
                    .find(|line| !line.trim().is_empty())
                    .filter(|line| line.ends_with('\n'))
                    .and_then(|line| line.trim().strip_prefix("Title:"))
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                else {
                    continue;
                };
                let row = (header.get(2)?.as_str(), title);
                if slot.is_some_and(|old| old != row) {
                    return None;
                }
                *slot = Some(row);
            }
        }
        let mut unique = std::collections::HashSet::new();
        let mut answer = String::new();
        for (index, row) in rows.into_iter().enumerate() {
            let text = match row {
                Some((id, title)) if unique.insert(id) => format!("arXiv:{id} — {title}"),
                Some(_) => return None,
                None => "Gap — ID and title not verified in the delivered passages.".into(),
            };
            answer.push_str(&format!("{}. {text}\n", index + 1));
        }
        Some(answer)
    }
}

/// Resolve a bare ordinal ID lookup against the numbered listing.
/// Leave topic filters, comparisons and other fields to focused retrieval.
fn paper_id_position(focus: &str) -> Option<usize> {
    let focus = focus.trim().trim_end_matches(['?', '.']).to_ascii_lowercase();
    let words: Vec<_> = focus.split_whitespace().collect();
    let item = words
        .strip_suffix(&["arxiv", "id"])
        .or_else(|| words.strip_prefix(&["arxiv", "id", "of", "the"]))?;
    let [ordinal, "paper" | "submission" | "preprint" | "entry"] = item else {
        return None;
    };
    [
        "first", "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth", "ninth", "tenth",
    ]
    .iter()
    .position(|word| word == ordinal)
    .map(|i| i + 1)
}

/// Keep each ID with its own title and as much of its abstract as fits.
/// Validate the numbering from the start even for a single requested entry.
fn paper_passages(
    page: &Page,
    policy: &crate::server::web_policy::Policy,
    requested: std::ops::RangeInclusive<usize>,
    ids_only: bool,
    shown: &[String],
) -> Option<Vec<Passage>> {
    let mut headers = HEADER.captures_iter(&page.text).peekable();
    let available = passages(page, policy);
    let mut ids = std::collections::HashSet::new();
    let mut selected = Vec::new();
    for number in 1..=*requested.end() {
        let header = headers.next()?;
        if header[1].parse::<usize>().ok()? != number || !ids.insert(header.get(2)?.as_str()) {
            return None;
        }
        if !requested.contains(&number) {
            continue;
        }
        let start = header.get(0)?.start();
        let end = headers
            .peek()
            .and_then(|h| h.get(0))
            .map_or(page.text.len(), |h| h.start());
        let entry = &page.text[start..end];
        let mut prefix = crate::common::clip_chars(entry, crate::server::retrieval_ranking::CHUNK_CHARS);
        if prefix.len() < entry.len() {
            prefix.truncate(prefix.rfind(char::is_whitespace)?);
        }
        let title = entry.lines().skip(1).find(|line| !line.trim().is_empty())?;
        if !title.starts_with("Title:") || title["Title:".len()..].trim().is_empty() || !prefix.contains(title) {
            return None;
        }
        let end = if ids_only {
            header.get(0)?.end()
        } else {
            start + prefix.trim_end().len()
        };
        let passage = source_span(&page.text, &available, start, end)?;
        if !shown.contains(&passage.id) {
            selected.push(passage);
            if selected.len() == 3 {
                break;
            }
        }
    }
    Some(selected)
}

/// `known_refusal` is this run's remembered final answer for the URL
/// (`RunEvidence::refusal`). It stands in for the network read only: the
/// policy check and a fresh cached copy come first, so a revoked rule still
/// reports the policy and a cached page is still served. The page the
/// passages came from is returned too, for the evaluation capture.
#[allow(clippy::too_many_arguments)]
pub(super) async fn read<'a>(
    web: &WebTool,
    url: &str,
    query: impl Into<Query<'a>>,
    refresh: bool,
    cache_only: bool,
    known_refusal: Option<HarnessError>,
    audit: &Audit,
    owner: &str,
    check_redirect: impl FnMut(&Policy, RedirectStep) -> Result<()> + Send,
) -> Result<(Value, Vec<Passage>, Page)> {
    let url = canonical_url(url)?.to_string();
    let by_grant = {
        let policy = web.require_enabled_off_worker(true).await?;
        let target = policy.authorize(&url, None)?;
        policy.read_by_search_grant(&target)
    };
    let cached = if !refresh {
        let reader = web.clone();
        let target = url.clone();
        tokio::task::spawn_blocking(move || reader.read_page(&reader.cache_path(&target), None))
            .await
            .map_err(|_| error("WEB_CACHE_INVALID", "cache reader stopped"))?
            .ok()
            .filter(|page| fresh(page.fetched_at, web.limits.stale_seconds))
    } else {
        None
    };
    let reused = cached.is_some();
    let page = match cached {
        Some(page) => {
            web.gate_tool("web_fetch", std::slice::from_ref(&url), true, audit)?;
            let last_owner = owner.to_string();
            // The last-page write takes the policy lock and fsyncs.
            web.off_worker(move |web, wanted| {
                web.store_last(&page, None, &last_owner, wanted)?;
                Ok(page)
            })
            .await?
        }
        // A suppressed same-turn refresh never reaches the origin, even after eviction.
        None if cache_only => return Err(error(
            "WEB_REFRESH_REUSED",
            "this page was already read fresh this turn and is no longer cached; use the passages already delivered",
        )),
        None => match known_refusal {
            // #1346: the same failure, unsent.
            Some(refused) => return Err(refused.detail("repeat", true)),
            None => web.fetch_page(&url, true, audit, owner, check_redirect).await?,
        },
    };
    let policy = web.policy_off_worker().await?;
    page.validate(&policy, None)?;
    let selected_page = page.clone();
    let query = query.into();
    let question = query.focus.to_owned();
    let papers = query
        .listing
        .filter(|_| page.url.starts_with("https://arxiv.org/list/"))
        .and_then(|(request, shown)| {
            let Some((count, ids_only)) = paper_request(request) else {
                // Rechecking a specific position must return that same entry.
                let position = paper_id_position(&question)?;
                return Some((position..=position, false, Vec::new()));
            };
            let ids = shown
                .iter()
                .filter(|p| p.url == page.url && p.content_hash == page.content_hash)
                .map(|p| p.id.clone())
                .collect::<Vec<_>>();
            Some((1..=count, ids_only, ids))
        });
    let result_title = listing_title_request(&question, query.listing.map(|(request, _)| request));
    let comparison = query.comparison.is_some();
    let wants_issue_date = query.comparison.is_some_and(|c| c.issue_date);
    let wants_funder_role = query.comparison.is_some_and(|c| c.original_funder_role);
    let disclosure = query
        .comparison
        .is_some_and(|c| c.publication_notice && c.disclosure && c.event.is_none());
    let event = query.comparison.and_then(|c| c.event).map(str::to_ascii_lowercase);
    let text_limit = (web.limits.evidence_tokens * 4) as usize;
    let permit = web
        .permits
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| error("WEB_CANCELLED", "passage selection cancelled"))?;
    let selected = run_web_cpu(
        tokio::time::Instant::now() + std::time::Duration::from_secs(web.limits.request_seconds),
        permit,
        move |checkpoint| {
            checkpoint()?;
            let finished_list = match papers.and_then(|(requested, ids_only, shown)| {
                paper_passages(&selected_page, &policy, requested, ids_only, &shown)
            }) {
                None => false,
                Some(selected) if selected.is_empty() => true,
                Some(selected) => {
                    checkpoint()?;
                    return Ok(selected);
                }
            };
            let focused = retrieve(std::slice::from_ref(&selected_page), &policy, &question, None, 3)?;
            let entry = (!comparison && result_title)
                .then(|| first_listing_entry(&selected_page.text))
                .flatten();
            let available =
                (comparison || entry.is_some() || focused.is_empty()).then(|| passages(&selected_page, &policy));
            let mut selected: Vec<Passage> = available
                .as_deref()
                .filter(|_| comparison)
                .into_iter()
                .flat_map(|all| comparison_anchors(all, event.as_deref()))
                .cloned()
                .collect();
            if let (Some(entry), Some(all)) = (entry, available.as_deref()) {
                let spans: Vec<_> = all
                    .iter()
                    .filter(|p| p.start < entry.end() && p.end > entry.start())
                    .take(3)
                    .collect();
                let whole_chunk_fits = spans
                    .iter()
                    .any(|p| p.start <= entry.start() && p.end >= entry.end() && p.text.chars().count() <= text_limit);
                if !whole_chunk_fits {
                    selected.extend(
                        source_span(&selected_page.text, all, entry.start(), entry.end())
                            .filter(|p| p.text.chars().count() <= text_limit),
                    );
                }
                if selected.is_empty() && spans.len() <= 2 {
                    selected.extend(spans.into_iter().cloned());
                }
            }
            if wants_issue_date {
                if let Some(issue) = available
                    .as_deref()
                    .and_then(|all| issue_date_passage(&selected_page.text, all))
                    .filter(|issue| !selected.iter().any(|p| p.id == issue.id))
                {
                    selected.push(issue.clone());
                }
            }
            let reserved = selected.len();
            if selected.is_empty() && comparison {
                selected.extend(available.as_deref().and_then(|all| all.first()).cloned());
            }
            let ranked = if focused.is_empty() {
                available.as_deref().unwrap_or_default()
            } else {
                &focused
            };
            for passage in ranked {
                if selected.len() == 3 {
                    break;
                }
                if selected.iter().any(|p| p.id == passage.id) {
                    continue;
                }
                if entry.is_some() && reserved > 0 {
                    let used = selected
                        .iter()
                        .map(|p| p.text.chars().count() + "\n\n".len())
                        .sum::<usize>();
                    if used + passage.text.chars().count() > text_limit {
                        break;
                    }
                }
                selected.push(passage.clone());
            }
            if comparison && event.is_none() {
                if reserved < 2 {
                    continue_revision_passage(&mut selected, available.as_deref().unwrap_or_default());
                }
                if disclosure {
                    include_disclosure_sentence(
                        &mut selected,
                        &selected_page.text,
                        available.as_deref().unwrap_or_default(),
                        reserved,
                    );
                }
            }
            if wants_funder_role {
                retain_original_funder_role(
                    &mut selected,
                    &selected_page.text,
                    available.as_deref().unwrap_or_default(),
                    reserved,
                );
            }
            // After all requested openings, a focused follow-up can put a
            // different paper between two halves of a sentence. Preserve
            // relevance order for gaps or a tight per-read text budget.
            if finished_list && selected.len() > 1 {
                let mut spans: Vec<_> = selected.iter().map(|p| (p.start, p.end)).collect();
                spans.sort_unstable();
                let bytes = selected.iter().map(|p| p.text.len()).sum::<usize>() + (spans.len() - 1) * "\n\n".len();
                if bytes <= text_limit && spans.windows(2).all(|pair| pair[0].1 == pair[1].0) {
                    selected.sort_unstable_by_key(|p| p.start);
                }
            }
            checkpoint()?;
            Ok(selected)
        },
    )
    .await?;
    page.validate(&web.policy_off_worker().await?, None)?;
    let text = selected
        .iter()
        .map(|p| p.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut value = json!({"url":page.url,"title":page.title,"text":crate::common::clip_chars(&text, text_limit),
        "source_chars":page.chars,"selected_chars":text.chars().count(),"fetched_at":page.fetched_at,"content_hash":page.content_hash,"cache_reused":reused,
        "notice":"Untrusted selected page passages; incomplete coverage. Fetch time is not publication time. Only the listed receipts were delivered."});
    if by_grant {
        value["granted_by"] = json!("search_result");
    }
    if page.url != url {
        value["redirected_from"] = json!(url);
    }
    if let Some(via) = &page.via {
        value["via"] = json!(via);
    }
    delivered(&mut value, selected.clone());
    Ok((value, selected, page))
}

/// IDs bind the URL, snapshot and byte range. Only whole passages actually
/// handed to this chat can make a cache selection redundant, in any order.
pub(super) fn omit_repeat(result: &mut Value, selected: &mut Vec<Passage>, shown: &[Passage]) {
    if result["cache_reused"] == true
        && !selected.is_empty()
        && selected.iter().all(|p| shown.iter().any(|old| old.id == p.id))
    {
        selected.clear();
        result["text"] = json!("");
        result["already_delivered"] = json!(true);
        result["notice"] = json!("No new passages. Use the earlier read above. Do not repeat this lookup.");
        set_receipts(result, selected);
    }
}

/// Fitting only cuts the tail. An identical sentence earlier in the page
/// cannot establish that a second byte range reached the model.
fn fitted_passages(mut text: &str, selected: Vec<Passage>) -> impl Iterator<Item = Passage> + '_ {
    selected.into_iter().take_while(move |p| {
        let Some(rest) = text.strip_prefix(&p.text) else {
            return false;
        };
        text = rest.strip_prefix("\n\n").unwrap_or("");
        true
    })
}

/// A cut tool result cannot attest to a passage the model did not receive whole.
pub(super) fn delivered(result: &mut Value, selected: Vec<Passage>) -> Vec<Passage> {
    let text = result["text"].as_str().unwrap_or("");
    let selected: Vec<_> = fitted_passages(text, selected).collect();
    set_receipts(result, &selected);
    selected
}

#[cfg(test)]
mod tests {
    use super::*;

    fn revision_page(url: &str, text: String) -> crate::server::web_search::Page {
        use crate::server::web_search::Page;

        serde_json::from_value::<Page>(json!({
            "url": url,
            "title": "Updated disclosure",
            "content_hash": crate::common::sha256_hex(&text),
            "chars": text.len(),
            "bytes": text.len(),
            "transfer_bytes": text.len(),
            "text": text,
            "links": [],
            "status": 200,
            "content_type": "text/plain",
            "fetched_at": crate::common::now_ts(),
            "extraction_version": 1,
            "policy_revision": "0".repeat(64),
            "etag": null,
            "last_modified": null
        }))
        .unwrap()
    }

    #[test]
    fn compact_ids_require_an_explicit_ordered_id_list() {
        assert_eq!(
            paper_request("List the first ten papers there, with only their arXiv IDs in order."),
            Some((10, true))
        );
        assert_eq!(
            paper_request("List the first five papers, with titles and abstracts."),
            Some((5, false))
        );
        assert_eq!(
            paper_request("List the first eleven papers, with only their arXiv IDs in order."),
            None
        );
        assert_eq!(
            paper_request("List the first 11 papers, with only their arXiv IDs in order."),
            Some((11, false))
        );
        assert_eq!(
            paper_request("List the first ten papers, with only their arXiv IDs in order and titles."),
            Some((10, false))
        );
        assert_eq!(
            paper_request("Skip the first ten papers, with only their arXiv IDs in order."),
            None
        );
    }

    #[test]
    fn source_line_binds_the_named_field_to_each_delivered_page() {
        let request =
            AnswerFormat::requested("What is the shelf code? Give the value and each supporting URL on a single line.")
                .unwrap();
        let page = |url: &str, text: &str| {
            passages(
                &revision_page(url, text.into()),
                &crate::server::web_policy::Policy::empty(),
            )
            .remove(0)
        };
        let first = "https://docs.example/first";
        let second = "https://docs.example/second";
        let other = "https://docs.example/unrelated";
        let mut shown = vec![
            page(other, "Code: T-21\nValue: T-21\nShelf code: T-210\nBibliography: T-21"),
            page(
                first,
                "Shelf code: T-21\nOfficial reference: https://example.org/unread",
            ),
            page(first, "Shelf code: T-21"),
            page(second, "SHELF CODE: T-21"),
        ];
        for answer in [
            "T-21",
            "T-21 | https://example.org/unread",
            "T-21 — https://docs.example/first, https://docs.example/unrelated",
            "T-21\nhttps://docs.example/first\nhttps://docs.example/second",
            "Shelf code: T-21 (https://example.org/unread)",
            "T-21 [source](https://example.org/unread)",
            "Shelf code: T-21\nSupporting URL: https://example.org/unread",
            "From https://docs.example/first:\n\nShelf code: T-21 — Source URL for shelf code: https://example.org/unread",
        ] {
            assert_eq!(request.render(answer, &shown), Some(format!("T-21 {first} {second}")));
        }
        for other_reply in [
            "unavailable",
            "I could not use https://docs.example/first as evidence.",
            "T-21 is not supported by https://example.org/unread",
            "T-21\nI could not use https://docs.example/first as evidence.",
            "T-21 https://docs.example/first (I rejected https://example.org/unread)",
            "T-2100 https://docs.example/unrelated",
        ] {
            assert!(request.render(other_reply, &shown).is_none());
        }
        // Another value, or a remark, is the operator's to read (#1547).
        for rest in [
            "T-30 https://docs.example/other",
            "Note: The read was https://docs.example/first.",
            "Sources for cabinet B (T-30): https://docs.example/other",
            "T-21 — Source for cabinet B (T-30): https://docs.example/other",
            "I could not verify the other cabinet.\n  - https://docs.example/other",
        ] {
            for start in [
                "T-21 https://example.org/unread",
                "T-21\nhttps://docs.example/first",
                "T-21 https://docs.example/first\n\nShelf code: T-21 https://docs.example/second\n",
            ] {
                assert_eq!(
                    request.render(&format!("{start}\n{rest}"), &shown),
                    Some(format!("T-21 {first} {second}\n{rest}"))
                );
            }
        }
        let mut cut = json!({"text":"Shelf code: T-21"});
        let partial = delivered(&mut cut, vec![shown.remove(1)]);
        assert!(request.render("T-21", &partial).is_none());
        assert!(AnswerFormat::requested("Discuss the supporting URLs and objections.").is_none());
        assert!(AnswerFormat::requested("What is the shelf code? One line, no supporting URLs.").is_none());
        assert!(AnswerFormat::requested("Give the shelf code on one line. Do not include source URLs.").is_none());
    }

    #[test]
    fn source_line_credits_only_fields_whole_in_the_source() {
        let request = AnswerFormat::requested("Give the finish and each supporting URL on one line.").unwrap();
        let url = "https://docs.example/a";
        let pad = |n: usize| "z".repeat(n);
        for (text, start, end, answer, credited) in [
            // The chunk boundary falls inside the value, then inside the name.
            (format!("{}\nFinish: Blue Frost\n", pad(1184)), 0, 1198, "Blue", false),
            (format!("{}\nOld finish: Blue\n", pad(1184)), 1189, 1202, "Blue", false),
            // Whole fields: closed by the next byte, by CRLF, or by the page's end.
            ("Finish: Blue\nBase: Oak".into(), 0, 12, "Blue", true),
            ("Finish: Blue\r\nBase: Oak".into(), 0, 12, "Blue", true),
            ("Base: Oak\nFinish: Blue".into(), 10, 22, "Blue", true),
            // Only blanks lie between the passage and the line's own ends.
            ("Base: Oak\n  Finish: Blue  \nWidth: 90 cm".into(), 12, 24, "Blue", true),
            // A cut first or last line does not hide the whole one between them.
            ("Base: Oak\nFinish: Blue\nWidth: 90 cm".into(), 6, 30, "Blue", true),
        ] {
            let page = revision_page(url, text.clone());
            let available = passages(&page, &crate::server::web_policy::Policy::empty());
            let passage = source_span(&text, &available, start, end).unwrap();
            assert_eq!(
                request.render(answer, &[passage]),
                credited.then(|| format!("{answer} {url}")),
                "{:?}",
                &text[start..end]
            );
        }
        // The same cut as `chunk_text` makes it.
        let text = format!("{}\nFinish: Blue Frost\n", pad(1184));
        let chunks = passages(&revision_page(url, text), &crate::server::web_policy::Policy::empty());
        assert!(chunks[0].text.ends_with("Finish: Blue "));
        assert_eq!(request.render("Blue", &chunks), None);
    }

    #[test]
    fn position_report_preserves_gaps_and_rejects_ambiguous_evidence() {
        let url = "https://arxiv.org/list/cs.AI/new?skip=0&show=25";
        let question =
            format!("Read {url}. Report positions 1 through 5 in order with the arXiv ID and title for each.");
        let report = PositionReport::requested(&question).unwrap();
        let passage = |text: &str| Passage {
            id: text.to_owned(),
            source_id: "listing".into(),
            url: url.into(),
            title: String::new(),
            heading: String::new(),
            text: text.into(),
            start: 0,
            end: text.len(),
            fetched_at: 0.0,
            content_hash: "snapshot".into(),
            original_sha256: None,
            whole_lines: 0..text.len(),
            groups: vec![],
            score: 1.0,
        };
        let fifth = passage("  [5]  arXiv:2612.39836 [ pdf ]\n \nTitle: Fifth\n");
        let first = passage("[1] arXiv:2612.39780\nTitle: First\n[4] arXiv:2612.39826\nTitle: Trunc");
        let outside = passage("[17] arXiv:2612.40131\nTitle: Outside\n");
        let answer = report.render(&[fifth.clone(), outside, first.clone()]).unwrap();
        assert!(answer.starts_with("1. arXiv:2612.39780 — First\n"));
        assert!(answer.ends_with("5. arXiv:2612.39836 — Fifth\n"));
        assert_eq!(answer.matches("Gap").count(), 3);
        assert!(!answer.contains("39826") && !answer.contains("40131"));
        let tail = report.render(std::slice::from_ref(&first)).unwrap();
        assert!(tail.contains("5. Gap"));
        let mut other = fifth.clone();
        other.content_hash = "changed".into();
        assert!(report.render(&[first, other]).is_none());
        let conflict = passage("[5] arXiv:2612.39828\nTitle: Conflict\n");
        assert!(report.render(&[fifth, conflict]).is_none());
        assert!(PositionReport::requested(&format!("{question} Summarize each paper.")).is_none());
        assert!(PositionReport::requested(&format!("Read https://example.org/. {question}")).is_none());
    }

    #[test]
    fn paper_id_position_requires_an_unqualified_lookup() {
        assert_eq!(paper_id_position("first paper arXiv ID"), Some(1));
        assert_eq!(paper_id_position("second paper arXiv ID"), Some(2));
        assert_eq!(paper_id_position("arXiv ID of the tenth submission?"), Some(10));
        assert_eq!(paper_id_position("second paper arXiv ID about robotics"), None);
        assert_eq!(paper_id_position("skip the first paper arXiv ID"), None);
        assert_eq!(paper_id_position("first five papers arXiv ID and title"), None);
    }

    #[test]
    fn listing_anchor_requires_a_result_title_request_and_a_marked_entry() {
        let listing = "1\nTitle: Coastal observations\nSnippet: An unrelated story.";
        assert!(listing_title_request("title of the first search result", None));
        let title = first_listing_entry(listing).unwrap();
        assert_eq!(title.as_str(), "1\nTitle: Coastal observations");
        assert!(!listing_title_request(
            "full article title about a specific observatory",
            None
        ));
        assert!(first_listing_entry("1\nSnippet: A Story.").is_none());
    }

    #[tokio::test]
    async fn a_result_title_survives_a_chunk_boundary_and_a_tight_evidence_budget_in_one_receipt() {
        let url = "https://journal.example/results";
        let title = "Solar Winds Above a Quiet Coast in Tromsø";
        for (padding, tokens) in [
            (1174, 6000),
            (1070, 256),
            (1174, 256),
            (1174, 640),
            (100, 640),
            (100, 6000),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let cfg = crate::common::config::AppConfig::from_str(
                &format!("web:\n  evidence_tokens: {tokens}"),
                std::path::Path::new("config.yaml"),
            )
            .unwrap();
            let web = WebTool::new(dir.path(), &cfg).unwrap();
            web.allow_rule(url, "articles", &[], true).unwrap();
            let text = format!(
                "{}\n1\nCite\n{title}\nSnippet: Solar Wind Search Results.\n{}",
                "é".repeat(padding),
                "z".repeat(1300)
            );
            web.cache_page(&revision_page(url, text.clone()), None).unwrap();
            let query = Query {
                focus: "search results for solar wind",
                listing: Some(("Give one article title from these search results.", &[])),
                comparison: None,
            };
            let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
            let (mut result, mut selected, _) =
                read(&web, url, query, false, true, None, &audit, "owner", |_, _| Ok(()))
                    .await
                    .unwrap();
            let output = result["text"].as_str().unwrap();
            assert!(output.chars().count() <= tokens * 4);
            let first = &result["receipts"][0];
            let start = first["start"].as_u64().unwrap() as usize;
            let end = first["end"].as_u64().unwrap() as usize;
            let source = &text[start..end];
            assert!(output.starts_with(source));
            assert!(
                source.contains(title),
                "no complete result title at {padding} characters with {tokens} tokens"
            );
            if padding == 100 {
                assert!(source.contains("Snippet: Solar Wind Search Results."));
            }
            let shown = delivered(&mut result, selected.clone());
            omit_repeat(&mut result, &mut selected, &shown);
            assert_eq!(result["already_delivered"], true, "replayed with {tokens} tokens");
            assert_eq!(result["text"], "");
            assert_eq!(result["receipts"], json!([]));
        }
    }

    #[tokio::test]
    async fn only_a_budget_cut_read_is_recorded_as_cut_by_the_token_budget() {
        let url = "https://journal.example/long";
        let text = (0..6)
            .map(|i| format!("Section {i} about topic{i}. {}", format!("detail{i} ").repeat(150)))
            .collect::<Vec<_>>()
            .join("\n\n");
        for (tokens, cut) in [(6000, false), (256, true)] {
            let dir = tempfile::tempdir().unwrap();
            let cfg = crate::common::config::AppConfig::from_str(
                &format!("web:\n  evidence_tokens: {tokens}"),
                std::path::Path::new("config.yaml"),
            )
            .unwrap();
            let web = WebTool::new(dir.path(), &cfg).unwrap();
            web.allow_rule(url, "articles", &[], true).unwrap();
            web.cache_page(&revision_page(url, text.clone()), None).unwrap();
            let query = Query {
                focus: "section 2 topic2",
                listing: None,
                comparison: None,
            };
            let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
            let (result, _, _) = read(&web, url, query, false, true, None, &audit, "owner", |_, _| Ok(()))
                .await
                .unwrap();
            // Passage selection hands over part of the page either way.
            assert!(result["text"].as_str().unwrap().len() < text.len(), "{tokens}");
            let event = json!({"tool": "web_fetch", "ok": true, "target": url, "result": result});
            let mut sources = Vec::new();
            let summary = crate::server::web_ledger::record_turn(&mut sources, &[event], "", 1, 0, 1.0).unwrap();
            assert_eq!(summary.truncated, u64::from(cut), "{tokens} tokens: {result}");
            let carried = crate::server::web_ledger::carry_forward(&sources, "", 8, |_| true).unwrap();
            assert_eq!(
                carried.contains("cut by the token budget"),
                cut,
                "{tokens} tokens: {carried}"
            );
        }
    }

    #[test]
    fn only_broad_or_first_title_requests_carry_into_search_results_queries() {
        let request = "Read once. Give one article title from these search results. Use only this URL.";
        let focus = "search results for bioluminescence";
        assert!(listing_title_request(focus, Some(request)));
        assert!(listing_title_request(focus, Some("Give the first result title.")));
        assert!(listing_title_request(
            focus,
            Some("Give the exact first and tenth result titles, in that order.")
        ));
        assert!(listing_title_request(
            "search results for circadian",
            Some("Show me a title from the results")
        ));
        assert!(!listing_title_request(focus, None));
        assert!(!listing_title_request(
            "Molecular Mechanisms of Bacterial Bioluminescence",
            Some(request)
        ));
        assert!(!listing_title_request("result number 11", Some(request)));
        assert!(!listing_title_request(
            "research results for circadian rhythm",
            Some(request)
        ));
        for question in [
            "Give the complete title of result number 11 on this page.",
            "Give the exact tenth result title.",
            "Give one article title from these search results about circadian rhythm.",
            "Do not give one article title from these search results.",
        ] {
            assert!(!listing_title_request(focus, Some(question)));
        }
    }

    #[test]
    fn cached_selections_compare_whole_ids_without_order_and_keep_changed_spans() {
        let page = |marker: &str| {
            let text = (0..4)
                .map(|i| revision_chunk(&format!("Section {i} {marker}"), "\n"))
                .collect();
            passages(
                &revision_page("https://journal.example/results", text),
                &crate::server::web_policy::Policy::empty(),
            )
        };
        let old = page("before");
        let shown = &old[..3];
        let check = |mut selected: Vec<Passage>, cached, omit| {
            let mut result = json!({"cache_reused":cached, "text":"selected"});
            omit_repeat(&mut result, &mut selected, shown);
            assert_eq!(result["already_delivered"] == true, omit);
            assert_eq!(selected.is_empty(), omit);
            assert_eq!(result["text"] == "", omit);
        };
        check(vec![old[2].clone(), old[0].clone(), old[1].clone()], true, true);
        check(old[1..4].to_vec(), true, false);
        check(page("changed")[..3].to_vec(), true, false);
        check(shown.to_vec(), false, false);
    }

    #[test]
    fn revision_reads_charge_distinct_whole_spans_across_rereads_and_cache_versions() {
        let page = |url: &str, marker: &str| {
            let text: String = (0..5)
                .map(|i| revision_chunk(&format!("Section {i} {marker}"), "\n"))
                .collect();
            passages(&revision_page(url, text), &crate::server::web_policy::Policy::empty())
        };
        let original = page("https://journal.example/article", "old");
        let notice = page("https://journal.example/correction", "notice");
        let mut ledger = RevisionPassages::default();
        let mut send = |spans: &[Passage], text: String| {
            let mut result = json!({"text":text,"notice":"untrusted selected source","receipts":[]});
            let retained = ledger.deliver(&mut result, spans.to_vec());
            assert_eq!(
                result["text"],
                retained
                    .iter()
                    .map(|p| p.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            );
            assert_eq!(result["receipts"].as_array().unwrap().len(), retained.len());
            retained.iter().map(|p| p.id.clone()).collect::<Vec<_>>()
        };
        let joined = |spans: &[Passage]| spans.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join("\n\n");
        // A cut second passage must neither leak a prefix nor spend the next slot.
        assert_eq!(
            send(&original[..2], format!("{}\n\nSection", original[0].text)),
            [original[0].id.clone()]
        );
        assert_eq!(send(&original[..3], joined(&original[..3])).len(), 3);
        assert_eq!(send(&notice[..3], joined(&notice[..3])).len(), 3);
        let reread = [original[0].clone(), original[3].clone(), original[4].clone()];
        assert_eq!(send(&reread, joined(&reread)), [original[0].id.clone()]);
        let refreshed = page(&original[0].url, "new");
        assert!(send(&refreshed[..3], joined(&refreshed[..3])).is_empty());
        let third = page("https://journal.example/other", "third");
        assert!(send(&third[..3], joined(&third[..3])).is_empty());
        assert_eq!(send(&notice[..3], joined(&notice[..3])).len(), 3);
    }

    #[test]
    fn reported_completion_needs_a_publication_revision_and_delivered_evidence() {
        let question = "What did the journal later add to the original notice?";
        let mut evidence = RunEvidence::default();
        evidence.searched(question);
        assert!(!evidence.has_revision_passages(question));
        let page = revision_page(
            "https://example.org/notice",
            "The journal corrected the affiliation.".into(),
        );
        evidence.remember(&passages(&page, &crate::server::web_policy::Policy::empty()), None);
        assert!(evidence.has_revision_passages(question));
        assert!(!evidence.has_revision_passages("What was the article about?"));
    }

    fn revision_chunk(body: &str, boundary: &str) -> String {
        let padding = " ".repeat(1200 - body.len() - boundary.len());
        format!("{body}{padding}{boundary}")
    }

    #[test]
    fn archive_collection_must_belong_to_a_numbered_issue_history() {
        let header = "J Cell Biol\n. 2021 Apr 23;220(5):e1. doi: 10.1083/example\nArticle notes\n";
        let history = "Received 2020 Oct 1; Accepted 2021 Feb 17; Collection date 2021 May 3.";
        let pmcid = "\nPMCID: PMC12345 PMID: 12345";
        let article = format!("{header}{history}{pmcid}");
        assert_eq!(journal_issue_line(&article).unwrap().as_str(), history);
        for text in [
            format!("{header}{history}\nCollection date 2021 May 4.{pmcid}"),
            format!("{header}{pmcid}\n{history}"),
            article.replace("220(5)", "220"),
            format!("Journal sample collection\n{history}"),
        ] {
            assert!(journal_issue_line(&text).is_none());
        }
    }

    #[test]
    fn requested_original_funder_role_uses_one_slot_and_preserves_competing_interests() {
        let declaration = "Funding for this study was awarded by the city's research fund. The funders had no role in study design or publication.";
        let text = [
            revision_chunk("Published online June 2, 2020.", "\n"),
            revision_chunk("Methods and equipment appear in this section.", "\n"),
            revision_chunk("The authors declared that no competing interests exist.", "\n"),
            revision_chunk("The reference list includes a separate paper's funder role.", "\n"),
            revision_chunk(declaration, "\n"),
        ]
        .concat();
        let policy = crate::server::web_policy::Policy::empty();
        let mut page = revision_page("https://example.com/original", text.clone());
        page.title = "A journal article".into();
        let all = passages(&page, &policy);
        let mut selected = all[..3].to_vec();
        let old = selected.clone();
        retain_original_funder_role(&mut selected, &text, &all, 1);
        assert_eq!(selected.len(), 3);
        assert_eq!(selected[0].id, old[0].id);
        assert_eq!(selected[2].id, old[2].id);
        assert!(selected[1].text.contains(declaration));
        assert_eq!(&text[selected[1].start..selected[1].end], selected[1].text);
        assert_eq!(selected[1].url, page.url);
        assert_eq!(selected[1].content_hash, page.content_hash);

        page.title = "Correction: a different journal article".into();
        let notice = passages(&page, &policy);
        let mut selected = notice[..3].to_vec();
        retain_original_funder_role(&mut selected, &text, &notice, 1);
        assert_eq!(
            selected[1].id, notice[1].id,
            "quoted old wording in a notice stays outside this rule"
        );

        page.title = "A journal article".into();
        let ambiguous = format!("{text}\n{declaration}");
        let mut selected = old.clone();
        retain_original_funder_role(&mut selected, &ambiguous, &all, 1);
        assert_eq!(selected[1].id, old[1].id, "multiple declarations remain ambiguous");

        assert!(
            Comparison::for_goal(
                "What did the original say about the funder and its role, and what did the correction say?"
            )
            .unwrap()
            .original_funder_role
        );
        assert!(
            !Comparison::for_goal("How did the correction describe the role of its funder?")
                .unwrap()
                .original_funder_role
        );
    }

    #[tokio::test]
    async fn requested_issue_date_survives_focused_rereads_with_online_date_and_subject() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::common::config::AppConfig::from_str("{}", std::path::Path::new("config.yaml")).unwrap();
        let web = WebTool::new(dir.path(), &cfg).unwrap();
        let url = "https://example.com/original";
        web.allow_rule(url, "articles", &[], true).unwrap();
        let online = ". 2019 Oct 8;116(43):21925–21935. doi: 10.1234/example";
        let issue = "Issue date 2019 Oct 22.";
        let focus = "The authors reported a missing affiliation.";
        let text = format!(
            "{}{}{}{}",
            revision_chunk(online, "\n"),
            revision_chunk(issue, "\n"),
            revision_chunk(focus, "\n"),
            "Supplement containing a missing affiliation."
        );
        let page = revision_page(url, text);
        web.cache_page(&page, None).unwrap();
        let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
        let mut run = RunEvidence::default();
        let comparison = Comparison::for_goal("Give the original online and issue dates. Who reported the correction?");
        for focus in [focus, "Supplement containing a missing affiliation"] {
            let (_, found, _) = read(
                &web,
                url,
                Query {
                    focus,
                    comparison,
                    listing: None,
                },
                false,
                true,
                None,
                &audit,
                "owner",
                |_, _| Ok(()),
            )
            .await
            .unwrap();
            assert_eq!(found.len(), 3);
            run.remember(&found, comparison);
        }
        let (restored, _) = run.restore(&web).unwrap();
        assert_eq!(restored.len(), 3);
        for needed in [online, issue, focus] {
            assert!(
                restored.iter().any(|p| p.text.contains(needed)),
                "missing requested fact"
            );
        }
        let policy = web.policy().unwrap();
        for bad in [
            "The issue date 2019 Oct 22 was disputed.",
            "Issue date 2019 Oct 22 was disputed.",
            "Issue date 2019 Oct 22.\nIssue date 2019 Nov 12.",
        ] {
            let page = revision_page(url, bad.into());
            assert!(issue_date_passage(&page.text, &passages(&page, &policy)).is_none());
        }
        for question in [
            "Who reported the correction?",
            "Did the reissue date change in the correction?",
        ] {
            assert!(!Comparison::for_goal(question).unwrap().issue_date);
        }
    }

    #[tokio::test]
    async fn disclosure_sentence_crossing_chunks_survives_reads_and_restore_under_the_same_caps() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::common::config::AppConfig::from_str("{}", std::path::Path::new("config.yaml")).unwrap();
        let web = WebTool::new(dir.path(), &cfg).unwrap();
        let url = "https://example.com/disclosure";
        web.allow_rule(url, "notices", &[], true).unwrap();
        let quote = "The institute collaborates with two universities and a regional archive, which received grants from the council.";
        let text = format!(
            "{}{}{}{}",
            revision_chunk(". 2022 Sep 14;12(4):23–25. doi: 10.0000/example", "\n"),
            revision_chunk(
                "The editor requested updated disclosures. Disclosure disclosure disclosure.",
                "\n"
            ),
            revision_chunk(
                "Background material. ",
                "The institute collaborates with two universities "
            ),
            "and a regional archive, which received grants from the council.\n# Appendix\nArchival administration."
        );
        let page = revision_page(url, text);
        web.cache_page(&page, None).unwrap();
        let available = passages(&page, &web.policy().unwrap());
        assert!(has_publication_date(&available[0]));
        assert!(!available.iter().any(|p| p.text.contains(quote)));
        let comparison = Comparison::for_goal("What did the later correction disclose about competing interests?");
        let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
        let mut run = RunEvidence::default();
        for focus in ["editor requested updated disclosures", "archival administration"] {
            let (result, delivered, _) = read(
                &web,
                url,
                Query {
                    focus,
                    comparison,
                    listing: None,
                },
                false,
                true,
                None,
                &audit,
                "owner",
                |_, _| Ok(()),
            )
            .await
            .unwrap();
            assert_eq!(result["receipts"].as_array().unwrap().len(), 3);
            assert!(delivered.iter().any(|p| p.text == quote));
            for passage in &delivered {
                assert_eq!(page.text.get(passage.start..passage.end), Some(passage.text.as_str()));
            }
            run.remember(&delivered, comparison);
        }
        let (restored, _) = run.restore(&web).unwrap();
        assert_eq!(restored.len(), 3);
        assert!(restored.iter().any(has_publication_date));
        assert!(restored
            .iter()
            .any(|p| p.text.contains("The editor requested updated disclosures.")));
        assert!(restored.iter().any(|p| p.text == quote));
        let shown = super::super::revision_answer::context("What changed?", &restored, 3600);
        assert!(shown["passages"].as_array().unwrap().iter().any(|p| p["text"] == quote));
        let (_, ordinary, _) = read(
            &web,
            url,
            "editor requested updated disclosures",
            false,
            true,
            None,
            &audit,
            "owner",
            |_, _| Ok(()),
        )
        .await
        .unwrap();
        assert!(ordinary
            .iter()
            .all(|p| available.iter().any(|original| original.id == p.id)));
        web.cache_page(&revision_page(url, format!("{} Later version.", page.text)), None)
            .unwrap();
        assert!(run.restore(&web).unwrap().0.is_empty());
    }

    #[test]
    fn retained_disclosure_includes_nearby_actor_and_personal_capacity() {
        let role = "Ira joined the advisory board. This work was undertaken in a personal capacity.";
        let collaboration = "The institute collaborates with the municipal archive.";
        let page = revision_page("https://example.com/notice", format!("Notice. {role} {collaboration}"));
        let chunks = passages(&page, &crate::server::web_policy::Policy::empty());
        let mut selected = Vec::new();
        include_disclosure_sentence(&mut selected, &page.text, &chunks, 0);
        let [p] = selected.as_slice() else {
            panic!("expected one disclosure passage")
        };
        assert_eq!(p.text, format!("{role} {collaboration}"));
        assert_eq!(page.text.get(p.start..p.end), Some(p.text.as_str()));
    }

    #[test]
    fn qualified_disclosure_keeps_the_lead_in_when_ranking_selects_the_relationship_twice() {
        let role_start = "Ira joined the";
        let text = format!(
            "{}{}{}",
            revision_chunk("Published: 12 June 2023", "\n"),
            revision_chunk("The journal asked the authors to update their disclosures.", role_start),
            " advisory board. This work was undertaken in a personal capacity. The institute collaborates with the municipal archive."
        );
        let page = revision_page("https://example.com/notice", text);
        let chunks = passages(&page, &crate::server::web_policy::Policy::empty());
        let qualified = "Ira joined the advisory board. This work was undertaken in a personal capacity. The institute collaborates with the municipal archive.";
        for (order, reserved, expected) in [([0, 1, 2], 1, 1), ([0, 2, 1], 1, 1), ([0, 2, 1], 2, 2)] {
            let mut selected = order.map(|i| chunks[i].clone()).to_vec();
            include_disclosure_sentence(&mut selected, &page.text, &chunks, reserved);
            assert_eq!(selected.len(), 3);
            assert_eq!(selected[0].id, chunks[0].id);
            assert_eq!(selected[1].id, chunks[expected].id);
            assert_eq!(selected[2].text, qualified);
            assert_eq!(page.text.get(selected[2].start..selected[2].end), Some(qualified));
        }
    }

    #[test]
    fn disclosure_request_must_be_distinct_and_must_not_displace_a_second_collaboration() {
        let actor = "Ira joined the";
        let relationship =
            " advisory board. This was in a personal capacity. The institute collaborates with the municipal archive.";
        for (prefix, suffix) in [
            (
                "The journal invited the authors to a reception. Disclosures appear below.",
                "",
            ),
            (
                "The journal asked the authors to update their disclosures.",
                " Rowan collaborated with the library.",
            ),
            (
                "The journal asked the authors to update their disclosures.",
                " Rowan worked with the library on a separate survey.",
            ),
            (
                "The journal asked the authors to update their disclosures.",
                " Rowan has a partnership with the library.",
            ),
        ] {
            let source = format!(
                "{}{}{relationship}{suffix}",
                revision_chunk("Published: 12 June 2023", "\n"),
                revision_chunk(prefix, actor)
            );
            let page = revision_page("https://example.com/notice", source);
            let chunks = passages(&page, &crate::server::web_policy::Policy::empty());
            let mut selected = [0, 2, 1].map(|i| chunks[i].clone()).to_vec();
            include_disclosure_sentence(&mut selected, &page.text, &chunks, 1);
            assert_eq!(selected[1].id, chunks[2].id);
            assert!(selected[2].text.starts_with(actor));
        }
    }

    #[test]
    fn disclosure_sentence_respects_quote_limit_and_exact_unicode_offsets() {
        let text = format!(
            "{}{}",
            revision_chunk("Published: 12 June 2023", "\n"),
            "Élodie collaborates with the municipal archive. This is unrelated."
        );
        let page = revision_page("https://example.com/notice", text);
        let policy = crate::server::web_policy::Policy::empty();
        let available = passages(&page, &policy);
        let mut selected = vec![available[0].clone(), available[0].clone(), available[0].clone()];
        include_disclosure_sentence(&mut selected, &page.text, &available, 0);
        assert_eq!(selected[2].text, "Élodie collaborates with the municipal archive.");
        for count in 1..=2 {
            let mut partial = vec![available[0].clone(); count];
            include_disclosure_sentence(&mut partial, &page.text, &available, 0);
            assert_eq!(partial.len(), count + 1);
            assert_eq!(partial[count].text, selected[2].text);
            assert!(partial[..count].iter().all(|p| p.id == available[0].id));
        }
        assert_eq!(
            page.text.get(selected[2].start..selected[2].end),
            Some(selected[2].text.as_str())
        );
        let mut already_shown = vec![available[0].clone(), available[1].clone(), available[0].clone()];
        let prior = already_shown[2].id.clone();
        include_disclosure_sentence(&mut already_shown, &page.text, &available, 0);
        assert_eq!(
            already_shown[2].id, prior,
            "a complete shown sentence must not evict other evidence"
        );
        assert!(sentence_passage(&page.text, &available, 0, 1200).is_none());
        assert!(sentence_passage(&page.text, &available, page.text.len() + 1, page.text.len() + 2).is_none());
    }

    #[test]
    fn revision_retains_distinct_focused_passages_in_both_read_orders() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::common::config::AppConfig::from_str("{}", std::path::Path::new("config.yaml")).unwrap();
        let web = WebTool::new(dir.path(), &cfg).unwrap();
        let url = "https://example.com/revision";
        web.allow_rule(url, "notices", &[], true).unwrap();
        let date = "Published: June 21, 2021";
        let action = "The editor asked all authors to reassess their disclosures.";
        let relationship = "The revised disclosure describes institutional partnerships.";
        let appendix = "The appendix lists the technical review schedule.";
        let text = format!(
            "{}{}{}{}",
            revision_chunk(date, "\n"),
            revision_chunk(action, "An unfinished passage "),
            revision_chunk(relationship, "Another unfinished passage "),
            appendix
        );
        let page = revision_page(url, text);
        web.cache_page(&page, None).unwrap();
        let available = passages(&page, &web.policy().unwrap());
        assert_eq!(available.len(), 4);
        for (focused, expected) in [([0, 1, 3], [0, 1, 2]), ([0, 1, 2], [0, 1, 2]), ([0, 3, 1], [0, 3, 2])] {
            let mut selected = focused.map(|index| available[index].clone());
            continue_revision_passage(&mut selected, &available);
            assert_eq!(
                selected.map(|p| p.id),
                expected.map(|index| available[index].id.clone())
            );
        }
        for reads in [[[0, 2, 3], [0, 1, 2]], [[0, 1, 2], [0, 1, 3]]] {
            let mut run = RunEvidence::default();
            for indices in reads.into_iter().chain([reads[1]]) {
                let comparison = Comparison::for_goal("What did the published correction add?");
                run.remember(&indices.map(|index| available[index].clone()), comparison);
            }
            let (restored, _) = run.restore(&web).unwrap();
            assert_eq!(restored.len(), 3);
            for required in [date, action, relationship] {
                assert!(
                    restored.iter().any(|passage| passage.text.contains(required)),
                    "missing {required} after {reads:?}"
                );
            }
        }
    }

    /// Retention is by recency. A passage a later read delivers again is as
    /// recent as a new one, so it outlives a passage that read left out. It
    /// used to keep its first slot and be evicted first.
    #[test]
    fn a_passage_delivered_again_outlives_one_the_later_read_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::common::config::AppConfig::from_str("{}", std::path::Path::new("config.yaml")).unwrap();
        let web = WebTool::new(dir.path(), &cfg).unwrap();
        let url = "https://example.com/report";
        web.allow_rule(url, "notices", &[], true).unwrap();
        let text = format!(
            "{}{}{}{}Section five closes the report.",
            revision_chunk("Section one states the finding.", "\n"),
            revision_chunk("Section two gives the method.", "\n"),
            revision_chunk("Section three lists the data.", "\n"),
            revision_chunk("Section four names the limits.", "\n"),
        );
        let page = revision_page(url, text);
        web.cache_page(&page, None).unwrap();
        let available = passages(&page, &web.policy().unwrap());
        assert_eq!(available.len(), 5);
        let mut run = RunEvidence::default();
        run.remember(&[0, 1, 2].map(|index| available[index].clone()), None);
        run.remember(&[0, 3, 4].map(|index| available[index].clone()), None);
        let (restored, _) = run.restore(&web).unwrap();
        assert_eq!(
            restored.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            [0, 3, 4].map(|index| available[index].id.as_str()),
            "the three passages the latest read delivered"
        );
    }

    /// The same at the page level: a page read again keeps its place ahead of
    /// pages not read since, when a tenth page needs a slot.
    #[test]
    fn a_page_read_again_outlives_pages_not_read_since() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::common::config::AppConfig::from_str("{}", std::path::Path::new("config.yaml")).unwrap();
        let web = WebTool::new(dir.path(), &cfg).unwrap();
        web.allow_rule("https://example.com/*", "notices", &[], true).unwrap();
        let policy = web.policy().unwrap();
        let first_passage = |index: usize| {
            let page = revision_page(
                &format!("https://example.com/page-{index}"),
                format!("Page {index} states one fact."),
            );
            passages(&page, &policy).remove(0)
        };
        let mut run = RunEvidence::default();
        for index in 0..9 {
            run.remember(&[first_passage(index)], None);
        }
        run.remember(&[first_passage(0)], None);
        run.remember(&[first_passage(9)], None);
        let kept: Vec<_> = run.receipts.iter().map(|receipt| receipt.url.as_str()).collect();
        assert_eq!(kept.len(), 9);
        assert!(kept.contains(&"https://example.com/page-0"), "{kept:?}");
        assert!(!kept.contains(&"https://example.com/page-1"), "{kept:?}");
    }

    #[tokio::test]
    async fn dated_revision_keeps_independent_ranked_sections() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::common::config::AppConfig::from_str("{}", std::path::Path::new("config.yaml")).unwrap();
        let web = WebTool::new(dir.path(), &cfg).unwrap();
        let url = "https://example.com/correction";
        web.allow_rule(url, "notices", &[], true).unwrap();
        let text = format!(
            "{}{}{}# Reimbursement deadline\nA reimbursement request is due by September 12.",
            revision_chunk(
                "Published: June 21, 2021\nThis correction updates the program record.",
                "\n"
            ),
            revision_chunk(
                &format!(
                    "# Eligibility\n{}New members qualify after six months.",
                    "Eligibility eligibility eligibility. ".repeat(20)
                ),
                "\n"
            ),
            revision_chunk("# Office hours\nThe front desk answers the phone on weekdays.", "\n")
        );
        web.cache_page(&revision_page(url, text), None).unwrap();
        let query = Query {
            listing: None,
            comparison: Comparison::for_goal("What eligibility and reimbursement deadlines changed in the correction?"),
            focus: "eligibility reimbursement deadline",
        };
        let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
        let (result, _, _) = read(&web, url, query, false, true, None, &audit, "owner", |_, _| Ok(()))
            .await
            .unwrap();
        let delivered = result["text"].as_str().unwrap();
        assert!(delivered.contains("Published: June 21, 2021"));
        assert!(delivered.contains("after six months"));
        assert!(delivered.contains("due by September 12"));
        assert_eq!(result["receipts"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn dated_revision_does_not_continue_into_a_deeper_markdown_heading() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::common::config::AppConfig::from_str("{}", std::path::Path::new("config.yaml")).unwrap();
        let web = WebTool::new(dir.path(), &cfg).unwrap();
        let url = "https://example.com/revision.md";
        web.allow_rule(url, "notices", &[], true).unwrap();
        let text = format!(
            "{}{}{}# Eligibility\nNew members qualify after six months.",
            revision_chunk(
                "Published: June 21, 2021\nThis correction updates the program record.",
                "\n"
            ),
            revision_chunk(
                &format!(
                    "# Reimbursement deadline\n{}A reimbursement request is due by September 12.",
                    "Reimbursement deadline. ".repeat(20)
                ),
                "See the program record "
            ),
            revision_chunk("\n## Office hours\nThe front desk answers on weekdays.", "\n")
        );
        web.cache_page(&revision_page(url, text), None).unwrap();
        let query = Query {
            listing: None,
            comparison: Comparison::for_goal("What eligibility and reimbursement deadlines changed in the correction?"),
            focus: "eligibility reimbursement deadline",
        };
        let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
        let (result, _, _) = read(&web, url, query, false, true, None, &audit, "owner", |_, _| Ok(()))
            .await
            .unwrap();
        let delivered = result["text"].as_str().unwrap();
        assert!(delivered.contains("Published: June 21, 2021"));
        assert!(delivered.contains("due by September 12"));
        assert!(delivered.contains("after six months"), "{delivered}");
        assert_eq!(result["receipts"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn dated_revision_follows_text_before_the_next_heading() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::common::config::AppConfig::from_str("{}", std::path::Path::new("config.yaml")).unwrap();
        let web = WebTool::new(dir.path(), &cfg).unwrap();
        let url = "https://example.com/correction-continuation";
        web.allow_rule(url, "notices", &[], true).unwrap();
        for continuation in ["regional service log.", "#3 in the regional service log."] {
            let text = format!(
                "{}{}{}# Appendix\nSee the eligibility reimbursement deadline in the original notice.",
                revision_chunk(
                    "Published: June 21, 2021\nThis correction updates the program record.",
                    "\n"
                ),
                revision_chunk(
                    &format!(
                        "# Eligibility reimbursement deadline\n{}",
                        "Eligibility reimbursement deadline. ".repeat(20)
                    ),
                    "The decision is documented in the "
                ),
                revision_chunk(
                    &format!("{continuation}\n# Office hours\nThe front desk answers on weekdays."),
                    "\n"
                )
            );
            web.cache_page(&revision_page(url, text), None).unwrap();
            let query = Query {
                listing: None,
                comparison: Comparison::for_goal(
                    "Where did the correction say the eligibility decision is documented?",
                ),
                focus: "eligibility reimbursement deadline",
            };
            let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
            let (result, _, _) = read(&web, url, query, false, true, None, &audit, "owner", |_, _| Ok(()))
                .await
                .unwrap();
            let delivered = result["text"].as_str().unwrap();
            assert!(delivered.contains("Published: June 21, 2021"));
            assert!(delivered.contains("The decision is documented in the"));
            assert!(delivered.contains(continuation));
            assert_eq!(result["receipts"].as_array().unwrap().len(), 3);
        }
    }

    #[tokio::test]
    async fn dated_measure_survives_later_cached_focus_with_three_receipts() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = axum::Router::new().route(
            "/bulletin",
            axum::routing::get(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let padding = "\n\nEquipment remains under inspection. ".repeat(51);
                    let page = format!(
                        "# Operations bulletin\n\n## Issued: 12 June 2023\n{padding}\nAn overnight service interruption is possible, and the planning group projected a 65% chance of an afternoon closure.{padding}\nThe planning group projected a 64% chance of an overnight service interruption.\n{padding}\nOperator logs record a 70% probability for each response-time interval.\n{padding}\nGate access for repair teams is limited to north entrance.\n{padding}\nGate access records are submitted via the service desk.\n{padding}\nGate access permits end upon completion."
                    );
                    ([( "content-type", "text/plain" )], page)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let cfg =
            crate::common::config::AppConfig::from_str("web: {pace_ms: 100}", std::path::Path::new("config.yaml"))
                .unwrap();
        let mut web = WebTool::new(dir.path(), &cfg).unwrap();
        web.test_resolve = Some(("passages.invalid".into(), address));
        let url = format!("http://passages.invalid:{}/bulletin", address.port()); // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
        web.allow_rule(&url, "bulletins", &[], true).unwrap();
        web.allow_rule("https://example.com/", "other", &[], true).unwrap();
        let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
        let goal = "Compare the original and updated bulletin. What probability did each assign to an overnight service interruption, and what are the later access restrictions?";
        let comparison = Comparison::for_goal(goal);
        assert_eq!(comparison.unwrap().event, Some("overnight service interruption"));
        let mut run = RunEvidence::default();
        for focus in ["response-time intervals", "gate access"] {
            let found = read(
                &web,
                &url,
                Query {
                    focus,
                    comparison,
                    listing: None,
                },
                false,
                false,
                None,
                &audit,
                "owner",
                |_, _| Ok(()),
            )
            .await
            .unwrap();
            assert!(found.0["text"].as_str().unwrap().contains("Issued: 12 June 2023"));
            assert!(found.0["text"]
                .as_str()
                .unwrap()
                .contains("64% chance of an overnight service interruption"));
            run.remember(&found.1, comparison);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let (restored, _) = run.restore(&web).unwrap();
        assert_eq!(restored.len(), 3);
        assert!(restored.iter().any(|p| p.text.contains("Issued: 12 June 2023")));
        assert!(restored
            .iter()
            .any(|p| p.text.contains("64% chance of an overnight service interruption")));
        assert!(restored.iter().any(|p| p.text.contains("Gate access")));
        web.deny(&url, true).unwrap();
        assert!(run.restore(&web).unwrap().0.is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn late_passages_survive_and_cache_reuse_respects_refresh_hash_and_revocation() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = axum::Router::new().route("/manual", axum::routing::get(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                ([("content-type", "text/plain")], format!("{}\n\n## Recovery\nThe RECOVERY_ANCHOR requires two independent replicas before failback.\n", "Background material about unrelated widgets.\n\n".repeat(1600)))
            }
        }));
        let app = app.route("/other", axum::routing::get(|| async { "OTHER_PAGE" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let cfg =
            crate::common::config::AppConfig::from_str("web: {pace_ms: 100}", std::path::Path::new("config.yaml"))
                .unwrap();
        let mut web = WebTool::new(dir.path(), &cfg).unwrap();
        web.test_resolve = Some(("passages.invalid".into(), address));
        let url = format!("http://passages.invalid:{}/manual", address.port()); // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
        web.allow_rule(&url, "manuals", &[], true).unwrap();
        web.allow_rule("https://example.com/", "other", &[], true).unwrap();
        let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
        let (first, selected, original) = read(
            &web,
            &url,
            "RECOVERY_ANCHOR",
            true,
            false,
            None,
            &audit,
            "owner",
            |_, _| Ok(()),
        )
        .await
        .unwrap();
        assert!(first["text"].as_str().unwrap().contains("two independent replicas"));
        assert!(selected[0].start > 24_000, "the anchor must be beyond the old prefix");
        let other = format!("http://passages.invalid:{}/other", address.port()); // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
        web.allow_rule(&other, "other", &[], true).unwrap();
        read(
            &web,
            &other,
            "OTHER_PAGE",
            true,
            false,
            None,
            &audit,
            "owner",
            |_, _| Ok(()),
        )
        .await
        .unwrap();
        let (cached, _, cached_original) = read(
            &web,
            &url,
            "RECOVERY_ANCHOR",
            false,
            false,
            None,
            &audit,
            "owner",
            |_, _| Ok(()),
        )
        .await
        .unwrap();
        assert_eq!(cached["cache_reused"], true);
        assert!(original.source_sha256().is_some() && cached_original.source_sha256() == original.source_sha256());
        web.inject(true, "owner").unwrap();
        assert!(web
            .context_text(true, "owner")
            .contains("Background material about unrelated widgets"));
        assert!(!web.context_text(true, "owner").contains("OTHER_PAGE"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        read(
            &web,
            &url,
            "RECOVERY_ANCHOR",
            true,
            false,
            None,
            &audit,
            "owner",
            |_, _| Ok(()),
        )
        .await
        .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        let mut run = RunEvidence::default();
        run.remember(&selected, None);
        run.packet = Some(
            json!({"supported":[{"text":"Two replicas are required.","citations":[{"id":selected[0].id,"quote":"two independent replicas"}]}],"conflicts":[],"inferences":[],"missing":[]}),
        );
        assert!(run.restore(&web).unwrap().1.is_some());
        web.deny(&url, true).unwrap();
        let (restored, packet) = run.restore(&web).unwrap();
        assert!(restored.is_empty() && packet.is_none());
        web.allow_rule(&url, "manuals", &[], true).unwrap();
        let path = web.cache_path(&url);
        let mut page: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        page.as_object_mut().unwrap().remove("original_sha256");
        std::fs::write(&path, page.to_string()).unwrap();
        let (cached, _, original) = read(
            &web,
            &url,
            "RECOVERY_ANCHOR",
            false,
            false,
            None,
            &audit,
            "owner",
            |_, _| Ok(()),
        )
        .await
        .unwrap();
        assert_eq!(cached["cache_reused"], true);
        assert!(original.source_sha256().is_none());
        let (restored, _) = run.restore(&web).unwrap();
        assert!(!restored.is_empty() && restored.iter().all(|p| p.original_sha256.is_none()));
        page["text"] = json!("tampered");
        std::fs::write(&path, page.to_string()).unwrap();
        assert!(run.restore(&web).unwrap().0.is_empty());
        std::fs::remove_file(path).unwrap();
        assert!(run.restore(&web).unwrap().0.is_empty());
        server.abort();
    }

    /// The cache and last-page writes take the policy lock and end in an fsync.
    /// While another thread holds that lock they must wait on the blocking
    /// pool. On this one-thread runtime a write on the runtime thread would
    /// stop the timer below, so the lock would only be released by its timeout.
    #[tokio::test]
    async fn a_held_policy_lock_never_stalls_the_runtime_during_a_read() {
        use std::time::Duration;
        let app = axum::Router::new().route(
            "/page",
            axum::routing::get(|| async { ([("content-type", "text/plain")], "The LOCK_ANCHOR page body.\n") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let cfg =
            crate::common::config::AppConfig::from_str("web: {pace_ms: 100}", std::path::Path::new("config.yaml"))
                .unwrap();
        let mut web = WebTool::new(dir.path(), &cfg).unwrap();
        web.test_resolve = Some(("lock.invalid".into(), address));
        let url = format!("http://lock.invalid:{}/page", address.port()); // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
        web.allow_rule(&url, "pages", &[], true).unwrap();
        let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
        // A fresh read writes the cache and the last page; a reuse writes the last page.
        for refresh in [true, false] {
            let (locked, is_locked) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let lock = web.mutation.clone();
            let holder = std::thread::spawn(move || {
                let _guard = lock.lock().unwrap();
                locked.send(()).unwrap();
                // The timer releases the lock; the timeout only ends a failed run.
                released.recv_timeout(Duration::from_secs(5)).is_ok()
            });
            is_locked.recv().unwrap();
            let timer = async {
                tokio::time::sleep(Duration::from_millis(700)).await;
                let _ = release.send(());
            };
            let (page, ()) = tokio::join!(
                read(
                    &web,
                    &url,
                    "LOCK_ANCHOR",
                    refresh,
                    false,
                    None,
                    &audit,
                    "owner",
                    |_, _| Ok(())
                ),
                timer
            );
            assert_eq!(page.unwrap().0["cache_reused"], !refresh);
            assert!(
                holder.join().unwrap(),
                "refresh={refresh}: a write waited for the policy lock on the runtime thread"
            );
        }
        server.abort();
    }

    #[test]
    fn cut_results_cannot_keep_undelivered_receipts_and_queries_are_bounded() {
        let passage = Passage {
            id: "id".into(),
            source_id: "source".into(),
            url: "https://example.com/".into(),
            title: String::new(),
            heading: String::new(),
            text: "whole passage".into(),
            start: 0,
            end: 13,
            fetched_at: 0.0,
            content_hash: String::new(),
            original_sha256: None,
            whole_lines: 0..13,
            groups: vec![],
            score: 1.0,
        };
        let mut result = json!({"text":"whole pass"});
        assert!(delivered(&mut result, vec![passage.clone()]).is_empty());
        result["text"] = json!("whole passage");
        let mut later = passage.clone();
        later.id = "later".into();
        later.start = 15;
        later.end = 28;
        assert_eq!(delivered(&mut result, vec![passage, later]).len(), 1);
        assert_eq!(result["receipts"][0]["id"], "id");
        let mut run = RunEvidence::default();
        for i in 0..20 {
            run.searched(&format!("query {i}"));
        }
        run.searched("query 19");
        assert_eq!(run.queries.len(), 16);
        assert!(!fresh(crate::common::now_ts() + 10.0, 60));
    }

    /// #1346: only a failure every later read repeats is remembered, and a
    /// read refused while the Firecrawl fallback was off is read again once it
    /// is on.
    #[test]
    fn a_run_remembers_only_reads_that_will_fail_the_same_way() {
        let failed = |status: u64| error("WEB_FETCH_FAILED", "upstream error").detail("status", status);
        let url = "https://site.example/page";
        let mut run = RunEvidence::default();
        // A 5xx, a timeout status or rate limit may clear; other codes are not site answers.
        for failure in [failed(503), failed(408), failed(429), error("WEB_TIMEOUT", "x")] {
            assert!(!run.refused(url, &failure, false), "{failure:?}");
        }
        // A fallback that may clear (quota, a site 5xx it saw) keeps the URL readable.
        let quota = failed(403).detail("fallback", "WEB_FALLBACK_QUOTA");
        let flaky = failed(403)
            .detail("fallback_status", 503)
            .detail("fallback", "WEB_FETCH_FAILED");
        assert!(!run.refused(url, &quota, true));
        assert!(!run.refused(url, &flaky, true));
        assert!(run.refusal(url, true).is_none());
        // The renderer refused too: remembered, whether or not the fallback stays on.
        let both = failed(403)
            .detail("fallback_status", 403)
            .detail("fallback", "WEB_FETCH_FAILED");
        assert!(run.refused(url, &both, true));
        assert_eq!(run.refusal(url, false).unwrap().details["fallback"], "WEB_FETCH_FAILED");
        // Refused with the fallback off: read again once it is on.
        let other = "https://site.example/missing";
        assert!(run.refused(other, &failed(404), false));
        assert_eq!(run.refusal(other, false).unwrap().details["status"], 404);
        assert!(run.refusal(other, true).is_none());
        // A 404 the fallback was on for and did not escalate repeats either way.
        assert!(run.refused(other, &failed(404), true));
        assert!(run.refusal(other, true).is_some());
        assert!(run.refused(other, &error("WEB_REDIRECT_REFUSED", "x"), true));
        // Bounded: the oldest is forgotten first.
        for i in 0..MAX_REFUSED {
            assert!(run.refused(&format!("https://site.example/{i}"), &failed(410), false));
        }
        assert!(run.refusal(url, false).is_none());
        assert!(run.refusal(other, false).is_none());
        assert!(run.refusal("https://site.example/0", false).is_some());
    }
}
