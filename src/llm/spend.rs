//! Append-only inference spend ledger. Dollars are derived at read time.
//!
//! Port of CyClaw `utils/spend.py` *behavior*, not the file. Never persist
//! prompt/query/content/messages or credentials. `TokenTally` / `estimate_tokens`
//! (UTF-8 bytes/4) are not USD.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use time::Date;

use crate::common::audit::Audit;
use crate::common::bounded_log;
use crate::common::config::AppConfig;
use crate::common::refuse_parent_components;

pub const TICKS_PER_USD: f64 = 10_000_000_000.0;
pub const STALE_AFTER_DAYS: i64 = 30;
pub const DEFAULT_SPEND_FILE: &str = "logs/spend.jsonl";
const MAX_SUMMARY_BYTES: u64 = 16 * 1024 * 1024;

/// USD per 1M tokens. Grok rows verified 2026-09-19 against
/// https://docs.x.ai/developers/pricing; Claude rows verified 2026-10-19 against
/// https://platform.claude.com/docs/en/about-claude/pricing
struct RateRow {
    input: f64,
    output: f64,
    cached_input: Option<f64>,
    long_input: Option<f64>,
    long_cached_input: Option<f64>,
    long_output: Option<f64>,
    long_prompt_threshold: Option<u64>,
    cache_creation: Option<f64>,
    cache_creation_1h: Option<f64>,
    cache_read: Option<f64>,
}

const GROK_46: RateRow = RateRow {
    input: 2.00,
    output: 6.00,
    cached_input: Some(0.50),
    long_input: Some(4.00),
    long_cached_input: Some(1.00),
    long_output: Some(12.00),
    long_prompt_threshold: Some(200_000),
    cache_creation: None,
    cache_creation_1h: None,
    cache_read: None,
};
const GROK_45: RateRow = RateRow {
    input: 2.00,
    output: 6.00,
    cached_input: Some(0.30),
    long_input: Some(4.00),
    long_cached_input: Some(0.60),
    long_output: Some(12.00),
    long_prompt_threshold: Some(200_000),
    cache_creation: None,
    cache_creation_1h: None,
    cache_read: None,
};
const GROK_43: RateRow = RateRow {
    input: 1.25,
    output: 2.50,
    cached_input: Some(0.20),
    long_input: Some(2.50),
    long_cached_input: Some(0.40),
    long_output: Some(5.00),
    long_prompt_threshold: Some(200_000),
    cache_creation: None,
    cache_creation_1h: None,
    cache_read: None,
};
const CLAUDE_SONNET_5: RateRow = RateRow {
    input: 2.00,
    output: 10.00,
    cached_input: None,
    long_input: None,
    long_cached_input: None,
    long_output: None,
    long_prompt_threshold: None,
    cache_creation: Some(2.50),
    cache_creation_1h: Some(4.00),
    cache_read: Some(0.20),
};

// Claude Opus 5.5 reads cache hits at 0.05x base input, not the 0.1x of Sonnet 5.
const CLAUDE_OPUS_5_5: RateRow = RateRow {
    input: 4.00,
    output: 20.00,
    cached_input: None,
    long_input: None,
    long_cached_input: None,
    long_output: None,
    long_prompt_threshold: None,
    cache_creation: Some(5.00),
    cache_creation_1h: Some(8.00),
    cache_read: Some(0.20),
};

const RATE_VERIFIED: &[(&str, &str)] = &[
    ("grok-4.6", "2026-09-19"),
    ("grok-4.5", "2026-09-19"),
    ("grok-4.3", "2026-09-19"),
    ("claude-sonnet-5", "2026-10-19"),
    ("claude-opus-5-5", "2026-10-19"),
];

fn rate_for(model: &str) -> Option<&'static RateRow> {
    match model {
        "grok-4.6" => Some(&GROK_46),
        "grok-4.5" => Some(&GROK_45),
        "grok-4.3" => Some(&GROK_43),
        "claude-sonnet-5" => Some(&CLAUDE_SONNET_5),
        "claude-opus-5-5" => Some(&CLAUDE_OPUS_5_5),
        _ => None,
    }
}

/// Oldest `_RATE_VERIFIED` date. Staleness tracks the stalest row.
pub fn priced_as_of() -> &'static str {
    RATE_VERIFIED
        .iter()
        .map(|(_, d)| *d)
        .min()
        .expect("rate table is not empty")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageTokens {
    pub input_tokens: Option<u64>,
    /// All billed output. `reasoning_tokens` is a part of it, never an addition.
    pub output_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_5m_tokens: Option<u64>,
    pub cache_creation_1h_tokens: Option<u64>,
    pub vendor_cost_ticks: Option<u64>,
    /// The counts are only a lower bound: a call they cover ended without
    /// reporting its usage.
    pub incomplete: bool,
}

impl UsageTokens {
    /// The usage a failed local call attached to its error. An explicit
    /// `usage_reported: false` holds even when both counts are present.
    pub(crate) fn from_failure(details: &Value) -> Self {
        Self {
            input_tokens: details["prompt_tokens"].as_u64(),
            output_tokens: details["completion_tokens"].as_u64(),
            incomplete: details["usage_reported"] == false,
            ..Self::default()
        }
    }

    /// Adds one more call to a turn's total. A count either side lacks makes
    /// that total unknown, never zero; an incomplete call leaves it incomplete.
    pub(crate) fn add_call(&mut self, call: &Self) {
        for (total, count) in [
            (&mut self.input_tokens, call.input_tokens),
            (&mut self.output_tokens, call.output_tokens),
        ] {
            *total = total.zip(count).map(|(sum, n)| sum.saturating_add(n));
        }
        self.incomplete |= call.incomplete;
    }

    pub fn usage_reported(&self) -> bool {
        !self.incomplete && self.input_tokens.is_some() && self.output_tokens.is_some()
    }

    pub fn usage_missing(&self) -> bool {
        !self.usage_reported()
    }
}

