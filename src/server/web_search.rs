//! Permission-checked content reads. Every network/evidence path reloads URL policy.
use std::cell::Cell;
use std::collections::BTreeSet;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use html5ever::tendril::TendrilSink;
use html5ever::tree_builder::{Tracer, TreeSink};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use super::web_policy::{
    canonical_url, error, is_public_ip, Mode, Policy, Rule, DEFAULT_MAX_RULES, MAX_BATCH_URLS, MAX_RULES_CEILING,
};
use crate::common::audit::Audit;
use crate::common::config::AppConfig;
use crate::common::errors::{HarnessError, Result};
use crate::common::tool_broker::assert_allowed;

/// Default `web.pdf_response_bytes` (operator decision, 2026-11-14: arXiv papers
/// are usually 0.5–5 MB; HTML keeps `web.response_bytes`).
pub const PDF_RESPONSE_BYTES: usize = 8_388_608;
/// Largest `web.cache_pages`: the most documents the derived cache can hold
/// under any configuration, and so the bound on listing it.
pub(super) const MAX_CACHE_PAGES: usize = 256;
const MAX_CONTEXT: usize = 4000;

/// Smallest `web.evidence_tokens`, and (calibrated) the least room web chat keeps
/// for each tool result it may still receive.
pub const MIN_EVIDENCE_TOKENS: u64 = 256;
pub const MAX_EVIDENCE_TOKENS: u64 = 6000;
pub const MAX_MODEL_TOKENS: u64 = 2048;
/// Ceiling for `web.research_seconds` (discovery and planning) and
/// `web.synthesis_seconds` (the answer call): one hour each, the longest
/// deadline the harness gives one local-model call (`MAX_TIMEOUT_SEC`). A slow
/// CPU model then gets its whole measured answer deadline instead of half.
pub const MAX_RESEARCH_SECONDS: u64 = super::model_limits::MAX_TIMEOUT_SEC;
pub const MAX_SYNTHESIS_SECONDS: u64 = super::model_limits::MAX_TIMEOUT_SEC;

/// How long the CLI may wait on synchronous `/api/web/research`. Auto-tune may
/// raise either deadline to its ceiling, so that path waits for both. Otherwise
/// the wait is the configured pair, each clamped to its ceiling. Ten extra
/// seconds let the server's typed timeout finish first. The console does not
/// use this: it starts a job and polls, so a tab close does not end the run.
pub(crate) fn research_request_timeout_sec(research_seconds: u64, synthesis_seconds: u64, auto_tune: bool) -> u64 {
    let spanned = if auto_tune {
        MAX_RESEARCH_SECONDS + MAX_SYNTHESIS_SECONDS
    } else {
        research_seconds.clamp(10, MAX_RESEARCH_SECONDS) + synthesis_seconds.clamp(10, MAX_SYNTHESIS_SECONDS)
    };
    spanned + 10
}

/// The caller owns the run's read budget and any per-site pacing. Absent
/// from discovery, research, searches, and every non-page HTTP client.
pub(super) type ReserveHop<'a> = dyn FnMut(&url::Url) -> Result<Option<tokio::time::Instant>> + Send + 'a;

/// A returned time defers the reservation. Recheck the deadline and stamp
/// the actual wake-up time so scheduler delays cannot shorten the next gap.
pub(super) async fn reserve_request(url: &url::Url, reserve: &mut ReserveHop<'_>) -> Result<()> {
    while let Some(ready) = reserve(url)? {
        tokio::time::sleep_until(ready).await;
    }
    Ok(())
}

/// Page reads recheck authority twice but charge only the reservation.
/// Batches instead reserve each destination against their site and time limits.
pub(super) enum RedirectStep {
    Reserve,
    Dispatch,
}

pub(super) enum RedirectBudget<'a> {
    Batch(&'a mut ReserveHop<'a>),
    Page(&'a mut (dyn FnMut(&Policy, RedirectStep) -> Result<()> + Send + 'a)),
}

pub(super) struct RedirectGate<'a> {
    pub audit: &'a Audit,
    pub budget: RedirectBudget<'a>,
    pub followed: bool,
}

/// Apply the same response-header bound to each GET, before using any field.
async fn send_bounded(request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
    let response = request
        .send()
        .await
        .map_err(|_| error("WEB_FETCH_FAILED", "fetch failed"))?;
    if response
        .headers()
        .iter()
        .map(|(k, v)| k.as_str().len() + v.len())
        .sum::<usize>()
        > 16_384
    {
        return Err(error("WEB_HEADERS_TOO_LARGE", "response headers exceed limit"));
    }
    Ok(response)
}

fn redirect_refused() -> HarnessError {
    error("WEB_REDIRECT_REFUSED", "redirect refused")
}

// The public Veeam /kb shortcut takes three HTTPS redirects. Keep a hard
// ceiling even when a sequence of individually permitted URLs never repeats.
const MAX_PAGE_REDIRECTS: usize = 3;

fn next_redirect(
    policy: &Policy,
    from: &url::Url,
    group: Option<&str>,
    headers: &reqwest::header::HeaderMap,
    previous: &[url::Url],
) -> Result<url::Url> {
    if previous.len() >= MAX_PAGE_REDIRECTS {
        return Err(redirect_refused());
    }
    let mut locations = headers.get_all(reqwest::header::LOCATION).iter();
    locations
        .next()
        .and_then(|v| v.to_str().ok())
        .filter(|_| locations.next().is_none())
        .and_then(|location| policy.redirect_target(from, location, group))
        .filter(|to| !previous.contains(to))
        .ok_or_else(redirect_refused)
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Limits {
    pub response_bytes: usize,
    /// Body cap for an `application/pdf` answer (`web.pdf_response_bytes`). A
    /// budgeted run reads a PDF only up to what `web.run_bytes` has left.
    pub pdf_response_bytes: usize,
    pub request_seconds: u64,
    pub html_parser_handles: usize,
    pub concurrency: usize,
    /// Total allowlist rules (`web.max_rules`, restart-only); one grant still names at most 32.
    pub max_rules: usize,
    pub pages: usize,
    pub run_bytes: usize,
    pub run_seconds: u64,
    pub per_site_pages: usize,
    pub pace_ms: u64,
    /// Restart-only pause after a public Google challenge or block (`web.search_cooldown_public_sec`).
    pub search_cooldown_public_sec: u64,
    /// Restart-only pause after a SerpAPI quota refusal; 0 waits for the next clock hour.
    pub search_cooldown_quota_sec: u64,
    pub cache_pages: usize,
    pub cache_bytes: usize,
    pub subqueries: usize,
    pub rounds: usize,
    pub evidence_tokens: u64,
    pub model_tokens: u64,
    pub total_tokens: u64,
    pub research_seconds: u64,
    /// The synthesis call's own deadline, started after discovery and planning.
    pub synthesis_seconds: u64,
    pub stale_seconds: u64,
    pub chat_tool_calls: usize,
    /// Earlier web reads listed in a web turn's prompt (`web_ledger::carry_forward`);
    /// 0 lists none. Reloadable.
    pub carry_forward_sources: usize,
    /// The mode a `/goal` takes when the request names none (`web.goal_web_default`,
    /// restart-only). Ships `all`: search is a read-only listing that grants no URL
    /// permission, so unattended loop turns may search; fetches stay policy-gated.
    pub goal_web_default: super::sessions::GoalWebMode,
    /// `web.run_limits` (#772 D4, restart-only): web tool calls one run may
    /// make. Ships 0 (off) for both, a trial profile rather than a default.
    pub run_limits: super::web_run_budget::RunLimits,
    /// `web.tool_offer` (#772, from #941; restart-only): ships `always`.
    pub tool_offer: super::web_select::ToolOffer,
    /// `web.typed_selection` (#772; literal true, restart-only): ships off.
    pub typed_selection: bool,
    /// Restart-only. Only direct fetches can opt into independent redirect GETs.
    pub follow_permitted_redirects: bool,
}

impl Limits {
    pub fn load(cfg: &AppConfig) -> Result<Self> {
        if cfg.get("web.follow_permitted_redirects").is_some()
            && cfg.bool_opt("web.follow_permitted_redirects").is_none()
        {
            return Err(HarnessError::config(
                "web.follow_permitted_redirects must be a literal YAML boolean",
            ));
        }
        let bound =
            |name: &str, default: u64, min: u64, max: u64| cfg.u64_in(&format!("web.{name}"), default, min..=max);
        Ok(Self {
            response_bytes: bound("response_bytes", 1_048_576, 1024, 1_048_576)? as usize,
            pdf_response_bytes: bound(
                "pdf_response_bytes",
                PDF_RESPONSE_BYTES as u64,
                1024,
                crate::common::pdf_text::MAX_INPUT_BYTES as u64,
            )? as usize,
            request_seconds: bound("request_seconds", 15, 1, 30)?,
            html_parser_handles: bound("html_parser_handles", 4096, 64, 4096)? as usize,
            concurrency: bound("concurrency", 4, 1, 4)? as usize,
            max_rules: bound("max_rules", DEFAULT_MAX_RULES as u64, 1, MAX_RULES_CEILING as u64)? as usize,
            pages: bound("pages", 40, 1, 40)? as usize,
            run_bytes: bound("run_bytes", 8_388_608, 1024, 8_388_608)? as usize,
            run_seconds: bound("run_seconds", 180, 1, 180)?,
            per_site_pages: bound("per_site_pages", 10, 1, 20)? as usize,
            pace_ms: bound("pace_ms", 400, 100, 5000)?,
            search_cooldown_public_sec: bound("search_cooldown_public_sec", 600, 60, 3600)?,
            search_cooldown_quota_sec: bound("search_cooldown_quota_sec", 0, 0, 3600)?,
            cache_pages: bound("cache_pages", 256, 1, MAX_CACHE_PAGES as u64)? as usize,
            cache_bytes: bound("cache_bytes", 16_777_216, 1_048_576, 33_554_432)? as usize,
            subqueries: bound("subqueries", 3, 1, 5)? as usize,
            rounds: bound("rounds", 2, 1, 2)? as usize,
            evidence_tokens: bound("evidence_tokens", 6000, MIN_EVIDENCE_TOKENS, MAX_EVIDENCE_TOKENS)?,
            model_tokens: bound("model_tokens", 2048, 256, MAX_MODEL_TOKENS)?,
            // Held at the model's window cap where it is read (`AppState::model_web_limits`).
            total_tokens: bound("total_tokens", 28_000, 2048, super::compaction::MAX_WEB_TOTAL_TOKENS)?,
            research_seconds: bound("research_seconds", 1200, 10, MAX_RESEARCH_SECONDS)?,
            synthesis_seconds: bound("synthesis_seconds", 1800, 10, MAX_SYNTHESIS_SECONDS)?,
            chat_tool_calls: bound("chat_tool_calls", 30, 1, crate::llm::openai_stream::MAX_TOOL_CALLS)? as usize,
            stale_seconds: bound("stale_seconds", 604800, 60, 31_536_000)?,
            carry_forward_sources: bound("carry_forward_sources", 5, 0, 50)? as usize,
            run_limits: super::web_run_budget::RunLimits {
                searches: cfg.u64_in("web.run_limits.searches", 0, 0..=1000)?,
                reads: cfg.u64_in("web.run_limits.reads", 0, 0..=1000)?,
            },
            tool_offer: match cfg.get("web.tool_offer") {
                None => super::web_select::ToolOffer::Always,
                Some(serde_yaml_ng::Value::String(s)) => s.parse()?,
                Some(_) => return Err(HarnessError::config("web.tool_offer must be always or when_asked")),
            },
            typed_selection: cfg.flag_is_true("web.typed_selection"),
            follow_permitted_redirects: cfg.flag_is_true("web.follow_permitted_redirects"),
            goal_web_default: match cfg.get("web.goal_web_default") {
                None => super::sessions::GoalWebMode::All,
                Some(serde_yaml_ng::Value::String(s)) => s
                    .parse()
                    .map_err(|_| HarnessError::config("web.goal_web_default must be off, fetch or all"))?,
                Some(_) => return Err(HarnessError::config("web.goal_web_default must be off, fetch or all")),
            },
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub url: String,
    pub title: String,
    pub text: String,
    pub links: Vec<String>,
    pub status: u16,
    pub content_type: String,
    pub bytes: usize,
    pub transfer_bytes: usize,
    pub chars: usize,
    pub fetched_at: f64,
    pub content_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_sha256: Option<String>,
    pub extraction_version: u32,
    pub policy_revision: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// `firecrawl` when the key-gated Firecrawl fallback read the page; absent for the
    /// pinned fetch, so saved pages from earlier builds still load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

fn extraction_version(content_type: &str) -> u32 {
    if content_type == crate::common::pdf_text::MIME {
        2
    } else {
        1
    }
}

impl Page {
    pub(super) fn source_sha256(&self) -> Option<&str> {
        self.original_sha256
            .as_deref()
            .filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
    }

    pub fn validate(&self, policy: &Policy, group: Option<&str>) -> Result<()> {
        policy.authorize(&self.url, group)?;
        if self.extraction_version != extraction_version(&self.content_type)
            || self.policy_revision.len() != 64
            || self.content_hash != crate::common::sha256_hex(&self.text)
            || !self.fetched_at.is_finite()
            || self.links.len() > 128
        {
            return Err(error(
                "WEB_EVIDENCE_INVALID",
                "unproven or corrupt saved evidence refused",
            ));
        }
        Ok(())
    }
}

/// A fresh client has exactly one DNS override and no fallback resolver.
struct RefuseDns;
impl reqwest::dns::Resolve for RefuseDns {
    fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async { Err(std::io::Error::other("unvalidated DNS refused").into()) })
    }
}

/// Mozilla roots compiled into the binary. `tls_certs_only` makes reqwest build
/// a webpki verifier and skip `rustls-platform-verifier`, so a pinned fetch
/// does not ask the OS to retrieve revocation or a missing certificate.
/// There is no revocation check and no enterprise root. That is the trade for
/// keeping certificate egress inside this client.
fn bundled_mozilla_roots() -> &'static [reqwest::Certificate] {
    static ROOTS: std::sync::OnceLock<Vec<reqwest::Certificate>> = std::sync::OnceLock::new();
    ROOTS.get_or_init(|| {
        webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .map(|der| {
                reqwest::Certificate::from_der(der.as_ref())
                    .expect("webpki-root-certs DER is a certificate reqwest accepts")
            })
            .collect()
    })
}

/// Callers validate the complete address set against their own egress policy first.
pub(super) fn pinned_client_builder(host: &str, addresses: &[SocketAddr], timeout: Duration) -> reqwest::ClientBuilder {
    // HTTP/1's finite Hyper header-count/buffer caps precede application header checks.
    reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .pool_max_idle_per_host(0)
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(RefuseDns))
        .resolve_to_addrs(host, addresses)
        .timeout(timeout)
        .tls_certs_only(bundled_mozilla_roots().iter().cloned())
}

/// The integration test lives in its own process so `SSL_CERT_FILE` cannot
/// change roots loaded by any other test.
#[cfg(any(test, feature = "test-support"))]
pub fn pinned_client_builder_for_test(
    host: &str,
    addresses: &[SocketAddr],
    timeout: Duration,
) -> reqwest::ClientBuilder {
    pinned_client_builder(host, addresses, timeout)
}

pub fn validate_addresses(addresses: &[SocketAddr]) -> Result<()> {
    if addresses.is_empty() {
        return Err(error("WEB_DNS", "DNS returned no addresses"));
    }
    if addresses.len() > crate::common::dns::MAX_PINNED_ADDRESSES || addresses.iter().any(|a| !is_public_ip(a.ip())) {
        // Refused either way. An answer of only 0.0.0.0 and :: is how a
        // blocking resolver (Pi-hole, NextDNS) answers a name it blocks; the
        // detail lets a search provider hop treat that as unreachable
        // (`web_provider::falls_through`). Any other private answer stays loud.
        if addresses.iter().all(|a| a.ip().is_unspecified()) {
            return Err(error(
                "WEB_SSRF_DENIED",
                "DNS answered only 0.0.0.0 or ::, as a resolver answers a name it blocks",
            )
            .detail("dns_block", true));
        }
        return Err(error("WEB_SSRF_DENIED", "DNS answer includes prohibited addresses"));
    }
    Ok(())
}

/// Properties a node inherits from its ancestors during [`extract`].
#[derive(Clone, Copy)]
struct Inherited<Id> {
    in_title: bool,
    in_head: bool,
    in_pre: bool,
    /// Nearest enclosing block element.
    block: Option<Id>,
}

impl<Id> Default for Inherited<Id> {
    fn default() -> Self {
        Self {
            in_title: false,
            in_head: false,
            in_pre: false,
            block: None,
        }
    }
}

/// Count the actual HTML5 parser state, including active formatting elements.
/// Source-tag counting is unsafe: repair, ignored end tags and self-closing
/// HTML tags can leave more elements open than a lexical depth counter sees.
#[derive(Default)]
struct ParserHandles(Cell<usize>);
impl Tracer for ParserHandles {
    type Handle = <scraper::HtmlTreeSink as TreeSink>::Handle;
    fn trace_handle(&self, _: &Self::Handle) {
        self.0.set(self.0.get() + 1);
    }
}

pub(super) fn parse_html(body: &str, max_handles: usize, checkpoint: &dyn Fn() -> Result<()>) -> Result<scraper::Html> {
    let mut parser = html5ever::parse_document(
        scraper::HtmlTreeSink::new(scraper::Html::new_document()),
        Default::default(),
    );
    let mut remaining = body;
    while !remaining.is_empty() {
        checkpoint()?;
        // A scheduling quantum, not a content truncation. Keep UTF-8 intact.
        // Inspect repaired parser state between small batches, not source tags.
        let mut end = remaining.len().min(1024);
        while !remaining.is_char_boundary(end) {
            end -= 1;
        }
        parser.process(remaining[..end].into());
        let count = ParserHandles::default();
        parser.tokenizer.sink.trace_handles(&count);
        if count.0.get() > max_handles {
            return Err(error("WEB_HTML_COMPLEXITY", "HTML parser state exceeds limit"));
        }
        remaining = &remaining[end..];
    }
    checkpoint()?;
    // EOF repair is bounded by the same parser-state ceiling.
    let html = parser.finish();
    checkpoint()?;
    Ok(html)
}

/// HTML5 parsing decodes entities and repairs malformed markup. Never execute it.
/// The caller supplies its existing deadline/cancellation check; failure never
/// returns a partial extract. CPU-bound callers must run this off async workers.
pub fn extract(
    body: &str,
    content_type: &str,
    base: &url::Url,
    max_handles: usize,
    checkpoint: impl Fn() -> Result<()>,
) -> Result<(String, String, Vec<String>)> {
    checkpoint()?;
    if !content_type.contains("html") {
        return Ok((String::new(), body.to_string(), Vec::new()));
    }
    let html = parse_html(body, max_handles, &checkpoint)?;
    let mut title = String::new();
    let mut text = String::new();
    let mut links = BTreeSet::new();
    let mut previous_block = None;
    let block = |name: &str| {
        matches!(
            name,
            "body"
                | "main"
                | "article"
                | "section"
                | "p"
                | "div"
                | "li"
                | "tr"
                | "td"
                | "pre"
                | "blockquote"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
        )
    };
    // Pre-order walk with each node's inherited properties carried down an
    // explicit stack. Recomputing them from an ancestor walk per node costs
    // O(nodes x depth), and html5ever does not bound nesting depth, so a
    // single hostile page within `response_bytes` could hold a worker for
    // minutes. A hidden element's subtree is never pushed.
    let mut pending = vec![(html.tree.root(), Inherited::default())];
    while let Some((node, inherited)) = pending.pop() {
        checkpoint()?;
        let Inherited {
            in_title,
            in_head,
            in_pre,
            block: current_block,
        } = inherited;
        let mut children = inherited;
        let mut hidden = false;
        if let Some(element) = node.value().as_element() {
            let name = element.name();
            hidden = matches!(
                name,
                "script" | "style" | "noscript" | "template" | "nav" | "header" | "footer" | "form" | "svg"
            ) || element.attr("hidden").is_some()
                || element.attr("aria-hidden") == Some("true");
            children.in_title |= name == "title";
            children.in_head |= name == "head";
            children.in_pre |= name == "pre";
            if block(name) {
                children.block = Some(node.id());
            }
        }
        if !hidden {
            pending.extend(node.children().rev().map(|child| (child, children)));
        }
        if let Some(element) = node.value().as_element() {
            if block(element.name()) {
                previous_block = Some(node.id());
            }
            if matches!(
                element.name(),
                "p" | "div" | "br" | "li" | "tr" | "pre" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            ) {
                text.push('\n');
            }
            if matches!(element.name(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
                text.push_str("# ");
            }
            if element.name() == "a" && links.len() < 128 {
                if let Some(url) = element
                    .attr("href")
                    .and_then(|v| base.join(v).ok())
                    .and_then(|u| canonical_url(u.as_str()).ok())
                {
                    links.insert(url.to_string());
                }
            }
        }
        if let Some(value) = node.value().as_text() {
            if in_title {
                title.push_str(value);
            } else if !in_head {
                if current_block != previous_block {
                    text.push('\n');
                    previous_block = current_block;
                }
                if in_pre {
                    text.push_str(value);
                } else {
                    text.push_str(&value.split_whitespace().collect::<Vec<_>>().join(" "));
                    text.push(' ');
                }
            }
        }
    }
    checkpoint()?;
    Ok((
        title.trim().to_string(),
        text.trim().to_string(),
        links.into_iter().collect(),
    ))
}

#[derive(Debug)]
struct Extraction {
    body: String,
    title: String,
    text: String,
    links: Vec<String>,
    original_sha256: String,
}

/// A `Content-Type` value without its parameters.
fn media_type(declared_type: &str) -> String {
    declared_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

// Dropping this future (timeout, /web cancel or caller abort) also signals
// queued/running blocking work. The worker, never the caller, owns the permit.
async fn extract_in_worker(
    data: Vec<u8>,
    declared_type: String,
    base: url::Url,
    max_handles: usize,
    deadline: tokio::time::Instant,
    permit: OwnedSemaphorePermit,
) -> Result<Extraction> {
    run_web_cpu(deadline, permit, move |checkpoint| {
        checkpoint()?;
        let original_sha256 = crate::common::sha256_bytes_hex(&data);
        let kind = media_type(&declared_type);
        let body = super::web_charset::decode(data, &declared_type, kind.contains("html"));
        let (title, text, links) = extract(&body, &kind, &base, max_handles, checkpoint)?;
        Ok(Extraction {
            body,
            title,
            text,
            links,
            original_sha256,
        })
    })
    .await
}

/// Local text-only PDF extraction (`common::pdf_text`) under the fetch permit
/// and request deadline. Returns the extracted text as both body and text.
async fn pdf_in_worker(
    data: Vec<u8>,
    target: &url::Url,
    deadline: tokio::time::Instant,
    permit: OwnedSemaphorePermit,
) -> Result<Extraction> {
    let title = target
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .filter(|name| !name.is_empty())
        .map(|name| crate::common::clip_chars(name, 120))
        .unwrap_or_else(|| "PDF document".to_string());
    let hard = deadline.into_std();
    run_web_cpu(deadline, permit, move |checkpoint| {
        checkpoint()?;
        let original_sha256 = crate::common::sha256_bytes_hex(&data);
        checkpoint()?;
        let text = crate::common::pdf_text::extract(&data, hard).map_err(|e| {
            error("WEB_NOT_TEXT", "PDF text could not be extracted locally")
                .detail("pdf", true)
                .detail("pdf_code", e.code)
        })?;
        let text = text.to_string();
        Ok(Extraction {
            body: text.clone(),
            title,
            text,
            links: Vec::new(),
            original_sha256,
        })
    })
    .await
}

/// All HTML consumers share cancellation, the request deadline and fetch capacity.
pub(super) async fn run_web_cpu<T: Send + 'static>(
    deadline: tokio::time::Instant,
    permit: OwnedSemaphorePermit,
    work: impl FnOnce(&dyn Fn() -> Result<()>) -> Result<T> + Send + 'static,
) -> Result<T> {
    let cancelled = CancellationToken::new();
    let _cancel_on_drop = cancelled.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work(&|| {
            if cancelled.is_cancelled() {
                return Err(error("WEB_CANCELLED", "extraction cancelled"));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(error("WEB_TIMEOUT", "request deadline exceeded"));
            }
            Ok(())
        })
    })
    .await
    .map_err(|_| error("WEB_FETCH_FAILED", "extraction failed"))?
}

