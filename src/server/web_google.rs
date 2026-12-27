//! Google result listings, distinct from permission to read linked pages.
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use scraper::{ElementRef, Selector};
use serde::Serialize;
use serde_json::{json, Value};

use super::web_policy::{canonical_url, error};
use super::web_provider::{falls_through, hop_budget, plan_hops, timed_hops, Hop, SearchProvider};
use super::web_search::{parse_html, run_web_cpu, WebTool};
use crate::common::audit::Audit;
use crate::common::errors::Result;

/// Public Google answers bursts with challenges: chat searches there are at
/// least this far apart whatever `web.pace_ms` says. SerpAPI is never paced.
pub(crate) const PUBLIC_SEARCH_PACE_FLOOR_MS: u64 = 3000;
const SERPAPI_ENDPOINT: &str = "https://serpapi.com/search.json";

/// When the next public Google request may leave, or `WEB_SEARCH_PACED` when
/// that is not before the call's own deadline (never block past it).
pub(super) fn public_pace(
    last: Option<tokio::time::Instant>,
    pace_ms: u64,
    deadline: tokio::time::Instant,
) -> Result<Option<tokio::time::Instant>> {
    let Some(last) = last else {
        return Ok(None);
    };
    let ready = last + Duration::from_millis(pace_ms.max(PUBLIC_SEARCH_PACE_FLOOR_MS));
    if ready >= deadline {
        return Err(error(
            "WEB_SEARCH_PACED",
            "public Google searches are paced and the next one cannot start within web.request_seconds; do not retry web_search this turn",
        ));
    }
    Ok(Some(ready))
}

/// The notice on every search listing.
pub(crate) const SEARCH_NOTICE: &str =
    "Search-provider listings only. Linked pages have not been fetched and require their own URL permission.";

fn blocked() -> crate::common::errors::HarnessError {
    error("WEB_GOOGLE_BLOCKED", "Public Google refused or redirected the request.")
}

/// The `details` key of a public Google policy refusal: its remedy, naming no
/// key, which a keyed hop's failure repeats when the fallback is refused.
const GOOGLE_REMEDY: &str = "public_google_remedy";

/// Why the URL policy permits none of the public Google search URLs (#1311).
/// A blocked rule wins over every allow rule (`Policy::permits`), so an allow
/// pattern is offered only for a candidate no blocked rule covers.
#[derive(Debug, PartialEq, Eq)]
struct GoogleRefusal {
    /// Origins of the candidates a blocked rule covers, in candidate order.
    blocked: Vec<String>,
    /// The allow pattern for the first candidate no blocked rule covers.
    allow: Option<String>,
    /// An allowlist with no rules (`Policy::refuses_all`).
    empty: bool,
}

impl GoogleRefusal {
    fn of(policy: &super::web_policy::Policy, candidates: &[url::Url]) -> Self {
        let (blocked, open): (Vec<&url::Url>, Vec<&url::Url>) = candidates.iter().partition(|url| policy.blocks(url));
        Self {
            blocked: blocked.iter().map(|url| url.origin().ascii_serialization()).collect(),
            allow: open
                .first()
                .map(|url| format!("{}/*", url.origin().ascii_serialization())),
            empty: policy.refuses_all(),
        }
    }

    /// The first candidate the URL policy permits: the URL a keyless search
    /// sends. A path rule such as `https://www.google.com/*` permits every
    /// query; an exact-URL rule permits only the query it names.
    fn first_permitted(policy: &super::web_policy::Policy, candidates: &[url::Url]) -> Option<url::Url> {
        if policy.refuses_all() {
            return None;
        }
        candidates
            .iter()
            .find_map(|url| policy.authorize(url.as_str(), None).ok())
    }

    /// The one step that would permit public Google search.
    fn remedy(&self) -> String {
        let blocked = self.blocked.join(" and ");
        match &self.allow {
            Some(allow) if self.blocked.is_empty() => format!("/web allow {allow} permits it."),
            Some(allow) => format!(
                "a blocked rule covers public Google search on {blocked}, and an allow rule cannot override it; /web allow {allow} permits it."
            ),
            None => format!(
                "a blocked rule covers public Google search on {blocked}, and a block wins over every allow rule. /web status lists blocked rules; an administrator can remove one with /web unblock."
            ),
        }
    }

    /// The search's refusal. `key_unset` is keyless `auto`, the one mode that
    /// read the SerpAPI key and found none; no other mode's text names a key.
    fn error(&self, key_unset: bool) -> crate::common::errors::HarnessError {
        let remedy = self.remedy();
        let failure = match (self.empty && self.blocked.is_empty(), key_unset) {
            (true, true) => error(
                "WEB_ALLOWLIST_EMPTY",
                "no SerpAPI key is configured and no URL rule permits public Google; add a SerpAPI key in API Keys (no URL rule needed) or /web allow https://www.google.com/*",
            ),
            (true, false) => crate::common::errors::HarnessError::new(
                "WEB_ALLOWLIST_EMPTY",
                format!("No URL rule permits public Google; {remedy}"),
            ),
            (false, _) if self.blocked.is_empty() => error(
                "WEB_GOOGLE_PERMISSION",
                "Public Google needs a URL rule for the exact search URL or a pattern such as https://www.google.com/*.",
            ),
            (false, _) => crate::common::errors::HarnessError::new(
                "WEB_GOOGLE_PERMISSION",
                format!("Public Google search is refused: {remedy}"),
            ),
        };
        failure.with_details(json!({ GOOGLE_REMEDY: remedy }))
    }
}

/// A provider paused after it refused us, and why.
#[derive(Debug, Clone)]
pub(super) struct Pause {
    ends: Instant,
    until_unix: u64,
    code: String,
}

/// Per-provider pause after a refusal, so a `/loop` stops asking a provider that
/// will refuse again. In memory only: a restart clears it.
#[derive(Debug, Default)]
pub(crate) struct SearchCooldown(Mutex<HashMap<&'static str, Pause>>);

/// How long a refusal pauses its provider; `None` keeps the provider loud. A
/// rejected key is the operator's error and must fail on every search.
fn cooldown_seconds(provider: &str, code: &str, now_unix: u64, public_sec: u64, quota_sec: u64) -> Option<u64> {
    match (provider, code) {
        ("google-public", "WEB_GOOGLE_CHALLENGE" | "WEB_GOOGLE_BLOCKED") => Some(public_sec),
        // Keyed providers cap searches per window (SerpAPI per clock hour): 0 waits
        // for the next hour boundary.
        ("google-serpapi" | "tavily", "WEB_SEARCH_QUOTA") | ("firecrawl", "WEB_FALLBACK_QUOTA") if quota_sec == 0 => {
            Some(3600 - now_unix % 3600)
        }
        ("google-serpapi" | "tavily", "WEB_SEARCH_QUOTA") | ("firecrawl", "WEB_FALLBACK_QUOTA") => Some(quota_sec),
        _ => None,
    }
}

impl SearchCooldown {
    pub(super) fn holding(&self, provider: &str, now: Instant) -> Option<Pause> {
        let mut paused = self.0.lock().unwrap_or_else(|p| p.into_inner());
        match paused.get(provider) {
            Some(pause) if pause.ends > now => Some(pause.clone()),
            Some(_) => {
                paused.remove(provider);
                None
            }
            None => None,
        }
    }

    /// Pause `provider` when `code` calls for it; returns the wall-clock end.
    pub(super) fn start(
        &self,
        provider: &'static str,
        code: &str,
        limits: &super::web_search::Limits,
        now: Instant,
        now_unix: u64,
    ) -> Option<u64> {
        let seconds = cooldown_seconds(
            provider,
            code,
            now_unix,
            limits.search_cooldown_public_sec,
            limits.search_cooldown_quota_sec,
        )?;
        let until_unix = now_unix + seconds;
        self.0.lock().unwrap_or_else(|p| p.into_inner()).insert(
            provider,
            Pause {
                ends: now + Duration::from_secs(seconds),
                until_unix,
                code: code.into(),
            },
        );
        Some(until_unix)
    }
}

pub(super) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `HH:MM` in the server's local time zone.
#[cfg(unix)]
fn local_hhmm(unix: u64) -> String {
    let at = unix as libc::time_t;
    // SAFETY: an all-zero `tm` is valid, and localtime_r writes only into it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&at, &mut tm) }.is_null() {
        return format!("{:02}:{:02} UTC", unix / 3600 % 24, unix / 60 % 60);
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

pub(super) fn cooldown_error(provider: &str, pause: &Pause) -> crate::common::errors::HarnessError {
    let label = match provider {
        "google-public" => "Public Google",
        "tavily" => "Tavily",
        _ => "SerpAPI",
    };
    error(
        "WEB_SEARCH_COOLDOWN",
        &format!(
            "{label} search is cooling down until {} after {}; do not retry web_search before then.",
            local_hhmm(pause.until_unix),
            pause.code
        ),
    )
}

#[derive(Debug, Serialize)]
pub(super) struct SearchResult {
    pub(super) rank: usize,
    pub(super) title: String,
    pub(super) url: String,
    pub(super) snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) provider_rank: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) provider_score: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) highlights: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) source_date: Option<String>,
    /// Query words the provider says this result lacks (SerpAPI `missing`):
    /// a relevance signal, so a model need not read a page to learn it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) missing_terms: Vec<String>,
}

pub(super) fn add_result(
    rows: &mut Vec<SearchResult>,
    seen: &mut BTreeSet<String>,
    title: &str,
    raw: &str,
    snippet: &str,
    limit: usize,
) {
    if rows.len() >= limit || title.trim().is_empty() {
        return;
    }
    let Ok(url) = canonical_url(raw) else {
        return;
    };
    if !seen.insert(url.to_string()) {
        return;
    }
    rows.push(SearchResult {
        rank: rows.len() + 1,
        title: crate::common::clip_chars(title.trim(), 300),
        url: url.to_string(),
        snippet: crate::common::clip_chars(snippet.trim(), 1000),
        provider_rank: None,
        provider_score: None,
        highlights: Vec::new(),
        source_date: None,
        missing_terms: Vec::new(),
    });
}

/// Listing-wide facts a model needs to read the rows right, as plain text that
/// grants nothing (grants come only from `results[].url`): the query Google
/// actually ran when it rewrote this one, a spelling it suggests instead, and
/// up to five related queries to refine with. Never a provider-written answer:
/// `answer_box`, `knowledge_graph` and `ai_overview` are not read, as Tavily's
/// `answer` is not.
pub(super) type Extras = serde_json::Map<String, Value>;

fn listing_extras(query: &str, value: &Value) -> Extras {
    let text = |v: &Value, max: usize| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| crate::common::clip_chars(s, max))
    };
    let mut extras = Extras::new();
    let info = &value["search_information"];
    let rewrite = text(&info["showing_results_for"], 200);
    if let Some(rewrite) = &rewrite {
        extras.insert("showing_results_for".into(), json!(rewrite));
    }
    if let Some(fix) = text(&info["spelling_fix"], 200).filter(|fix| Some(fix) != rewrite.as_ref()) {
        extras.insert("spelling_suggestion".into(), json!(fix));
    }
    let mut seen = BTreeSet::from([query.trim().to_lowercase()]);
    let related: Vec<String> = value["related_searches"]
        .as_array()
        .into_iter()
        .flatten()
        .take(20)
        .filter_map(|row| text(&row["query"], 100))
        .filter(|q| seen.insert(q.to_lowercase()))
        .take(5)
        .collect();
    if !related.is_empty() {
        extras.insert("related_queries".into(), json!(related));
    }
    extras
}

#[cfg(test)]
fn api_results(body: &[u8], limit: usize) -> Result<Vec<SearchResult>> {
    api_listing("", body, limit).map(|(rows, _)| rows)
}

fn api_listing(query: &str, body: &[u8], limit: usize) -> Result<(Vec<SearchResult>, Extras)> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| error("WEB_SEARCH_RESPONSE", "invalid search response"))?;
    let items = value.get("organic_results").and_then(Value::as_array);
    // A search Google answered with no results is HTTP 200, status "Success",
    // `organic_results_state: "Fully empty"`, no `organic_results`, and an
    // `error` ("Google hasn't returned any results for this query.";
    // serpapi.com/api-status-and-error-codes). That is a clean zero-result
    // answer, which ends the search (`web_provider::falls_through`), not a
    // provider error that sends the query on to public Google.
    let fully_empty = items.is_none()
        && value["search_information"]["organic_results_state"]
            .as_str()
            .is_some_and(|state| state.eq_ignore_ascii_case("fully empty"));
    if value.get("error").is_some() && !(fully_empty && value["search_metadata"]["status"] != "Error") {
        return Err(error("WEB_SEARCH_PROVIDER", "search provider returned an error"));
    }
    if items.is_none() && !fully_empty {
        return Err(error("WEB_SEARCH_RESPONSE", "search result listing is missing"));
    }
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    for item in items.into_iter().flatten().take(100) {
        let before = rows.len();
        add_result(
            &mut rows,
            &mut seen,
            item["title"].as_str().unwrap_or(""),
            item["link"].as_str().unwrap_or(""),
            item["snippet"].as_str().unwrap_or(""),
            limit,
        );
        if rows.len() > before {
            let row = rows.last_mut().unwrap();
            row.provider_rank = item["position"].as_u64().filter(|n| *n > 0);
            row.highlights = item["snippet_highlighted_words"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .take(8)
                .map(|s| crate::common::clip_chars(s, 80))
                .collect();
            row.source_date = item["date"].as_str().map(|s| crate::common::clip_chars(s, 80));
            row.missing_terms = item["missing"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(8)
                .map(|s| crate::common::clip_chars(s, 40))
                .collect();
        }
    }
    Ok((rows, listing_extras(query, &value)))
}

/// One `site:` or `-site:` word as (excluded, host, path). `None` leaves the
/// word to the provider: a constraint that cannot be read must not drop rows. A leading dot (`site:.gov`, `site:*.gov`) names a whole suffix, and a
/// path counts up to its first wildcard.
fn site_constraint(word: &str) -> Option<(bool, String, String)> {
    let word = word.trim_start_matches('(');
    let (excluded, word) = (word.starts_with('-'), word.trim_start_matches('-'));
    let raw = word
        .split_at_checked(5)
        .filter(|(name, _)| name.eq_ignore_ascii_case("site:"))?
        .1
        .trim_end_matches([')', ',', ';', '.', '"', '\''])
        .trim_start_matches(['"', '\'']);
    let raw = match raw.split_once("://") {
        Some((scheme, rest)) if ["http", "https"].iter().any(|s| scheme.eq_ignore_ascii_case(s)) => rest,
        _ => raw,
    };
    let bare = raw.trim_start_matches("*").trim_start_matches('.');
    let url = url::Url::parse(&format!("https://{bare}")).ok()?;
    let host = url.host_str()?;
    let readable = host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
    if !readable || (!host.contains('.') && bare == raw) {
        return None;
    }
    let path = url.path().split('*').next().unwrap_or("/");
    Some((excluded, host.to_string(), path.to_string()))
}

/// Provider `site:` echoes are hints; enforce recognizable host/path constraints locally.
fn filter_sites(query: &str, value: &mut Value) {
    // A negated group negates words this reads one by one: leave it to the provider.
    let negated_sites = |group: &str| {
        group
            .split(')')
            .next()
            .is_some_and(|words| words.to_ascii_lowercase().contains("site:"))
    };
    if query.split("-(").skip(1).any(negated_sites) {
        return;
    }
    let mut constraints: Vec<_> = query.split_whitespace().filter_map(site_constraint).collect();
    // One site this cannot read (`site:.gov OR site:edu`) opens the whole choice.
    let unread = query.split_whitespace().any(|word| {
        let word = word.trim_start_matches('(').to_ascii_lowercase();
        word.starts_with("site:") && site_constraint(&word).is_none()
    });
    constraints.retain(|(excluded, ..)| *excluded || !unread);
    if constraints.is_empty() {
        return;
    }
    if let Some(rows) = value["results"].as_array_mut() {
        let before = rows.len();
        rows.retain(|row| {
            let Some(url) = row["url"].as_str().and_then(|s| url::Url::parse(s).ok()) else {
                return false;
            };
            let matches = |wanted: &str, path: &str| {
                let host = url.host_str().unwrap_or("");
                (host == wanted || host.ends_with(&format!(".{wanted}"))) && url.path().starts_with(path)
            };
            !constraints
                .iter()
                .any(|(excluded, host, path)| *excluded && matches(host, path))
                && (constraints.iter().all(|(excluded, ..)| *excluded)
                    || constraints
                        .iter()
                        .any(|(excluded, host, path)| !excluded && matches(host, path)))
        });
        let removed = before - rows.len();
        for (index, row) in rows.iter_mut().enumerate() {
            row["rank"] = json!(index + 1);
        }
        if removed > 0 {
            value["filtered_results"] = json!(removed);
        }
    }
}

fn public_results(
    body: &str,
    limit: usize,
    max_handles: usize,
    checkpoint: &dyn Fn() -> Result<()>,
) -> Result<Vec<SearchResult>> {
    checkpoint()?;
    let html = parse_html(body, max_handles, checkpoint)?;
    let anchors = Selector::parse("a[href]").unwrap();
    let headings = Selector::parse("h3").unwrap();
    let linked_headings = Selector::parse("a[href] h3").unwrap();
    let base = url::Url::parse("https://www.google.com/").unwrap();
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    for anchor in html.select(&anchors) {
        checkpoint()?;
        let Some(heading) = anchor.select(&headings).next() else {
            continue;
        };
        let Some(raw) = anchor.value().attr("href") else {
            continue;
        };
        let Ok(mut url) = base.join(raw) else {
            continue;
        };
        if url.host_str() == Some("www.google.com") && url.path() == "/url" {
            let target = url
                .query_pairs()
                .find(|(k, _)| matches!(k.as_ref(), "q" | "url"))
                .map(|(_, v)| v.into_owned());
            let Some(target) = target.and_then(|v| canonical_url(&v).ok()) else {
                continue;
            };
            url = target;
        }
        if matches!(url.host_str(), Some("www.google.com" | "google.com")) {
            continue;
        }
        let title = heading.text().collect::<Vec<_>>().join(" ");
        let before = rows.len();
        let (date, snippet) = public_snippet(anchor, &linked_headings);
        add_result(&mut rows, &mut seen, &title, url.as_str(), &snippet, limit);
        if rows.len() > before {
            rows.last_mut().unwrap().source_date = date;
        }
    }
    // A page with result links is a listing, whatever words it contains: a
    // search about "unusual traffic" or reCAPTCHA returns titles and snippets
    // that say so. Looking for the challenge markers anywhere in the body, before
    // parsing, read such a listing as a challenge and paused public search for
    // `web.search_cooldown_public_sec`. Only a page without results is one.
    if rows.is_empty() {
        let lower = body.to_ascii_lowercase();
        if [
            "/httpservice/retry/enablejs",
            "unusual traffic",
            "g-recaptcha",
            "consent.google.com",
            "enable javascript to continue",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
        {
            return Err(error(
                "WEB_GOOGLE_CHALLENGE",
                "Public Google requires JavaScript or CAPTCHA.",
            ));
        }
        if !lower.contains("did not match any documents") {
            return Err(error(
                "WEB_GOOGLE_UNREADABLE",
                "Public Google returned no recognizable result listing.",
            ));
        }
    }
    checkpoint()?;
    Ok(rows)
}

/// How far above a result link its own block may be: Google nests a result's
/// text a few levels from its link, and a bound keeps the walk cheap.
const RESULT_BLOCK_DEPTH: usize = 8;
/// A public snippet is the block's own text, so it is cut nearer a provider
/// snippet's length than the 1,000 characters every listing allows.
const PUBLIC_SNIPPET_CHARS: usize = 400;

/// The text Google shows under one organic result link, found without class
/// names (they change): the largest ancestor of `anchor`, up to
/// [`RESULT_BLOCK_DEPTH`] levels, that holds no other result link. Its text
/// after the link (so not the title, breadcrumb or anything placed before the
/// card) and outside scripts or styles is the snippet. A leading date
/// ("Mar 5, 2024 — ", "3 days ago · ") moves to `source_date`, as SerpAPI's
/// `date` does. Empty when the link stands alone.
///
/// The block is trusted only when the walk stopped because the next ancestor
/// holds another result, making it one slot among several. When it reaches
/// `body` or the depth limit first, nothing bounds it from the page's other
/// modules, so the result gets no snippet and no date; its title, URL and rank
/// come from elsewhere and stay. Known limit: a module nested after the
/// snippet inside a proven slot cannot be told apart by structure, so it can
/// add to the snippet's tail (cut at [`PUBLIC_SNIPPET_CHARS`]) but never set
/// the date, which must lead.
fn public_snippet(anchor: ElementRef<'_>, linked_headings: &Selector) -> (Option<String>, String) {
    let mut block = None;
    let mut proven = false;
    for node in anchor.ancestors().take(RESULT_BLOCK_DEPTH) {
        let Some(element) = ElementRef::wrap(node) else {
            break;
        };
        // The neighbour test comes first: result slots directly under `body`
        // are still proven by each other.
        if element.select(linked_headings).nth(1).is_some() {
            proven = true;
            break;
        }
        if matches!(element.value().name(), "body" | "html") {
            break;
        }
        block = Some(element);
    }
    let Some(block) = block.filter(|_| proven) else {
        return (None, String::new());
    };
    let mut text = String::new();
    let mut after_link = false;
    for node in block.descendants() {
        if node.id() == anchor.id() {
            after_link = true;
            continue;
        }
        let Some(piece) = node.value().as_text() else {
            continue;
        };
        let outside = node.ancestors().all(|up| {
            up.id() != anchor.id()
                && !ElementRef::wrap(up).is_some_and(|el| matches!(el.value().name(), "script" | "style"))
        });
        if after_link && outside {
            text.push_str(piece);
            text.push(' ');
        }
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let (date, snippet) = split_leading_date(&text);
    (date, crate::common::clip_chars(snippet, PUBLIC_SNIPPET_CHARS))
}

/// A snippet's leading date and the text after its separator, when the start
/// reads as one: "Mar 5, 2024", "5 Mar 2024" or "3 days ago".
fn split_leading_date(text: &str) -> (Option<String>, &str) {
    static DATE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"^(?:[A-Z][a-z]{2,8}\.? \d{1,2}, \d{4}|\d{1,2} [A-Z][a-z]{2,8}\.? \d{4}|\d{1,2} (?:second|minute|hour|day|week|month|year)s? ago)$",
        )
        .expect("static pattern")
    });
    for separator in [" — ", " · ", " - "] {
        if let Some((head, tail)) = text.split_once(separator) {
            if head.chars().count() <= 24 && DATE.is_match(head) {
                return (Some(head.to_string()), tail);
            }
        }
    }
    (None, text)
}