fn json_u64(v: Option<&Value>) -> Option<u64> {
    match v {
        Some(Value::Number(n)) => n.as_u64(),
        _ => None,
    }
}

/// Billed output of a Chat Completions reply, reasoning included. xAI's example
/// reports reasoning beside `completion_tokens` (32 + 9 + 94 = 135), but its
/// field text defines `total_tokens` as prompt plus completion, so a total that
/// already adds up without the reasoning wins.
fn chat_completions_output(usage: &Value) -> Option<u64> {
    let completion = json_u64(usage.get("completion_tokens"))?;
    let reasoning = json_u64(usage.pointer("/completion_tokens_details/reasoning_tokens")).unwrap_or(0);
    let without_reasoning = json_u64(usage.get("prompt_tokens")).and_then(|prompt| prompt.checked_add(completion));
    if without_reasoning.is_some() && without_reasoning == json_u64(usage.get("total_tokens")) {
        return Some(completion);
    }
    Some(completion.saturating_add(reasoning))
}

/// xAI Responses (`input_tokens`) and Chat Completions (`prompt_tokens`).
/// `output_tokens` includes reasoning for either shape.
pub fn parse_grok_usage(usage: Option<&Value>) -> UsageTokens {
    let Some(usage) = usage else {
        return UsageTokens::default();
    };
    UsageTokens {
        input_tokens: json_u64(usage.get("input_tokens")).or_else(|| json_u64(usage.get("prompt_tokens"))),
        output_tokens: json_u64(usage.get("output_tokens")).or_else(|| chat_completions_output(usage)),
        cached_input_tokens: json_u64(usage.pointer("/input_tokens_details/cached_tokens"))
            .or_else(|| json_u64(usage.pointer("/prompt_tokens_details/cached_tokens"))),
        reasoning_tokens: json_u64(usage.pointer("/output_tokens_details/reasoning_tokens"))
            .or_else(|| json_u64(usage.pointer("/completion_tokens_details/reasoning_tokens"))),
        vendor_cost_ticks: json_u64(usage.get("cost_in_usd_ticks")),
        ..UsageTokens::default()
    }
}