/// The policy file's bytes as last read, and the policy parsed from them.
struct PolicySnapshot {
    bytes: Vec<u8>,
    policy: Policy,
}

impl std::fmt::Debug for PolicySnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PolicySnapshot")
            .field("revision", &self.policy.revision)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct WebTool {
    pub(super) observation: Option<super::web_observe::Turn>,
    pub(super) tools_dir: PathBuf,
    /// Server snapshots share live settings; standalone callers supply their own enablement.
    pub(super) settings: Option<Arc<Mutex<crate::common::home::HarnessSettings>>>,
    /// Test hook: pin a fixture host to an address, skipping the lookup and
    /// `validate_addresses`. Compiled only with `test-support`.
    #[cfg(any(test, feature = "test-support"))]
    pub test_resolve: Option<(String, SocketAddr)>,
    /// Test hook: more exact fixture hosts. Compiled only with `test-support`.
    #[cfg(any(test, feature = "test-support"))]
    pub test_resolve_extra: Vec<(String, SocketAddr)>,
    /// Test hook: synthetic DNS answers that still pass `validate_addresses`.
    /// Unlike `test_resolve`, loopback here is `WEB_SSRF_DENIED`.
    #[cfg(any(test, feature = "test-support"))]
    pub test_dns: Vec<(String, SocketAddr)>,
    // Pause the synthetic DNS answer until the test has updated authority.
    #[cfg(test)]
    pub(super) test_dns_wait: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    #[cfg(test)]
    pub(super) test_policy_read: Option<fn(&WebTool)>,
    pub(super) search_key_from_file: bool,
    /// Whether this process loaded `TAVILY_API_KEY` from the saved store itself.
    pub(super) tavily_key_from_file: bool,
    /// Whether this process loaded `FIRECRAWL_API_KEY` from the saved store itself.
    pub(super) firecrawl_key_from_file: bool,
    /// `web.firecrawl.*`, restart-only: the key-gated fallback reader for exact reads.
    pub(super) firecrawl: super::web_firecrawl::FirecrawlConfig,
    /// Firecrawl reads this clock hour, shared by every snapshot; lost on restart.
    pub(super) firecrawl_spent: Arc<super::web_firecrawl::HourlyCap>,
    /// Firecrawl answers a URL would get again, not paid for twice (#1346).
    pub(super) firecrawl_misses: Arc<super::web_firecrawl::Misses>,
    /// Durable daily provider-unit ceilings for Tavily, SerpAPI and Firecrawl
    /// (`web.search.*_units_per_day`, `web.firecrawl.units_per_day`), restart-only (#772 D10).
    pub(super) units: Arc<super::web_units::Ledger>,
    /// Literal `security.allow_plaintext_key_file`. When false, saved search keys come from the OS store.
    pub(super) plaintext_key_file: bool,
    pub limits: Limits,
    pub(super) permits: Arc<Semaphore>,
    pub(super) mutation: Arc<Mutex<()>>,
    pub(super) search_gate: Arc<Semaphore>,
    /// Opt-in fallback hops after the provider; restart-only.
    pub(super) search_fallback: super::web_provider::Fallback,
    /// SerpAPI fallbacks this clock hour, shared by every snapshot.
    pub(super) search_fallback_burst: Arc<super::web_provider::FallbackBurst>,
    /// When the last public Google search request left, shared by every snapshot.
    pub(super) public_search_sent: Arc<std::sync::Mutex<Option<tokio::time::Instant>>>,
    /// `web.search.provider`; restart-only.
    pub(super) search_provider: super::web_provider::SearchProvider,
    /// Per-provider pause after a refusal, shared by every snapshot; lost on restart.
    pub(super) search_cooldown: Arc<super::web_google::SearchCooldown>,
    /// `web.search.result_reads`; restart-only.
    pub(super) result_reads: super::web_provider::ResultReads,
    /// Exact URLs this snapshot's own search listings returned. `None` on the
    /// shared tool and on every snapshot unless `result_reads` is on and one
    /// chat turn asked for it (`for_search_grants`); `policy` then lays them
    /// over the saved policy, in memory, for that turn's reads alone.
    pub(super) search_grants: Option<Arc<std::sync::Mutex<Arc<std::collections::BTreeSet<String>>>>>,
    /// The policy file's bytes as last read and the policy parsed from them,
    /// shared by every snapshot. The file is still read on every `policy`
    /// call; only bytes that differ are parsed again (`saved_policy`).
    policy_snapshot: Arc<std::sync::Mutex<Option<PolicySnapshot>>>,
    /// A committed rule change can overtake bytes already read by a worker.
    policy_changes: Arc<AtomicUsize>,
    /// Test hook replacing the public Google search URL with a fixture.
    /// Compiled only with `test-support`.
    #[cfg(any(test, feature = "test-support"))]
    pub test_public_search: Option<url::Url>,
    /// Test hook replacing the fixed Tavily endpoint with a fixture.
    /// Compiled only with `test-support`.
    #[cfg(any(test, feature = "test-support"))]
    pub test_tavily_search: Option<url::Url>,
    /// Test hook replacing the fixed Firecrawl endpoint with a fixture.
    /// Compiled only with `test-support`.
    #[cfg(any(test, feature = "test-support"))]
    pub test_firecrawl: Option<url::Url>,
    pub research: Arc<super::web_research::ResearchState>,
    pub chat_turn: Arc<super::web_research::ResearchState>,
    /// Detached `/web research` jobs, shared by every snapshot; lost on restart.
    pub research_jobs: Arc<super::web_research::ResearchJobs>,
}