impl WebTool {
    /// The public Google search URLs a keyless search tries, in order.
    fn public_google_bases(&self) -> Vec<url::Url> {
        match self.public_search_fixture() {
            Some(fixture) => vec![fixture],
            None => ["https://www.google.com/search", "https://google.com/search"]
                .into_iter()
                .map(|base| url::Url::parse(base).unwrap())
                .collect(),
        }
    }

    /// The search URLs a keyless search tries for `query`, in order.
    fn public_google_candidates(&self, query: &str, count: usize) -> Vec<url::Url> {
        self.public_google_bases()
            .into_iter()
            .map(|mut url| {
                url.query_pairs_mut()
                    .append_pair("q", query)
                    .append_pair("num", &count.to_string());
                url
            })
            .collect()
    }

    /// `/web status`'s view of public Google under `policy`: whether a keyless
    /// search may send, the origins a blocked rule covers, and the allow
    /// pattern for the first one none does (#1311). `permitted` is decided by
    /// the check a search uses, on a sample query, so an exact-URL rule for one
    /// query reads as not permitted. The console words its setup advice from
    /// this, so it never offers a rule that is already there or that a block
    /// would override.
    pub(super) fn public_google_status(&self, policy: &super::web_policy::Policy) -> Value {
        let candidates = self.public_google_candidates("status", 10);
        let refusal = GoogleRefusal::of(policy, &candidates);
        json!({
            "permitted": GoogleRefusal::first_permitted(policy, &candidates).is_some(),
            "blocked": refusal.blocked,
            "allow": refusal.allow,
        })
    }

    /// Read the saved SerpAPI key on demand. An explicit process environment still wins
    /// unless this process loaded the saved value itself (`search_key_from_file`).
    pub(super) fn search_key(&self) -> Result<String> {
        self.provider_key("SERPAPI_API_KEY", self.search_key_from_file)
    }

    /// Read the saved Tavily key on demand, under the same precedence as SerpAPI's.
    pub(super) fn tavily_key(&self) -> Result<String> {
        self.provider_key("TAVILY_API_KEY", self.tavily_key_from_file)
    }

    /// `search_key`, read on the blocking pool (see `provider_key_off_worker`).
    pub(super) async fn search_key_off_worker(&self) -> Result<String> {
        self.provider_key_off_worker("SERPAPI_API_KEY", self.search_key_from_file)
            .await
    }

    /// `tavily_key`, read on the blocking pool (see `provider_key_off_worker`).
    pub(super) async fn tavily_key_off_worker(&self) -> Result<String> {
        self.provider_key_off_worker("TAVILY_API_KEY", self.tavily_key_from_file)
            .await
    }

    /// `provider_key` for async callers. The OS credential store takes a global
    /// lock and makes a blocking Keychain or Secret Service call, so a locked or
    /// slow store must stall a blocking-pool thread, never a runtime worker (where
    /// no timeout could fire until it returned).
    pub(super) async fn provider_key_off_worker(&self, name: &'static str, loaded_from_file: bool) -> Result<String> {
        let tool = self.clone();
        let key = tokio::task::spawn_blocking(move || tool.provider_key(name, loaded_from_file))
            .await
            .map_err(|_| {
                error(
                    "WEB_SEARCH_KEY_UNAVAILABLE",
                    "Cannot read the saved search key; check API Keys and credential-file permissions",
                )
            })??;
        self.check_enabled()?;
        Ok(key)
    }

    pub(super) fn provider_key(&self, name: &str, loaded_from_file: bool) -> Result<String> {
        if self.plaintext_key_file {
            if !loaded_from_file {
                if let Ok(key) = std::env::var(name) {
                    return Ok(key.trim().to_string());
                }
            }
            let path = self.tools_dir.parent().unwrap_or(&self.tools_dir).join(".env");
            return super::env_keys::read_startup_keys(&path)
                .map(|mut keys| keys.remove(name).unwrap_or_default())
                .map_err(|_| {
                    error(
                        "WEB_SEARCH_KEY_UNAVAILABLE",
                        "Cannot read the saved search key; check API Keys and credential-file permissions",
                    )
                });
        }
        if !loaded_from_file {
            if let Ok(key) = std::env::var(name) {
                return Ok(key.trim().to_string());
            }
        }
        let home = self.tools_dir.parent().unwrap_or(&self.tools_dir);
        let store = crate::common::credential_store::OsCredentialStore::for_home(home);
        match super::env_keys::stored_provider_key(&store, &home.join(".env"), name) {
            Ok(value) => Ok(value),
            Err(crate::common::credential_store::StoreError::Unavailable) => Ok(String::new()),
            Err(_) => Err(error(
                "WEB_SEARCH_KEY_UNAVAILABLE",
                "Cannot read the saved search key. Check API Keys for a pending import or store error",
            )),
        }
    }

    /// Time held back for a final public Google hop: the pacing wait still due
    /// before its request may leave (none when the last public search is older
    /// than the pace), plus one second for the request. Before, the whole pace
    /// (at least 3 s) was held back on every search, which halved a keyed
    /// provider's share of an 8 s deadline.
    pub(super) fn public_search_reserve(&self) -> Duration {
        let pace = Duration::from_millis(self.limits.pace_ms.max(PUBLIC_SEARCH_PACE_FLOOR_MS));
        let last = *self.public_search_sent.lock().unwrap_or_else(|p| p.into_inner());
        let due = last.map_or(Duration::ZERO, |sent| {
            (sent + pace).saturating_duration_since(tokio::time::Instant::now())
        });
        due + Duration::from_secs(1)
    }

    /// `web.search.provider` picks the backend; `auto` lets a key choose the fixed
    /// SerpAPI Google backend. A key is sent only to its own provider's fixed
    /// endpoint, never to Google, another provider or a returned result
    /// URL. Fallback hops (`web.search.fallback_*`) both ship on; see
    /// `plan_hops`.
    pub async fn google_search(&self, query: &str, count: usize, enabled: bool, audit: &Audit) -> Result<Value> {
        self.google_search_at(
            query,
            count,
            enabled,
            audit,
            url::Url::parse(SERPAPI_ENDPOINT).expect("fixed provider endpoint"),
        )
        .await
    }

    // Only the fixed endpoint above is reachable in production; fixtures supply a loopback server.
    async fn google_search_at(
        &self,
        query: &str,
        count: usize,
        enabled: bool,
        audit: &Audit,
        endpoint: url::Url,
    ) -> Result<Value> {
        self.validate_provider_search(query, count, enabled)?;
        let gate = self
            .search_gate
            .clone()
            .try_acquire_owned()
            .map_err(|_| error("WEB_BUSY", "a web search is already running"))?;
        self.provider_search_held(&gate, query, count, enabled, audit, endpoint)
            .await
    }