pub fn parse_claude_usage(usage: Option<&Value>) -> UsageTokens {
    let Some(usage) = usage else {
        return UsageTokens::default();
    };
    UsageTokens {
        input_tokens: json_u64(usage.get("input_tokens")),
        output_tokens: json_u64(usage.get("output_tokens")),
        cache_creation_input_tokens: json_u64(usage.get("cache_creation_input_tokens")),
        cache_read_input_tokens: json_u64(usage.get("cache_read_input_tokens")),
        cache_creation_5m_tokens: json_u64(usage.pointer("/cache_creation/ephemeral_5m_input_tokens")),
        cache_creation_1h_tokens: json_u64(usage.pointer("/cache_creation/ephemeral_1h_input_tokens")),
        ..UsageTokens::default()
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn parse_local_usage(usage: Option<&Value>) -> UsageTokens {
    let Some(usage) = usage else {
        return UsageTokens::default();
    };
    UsageTokens {
        input_tokens: json_u64(usage.get("prompt_tokens")),
        output_tokens: json_u64(usage.get("completion_tokens")),
        ..UsageTokens::default()
    }
}

pub fn parse_provider_usage(provider: &str, usage: Option<&Value>) -> UsageTokens {
    match provider {
        "claude" => parse_claude_usage(usage),
        _ => parse_grok_usage(usage),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsdEstimate {
    pub usd: Option<f64>,
    pub rate_unknown: bool,
    pub priced_as_of: &'static str,
    pub usd_source: &'static str,
}

pub fn rates_are_stale(now: Option<Date>) -> bool {
    let Ok(priced) = Date::parse(priced_as_of(), &time::format_description::well_known::Iso8601::DATE) else {
        return true;
    };
    let today = now.unwrap_or_else(|| time::OffsetDateTime::now_utc().date());
    (today - priced).whole_days() > STALE_AFTER_DAYS
}

static STALE_WARNED: AtomicBool = AtomicBool::new(false);

fn warn_once_if_stale() {
    if !rates_are_stale(None) {
        return;
    }
    if STALE_WARNED.swap(true, Ordering::SeqCst) {
        return;
    }
    tracing::warn!(
        "spend rate table priced_as_of {} is older than {} days",
        priced_as_of(),
        STALE_AFTER_DAYS
    );
}

pub fn estimate_usd(model: &str, tokens: &UsageTokens, provider: &str) -> UsdEstimate {
    let priced = priced_as_of();
    if provider == "local" {
        return UsdEstimate {
            usd: None,
            rate_unknown: false,
            priced_as_of: priced,
            usd_source: "local_unpriced",
        };
    }
    if let Some(ticks) = tokens.vendor_cost_ticks {
        return UsdEstimate {
            usd: Some(ticks as f64 / TICKS_PER_USD),
            rate_unknown: false,
            priced_as_of: priced,
            usd_source: "vendor_ticks",
        };
    }
    if !tokens.usage_reported() {
        return UsdEstimate {
            usd: None,
            rate_unknown: false,
            priced_as_of: priced,
            usd_source: "incomplete",
        };
    }
    let Some(rates) = rate_for(model) else {
        return UsdEstimate {
            usd: None,
            rate_unknown: true,
            priced_as_of: priced,
            usd_source: "unknown_model",
        };
    };
    let usd = if rates.cached_input.is_some() {
        grok_table_usd(tokens, rates)
    } else {
        claude_table_usd(tokens, rates)
    };
    UsdEstimate {
        usd: Some(usd),
        rate_unknown: false,
        priced_as_of: priced,
        usd_source: "rate_table",
    }
}

fn grok_table_usd(tokens: &UsageTokens, rates: &RateRow) -> f64 {
    let prompt = tokens.input_tokens.unwrap_or(0);
    let use_long = rates.long_prompt_threshold.is_some_and(|threshold| prompt >= threshold);
    let input_rate = if use_long {
        rates.long_input.unwrap_or(rates.input)
    } else {
        rates.input
    };
    let cached_rate = if use_long {
        rates.long_cached_input.or(rates.cached_input).unwrap_or(0.0)
    } else {
        rates.cached_input.unwrap_or(0.0)
    };
    let output_rate = if use_long {
        rates.long_output.unwrap_or(rates.output)
    } else {
        rates.output
    };
    let cached = tokens.cached_input_tokens.unwrap_or(0);
    let uncached = prompt.saturating_sub(cached);
    uncached as f64 * input_rate / 1_000_000.0
        + cached as f64 * cached_rate / 1_000_000.0
        + tokens.output_tokens.unwrap_or(0) as f64 * output_rate / 1_000_000.0
}

fn claude_table_usd(tokens: &UsageTokens, rates: &RateRow) -> f64 {
    let write_5m = rates.cache_creation.unwrap_or(0.0);
    let write_1h = rates.cache_creation_1h.unwrap_or(write_5m);
    let has_ttl = tokens.cache_creation_5m_tokens.is_some() || tokens.cache_creation_1h_tokens.is_some();
    let cache_write_usd = if has_ttl {
        let split_5m = tokens.cache_creation_5m_tokens.unwrap_or(0);
        let split_1h = tokens.cache_creation_1h_tokens.unwrap_or(0);
        let total_write = tokens.cache_creation_input_tokens.unwrap_or(0);
        let residual = total_write.saturating_sub(split_5m.saturating_add(split_1h));
        split_5m as f64 * write_5m / 1_000_000.0
            + split_1h as f64 * write_1h / 1_000_000.0
            + residual as f64 * write_5m / 1_000_000.0
    } else {
        tokens.cache_creation_input_tokens.unwrap_or(0) as f64 * write_5m / 1_000_000.0
    };
    tokens.input_tokens.unwrap_or(0) as f64 * rates.input / 1_000_000.0
        + cache_write_usd
        + tokens.cache_read_input_tokens.unwrap_or(0) as f64 * rates.cache_read.unwrap_or(0.0) / 1_000_000.0
        + tokens.output_tokens.unwrap_or(0) as f64 * rates.output / 1_000_000.0
}

const ALLOWED_SOURCES: &[&str] = &["chat", "loop", "agentic", "eval"];

fn normalize_source(source: &str) -> &'static str {
    ALLOWED_SOURCES
        .iter()
        .copied()
        .find(|allowed| source.eq_ignore_ascii_case(allowed))
        .unwrap_or("unknown")
}

fn normalize_provider(provider: &str) -> String {
    let trimmed = provider.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        "unknown".into()
    } else {
        trimmed
    }
}

pub struct SpendEvent<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub served_model: Option<&'a str>,
    pub source: &'a str,
    pub tokens: UsageTokens,
    pub outcome: Option<&'a str>,
}

pub fn spend_path(home: &Path, cfg: &AppConfig) -> PathBuf {
    let raw = cfg.str_or("logging.spend_file", DEFAULT_SPEND_FILE);
    // CodeQL rust/path-injection treats `contains("..") == false` as a barrier.
    // Reconstruct from the checked string so the sanitized value reaches FS APIs.
    if raw.contains("..") {
        tracing::warn!("logging.spend_file refused parent-directory components; using default");
        return home.join(DEFAULT_SPEND_FILE);
    }
    if Path::new(&raw).is_absolute() {
        tracing::warn!("logging.spend_file refused an absolute path; using default");
        return home.join(DEFAULT_SPEND_FILE);
    }
    // `join` lets a root or prefix component replace the home; only plain
    // names may remain, as for audit_file.
    if Path::new(&raw)
        .components()
        .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        tracing::warn!("logging.spend_file must stay home-relative; using default");
        return home.join(DEFAULT_SPEND_FILE);
    }
    home.join(PathBuf::from(raw))
}

fn insert_token(map: &mut Map<String, Value>, key: &str, value: Option<u64>) {
    map.insert(
        key.to_string(),
        match value {
            Some(n) => json!(n),
            None => Value::Null,
        },
    );
}

pub fn row_from_event(event: &SpendEvent<'_>) -> Value {
    let mut map = Map::new();
    map.insert("timestamp".into(), json!(crate::common::iso_now()));
    map.insert("provider".into(), json!(normalize_provider(event.provider)));
    map.insert("model".into(), json!(event.model));
    if let Some(served) = event.served_model.map(str::trim).filter(|s| !s.is_empty()) {
        map.insert("served_model".into(), json!(served));
    }
    map.insert("source".into(), json!(normalize_source(event.source)));
    insert_token(&mut map, "input_tokens", event.tokens.input_tokens);
    insert_token(&mut map, "output_tokens", event.tokens.output_tokens);
    insert_token(&mut map, "cached_input_tokens", event.tokens.cached_input_tokens);
    insert_token(&mut map, "reasoning_tokens", event.tokens.reasoning_tokens);
    insert_token(
        &mut map,
        "cache_creation_input_tokens",
        event.tokens.cache_creation_input_tokens,
    );
    insert_token(
        &mut map,
        "cache_read_input_tokens",
        event.tokens.cache_read_input_tokens,
    );
    insert_token(
        &mut map,
        "cache_creation_5m_tokens",
        event.tokens.cache_creation_5m_tokens,
    );
    insert_token(
        &mut map,
        "cache_creation_1h_tokens",
        event.tokens.cache_creation_1h_tokens,
    );
    insert_token(&mut map, "vendor_cost_ticks", event.tokens.vendor_cost_ticks);
    map.insert("usage_missing".into(), json!(event.tokens.usage_missing()));
    if let Some(outcome) = event.outcome.map(str::trim).filter(|s| !s.is_empty()) {
        map.insert("outcome".into(), json!(outcome));
    }
    Value::Object(map)
}