impl WebTool {
    pub fn new(tools_dir: &Path, cfg: &AppConfig) -> Result<Self> {
        let limits = Limits::load(cfg)?;
        Ok(Self {
            tools_dir: tools_dir.into(),
            observation: None,
            settings: None,
            #[cfg(any(test, feature = "test-support"))]
            test_resolve: None,
            #[cfg(any(test, feature = "test-support"))]
            test_resolve_extra: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            test_dns: Vec::new(),
            #[cfg(test)]
            test_dns_wait: None,
            #[cfg(test)]
            test_policy_read: None,
            permits: Arc::new(Semaphore::new(limits.concurrency)),
            limits,
            search_key_from_file: false,
            tavily_key_from_file: false,
            firecrawl_key_from_file: false,
            firecrawl: super::web_firecrawl::FirecrawlConfig::load(cfg)?,
            firecrawl_spent: Arc::default(),
            firecrawl_misses: Arc::default(),
            units: Arc::new(super::web_units::Ledger::new(
                tools_dir,
                super::web_units::Ceilings::load(cfg)?,
            )),
            plaintext_key_file: cfg.flag_is_true(crate::common::credential_store::PLAINTEXT_KEY_FILE),
            mutation: Arc::new(Mutex::new(())),
            search_gate: Arc::new(Semaphore::new(1)),
            search_fallback: super::web_provider::Fallback::load(cfg)?,
            search_fallback_burst: Arc::default(),
            public_search_sent: Arc::default(),
            search_provider: super::web_provider::SearchProvider::load(cfg)?,
            search_cooldown: Arc::default(),
            result_reads: super::web_provider::ResultReads::load(cfg)?,
            search_grants: None,
            policy_snapshot: Arc::default(),
            policy_changes: Arc::default(),
            #[cfg(any(test, feature = "test-support"))]
            test_public_search: None,
            #[cfg(any(test, feature = "test-support"))]
            test_tavily_search: None,
            #[cfg(any(test, feature = "test-support"))]
            test_firecrawl: None,
            research: Arc::default(),
            chat_turn: Arc::default(),
            research_jobs: Arc::default(),
        })
    }
    fn allow_path(&self) -> PathBuf {
        self.tools_dir.join("web_allowlist.json")
    }
    fn last_path(&self, owner: &str) -> PathBuf {
        self.tools_dir
            .join(format!("web_{}_last.json", crate::common::sha256_hex(owner)))
    }
    fn context_path(&self, owner: &str) -> PathBuf {
        self.tools_dir
            .join(format!("web_{}_context.json", crate::common::sha256_hex(owner)))
    }
    /// The saved policy file and its rule cap, for a caller that re-reads it
    /// per request and parses only changed bytes (the browser host).
    pub fn policy_file(&self) -> (PathBuf, usize) {
        (self.allow_path(), self.limits.max_rules)
    }
    /// The saved policy file, as `Policy::load` reads it. The file's bytes are
    /// read on every call, so an edit, a revocation or a removed file is seen
    /// by the very next check. Parsing them (every rule validated, the
    /// revision hashed) happens only when they differ from the last read: a
    /// streamed web answer asks once per text delta, and its rules rarely
    /// change mid-answer. Bytes that do not parse are an error every time.
    fn saved_policy(&self) -> Result<Policy> {
        let bytes = Policy::read(&self.allow_path(), self.limits.max_rules)?;
        #[cfg(test)]
        if let Some(on_read) = self.test_policy_read {
            on_read(self);
        }
        let mut snapshot = self.policy_snapshot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(seen) = snapshot.as_ref().filter(|seen| seen.bytes == bytes) {
            return Ok(seen.policy.clone());
        }
        *snapshot = None;
        #[cfg(test)]
        POLICY_PARSES.with(|parses| parses.set(parses.get() + 1));
        let policy = Policy::parse(&bytes, self.limits.max_rules)?;
        *snapshot = Some(PolicySnapshot {
            bytes,
            policy: policy.clone(),
        });
        Ok(policy)
    }

    pub fn policy(&self) -> Result<Policy> {
        let mut policy = self.saved_policy()?;
        if let Some(grants) = &self.search_grants {
            policy.granted = grants.lock().unwrap_or_else(|p| p.into_inner()).clone();
        }
        Ok(policy)
    }