    /// The home has one search slot, which a `/web` command, a crawl or a
    /// research run can hold. `google_search` refuses `WEB_BUSY` at once; a
    /// chat or `/loop` turn takes the slot here instead, waiting up to
    /// `web.request_seconds` (#1346). A search that would be refused is
    /// refused before the wait. The caller rechecks the account after the wait
    /// and then searches with [`Self::search_holding`], which checks again.
    pub(super) async fn wait_for_search_slot(
        &self,
        query: &str,
        count: usize,
        audit: &Audit,
    ) -> Result<tokio::sync::OwnedSemaphorePermit> {
        self.validate_provider_search(query, count, true)?;
        if let Ok(slot) = self.search_gate.clone().try_acquire_owned() {
            return Ok(slot);
        }
        let started = tokio::time::Instant::now();
        let bound = Duration::from_secs(self.limits.request_seconds);
        let slot = tokio::time::timeout(bound, self.search_gate.clone().acquire_owned())
            .await
            .ok()
            .and_then(std::result::Result::ok);
        audit.log(json!({"event":"web_search_slot_wait",
            "waited_ms":u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),"acquired":slot.is_some()}));
        slot.ok_or_else(|| {
            error(
                "WEB_BUSY",
                &format!(
                    "another web search, read or research run held the search slot for {} s",
                    self.limits.request_seconds
                ),
            )
        })
    }

    pub(super) async fn search_holding(
        &self,
        gate: &tokio::sync::OwnedSemaphorePermit,
        query: &str,
        count: usize,
        audit: &Audit,
    ) -> Result<Value> {
        self.validate_provider_search(query, count, true)?;
        self.provider_search_held(
            gate,
            query,
            count,
            true,
            audit,
            url::Url::parse(SERPAPI_ENDPOINT).expect("fixed provider endpoint"),
        )
        .await
    }

    fn validate_provider_search(&self, query: &str, count: usize, enabled: bool) -> Result<()> {
        if query.trim().is_empty() || query.chars().count() > 200 || !(1..=10).contains(&count) {
            return Err(error(
                "WEB_BAD_QUERY",
                "search needs a query of 1–200 characters and 1–10 results",
            ));
        }
        if !enabled {
            return Err(error("WEB_DISABLED", "web access is disabled"));
        }
        self.check_enabled()
    }

    async fn provider_search_held(
        &self,
        gate: &tokio::sync::OwnedSemaphorePermit,
        query: &str,
        count: usize,
        enabled: bool,
        audit: &Audit,
        endpoint: url::Url,
    ) -> Result<Value> {
        if !std::sync::Arc::ptr_eq(gate.semaphore(), &self.search_gate) {
            return Err(error("WEB_BUSY", "search requires this home's active search permit"));
        }
        // The saved key is read only when a SerpAPI hop could run.
        let reads_key = match &self.search_provider {
            SearchProvider::GooglePublic => false,
            SearchProvider::Tavily => self.search_fallback.to_serpapi,
            SearchProvider::Auto | SearchProvider::Serpapi => true,
        };
        let key = if reads_key {
            self.search_key_off_worker().await?
        } else {
            String::new()
        };
        let keyed = !key.trim().is_empty();
        if self.search_provider == SearchProvider::Serpapi && !keyed {
            return Err(error(
                "WEB_SEARCH_KEY_MISSING",
                "web.search.provider is serpapi but no SerpAPI key is active; add one in API Keys",
            ));
        }
        // A forced Tavily provider without its key is the operator's error: loud, no
        // fallback. `auto` reads the key too: when one is saved it is searched first.
        let tavily_key = match &self.search_provider {
            SearchProvider::Tavily => {
                let tavily = self.tavily_key_off_worker().await?;
                if tavily.trim().is_empty() {
                    return Err(error(
                        "WEB_SEARCH_KEY_MISSING",
                        "web.search.provider is tavily but no Tavily key is active; add one in API Keys",
                    ));
                }
                tavily
            }
            SearchProvider::Auto => self.tavily_key_off_worker().await?,
            SearchProvider::Serpapi | SearchProvider::GooglePublic => String::new(),
        };
        let tavily_keyed = !tavily_key.trim().is_empty();
        let hops = plan_hops(&self.search_provider, keyed, tavily_keyed, &self.search_fallback);
        // One broker decision, one search gate and one deadline for the whole chain:
        // fallback never makes a search longer or more concurrent than one search.
        self.gate_tool("web_search", &[query.into()], enabled, audit)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(self.limits.request_seconds);
        let mut fallback_from: Vec<&str> = Vec::new();
        let mut capped_providers = Vec::new();
        // The last keyed hop's failure: the cause when policy refuses its fallback.
        let mut keyed_failure: Option<crate::common::errors::HarnessError> = None;
        for (index, hop) in hops.iter().copied().enumerate() {
            self.check_enabled()?;
            let next = hops.get(index + 1).copied();
            let started = tokio::time::Instant::now();
            // A later hop that is cooling down answers without a request: it
            // takes no share. The public reserve is the pacing wait still due.
            let timed = timed_hops(&hops[index..], |hop| {
                self.search_cooldown.holding(hop.name(), Instant::now()).is_some()
            });
            let budget = hop_budget(
                deadline.saturating_duration_since(started),
                &timed,
                self.public_search_reserve(),
            );
            if budget.is_zero() {
                audit
                    .log(json!({"event":"web_search_attempt","provider":hop.name(),"code":"exhausted_before_attempt"}));
                return Err(error(
                    "WEB_TIMEOUT",
                    "search deadline exceeded before the next provider",
                ));
            }
            let hop_deadline = started + budget;
            if hop == Hop::Serpapi && !fallback_from.is_empty() {
                if let Some(count) = self
                    .search_fallback_burst
                    .note(unix_now(), self.search_fallback.alert_per_hour)
                {
                    audit.log(json!({"event":"web_search_fallback_burst","provider":hop.name(),
                        "count":count,"threshold":self.search_fallback.alert_per_hour}));
                }
            }
            let expected_key = match hop {
                Hop::Serpapi => Some(key.clone()),
                // Keyless auto: a key saved mid-search still discards public listings.
                Hop::GooglePublic if self.search_provider == SearchProvider::Auto && !keyed => Some(String::new()),
                _ => None,
            };
            let attempt = async {
                match hop {
                    Hop::Tavily => {
                        self.tavily_listing(query, count, audit, self.tavily_endpoint(), tavily_key.trim())
                            .await
                    }
                    Hop::Serpapi | Hop::GooglePublic => {
                        let public = hop == Hop::GooglePublic;
                        self.google_hop(
                            query,
                            count,
                            enabled,
                            audit,
                            endpoint.clone(),
                            if public { "" } else { key.trim() },
                            expected_key,
                            public && self.search_provider == SearchProvider::Auto && !tavily_keyed,
                            hop_deadline,
                        )
                        .await
                    }
                }
            };
            let result = tokio::time::timeout_at(hop_deadline, attempt)
                .await
                .map_err(|_| error("WEB_TIMEOUT", "search deadline exceeded"))
                .and_then(|value| value);
            audit.log(json!({"event":"web_search_attempt","provider":hop.name(),
                "budget_ms":budget.as_millis(),"elapsed_ms":started.elapsed().as_millis(),
                "code":result.as_ref().map_or_else(|e| e.code.as_str(), |_| "OK")}));
            self.check_enabled()?;
            match result {
                Ok(mut value) => {
                    filter_sites(query, &mut value);
                    if !fallback_from.is_empty() {
                        value["fallback_from"] = json!(fallback_from);
                    }
                    return Ok(value);
                }
                Err(failure) => match next {
                    Some(next) if falls_through(hop, &failure) => {
                        // Codes only: never the query, a key or provider text.
                        // `dns_block` tells a blocking resolver's answer apart
                        // from the private answers that never fall through.
                        audit.log(json!({"event":"web_search_fallback","from":hop.name(),
                            "to":next.name(),"code":failure.code,
                            "dns_block":failure.details["dns_block"] == true}));
                        fallback_from.push(hop.name());
                        if failure.is(super::web_units::SEARCH_DAILY_CAP) {
                            capped_providers.push(if hop == Hop::Tavily { "Tavily" } else { "SerpAPI" });
                        }
                        keyed_failure = Some(failure);
                    }
                    _ => {
                        let mut failure = failure;
                        // A keyed hop failed and the URL policy refuses its public
                        // fallback: the keyed failure is the cause and keeps its
                        // code. The policy codes would say a refusal that repeats
                        // every turn (`loop_runner::LOOP_BLOCKING_WEB_CODES`) and
                        // `google_hop`'s wording assumes no key, which here is
                        // false; a timeout or spent day is not that.
                        let policy_refused =
                            matches!(failure.code.as_str(), "WEB_ALLOWLIST_EMPTY" | "WEB_GOOGLE_PERMISSION");
                        let fell_back = hop == Hop::GooglePublic && policy_refused && keyed_failure.is_some();
                        if fell_back {
                            // `GoogleRefusal::error` names the remedy that applies:
                            // an allow rule, or the block list when a block wins.
                            let remedy = failure.details[GOOGLE_REMEDY].as_str().map(str::to_owned);
                            failure = keyed_failure.take().expect("checked above");
                            failure
                                .message
                                .push_str(" The URL policy permits no public Google fallback");
                            match remedy {
                                Some(remedy) => failure.message.push_str(&format!("; {remedy}")),
                                None => failure.message.push('.'),
                            }
                        }
                        if fell_back
                            || hop == Hop::GooglePublic
                                && matches!(
                                    failure.code.as_str(),
                                    "WEB_GOOGLE_BLOCKED"
                                        | "WEB_GOOGLE_CHALLENGE"
                                        | "WEB_GOOGLE_UNREADABLE"
                                        | "WEB_GOOGLE_PERMISSION"
                                        | "WEB_SEARCH_COOLDOWN"
                                )
                        {
                            if !capped_providers.is_empty() {
                                failure.message.push_str(&format!(
                                    " The Harness daily search limit was reached for {}. It resets at 00:00 UTC.",
                                    capped_providers.join(" and ")
                                ));
                            } else if self.search_provider == SearchProvider::Auto && !keyed && !tavily_keyed {
                                failure
                                    .message
                                    .push_str(" You can save a Tavily or SerpAPI key in API Keys.");
                            }
                        }
                        return Err(failure);
                    }
                },
            }
        }
        Err(error("WEB_SEARCH_PROVIDER", "no search provider is available"))
    }

    /// One Google hop: SerpAPI when `key` is non-empty, else public Google (URL
    /// policy, cooldown and pacing apply). `expected_key` rechecks the saved key.
    #[allow(clippy::too_many_arguments)]
    async fn google_hop(
        &self,
        query: &str,
        count: usize,
        enabled: bool,
        audit: &Audit,
        endpoint: url::Url,
        key: &str,
        expected_key: Option<String>,
        expect_no_tavily_key: bool,
        deadline: tokio::time::Instant,
    ) -> Result<Value> {
        // Provider listings require web/account authority, not page-content permission.
        // Public Google is a page fetch and retains the original URL policy checks.
        let policy = if key.is_empty() {
            Some(self.enabled_policy_off_worker(enabled).await?)
        } else {
            None
        };
        let candidates = self.public_google_candidates(query, count);
        let target = match &policy {
            None => candidates.first().cloned(),
            Some(policy) => GoogleRefusal::first_permitted(policy, &candidates),
        };
        let target = match (target, &policy) {
            (Some(target), _) => target,
            // Only keyless `auto` read the SerpAPI key and found none.
            (None, Some(policy)) => {
                return Err(GoogleRefusal::of(policy, &candidates).error(expected_key.as_deref() == Some("")))
            }
            (None, None) => return Err(error("WEB_SEARCH_PROVIDER", "no search provider is available")),
        };
        let provider = if key.trim().is_empty() {
            "google-public"
        } else {
            "google-serpapi"
        };
        // A paused provider answers before the broker, the gate and any request.
        if let Some(pause) = self.search_cooldown.holding(provider, Instant::now()) {
            return Err(cooldown_error(provider, &pause));
        }
        let fetched = if key.trim().is_empty() {
            tokio::time::timeout_at(deadline, async {
                let (_, body) = self
                    .get_raw_paced(
                        target.as_str(),
                        None,
                        None,
                        Some((self.limits.pace_ms, deadline, audit)),
                        self.limits.response_bytes,
                    )
                    .await
                    .map_err(|failure| match failure.code.as_str() {
                        // Google answered with a status or a redirect: its verdict, so it pauses.
                        "WEB_REDIRECT_REFUSED" => blocked(),
                        "WEB_FETCH_FAILED" if failure.details.get("status").is_some() => blocked(),
                        // No answer (connect, TLS, a dropped body, local setup) is a provider
                        // failure, not a refusal: it never starts a pause.
                        "WEB_FETCH_FAILED" => error("WEB_SEARCH_PROVIDER", "public Google request failed"),
                        _ => failure,
                    })?;
                // Listings reparse HTML too, including text/plain responses.
                // Keep that work off async workers under the original deadline.
                let permit = self
                    .permits
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| error("WEB_CANCELLED", "search cancelled"))?;
                let max_handles = self.limits.html_parser_handles;
                run_web_cpu(deadline, permit, move |checkpoint| {
                    public_results(&body, count, max_handles, checkpoint).map(|rows| (rows, Extras::new()))
                })
                .await
            })
            .await
            .map_err(|_| error("WEB_TIMEOUT", "request deadline exceeded"))
            .and_then(|rows| rows)
        } else {
            // One SerpAPI search, reserved durably before anything leaves (#772
            // D10). The guard gives it back unless the send started, including
            // when the hop deadline drops this future first. A spent ceiling
            // returns here, before the cooldown below, and falls through.
            let units = self.reserve_units(super::web_units::Paid::Serpapi, 1, audit).await?;
            self.api_search(endpoint, query, count, key.trim(), units.sent_flag())
                .await
        };
        let (rows, extras) = match fetched {
            Ok(listing) => listing,
            Err(failure) => {
                // One audit line when a pause starts; none while it holds.
                if let Some(until) =
                    self.search_cooldown
                        .start(provider, &failure.code, &self.limits, Instant::now(), unix_now())
                {
                    audit.log(json!({"event":"web_search_cooldown","provider":provider,
                        "code":failure.code,"until":until}));
                }
                return Err(failure);
            }
        };
        if let Some(expected) = expected_key {
            if self.search_key_off_worker().await? != expected {
                return Err(error("WEB_SEARCH_KEY_CHANGED", "Search key changed; retry the search"));
            }
        }
        // A new Tavily key also supersedes a keyless auto listing. Recheck
        // the public URL policy after both credential reads have finished.
        if expect_no_tavily_key && !self.tavily_key_off_worker().await?.trim().is_empty() {
            return Err(error("WEB_SEARCH_KEY_CHANGED", "Search key changed; retry the search"));
        }
        if let Some(policy) = policy {
            let current = self.policy_off_worker().await?;
            current.authorize(target.as_str(), None)?;
            if current.revision != policy.revision {
                return Err(error(
                    "WEB_POLICY_CHANGED",
                    "search permission changed; results discarded",
                ));
            }
        }
        let mut listing = json!({"query":query,"provider":provider,"search_url":target.as_str(),"results":rows,
            "notice":SEARCH_NOTICE,"complete":false});
        if let Some(object) = listing.as_object_mut() {
            object.extend(extras);
        }
        Ok(listing)
    }
    // Only the fixed HTTPS endpoint above calls this in production. Tests use a
    // local fixture to verify credential isolation without sending a real key.
    async fn api_search(
        &self,
        endpoint: url::Url,
        query: &str,
        count: usize,
        key: &str,
        sent: &std::sync::atomic::AtomicBool,
    ) -> Result<(Vec<SearchResult>, Extras)> {
        tokio::time::timeout(Duration::from_secs(self.limits.request_seconds), async {
            let _permit = self
                .permits
                .acquire()
                .await
                .map_err(|_| error("WEB_CANCELLED", "search cancelled"))?;
            self.check_enabled()?;
            let client = self.pinned_client(&endpoint).await?;
            self.check_enabled()?;
            // The permit and DNS waits can outlast a key change: a key cleared
            // or replaced since this search read it is never sent.
            if self.search_key_off_worker().await?.trim() != key.trim() {
                return Err(error("WEB_SEARCH_KEY_CHANGED", "Search key changed; retry the search"));
            }
            sent.store(true, std::sync::atomic::Ordering::SeqCst);
            let response = client
                .get(endpoint)
                .query(&[
                    ("engine", "google"),
                    ("q", query),
                    ("num", &count.to_string()),
                    ("api_key", key.trim()),
                ])
                .send()
                .await
                .map_err(|_| error("WEB_SEARCH_PROVIDER", "search provider request failed"))?;
            let code = match response.status().as_u16() {
                200 => None,
                401 | 403 => Some("WEB_SEARCH_KEY_REJECTED"),
                429 => Some("WEB_SEARCH_QUOTA"),
                _ => Some("WEB_SEARCH_PROVIDER"),
            };
            if let Some(code) = code {
                return Err(error(
                    code,
                    "search provider refused the request; check API Keys and provider quota",
                ));
            }
            let body = listing_body(response, self.limits.response_bytes).await?;
            let (rows, extras) = api_listing(query, &body, count)?;
            // Every provider string that leaves here is checked, rows and extras alike.
            if !key.is_empty()
                && (serde_json::to_string(&rows)?.contains(key) || serde_json::to_string(&extras)?.contains(key))
            {
                return Err(error(
                    "WEB_SEARCH_RESPONSE",
                    "credential reflected in provider results; response discarded",
                ));
            }
            Ok((rows, extras))
        })
        .await
        .map_err(|_| error("WEB_TIMEOUT", "search deadline exceeded"))?
    }
}