static APPEND_LOCK: Mutex<()> = Mutex::new(());

/// Test hook: holds the append lock, so every [`append_row`] waits until the
/// guard drops. Lets a test park a cloud reply's spend row at a known point.
#[cfg(any(test, feature = "test-support"))]
pub fn hold_appends() -> std::sync::MutexGuard<'static, ()> {
    APPEND_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// Append one JSONL row, waiting at most 50 ms for a busy lease: the bound
/// for a caller that cannot leave its async worker. Never raises. Does not
/// write `usd`. `bounded_log::append_until` refuses parent-directory
/// components before it creates the parent directory, so a `logs/../x` path
/// creates nothing.
pub fn append_row(path: &Path, record: &Value, max_bytes: u64) {
    let retention = bounded_log::Retention {
        max_bytes,
        lease_wait: Duration::from_millis(50),
        lease_retry: Duration::from_millis(2),
    };
    append_row_within(path, record, retention);
}

/// [`append_row`] with the configured `logging.audit_lease_*` wait, as the
/// audit spend sink applies it. For callers on the blocking pool.
pub fn append_row_within(path: &Path, record: &Value, retention: bounded_log::Retention) {
    warn_once_if_stale();
    let line = match serde_json::to_string(record) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("spend ledger failed to serialize: {e}");
            return;
        }
    };
    // As `audit::Sink::append`: one non-blocking attempt under the lock, the
    // wait outside it, so a long configured wait never stalls a short one.
    let deadline = Instant::now() + retention.lease_wait;
    let outcome = loop {
        let attempt = {
            let _guard = APPEND_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            bounded_log::append(path, &line, retention.max_bytes)
        };
        match attempt {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(
                    retention
                        .lease_retry
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            other => break other,
        }
    };
    match outcome {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            tracing::warn!("spend ledger path refused parent-directory components");
        }
        Err(_) => tracing::warn!("spend sink unavailable, busy, or record exceeds retention bound"),
    }
}

/// Record one spend row through the audit writer. The writer's retention bound
/// (`logging.max_file_bytes`) caps the ledger, so this path takes no size.
pub fn record(audit: &Audit, path: &Path, event: SpendEvent<'_>) {
    audit.append_spend(path, &row_from_event(&event));
}

/// Record one spend row without an audit writer, capped at `max_bytes`.
pub fn record_direct(path: &Path, max_bytes: u64, event: SpendEvent<'_>) {
    append_row(path, &row_from_event(&event), max_bytes);
}

fn tokens_from_row(row: &Value) -> UsageTokens {
    UsageTokens {
        input_tokens: json_u64(row.get("input_tokens")),
        output_tokens: json_u64(row.get("output_tokens")),
        cached_input_tokens: json_u64(row.get("cached_input_tokens")),
        reasoning_tokens: json_u64(row.get("reasoning_tokens")),
        cache_creation_input_tokens: json_u64(row.get("cache_creation_input_tokens")),
        cache_read_input_tokens: json_u64(row.get("cache_read_input_tokens")),
        cache_creation_5m_tokens: json_u64(row.get("cache_creation_5m_tokens")),
        cache_creation_1h_tokens: json_u64(row.get("cache_creation_1h_tokens")),
        vendor_cost_ticks: json_u64(row.get("vendor_cost_ticks")),
        incomplete: row.get("usage_missing") == Some(&Value::Bool(true)),
    }
}

fn day_key(timestamp: &str) -> String {
    timestamp.chars().take(10).collect()
}

fn valid_ledger_row(row: &Value) -> bool {
    row.is_object()
        && ["provider", "model"].iter().all(|key| {
            row.get(key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        })
        && row
            .get("timestamp")
            .and_then(Value::as_str)
            .is_some_and(|s| time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).is_ok())
        && [
            "input_tokens",
            "output_tokens",
            "cached_input_tokens",
            "reasoning_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
            "cache_creation_5m_tokens",
            "cache_creation_1h_tokens",
            "vendor_cost_ticks",
        ]
        .iter()
        .all(|key| row.get(key).is_none_or(|v| v.is_null() || v.as_u64().is_some()))
}

fn read_ledger_rows(path: &Path, generation: &str, rows: &mut Vec<Value>) -> Value {
    let mut report = json!({"generation": generation, "status": "read", "rows": 0, "skipped_rows": 0});
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) => {
            report["status"] = json!(if e.kind() == std::io::ErrorKind::NotFound {
                "missing"
            } else {
                "unreadable"
            });
            return report;
        }
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        report["status"] = json!("unreadable");
        return report;
    }
    let mut bytes = Vec::new();
    if file.take(MAX_SUMMARY_BYTES + 1).read_to_end(&mut bytes).is_err() {
        report["status"] = json!("unreadable");
        return report;
    }
    if bytes.len() as u64 > MAX_SUMMARY_BYTES {
        report["status"] = json!("too_large");
        return report;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        report["status"] = json!("invalid_utf8");
        return report;
    };
    let mut skipped = 0;
    let start = rows.len();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        match serde_json::from_str::<Value>(line) {
            Ok(row) if valid_ledger_row(&row) => rows.push(row),
            _ => skipped += 1,
        }
    }
    report["rows"] = json!(rows.len() - start);
    report["skipped_rows"] = json!(skipped);
    report
}