    /// Check both the live switch and any in-app policy save that overtook
    /// the read. External edits are picked up on the next file read.
    pub(super) async fn read_live_policy<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let before = self.policy_changes.load(Ordering::SeqCst);
        let policy = self.off_worker(move |web, _| read(web)).await?;
        self.check_enabled()?;
        if self.policy_changes.load(Ordering::SeqCst) != before {
            return Err(error("WEB_POLICY_CHANGED", "URL policy changed during the read"));
        }
        Ok(policy)
    }

    pub(super) async fn policy_off_worker(&self) -> Result<Policy> {
        self.read_live_policy(Self::policy).await
    }

    pub(super) async fn enabled_policy_off_worker(&self, enabled: bool) -> Result<Policy> {
        self.read_live_policy(move |web| web.enabled_policy(enabled)).await
    }

    pub(super) async fn require_enabled_off_worker(&self, enabled: bool) -> Result<Policy> {
        self.read_live_policy(move |web| web.require_enabled(enabled)).await
    }

    /// A snapshot for one chat turn whose reads may also use the exact URLs
    /// its own searches list, starting from `seed` (a loop run's earlier
    /// grants). `None` when `web.search.result_reads.enabled` is literal false.
    pub(super) fn for_search_grants(&self, seed: &[String]) -> Option<Self> {
        self.result_reads.enabled.then(|| {
            let held = seed.iter().take(self.result_reads.max_urls).cloned().collect();
            Self {
                search_grants: Some(Arc::new(std::sync::Mutex::new(Arc::new(held)))),
                ..self.clone()
            }
        })
    }

    /// Whether this snapshot grants reads from its search listings.
    pub(super) fn grants_search_results(&self) -> bool {
        self.search_grants.is_some()
    }

    /// Grant the URLs of one delivered listing, in rank order, up to
    /// `max_urls` held. Returns how many were added. A URL `canonical_url`
    /// refuses (credentials, a private or ambiguous spelling) is skipped.
    pub(super) fn grant_search_results(&self, listing: &Value) -> usize {
        let Some(grants) = &self.search_grants else {
            return 0;
        };
        let mut held = grants.lock().unwrap_or_else(|p| p.into_inner());
        let before = held.len();
        let next = self.planned_grants(listing, &held);
        let added = next.len() - before;
        *held = Arc::new(next);
        added
    }

    /// The held set after granting `listing`'s rows in order, up to `max_urls`:
    /// each listed URL, then its arXiv PDF twin while a slot remains.
    fn planned_grants(
        &self,
        listing: &Value,
        held: &std::collections::BTreeSet<String>,
    ) -> std::collections::BTreeSet<String> {
        let mut next = held.clone();
        for row in listing["results"].as_array().into_iter().flatten() {
            if next.len() >= self.result_reads.max_urls {
                break;
            }
            if let Some(url) = row["url"]
                .as_str()
                .and_then(|raw| super::web_policy::canonical_url(raw).ok())
            {
                let twin = self.arxiv_pdf_twin(&url);
                next.insert(url.to_string());
                if let Some(twin) = twin.filter(|_| next.len() < self.result_reads.max_urls) {
                    next.insert(twin.to_string());
                }
            }
        }
        next
    }

    /// The arXiv PDF a listed abstract page also grants, when
    /// `web.search.result_reads.arxiv_pdf` is on.
    fn arxiv_pdf_twin(&self, listed: &url::Url) -> Option<url::Url> {
        self.result_reads
            .arxiv_pdf
            .then(|| super::web_provider::arxiv_pdf_twin(listed))
            .flatten()
    }

    /// Names, on each listed arXiv abstract row, the PDF that row also grants,
    /// so the model knows the full text is readable. Set before sizing, and only
    /// for a PDF the grant will really hold: once `max_urls` is reached a twin is
    /// not granted, so it is not offered. Sizing only drops later rows, which
    /// frees slots, so a labelled PDF stays granted.
    fn mark_arxiv_pdfs(&self, listing: &mut Value) {
        let Some(grants) = &self.search_grants else {
            return;
        };
        let planned = {
            let held = grants.lock().unwrap_or_else(|p| p.into_inner());
            self.planned_grants(listing, &held)
        };
        for row in listing["results"].as_array_mut().into_iter().flatten() {
            let twin = row["url"]
                .as_str()
                .and_then(|raw| super::web_policy::canonical_url(raw).ok())
                .and_then(|url| self.arxiv_pdf_twin(&url));
            if let Some(twin) = twin.filter(|twin| planned.contains(twin.as_str())) {
                row["full_text_url"] = Value::String(twin.to_string());
            }
        }
    }

    /// Readies a listing for a turn that grants its rows (#1346). Each row the
    /// grant cannot hold once `max_urls` is reached gets
    /// `needs_url_permission: true`, and the arXiv PDFs it will hold are named.
    /// Returns whether any row is held: when none is, the caller keeps the plain
    /// notice instead of saying the turn may read listed URLs, which sent the
    /// model to reads the URL policy refused. Set before sizing, which only
    /// drops later rows, so a row held here stays held.
    pub(super) fn offer_grants(&self, listing: &mut Value) -> bool {
        let Some(grants) = &self.search_grants else {
            return false;
        };
        let planned = {
            let held = grants.lock().unwrap_or_else(|p| p.into_inner());
            self.planned_grants(listing, &held)
        };
        let Some(rows) = listing["results"].as_array_mut() else {
            return true;
        };
        let held = |row: &Value| {
            row["url"]
                .as_str()
                .and_then(|raw| super::web_policy::canonical_url(raw).ok())
                .is_some_and(|url| planned.contains(url.as_str()))
        };
        if !rows.is_empty() && !rows.iter().any(held) {
            return false;
        }
        for row in rows.iter_mut().filter(|row| !held(row)) {
            row["needs_url_permission"] = Value::Bool(true);
        }
        self.mark_arxiv_pdfs(listing);
        true
    }

    /// The URLs this snapshot holds, for a loop run to carry to its next turn.
    pub(super) fn search_grants(&self) -> Vec<String> {
        self.search_grants
            .as_ref()
            .map(|grants| {
                grants
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .iter()
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn read_page(&self, path: &Path, group: Option<&str>) -> Result<Page> {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = opts
            .open(path)
            .map_err(|_| error("WEB_NO_LAST", "no valid saved extract"))?;
        if !file.metadata()?.is_file() {
            return Err(error("WEB_EVIDENCE_INVALID", "saved extract must be a file"));
        }
        let mut bytes = Vec::new();
        // A PDF page holds at most `pdf_text::MAX_OUTPUT_BYTES` of text, whatever its body cap.
        let cap = self
            .limits
            .response_bytes
            .max(crate::common::pdf_text::MAX_OUTPUT_BYTES)
            * 8
            + 65_536;
        file.take(cap as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > cap {
            return Err(error("WEB_EVIDENCE_INVALID", "saved extract exceeds limit"));
        }
        let page: Page = serde_json::from_slice(&bytes)
            .map_err(|_| error("WEB_EVIDENCE_INVALID", "unproven saved extract refused"))?;
        page.validate(&self.policy()?, group)?;
        Ok(page)
    }

    /// A home with no policy file yet has no rules: reads still refuse (as an
    /// empty allowlist) and only a validated admin grant creates the file. An
    /// unreadable or invalid file is still an error and is never reset.
    fn policy_or_empty(&self) -> Result<(Policy, bool)> {
        match std::fs::symlink_metadata(self.allow_path()) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Policy::empty(), true)),
            _ => Ok((self.policy()?, false)),
        }
    }

    /// The provider a search tries first. Only `auto` follows the saved keys:
    /// a Tavily key first, then SerpAPI.
    fn primary_provider(&self) -> Result<super::web_provider::Hop> {
        let auto = self.search_provider == super::web_provider::SearchProvider::Auto;
        Ok(self.search_provider.primary(
            auto && !self.search_key()?.trim().is_empty(),
            auto && !self.tavily_key()?.trim().is_empty(),
        ))
    }

    /// Reads the policy and context files and, under the `auto` provider with
    /// no key in the environment, asks the OS credential store for the saved
    /// keys. That call can block on a locked store, so no caller holds the
    /// policy lock across it, and async callers run it on the blocking pool.
    ///
    /// A saved key that cannot be read leaves `primary` null and says so in
    /// `search_provider`. It never fails the status: every change calls this
    /// after its save, and a saved change must not be answered as refused.
    pub fn status(&self, enabled: bool, owner: &str) -> Result<Value> {
        let (policy, missing) = self.policy_or_empty()?;
        let stored = self.read_page(&self.context_path(owner), None).is_ok();
        let auto = self.search_provider == super::web_provider::SearchProvider::Auto;
        let primary = self.primary_provider();
        Ok(
            json!({"enabled": enabled, "allowlist": policy.rules.iter().map(|r| &r.pattern).collect::<Vec<_>>(),
            "rules": policy.rules, "policy_revision": policy.revision,
            "mode": policy.mode, "blocked": policy.blocked,
            "policy_scope":"shared_home", "context_scope":"account", "limits":self.limits,
            "search_provider": primary.as_ref().map_or_else(|unreadable| unreadable.message.as_str(), |hop| hop.status_label(auto)),
            "search_selection": {"primary": primary.as_ref().ok().map(|hop| hop.name()), "automatic": auto},
            "public_google": self.public_google_status(&policy),
            // Whether a chat turn may read the exact URLs its own search listed.
            "search_result_reads": self.result_reads.enabled,
            "injected": enabled && stored, "context_stored": stored,
            "has_last": self.read_page(&self.last_path(owner), None).is_ok(), "max_allow": self.limits.max_rules,
            "policy_missing": missing}),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn allow(&self, raw: &str, enabled: bool) -> Result<Value> {
        self.allow_rule(raw, "default", &[], enabled)
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn allow_rule(&self, raw: &str, group: &str, seeds: &[String], enabled: bool) -> Result<Value> {
        self.allow_rules(&[raw.into()], group, seeds, enabled)
    }

    /// Validate the entire grant before writing once; a bad tail never grants a prefix.
    pub fn save_allow_rules(&self, patterns: &[String], group: &str, seeds: &[String]) -> Result<()> {
        if patterns.is_empty() || patterns.len() > MAX_BATCH_URLS || seeds.len() > 16 {
            return Err(error("WEB_POLICY_INVALID", "invalid rule or seed count"));
        }
        let mut rules = patterns
            .iter()
            .map(|p| Rule::new(p, group, &[]))
            .collect::<Result<Vec<_>>>()?;
        for seed in seeds {
            let target = super::web_policy::canonical_url(seed)?;
            let mut matched = false;
            for rule in &mut rules {
                if rule.permits(&target) {
                    matched = true;
                    if !rule.seeds.contains(seed) {
                        rule.seeds.push(seed.clone());
                    }
                }
            }
            if !matched {
                return Err(error("WEB_POLICY_INVALID", "seed is outside every requested rule"));
            }
        }
        let guard = self
            .mutation
            .lock()
            .map_err(|_| error("WEB_POLICY_UNAVAILABLE", "policy lock failed"))?;
        // An explicit validated admin grant can initialize a missing policy.
        // Reads still fail closed, and corrupt/unsafe existing files never reset.
        let mut policy = match std::fs::symlink_metadata(self.allow_path()) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Policy::empty(),
            _ => self.policy()?,
        };
        for rule in rules {
            if let Some(existing) = policy.rules.iter_mut().find(|r| r.id == rule.id) {
                *existing = rule;
            } else {
                if policy.rules.len() >= self.limits.max_rules {
                    return Err(error(
                        "WEB_ALLOWLIST_FULL",
                        &format!(
                            "rule cap reached (web.max_rules = {}); /web deny unused rules, or raise it in config.yaml and restart",
                            self.limits.max_rules
                        ),
                    ));
                }
                policy.rules.push(rule);
            }
        }
        self.save_policy(&policy)?;
        drop(guard);
        Ok(())
    }

    /// Validate the entire grant before writing once; a bad tail never grants a prefix.
    #[cfg(any(test, feature = "test-support"))]
    pub fn allow_rules(&self, patterns: &[String], group: &str, seeds: &[String], enabled: bool) -> Result<Value> {
        self.save_allow_rules(patterns, group, seeds)?;
        self.status(enabled, "")
    }

    /// A local policy diagnostic, not a DNS lookup, fetch or permission grant.
    pub fn check_urls(&self, urls: &[String], group: Option<&str>, enabled: bool) -> Result<Value> {
        let policy = self.policy()?;
        let checks: Vec<_> = urls.iter().map(|raw| {
            match policy.authorize(raw,group) {
                Ok(url) => json!({"url":raw,"canonical_url":url.as_str(),"permitted":true,"enabled":enabled,
                    "rule_ids":policy.rules.iter().filter(|r| group.is_none_or(|g| r.group==g) && r.permits(&url)).map(|r| &r.id).collect::<Vec<_>>() }),
                Err(e) => json!({"url":raw,"permitted":false,"code":e.code,"enabled":enabled}),
            }
        }).collect();
        Ok(
            json!({"checks":checks,"policy_scope":"shared_home","policy_revision":policy.revision,
            "notice":"Policy check only. Fetch still checks current permission, public DNS, redirects and resource limits. www and apex hosts are distinct; no host is inferred."}),
        )
    }

    fn save_policy(&self, policy: &Policy) -> Result<()> {
        let bytes = serde_json::to_vec(policy)?;
        let saved = Policy::parse(&bytes, self.limits.max_rules)?;
        crate::common::atomic::write_atomic(&self.allow_path(), &bytes, Some(0o600))?;
        if saved.revision != policy.revision {
            self.policy_changes.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    pub fn save_deny(&self, raw: &str) -> Result<()> {
        let guard = self
            .mutation
            .lock()
            .map_err(|_| error("WEB_POLICY_UNAVAILABLE", "policy lock failed"))?;
        let mut policy = self.policy()?;
        let pattern = Rule::new(raw, "default", &[]).ok().map(|r| r.pattern);
        let before = policy.rules.len();
        policy
            .rules
            .retain(|r| r.id != raw && pattern.as_ref().is_none_or(|p| r.pattern != *p));
        // Removing nothing is not a success: a stale ID or a near-miss pattern
        // (www vs apex, missing /*) would otherwise look revoked.
        if policy.rules.len() == before {
            return Err(error("WEB_RULE_UNKNOWN", "no rule has that ID or pattern"));
        }
        self.save_policy(&policy)?;
        drop(guard);
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn deny(&self, raw: &str, enabled: bool) -> Result<Value> {
        self.save_deny(raw)?;
        self.status(enabled, "")
    }

    pub fn context_text(&self, enabled: bool, owner: &str) -> String {
        if !enabled {
            return String::new();
        }
        self.read_page(&self.context_path(owner), None)
            .map(|p| crate::common::clip_chars(&format!("Source: {}\n\n{}", p.url, p.text), MAX_CONTEXT))
            .unwrap_or_default()
    }

    pub fn forget(&self, enabled: bool, owner: &str) -> Result<Value> {
        self.forget_if(owner, &|| true)?;
        self.status(enabled, owner)
    }

    /// Clear the owner's saved context and last extract. As in `store_last`,
    /// `wanted` is asked under the lock, so a request dropped while this
    /// waited clears nothing.
    pub(super) fn forget_if(&self, owner: &str, wanted: &dyn Fn() -> bool) -> Result<()> {
        let _guard = self
            .mutation
            .lock()
            .map_err(|_| error("WEB_POLICY_UNAVAILABLE", "policy lock failed"))?;
        if !wanted() {
            return Err(error("WEB_CANCELLED", "request cancelled"));
        }
        for path in [self.context_path(owner), self.last_path(owner)] {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(error("WEB_CLEAR_FAILED", "could not clear saved web evidence")),
            }
        }
        Ok(())
    }

    pub fn inject(&self, enabled: bool, owner: &str) -> Result<Value> {
        self.require_enabled(enabled)?;
        let guard = self
            .mutation
            .lock()
            .map_err(|_| error("WEB_POLICY_UNAVAILABLE", "policy lock failed"))?;
        let page = self.read_page(&self.last_path(owner), None)?;
        if page.text.is_empty() {
            return Err(error("WEB_NO_LAST", "last extract is empty"));
        }
        page.validate(&self.policy()?, None)?;
        self.check_enabled()?;
        crate::common::atomic::write_json_atomic_mode(&self.context_path(owner), &serde_json::to_value(&page)?, 0o600)?;
        drop(guard);
        self.status(enabled, owner)
    }

    pub(super) fn check_enabled(&self) -> Result<()> {
        if let Some(settings) = &self.settings {
            let settings = settings
                .lock()
                .map_err(|_| error("WEB_DISABLED", "settings unavailable"))?;
            if !settings.web_enabled {
                return Err(error("WEB_DISABLED", "web access is disabled"));
            }
        }
        Ok(())
    }

    pub fn require_enabled(&self, enabled: bool) -> Result<Policy> {
        let policy = self.enabled_policy(enabled)?;
        if policy.refuses_all() {
            return Err(error("WEB_ALLOWLIST_EMPTY", "empty URL policy refuses all web access"));
        }
        Ok(policy)
    }

    /// The policy while web access is on, before `require_enabled`'s
    /// empty-allowlist refusal: public Google search still reads its blocked
    /// rules to say which refusal applies (#1311).
    pub(super) fn enabled_policy(&self, enabled: bool) -> Result<Policy> {
        self.check_enabled()?;
        if !enabled {
            return Err(error("WEB_DISABLED", "web access is disabled"));
        }
        Ok(self.policy_or_empty()?.0)
    }

    /// The policy for a mutation: a missing file starts empty, an unreadable or
    /// invalid one is still an error and is never reset.
    fn policy_for_change(&self) -> Result<Policy> {
        match std::fs::symlink_metadata(self.allow_path()) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Policy::empty()),
            _ => self.policy(),
        }
    }

    /// Switch between the allowlist and the denylist. Allow and blocked rules
    /// are both kept, so switching back restores the earlier allowlist exactly.
    /// Opening the denylist needs `confirm: true`; returning to the allowlist
    /// only narrows access and needs none.
    pub fn save_mode(&self, mode: Mode, confirm: bool) -> Result<()> {
        if mode == Mode::Denylist && !confirm {
            return Err(error(
                "WEB_MODE_CONFIRM_REQUIRED",
                "switching to the denylist permits every public URL that is not blocked; resend with confirm: true",
            ));
        }
        let guard = self
            .mutation
            .lock()
            .map_err(|_| error("WEB_POLICY_UNAVAILABLE", "policy lock failed"))?;
        let mut policy = self.policy_for_change()?;
        policy.mode = mode;
        self.save_policy(&policy)?;
        drop(guard);
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_mode(&self, mode: Mode, confirm: bool, enabled: bool) -> Result<Value> {
        self.save_mode(mode, confirm)?;
        self.status(enabled, "")
    }

    /// Add blocked rules, validated together before one write. A pattern with
    /// no path (`https://example.org`) blocks the whole site: the host and
    /// every subdomain, each with all paths.
    pub fn save_block_rules(&self, patterns: &[String]) -> Result<()> {
        if patterns.is_empty() || patterns.len() > MAX_BATCH_URLS {
            return Err(error("WEB_POLICY_INVALID", "invalid rule count"));
        }
        let mut rules: Vec<Rule> = Vec::new();
        for raw in patterns {
            for (i, pattern) in site_patterns(raw).iter().enumerate() {
                // The derived subdomain pattern does not exist for an IP host.
                let rule = match Policy::block_rule(pattern) {
                    Ok(rule) => rule,
                    Err(_) if i > 0 => continue,
                    Err(e) => return Err(e),
                };
                if !rules.iter().any(|r| r.id == rule.id) {
                    rules.push(rule);
                }
            }
        }
        let guard = self
            .mutation
            .lock()
            .map_err(|_| error("WEB_POLICY_UNAVAILABLE", "policy lock failed"))?;
        let mut policy = self.policy_for_change()?;
        for rule in rules {
            if policy.blocked.iter().any(|r| r.id == rule.id) {
                continue;
            }
            if policy.blocked.len() >= self.limits.max_rules {
                return Err(error(
                    "WEB_BLOCKLIST_FULL",
                    &format!(
                        "blocked rule cap reached (web.max_rules = {}); /web unblock unused rules, or raise it in config.yaml and restart",
                        self.limits.max_rules
                    ),
                ));
            }
            policy.blocked.push(rule);
        }
        self.save_policy(&policy)?;
        drop(guard);
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn block_rules(&self, patterns: &[String], enabled: bool) -> Result<Value> {
        self.save_block_rules(patterns)?;
        self.status(enabled, "")
    }

    /// Remove one blocked rule by ID or exact pattern. A bare host removes the
    /// pair `block` added for it.
    pub fn save_unblock(&self, raw: &str) -> Result<()> {
        let guard = self
            .mutation
            .lock()
            .map_err(|_| error("WEB_POLICY_UNAVAILABLE", "policy lock failed"))?;
        let mut policy = self.policy()?;
        let patterns: Vec<String> = site_patterns(raw)
            .iter()
            .filter_map(|p| Policy::block_rule(p).ok().map(|r| r.pattern))
            .collect();
        let before = policy.blocked.len();
        policy.blocked.retain(|r| r.id != raw && !patterns.contains(&r.pattern));
        if policy.blocked.len() == before {
            return Err(error("WEB_RULE_UNKNOWN", "no blocked rule has that ID or pattern"));
        }
        self.save_policy(&policy)?;
        drop(guard);
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn unblock(&self, raw: &str, enabled: bool) -> Result<Value> {
        self.save_unblock(raw)?;
        self.status(enabled, "")
    }

    pub(super) fn gate_tool(&self, name: &str, argv: &[String], enabled: bool, audit: &Audit) -> Result<()> {
        let allow = if enabled {
            ["web_fetch".to_string(), "web_search".to_string()]
                .into_iter()
                .collect()
        } else {
            BTreeSet::new()
        };
        assert_allowed(name, argv, &allow, audit)
            .map(|_| ())
            .map_err(|e| HarnessError::new("WEB_TOOL_DENIED", e.message).with_details(e.details))
    }

    /// The address a test pinned for `host`. Release builds have no fixtures,
    /// so every host is resolved and passes `validate_addresses`.
    #[cfg(any(test, feature = "test-support"))]
    fn fixture_address(&self, host: &str) -> Option<SocketAddr> {
        self.test_resolve
            .iter()
            .chain(self.test_resolve_extra.iter())
            .find(|(test_host, _)| test_host == host)
            .map(|(_, addr)| *addr)
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn fixture_address(&self, _host: &str) -> Option<SocketAddr> {
        None
    }

    /// Synthetic DNS that still goes through [`validate_addresses`].
    #[cfg(any(test, feature = "test-support"))]
    fn test_dns_answer(&self, host: &str) -> Option<SocketAddr> {
        self.test_dns
            .iter()
            .find(|(test_host, _)| test_host == host)
            .map(|(_, addr)| *addr)
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn test_dns_answer(&self, _host: &str) -> Option<SocketAddr> {
        None
    }

    /// The fixture replacing the public Google search URL, when a test set one.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn public_search_fixture(&self) -> Option<url::Url> {
        self.test_public_search.clone()
    }

    #[cfg(not(any(test, feature = "test-support")))]
    pub(super) fn public_search_fixture(&self) -> Option<url::Url> {
        None
    }

    pub(super) async fn pinned_client(&self, target: &url::Url) -> Result<reqwest::Client> {
        let host = target.host_str().unwrap().trim_matches(['[', ']']);
        let port = target.port_or_known_default().unwrap();
        let addresses = match self.fixture_address(host) {
            Some(addr) => {
                #[cfg(test)]
                if let Some((started, release)) = &self.test_dns_wait {
                    started.notify_one();
                    release.notified().await;
                }
                vec![addr]
            }
            None => {
                let addresses = match self.test_dns_answer(host) {
                    Some(addr) => vec![addr],
                    None => crate::common::dns::lookup_bounded(host, port)
                        .await
                        .map_err(|_| error("WEB_DNS", "DNS lookup failed"))?,
                };
                validate_addresses(&addresses)?;
                addresses
            }
        };
        pinned_client_builder(host, &addresses, Duration::from_secs(self.limits.request_seconds))
            .user_agent("CGagentHarness-web/1.0")
            .build()
            .map_err(|_| error("WEB_FETCH_FAILED", "HTTP setup failed"))
    }

    /// `pdf_cap` is the body limit if the answer is a PDF; see `pdf_cap`.
    pub(super) async fn get(
        &self,
        raw: &str,
        group: Option<&str>,
        cached: Option<&Page>,
        pdf_cap: usize,
    ) -> Result<Page> {
        self.get_raw_paced(raw, group, cached, None, pdf_cap)
            .await
            .map(|(page, _)| page)
    }

    /// The PDF body limit for one read: `web.pdf_response_bytes`, or less when
    /// a budgeted run has only `left` bytes of `web.run_bytes` remaining.
    pub(super) fn pdf_cap(&self, left: Option<usize>) -> usize {
        left.map_or(self.limits.pdf_response_bytes, |left| {
            left.min(self.limits.pdf_response_bytes)
        })
    }

    /// `pace` (`pace_ms`, the caller's deadline) spaces public Google searches.
    /// It is checked and stamped just before the send, after the permit wait and
    /// DNS, so queueing behind other fetches cannot shorten the gap.
    ///
    /// A failure after more than `web.response_bytes` of a PDF arrived carries
    /// `charged_bytes`, so run accounting never charges less than was transferred.
    pub(super) async fn get_raw_paced(
        &self,
        raw: &str,
        group: Option<&str>,
        cached: Option<&Page>,
        pace: Option<(u64, tokio::time::Instant, &Audit)>,
        pdf_cap: usize,
    ) -> Result<(Page, String)> {
        self.get_raw(raw, group, cached, pace, pdf_cap, None).await
    }

    pub(super) async fn get_raw(
        &self,
        raw: &str,
        group: Option<&str>,
        cached: Option<&Page>,
        pace: Option<(u64, tokio::time::Instant, &Audit)>,
        pdf_cap: usize,
        mut redirect: Option<&mut RedirectGate<'_>>,
    ) -> Result<(Page, String)> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(self.limits.request_seconds);
        let transferred = AtomicUsize::new(0);
        let result = tokio::time::timeout_at(deadline, async {
            self.check_enabled()?;
            // Keep the permit until the worker actually exits, including its
            // bounded cleanup after cancellation or the original request deadline.
            let permit = self
                .permits
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| error("WEB_CANCELLED", "fetch cancelled"))?;
            self.check_enabled()?;
            let policy = self.policy_off_worker().await?;
            let target = policy.authorize_read(raw, group)?;
            let client = self.pinned_client(&target).await?;
            let current = self.policy_off_worker().await?;
            current.authorize_read(target.as_str(), group)?;
            if current.revision != policy.revision {
                return Err(error("WEB_POLICY_CHANGED", "policy changed during request"));
            }
            let mut request = client.get(target.clone());
            if let Some(page) = cached {
                page.validate(&current, group)?;
                if page.url != target.as_str() {
                    return Err(error("WEB_EVIDENCE_INVALID", "validator source mismatch"));
                }
                // A copy saved before `web_charset` lost characters a 304 would keep lost.
                let lossy = page.text.contains(char::REPLACEMENT_CHARACTER);
                if let Some(etag) = page.etag.as_ref().filter(|_| !lossy) {
                    request = request.header(reqwest::header::IF_NONE_MATCH, etag);
                }
                if let Some(modified) = page.last_modified.as_ref().filter(|_| !lossy) {
                    request = request.header(reqwest::header::IF_MODIFIED_SINCE, modified);
                }
            }
            if let Some((pace_ms, search_deadline, audit)) = pace {
                let last = *self.public_search_sent.lock().unwrap_or_else(|p| p.into_inner());
                let waiting = tokio::time::Instant::now();
                if let Some(ready) = super::web_google::public_pace(last, pace_ms, search_deadline)? {
                    tokio::time::sleep_until(ready).await;
                }
                self.check_enabled()?;
                let current = self.policy_off_worker().await?;
                current.authorize_read(target.as_str(), group)?;
                if current.revision != policy.revision {
                    return Err(error("WEB_POLICY_CHANGED", "policy changed before request"));
                }
                let sent = tokio::time::Instant::now();
                *self.public_search_sent.lock().unwrap_or_else(|p| p.into_inner()) = Some(sent);
                // The broker decision is written before this wait; this line's timestamp is the send.
                audit.log(json!({"event":"web_search_sent","provider":"google-public",
                    "waited_ms":(sent - waiting).as_millis() as u64,
                    "gap_ms":last.map(|at| (sent - at).as_millis() as u64)}));
            }
            self.check_enabled()?;
            let mut response = send_bounded(request).await?;
            let mut target = target;
            let mut previous = Vec::new();
            while matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                let gate = redirect
                    .as_deref_mut()
                    .filter(|_| self.limits.follow_permitted_redirects)
                    .ok_or_else(redirect_refused)?;
                let to = next_redirect(&current, &target, group, response.headers(), &previous)?;
                let status = response.status().as_u16();
                drop(response);
                // No response body, validators, or credentials cross this boundary.
                // The original deadline and concurrency permit cover the chain.
                gate.followed = true;
                self.check_enabled()?;
                self.gate_tool("web_fetch", &[to.to_string()], true, gate.audit)?;
                if let RedirectBudget::Batch(reserve) = &mut gate.budget {
                    reserve_request(&to, *reserve).await?;
                }
                let before_dns = self.check_redirect(&policy, &target, &to, group).await?;
                if let RedirectBudget::Page(page) = &mut gate.budget {
                    page(&before_dns, RedirectStep::Reserve)?;
                }
                let client = self.pinned_client(&to).await?;
                let before_send = self.check_redirect(&policy, &target, &to, group).await?;
                if let RedirectBudget::Page(page) = &mut gate.budget {
                    page(&before_send, RedirectStep::Dispatch)?;
                }
                previous.push(target);
                target = to;
                gate.audit
                    .log(json!({"event":"web_redirect_sent","status":status,"hop":previous.len()}));
                response = send_bounded(client.get(target.clone())).await?;
            }
            let cached = if previous.is_empty() { cached } else { None };
            let status = response.status();
            let header = |name| {
                response
                    .headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
            };
            let mut raw_body = String::new();
            let mut page = if status == reqwest::StatusCode::NOT_MODIFIED {
                let mut page = cached
                    .cloned()
                    .ok_or_else(|| error("WEB_FETCH_FAILED", "304 without cached evidence"))?;
                page.transfer_bytes = 0;
                page
            } else {
                if status.is_redirection() {
                    return Err(redirect_refused());
                }
                if !status.is_success() {
                    // `status` tells a server's answer from a connection that never produced one.
                    return Err(error("WEB_FETCH_FAILED", "upstream error").detail("status", status.as_u16()));
                }
                // Encoding and type are refused before size: the opt-in fallback
                // re-reads an oversized text page, never an image or a compressed
                // body that also happens to be large.
                if header(reqwest::header::CONTENT_ENCODING).is_some_and(|v| v != "identity") {
                    return Err(error("WEB_ENCODING_REFUSED", "compressed responses are not enabled"));
                }
                let declared_type = header(reqwest::header::CONTENT_TYPE).unwrap_or_default();
                let content_type = media_type(&declared_type);
                let pdf = content_type == crate::common::pdf_text::MIME;
                if !pdf
                    && !matches!(
                        content_type.as_str(),
                        "text/plain" | "text/html" | "application/xhtml+xml" | "text/markdown"
                    )
                {
                    // Never the header itself. A PDF is read below; only a PDF whose
                    // local extraction fails is marked `pdf` for the opt-in fallback.
                    return Err(error("WEB_NOT_TEXT", "unsupported content type").detail("pdf", false));
                }
                let limit = if pdf { pdf_cap } else { self.limits.response_bytes };
                if response.content_length().is_some_and(|n| n > limit as u64) {
                    return Err(error("WEB_TOO_LARGE", "response exceeds limit").detail("pdf", pdf));
                }
                let etag = header(reqwest::header::ETAG);
                let last_modified = header(reqwest::header::LAST_MODIFIED);
                let mut bytes = Vec::new();
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(|_| error("WEB_FETCH_FAILED", "response read failed"))?
                {
                    transferred.store(bytes.len() + chunk.len(), Ordering::SeqCst);
                    if bytes.len() + chunk.len() > limit {
                        return Err(error("WEB_TOO_LARGE", "response exceeds limit").detail("pdf", pdf));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                let byte_len = bytes.len();
                // A PDF may use `web.pdf_response_bytes` (bounded by what a run has
                // left); a failed local extraction stays `WEB_NOT_TEXT` marked `pdf`
                // for the opt-in fallback. Its link annotations are never collected.
                let Extraction {
                    body,
                    title,
                    text,
                    links,
                    original_sha256,
                } = if pdf {
                    pdf_in_worker(bytes, &target, deadline, permit).await?
                } else {
                    if content_type.contains("html") {
                        if let Some(turn) = &self.observation {
                            turn.offer(
                                if pace.is_some() { "search-html" } else { "fetch-html" },
                                None,
                                Some(&policy.revision),
                                &bytes,
                            );
                        }
                    }
                    extract_in_worker(
                        bytes,
                        declared_type,
                        target.clone(),
                        self.limits.html_parser_handles,
                        deadline,
                        permit,
                    )
                    .await?
                };
                raw_body = body;
                Page {
                    url: target.to_string(),
                    title,
                    content_hash: crate::common::sha256_hex(&text),
                    original_sha256: Some(original_sha256),
                    chars: text.chars().count(),
                    text,
                    links,
                    status: status.as_u16(),
                    extraction_version: extraction_version(&content_type),
                    content_type,
                    bytes: byte_len,
                    transfer_bytes: byte_len,
                    fetched_at: 0.0,
                    policy_revision: policy.revision.clone(),
                    etag,
                    last_modified,
                    via: None,
                }
            };
            self.check_enabled()?;
            let current = self.policy_off_worker().await?;
            current.authorize_read(&page.url, group)?;
            if current.revision != policy.revision {
                return Err(error(
                    "WEB_POLICY_CHANGED",
                    "policy changed during request; result discarded",
                ));
            }
            page.fetched_at = crate::common::now_ts();
            page.policy_revision = current.revision;
            Ok((page, raw_body))
        })
        .await
        .unwrap_or_else(|_| Err(error("WEB_TIMEOUT", "request deadline exceeded")));
        let moved = transferred.load(Ordering::SeqCst);
        result.map_err(|e| {
            if moved > self.limits.response_bytes && e.details.get("charged_bytes").is_none() {
                e.detail("charged_bytes", moved as u64)
            } else {
                e
            }
        })
    }

    async fn check_redirect(
        &self,
        prior: &Policy,
        from: &url::Url,
        to: &url::Url,
        group: Option<&str>,
    ) -> Result<Policy> {
        self.check_enabled()?;
        let policy = self.policy_off_worker().await?;
        if policy.revision != prior.revision {
            return Err(error("WEB_POLICY_CHANGED", "policy changed during request"));
        }
        policy.authorize(from.as_str(), group)?;
        policy.authorize(to.as_str(), group)?;
        self.check_enabled()?;
        Ok(policy)
    }

    /// Run web-store work that blocks (the policy lock, cache scans, fsync'd
    /// writes) on the blocking pool, as `provider_key_off_worker` does for the
    /// credential store: a held lock or a slow disk stalls a blocking-pool
    /// thread, never a runtime worker. `wanted` turns false once this call's
    /// future is dropped, so work that publishes an owner-visible selection
    /// can stop instead of publishing for a request that is gone.
    pub(super) async fn off_worker<T: Send + 'static>(
        &self,
        work: impl FnOnce(&WebTool, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        struct Dropped(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _request = Dropped(dropped.clone());
        let tool = self.clone();
        tokio::task::spawn_blocking(move || work(&tool, &|| !dropped.load(Ordering::SeqCst)))
            .await
            .map_err(|_| error("WEB_CACHE_INVALID", "web store task stopped"))?
    }

    /// Publish `page` as the owner's last extract. Every caller runs this off
    /// its request's task (`off_worker`), so `wanted` is asked under the lock,
    /// just before the write: a request dropped while this waited publishes no
    /// selection.
    pub(super) fn store_last(
        &self,
        page: &Page,
        group: Option<&str>,
        owner: &str,
        wanted: &dyn Fn() -> bool,
    ) -> Result<()> {
        let _guard = self
            .mutation
            .lock()
            .map_err(|_| error("WEB_POLICY_UNAVAILABLE", "policy lock failed"))?;
        if !wanted() {
            return Err(error("WEB_CANCELLED", "request cancelled"));
        }
        self.check_enabled()?;
        page.validate(&self.policy()?, group)?;
        self.check_enabled()?;
        crate::common::atomic::write_json_atomic_mode(&self.last_path(owner), &serde_json::to_value(page)?, 0o600)
    }

    pub async fn fetch(&self, raw: &str, enabled: bool, audit: &Audit, owner: &str) -> Result<Value> {
        Ok(serde_json::to_value(
            self.fetch_page(raw, enabled, audit, owner, |_, _| Ok(())).await?,
        )?)
    }

    pub(super) async fn fetch_page(
        &self,
        raw: &str,
        enabled: bool,
        audit: &Audit,
        owner: &str,
        mut redirect: impl FnMut(&Policy, RedirectStep) -> Result<()> + Send,
    ) -> Result<Page> {
        let policy = self.require_enabled_off_worker(enabled).await?;
        self.gate_tool("web_fetch", &[raw.into()], enabled, audit)?;
        // A content read, like every batch path: the pinned read below also admits
        // an origin's robots.txt, which is discovery's exception and not a grant.
        policy.authorize(raw, None)?;
        let page = self
            .get_or_fallback(raw, None, None, audit, None, Some(RedirectBudget::Page(&mut redirect)))
            .await?;
        let owner = owner.to_string();
        // Both writes take the policy lock and end in an fsync, and the cache
        // write scans its directory: off the async workers.
        let page = self
            .off_worker(move |web, wanted| {
                web.cache_page(&page, None)?;
                web.store_last(&page, None, &owner, wanted)?;
                Ok(page)
            })
            .await?;
        // The writes waited: reload before the page is delivered.
        self.check_enabled()?;
        page.validate(&self.policy_off_worker().await?, None)?;
        Ok(page)
    }
}

/// `https://example.org` (no path) names a whole site for blocking: the host
/// and its subdomains, all paths. Any other pattern is used as written.
fn site_patterns(raw: &str) -> Vec<String> {
    let raw = raw.trim();
    let Some((scheme, rest)) = raw.split_once("://") else {
        return vec![raw.to_string()];
    };
    if rest.contains(['/', '?', '#']) || rest.is_empty() {
        return vec![raw.to_string()];
    }
    match rest.strip_prefix("*.") {
        Some(host) => vec![format!("{scheme}://*.{host}/*")],
        None => vec![format!("{scheme}://{rest}/*"), format!("{scheme}://*.{rest}/*")],
    }
}

// How many times this thread parsed the policy file's bytes.
#[cfg(test)]
thread_local! {
    static POLICY_PARSES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    fn by_grant(turn: &super::WebTool, raw: &str) -> bool {
        let target = super::canonical_url(raw).unwrap();
        turn.policy().unwrap().read_by_search_grant(&target)
    }

    #[test]
    fn permitted_redirects_stop_at_duplicate_locations_loops_and_the_hop_cap() {
        use reqwest::header::{HeaderMap, LOCATION};
        let mut policy = Policy::empty();
        let urls: Vec<_> = (0..5)
            .map(|n| {
                let raw = format!("https://example.org/page/{n}");
                policy.rules.push(Rule::new(&raw, "docs", &[]).unwrap());
                canonical_url(&raw).unwrap()
            })
            .collect();
        let mut headers = HeaderMap::new();
        assert!(next_redirect(&policy, &urls[0], None, &headers, &[]).is_err());
        headers.append(LOCATION, "/page/3".parse().unwrap());
        assert_eq!(
            next_redirect(&policy, &urls[2], None, &headers, &urls[..2]).unwrap(),
            urls[3]
        );
        headers.append(LOCATION, "/page/3".parse().unwrap());
        assert!(next_redirect(&policy, &urls[2], None, &headers, &urls[..2]).is_err());
        headers.insert(LOCATION, "/page/0".parse().unwrap());
        assert!(next_redirect(&policy, &urls[1], None, &headers, &urls[..1]).is_err());
        headers.insert(LOCATION, "/page/4".parse().unwrap());
        let err = next_redirect(&policy, &urls[3], None, &headers, &urls[..3]).unwrap_err();
        assert_eq!(err.code, "WEB_REDIRECT_REFUSED");
    }

    #[test]
    fn permitted_redirects_ship_on_and_a_missing_key_stays_off() {
        let read = |raw: &str| {
            let cfg = AppConfig::from_str(raw, Path::new("config.yaml")).unwrap();
            Limits::load(&cfg).map(|limits| limits.follow_permitted_redirects)
        };
        assert!(!read("{}").unwrap(), "an older home without the key stays off");
        assert!(
            read(AppConfig::embedded_default()).unwrap(),
            "the shipped default is on"
        );
        assert!(!read("web:\n  follow_permitted_redirects: false").unwrap());
        for value in ["null", "'true'", "1", "[]", "{}"] {
            let message = read(&format!("web:\n  follow_permitted_redirects: {value}"))
                .unwrap_err()
                .to_string();
            assert!(message.contains("web.follow_permitted_redirects"));
        }
    }

    /// The parsed policy is reused only while the file's bytes are the same.
    /// A grant, a revocation, an edit in place that keeps the file's length,
    /// bytes that do not parse and a removed file are each seen by the very
    /// next read, on the tool and on a turn's snapshot of it alike.
    #[test]
    fn an_unchanged_policy_file_is_parsed_once_and_every_change_is_seen() {
        use super::{WebTool, POLICY_PARSES};
        let parses = || POLICY_PARSES.with(std::cell::Cell::get);
        let reads = |web: &WebTool, url: &str| web.policy().is_ok_and(|policy| policy.authorize(url, None).is_ok());
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::common::config::AppConfig::from_str("{}", std::path::Path::new("config.yaml")).unwrap();
        let web = WebTool::new(dir.path(), &cfg).unwrap();
        web.allow("https://example.com/*", true).unwrap();
        let turn = web.for_search_grants(&[]).unwrap();

        let before = parses();
        let first = web.require_enabled(true).unwrap();
        for _ in 0..50 {
            assert_eq!(web.require_enabled(true).unwrap().revision, first.revision);
            assert!(reads(&turn, "https://example.com/a"));
            assert!(!by_grant(&turn, "https://example.com/a"));
        }
        assert!(
            parses() - before <= 1,
            "an unchanged file was parsed {} times",
            parses() - before
        );

        // A grant, then its revocation: the next read has each.
        web.allow("https://example.org/*", true).unwrap();
        assert!(reads(&web, "https://example.org/a") && reads(&turn, "https://example.org/a"));
        web.deny("https://example.org/*", true).unwrap();
        assert!(!reads(&web, "https://example.org/a") && !reads(&turn, "https://example.org/a"));
        assert!(reads(&turn, "https://example.com/a"));

        // An edit in place that keeps the length: bytes are compared, not a size or a time.
        let path = web.allow_path();
        let saved = std::fs::read_to_string(&path).unwrap();
        let edited = saved.replace("example.com", "example.net");
        assert!(edited != saved && edited.len() == saved.len());
        std::fs::write(&path, &edited).unwrap();
        assert!(!reads(&turn, "https://example.com/a") && reads(&turn, "https://example.net/a"));

        // Bytes that do not parse refuse on every read; the last good policy is not served.
        std::fs::write(&path, "{\"version\":1,\"rules\":").unwrap();
        for _ in 0..2 {
            assert_eq!(web.policy().unwrap_err().code, "WEB_POLICY_INVALID");
            assert!(turn.require_enabled(true).is_err());
        }
        // The earlier bytes again are that policy again.
        std::fs::write(&path, &saved).unwrap();
        assert!(reads(&turn, "https://example.com/a") && !reads(&turn, "https://example.net/a"));

        // A removed file: reads refuse, as an empty allowlist does.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(web.policy().unwrap_err().code, "WEB_POLICY_UNAVAILABLE");
        assert_eq!(turn.require_enabled(true).unwrap_err().code, "WEB_ALLOWLIST_EMPTY");
    }

    #[test]
    fn a_pathless_block_names_the_site_and_its_subdomains() {
        assert_eq!(
            super::site_patterns("https://example.org"),
            ["https://example.org/*", "https://*.example.org/*"]
        );
        assert_eq!(
            super::site_patterns("https://*.example.org"),
            ["https://*.example.org/*"]
        );
        assert_eq!(
            super::site_patterns("https://example.org/news/*"),
            ["https://example.org/news/*"]
        );
        assert_eq!(super::site_patterns("https://example.org/"), ["https://example.org/"]);
    }

    /// The console polls a detached research job, so it does not hold one fetch
    /// across both deadlines. The CLI client of the synchronous route still
    /// waits for both ceilings plus 10s: 7_210_000 ms at the one-hour maxima.
    #[test]
    fn research_client_wait_covers_both_deadline_ceilings() {
        let sec = super::research_request_timeout_sec(MAX_RESEARCH_SECONDS, MAX_SYNTHESIS_SECONDS, false);
        assert_eq!(sec, MAX_RESEARCH_SECONDS + MAX_SYNTHESIS_SECONDS + 10);
        assert_eq!(sec * 1000, 7_210_000);
        assert_eq!(super::research_request_timeout_sec(1200, 1800, false), 3010);
        assert_eq!(
            super::research_request_timeout_sec(10, 10, true),
            MAX_RESEARCH_SECONDS + MAX_SYNTHESIS_SECONDS + 10
        );
        let console = include_str!("../../assets/static/harness.html");
        assert!(
            console.contains("api('/api/web/research/jobs', 'POST', body)"),
            "the console starts research as a job"
        );
        assert!(
            !console.contains("api('/api/web/research', 'POST'"),
            "the console must not hold a research request for {sec}s"
        );
        let cfg = AppConfig::from_str(
            "web:\n  research_seconds: 3600\n  synthesis_seconds: 3600\n",
            Path::new("t.yaml"),
        )
        .unwrap();
        let limits = Limits::load(&cfg).unwrap();
        assert_eq!((limits.research_seconds, limits.synthesis_seconds), (3600, 3600));
        for key in ["research_seconds", "synthesis_seconds"] {
            let cfg = AppConfig::from_str(&format!("web:\n  {key}: 3601\n"), Path::new("t.yaml")).unwrap();
            let err = Limits::load(&cfg).unwrap_err().to_string();
            assert!(err.contains(&format!("web.{key}")) && !err.contains("3601"), "{err}");
        }
    }
    use super::*;
    use crate::common::atomic::write_json_atomic;
    use axum::{extract::State, routing::get, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    fn extract(body: &str, kind: &str, base: &url::Url) -> (String, String, Vec<String>) {
        super::extract(body, kind, base, 512, || Ok(())).unwrap()
    }

    #[derive(Clone, Default)]
    struct Fixture {
        started: Arc<Notify>,
        release: Arc<Notify>,
        requests: Arc<AtomicUsize>,
    }

    #[tokio::test]
    async fn a_legacy_page_is_read_in_its_declared_encoding_and_a_lossy_copy_is_read_again() {
        let app = Router::new().route(
            "/legacy",
            get(|headers: axum::http::HeaderMap| async move {
                let status = match headers.contains_key("if-none-match") {
                    true => axum::http::StatusCode::NOT_MODIFIED,
                    false => axum::http::StatusCode::OK,
                };
                (
                    status,
                    [("content-type", "text/html; charset=ISO-8859-1"), ("etag", "\"v1\"")],
                    b"<title>Caf\xe9</title><p>50 \xb0C</p>".to_vec(),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only loopback
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::from_str("{}", Path::new("config.yaml")).unwrap();
        write_json_atomic(&dir.path().join("web_allowlist.json"), &json!({"version":1,"rules":[]})).unwrap();
        let mut web = WebTool::new(dir.path(), &cfg).unwrap();
        web.test_resolve = Some(("fixture.invalid".into(), address));
        let url = format!("http://fixture.invalid:{}/legacy", address.port()); // DevSkim: ignore DS137138 because the test fixture serves plain HTTP on loopback
        web.allow(&url, true).unwrap();
        let page = web.get(&url, None, None, 1024).await.unwrap();
        assert_eq!((page.title.as_str(), page.text.as_str()), ("Café", "50 °C"));
        assert_eq!(page.content_type, "text/html");
        // An intact copy is revalidated; one saved with lost characters is not.
        let kept = web.get(&url, None, Some(&page), 1024).await.unwrap();
        assert_eq!((kept.transfer_bytes, kept.text.as_str()), (0, "50 °C"));
        let text = "50 \u{fffd}C".to_string();
        let lossy = Page {
            content_hash: crate::common::sha256_hex(&text),
            text,
            ..page
        };
        let healed = web.get(&url, None, Some(&lossy), 1024).await.unwrap();
        assert_eq!(healed.text, "50 °C");
        assert!(healed.transfer_bytes > 0);
        server.abort();
    }

    #[tokio::test]
    async fn pinned_fetch_refuses_redirects_and_discards_revoked_or_cancelled_work() {
        let fixture = Fixture::default();
        let app = Router::new()
            .route(
                "/docs/child",
                get(|| async { ([("content-type", "text/plain")], "actual child Target after İK") }),
            )
            .route(
                "/redirect",
                get(|| async {
                    (
                        axum::http::StatusCode::FOUND,
                        [("location", "http://127.0.0.1/private")],
                        "untrusted redirect",
                    )
                }),
            )
            .route(
                "/slow",
                get(|State(f): State<Fixture>| async move {
                    f.requests.fetch_add(1, Ordering::SeqCst);
                    f.started.notify_one();
                    f.release.notified().await;
                    ([("content-type", "text/plain")], "REVOKED_MARKER")
                }),
            )
            .with_state(fixture.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::from_str("{}", Path::new("config.yaml")).unwrap();
        write_json_atomic(&dir.path().join("web_allowlist.json"), &json!({"version":1,"rules":[]})).unwrap();
        let mut web = WebTool::new(dir.path(), &cfg).unwrap();
        web.test_resolve = Some(("fixture.invalid".into(), address));
        let web = Arc::new(web);
        let root = format!("http://fixture.invalid:{}/", address.port());
        let all = format!("{root}*");
        let child = format!("{root}docs/child");
        web.allow(&all, true).unwrap();
        let audit = Arc::new(Audit::new(dir.path().join("audit.jsonl"), &cfg));
        let page = web.fetch(&child, true, &audit, "local").await.unwrap();
        assert_eq!(page["url"], child);
        assert!(page["text"].as_str().unwrap().starts_with("actual child"));
        // fixture.invalid cannot resolve via system DNS. Success proves the
        // checked connection override works with the refusing fallback resolver.
        assert_eq!(
            web.fetch(&format!("{root}redirect"), true, &audit, "local")
                .await
                .unwrap_err()
                .code,
            "WEB_REDIRECT_REFUSED"
        );
        web.inject(true, "local").unwrap();
        assert!(web.context_text(true, "local").contains("actual child"));
        assert!(web.context_text(false, "local").is_empty());
        let slow = format!("{root}slow");
        let pending = {
            let web = web.clone();
            let audit = audit.clone();
            let slow = slow.clone();
            tokio::spawn(async move { web.fetch(&slow, true, &audit, "local").await })
        };
        fixture.started.notified().await;
        web.deny(&all, true).unwrap();
        assert!(web.context_text(true, "local").is_empty());
        assert!(!web.status(true, "local").unwrap()["has_last"].as_bool().unwrap());
        fixture.release.notify_one();
        assert_eq!(pending.await.unwrap().unwrap_err().code, "WEB_HOST_DENIED");
        assert!(!std::fs::read_to_string(web.last_path("local"))
            .unwrap()
            .contains("REVOKED_MARKER"));
        web.allow(&all, true).unwrap();
        let pending = {
            let web = web.clone();
            let audit = audit.clone();
            tokio::spawn(async move { web.fetch(&slow, true, &audit, "local").await })
        };
        fixture.started.notified().await;
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        fixture.release.notify_one();
        assert_eq!(web.permits.available_permits(), web.limits.concurrency);
        std::fs::write(web.allow_path(), "{invalid").unwrap();
        assert_eq!(
            web.fetch(&child, true, &audit, "local").await.unwrap_err().code,
            "WEB_POLICY_INVALID"
        );
        assert!(web.context_text(true, "local").is_empty());
        assert_eq!(fixture.requests.load(Ordering::SeqCst), 2);
        server.abort();
    }

    /// #772 D4: `web.run_limits` ships and defaults off, and a value outside
    /// 0–1000 or of the wrong type refuses the configuration, naming the key.
    #[test]
    fn run_limits_default_off_and_refuse_values_outside_their_range() {
        use super::super::web_run_budget::RunLimits;
        for yaml in ["{}", include_str!("../../assets/config.default.yaml")] {
            let cfg = AppConfig::from_str(yaml, Path::new("config.yaml")).unwrap();
            assert_eq!(Limits::load(&cfg).unwrap().run_limits, RunLimits::default());
        }
        for (value, ok) in [
            ("0", true),
            ("1", true),
            ("1000", true),
            ("1001", false),
            ("-1", false),
            ("\"3\"", false),
            ("2.5", false),
        ] {
            for key in ["searches", "reads"] {
                let yaml = format!("web: {{run_limits: {{{key}: {value}}}}}");
                let cfg = AppConfig::from_str(&yaml, Path::new("config.yaml")).unwrap();
                match Limits::load(&cfg) {
                    Ok(limits) => assert!(ok, "{key}: {value} was accepted as {:?}", limits.run_limits),
                    Err(e) => {
                        assert!(!ok, "{key}: {value} was refused");
                        assert!(e.message.contains(&format!("web.run_limits.{key}")), "{}", e.message);
                    }
                }
            }
        }
    }

    #[test]
    fn chat_tool_call_budget_defaults_to_thirty_and_rejects_out_of_range_values() {
        for yaml in ["{}", include_str!("../../assets/config.default.yaml")] {
            let cfg = AppConfig::from_str(yaml, Path::new("config.yaml")).unwrap();
            assert_eq!(Limits::load(&cfg).unwrap().chat_tool_calls, 30);
        }
        for value in ["1", "3", "10", "30", "0", "31", "-1", "1.5", "\"10\"", "null"] {
            let cfg =
                AppConfig::from_str(&format!("web: {{chat_tool_calls: {value}}}"), Path::new("config.yaml")).unwrap();
            let result = Limits::load(&cfg);
            if let Ok(expected @ 1..=30) = value.parse::<usize>() {
                assert_eq!(result.unwrap().chat_tool_calls, expected);
            } else {
                assert!(result.is_err(), "invalid limit accepted: {value}");
            }
        }
    }

    #[test]
    fn goal_web_default_ships_all_and_refuses_unknown_modes() {
        use crate::server::sessions::GoalWebMode;
        for yaml in ["{}", include_str!("../../assets/config.default.yaml")] {
            let cfg = AppConfig::from_str(yaml, Path::new("config.yaml")).unwrap();
            assert_eq!(Limits::load(&cfg).unwrap().goal_web_default, GoalWebMode::All);
        }
        for (value, expected) in [
            ("off", Some(GoalWebMode::Off)),
            ("fetch", Some(GoalWebMode::Fetch)),
            ("all", Some(GoalWebMode::All)),
            ("All", None),
            ("search", None),
            ("true", None),
            ("1", None),
            ("null", None),
        ] {
            let cfg =
                AppConfig::from_str(&format!("web: {{goal_web_default: {value}}}"), Path::new("config.yaml")).unwrap();
            match expected {
                Some(mode) => assert_eq!(Limits::load(&cfg).unwrap().goal_web_default, mode, "{value}"),
                None => assert!(Limits::load(&cfg).is_err(), "invalid mode accepted: {value}"),
            }
        }
    }

    /// The pre-fix extractor, kept verbatim as the oracle for the stack walk:
    /// it recomputes inherited state from a full ancestor walk per node.
    fn extract_by_ancestor_walk(body: &str, base: &url::Url) -> (String, String, Vec<String>) {
        let html = scraper::Html::parse_document(body);
        let mut title = String::new();
        let mut text = String::new();
        let mut links = BTreeSet::new();
        let mut previous_block = None;
        let block = |name: &str| {
            matches!(
                name,
                "body"
                    | "main"
                    | "article"
                    | "section"
                    | "p"
                    | "div"
                    | "li"
                    | "tr"
                    | "td"
                    | "pre"
                    | "blockquote"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
            )
        };
        for node in html.tree.root().descendants() {
            let mut hidden = false;
            let mut in_title = false;
            let mut in_head = false;
            let mut in_pre = false;
            let mut current_block = None;
            for ancestor in node.ancestors() {
                if let Some(element) = ancestor.value().as_element() {
                    let name = element.name();
                    if matches!(
                        name,
                        "script" | "style" | "noscript" | "template" | "nav" | "header" | "footer" | "form" | "svg"
                    ) || element.attr("hidden").is_some()
                        || element.attr("aria-hidden") == Some("true")
                    {
                        hidden = true;
                        break;
                    }
                    in_title |= name == "title";
                    in_head |= name == "head";
                    in_pre |= name == "pre";
                    if current_block.is_none() && block(name) {
                        current_block = Some(ancestor.id());
                    }
                }
            }
            if hidden {
                continue;
            }
            if let Some(element) = node.value().as_element() {
                if block(element.name()) {
                    previous_block = Some(node.id());
                }
                if matches!(
                    element.name(),
                    "p" | "div" | "br" | "li" | "tr" | "pre" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                ) {
                    text.push('\n');
                }
                if matches!(element.name(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
                    text.push_str("# ");
                }
                if element.name() == "a" && links.len() < 128 {
                    if let Some(url) = element
                        .attr("href")
                        .and_then(|v| base.join(v).ok())
                        .and_then(|u| canonical_url(u.as_str()).ok())
                    {
                        links.insert(url.to_string());
                    }
                }
            }
            if let Some(value) = node.value().as_text() {
                if in_title {
                    title.push_str(value);
                } else if !in_head {
                    if current_block != previous_block {
                        text.push('\n');
                        previous_block = current_block;
                    }
                    if in_pre {
                        text.push_str(value);
                    } else {
                        text.push_str(&value.split_whitespace().collect::<Vec<_>>().join(" "));
                        text.push(' ');
                    }
                }
            }
        }
        (
            title.trim().to_string(),
            text.trim().to_string(),
            links.into_iter().collect(),
        )
    }

    #[test]
    fn stack_walk_extraction_matches_the_ancestor_walk() {
        let base = canonical_url("https://example.com/dir/").unwrap();
        let fixtures = [
            "",
            "plain text with no markup",
            "<title>T</title><head><meta name=x><style>s{}</style></head><body>b</body>",
            "<p>one<p>two<div>three<span>four</span><p>five</div>six",
            "<div hidden><p>gone<pre>gone</pre></p></div><p>kept</p>",
            "<div aria-hidden='true'>x</div><div aria-hidden='false'>y</div>",
            "<pre> a\n  b <b>c\n d</b></pre><p>after   pre</p>",
            "<table><tr><td>1</td><td>2<p>3</p></td></tr><tr><td>4</td></tr></table>",
            "<svg><title>svg title</title><text>t</text></svg><template><p>t</p></template>",
            "<nav><a href='/n'>n</a></nav><header>h</header><footer>f</footer><form><p>x</p></form>",
            "<body><title>late title</title><h3>h <a href='x?y=1'>l</a></h3><br>br<li>li</body>",
            "<blockquote>q<section>s<article>a<main>m</main></article></section></blockquote>",
            "<b><i><u>misnested</b></i></u> <p><b>p<div>split</b>tail</div>",
            "<pre><title>in pre</title>x</pre><h1><pre>  h </pre></h1>",
        ];
        for fixture in fixtures {
            assert_eq!(
                extract(fixture, "text/html", &base),
                extract_by_ancestor_walk(fixture, &base),
                "{fixture}"
            );
        }
        // Seeded random markup reaches nestings the fixtures do not name.
        let tags = [
            "p", "div", "pre", "title", "head", "li", "td", "tr", "h2", "a", "b", "span", "script", "nav", "br",
        ];
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = |bound: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % bound
        };
        for _ in 0..300 {
            let mut doc = String::new();
            for _ in 0..next(60) {
                let tag = tags[next(tags.len())];
                match next(5) {
                    0 => doc.push_str(&format!("</{tag}>")),
                    1 => doc.push_str(&format!(" w{}  x\n", next(9))),
                    2 => doc.push_str(&format!("<{tag} hidden>")),
                    3 => doc.push_str(&format!("<{tag} href='/l{}'>", next(4))),
                    _ => doc.push_str(&format!("<{tag}>")),
                }
            }
            assert_eq!(
                extract(&doc, "text/html", &base),
                extract_by_ancestor_walk(&doc, &base),
                "{doc}"
            );
        }
    }

    #[test]
    fn hostile_parser_shapes_are_refused_at_both_response_byte_limits() {
        let base = canonical_url("https://example.com/").unwrap();
        for cap in [262_144, 1_048_576] {
            for unit in [
                "<div>",
                "<span>",
                "<b>",
                "<i>x",
                "<div/>",
                "<div></ignored>",
                "<template>",
            ] {
                let body = unit.repeat(cap / unit.len());
                let started = std::time::Instant::now();
                let err = super::extract(&body, "text/html", &base, 512, || Ok(())).unwrap_err();
                assert_eq!(err.code, "WEB_HTML_COMPLEXITY", "{unit}");
                assert!(started.elapsed() < Duration::from_secs(2), "{unit}");
            }
        }
    }

    #[test]
    fn batched_parser_preserves_unicode_raw_text_and_wide_documents() {
        let base = canonical_url("https://example.com/").unwrap();
        let doc =
            format!(
            "<title>é 🦀 &amp; title</title><style>{}</style><script>{}</script><p data-x='{}'>{}</p><pre>{}</pre>{}",
            "<div>".repeat(1200), "<div>".repeat(1200), "é🦀".repeat(700),
            "é 🦀 &amp; &#x1f980; ".repeat(700), " x\n  y 🦀".repeat(300),
            "<p><a href='/next'>wide sibling</a></p>".repeat(6000),
        );
        assert_eq!(extract(&doc, "text/html", &base), extract_by_ancestor_walk(&doc, &base));
        let links = (0..200).map(|i| format!("<a href='/{i}'>link</a>")).collect::<String>();
        assert_eq!(extract(&links, "text/html", &base).2.len(), 128);
    }

    #[test]
    fn extraction_checkpoints_stop_parsing_and_tree_walk_without_partial_results() {
        let base = canonical_url("https://example.com/").unwrap();
        for (body, stop) in [("<p>normal</p>".repeat(1000), 4), ("<p>normal</p>".into(), 7)] {
            for code in ["WEB_CANCELLED", "WEB_TIMEOUT"] {
                let calls = Cell::new(0);
                let err = super::extract(&body, "text/html", &base, 512, || {
                    calls.set(calls.get() + 1);
                    if calls.get() == stop {
                        Err(error(code, "stopped"))
                    } else {
                        Ok(())
                    }
                })
                .unwrap_err();
                assert_eq!(err.code, code);
                assert_eq!(calls.get(), stop);
            }
        }
    }

    #[test]
    fn parser_limit_is_bounded_and_fail_closed() {
        for value in ["64", "512", "4096", "63", "4097", "-1", "1.5", "\"512\"", "null"] {
            let cfg = AppConfig::from_str(
                &format!("web: {{html_parser_handles: {value}}}"),
                Path::new("config.yaml"),
            )
            .unwrap();
            let parsed = Limits::load(&cfg);
            if let Ok(n @ 64..=4096) = value.parse::<usize>() {
                assert_eq!(parsed.unwrap().html_parser_handles, n);
            } else {
                assert!(parsed.is_err(), "{value}");
            }
        }
        for (yaml, expected) in [("{}", 4096), (include_str!("../../assets/config.default.yaml"), 4096)] {
            assert_eq!(
                Limits::load(&AppConfig::from_str(yaml, Path::new("config.yaml")).unwrap())
                    .unwrap()
                    .html_parser_handles,
                expected
            );
        }
    }

    #[test]
    fn rule_cap_is_bounded_and_defaults_to_the_shipped_256() {
        for value in ["1", "32", "64", "100", "256", "0", "257", "-1", "1.5", "\"32\"", "null"] {
            let cfg = AppConfig::from_str(&format!("web: {{max_rules: {value}}}"), Path::new("config.yaml")).unwrap();
            let parsed = Limits::load(&cfg);
            if let Ok(n @ 1..=256) = value.parse::<usize>() {
                assert_eq!(parsed.unwrap().max_rules, n);
            } else {
                assert!(parsed.is_err(), "{value}");
            }
        }
        assert_eq!(DEFAULT_MAX_RULES, 256);
        for yaml in ["{}", include_str!("../../assets/config.default.yaml")] {
            assert_eq!(
                Limits::load(&AppConfig::from_str(yaml, Path::new("config.yaml")).unwrap())
                    .unwrap()
                    .max_rules,
                DEFAULT_MAX_RULES
            );
        }
    }

    /// `web.search.result_reads`: on when the key is missing or literal `true`,
    /// off at literal `false`, refused at load for anything else. When on the
    /// grants live on one turn's snapshot only. The shared tool, the saved file
    /// and a rule change made through that snapshot never carry them.
    #[test]
    fn search_result_grants_stay_on_one_snapshot_and_out_of_the_saved_policy() {
        let listing = json!({"results":[
            {"url":"https://news.example.net/story?id=1"},
            {"url":"https://user:pw@creds.example.net/"},
            {"url":"http://127.0.0.1/admin"},
            {"url":"https://docs.example.org/guide"},
            {"url":"https://third.example.net/"},
            {"url":"https://fourth.example.net/"}]}); // DevSkim: ignore DS162092 because the loopback URL must be skipped, never fetched.
        let dir = tempfile::tempdir().unwrap();
        let off = AppConfig::from_str(
            "web: {max_rules: 8, search: {result_reads: {enabled: false}}}",
            Path::new("config.yaml"),
        )
        .unwrap();
        let shipped = WebTool::new(dir.path(), &off).unwrap();
        shipped
            .allow_rules(&["https://docs.example.org/*".to_string()], "docs", &[], true)
            .unwrap();
        assert!(shipped.for_search_grants(&[]).is_none(), "off at literal false");
        assert_eq!(shipped.grant_search_results(&listing), 0);
        // A home written before the key existed has no key: it reads as on.
        let absent = AppConfig::from_str("web: {max_rules: 8}", Path::new("config.yaml")).unwrap();
        let older_home = WebTool::new(dir.path(), &absent).unwrap();
        assert!(older_home.for_search_grants(&[]).is_some(), "a missing key is on");
        assert_eq!(older_home.status(true, "").unwrap()["search_result_reads"], true);
        // The shared tool holds no grant in either case.
        assert_eq!(older_home.grant_search_results(&listing), 0);
        for quoted in ["'true'", "'false'", "1"] {
            let cfg = AppConfig::from_str(
                &format!("web: {{search: {{result_reads: {{enabled: {quoted}}}}}}}"),
                Path::new("config.yaml"),
            )
            .unwrap();
            let failure = WebTool::new(dir.path(), &cfg).unwrap_err();
            assert!(
                failure.message.contains("web.search.result_reads.enabled"),
                "{quoted} is refused by key"
            );
        }
        for bad in ["0", "101", "'5'"] {
            let cfg = AppConfig::from_str(
                &format!("web: {{search: {{result_reads: {{max_urls: {bad}}}}}}}"),
                Path::new("config.yaml"),
            )
            .unwrap();
            let failure = WebTool::new(dir.path(), &cfg).unwrap_err();
            assert!(failure.message.contains("web.search.result_reads.max_urls"), "{bad}");
        }
        let on = AppConfig::from_str(
            "web: {max_rules: 8, search: {result_reads: {enabled: true, max_urls: 3}}}",
            Path::new("config.yaml"),
        )
        .unwrap();
        let shared = WebTool::new(dir.path(), &on).unwrap();
        let saved = std::fs::read(shared.allow_path()).unwrap();
        let turn = shared.for_search_grants(&[]).unwrap();
        // Rank order, canonical URLs only, at most max_urls held.
        assert_eq!(turn.grant_search_results(&listing), 3);
        assert_eq!(
            turn.search_grants(),
            [
                "https://docs.example.org/guide",
                "https://news.example.net/story?id=1",
                "https://third.example.net/"
            ]
        );
        assert_eq!(
            turn.grant_search_results(&listing),
            0,
            "the limit is held, not refilled"
        );
        let granted = turn.policy().unwrap();
        assert!(granted.authorize("https://news.example.net/story?id=1", None).is_ok());
        assert!(granted.authorize("https://news.example.net/story?id=2", None).is_err());
        assert!(granted.authorize("https://fourth.example.net/", None).is_err());
        // Marked only when the saved policy alone would refuse the read.
        assert!(by_grant(&turn, "https://news.example.net/story?id=1"));
        assert!(!by_grant(&turn, "https://docs.example.org/guide"));
        assert!(!by_grant(&turn, "https://fourth.example.net/"));
        // A clone of the turn's snapshot (a blocking worker) sees the same grants.
        assert!(turn
            .clone()
            .policy()
            .unwrap()
            .authorize("https://third.example.net/", None)
            .is_ok());
        // The shared tool and another turn's snapshot see none of them.
        assert!(shared
            .policy()
            .unwrap()
            .authorize("https://news.example.net/story?id=1", None)
            .is_err());
        assert!(shared
            .for_search_grants(&[])
            .unwrap()
            .policy()
            .unwrap()
            .authorize("https://news.example.net/story?id=1", None)
            .is_err());
        // A loop run seeds its next turn, within the limit.
        let seeded = shared.for_search_grants(&turn.search_grants()).unwrap();
        assert!(seeded
            .policy()
            .unwrap()
            .authorize("https://third.example.net/", None)
            .is_ok());
        // A blocked rule wins, and saving through the granting snapshot writes no grant.
        turn.block_rules(&["https://news.example.net/*".to_string()], true)
            .unwrap();
        assert_eq!(
            turn.policy()
                .unwrap()
                .authorize("https://news.example.net/story?id=1", None)
                .unwrap_err()
                .code,
            "WEB_BLOCKED"
        );
        assert!(!by_grant(&turn, "https://news.example.net/story?id=1"));
        let written = std::fs::read_to_string(shared.allow_path()).unwrap();
        assert!(
            !written.contains("third.example.net") && !written.contains("granted"),
            "{written}"
        );
        turn.unblock("https://news.example.net/*", true).unwrap();
        assert_eq!(
            std::fs::read(shared.allow_path()).unwrap(),
            saved,
            "the saved policy is unchanged"
        );
    }

    #[test]
    fn the_configured_rule_cap_limits_the_policy_but_not_one_grant() {
        let site = |i: usize| format!("https://site{i}.example/");
        let batch = |range: std::ops::Range<usize>| range.map(site).collect::<Vec<_>>();
        let three = AppConfig::from_str("web: {max_rules: 3}", Path::new("config.yaml")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let web = WebTool::new(dir.path(), &three).unwrap();
        assert_eq!(
            web.allow_rules(&batch(0..3), "docs", &[], true).unwrap()["max_allow"],
            3
        );
        // Re-granting an existing rule replaces it, even at the cap.
        web.allow_rules(&batch(0..1), "docs", &[], true).unwrap();
        let full = web.allow_rules(&batch(3..4), "docs", &[], true).unwrap_err();
        assert_eq!(full.code, "WEB_ALLOWLIST_FULL");
        assert!(full.message.contains("web.max_rules = 3"), "{}", full.message);
        // A raised cap admits more rules in total; one grant still names at most 32.
        let hundred = AppConfig::from_str("web: {max_rules: 100}", Path::new("config.yaml")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let web = WebTool::new(dir.path(), &hundred).unwrap();
        assert_eq!(
            web.allow_rules(&batch(0..33), "docs", &[], true).unwrap_err().code,
            "WEB_POLICY_INVALID"
        );
        web.allow_rules(&batch(0..32), "docs", &[], true).unwrap();
        let status = web.allow_rules(&batch(32..64), "docs", &[], true).unwrap();
        assert_eq!(status["rules"].as_array().unwrap().len(), 64);
        // A lowered cap refuses the whole policy and names the key; it never truncates.
        let refused = WebTool::new(dir.path(), &three).unwrap().policy().unwrap_err();
        assert_eq!(refused.code, "WEB_POLICY_INVALID");
        assert!(refused.message.contains("web.max_rules is 3"), "{}", refused.message);
    }

    #[test]
    fn dropped_or_expired_queued_extraction_releases_the_worker_permit() {
        use std::future::Future;
        use std::task::Poll;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            for cancel in [true, false] {
                let (release, hold) = std::sync::mpsc::channel();
                let (started, ready) = tokio::sync::oneshot::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    hold.recv().unwrap();
                });
                ready.await.unwrap();
                let permits = Arc::new(Semaphore::new(1));
                let mut work = Box::pin(extract_in_worker(
                    b"<div>".repeat(50_000),
                    "text/html".into(),
                    canonical_url("https://example.com/").unwrap(),
                    512,
                    tokio::time::Instant::now(),
                    permits.clone().acquire_owned().await.unwrap(),
                ));
                std::future::poll_fn(|cx| {
                    assert!(work.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                if cancel {
                    drop(work);
                    assert_eq!(permits.available_permits(), 0);
                    release.send(()).unwrap();
                } else {
                    release.send(()).unwrap();
                    let err = work.await.unwrap_err();
                    assert_eq!(err.code, "WEB_TIMEOUT");
                }
                blocker.await.unwrap();
                let permit = tokio::time::timeout(Duration::from_secs(1), permits.acquire())
                    .await
                    .unwrap()
                    .unwrap();
                drop(permit);
                assert_eq!(permits.available_permits(), 1);
            }
        });
    }

    #[test]
    fn extraction_preserves_nested_blocks_hidden_ancestors_and_preformatted_text() {
        let base = canonical_url("https://example.com/").unwrap();
        let (title, text, links) = extract(
            "<title>A &amp; B</title><main><h2>Heading</h2><p>one <b>two</b></p><div hidden><p>hidden</p><a href='/secret'>bad</a></div><div aria-hidden='true'><span>invisible</span></div><pre> x\n  y</pre><p>three <a href='/ok'>link</a></p></main>",
            "text/html", &base);
        assert_eq!(title, "A & B");
        assert_eq!(text, "# Heading \none two \n\n\n x\n  y\nthree link");
        assert_eq!(links, vec!["https://example.com/ok"]);
    }

    #[test]
    fn mixed_dns_special_ranges_and_unproven_context_are_refused() {
        let public: SocketAddr = "8.8.8.8:443".parse().unwrap();
        assert!(validate_addresses(&[public]).is_ok());
        // Only an answer made of nothing but 0.0.0.0 and :: is a resolver's
        // block; still refused, and marked so a search hop can move on.
        let any4: SocketAddr = "0.0.0.0:443".parse().unwrap();
        let any6: SocketAddr = "[::]:443".parse().unwrap();
        for answer in [vec![any4], vec![any6], vec![any4, any6]] {
            let refused = validate_addresses(&answer).unwrap_err();
            assert_eq!(refused.code, "WEB_SSRF_DENIED", "{answer:?}");
            assert_eq!(refused.details["dns_block"], true, "{answer:?}");
        }
        let loopback: SocketAddr = "127.0.0.1:443".parse().unwrap();
        for answer in [vec![any4, public], vec![any4, loopback], vec![loopback]] {
            let refused = validate_addresses(&answer).unwrap_err();
            assert_eq!(refused.code, "WEB_SSRF_DENIED", "{answer:?}");
            assert!(refused.details.get("dns_block").is_none(), "{answer:?}");
        }
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "192.0.0.1",
            "100.64.0.1",
            "198.18.0.1",
            "224.1.1.1",
            "::1",
            "::ffff:127.0.0.1",
            "64:ff9b::7f00:1",
            "2002:7f00:1::",
            "2001:db8::1",
            "fc00::1",
            "fe80::1",
            "3fff::1",
        ] {
            let private = SocketAddr::new(ip.parse().unwrap(), 443);
            assert!(validate_addresses(&[public, private]).is_err(), "{ip}");
        }
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::from_str("{}", Path::new("config.yaml")).unwrap();
        let web = WebTool::new(dir.path(), &cfg).unwrap();
        write_json_atomic(&web.allow_path(), &json!({"version":1,"rules":[]})).unwrap();
        web.allow("https://example.com/", true).unwrap();
        std::fs::write(web.context_path("local"), "legacy shared context").unwrap();
        assert!(web.context_text(true, "local").is_empty());
        let base = canonical_url("https://example.com/").unwrap();
        let (title, text, links) = extract("<title>Docs &amp; tests</title><script>evil()</script><nav>noise</nav><h1>Heading</h1><p>A &amp; B</p><pre>x = 1\n  y = 2</pre><a href='/nested'>Next</a>", "text/html", &base);
        assert_eq!(title, "Docs & tests");
        assert!(text.contains("Heading") && text.contains("A & B") && text.contains("x = 1\n  y = 2"));
        assert!(!text.contains("evil()") && !text.contains("noise"));
        assert_eq!(links, vec!["https://example.com/nested"]);
        assert!(
            Limits::load(&AppConfig::from_str("web: {concurrency: 0}", Path::new("config.yaml")).unwrap()).is_err()
        );
    }

    #[test]
    fn a_pdf_past_the_grant_cap_is_never_offered() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::from_str(
            "web: {max_rules: 8, search: {result_reads: {max_urls: 2, arxiv_pdf: true}}}",
            Path::new("config.yaml"),
        )
        .unwrap();
        let tool = WebTool::new(dir.path(), &cfg).unwrap();
        tool.allow_rules(&["https://docs.example.org/*".to_string()], "docs", &[], true)
            .unwrap();
        let listing = json!({"results":[
            {"url":"https://arxiv.org/abs/1706.03762v7"},
            {"url":"https://arxiv.org/abs/hep-th/9901001"}
        ]});
        let offered = |turn: &WebTool| {
            let mut marked = listing.clone();
            turn.mark_arxiv_pdfs(&mut marked);
            marked["results"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|row| row["full_text_url"].as_str().map(str::to_string))
                .collect::<Vec<_>>()
        };
        // The first abstract and its PDF fill both slots: only that PDF is offered.
        let turn = tool.for_search_grants(&[]).unwrap();
        let labelled = offered(&turn);
        assert_eq!(labelled, ["https://arxiv.org/pdf/1706.03762v7"]);
        turn.grant_search_results(&listing);
        for url in &labelled {
            assert!(by_grant(&turn, url), "an offered PDF is readable: {url}");
        }
        // A run that already holds max_urls offers no PDF at all.
        let full = tool
            .for_search_grants(&[
                "https://docs.example.org/a".to_string(),
                "https://docs.example.org/b".to_string(),
            ])
            .unwrap();
        assert!(offered(&full).is_empty());
    }

    /// #1346: once the run holds `max_urls`, a listing must not tell the
    /// model its rows are readable as listed.
    #[test]
    fn a_listing_names_the_rows_its_grant_cannot_hold() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::from_str(
            "web: {max_rules: 8, search: {result_reads: {max_urls: 2, arxiv_pdf: false}}}",
            Path::new("config.yaml"),
        )
        .unwrap();
        let tool = WebTool::new(dir.path(), &cfg).unwrap();
        let listing = json!({"results":[
            {"url":"https://news.example.net/one"},
            {"url":"https://news.example.net/two"},
            {"url":"https://news.example.net/three"}
        ]});
        let flagged = |listing: &Value| -> Vec<bool> {
            listing["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["needs_url_permission"] == true)
                .collect()
        };
        // Room for two: the third row says it needs its own permission.
        let turn = tool.for_search_grants(&[]).unwrap();
        let mut offered = listing.clone();
        assert!(turn.offer_grants(&mut offered));
        assert_eq!(flagged(&offered), [false, false, true]);
        turn.grant_search_results(&offered);
        // The same listing again: its held rows are still offered.
        let mut again = listing.clone();
        assert!(turn.offer_grants(&mut again));
        assert_eq!(flagged(&again), [false, false, true]);
        // A run already holding max_urls offers none of a new listing.
        let full = tool
            .for_search_grants(&["https://a.example/".to_string(), "https://b.example/".to_string()])
            .unwrap();
        let mut none = listing.clone();
        assert!(!full.offer_grants(&mut none));
        assert_eq!(none, listing, "the plain listing is left as it was");
        // An empty listing keeps the granted notice, as before.
        assert!(turn.offer_grants(&mut json!({"results":[]})));
    }

    #[test]
    fn a_listed_arxiv_abstract_also_grants_exactly_its_pdf() {
        let dir = tempfile::tempdir().unwrap();
        let listing = json!({"results":[
            {"url":"https://arxiv.org/abs/1706.03762v7"},
            {"url":"https://arxiv.org/abs/hep-th/9901001"},
            {"url":"https://arxiv.org/abs/1706.03762?context=cs"},
            {"url":"https://www.arxiv.org/abs/2101.00001"}
        ]});
        let tool = |yaml: &str| {
            let cfg = AppConfig::from_str(yaml, Path::new("config.yaml")).unwrap();
            let tool = WebTool::new(dir.path(), &cfg).unwrap();
            tool.allow_rules(&["https://docs.example.org/*".to_string()], "docs", &[], true)
                .unwrap();
            tool
        };
        let on = tool("web: {max_rules: 8, search: {result_reads: {max_urls: 6, arxiv_pdf: true}}}");
        let turn = on.for_search_grants(&[]).unwrap();
        let mut marked = listing.clone();
        turn.mark_arxiv_pdfs(&mut marked);
        assert_eq!(
            marked["results"][0]["full_text_url"],
            "https://arxiv.org/pdf/1706.03762v7"
        );
        assert_eq!(
            marked["results"][1]["full_text_url"],
            "https://arxiv.org/pdf/hep-th/9901001"
        );
        assert!(
            marked["results"][2].get("full_text_url").is_none(),
            "a query string has no twin"
        );
        assert!(
            marked["results"][3].get("full_text_url").is_none(),
            "only the exact arxiv.org host"
        );
        // Two rows with twins and two without fill the six slots.
        assert_eq!(turn.grant_search_results(&listing), 6);
        let policy = turn.policy().unwrap();
        assert!(policy.authorize("https://arxiv.org/pdf/1706.03762v7", None).is_ok());
        assert!(policy.authorize("https://arxiv.org/pdf/hep-th/9901001", None).is_ok());
        assert!(by_grant(&turn, "https://arxiv.org/pdf/1706.03762v7"));
        for refused in [
            "https://arxiv.org/pdf/1706.03762v6",
            "https://arxiv.org/pdf/1706.03762",
            "https://arxiv.org/pdf/2101.00001",
            "https://arxiv.org/abs/1706.03762",
        ] {
            assert!(policy.authorize(refused, None).is_err(), "{refused}");
        }
        // The shared tool holds no twin; a block rule still wins over it.
        assert!(on
            .policy()
            .unwrap()
            .authorize("https://arxiv.org/pdf/1706.03762v7", None)
            .is_err());
        turn.block_rules(&["https://arxiv.org/pdf/*".to_string()], true)
            .unwrap();
        assert_eq!(
            turn.policy()
                .unwrap()
                .authorize("https://arxiv.org/pdf/1706.03762v7", None)
                .unwrap_err()
                .code,
            "WEB_BLOCKED"
        );
        // The twin counts against max_urls: with one slot, only the listed URL.
        let one = tool("web: {max_rules: 8, search: {result_reads: {max_urls: 1, arxiv_pdf: true}}}");
        let turn = one.for_search_grants(&[]).unwrap();
        assert_eq!(turn.grant_search_results(&listing), 1);
        assert_eq!(turn.search_grants(), ["https://arxiv.org/abs/1706.03762v7"]);
        // Missing or quoted is off: flag_is_true, not a missing-means-on switch.
        for yaml in [
            "web: {max_rules: 8}",
            "web: {max_rules: 8, search: {result_reads: {arxiv_pdf: 'true'}}}",
        ] {
            let turn = tool(yaml).for_search_grants(&[]).unwrap();
            let mut unmarked = listing.clone();
            turn.mark_arxiv_pdfs(&mut unmarked);
            assert!(unmarked["results"][0].get("full_text_url").is_none(), "{yaml}");
            turn.grant_search_results(&listing);
            assert!(!turn.search_grants().iter().any(|u| u.contains("/pdf/")), "{yaml}");
        }
    }

    #[test]
    fn save_policy_mutations_succeed_even_when_status_cannot_read_pending_env_keys() {
        let dir = tempfile::tempdir().unwrap();
        let home = crate::common::home::Home::at(dir.path().to_path_buf());
        std::fs::create_dir_all(home.tools_dir()).unwrap();
        std::fs::write(home.env_path(), "SERPAPI_API_KEY=\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(home.env_path(), std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let cfg = AppConfig::from_str("{}", std::path::Path::new("config.yaml")).unwrap();
        let mut web = WebTool::new(&home.tools_dir(), &cfg).unwrap();
        web.search_key_from_file = true;
        let status = web.status(true, "local").unwrap();
        assert!(status["search_selection"]["primary"].is_null());
        web.save_allow_rules(&["https://example.org/*".to_string()], "default", &[])
            .unwrap();
        assert_eq!(web.policy().unwrap().rules.len(), 1);
        web.save_mode(Mode::Denylist, true).unwrap();
        assert_eq!(web.policy().unwrap().mode, Mode::Denylist);
        web.save_block_rules(&["https://blocked.example/*".to_string()])
            .unwrap();
        assert_eq!(web.policy().unwrap().blocked.len(), 1);
        web.save_unblock("https://blocked.example/*").unwrap();
        assert!(web.policy().unwrap().blocked.is_empty());
        web.save_deny("https://example.org/*").unwrap();
        assert!(web.policy().unwrap().rules.is_empty());
    }

    #[test]
    fn bundled_roots_match_the_mozilla_certificate_set() {
        // ISRG Root X1, the certificate SHA-256 published by Let's Encrypt.
        const ISRG_ROOT_X1: &str = "96bcec06264976f37460779acf28c5a7cfe8a3c0aae11a8ffcee05c0bddf08c6";
        use sha2::Digest;
        let roots = super::bundled_mozilla_roots();
        assert_eq!(roots.len(), webpki_root_certs::TLS_SERVER_ROOT_CERTS.len());
        assert!(roots.len() > 100, "the Mozilla set is not a handful of certs");
        let found = webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().any(|der| {
            let digest = sha2::Sha256::digest(der.as_ref());
            let mut encoded = String::with_capacity(digest.len() * 2);
            for byte in digest {
                encoded.push_str(&format!("{byte:02x}"));
            }
            encoded == ISRG_ROOT_X1
        });
        assert!(found, "webpki-root-certs is missing ISRG Root X1");
        super::pinned_client_builder(
            "example.com",
            &[std::net::SocketAddr::from(([1, 2, 3, 4], 443))],
            std::time::Duration::from_secs(1),
        )
        .build()
        .expect("bundled roots must build a client");
    }
}