/// A provider listing body: bounded headers, no compression, at most `max` bytes.
pub(super) async fn listing_body(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    if response
        .headers()
        .iter()
        .map(|(k, v)| k.as_str().len() + v.len())
        .sum::<usize>()
        > 16_384
    {
        return Err(error("WEB_HEADERS_TOO_LARGE", "search headers exceed limit"));
    }
    if response
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .is_some_and(|v| v != "identity")
    {
        return Err(error("WEB_ENCODING_REFUSED", "compressed search response refused"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| error("WEB_SEARCH_PROVIDER", "search response read failed"))?
    {
        if body.len() + chunk.len() > max {
            return Err(error("WEB_TOO_LARGE", "search response exceeds limit"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_metadata_is_bounded_and_site_filters_check_actual_hosts() {
        let rows = api_results(json!({"organic_results":[{"title":"Guide","link":"https://docs.example.com/path","snippet":"matching result","position":7,"snippet_highlighted_words":["matching",null,7],"date":"2026-11-07"}]}).to_string().as_bytes(), 5).unwrap();
        assert_eq!(rows[0].provider_rank, Some(7));
        assert_eq!(rows[0].highlights, vec!["matching"]);
        assert_eq!(rows[0].source_date.as_deref(), Some("2026-11-07"));
        let mut value = json!({"results":[{"url":"https://other.test/","rank":1},{"url":"https://docs.example.com/path","rank":2,"provider_rank":7},{"url":"https://example.com.attacker.test/path","rank":3}]});
        filter_sites("manual site:http://example.com -site:other.test", &mut value);
        assert_eq!(value["results"].as_array().unwrap().len(), 1);
        assert_eq!(value["results"][0]["rank"], 1);
        assert_eq!(value["results"][0]["provider_rank"], 7);
        assert_eq!(value["filtered_results"], 2);
        filter_sites("manual site:other.test", &mut value);
        assert!(value["results"].as_array().unwrap().is_empty());
    }

    #[test]
    fn site_filters_read_suffixes_groups_and_punctuation_and_leave_the_rest_to_the_provider() {
        let kept = |query: &str| {
            let mut value = json!({"results":[
                {"url":"https://www.gao.gov/reports"},
                {"url":"https://old.reddit.com/r/rust"},
                {"url":"https://stackoverflow.com/q/1"},
                {"url":"https://notreddit.com/"},
            ]});
            filter_sites(query, &mut value);
            value["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    url::Url::parse(row["url"].as_str().unwrap())
                        .unwrap()
                        .host_str()
                        .unwrap()
                        .to_string()
                })
                .collect::<Vec<_>>()
        };
        let all = ["www.gao.gov", "old.reddit.com", "stackoverflow.com", "notreddit.com"];
        for query in [
            "budget site:.gov",
            "budget site:*.gov",
            "budget site:gao.gov, please",
            "budget Site:HTTPS://GAO.gov",
        ] {
            assert_eq!(kept(query), all[..1], "{query}");
        }
        assert_eq!(kept("rust -site:.gov"), all[1..]);
        assert_eq!(kept("rust (site:reddit.com OR site:stackoverflow.com)"), all[1..3]);
        assert_eq!(kept("rust (-site:reddit.com)"), [all[0], all[2], all[3]]);
        assert_eq!(kept("ask site:reddit.com."), all[1..2]);
        // A path wildcard, and a negated group that is not about sites.
        assert_eq!(kept("ask site:reddit.com/r/*"), all[1..2]);
        assert_eq!(kept("rust -(beginner guide) site:reddit.com"), all[1..2]);
        // Not readable word by word: the provider's own answer stands.
        for query in [
            "rust site:(reddit.com OR gao.gov)",
            "rust -(site:reddit.com OR site:gao.gov)",
            "rust site:reddit",
            "rust site:",
            "rust (site:.gov OR site:edu)",
            "你好",
            "日本語",
        ] {
            assert_eq!(kept(query), all, "{query}");
        }
        // Internationalized `site:` terms must not panic on UTF-8 boundaries and still match punycode hosts.
        let mut idn = json!({"results":[
            {"url":"https://例子.测试/page","rank":1},
            {"url":"https://other.example/page","rank":2}
        ]});
        filter_sites("查询 site:例子.测试", &mut idn);
        assert_eq!(idn["results"].as_array().unwrap().len(), 1);
        assert_eq!(idn["results"][0]["url"], "https://例子.测试/page");
    }

    fn public_results(body: &str, limit: usize) -> Result<Vec<SearchResult>> {
        super::public_results(body, limit, 512, &|| Ok(()))
    }

    #[tokio::test]
    async fn public_pace_is_measured_at_the_send_not_before_the_permit_wait() {
        use axum::{routing::get, Router};
        use std::sync::{Arc, Mutex};
        let sent = Arc::new(Mutex::new(Vec::<std::time::Instant>::new()));
        let log = sent.clone();
        let router = Router::new().route(
            "/search",
            get(move || {
                let log = log.clone();
                async move {
                    log.lock().unwrap().push(std::time::Instant::now());
                    "<a href='/url?q=https%3A%2F%2Fveeam.com%2Fkb1'><h3>Paced</h3></a>"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the fixture binds only an ephemeral loopback port.
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        crate::common::home::Home::at(dir.path().to_path_buf())
            .ensure_layout()
            .unwrap();
        let cfg =
            crate::common::config::AppConfig::from_str("web: {pace_ms: 100}", std::path::Path::new("config.yaml"))
                .unwrap();
        let mut web = WebTool::new(&dir.path().join("tools"), &cfg).unwrap();
        web.search_key_from_file = true;
        web.plaintext_key_file = true;
        web.test_resolve = Some(("google.fixture".into(), address));
        web.test_public_search = Some(url::Url::parse("http://google.fixture/search").unwrap()); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
        web.allow("http://google.fixture/*", true).unwrap(); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
        let audit = crate::common::audit::Audit::new(dir.path().join("audit.jsonl"), &cfg);
        let endpoint = url::Url::parse("http://unused.example/search").unwrap();
        // Another web operation holds every fetch permit for 2 s: the first search
        // queues, then sends; the second must still leave >= 3 s after that send.
        let held = web
            .permits
            .clone()
            .acquire_many_owned(web.limits.concurrency as u32)
            .await
            .unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(2000)).await;
            drop(held);
        });
        web.google_search_at("veeam", 3, true, &audit, endpoint.clone())
            .await
            .unwrap();
        web.google_search_at("veeam backup", 3, true, &audit, endpoint)
            .await
            .unwrap();
        release.await.unwrap();
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        // The fixture sees arrivals, which trail each send stamp by the audit write
        // and connect, and the first request's lag can exceed the second's by
        // hundreds of ms on a loaded runner (2.67 s was seen on macOS CI). So the
        // exact floor is asserted on the send stamp (`gap_ms`) below, and this
        // arrival check only has to tell the regression apart: pacing before the
        // permit wait lands the second send about 1 s after the first, correct
        // pacing about 3 s. A 2 s bound keeps a full second of margin each way.
        assert!(
            sent[1] - sent[0] >= Duration::from_millis(PUBLIC_SEARCH_PACE_FLOOR_MS - 1000),
            "sends {:?} apart; permit queueing must not shorten the floor",
            sent[1] - sent[0]
        );
        // The audit line is written at the send, not at the broker decision before the wait.
        let lines: Vec<Value> = std::fs::read_to_string(dir.path().join("audit.jsonl"))
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["event"] == "web_search_sent")
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0]["provider"], "google-public");
        assert!(
            lines[0]["gap_ms"].is_null(),
            "the first send has no earlier send: {lines:?}"
        );
        assert!(
            lines[1]["gap_ms"].as_u64().unwrap() >= PUBLIC_SEARCH_PACE_FLOOR_MS,
            "{lines:?}"
        );
        assert!(lines[1]["waited_ms"].as_u64().unwrap() > 0, "{lines:?}");
        assert!(
            !lines.iter().any(|line| line.to_string().contains("veeam")),
            "no query text"
        );
        server.abort();
    }

    #[test]
    fn provider_key_wait_obeys_web_revocation() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let serp = chain::serpapi().await;
            let mut chain = chain::Chain::new("{}", "fixture-serp-key", &serp, None).await;
            let settings = std::sync::Arc::new(std::sync::Mutex::new(crate::common::home::HarnessSettings::default()));
            chain.web.settings = Some(settings.clone());

            // Keep the credential lookup queued until the operator disables web.
            let (started, waiting) = tokio::sync::oneshot::channel();
            let (release, hold) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                hold.recv().unwrap();
            });
            waiting.await.unwrap();
            let key = chain.web.search_key_off_worker();
            tokio::pin!(key);
            tokio::select! {
                biased;
                _ = &mut key => panic!("credential lookup must wait for the worker"),
                () = tokio::task::yield_now() => {}
            }
            settings.lock().unwrap().web_enabled = false;
            release.send(()).unwrap();
            assert_eq!(key.await.err().map(|error| error.code).as_deref(), Some("WEB_DISABLED"));
            blocker.await.unwrap();
        });
    }

    #[tokio::test]
    async fn web_disable_stops_paced_public_and_queued_keyed_searches() {
        use std::sync::{Arc, Mutex};
        for provider in [
            SearchProvider::GooglePublic,
            SearchProvider::Serpapi,
            SearchProvider::Tavily,
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (mut web, audit, dir) = public_tool(listener.local_addr().unwrap());
            let settings = Arc::new(Mutex::new(crate::common::home::HarnessSettings::default()));
            web.settings = Some(settings.clone());
            web.search_provider = provider.clone();
            web.tavily_key_from_file = true;
            super::super::env_keys::write_keys(
                &dir.path().join(".env"),
                &std::collections::BTreeMap::from([
                    ("SERPAPI_API_KEY".into(), "fixture-serp-key".into()),
                    ("TAVILY_API_KEY".into(), "fixture-tavily-key".into()),
                ]),
            )
            .unwrap();
            let endpoint = web.test_public_search.clone().unwrap();
            web.test_tavily_search = Some(endpoint.clone());
            let public = provider == SearchProvider::GooglePublic;
            let held = if public {
                *web.public_search_sent.lock().unwrap() = Some(tokio::time::Instant::now());
                None
            } else {
                Some(
                    web.permits
                        .clone()
                        .acquire_many_owned(web.limits.concurrency as u32)
                        .await
                        .unwrap(),
                )
            };
            let read = web.google_search_at("fixture", 1, true, &audit, endpoint);
            tokio::pin!(read);
            let audit_path = dir.path().join("audit.jsonl");
            let brokered = async {
                loop {
                    audit.flush();
                    match std::fs::read_to_string(&audit_path) {
                        Ok(text) if text.contains("tool_broker_decision") => break,
                        Ok(_) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => panic!("cannot read the fixture audit: {err}"),
                    }
                    tokio::task::yield_now().await;
                }
            };
            // Wait past the credential reads, so this still covers the permit
            // or pacing wait even when key lookup yields first.
            tokio::select! {
                biased;
                _ = &mut read => panic!("search must wait for pacing or a permit"),
                ready = tokio::time::timeout(Duration::from_secs(3), brokered) => ready.unwrap()
            }
            settings.lock().unwrap().web_enabled = false;
            drop(held);
            assert_eq!(read.await.unwrap_err().code, "WEB_DISABLED");
            assert!(
                tokio::time::timeout(Duration::from_millis(10), listener.accept())
                    .await
                    .is_err(),
                "disabled searches must never connect"
            );
            audit.flush();
            assert!(!std::fs::read_to_string(audit_path).unwrap().contains("web_search_sent"));
        }
    }

    /// A public-Google fixture tool: `google.fixture` resolves to `address`.
    fn public_tool(address: std::net::SocketAddr) -> (WebTool, Audit, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        crate::common::home::Home::at(dir.path().to_path_buf())
            .ensure_layout()
            .unwrap();
        let cfg = crate::common::config::AppConfig::from_str("web: {}", std::path::Path::new("config.yaml")).unwrap();
        let mut web = WebTool::new(&dir.path().join("tools"), &cfg).unwrap();
        web.search_key_from_file = true;
        web.plaintext_key_file = true;
        web.test_resolve = Some(("google.fixture".into(), address));
        web.test_public_search = Some(url::Url::parse("http://google.fixture/search").unwrap()); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
        web.allow("http://google.fixture/*", true).unwrap(); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
        let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
        (web, audit, dir)
    }

    async fn public_search(web: &WebTool, audit: &Audit, query: &str) -> Result<Value> {
        let endpoint = url::Url::parse("http://unused.example/search").unwrap(); // DevSkim: ignore DS137138 because public Google never reads the endpoint.
        web.google_search_at(query, 3, true, audit, endpoint).await
    }

    fn cooldown_lines(dir: &tempfile::TempDir) -> usize {
        std::fs::read_to_string(dir.path().join("audit.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains("\"web_search_cooldown\""))
            .count()
    }

    #[tokio::test]
    async fn a_failed_connection_to_public_google_is_a_provider_failure_not_a_refusal() {
        let (web, audit, dir) = public_tool(chain::refused_addr());
        for query in ["veeam first", "veeam second"] {
            let err = public_search(&web, &audit, query).await.unwrap_err();
            assert_eq!(err.code, "WEB_SEARCH_PROVIDER", "{query}: {err:?}");
        }
        assert_eq!(cooldown_lines(&dir), 0, "a blip must not start a pause");
        assert!(web.search_cooldown.holding("google-public", Instant::now()).is_none());
    }

    #[tokio::test]
    async fn transient_public_google_failures_allow_the_next_search_to_recover() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for fault in ["headers-timeout", "body-timeout", "truncated-body"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the fixture binds only an ephemeral loopback port.
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                // Count only this test's own searches. Loopback ports are shared with
                // every parallel test, so a stray connection (a stale client of a
                // port another test released) must not consume the fault attempt:
                // that made the first search read the recovery body and pass. A real
                // client retry still matches the query and is still counted.
                let mut attempt = 0;
                while attempt < 2 {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = Vec::new();
                    let mut complete = true;
                    while !request.ends_with(b"\r\n\r\n") {
                        match socket.read_u8().await {
                            Ok(byte) => request.push(byte),
                            Err(_) => {
                                complete = false;
                                break;
                            }
                        }
                    }
                    if !complete || !request.starts_with(b"GET /search?q=veeam+") {
                        continue;
                    }
                    attempt += 1;
                    if attempt == 1 {
                        if fault != "headers-timeout" {
                            // Even challenge text in an incomplete 200 body is not a verdict.
                            socket
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 1000\r\nConnection: close\r\n\r\nunusual traffic")
                                .await
                                .unwrap();
                        }
                        if fault != "truncated-body" {
                            // Wait for the client's real deadline to close the connection.
                            let mut rest = Vec::new();
                            let _ = socket.read_to_end(&mut rest).await;
                        }
                    } else {
                        let body = "<a href='https://www.veeam.com/'><h3>Recovered result</h3></a>";
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        socket.write_all(response.as_bytes()).await.unwrap();
                    }
                }
            });
            let (web, audit, dir) = public_tool(address);
            let err = public_search(&web, &audit, "veeam first").await.unwrap_err();
            if fault == "truncated-body" {
                assert_eq!(err.code, "WEB_SEARCH_PROVIDER", "{fault}: {err:?}");
            } else {
                // Reqwest and the outer deadline race; neither outcome is a refusal.
                assert!(
                    matches!(err.code.as_str(), "WEB_TIMEOUT" | "WEB_SEARCH_PROVIDER"),
                    "{fault}: {err:?}"
                );
            }
            assert!(
                web.search_cooldown.holding("google-public", Instant::now()).is_none(),
                "{fault}"
            );
            let recovered = public_search(&web, &audit, "veeam second").await.unwrap();
            assert_eq!(recovered["results"][0]["url"], "https://www.veeam.com/", "{fault}");
            assert_eq!(cooldown_lines(&dir), 0, "{fault}: a blip must not start a pause");
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_public_google_tls_failure_never_starts_a_pause() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the fixture binds only an ephemeral loopback port.
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut hello = [0; 4096];
                assert!(socket.read(&mut hello).await.unwrap() > 0);
                // Plain HTTP cannot satisfy a TLS handshake; no Google answer exists.
                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
            }
        });
        let (mut web, audit, dir) = public_tool(address);
        web.test_public_search = Some(url::Url::parse("https://google.fixture/search").unwrap());
        web.allow("https://google.fixture/*", true).unwrap();
        for query in ["veeam first", "veeam second"] {
            assert_eq!(
                public_search(&web, &audit, query).await.unwrap_err().code,
                "WEB_SEARCH_PROVIDER"
            );
        }
        assert!(web.search_cooldown.holding("google-public", Instant::now()).is_none());
        assert_eq!(cooldown_lines(&dir), 0);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_status_redirect_or_challenge_from_public_google_still_pauses() {
        use axum::{
            http::StatusCode,
            response::{Html, Redirect},
            routing::get,
            Router,
        };
        let status = Router::new().route("/search", get(|| async { StatusCode::TOO_MANY_REQUESTS }));
        let redirect = Router::new().route("/search", get(|| async { Redirect::temporary("/sorry") }));
        let challenge = Router::new().route(
            "/search",
            get(|| async {
                Html("<html>Our systems have detected unusual traffic. <div class='g-recaptcha'></div></html>")
            }),
        );
        for (label, router, code) in [
            ("429", status, "WEB_GOOGLE_BLOCKED"),
            ("307", redirect, "WEB_GOOGLE_BLOCKED"),
            ("challenge", challenge, "WEB_GOOGLE_CHALLENGE"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the fixture binds only an ephemeral loopback port.
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let (web, audit, dir) = public_tool(address);
            assert_eq!(
                public_search(&web, &audit, "veeam first").await.unwrap_err().code,
                code,
                "{label}"
            );
            assert_eq!(
                public_search(&web, &audit, "veeam second").await.unwrap_err().code,
                "WEB_SEARCH_COOLDOWN",
                "{label}: a refusal pauses the provider"
            );
            assert_eq!(cooldown_lines(&dir), 1, "{label}");
            server.abort();
        }
    }

    /// Loopback fixtures for the fallback chain: Tavily (via `test_tavily_search`),
    /// SerpAPI (via the endpoint seam) and public Google (via `test_public_search`).
    mod chain {
        use super::*;
        use axum::{extract::Query, routing::get, Json, Router};
        use std::collections::HashMap;
        use std::net::SocketAddr;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        pub(super) struct Fixture {
            pub hits: Arc<AtomicUsize>,
            pub addr: SocketAddr,
            task: tokio::task::JoinHandle<()>,
        }
        impl Drop for Fixture {
            fn drop(&mut self) {
                self.task.abort();
            }
        }

        async fn serve(router: Router, hits: Arc<AtomicUsize>) -> Fixture {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the fixture binds only an ephemeral loopback port.
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            Fixture { hits, addr, task }
        }

        /// SerpAPI: "slow" delays ten seconds, "bad" is 401, "quota" is 429.
        pub(super) async fn serpapi() -> Fixture {
            let hits = Arc::new(AtomicUsize::new(0));
            let h = hits.clone();
            let router = Router::new().route(
                "/search",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let h = h.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        if q.get("api_key").is_some_and(|key| key == "slow") {
                            tokio::time::sleep(Duration::from_secs(10)).await;
                        }
                        if q.get("api_key").is_some_and(|key| key == "late") {
                            tokio::time::sleep(Duration::from_millis(2500)).await;
                        }
                        // "empty": SerpAPI's documented answer to a search Google found nothing for.
                        if q.get("api_key").is_some_and(|key| key == "empty") {
                            return (
                                axum::http::StatusCode::OK,
                                Json(json!({
                                    "search_metadata":{"status":"Success"},
                                    "search_information":{"organic_results_state":"Fully empty"},
                                    "error":"Google hasn't returned any results for this query."
                                })),
                            );
                        }
                        let status = match q.get("api_key").map(String::as_str) {
                            Some("bad") => axum::http::StatusCode::UNAUTHORIZED,
                            Some("quota") => axum::http::StatusCode::TOO_MANY_REQUESTS,
                            _ => axum::http::StatusCode::OK,
                        };
                        (
                            status,
                            Json(json!({"organic_results":[{"title":"SerpAPI row","link":"https://veeam.com/kb1","snippet":"s"}]})),
                        )
                    }
                }),
            );
            serve(router, hits).await
        }

        /// Tavily: Bearer "good" answers, "zero" answers with no rows, "slow" answers
        /// after 10 s, "quota" is 432 (plan spent) and anything else is 401.
        /// A request that asks for an answer, page bodies, images or auto parameters,
        /// or carries a key anywhere but the header, is refused with 400.
        pub(super) async fn tavily() -> Fixture {
            use axum::{http::HeaderMap, routing::post};
            let hits = Arc::new(AtomicUsize::new(0));
            let h = hits.clone();
            let router = Router::new().route(
                "/search",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let h = h.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        let pinned = [
                            "include_answer",
                            "include_raw_content",
                            "include_images",
                            "auto_parameters",
                        ]
                        .iter()
                        .all(|flag| body[*flag] == json!(false));
                        if !pinned || body["search_depth"] != "basic" || body.get("api_key").is_some() {
                            return (axum::http::StatusCode::BAD_REQUEST, Json(json!({})));
                        }
                        let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("");
                        if auth == "Bearer slow" {
                            tokio::time::sleep(Duration::from_secs(10)).await;
                        }
                        if auth == "Bearer zero" {
                            return (
                                axum::http::StatusCode::OK,
                                Json(json!({"query":body["query"],"results":[]})),
                            );
                        }
                        let status = match auth {
                            "Bearer good" | "Bearer slow" => axum::http::StatusCode::OK,
                            "Bearer quota" => axum::http::StatusCode::from_u16(432).unwrap(),
                            _ => axum::http::StatusCode::UNAUTHORIZED,
                        };
                        (
                            status,
                            Json(json!({"query":body["query"],"answer":"PROVIDER ANSWER","results":[
                                {"title":"Tavily row","url":"https://veeam.com/tv","content":"highlight",
                                 "score":0.9,"raw_content":"FULL PAGE BODY"}]})),
                        )
                    }
                }),
            );
            serve(router, hits).await
        }

        pub(super) async fn google() -> Fixture {
            google_html("<a href='/url?q=https%3A%2F%2Fveeam.com%2Fpublic'><h3>Public row</h3></a>").await
        }

        pub(super) async fn google_html(body: &'static str) -> Fixture {
            let hits = Arc::new(AtomicUsize::new(0));
            let h = hits.clone();
            let router = Router::new().route(
                "/search",
                get(move || {
                    let h = h.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        body
                    }
                }),
            );
            serve(router, hits).await
        }

        pub(super) struct Chain {
            pub web: WebTool,
            pub audit: Audit,
            pub endpoint: url::Url,
            pub dir: tempfile::TempDir,
        }

        impl Chain {
            pub(super) async fn new(yaml: &str, key: &str, serp: &Fixture, google: Option<&Fixture>) -> Self {
                let dir = tempfile::tempdir().unwrap();
                crate::common::home::Home::at(dir.path().to_path_buf())
                    .ensure_layout()
                    .unwrap();
                let cfg =
                    crate::common::config::AppConfig::from_str(yaml, std::path::Path::new("config.yaml")).unwrap();
                let mut web = WebTool::new(&dir.path().join("tools"), &cfg).unwrap();
                web.search_key_from_file = true;
                web.plaintext_key_file = true;
                web.test_resolve = Some(("provider.example".into(), serp.addr));
                if let Some(google) = google {
                    web.test_resolve_extra = vec![("google.fixture".into(), google.addr)];
                    web.test_public_search = Some(url::Url::parse("http://google.fixture/search").unwrap()); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
                    web.allow("http://google.fixture/*", true).unwrap(); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
                }
                if !key.is_empty() {
                    super::super::super::env_keys::write_keys(
                        &dir.path().join(".env"),
                        &std::collections::BTreeMap::from([("SERPAPI_API_KEY".into(), key.into())]),
                    )
                    .unwrap();
                }
                let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
                let endpoint = url::Url::parse("http://provider.example/search").unwrap(); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
                Self {
                    web,
                    audit,
                    endpoint,
                    dir,
                }
            }

            /// Point the Tavily hop at `fixture` and save `key` (empty saves none).
            pub(super) fn with_tavily(self, key: &str, fixture: &Fixture) -> Self {
                self.with_tavily_at(key, fixture.addr)
            }

            /// Point the Tavily hop at `addr`, such as a refused port (Tavily down).
            pub(super) fn with_tavily_at(mut self, key: &str, addr: SocketAddr) -> Self {
                self.web.tavily_key_from_file = true;
                self.web.test_resolve_extra.push(("tavily.fixture".into(), addr));
                self.web.test_tavily_search = Some(url::Url::parse("http://tavily.fixture/search").unwrap()); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
                if !key.is_empty() {
                    super::super::super::env_keys::update_keys(
                        &self.dir.path().join(".env"),
                        &std::collections::BTreeMap::from([("TAVILY_API_KEY".into(), key.into())]),
                        &[],
                    )
                    .unwrap();
                }
                self
            }

            /// Point the Tavily hop at a name that never resolves (`.invalid`,
            /// RFC 6761): its DNS lookup fails before anything is sent.
            pub(super) fn with_unresolvable_tavily(self, key: &str) -> Self {
                self.with_tavily_endpoint(key, "http://tavily.invalid/search") // DevSkim: ignore DS137138 because this name never resolves.
            }

            /// Point the Tavily hop at `endpoint` with no fixture address, so
            /// its lookup and address checks run as in production. An IP
            /// literal "resolves" to itself without touching the network.
            pub(super) fn with_tavily_endpoint(self, key: &str, endpoint: &str) -> Self {
                let mut chain = self.with_tavily_at(key, "127.0.0.1:9".parse().unwrap());
                chain
                    .web
                    .test_resolve_extra
                    .retain(|(host, _)| host != "tavily.fixture");
                chain.web.test_tavily_search = Some(url::Url::parse(endpoint).unwrap());
                chain
            }

            pub(super) async fn search(&self, query: &str) -> Result<Value> {
                self.web
                    .google_search_at(query, 3, true, &self.audit, self.endpoint.clone())
                    .await
            }

            pub(super) fn audit_events(&self, event: &str) -> Vec<Value> {
                std::fs::read_to_string(self.dir.path().join("audit.jsonl"))
                    .unwrap_or_default()
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .filter(|line| line["event"] == event)
                    .collect()
            }
        }

        /// A refused loopback address: Tavily is down.
        pub(super) fn refused_addr() -> SocketAddr {
            SocketAddr::from(([127, 0, 0, 1], crate::common::refused_port()))
        }

        /// `request_seconds: 10` gives a Tavily first hop a 6 s budget, so a loaded
        /// runner's refused connect finishes as `WEB_SEARCH_PROVIDER` instead of
        /// racing the budget into `WEB_TIMEOUT`.
        pub(super) fn yaml(extra: &str) -> String {
            yaml_with(10, extra)
        }

        pub(super) fn yaml_with(request_seconds: u64, extra: &str) -> String {
            format!("web: {{request_seconds: {request_seconds}, search: {{provider: tavily{extra}}}}}")
        }
    }

    const TAVILY_CHAIN: &str = "web: {request_seconds: 10, search: {provider: tavily, fallback_to_serpapi: true, fallback_to_public_google: true}}";

    /// #1346: a held search slot refuses a `/web` search at once, while a turn's
    /// search waits for it, up to `web.request_seconds`, and then searches. A slot
    /// held past that bound is `WEB_BUSY` with nothing sent, and a refused query
    /// is refused before any wait. A wait is audited.
    #[tokio::test]
    async fn a_turn_search_waits_for_a_busy_slot_within_the_request_bound() {
        use std::sync::atomic::Ordering::SeqCst;
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new(&chain::yaml_with(2, ""), "", &serp, None)
            .await
            .with_tavily("good", &tv);
        let held = chain.web.search_gate.clone().try_acquire_owned().unwrap();
        assert_eq!(chain.search("veeam").await.unwrap_err().code, "WEB_BUSY");
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(held);
        });
        let slot = chain.web.wait_for_search_slot("veeam", 3, &chain.audit).await.unwrap();
        let listing = chain.web.search_holding(&slot, "veeam", 3, &chain.audit).await.unwrap();
        assert_eq!(listing["provider"], "tavily", "{listing}");
        release.await.unwrap();
        drop(slot);
        assert_eq!(tv.hits.load(SeqCst), 1);

        let _held = chain.web.search_gate.clone().try_acquire_owned().unwrap();
        // A search that would be refused anyway does not wait first: it writes
        // no wait line (two lines are counted below).
        let blank = chain
            .web
            .wait_for_search_slot("   ", 3, &chain.audit)
            .await
            .unwrap_err();
        assert_eq!(blank.code, "WEB_BAD_QUERY");
        let started = Instant::now();
        let busy = chain
            .web
            .wait_for_search_slot("veeam", 3, &chain.audit)
            .await
            .unwrap_err();
        assert_eq!(busy.code, "WEB_BUSY");
        assert!(started.elapsed() >= Duration::from_secs(2), "{:?}", started.elapsed());
        assert_eq!(tv.hits.load(SeqCst), 1, "a refused wait sent nothing");
        let waits = chain.audit_events("web_search_slot_wait");
        assert_eq!(waits.len(), 2, "{waits:?}");
        assert_eq!(
            (&waits[0]["acquired"], &waits[1]["acquired"]),
            (&json!(true), &json!(false))
        );
        assert!(waits[0]["waited_ms"].as_u64().unwrap() >= 200, "{waits:?}");
    }

    /// #772 D10: a spent daily unit ceiling refuses its hop before anything is
    /// sent and falls through like a spent quota, without a cooldown: Tavily,
    /// then SerpAPI, then public Google, which has no ceiling. With fallbacks
    /// off the forced provider's refusal is visible, not silently degraded.
    #[tokio::test]
    async fn a_spent_daily_unit_ceiling_moves_the_search_to_the_next_hop() {
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let google = chain::google().await;
        let yaml = "web: {request_seconds: 10, search: {provider: tavily, fallback_to_serpapi: true, \
                    fallback_to_public_google: true, tavily_units_per_day: 1, serpapi_units_per_day: 1}}";
        let chain = chain::Chain::new(yaml, "good", &serp, Some(&google))
            .await
            .with_tavily("good", &tv);
        let providers: Vec<Value> = {
            let mut seen = Vec::new();
            for query in ["veeam one", "veeam two", "veeam three"] {
                seen.push(chain.search(query).await.unwrap()["provider"].clone());
            }
            seen
        };
        assert_eq!(
            providers,
            [json!("tavily"), json!("google-serpapi"), json!("google-public")]
        );
        let hits = |f: &chain::Fixture| f.hits.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            (hits(&tv), hits(&serp), hits(&google)),
            (1, 1, 1),
            "a refused hop sent nothing"
        );
        let refused = chain.audit_events("web_units_refused");
        let refused: Vec<(&str, &str)> = refused
            .iter()
            .map(|e| (e["provider"].as_str().unwrap(), e["code"].as_str().unwrap()))
            .collect();
        assert_eq!(
            refused,
            [
                ("tavily", "WEB_SEARCH_DAILY_CAP"),
                ("tavily", "WEB_SEARCH_DAILY_CAP"),
                ("serpapi", "WEB_SEARCH_DAILY_CAP")
            ]
        );
        assert!(
            chain.audit_events("web_search_cooldown").is_empty(),
            "a daily cap starts no cooldown"
        );

        let alone = chain::Chain::new(
            "web: {request_seconds: 10, search: {provider: tavily, fallback_to_serpapi: false, \
             fallback_to_public_google: false, tavily_units_per_day: 1}}",
            "",
            &serp,
            None,
        )
        .await
        .with_tavily("good", &tv);
        alone.search("veeam four").await.unwrap();
        assert_eq!(
            alone.search("veeam five").await.unwrap_err().code,
            "WEB_SEARCH_DAILY_CAP"
        );
    }

    #[tokio::test]
    async fn public_google_failure_explains_which_daily_caps_preceded_it() {
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let google = chain::google_html("<html>Enable JavaScript to continue</html>").await;
        let yaml = "web: {request_seconds: 10, search_cooldown_public_sec: 600, search: {provider: auto, \
                    fallback_to_serpapi: true, fallback_to_public_google: true, \
                    tavily_units_per_day: 1, serpapi_units_per_day: 1}}";
        let chain = chain::Chain::new(yaml, "good", &serp, Some(&google))
            .await
            .with_tavily("good", &tv);
        assert_eq!(chain.search("one").await.unwrap()["provider"], "tavily");
        assert_eq!(chain.search("two").await.unwrap()["provider"], "google-serpapi");
        for (query, code) in [("three", "WEB_GOOGLE_CHALLENGE"), ("four", "WEB_SEARCH_COOLDOWN")] {
            let failure = chain.search(query).await.unwrap_err();
            assert_eq!(failure.code, code);
            assert!(failure
                .message
                .contains("daily search limit was reached for Tavily and SerpAPI."));
            assert!(failure.message.contains("00:00 UTC"));
            assert!(!failure.message.contains("API Keys"));
        }
        let hits = |fixture: &chain::Fixture| fixture.hits.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!((hits(&tv), hits(&serp), hits(&google)), (1, 1, 1));

        let keyless = chain::Chain::new("web: {search: {provider: auto}}", "", &serp, Some(&google)).await;
        let failure = keyless.search("five").await.unwrap_err();
        assert_eq!(failure.code, "WEB_GOOGLE_CHALLENGE");
        assert!(failure.message.contains("save a Tavily or SerpAPI key in API Keys."));
        assert!(!failure.message.contains("daily search limit"));
        assert_eq!((hits(&tv), hits(&serp), hits(&google)), (1, 1, 2));
    }

    /// A keyed search whose fallback reaches public Google after the operator
    /// removed every URL rule, or left none for Google: the search fails with the
    /// keyed hop's own failure (a spent SerpAPI day, a spent quota), never "no
    /// SerpAPI key is configured", and with a code a server /loop does not treat
    /// as a refusal that repeats every turn. The policy refuses the public hop
    /// before any request, so this test sends nothing to Google.
    #[tokio::test]
    async fn a_keyed_fallback_refused_by_url_policy_reports_the_keyed_failure() {
        let serp = chain::serpapi().await;
        let yaml = "web: {request_seconds: 10, search: {provider: auto, fallback_to_public_google: true, \
                    serpapi_units_per_day: 1}}";
        let chain = chain::Chain::new(yaml, "good", &serp, None).await;
        // The operator removed the seeded Google rule: no URL rule is left.
        chain.web.deny(crate::common::home::SEEDED_WEB_RULE, true).unwrap();
        assert_eq!(chain.search("one").await.unwrap()["provider"], "google-serpapi");
        let failure = chain.search("two").await.unwrap_err();
        assert_eq!(failure.code, "WEB_SEARCH_DAILY_CAP", "{}", failure.message);
        assert!(
            !failure.message.contains("no SerpAPI key is configured"),
            "a saved key was reported missing: {}",
            failure.message
        );
        for part in [
            "The URL policy permits no public Google fallback; /web allow https://www.google.com/* permits it.",
            "daily search limit was reached for SerpAPI. It resets at 00:00 UTC.",
        ] {
            assert!(failure.message.contains(part), "{}", failure.message);
        }
        assert_eq!(serp.hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A spent quota (HTTP 429) falls through as a timeout or 5xx would, and
        // its cooldown then skips SerpAPI the same way; other URL rules but none
        // for Google is the same refusal. Neither stops a server loop.
        let quota = chain::Chain::new(
            "web: {request_seconds: 10, search: {provider: auto, fallback_to_public_google: true}}",
            "quota",
            &serp,
            None,
        )
        .await;
        quota.web.deny(crate::common::home::SEEDED_WEB_RULE, true).unwrap();
        for (other_rule, code) in [(false, "WEB_SEARCH_QUOTA"), (true, "WEB_SEARCH_COOLDOWN")] {
            if other_rule {
                quota.web.allow("https://www.example.org/*", true).unwrap();
            }
            let failure = quota.search("three").await.unwrap_err();
            assert_eq!(failure.code, code, "{}", failure.message);
            assert!(
                failure.message.contains("permits no public Google fallback"),
                "{}",
                failure.message
            );
            let event = json!({"tool": "web_search", "ok": false, "code": failure.code});
            assert_eq!(super::super::loop_runner::loop_blocking_web_code(&[event]), None);
        }

        // Keyless, the original wording stays: there really is no SerpAPI key.
        let keyless = chain::Chain::new("web: {search: {provider: auto}}", "", &serp, None).await;
        keyless.web.deny(crate::common::home::SEEDED_WEB_RULE, true).unwrap();
        let failure = keyless.search("three").await.unwrap_err();
        assert_eq!(failure.code, "WEB_ALLOWLIST_EMPTY");
        assert!(
            failure.message.contains("no SerpAPI key is configured"),
            "{}",
            failure.message
        );
        assert!(!failure.message.contains("daily search limit"), "{}", failure.message);
        assert!(
            !failure.message.contains("save a Tavily"),
            "one key hint is enough: {}",
            failure.message
        );
    }

    /// #1311: which Google candidates a blocked rule covers decides the remedy.
    /// A blocked candidate is never offered an allow rule, since a block wins
    /// over every allow; one that only lacks a rule is, by its own origin.
    /// Only keyless `auto` names a key. Builds no request.
    #[tokio::test]
    async fn a_google_refusal_offers_only_a_remedy_that_applies() {
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new("web: {search: {provider: auto}}", "", &serp, None).await;
        let candidates: Vec<url::Url> = [
            "https://www.google.com/search?q=weather&num=5",
            "https://google.com/search?q=weather&num=5",
        ]
        .iter()
        .map(|raw| url::Url::parse(raw).unwrap())
        .collect();
        let refusal = || GoogleRefusal::of(&chain.web.enabled_policy(true).unwrap(), &candidates);
        let block = |pattern: &str| chain.web.block_rules(&[pattern.to_string()], true).unwrap();
        let unblock = |pattern: &str| chain.web.unblock(pattern, true).unwrap();
        let www = "https://www.google.com".to_string();
        let apex = "https://google.com".to_string();

        // Another site's rule, none for Google: the allow advice is unchanged.
        chain.web.allow("https://www.example.org/*", true).unwrap();
        chain.web.deny(crate::common::home::SEEDED_WEB_RULE, true).unwrap();
        let missing = refusal();
        assert_eq!(missing.blocked, Vec::<String>::new());
        assert_eq!(missing.allow.as_deref(), Some("https://www.google.com/*"));
        let failure = missing.error(false);
        assert_eq!(failure.code, "WEB_GOOGLE_PERMISSION");
        assert!(
            failure.message.contains("https://www.google.com/*"),
            "{}",
            failure.message
        );

        // www blocked, the apex only unruled: the allow rule names the apex.
        block("https://www.google.com/*");
        let one = refusal();
        assert_eq!(
            (one.blocked.clone(), one.allow.as_deref()),
            (vec![www.clone()], Some("https://google.com/*"))
        );
        let failure = one.error(false);
        assert_eq!(failure.code, "WEB_GOOGLE_PERMISSION");
        assert!(
            failure.message.contains("/web allow https://google.com/* permits it"),
            "{}",
            failure.message
        );
        assert!(
            !failure.message.contains("/web allow https://www.google.com/*"),
            "{}",
            failure.message
        );
        unblock("https://www.google.com/*");

        // The issue's bare-host block covers both: no allow rule is offered.
        block("https://google.com");
        let both = refusal();
        assert_eq!((both.blocked.clone(), both.allow.clone()), (vec![www, apex], None));
        for key_unset in [true, false] {
            let failure = both.error(key_unset);
            assert_eq!(failure.code, "WEB_GOOGLE_PERMISSION");
            for part in ["block wins over every allow rule", "/web status", "/web unblock"] {
                assert!(failure.message.contains(part), "{}", failure.message);
            }
            assert!(!failure.message.contains("/web allow"), "{}", failure.message);
            assert!(!failure.message.contains("key"), "{}", failure.message);
            assert_eq!(failure.details[GOOGLE_REMEDY].as_str(), Some(both.remedy().as_str()));
        }

        // An empty allowlist with Google blocked: the block is the refusal.
        chain.web.deny("https://www.example.org/*", true).unwrap();
        assert!(refusal().empty);
        assert_eq!(refusal().error(true).code, "WEB_GOOGLE_PERMISSION");

        // An empty allowlist, nothing blocked: keyless `auto` keeps its key
        // advice; any other mode names no key it did not read.
        unblock("https://google.com");
        let keyless = refusal().error(true);
        assert_eq!(keyless.code, "WEB_ALLOWLIST_EMPTY");
        assert!(
            keyless.message.contains("no SerpAPI key is configured"),
            "{}",
            keyless.message
        );
        let other = refusal().error(false);
        assert_eq!(other.code, "WEB_ALLOWLIST_EMPTY");
        assert_eq!(
            other.message,
            "No URL rule permits public Google; /web allow https://www.google.com/* permits it."
        );
    }

    /// `/web status` names the Google hosts a blocked rule covers and the
    /// allow pattern that would still work, from the same `GoogleRefusal` a
    /// search uses, so the console never offers an allow rule a block wins over.
    #[tokio::test]
    async fn web_status_names_the_google_hosts_a_block_covers() {
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new("web: {search: {provider: auto}}", "", &serp, None).await;
        let google = |chain: &chain::Chain| chain.web.status(true, "owner").unwrap()["public_google"].clone();
        assert_eq!(
            google(&chain),
            json!({"permitted": true, "blocked": [], "allow": "https://www.google.com/*"})
        );
        chain
            .web
            .block_rules(&["https://www.google.com/*".into()], true)
            .unwrap();
        assert_eq!(
            google(&chain),
            json!({"permitted": false, "blocked": ["https://www.google.com"], "allow": "https://google.com/*"})
        );
        chain.web.unblock("https://www.google.com/*", true).unwrap();
        chain.web.block_rules(&["https://google.com".into()], true).unwrap();
        assert_eq!(
            google(&chain),
            json!({"permitted": false, "blocked": ["https://www.google.com", "https://google.com"], "allow": null})
        );
    }

    /// Under `auto` the status names the provider the saved keys select. A key
    /// that cannot be read leaves only that unknown: a change that was already
    /// saved is not answered as refused, and the policy stays readable.
    #[tokio::test]
    async fn an_unreadable_search_key_leaves_only_the_provider_unknown() {
        let serp = chain::serpapi().await;
        let mut chain = chain::Chain::new("web: {search: {provider: auto}}", "", &serp, None).await;
        chain.web.tavily_key_from_file = true;
        std::fs::write(chain.dir.path().join(".env"), "SERPAPI_API_KEY=not a key\n").unwrap();
        let unreadable = chain.web.search_key().unwrap_err();
        assert_eq!(unreadable.code, "WEB_SEARCH_KEY_UNAVAILABLE");

        let saved = chain
            .web
            .set_mode(super::super::web_policy::Mode::Denylist, true, true)
            .unwrap();
        assert_eq!(saved["mode"], "denylist");
        assert_eq!(saved["search_selection"], json!({"primary": null, "automatic": true}));
        assert_eq!(saved["search_provider"], json!(unreadable.message));
        assert_eq!(
            chain.search("veeam").await.unwrap_err().code,
            unreadable.code,
            "the search is what refuses"
        );

        chain.web.search_provider = SearchProvider::GooglePublic;
        let forced = chain.web.status(true, "owner").unwrap();
        assert_eq!(forced["search_selection"]["primary"], "google-public", "reads no key");
    }

    /// `permitted` is the check a keyless search makes, so the console stops
    /// asking for a rule that is already there (a fresh home seeds
    /// `SEEDED_WEB_RULE`). A path rule permits every query, an exact-URL rule
    /// only its own, denylist mode whatever no block covers, and a block wins
    /// over an allow rule.
    #[tokio::test]
    async fn web_status_says_when_public_google_is_already_permitted() {
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new("web: {search: {provider: auto}}", "", &serp, None).await;
        let permitted =
            |chain: &chain::Chain| chain.web.status(true, "owner").unwrap()["public_google"]["permitted"].clone();
        assert_eq!(
            permitted(&chain),
            json!(true),
            "a fresh home's seeded rule permits public Google"
        );
        chain.web.deny(crate::common::home::SEEDED_WEB_RULE, true).unwrap();
        assert_eq!(permitted(&chain), json!(false), "no rule covers Google");
        chain
            .web
            .allow("https://www.google.com/search?q=weather&num=5", true)
            .unwrap();
        assert_eq!(
            permitted(&chain),
            json!(false),
            "an exact-URL rule permits only its own query"
        );
        chain.web.allow("https://google.com/*", true).unwrap();
        assert_eq!(
            permitted(&chain),
            json!(true),
            "the apex rule permits a search on the second candidate"
        );
        chain.web.block_rules(&["https://google.com".into()], true).unwrap();
        assert_eq!(permitted(&chain), json!(false), "a block wins over the allow rule");
        chain
            .web
            .set_mode(super::super::web_policy::Mode::Denylist, true, true)
            .unwrap();
        assert_eq!(permitted(&chain), json!(false), "denylist mode still honours the block");
        chain.web.unblock("https://google.com", true).unwrap();
        assert_eq!(
            permitted(&chain),
            json!(true),
            "denylist mode permits an unblocked Google"
        );
    }

    /// #1311 acceptance: forced public Google with its host blocked refuses
    /// before any request. It points to the block list and never to an allow
    /// rule or a key, since this mode reads no saved key. Adding the allow rule
    /// again changes nothing, and an empty allowlist names no key either.
    #[tokio::test]
    async fn forced_public_google_names_the_block_and_no_key() {
        let serp = chain::serpapi().await;
        let google = chain::google().await;
        let yaml = "web: {request_seconds: 10, search: {provider: google-public}}";
        let chain = chain::Chain::new(yaml, "good", &serp, Some(&google)).await;
        let fixture = "http://google.fixture/*"; // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
        chain.web.block_rules(&[fixture.to_string()], true).unwrap();
        for _ in 0..2 {
            let failure = chain.search("weather").await.unwrap_err();
            assert_eq!(failure.code, "WEB_GOOGLE_PERMISSION", "{}", failure.message);
            assert!(failure.message.contains("/web unblock"), "{}", failure.message);
            assert!(!failure.message.contains("/web allow"), "{}", failure.message);
            assert!(!failure.message.contains("key"), "{}", failure.message);
            chain.web.allow(fixture, true).unwrap();
        }

        chain.web.unblock(fixture, true).unwrap();
        chain.web.deny(fixture, true).unwrap();
        chain.web.deny(crate::common::home::SEEDED_WEB_RULE, true).unwrap();
        let failure = chain.search("weather").await.unwrap_err();
        assert_eq!(failure.code, "WEB_ALLOWLIST_EMPTY", "{}", failure.message);
        let remedy = format!("/web allow {fixture} permits it.");
        assert!(failure.message.ends_with(&remedy), "{}", failure.message);
        assert!(!failure.message.contains("SerpAPI"), "{}", failure.message);
        assert_eq!(google.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(serp.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// #1311 on #1306's path: a keyed failure whose public fallback is blocked
    /// keeps its own code and says the block, not an allow rule that cannot
    /// win over it. A server /loop still treats the spent day as transient.
    #[tokio::test]
    async fn a_keyed_fallback_to_a_blocked_google_names_the_block() {
        let serp = chain::serpapi().await;
        let yaml = "web: {request_seconds: 10, search: {provider: auto, fallback_to_public_google: true, \
                    serpapi_units_per_day: 1}}";
        let chain = chain::Chain::new(yaml, "good", &serp, None).await;
        chain.web.block_rules(&["https://google.com".into()], true).unwrap();
        assert_eq!(chain.search("one").await.unwrap()["provider"], "google-serpapi");
        let failure = chain.search("two").await.unwrap_err();
        assert_eq!(failure.code, "WEB_SEARCH_DAILY_CAP", "{}", failure.message);
        assert!(
            failure.message.contains(
                "The URL policy permits no public Google fallback; a blocked rule covers public Google search \
                 on https://www.google.com and https://google.com"
            ),
            "{}",
            failure.message
        );
        assert!(!failure.message.contains("/web allow"), "{}", failure.message);
        assert!(!failure.message.contains("no SerpAPI key"), "{}", failure.message);
        let event = json!({"tool": "web_search", "ok": false, "code": failure.code});
        assert_eq!(super::super::loop_runner::loop_blocking_web_code(&[event]), None);
        assert_eq!(serp.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tavily_answers_with_snippets_only_and_spends_no_later_hop() {
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let google = chain::google().await;
        let chain = chain::Chain::new(TAVILY_CHAIN, "good", &serp, Some(&google))
            .await
            .with_tavily("good", &tv);
        let value = chain.search("veeam cve").await.unwrap();
        assert_eq!(value["provider"], "tavily");
        assert_eq!(value["results"][0]["title"], "Tavily row");
        assert_eq!(value["results"][0]["snippet"], "highlight");
        assert!(value.get("fallback_from").is_none());
        // Fixed failure messages: neither the listing nor the audit text is echoed, since a
        // failure here means either may hold provider or credential data.
        let text = value.to_string();
        assert!(
            !text.contains("PROVIDER ANSWER") && !text.contains("FULL PAGE BODY"),
            "listing carried the provider answer or a page body"
        );
        assert_eq!(tv.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(serp.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(google.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let audit = std::fs::read_to_string(chain.dir.path().join("audit.jsonl")).unwrap_or_default();
        assert!(
            !audit.contains("veeam cve") && !audit.contains("Bearer"),
            "audit log recorded the query or an Authorization header"
        );
    }

    #[tokio::test]
    async fn a_spent_tavily_plan_falls_back_to_serpapi_then_cools_down() {
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new(TAVILY_CHAIN, "good", &serp, None)
            .await
            .with_tavily("quota", &tv);
        let first = chain.search("veeam cve").await.unwrap();
        assert_eq!(first["provider"], "google-serpapi");
        assert_eq!(first["fallback_from"], json!(["tavily"]));
        let second = chain.search("veeam backup").await.unwrap();
        assert_eq!(second["provider"], "google-serpapi");
        assert_eq!(
            tv.hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the cooling Tavily was asked once"
        );
        let codes: Vec<Value> = chain
            .audit_events("web_search_fallback")
            .iter()
            .map(|line| line["code"].clone())
            .collect();
        assert_eq!(codes, [json!("WEB_SEARCH_QUOTA"), json!("WEB_SEARCH_COOLDOWN")]);
        let cooldowns = chain.audit_events("web_search_cooldown");
        assert_eq!(cooldowns.len(), 1);
        assert_eq!(cooldowns[0]["provider"], "tavily");
    }

    #[tokio::test]
    async fn a_rejected_or_missing_tavily_key_stays_loud_and_spends_nothing_else() {
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let google = chain::google().await;
        let rejected = chain::Chain::new(TAVILY_CHAIN, "good", &serp, Some(&google))
            .await
            .with_tavily("bad", &tv);
        assert_eq!(
            rejected.search("veeam cve").await.unwrap_err().code,
            "WEB_SEARCH_KEY_REJECTED"
        );
        assert!(
            rejected.audit_events("web_search_cooldown").is_empty(),
            "a bad key never pauses"
        );
        let missing = chain::Chain::new(TAVILY_CHAIN, "good", &serp, Some(&google))
            .await
            .with_tavily("", &tv);
        assert_eq!(
            missing.search("veeam cve").await.unwrap_err().code,
            "WEB_SEARCH_KEY_MISSING"
        );
        assert_eq!(tv.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(serp.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(google.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn auto_searches_a_saved_tavily_key_first_then_serpapi_then_public_google() {
        use std::sync::atomic::Ordering::SeqCst;
        // Both keys saved: Tavily wins, and SerpAPI is not asked.
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new("{}", "good", &serp, None)
            .await
            .with_tavily("good", &tv);
        assert_eq!(chain.search("veeam cve").await.unwrap()["provider"], "tavily");
        assert_eq!((tv.hits.load(SeqCst), serp.hits.load(SeqCst)), (1, 0));

        // Only a Tavily key: auto is Tavily.
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new("{}", "", &serp, None).await.with_tavily("good", &tv);
        assert_eq!(chain.search("veeam cve").await.unwrap()["provider"], "tavily");
        assert_eq!((tv.hits.load(SeqCst), serp.hits.load(SeqCst)), (1, 0));

        // Only a SerpAPI key: auto is SerpAPI, as before, and Tavily is never asked.
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new("{}", "good", &serp, None).await.with_tavily("", &tv);
        assert_eq!(chain.search("veeam cve").await.unwrap()["provider"], "google-serpapi");
        assert_eq!((tv.hits.load(SeqCst), serp.hits.load(SeqCst)), (0, 1));

        // No key: public Google, and neither keyed provider is asked.
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let google = chain::google().await;
        let chain = chain::Chain::new("{}", "", &serp, Some(&google))
            .await
            .with_tavily("", &tv);
        assert_eq!(chain.search("veeam cve").await.unwrap()["provider"], "google-public");
        assert_eq!((tv.hits.load(SeqCst), serp.hits.load(SeqCst)), (0, 0));

        // A forced SerpAPI is not reordered by a saved Tavily key.
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new("web: {search: {provider: serpapi}}", "good", &serp, None)
            .await
            .with_tavily("good", &tv);
        assert_eq!(chain.search("veeam cve").await.unwrap()["provider"], "google-serpapi");
        assert_eq!(tv.hits.load(SeqCst), 0);

        // Auto with both keys follows the same fallback flags as a forced Tavily:
        // a down Tavily reaches SerpAPI only when fallback_to_serpapi is on.
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new("web: {search: {fallback_to_serpapi: true}}", "good", &serp, None)
            .await
            .with_tavily_at("good", chain::refused_addr());
        let value = chain.search("veeam cve").await.unwrap();
        assert_eq!(value["provider"], "google-serpapi");
        assert_eq!(value["fallback_from"], json!(["tavily"]));
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new("{}", "good", &serp, None)
            .await
            .with_tavily_at("good", chain::refused_addr());
        assert_eq!(chain.search("veeam cve").await.unwrap_err().code, "WEB_SEARCH_PROVIDER");
        assert_eq!(serp.hits.load(SeqCst), 0, "no SerpAPI hop without its flag");
    }

    async fn tavily_key_during_dns(replacement: Option<&str>) {
        use std::sync::{atomic::Ordering::SeqCst, Arc};
        use tokio::sync::Notify;

        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let mut chain = chain::Chain::new(TAVILY_CHAIN, "good", &serp, None)
            .await
            .with_tavily("good", &tv);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        chain.web.test_dns_wait = Some((started.clone(), release.clone()));

        let change_key = async {
            tokio::time::timeout(Duration::from_secs(3), started.notified())
                .await
                .expect("search must reach the DNS fixture");
            let (sets, clears) = match replacement {
                Some(key) => (
                    std::collections::BTreeMap::from([("TAVILY_API_KEY".into(), key.into())]),
                    vec![],
                ),
                None => (std::collections::BTreeMap::new(), vec!["TAVILY_API_KEY".into()]),
            };
            super::super::env_keys::update_keys(&chain.dir.path().join(".env"), &sets, &clears).unwrap();
            release.notify_one();
        };
        let (result, ()) = tokio::join!(chain.search("fixture query"), change_key);

        if replacement == Some("good") {
            let result = result.unwrap();
            assert_eq!(result["provider"], "tavily");
            assert_eq!(result["results"][0]["title"], "Tavily row");
            assert_eq!(tv.hits.load(SeqCst), 1);
        } else {
            assert_eq!(result.unwrap_err().code, "WEB_SEARCH_KEY_CHANGED");
            assert_eq!(tv.hits.load(SeqCst), 0, "Tavily received a request after rotation");
        }
        assert_eq!(serp.hits.load(SeqCst), 0, "a key change must not trigger fallback");
    }

    #[tokio::test]
    async fn tavily_key_cleared_during_dns_never_sends() {
        tavily_key_during_dns(None).await;
    }

    #[tokio::test]
    async fn tavily_key_replaced_during_dns_never_sends() {
        tavily_key_during_dns(Some("replacement")).await;
    }

    #[tokio::test]
    async fn tavily_key_unchanged_during_dns_can_send() {
        tavily_key_during_dns(Some("good")).await;
    }

    #[tokio::test]
    async fn a_tavily_key_cleared_while_the_search_waits_is_never_sent() {
        use std::sync::atomic::Ordering::SeqCst;
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new("{}", "", &serp, None).await.with_tavily("good", &tv);
        // Every permit is taken, so the search reads its key and then waits.
        let held = chain
            .web
            .permits
            .clone()
            .acquire_many_owned(chain.web.limits.concurrency as u32)
            .await
            .unwrap();
        let clear = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            super::super::env_keys::update_keys(
                &chain.dir.path().join(".env"),
                &std::collections::BTreeMap::new(),
                &["TAVILY_API_KEY".to_string()],
            )
            .unwrap();
            drop(held);
        };
        let (result, ()) = tokio::join!(chain.search("veeam cve"), clear);
        assert_eq!(result.unwrap_err().code, "WEB_SEARCH_KEY_CHANGED");
        assert_eq!(
            (tv.hits.load(SeqCst), serp.hits.load(SeqCst)),
            (0, 0),
            "a cleared key reaches no provider"
        );
    }

    #[tokio::test]
    async fn a_serpapi_key_cleared_while_the_search_waits_is_never_sent() {
        use std::sync::atomic::Ordering::SeqCst;
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new("{}", "good", &serp, None).await;
        // Every permit is taken, so the search reads its key and then waits.
        let held = chain
            .web
            .permits
            .clone()
            .acquire_many_owned(chain.web.limits.concurrency as u32)
            .await
            .unwrap();
        let clear = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            super::super::env_keys::update_keys(
                &chain.dir.path().join(".env"),
                &std::collections::BTreeMap::new(),
                &["SERPAPI_API_KEY".to_string()],
            )
            .unwrap();
            drop(held);
        };
        let (result, ()) = tokio::join!(chain.search("veeam cve"), clear);
        assert_eq!(result.unwrap_err().code, "WEB_SEARCH_KEY_CHANGED");
        assert_eq!(serp.hits.load(SeqCst), 0, "a cleared key reaches no provider");
    }

    #[tokio::test]
    async fn fallback_is_off_by_default_and_a_down_tavily_stays_explicit() {
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new(&chain::yaml(""), "good", &serp, None)
            .await
            .with_tavily_at("good", chain::refused_addr());
        let err = chain.search("veeam cve").await.unwrap_err();
        assert_eq!(err.code, "WEB_SEARCH_PROVIDER");
        assert_eq!(
            serp.hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no hop was enabled"
        );
        assert!(chain.audit_events("web_search_fallback").is_empty());
    }

    #[tokio::test]
    async fn a_down_tavily_falls_back_to_serpapi_and_says_so() {
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new(&chain::yaml(", fallback_to_serpapi: true"), "good", &serp, None)
            .await
            .with_tavily_at("good", chain::refused_addr());
        let value = chain.search("veeam cve").await.unwrap();
        assert_eq!(value["provider"], "google-serpapi");
        assert_eq!(value["fallback_from"], json!(["tavily"]));
        assert_eq!(value["results"][0]["title"], "SerpAPI row");
        let lines = chain.audit_events("web_search_fallback");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["from"], "tavily");
        assert_eq!(lines[0]["to"], "google-serpapi");
        assert_eq!(lines[0]["code"], "WEB_SEARCH_PROVIDER");
        let text = std::fs::read_to_string(chain.dir.path().join("audit.jsonl")).unwrap();
        assert!(
            !text.contains("veeam cve") && !text.contains("\"good\""),
            "audit lines carry codes, never the query or a key"
        );
    }

    /// A keyed provider whose name does not resolve (NXDOMAIN, a resolver
    /// that blocks it) cannot answer, as a refused connection cannot: the
    /// search moves on instead of failing while the next hop could answer.
    #[tokio::test]
    async fn an_unresolvable_tavily_falls_back_to_serpapi() {
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new(&chain::yaml(", fallback_to_serpapi: true"), "good", &serp, None)
            .await
            .with_unresolvable_tavily("good");
        let value = chain.search("veeam cve").await.unwrap();
        assert_eq!(value["provider"], "google-serpapi");
        assert_eq!(value["fallback_from"], json!(["tavily"]));
        let lines = chain.audit_events("web_search_fallback");
        assert_eq!(lines.len(), 1);
        // A resolver slower than the hop's budget times out instead, which
        // falls through too; `falls_through` pins WEB_DNS itself.
        assert!(
            matches!(lines[0]["code"].as_str(), Some("WEB_DNS" | "WEB_TIMEOUT")),
            "{lines:?}"
        );
    }

    /// A blocking resolver (Pi-hole, NextDNS) answers a name it blocks with
    /// 0.0.0.0 and ::. Still refused, never dialled, but the provider is
    /// unreachable from here, so the search moves on. The audit line names
    /// the block.
    #[tokio::test]
    async fn a_blocking_resolver_answer_falls_back_to_serpapi() {
        let any4 = "http://0.0.0.0/search"; // DevSkim: ignore DS137138 because this IP-literal endpoint is never dialled; the address check refuses it.
        let any6 = "http://[::]/search"; // DevSkim: ignore DS137138 because this IP-literal endpoint is never dialled; the address check refuses it.
        for endpoint in [any4, any6] {
            let serp = chain::serpapi().await;
            let chain = chain::Chain::new(&chain::yaml(", fallback_to_serpapi: true"), "good", &serp, None)
                .await
                .with_tavily_endpoint("good", endpoint);
            let value = chain.search("veeam cve").await.unwrap();
            assert_eq!(value["provider"], "google-serpapi", "{endpoint}");
            assert_eq!(value["fallback_from"], json!(["tavily"]), "{endpoint}");
            let lines = chain.audit_events("web_search_fallback");
            assert_eq!(lines.len(), 1, "{endpoint}");
            assert_eq!(lines[0]["code"], "WEB_SSRF_DENIED", "{endpoint}");
            assert_eq!(lines[0]["dns_block"], true, "{endpoint}");
        }
    }

    /// Any other private answer for a fixed provider host stays loud: the
    /// search ends there and the next hop is never asked.
    #[tokio::test]
    async fn a_private_provider_answer_does_not_fall_back() {
        let loopback = "http://127.0.0.1:9/search"; // DevSkim: ignore DS137138 because this loopback endpoint is never dialled; the address check refuses it.
        let private = "http://10.0.0.1/search"; // DevSkim: ignore DS137138 because this private endpoint is never dialled; the address check refuses it.
        for endpoint in [loopback, private] {
            let serp = chain::serpapi().await;
            let chain = chain::Chain::new(&chain::yaml(", fallback_to_serpapi: true"), "good", &serp, None)
                .await
                .with_tavily_endpoint("good", endpoint);
            let failure = chain.search("veeam cve").await.unwrap_err();
            assert_eq!(failure.code, "WEB_SSRF_DENIED", "{endpoint}");
            assert!(failure.details.get("dns_block").is_none(), "{endpoint}");
            assert_eq!(serp.hits.load(std::sync::atomic::Ordering::SeqCst), 0, "{endpoint}");
            assert!(chain.audit_events("web_search_fallback").is_empty(), "{endpoint}");
        }
    }

    #[tokio::test]
    async fn zero_tavily_results_are_an_answer_not_a_fallback() {
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let google = chain::google().await;
        let chain = chain::Chain::new(
            &chain::yaml(", fallback_to_serpapi: true, fallback_to_public_google: true"),
            "good",
            &serp,
            Some(&google),
        )
        .await
        .with_tavily("zero", &tv);
        let value = chain.search("nothing matches").await.unwrap();
        assert_eq!(value["provider"], "tavily");
        assert_eq!(value["results"], json!([]));
        assert!(value.get("fallback_from").is_none());
        assert_eq!(serp.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(google.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// SerpAPI's zero-result answer carries an `error` beside
    /// `organic_results_state: "Fully empty"`: it is an empty listing that ends
    /// the search, not a provider error that falls through to public Google.
    #[tokio::test]
    async fn a_fully_empty_serpapi_answer_is_an_answer_not_a_fallback() {
        let serp = chain::serpapi().await;
        let google = chain::google().await;
        let chain = chain::Chain::new(
            &chain::yaml(", fallback_to_serpapi: true, fallback_to_public_google: true"),
            "empty",
            &serp,
            Some(&google),
        )
        .await
        .with_tavily_at("good", chain::refused_addr());
        let value = chain.search("nothing matches").await.unwrap();
        assert_eq!(value["provider"], "google-serpapi");
        assert_eq!(value["results"], json!([]));
        assert_eq!(serp.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(google.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_rejected_key_never_reaches_public_google() {
        let serp = chain::serpapi().await;
        let google = chain::google().await;
        let chain = chain::Chain::new(
            &chain::yaml(", fallback_to_serpapi: true, fallback_to_public_google: true"),
            "bad",
            &serp,
            Some(&google),
        )
        .await
        .with_tavily_at("good", chain::refused_addr());
        assert_eq!(
            chain.search("veeam cve").await.unwrap_err().code,
            "WEB_SEARCH_KEY_REJECTED",
            "the operator's error stays loud"
        );
        assert_eq!(google.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_spent_quota_moves_on_to_public_google_on_the_first_search_and_then_skips_serpapi() {
        let serp = chain::serpapi().await;
        let google = chain::google().await;
        let down = chain::refused_addr();
        let yaml = chain::yaml(", fallback_to_serpapi: true, fallback_to_public_google: true");
        let chain = chain::Chain::new(&yaml, "quota", &serp, Some(&google))
            .await
            .with_tavily_at("good", down);
        let first = chain.search("veeam cve").await.unwrap();
        assert_eq!(first["provider"], "google-public");
        assert_eq!(first["fallback_from"], json!(["tavily", "google-serpapi"]));
        let second = chain.search("veeam backup").await.unwrap();
        assert_eq!(second["provider"], "google-public");
        assert_eq!(
            serp.hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the cooling SerpAPI was asked once"
        );
        let codes: Vec<Value> = chain
            .audit_events("web_search_fallback")
            .iter()
            .map(|line| line["code"].clone())
            .collect();
        assert_eq!(
            codes,
            [
                json!("WEB_SEARCH_PROVIDER"),
                json!("WEB_SEARCH_QUOTA"),
                json!("WEB_SEARCH_PROVIDER"),
                json!("WEB_SEARCH_COOLDOWN")
            ]
        );
        // Without the public hop nobody is spent beyond the operator's opt-ins: still an error.
        let alone = chain::Chain::new(&chain::yaml(", fallback_to_serpapi: true"), "quota", &serp, None)
            .await
            .with_tavily_at("good", down);
        assert_eq!(alone.search("veeam cve").await.unwrap_err().code, "WEB_SEARCH_QUOTA");
    }

    #[tokio::test]
    async fn a_serpapi_cooldown_is_skipped_to_public_google_without_a_request() {
        let serp = chain::serpapi().await;
        let google = chain::google().await;
        // Keyed auto: SerpAPI first, public Google as the opt-in last hop.
        let chain = chain::Chain::new(
            "web: {search: {fallback_to_public_google: true}}",
            "quota",
            &serp,
            Some(&google),
        )
        .await;
        let first = chain.search("first").await.unwrap();
        assert_eq!(first["provider"], "google-public");
        assert_eq!(first["fallback_from"], json!(["google-serpapi"]));
        let value = chain.search("second").await.unwrap();
        assert_eq!(value["provider"], "google-public");
        assert_eq!(value["fallback_from"], json!(["google-serpapi"]));
        assert_eq!(
            serp.hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "cooling SerpAPI was not asked again"
        );
        assert_eq!(google.hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        let lines = chain.audit_events("web_search_fallback");
        assert_eq!(lines[0]["code"], "WEB_SEARCH_QUOTA");
        assert_eq!(lines[1]["code"], "WEB_SEARCH_COOLDOWN");
    }

    #[tokio::test]
    async fn a_slow_serpapi_leaves_time_for_the_public_google_fallback() {
        // The reserve's request share is a fixed 1 s, so with no pacing wait due
        // public Google gets about 1 s of wall clock after SerpAPI times out, and
        // a runner stall that long fails the search. A public search that just
        // left makes the reserve its ~3 s pacing wait plus 1 s: SerpAPI gets
        // (8 - 4) = 4 s, the wait is over when it times out, and public Google
        // gets ~4 s. The discriminator is `budget_ms`, computed before any
        // request leaves: with no reserve SerpAPI gets all 8 s.
        let serp = chain::serpapi().await;
        let google = chain::google().await;
        let chain = chain::Chain::new(
            "web: {request_seconds: 8, search: {fallback_to_public_google: true}}",
            "slow",
            &serp,
            Some(&google),
        )
        .await;
        *chain.web.public_search_sent.lock().unwrap() = Some(tokio::time::Instant::now());
        let started = tokio::time::Instant::now();
        let result = chain.search("veeam cve").await;
        let attempts = chain.audit_events("web_search_attempt");
        assert_eq!(attempts.len(), 2, "{attempts:?}");
        assert_eq!(attempts[0]["provider"], "google-serpapi");
        assert_eq!(attempts[0]["code"], "WEB_TIMEOUT");
        assert!(
            attempts[0]["budget_ms"].as_u64().unwrap() <= 7000,
            "SerpAPI must leave public Google its reserve: {attempts:?}"
        );
        assert_eq!(attempts[1]["provider"], "google-public");
        assert!(attempts[1]["budget_ms"].as_u64().unwrap() > 0, "{attempts:?}");
        let value = result.unwrap();
        assert_eq!(value["provider"], "google-public");
        assert_eq!(value["fallback_from"], json!(["google-serpapi"]));
        assert_eq!(serp.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(google.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[tokio::test]
    async fn a_slow_serpapi_with_no_pacing_due_still_reaches_public_google() {
        // The shipped hot path end to end: no public search is recent, so the
        // reserve is exactly 1 s, SerpAPI gets 8 - 1 = 7 s and public Google the
        // ~1 s left. `budget_ms` is checked on every try: a wrong reserve fails
        // the first one whatever the runner load. If the runner consumes that
        // second before or during the public hop, retry on a fresh chain. The
        // test still requires a successful public hop within three tries.
        const TRIES: usize = 3;
        let yaml = "web: {request_seconds: 8, search: {fallback_to_public_google: true}}";
        for attempt in 1..=TRIES {
            let serp = chain::serpapi().await;
            let google = chain::google().await;
            let chain = chain::Chain::new(yaml, "slow", &serp, Some(&google)).await;
            assert_eq!(
                chain.web.public_search_reserve(),
                Duration::from_secs(1),
                "no pacing wait is due"
            );
            let result = chain.search("veeam cve").await;
            let attempts = chain.audit_events("web_search_attempt");
            assert_eq!(attempts.len(), 2, "{attempts:?}");
            assert_eq!(attempts[0]["provider"], "google-serpapi");
            assert_eq!(attempts[0]["code"], "WEB_TIMEOUT");
            let serp_budget = attempts[0]["budget_ms"].as_u64().unwrap();
            assert!(
                (6500..=7000).contains(&serp_budget),
                "SerpAPI gets the deadline less the 1 s reserve: {attempts:?}"
            );
            let public = &attempts[1];
            assert_eq!(public["provider"], "google-public");
            assert_eq!(serp.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
            let public_code = public["code"].as_str();
            if public_code == Some("exhausted_before_attempt") {
                assert!(public.get("budget_ms").is_none(), "{attempts:?}");
                assert_eq!(google.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
                assert_eq!(result.as_ref().err().map(|err| err.code.as_str()), Some("WEB_TIMEOUT"));
            } else {
                assert!(public["budget_ms"].as_u64().is_some_and(|ms| ms > 0), "{attempts:?}");
            }
            if attempt < TRIES && matches!(public_code, Some("WEB_TIMEOUT" | "exhausted_before_attempt")) {
                eprintln!("try {attempt}: public Google ran out of its ~1 s of wall clock; retrying: {attempts:?}");
                continue;
            }
            let value = result.expect("public Google must succeed within three tries");
            assert_eq!(value["provider"], "google-public");
            assert_eq!(value["fallback_from"], json!(["google-serpapi"]));
            assert_eq!(google.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
            return;
        }
    }

    #[tokio::test]
    async fn a_keyed_provider_keeps_the_time_public_google_cannot_use() {
        // The discriminator is each attempt's `budget_ms`, computed from config
        // before any request leaves, so runner load cannot hide a wrong reserve.
        // The 2.5 s "late" answer then shows the budget is honoured; this test's
        // 8 s deadline leaves it seconds of slack on a loaded runner.
        //
        // No pacing wait is due: SerpAPI gets 8 - 1 = 7 s. Holding back the whole
        // 3 s pace plus 1 s, as before, left it 4 s.
        let serp = chain::serpapi().await;
        let google = chain::google().await;
        let yaml = "web: {request_seconds: 8, search: {fallback_to_public_google: true}}";
        let chain = chain::Chain::new(yaml, "late", &serp, Some(&google)).await;
        assert_eq!(
            chain.web.public_search_reserve(),
            Duration::from_secs(1),
            "no pacing wait is due"
        );
        let value = chain.search("veeam cve").await.unwrap();
        assert_eq!(value["provider"], "google-serpapi");
        assert!(value.get("fallback_from").is_none());
        assert_eq!(google.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let attempt = &chain.audit_events("web_search_attempt")[0];
        assert_eq!(attempt["code"], "OK");
        assert!(attempt["budget_ms"].as_u64().unwrap() >= 6000, "{attempt}");

        // A public search just left: its pacing wait is due, so the reserve is
        // the old one and public Google still gets its turn after a slow hop.
        // The bounds only tell "pace counted" (about 4 s) from "not counted"
        // (1 s), so time spent between the two lines below cannot fail them.
        *chain.web.public_search_sent.lock().unwrap() = Some(tokio::time::Instant::now());
        let reserve = chain.web.public_search_reserve();
        assert!(
            reserve > Duration::from_secs(3) && reserve <= Duration::from_secs(4),
            "{reserve:?}"
        );

        // Public Google cooling down takes no share at all, even with its pacing
        // wait due: the 8 s deadline is SerpAPI's alone. Counting the cooling hop
        // would hold back the ~4 s reserve and leave SerpAPI about 4 s.
        let serp = chain::serpapi().await;
        let google = chain::google().await;
        let yaml = "web: {request_seconds: 8, search: {fallback_to_public_google: true}}";
        let chain = chain::Chain::new(yaml, "late", &serp, Some(&google)).await;
        *chain.web.public_search_sent.lock().unwrap() = Some(tokio::time::Instant::now());
        chain
            .web
            .search_cooldown
            .start(
                "google-public",
                "WEB_GOOGLE_CHALLENGE",
                &chain.web.limits,
                Instant::now(),
                unix_now(),
            )
            .unwrap();
        let value = chain.search("veeam cve").await.unwrap();
        assert_eq!(value["provider"], "google-serpapi");
        assert!(value.get("fallback_from").is_none());
        assert_eq!(google.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let attempt = &chain.audit_events("web_search_attempt")[0];
        assert_eq!(attempt["code"], "OK");
        assert!(attempt["budget_ms"].as_u64().unwrap() >= 7000, "{attempt}");
    }

    #[tokio::test]
    async fn two_slow_keyed_providers_still_reach_public_google() {
        // As above, a pacing wait that is due widens the public hop's wall clock
        // past the fixed 1 s. With `pace_ms: 5000` and a public search that just
        // left: Tavily gets (8 - 6) / 2 = 1 s, SerpAPI (7 - 5) = 2 s, public
        // Google waits out the pace and gets ~3 s. With no reserve the two keyed
        // hops get 4 s each and public Google nothing. `budget_ms` is the
        // discriminator, computed before any request leaves, and it is checked
        // on every try.
        //
        // Whether a keyed hop's request left inside its 1 s or 2 s is wall
        // clock: a paid hop reserves its unit in the ledger first, and on a new
        // home that is the schema, the marker and the reservation, 13 fsyncs
        // (measured). At 100 ms each the Tavily hop times out with nothing
        // sent, which is correct for the search and was a failure here. So the
        // ledger is established before the clock starts (4 fsyncs remain), and
        // a try where a hop ran out of wall clock before it sent, or public
        // Google ran out of its own, is repeated on a fresh chain. A hop that
        // sends twice fails at once; one that never sends fails the last try.
        const TRIES: usize = 3;
        let yaml = "web: {request_seconds: 8, pace_ms: 5000, search: {provider: tavily, fallback_to_serpapi: true, fallback_to_public_google: true}}";
        let hits = |fixture: &chain::Fixture| fixture.hits.load(std::sync::atomic::Ordering::SeqCst);
        for attempt in 1..=TRIES {
            let tv = chain::tavily().await;
            let serp = chain::serpapi().await;
            let google = chain::google().await;
            let chain = chain::Chain::new(yaml, "slow", &serp, Some(&google))
                .await
                .with_tavily("slow", &tv);
            assert_eq!(
                chain.web.units.used(super::super::web_units::Paid::Tavily, 0).unwrap(),
                0
            );
            *chain.web.public_search_sent.lock().unwrap() = Some(tokio::time::Instant::now());
            let started = tokio::time::Instant::now();
            let result = chain.search("veeam cve").await;
            let elapsed = started.elapsed();
            let attempts = chain.audit_events("web_search_attempt");
            assert_eq!(attempts.len(), 3, "{attempts:?}");
            let budget = |index: usize| attempts[index]["budget_ms"].as_u64().unwrap();
            for (index, provider) in ["tavily", "google-serpapi"].into_iter().enumerate() {
                assert_eq!(attempts[index]["provider"], provider);
                assert_eq!(attempts[index]["code"], "WEB_TIMEOUT");
            }
            assert!(
                budget(0) + budget(1) <= 7000,
                "the keyed hops must leave public Google its reserve: {attempts:?}"
            );
            assert_eq!(attempts[2]["provider"], "google-public");
            assert!(budget(2) > 0, "{attempts:?}");
            assert!(elapsed < Duration::from_secs(8), "{elapsed:?}");
            assert!(hits(&tv) <= 1 && hits(&serp) <= 1 && hits(&google) <= 1, "{attempts:?}");
            let stalled = hits(&tv) == 0 || hits(&serp) == 0 || attempts[2]["code"] == "WEB_TIMEOUT";
            if stalled && attempt < TRIES {
                eprintln!("try {attempt}: a hop ran out of wall clock; retrying: {attempts:?}");
                continue;
            }
            let value = result.unwrap();
            assert_eq!(value["provider"], "google-public");
            assert_eq!(value["fallback_from"], json!(["tavily", "google-serpapi"]));
            assert_eq!((hits(&tv), hits(&serp), hits(&google)), (1, 1, 1), "{attempts:?}");
            return;
        }
    }

    #[tokio::test]
    async fn the_whole_chain_shares_one_deadline() {
        let tv = chain::tavily().await;
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new(&chain::yaml_with(4, ", fallback_to_serpapi: true"), "good", &serp, None)
            .await
            .with_tavily("slow", &tv);
        let started = tokio::time::Instant::now();
        let value = chain.search("veeam cve").await.unwrap();
        let elapsed = started.elapsed();
        assert_eq!(value["provider"], "google-serpapi");
        assert_eq!(chain.audit_events("web_search_fallback")[0]["code"], "WEB_TIMEOUT");
        // request_seconds 4: Tavily gets min(4 - 2, 6) = 2 s, the chain ends inside 4 s.
        assert!(elapsed >= Duration::from_secs(2), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    }

    #[tokio::test]
    async fn serpapi_fallbacks_past_the_hourly_threshold_log_one_burst_line() {
        let serp = chain::serpapi().await;
        let chain = chain::Chain::new(
            &chain::yaml(", fallback_to_serpapi: true, fallback_alert_per_hour: 1"),
            "good",
            &serp,
            None,
        )
        .await
        .with_tavily_at("good", chain::refused_addr());
        for query in ["a one", "b two", "c three"] {
            chain.search(query).await.unwrap();
        }
        let bursts = chain.audit_events("web_search_fallback_burst");
        assert_eq!(bursts.len(), 1, "{bursts:?}");
        assert_eq!(bursts[0]["count"], 2);
        assert_eq!(bursts[0]["threshold"], 1);
    }

    #[test]
    fn public_pace_has_a_floor_and_refuses_past_the_deadline() {
        let now = tokio::time::Instant::now();
        let deadline = now + Duration::from_secs(8);
        assert_eq!(
            public_pace(None, 400, deadline).unwrap(),
            None,
            "the first search waits for nothing"
        );
        assert_eq!(
            public_pace(Some(now), 400, deadline).unwrap(),
            Some(now + Duration::from_millis(PUBLIC_SEARCH_PACE_FLOOR_MS)),
            "a configured pace below the floor is raised to it"
        );
        assert_eq!(
            public_pace(Some(now), 5000, deadline).unwrap(),
            Some(now + Duration::from_millis(5000))
        );
        let short = now + Duration::from_secs(3);
        assert_eq!(public_pace(Some(now), 400, short).unwrap_err().code, "WEB_SEARCH_PACED");
        let later = now + Duration::from_secs(10);
        assert!(
            public_pace(Some(now), 400, later + Duration::from_secs(8))
                .unwrap()
                .unwrap()
                <= later,
            "an old search leaves nothing to wait for"
        );
    }

    #[test]
    fn cooldown_starts_holds_expires_and_never_pauses_a_rejected_key() {
        let cfg = crate::common::config::AppConfig::from_str(
            "web: {search_cooldown_public_sec: 600, search_cooldown_quota_sec: 120}",
            std::path::Path::new("config.yaml"),
        )
        .unwrap();
        let limits = super::super::web_search::Limits::load(&cfg).unwrap();
        let pauses = SearchCooldown::default();
        let now = Instant::now();
        let wall = 1_800_000_000;
        assert!(pauses.holding("google-public", now).is_none());
        assert_eq!(
            pauses.start("google-public", "WEB_GOOGLE_CHALLENGE", &limits, now, wall),
            Some(wall + 600)
        );
        let held = pauses.holding("google-public", now + Duration::from_secs(599)).unwrap();
        assert_eq!(held.code, "WEB_GOOGLE_CHALLENGE");
        let message = cooldown_error("google-public", &held).message;
        assert!(message.contains("search is cooling down until "), "{message}");
        assert!(message.contains("WEB_GOOGLE_CHALLENGE"), "{message}");
        assert!(
            pauses.holding("google-serpapi", now).is_none(),
            "a pause is per provider"
        );
        assert!(pauses
            .holding("google-public", now + Duration::from_secs(600))
            .is_none());
        assert!(
            pauses.holding("google-public", now).is_none(),
            "an expired pause is removed"
        );
        assert_eq!(
            pauses.start("google-public", "WEB_GOOGLE_BLOCKED", &limits, now, wall),
            Some(wall + 600)
        );
        assert_eq!(
            pauses.start("google-serpapi", "WEB_SEARCH_QUOTA", &limits, now, wall),
            Some(wall + 120)
        );
        for (provider, code) in [
            ("google-serpapi", "WEB_SEARCH_KEY_REJECTED"),
            ("google-serpapi", "WEB_SEARCH_PROVIDER"),
            ("google-public", "WEB_GOOGLE_UNREADABLE"),
            ("google-public", "WEB_TIMEOUT"),
            ("google-public", "WEB_SEARCH_QUOTA"),
            ("google-serpapi", "WEB_GOOGLE_CHALLENGE"),
        ] {
            let fresh = SearchCooldown::default();
            assert_eq!(
                fresh.start(provider, code, &limits, now, wall),
                None,
                "{provider} {code}"
            );
            assert!(fresh.holding(provider, now).is_none(), "{provider} {code}");
        }
    }

    #[test]
    fn quota_cooldown_zero_waits_for_the_next_clock_hour() {
        let hour = 500_001 * 3600;
        for (now, seconds) in [(hour, 3600), (hour + 1, 3599), (hour + 3599, 1), (hour + 1800, 1800)] {
            assert_eq!(
                cooldown_seconds("google-serpapi", "WEB_SEARCH_QUOTA", now, 600, 0),
                Some(seconds),
                "{now}"
            );
            assert_eq!((now + seconds) % 3600, 0, "ends on the hour");
        }
        assert_eq!(
            cooldown_seconds("google-serpapi", "WEB_SEARCH_KEY_REJECTED", hour, 600, 0),
            None
        );
    }

    #[test]
    fn public_listing_parser_obeys_complexity_and_cancellation() {
        let body = "<div/>".repeat(40_000);
        assert_eq!(public_results(&body, 5).unwrap_err().code, "WEB_HTML_COMPLEXITY");
        let calls = std::cell::Cell::new(0);
        let err = super::public_results(&body, 5, 512, &|| {
            calls.set(calls.get() + 1);
            if calls.get() == 3 {
                Err(error("WEB_CANCELLED", "stopped"))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert_eq!(err.code, "WEB_CANCELLED");
        assert_eq!(calls.get(), 3);
    }

    #[tokio::test]
    async fn keyed_transport_bounds_results_and_never_echoes_provider_errors_or_credentials() {
        use axum::{extract::Query, routing::get, Json, Router};
        use std::collections::HashMap;
        let router = Router::new().route("/search", get(|Query(q): Query<HashMap<String,String>>| async move {
            assert_eq!(q.get("api_key").map(String::as_str),Some("fixture-secret-key"));
            assert_eq!(q.get("engine").map(String::as_str),Some("google"));
            let query=q.get("q").unwrap();
            if query=="quota" { return (axum::http::StatusCode::TOO_MANY_REQUESTS,Json(json!({"error":"fixture-secret-key"}))); }
            let related = if query=="reflect-related" {"fixture-secret-key"} else {"veeam backup"};
            (axum::http::StatusCode::OK,Json(json!({"organic_results":[{"title":if query=="reflect" {"fixture-secret-key"} else {"Actual API result"},"link":"https://veeam.com/kb1","snippet":"API snippet"}],
                "related_searches":[{"query":related,"link":"https://www.google.com/search?q=x"}]})))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let home = crate::common::home::Home::at(dir.path().to_path_buf());
        home.ensure_layout().unwrap();
        // A fresh home seeds the Google search rule. This test asserts that a keyed
        // listing grants nothing and that a keyless search refuses without reaching
        // google.com, so it starts from the explicit empty allowlist.
        crate::common::atomic::write_json_atomic(
            &home.tools_dir().join("web_allowlist.json"),
            &json!({"version": 1, "rules": []}),
        )
        .unwrap();
        let cfg = crate::common::config::AppConfig::from_str("{}", std::path::Path::new("config.yaml")).unwrap();
        let mut web = WebTool::new(&dir.path().join("tools"), &cfg).unwrap();
        web.search_key_from_file = true;
        web.plaintext_key_file = true;
        web.test_resolve = Some(("provider.example".into(), address));
        let endpoint = url::Url::parse("http://provider.example/search").unwrap();
        let audit = crate::common::audit::Audit::new(dir.path().join("audit.jsonl"), &cfg);
        let path = dir.path().join(".env");
        let save = super::super::env_keys::write_keys(
            &path,
            &std::collections::BTreeMap::from([("SERPAPI_API_KEY".into(), "fixture-secret-key".into())]),
        )
        .unwrap();
        assert_eq!(save["restart_required"], false);
        let status = super::super::env_keys::read_status(&path, &BTreeSet::from(["SERPAPI_API_KEY".into()])).unwrap();
        let row = status.iter().find(|row| row["name"] == "SERPAPI_API_KEY").unwrap();
        assert_eq!(row["active_configured"], true);
        assert_eq!(row["pending_restart"], false);
        let started = tokio::time::Instant::now();
        let result = web
            .google_search_at("veeam", 5, true, &audit, endpoint.clone())
            .await
            .unwrap();
        assert_eq!(result["provider"], "google-serpapi");
        // Related queries are text only: no `link` is copied, so none can grant a read.
        assert_eq!(result["related_queries"], json!(["veeam backup"]), "{result}");
        assert!(!result.to_string().contains("search?q=x"), "{result}");
        web.google_search_at("veeam backup", 5, true, &audit, endpoint.clone())
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(PUBLIC_SEARCH_PACE_FLOOR_MS),
            "SerpAPI searches are never paced"
        );
        assert!(web.public_search_sent.lock().unwrap().is_none());
        assert_eq!(result["results"][0]["title"], "Actual API result");
        assert_eq!(
            web.require_enabled(true).unwrap_err().code,
            "WEB_ALLOWLIST_EMPTY",
            "search must not grant page permissions"
        );
        assert_eq!(
            web.google_search_at("veeam", 5, false, &audit, endpoint.clone())
                .await
                .unwrap_err()
                .code,
            "WEB_DISABLED"
        );
        super::super::env_keys::update_keys(&path, &Default::default(), &["SERPAPI_API_KEY".into()]).unwrap();
        assert!(web.search_key().unwrap().is_empty());
        assert_eq!(
            web.google_search_at("veeam", 5, true, &audit, endpoint.clone())
                .await
                .unwrap_err()
                .code,
            "WEB_ALLOWLIST_EMPTY"
        );
        // `api_search` sends only the key that is saved now.
        super::super::env_keys::write_keys(
            &path,
            &std::collections::BTreeMap::from([("SERPAPI_API_KEY".into(), "fixture-secret-key".into())]),
        )
        .unwrap();
        let (rows, _) = web
            .api_search(endpoint.clone(), "veeam", 5, "fixture-secret-key", &Default::default())
            .await
            .unwrap();
        assert_eq!(rows[0].title, "Actual API result");
        let serialized = serde_json::to_string(&rows).unwrap();
        assert!(
            !serialized.contains("fixture-secret-key"),
            "HTTP-shaped listing JSON must not echo the provider key: {serialized}"
        );
        let audit = crate::common::audit::Audit::new(dir.path().join("audit.jsonl"), &cfg);
        crate::common::tool_broker::assert_allowed(
            "web_search",
            &["veeam".into()],
            &std::collections::BTreeSet::from(["web_search".to_string()]),
            &audit,
        )
        .unwrap();
        let audit_text = std::fs::read_to_string(dir.path().join("audit.jsonl")).unwrap();
        assert!(audit_text.contains("tool_broker_decision"), "{audit_text}");
        assert!(audit_text.contains("argv_digest"), "{audit_text}");
        assert!(!audit_text.contains("fixture-secret-key"), "{audit_text}");
        assert!(!audit_text.contains("api_key"), "{audit_text}");
        // A key reflected in a listing-wide field is refused like one in a row.
        for (query, code) in [
            ("quota", "WEB_SEARCH_QUOTA"),
            ("reflect", "WEB_SEARCH_RESPONSE"),
            ("reflect-related", "WEB_SEARCH_RESPONSE"),
        ] {
            let failure = web
                .api_search(endpoint.clone(), query, 5, "fixture-secret-key", &Default::default())
                .await
                .unwrap_err();
            assert_eq!(failure.code, code);
            assert!(!failure.to_string().contains("fixture-secret-key"));
            let http_shaped = json!({"detail":{"code":failure.code,"message":failure.message}});
            assert!(
                !http_shaped.to_string().contains("fixture-secret-key"),
                "HTTP error envelope echoed the provider key: {http_shaped}"
            );
        }
        server.abort();
    }

    /// Public Google rows carry the text Google shows under each link, found by
    /// structure, not class names, for both the basic and the scripted layout;
    /// a leading date becomes `source_date`, and a bare link has no snippet.
    #[test]
    fn public_rows_carry_their_snippet_and_leading_date() {
        let basic = r#"<div class="Gx5Zad"><div class="egMi0"><a href="/url?q=https%3A%2F%2Fdocs.example.org%2Fretry&amp;sa=U"><h3><div>Retry guide</div></h3><div>docs.example.org &#8250; retry</div></a></div><div class="kCrYT"><div><span>Mar 5, 2024</span><span> &#183; </span>The client retries three times<script>tracker()</script> before failing.</div></div></div>
<div class="Gx5Zad"><div><a href="/url?q=https%3A%2F%2Fother.example.net%2Fa"><h3>Other</h3></a></div><div>3 days ago — Backoff doubles each retry.</div></div>"#;
        let rows = public_results(basic, 5).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].url, "https://docs.example.org/retry");
        assert_eq!(rows[0].snippet, "The client retries three times before failing.");
        assert_eq!(rows[0].source_date.as_deref(), Some("Mar 5, 2024"));
        assert!(!rows[0].snippet.contains("Retry guide") && !rows[0].snippet.contains("tracker"));
        assert_eq!(rows[1].snippet, "Backoff doubles each retry.");
        assert_eq!(rows[1].source_date.as_deref(), Some("3 days ago"));
        let modern = r#"<div id="rso"><div class="g"><a href="https://a.example.com/x"><h3>A</h3><cite>a.example.com</cite></a><div><span>About widgets — not a date.</span></div></div><div class="g"><a href="https://b.example.com/y"><h3>B</h3></a></div></div>"#;
        let rows = public_results(modern, 5).unwrap();
        assert_eq!(rows[0].snippet, "About widgets — not a date.");
        assert_eq!(rows[0].source_date, None);
        assert_eq!(rows[1].snippet, "", "a link with no text beside it has no snippet");
        // A second result proves the first one's block; the cut is what this tests.
        let long = format!(
            r#"<div><a href="https://c.example.com/"><h3>C</h3></a><p>{}</p></div><div><a href="https://d.example.com/"><h3>D</h3></a></div>"#,
            "word ".repeat(400)
        );
        let cut = public_results(&long, 5).unwrap()[0].snippet.chars().count();
        assert!(
            (PUBLIC_SNIPPET_CHARS - 5..=PUBLIC_SNIPPET_CHARS).contains(&cut),
            "{cut}"
        );
    }

    /// A snippet and date belong to a result only when its block is bounded by
    /// a neighbouring result; a page module next to it is never attributed.
    /// Plain `div`s throughout, so nothing passes by tag name.
    #[test]
    fn public_snippets_stay_inside_their_own_result() {
        let snippet_of = |html: &str| -> Vec<(String, String, usize, Option<String>, String)> {
            public_results(html, 10)
                .unwrap()
                .into_iter()
                .map(|r| (r.title, r.url, r.rank, r.source_date, r.snippet))
                .collect()
        };
        let card = r#"<div><a href="https://garden.example.org/"><h3>Botanical garden</h3></a><div>Guided tours on Sundays.</div></div>"#;
        let garden = |date: Option<&str>, snippet: &str| {
            (
                "Botanical garden".to_string(),
                "https://garden.example.org/".to_string(),
                1,
                date.map(String::from),
                snippet.to_string(),
            )
        };
        // This issue's case: one card beside a module that leads with a date.
        let lone_after_module =
            format!(r#"<div id="main"><div><span>Mar 5, 2024</span> — Library opening hours</div>{card}</div>"#);
        assert_eq!(snippet_of(&lone_after_module), [garden(None, "")]);
        let lone_before_module = format!(r#"<div id="main">{card}<div>Jan 1, 2020 — People also ask</div></div>"#);
        assert_eq!(snippet_of(&lone_before_module), [garden(None, "")]);

        // Several cards and modules as siblings in one container: each row keeps
        // its own text and date, and no module's.
        let shared = format!(
            r#"<div id="main"><div>Mar 5, 2024 — Library opening hours</div>{card}<div>Jan 1, 2020 — People also ask</div><div><a href="https://zoo.example.org/"><h3>City zoo</h3></a><div>3 days ago · Open daily</div></div></div>"#
        );
        let rows = snippet_of(&shared);
        assert_eq!(rows[0], garden(None, "Guided tours on Sundays."));
        assert_eq!(
            rows[1],
            (
                "City zoo".to_string(),
                "https://zoo.example.org/".to_string(),
                2,
                Some("3 days ago".to_string()),
                "Open daily".to_string()
            )
        );

        // A module placed before the card inside a slot a neighbour proves.
        let leading_in_slot = format!(
            r#"<div id="main"><div><div>Mar 5, 2024 — Library opening hours</div>{card}</div><div><a href="https://zoo.example.org/"><h3>City zoo</h3></a></div></div>"#
        );
        assert_eq!(
            snippet_of(&leading_in_slot)[0],
            garden(None, "Guided tours on Sundays.")
        );

        // Known limit: a module after the snippet in a proven slot adds to its
        // tail, but cannot set the date.
        let trailing_in_slot = format!(
            r#"<div id="main"><div>{card}<div>Jan 1, 2020 — People also ask</div></div><div><a href="https://zoo.example.org/"><h3>City zoo</h3></a></div></div>"#
        );
        assert_eq!(
            snippet_of(&trailing_in_slot)[0],
            garden(None, "Guided tours on Sundays. Jan 1, 2020 — People also ask")
        );

        // Nested deeper than the walk looks, the card's neighbour is never seen.
        let deep = format!(
            r#"<div id="main">{}{card}{}<div><a href="https://zoo.example.org/"><h3>City zoo</h3></a><div>Open daily</div></div></div>"#,
            "<div>".repeat(RESULT_BLOCK_DEPTH),
            "</div>".repeat(RESULT_BLOCK_DEPTH)
        );
        let rows = snippet_of(&deep);
        assert_eq!(rows[0], garden(None, ""));
        assert_eq!(rows[1].4, "Open daily");
    }

    #[test]
    fn only_a_leading_date_with_its_separator_moves_to_the_date() {
        for (text, date, rest) in [
            ("Mar 5, 2024 — Body", Some("Mar 5, 2024"), "Body"),
            ("5 Mar 2024 · Body", Some("5 Mar 2024"), "Body"),
            ("Sept. 12, 2025 - Body", Some("Sept. 12, 2025"), "Body"),
            ("1 hour ago — Body", Some("1 hour ago"), "Body"),
            ("12 days ago · Body", Some("12 days ago"), "Body"),
            ("Version 2024 — Body", None, "Version 2024 — Body"),
            ("Mar 5, 2024 Body", None, "Mar 5, 2024 Body"),
            (
                "A long heading that is no date at all · Body",
                None,
                "A long heading that is no date at all · Body",
            ),
        ] {
            assert_eq!(split_leading_date(text), (date.map(String::from), rest), "{text}");
        }
    }

    /// SerpAPI's listing-wide facts reach the model as bounded text that grants
    /// nothing; provider-written answers never do.
    #[test]
    fn serpapi_listings_keep_the_rewrite_related_queries_and_missing_terms_but_no_answers() {
        let body = json!({
            "search_information":{"showing_results_for":"veeam backup","spelling_fix":"veeam backup"},
            "answer_box":{"answer":"PROVIDER ANSWER"},
            "knowledge_graph":{"description":"PROVIDER GRAPH"},
            "ai_overview":{"text_blocks":[{"snippet":"PROVIDER OVERVIEW"}]},
            "related_searches":[{"query":"Veeam bakup"},{"query":"veeam backup pricing","link":"https://www.google.com/search?q=p"},
                {"query":"veeam backup pricing"},{"query":""},{"query":"a"},{"query":"b"},{"query":"c"},{"query":"d"},{"query":"e"}],
            "organic_results":[{"title":"Guide","link":"https://docs.example.com/path","snippet":"s",
                "missing":["bakup", "", 7]}]});
        let (rows, extras) = api_listing("veeam bakup", body.to_string().as_bytes(), 5).unwrap();
        assert_eq!(rows[0].missing_terms, ["bakup"]);
        assert_eq!(extras["showing_results_for"], "veeam backup");
        assert!(
            extras.get("spelling_suggestion").is_none(),
            "the same text is not repeated"
        );
        assert_eq!(
            extras["related_queries"],
            json!(["veeam backup pricing", "a", "b", "c", "d"]),
            "the query itself, duplicates and blanks are dropped; five at most"
        );
        let rendered = serde_json::to_string(&(&rows, &extras)).unwrap();
        for absent in ["PROVIDER", "search?q=p"] {
            assert!(!rendered.contains(absent), "{absent}: {rendered}");
        }
        let suggested = json!({"search_information":{"spelling_fix":"veeam backup"},"organic_results":[]});
        let (_, extras) = api_listing("veeam bakup", suggested.to_string().as_bytes(), 5).unwrap();
        assert_eq!(extras["spelling_suggestion"], "veeam backup");
        assert!(extras.get("related_queries").is_none());
    }

    #[test]
    fn listings_preserve_order_and_refuse_challenges_or_private_links() {
        let rows = api_results(br#"{"organic_results":[{"title":"First","link":"https://veeam.com/kb1","snippet":"Evidence"},{"title":"Private","link":"http://127.0.0.1/"},{"title":"Second","link":"https://nvd.nist.gov/vuln"}]}"#, 5).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].rank, 2);
        assert_eq!(rows[0].snippet, "Evidence");
        let rows = public_results(
            "<a href='/url?q=https%3A%2F%2Fveeam.com%2Fkb1'><h3>First result</h3></a>",
            5,
        )
        .unwrap();
        assert_eq!(rows[0].url, "https://veeam.com/kb1");
        assert_eq!(
            public_results("<a href='/httpservice/retry/enablejs'>Enable JavaScript</a>", 5)
                .unwrap_err()
                .code,
            "WEB_GOOGLE_CHALLENGE"
        );
        assert!(public_results("<html>unrecognized</html>", 5).is_err());
        // A real listing about the challenge itself is a listing, not a challenge.
        let about = public_results(
            "<a href='/url?q=https%3A%2F%2Fexample.org%2Ffix'><h3>Fix the unusual traffic g-recaptcha page</h3></a>",
            5,
        )
        .unwrap();
        assert_eq!(about[0].url, "https://example.org/fix");
        // The same words with no result links are still a challenge.
        assert_eq!(
            public_results("<html>Our systems have detected unusual traffic</html>", 5)
                .unwrap_err()
                .code,
            "WEB_GOOGLE_CHALLENGE"
        );
        assert_eq!(
            public_results("<html>Your search did not match any documents</html>", 5)
                .unwrap()
                .len(),
            0
        );
        assert!(!api_results(br#"{"error":"secret echoed by upstream"}"#, 5)
            .unwrap_err()
            .to_string()
            .contains("secret"));
        // A zero-result answer is empty; a failed search with the same state
        // (status "Error") and an error beside listed rows stay errors.
        let empty = r#"{"search_metadata":{"status":"Success"},"search_information":{"organic_results_state":"Fully empty"},"error":"Google hasn't returned any results for this query."}"#;
        assert_eq!(api_results(empty.as_bytes(), 5).unwrap().len(), 0);
        for failed in [
            empty.replace("Success", "Error"),
            r#"{"search_information":{"organic_results_state":"Fully empty"},"organic_results":[],"error":"x"}"#
                .to_string(),
            r#"{"error":"We couldn't get valid results for this search."}"#.to_string(),
        ] {
            assert_eq!(
                api_results(failed.as_bytes(), 5).unwrap_err().code,
                "WEB_SEARCH_PROVIDER",
                "{failed}"
            );
        }
    }
}