/// Roll up retained generations only. Corruption and I/O failures remain visible
/// alongside any usable rows; they must never masquerade as a complete total.
pub fn summarize_file(path: &Path) -> Value {
    warn_once_if_stale();
    let mut rows: Vec<Value> = Vec::new();
    let mut files = Vec::new();
    if let Some(path) = refuse_parent_components(path) {
        files.push(read_ledger_rows(&path, "current", &mut rows));
        let mut rotated = path.into_os_string();
        rotated.push(".1");
        if let Some(previous) = refuse_parent_components(&PathBuf::from(rotated)) {
            files.push(read_ledger_rows(&previous, "previous", &mut rows));
        }
    }
    let skipped_rows: u64 = files.iter().filter_map(|f| f["skipped_rows"].as_u64()).sum();
    let complete = files.len() == 2
        && skipped_rows == 0
        && files
            .iter()
            .all(|f| matches!(f["status"].as_str(), Some("read" | "missing")))
        && !(files[0]["status"] == "missing" && files[1]["status"] != "missing");
    type GroupKey = (String, String, String);
    type GroupAgg = (UsageTokens, usize, Option<f64>);
    let mut groups: BTreeMap<GroupKey, GroupAgg> = BTreeMap::new();
    for row in &rows {
        let provider = row
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let model = row.get("model").and_then(Value::as_str).unwrap_or("").to_string();
        let day = day_key(row.get("timestamp").and_then(Value::as_str).unwrap_or(""));
        let tokens = tokens_from_row(row);
        let est = estimate_usd(&model, &tokens, &provider);
        let entry = groups
            .entry((provider, model, day))
            .or_insert((UsageTokens::default(), 0, Some(0.0)));
        entry.1 += 1;
        add_opt(&mut entry.0.input_tokens, tokens.input_tokens);
        add_opt(&mut entry.0.output_tokens, tokens.output_tokens);
        add_opt(&mut entry.0.cached_input_tokens, tokens.cached_input_tokens);
        add_opt(&mut entry.0.reasoning_tokens, tokens.reasoning_tokens);
        add_opt(
            &mut entry.0.cache_creation_input_tokens,
            tokens.cache_creation_input_tokens,
        );
        add_opt(&mut entry.0.cache_read_input_tokens, tokens.cache_read_input_tokens);
        add_opt(&mut entry.0.cache_creation_5m_tokens, tokens.cache_creation_5m_tokens);
        add_opt(&mut entry.0.cache_creation_1h_tokens, tokens.cache_creation_1h_tokens);
        add_opt(&mut entry.0.vendor_cost_ticks, tokens.vendor_cost_ticks);
        match (entry.2, est.usd) {
            (Some(acc), Some(usd)) => entry.2 = Some(acc + usd),
            (Some(_), None) | (None, _) => entry.2 = None,
        }
    }
    let days: Vec<Value> = groups
        .into_iter()
        .map(|((provider, model, day), (tokens, calls, usd))| {
            let est = estimate_usd(&model, &tokens, &provider);
            json!({
                "day": day,
                "provider": provider,
                "model": model,
                "calls": calls,
                "input_tokens": tokens.input_tokens,
                "output_tokens": tokens.output_tokens,
                "estimate": {
                    "usd": usd,
                    "rate_unknown": est.rate_unknown,
                    "priced_as_of": est.priced_as_of,
                    "usd_source": if usd.is_some() { "sum_of_rows" } else if provider == "local" { "local_unpriced" } else { "incomplete" },
                    "rates_stale": rates_are_stale(None),
                }
            })
        })
        .collect();
    json!({
        "priced_as_of": priced_as_of(),
        "rates_stale": rates_are_stale(None),
        "stale_after_days": STALE_AFTER_DAYS,
        "complete": complete,
        "skipped_rows": skipped_rows,
        "files": files,
        "coverage": "retained_generations",
        "rows": rows.len(),
        "days": days,
        "note": "Local Ollama/OpenAI-compat rows are unpriced. Warmup, pull, and MCP broker dispatch are excluded from this ledger by definition (not billed inference). Dollars are read-time only; the JSONL never stores usd. TokenTally and compaction estimate_tokens are not USD.",
    })
}

fn add_opt(dst: &mut Option<u64>, src: Option<u64>) {
    if let Some(n) = src {
        *dst = Some(dst.unwrap_or(0).saturating_add(n));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn grok_responses_fixture_prefers_ticks_and_table_path_matches_hand_arithmetic() {
        let body = json!({
            "model": "grok-4.20-0309-reasoning",
            "usage": {
                "input_tokens": 131,
                "output_tokens": 624,
                "input_tokens_details": {"cached_tokens": 128},
                "output_tokens_details": {"reasoning_tokens": 246},
                "cost_in_usd_ticks": 37_756_000
            }
        });
        let tokens = parse_grok_usage(body.get("usage"));
        assert_eq!(tokens.input_tokens, Some(131));
        assert_eq!(tokens.output_tokens, Some(624));
        assert_eq!(tokens.cached_input_tokens, Some(128));
        assert_eq!(tokens.reasoning_tokens, Some(246));
        assert_eq!(tokens.vendor_cost_ticks, Some(37_756_000));
        assert!(tokens.usage_reported());
        let with_ticks = estimate_usd("grok-4.6", &tokens, "grok");
        assert_eq!(with_ticks.usd_source, "vendor_ticks");
        assert!((with_ticks.usd.unwrap() - 37_756_000.0 / TICKS_PER_USD).abs() < 1e-18);
        let mut table_tokens = tokens.clone();
        table_tokens.vendor_cost_ticks = None;
        let table = estimate_usd("grok-4.6", &table_tokens, "grok");
        assert_eq!(table.usd_source, "rate_table");
        // The ticks above are $0.0037756 = 3 * $2 + 128 * $0.20 + 624 * $6 per 1M:
        // xAI billed 624 output tokens, which already hold the 246 reasoning ones.
        // Same counts at grok-4.6 rates: cached input is $0.50.
        let expected = 3.0 * 2.0 / 1e6 + 128.0 * 0.50 / 1e6 + 624.0 * 6.0 / 1e6;
        assert!((table.usd.unwrap() - expected).abs() < 1e-15, "{}", table.usd.unwrap());
        let row = row_from_event(&SpendEvent {
            provider: "grok",
            model: "grok-4.6",
            served_model: body.get("model").and_then(Value::as_str),
            source: "chat",
            tokens,
            outcome: None,
        });
        assert!(row.get("usd").is_none());
        assert_eq!(row["served_model"], "grok-4.20-0309-reasoning");
        assert_eq!(row["usage_missing"], false);
    }

    /// xAI's own streaming example: its ticks are the grok-4.6 table price of
    /// `output_tokens` alone.
    /// https://docs.x.ai/developers/model-capabilities/text/streaming
    #[test]
    fn grok_responses_table_price_equals_the_vendor_charge() {
        let mut tokens = parse_grok_usage(Some(&json!({
            "input_tokens": 1270,
            "input_tokens_details": {"cached_tokens": 1152},
            "output_tokens": 294,
            "output_tokens_details": {"reasoning_tokens": 252},
            "total_tokens": 1564,
            "cost_in_usd_ticks": 25_760_000
        })));
        let charged = tokens.vendor_cost_ticks.take().unwrap() as f64 / TICKS_PER_USD;
        let table = estimate_usd("grok-4.6", &tokens, "grok");
        assert_eq!(table.usd_source, "rate_table");
        assert!((table.usd.unwrap() - charged).abs() < 1e-15, "{table:?}");
    }

    /// Chat Completions (the coding agent) reports reasoning beside
    /// `completion_tokens`: xAI's example is 32 + 9 + 94 = 135.
    /// https://docs.x.ai/developers/rest-api-reference/inference/chat-completions
    #[test]
    fn grok_chat_completions_reasoning_is_billed_exactly_once() {
        let usage = |total: Value| {
            json!({
                "prompt_tokens": 32,
                "completion_tokens": 9,
                "total_tokens": total,
                "prompt_tokens_details": {"cached_tokens": 6},
                "completion_tokens_details": {"reasoning_tokens": 94}
            })
        };
        // A total that already equals prompt + completion holds the reasoning.
        for (total, output) in [(json!(135), 103), (Value::Null, 103), (json!(41), 9)] {
            let tokens = parse_provider_usage("grok", Some(&usage(total)));
            assert_eq!(tokens.output_tokens, Some(output));
            assert_eq!(tokens.reasoning_tokens, Some(94));
            let est = estimate_usd("grok-4.6", &tokens, "grok");
            let expected = 26.0 * 2.0 / 1e6 + 6.0 * 0.50 / 1e6 + output as f64 * 6.0 / 1e6;
            assert!((est.usd.unwrap() - expected).abs() < 1e-15, "{est:?}");
        }
        let hostile = json!({
            "completion_tokens": u64::MAX,
            "completion_tokens_details": {"reasoning_tokens": 1}
        });
        assert_eq!(parse_grok_usage(Some(&hostile)).output_tokens, Some(u64::MAX));
        let reasoning_only = json!({"prompt_tokens": 5, "completion_tokens_details": {"reasoning_tokens": 1}});
        assert!(parse_grok_usage(Some(&reasoning_only)).usage_missing());
    }

    #[test]
    fn partly_reported_usage_is_unpriced_alone_and_in_the_rollup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.jsonl");
        let full = json!({"input_tokens": 1000, "output_tokens": 500});
        for (provider, model) in [("grok", "grok-4.6"), ("claude", "claude-sonnet-5")] {
            for partial in [
                json!({"input_tokens": 1000}),
                json!({"output_tokens": 500}),
                // Cached input alone, as Grok and as Claude report it.
                json!({"input_tokens_details": {"cached_tokens": 250}, "cache_read_input_tokens": 250}),
            ] {
                let est = estimate_usd(model, &parse_provider_usage(provider, Some(&partial)), provider);
                assert_eq!((est.usd, est.usd_source), (None, "incomplete"), "{provider} {partial}");
                assert!(!est.rate_unknown, "{provider} {partial}");
                let rows: String = [&full, &partial]
                    .iter()
                    .map(|usage| {
                        let mut row = row_from_event(&SpendEvent {
                            provider,
                            model,
                            served_model: None,
                            source: "agentic",
                            tokens: parse_provider_usage(provider, Some(usage)),
                            outcome: None,
                        });
                        row["timestamp"] = json!("2026-12-01T00:00:00Z");
                        format!("{row}\n")
                    })
                    .collect();
                std::fs::write(&path, rows).unwrap();
                let summary = summarize_file(&path);
                let day = &summary["days"][0];
                assert_eq!(day["calls"], 2);
                assert!(day["estimate"]["usd"].is_null(), "{day}");
                assert_eq!(day["estimate"]["usd_source"], "incomplete");
            }
        }
        // The vendor's own cost needs no counts.
        let ticks = parse_grok_usage(Some(&json!({"input_tokens": 1000, "cost_in_usd_ticks": 50_000_000})));
        assert_eq!(estimate_usd("grok-4.6", &ticks, "grok").usd, Some(0.005));
    }

    #[test]
    fn claude_cache_ttl_split_is_priced_at_5m_and_1h_rates() {
        let usage = json!({
            "input_tokens": 100,
            "output_tokens": 50,
            "cache_creation_input_tokens": 30,
            "cache_read_input_tokens": 5,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 10,
                "ephemeral_1h_input_tokens": 20
            }
        });
        let tokens = parse_claude_usage(Some(&usage));
        assert_eq!(tokens.cache_creation_5m_tokens, Some(10));
        assert_eq!(tokens.cache_creation_1h_tokens, Some(20));
        let est = estimate_usd("claude-sonnet-5", &tokens, "claude");
        let expected = 100.0 * 2.0 / 1e6 + 10.0 * 2.50 / 1e6 + 20.0 * 4.00 / 1e6 + 5.0 * 0.20 / 1e6 + 50.0 * 10.0 / 1e6;
        assert_eq!(est.usd_source, "rate_table");
        assert!((est.usd.unwrap() - expected).abs() < 1e-15, "{}", est.usd.unwrap());
    }

    #[test]
    fn shipped_cloud_models_are_priced() {
        let cfg = AppConfig::from_str(AppConfig::embedded_default(), Path::new("config.yaml")).unwrap();
        for (key, provider) in [
            ("models.cloud_chat.grok.model", "grok"),
            ("models.cloud_chat.claude.model", "claude"),
            ("agentic.deepagent_github.providers.grok.model", "grok"),
            ("agentic.deepagent_github.providers.claude.model", "claude"),
        ] {
            let model = cfg.str_or(key, "");
            let tokens = UsageTokens {
                input_tokens: Some(1_000_000),
                output_tokens: Some(1_000_000),
                ..UsageTokens::default()
            };
            let est = estimate_usd(&model, &tokens, provider);
            assert_eq!(est.usd_source, "rate_table", "{key} = {model} is unpriced");
        }
        let usage = json!({
            "input_tokens": 100,
            "output_tokens": 50,
            "cache_read_input_tokens": 5,
            "cache_creation_input_tokens": 30,
            "cache_creation": {"ephemeral_5m_input_tokens": 10, "ephemeral_1h_input_tokens": 20}
        });
        let est = estimate_usd("claude-opus-5-5", &parse_claude_usage(Some(&usage)), "claude");
        let expected = 100.0 * 4.0 / 1e6 + 10.0 * 5.0 / 1e6 + 20.0 * 8.0 / 1e6 + 5.0 * 0.20 / 1e6 + 50.0 * 20.0 / 1e6;
        assert!((est.usd.unwrap() - expected).abs() < 1e-15, "{}", est.usd.unwrap());
    }

    #[test]
    fn missing_usage_is_incomplete_and_not_reported() {
        let tokens = parse_grok_usage(None);
        assert!(tokens.usage_missing());
        assert!(!tokens.usage_reported());
        let est = estimate_usd("grok-4.6", &tokens, "grok");
        assert_eq!(est.usd_source, "incomplete");
        assert!(est.usd.is_none());
        assert!(!est.rate_unknown);
    }

    /// Both counts present is not proof of complete usage. The marker must
    /// survive the ledger, or a lower bound is priced as a whole call.
    #[test]
    fn a_lower_bound_keeps_its_counts_and_is_never_priced() {
        let counts = json!({"prompt_tokens": 20, "completion_tokens": 5, "usage_reported": false});
        let mut tokens = UsageTokens {
            input_tokens: Some(10),
            output_tokens: Some(2),
            ..UsageTokens::default()
        };
        assert!(tokens.usage_reported());
        tokens.add_call(&UsageTokens::from_failure(&counts));
        assert_eq!((tokens.input_tokens, tokens.output_tokens), (Some(30), Some(7)));
        assert!(tokens.usage_missing());
        let row = row_from_event(&SpendEvent {
            provider: "grok",
            model: "grok-4.6",
            served_model: None,
            source: "chat",
            tokens: tokens.clone(),
            outcome: Some("failed_after_billing"),
        });
        assert_eq!(row["output_tokens"], 7);
        assert_eq!(row["usage_missing"], true);
        assert_eq!(tokens_from_row(&row), tokens);
        assert_eq!(estimate_usd("grok-4.6", &tokens, "grok").usd_source, "incomplete");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.jsonl");
        std::fs::write(&path, format!("{row}\n")).unwrap();
        let day = &summarize_file(&path)["days"][0];
        assert_eq!(day["output_tokens"], 7);
        assert_eq!(day["estimate"]["usd"], Value::Null, "{day}");
    }

    #[test]
    fn unknown_model_is_rate_unknown() {
        let tokens = UsageTokens {
            input_tokens: Some(10),
            output_tokens: Some(4),
            ..UsageTokens::default()
        };
        let est = estimate_usd("not-a-real-model", &tokens, "grok");
        assert!(est.rate_unknown);
        assert!(est.usd.is_none());
    }

    #[test]
    fn local_usage_is_unpriced() {
        let tokens = parse_local_usage(Some(&json!({"prompt_tokens": 11, "completion_tokens": 3})));
        assert_eq!(tokens.input_tokens, Some(11));
        let est = estimate_usd("qwen3.8:27b-mlx", &tokens, "local");
        assert_eq!(est.usd_source, "local_unpriced");
        assert!(est.usd.is_none());
        let derived = estimate_usd("qwen3.8:27b-mlx-cg", &tokens, "local");
        assert_eq!(derived.usd_source, "local_unpriced");
        assert!(derived.usd.is_none());
    }

    #[test]
    fn jsonl_omits_prompt_and_credentials_and_survives_reread() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs").join("spend.jsonl");
        let grok = parse_grok_usage(Some(&json!({
            "input_tokens": 131,
            "output_tokens": 624,
            "input_tokens_details": {"cached_tokens": 128},
            "output_tokens_details": {"reasoning_tokens": 246},
            "cost_in_usd_ticks": 37_756_000
        })));
        record_direct(
            &path,
            8 * 1024 * 1024,
            SpendEvent {
                provider: "grok",
                model: "grok-4.6",
                served_model: Some("grok-4.20-0309-reasoning"),
                source: "chat",
                tokens: grok,
                outcome: None,
            },
        );
        record_direct(
            &path,
            8 * 1024 * 1024,
            SpendEvent {
                provider: "claude",
                model: "claude-sonnet-5",
                served_model: None,
                source: "chat",
                tokens: parse_claude_usage(Some(&json!({
                    "input_tokens": 100,
                    "output_tokens": 50,
                    "cache_creation_input_tokens": 30,
                    "cache_read_input_tokens": 5,
                    "cache_creation": {
                        "ephemeral_5m_input_tokens": 10,
                        "ephemeral_1h_input_tokens": 20
                    }
                }))),
                outcome: None,
            },
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("usd"));
        assert!(!text.contains("SECRET"));
        assert!(!text.contains("sk-"));
        assert!(!text.contains("xai-"));
        assert!(!text.contains("failed_after_billing"));
        let first = summarize_file(&path);
        assert_eq!(first["rows"], 2);
        assert_eq!(first["days"].as_array().unwrap().len(), 2);
        record_direct(
            &path,
            8 * 1024 * 1024,
            SpendEvent {
                provider: "local",
                model: "qwen3.8:27b-mlx",
                served_model: None,
                source: "chat",
                tokens: parse_local_usage(Some(&json!({"prompt_tokens": 11, "completion_tokens": 3}))),
                outcome: None,
            },
        );
        let again = summarize_file(&path);
        assert_eq!(again["rows"], 3);
        let local = again["days"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["provider"] == "local")
            .unwrap();
        assert!(local["estimate"]["usd"].is_null());
        assert_eq!(local["estimate"]["usd_source"], "local_unpriced");
    }

    #[test]
    fn empty_text_row_carries_failed_after_billing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.jsonl");
        record_direct(
            &path,
            8 * 1024 * 1024,
            SpendEvent {
                provider: "grok",
                model: "grok-4.6",
                served_model: None,
                source: "chat",
                tokens: parse_grok_usage(Some(&json!({"input_tokens": 2, "output_tokens": 0}))),
                outcome: Some("failed_after_billing"),
            },
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("failed_after_billing"));
        let row: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(row["outcome"], "failed_after_billing");
        assert_eq!(row["usage_missing"], false);
    }

    #[test]
    fn priced_as_of_is_the_oldest_verified_date() {
        assert_eq!(priced_as_of(), "2026-09-19");
        assert!(!rates_are_stale(
            Date::from_calendar_date(2026, time::Month::September, 19).ok()
        ));
        assert!(rates_are_stale(
            Date::from_calendar_date(2026, time::Month::November, 1).ok()
        ));
    }

    #[test]
    fn summarize_includes_the_rotated_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.jsonl");
        let previous = dir.path().join("spend.jsonl.1");
        std::fs::write(
            &previous,
            "{\"provider\":\"local\",\"model\":\"a\",\"source\":\"chat\",\"timestamp\":\"2026-09-19T00:00:00Z\"}\n",
        )
        .unwrap();
        std::fs::write(
            &path,
            "{\"provider\":\"grok\",\"model\":\"grok-4.6\",\"source\":\"chat\",\"timestamp\":\"2026-09-19T00:00:00Z\"}\n",
        )
        .unwrap();
        let summary = summarize_file(&path);
        assert_eq!(summary["rows"], 2);
    }

    #[test]
    fn spend_path_refuses_absolute_and_parent_components() {
        let home = Path::new("/tmp/cgagent-home");
        let default = home.join(DEFAULT_SPEND_FILE);
        let ok = AppConfig::from_str(
            "logging:\n  spend_file: \"logs/custom.jsonl\"",
            Path::new("config.yaml"),
        )
        .unwrap();
        assert_eq!(spend_path(home, &ok), home.join("logs/custom.jsonl"));
        let traversal =
            AppConfig::from_str("logging:\n  spend_file: \"../escape.jsonl\"", Path::new("config.yaml")).unwrap();
        assert_eq!(spend_path(home, &traversal), default);
        let abs_yaml = "logging:\n  spend_file: \"/etc/passwd\"";
        let absolute = AppConfig::from_str(abs_yaml, Path::new("config.yaml")).unwrap();
        assert_eq!(spend_path(home, &absolute), default);
        // Backslash- and drive-shaped values are ordinary names here; the
        // ledger stays home.
        for configured in [r"\escape\spend.jsonl", "C:escape.jsonl"] {
            let yaml = format!("logging:\n  spend_file: {}", serde_json::to_string(configured).unwrap());
            let cfg = AppConfig::from_str(&yaml, Path::new("config.yaml")).unwrap();
            let resolved = spend_path(home, &cfg);
            assert!(resolved.starts_with(home), "{configured}");
        }
    }

    #[test]
    fn a_cloud_row_waits_as_long_as_the_configured_lease_wait() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.jsonl");
        let lease = crate::common::file_lease::FileLease::acquire(&dir.path().join("spend.jsonl.lock"), true).unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(lease);
        });
        let cfg = AppConfig::from_str("logging:\n  audit_lease_wait_ms: 2000\n", Path::new("config.yaml")).unwrap();
        append_row_within(&path, &json!({"provider": "grok"}), bounded_log::retention(&cfg));
        holder.join().unwrap();
        let ledger = std::fs::read_to_string(&path).unwrap_or_default();
        assert_eq!(ledger.lines().count(), 1, "a billed row outwaits a busy lease");
    }

    #[test]
    fn a_long_lease_wait_never_holds_the_inline_append_past_its_bound() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.jsonl");
        let lease = crate::common::file_lease::FileLease::acquire(&dir.path().join("spend.jsonl.lock"), true).unwrap();
        let cfg = AppConfig::from_str("logging:\n  audit_lease_wait_ms: 2000\n", Path::new("config.yaml")).unwrap();
        let waiting_path = path.clone();
        let waiting = std::thread::spawn(move || {
            append_row_within(
                &waiting_path,
                &json!({"provider": "grok"}),
                bounded_log::retention(&cfg),
            );
        });
        std::thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        append_row(&path, &json!({"provider": "claude"}), 1 << 20);
        let inline = started.elapsed();
        drop(lease);
        waiting.join().unwrap();
        assert!(inline < Duration::from_millis(500), "inline append waited {inline:?}");
    }

    #[test]
    fn append_and_summarize_refuse_parent_components() {
        let dir = tempfile::tempdir().unwrap();
        let evil = dir.path().join("logs").join("..").join("outside.jsonl");
        append_row(&evil, &json!({"provider": "local"}), 1024);
        assert!(!dir.path().join("outside.jsonl").exists());
        // Refused before the parent directory is created, not after.
        assert!(!dir.path().join("logs").exists());
        let summary = summarize_file(&evil);
        assert_eq!(summary["rows"], 0);
    }
}
