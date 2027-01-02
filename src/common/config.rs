//! `config.yaml` loaded once into an `AppConfig` and passed down.
//!
//! Mirrors `utils.logger._get_config`: the file is parsed once and every
//! consumer reads typed views off the same parsed tree. Boolean gates use
//! `flag_is_true`, which demands the literal YAML boolean `true` -- a quoted
//! `"true"` is a string and reads as OFF, the same rule CyClaw applies to
//! every security gate.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_yaml_ng::Value;

use super::errors::{HarnessError, Result};

#[derive(Clone)]
pub struct AppConfig {
    pub raw: Value,
    pub path: PathBuf,
}

pub type SharedConfig = Arc<AppConfig>;

impl std::fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppConfig")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

const MAX_CONFIG_BYTES: u64 = 1_048_576;

/// Resolve only an explicitly supported secret field, once, without changing YAML.
pub(crate) fn resolve_secret(value: &str) -> Result<String> {
    let Some(name) = value.strip_prefix("env:") else {
        return Ok(value.to_string());
    };
    let mut bytes = name.bytes();
    if !bytes.next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        || !bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err(HarnessError::config("invalid environment secret reference"));
    }
    std::env::var(name).map_err(|_| HarnessError::config("environment secret reference is unavailable"))
}

/// Switches that read as on when the key is missing, each read through
/// [`AppConfig::flag_missing_on`]: the two self-knowledge switches
/// (`server::self_manual::SelfKnowledgeConfig`) and reads of a turn's own
/// search results (`server::web_provider::ResultReads`), and chat fetch
/// provenance (`server::chat_web`, #901 step 4).
// why: operator decision (2026-11-12): a home whose config.yaml was written before
// `web.search.result_reads.enabled` existed gets the shipped behaviour without an edit.
// why: operator decision (2026-11-19): `web.fetch_provenance` likewise, so existing
// homes get the composed-fetch confirmation without an edit.
// why: operator decision (2026-11-22): `notes_corpus.enabled` likewise, so a home
// written before the switch existed keeps its uploaded notes in local chat.
// Every other gate keeps `flag_is_true`, where a missing key is off.
pub const MISSING_MEANS_ON: &[&str] = &[
    "diagnostics.self_knowledge",
    "diagnostics.live_state",
    "web.search.result_reads.enabled",
    "web.fetch_provenance",
    "notes_corpus.enabled",
];

/// Shipped numbers the code reads as floating point. [`AppConfig::load`]
/// requires a finite number for these and an unquoted non-negative integer
/// for every other number in the shipped default. `tests/invariant_guard.rs`
/// keeps this list equal to the keys read through `f64_or`/`f64_in`/`limit_f64`, plus the
/// two `read_timeout` paths in `llm/inventory.rs` and `self_manual_min_score`.
pub const FLOAT_KEYS: &[&str] = &[
    "api.harness_loop_rate_limit.window_seconds",
    "api.rate_limit.window_seconds",
    "auth.session.absolute_timeout_sec",
    "auth.session.idle_timeout_sec",
    "auth.session.password_change_absolute_timeout_sec",
    "auth.session.password_change_idle_timeout_sec",
    "diagnostics.self_manual_min_coverage",
    "diagnostics.self_manual_min_score",
    "models.cloud_chat.count_timeout_sec",
    "models.cloud_chat.timeout_sec",
    "models.local_llm.fallback.probe_timeout_sec",
    "models.local_llm.inventory.timeout_sec",
    "models.local_llm.temperature",
    "models.local_llm.timeout_sec",
    "structured_memory.min_consolidation_confidence",
];

/// What a [`Limit`] does with a present, well-typed number outside its range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutOfRange {
    /// The nearest bound applies, and `serve` names the key at startup
    /// ([`AppConfig::clamped_limits`]).
    Clamp,
    /// As [`OutOfRange::Clamp`], except `0`, which turns the feature off.
    ClampKeepZero,
    /// [`AppConfig::check_numbers`] refuses the value at load, naming the key
    /// and range, so startup, reload, every CLI and the agentic child stop.
    Refuse,
}

/// A numeric tunable read through [`AppConfig::limit`] or
/// [`AppConfig::limit_f64`]: the code default for a missing key and the range
/// a present value is held to. Type is checked earlier, at load.
#[derive(Debug, Clone, Copy)]
pub struct Limit<T> {
    pub key: &'static str,
    pub default: T,
    pub min: T,
    pub max: T,
    pub out_of_range: OutOfRange,
}

const fn clamp(key: &'static str, default: u64, min: u64, max: u64) -> Limit<u64> {
    Limit {
        key,
        default,
        min,
        max,
        out_of_range: OutOfRange::Clamp,
    }
}

const fn refuse(key: &'static str, default: u64, min: u64, max: u64) -> Limit<u64> {
    Limit {
        out_of_range: OutOfRange::Refuse,
        ..clamp(key, default, min, max)
    }
}

const fn refuse_f64(key: &'static str, default: f64, min: f64, max: f64) -> Limit<f64> {
    Limit {
        key,
        default,
        min,
        max,
        out_of_range: OutOfRange::Refuse,
    }
}

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

/// Integer limits read through [`AppConfig::limit`]: a key's range, policy
/// and missing-key default live here once. `tests/invariant_guard.rs` keeps
/// each `config.default.yaml` "clamped to" / "refused outside" comment equal
/// to its row, pins the defaults and ceilings a row mirrors, and refuses a
/// `u64_or(..).clamp(..)` read.
pub const NUMERIC_LIMITS: &[Limit<u64>] = &[
    // Ceiling: the child's `--planner-timeout-sec` bound (3600).
    refuse("agentic.deepagent_github.planner_timeout_sec", 720, 1, 3600),
    // Ceiling: no reply outlives the largest window the caps scale to.
    refuse("agentic.deepagent_github.planner_max_tokens", 3072, 1, 131_072),
    clamp("app.agent_job_poll_ms", 1500, 1000, 30_000),
    clamp("browser.max_turns", 24, 1, 40),
    clamp("browser.takeover.wait_sec", 120, 10, 600),
    clamp("browser.timeout_sec", 900, 30, 1800),
    clamp("chat.compact_keep_messages", 10, 2, 40),
    clamp("chat.compact_max_prefill_sec", 1500, 30, 1800),
    clamp("chat.compact_tail_percent", 25, 10, 50),
    clamp("compaction.summary_max_tokens", 1500, 128, 2048),
    clamp("logging.audit_lease_retry_ms", 2, 1, 1000),
    clamp("logging.audit_lease_wait_ms", 50, 0, 5000),
    Limit {
        out_of_range: OutOfRange::ClampKeepZero,
        ..clamp("logging.audit_queue_lines", 4096, 64, 65_536)
    },
    clamp("logging.max_file_bytes", 8 * MIB, 64 * KIB, 64 * MIB),
    clamp("models.local_llm.inventory.refresh_sec", 30, 1, 3600),
    // `0` turns the #941 repeat guard off; the default is `DEFAULT_REPEAT_ABORT_LINES`.
    Limit {
        out_of_range: OutOfRange::ClampKeepZero,
        ..clamp("models.local_llm.repeat_abort_lines", 8, 4, 1000)
    },
    clamp("models.local_llm.pull.max_response_bytes", MIB, KIB, 4 * MIB),
    clamp("models.local_llm.pull.timeout_sec", 600, 1, 3600),
    clamp("models.local_llm.warmup.keep_alive_sec", 300, 1, 3600),
    clamp("models.local_llm.warmup.timeout_sec", 45, 1, 120),
    clamp("personality.prompt_skill_max_chars", 6000, 1, 32_768),
    clamp("personality.prompt_skills_total_chars", 16_000, 1, 65_536),
    // `0` would refuse every persona save; the ceiling is `SOUL_CHARS_HARD_CAP`.
    clamp("personality.soul_max_chars", 8000, 1, 65_536),
    clamp("structured_memory.auto_consolidation_idle_ms", 2000, 20, 60_000),
    clamp(
        "structured_memory.episode_ttl_secs",
        30 * 24 * 3600,
        60,
        366 * 24 * 3600,
    ),
    clamp("structured_memory.max_category_chars", 64, 1, 64),
    clamp("structured_memory.max_consolidation_candidates", 8, 1, 16),
    clamp("structured_memory.max_consolidation_episodes", 8, 1, 16),
    clamp("structured_memory.max_episode_bytes_per_owner", 64 * KIB, 256, 8 * MIB),
    clamp("structured_memory.max_episode_summary_chars", 500, 32, 4000),
    clamp("structured_memory.max_episodes_per_owner", 128, 1, 1024),
    clamp("structured_memory.max_export_bytes", 256 * KIB, KIB, 8 * MIB),
    clamp("structured_memory.max_fact_chars", 1000, 1, 4000),
    clamp("structured_memory.max_facts_per_owner", 64, 1, 256),
    clamp("structured_memory.max_proposals_per_owner", 50, 1, 128),
    clamp("structured_memory.max_reason_chars", 1000, 1, 1000),
    clamp("structured_memory.max_retrieval_results", 10, 1, 16),
    clamp("structured_memory.max_retrieval_token_chars", 32, 1, 64),
    // Ceiling: chat messages only. bm25() scoring grows with the term count
    // and a search past `max_search_time_ms` is discarded.
    clamp("structured_memory.max_retrieval_tokens", 16, 1, 128),
    // The only bound on a typed search's term count.
    clamp("structured_memory.max_search_query_chars", 256, 1, 256),
    clamp("structured_memory.max_search_results", 32, 1, 64),
    clamp("structured_memory.max_search_time_ms", 250, 10, 5000),
    clamp("structured_memory.max_selected_facts", 8, 1, 32),
    clamp("structured_memory.pinned_prompt_chars", 1500, 1, 4800),
    clamp("structured_memory.selected_fact_prompt_chars", 3300, 1, 4800),
    clamp("structured_memory.status_poll_ms", 30_000, 250, 30_000),
    clamp("structured_memory.suggestion_idle_ms", 2000, 10, 30_000),
    clamp("structured_memory.suggestion_max_input_chars", 8000, 256, 32_000),
    clamp("structured_memory.suggestion_max_queue", 8, 1, 32),
    clamp("structured_memory.suggestion_queue_ttl_secs", 1800, 1, 3600),
];

/// Floating-point limits, read through [`AppConfig::limit_f64`]; every key
/// is also in [`FLOAT_KEYS`].
pub const FLOAT_LIMITS: &[Limit<f64>] = &[
    Limit {
        key: "structured_memory.min_consolidation_confidence",
        default: 0.40,
        min: 0.0,
        max: 1.0,
        out_of_range: OutOfRange::Clamp,
    },
    // The OpenAI-compatible range; the planner, summaries and digests send 0 anyway.
    refuse_f64("models.local_llm.temperature", 0.1, 0.0, 2.0),
    // Ceiling: `server::model_limits::MAX_TIMEOUT_SEC`, one local-model call.
    refuse_f64("models.local_llm.timeout_sec", 1800.0, 1.0, 3600.0),
];

impl Limit<u64> {
    fn apply(&self, value: u64) -> u64 {
        if value == 0 && self.out_of_range == OutOfRange::ClampKeepZero {
            0
        } else {
            value.clamp(self.min, self.max)
        }
    }
}

/// The table row for `key`. A key outside the table is a programming error
/// that `tests/invariant_guard.rs` rejects before it can ship.
#[track_caller]
fn row<T>(table: &'static [Limit<T>], key: &str) -> &'static Limit<T> {
    table
        .iter()
        .find(|limit| limit.key == key)
        .unwrap_or_else(|| panic!("{key} has no row in common::config's limit tables"))
}

/// Dotted path of every number in the shipped default. Only mappings are
/// walked; numbers inside sequences belong to the module that reads them.
pub fn shipped_numeric_keys() -> &'static [String] {
    static KEYS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    KEYS.get_or_init(|| {
        let mut out = Vec::new();
        if let Ok(root) = serde_yaml_ng::from_str::<Value>(AppConfig::embedded_default()) {
            collect_numbers(&root, String::new(), &mut out);
        }
        out
    })
}

impl AppConfig {
    /// The operator's file. Unlike [`Self::from_str`], which parses the
    /// embedded default and test fixtures, this also refuses a malformed
    /// number ([`Self::check_numbers`]) before any module reads one.
    pub fn load(path: &Path) -> Result<Self> {
        let text = super::credential_store::read_private_config(path, MAX_CONFIG_BYTES)
            .map_err(|_| HarnessError::config("config file must be a bounded private regular file owned by this user (0600), without links or extra ACL grants"))?
            .ok_or_else(|| HarnessError::config("cannot read config file: file is missing"))?;
        let config = Self::from_str(&text, path)?;
        config.check_numbers()?;
        Ok(config)
    }

    /// Every number the shipped default declares must, when present, be one:
    /// a finite number for [`FLOAT_KEYS`], otherwise an unquoted non-negative
    /// integer. A quoted number, an empty value (null), `.inf`, `.nan` or any
    /// other type is refused, so a typo can never become a silent default. A
    /// missing key keeps its default. A present [`OutOfRange::Refuse`] row
    /// outside its range is refused here too; other ranges stay with each
    /// reader (clamp rows, `u64_in`). The error names the key, never the value.
    pub fn check_numbers(&self) -> Result<()> {
        for key in shipped_numeric_keys() {
            let Some(value) = self.get(key) else { continue };
            if FLOAT_KEYS.contains(&key.as_str()) {
                if !value.as_f64().is_some_and(f64::is_finite) {
                    return Err(HarnessError::config(format!("{key} must be an unquoted finite number")));
                }
            } else if value.as_u64().is_none() {
                return Err(HarnessError::config(format!(
                    "{key} must be an unquoted non-negative integer"
                )));
            }
        }
        let refused = |limit: &Limit<u64>| limit.out_of_range == OutOfRange::Refuse;
        for limit in NUMERIC_LIMITS.iter().filter(|limit| refused(limit)) {
            if self
                .get(limit.key)
                .and_then(Value::as_u64)
                .is_some_and(|n| !(limit.min..=limit.max).contains(&n))
            {
                return Err(HarnessError::config(format!(
                    "{} must be an integer from {} to {}",
                    limit.key, limit.min, limit.max
                )));
            }
        }
        for limit in FLOAT_LIMITS
            .iter()
            .filter(|limit| limit.out_of_range == OutOfRange::Refuse)
        {
            if self
                .get(limit.key)
                .and_then(Value::as_f64)
                .is_some_and(|n| !(limit.min..=limit.max).contains(&n))
            {
                return Err(HarnessError::config(format!(
                    "{} must be a finite number from {} to {}",
                    limit.key, limit.min, limit.max
                )));
            }
        }
        Ok(())
    }

    /// Create or replace config without exposing its literal secrets while staged.
    pub fn write_private(path: &Path, text: &str) -> Result<()> {
        super::credential_store::write_private_file_atomic(path, text.as_bytes(), MAX_CONFIG_BYTES as usize)
    }

    pub(crate) fn secret(&self, dotted: &str) -> Result<String> {
        match self.get(dotted) {
            None | Some(Value::Null) => Ok(String::new()),
            Some(Value::String(value)) => resolve_secret(value),
            // Keep the existing local-backend str_or number conversion.
            Some(Value::Number(value)) => Ok(value.to_string()),
            Some(_) => Err(HarnessError::config("configured secret must be a string")),
        }
    }

    pub fn from_str(text: &str, path: &Path) -> Result<Self> {
        let raw: Value =
            serde_yaml_ng::from_str(text).map_err(|_| HarnessError::config("config file is not valid YAML"))?;
        if !raw.is_mapping() {
            return Err(HarnessError::config("config file must contain a YAML mapping"));
        }
        if raw.get("local_llm").is_some() {
            return Err(HarnessError::config(
                "local_llm must be nested under models (models.local_llm), not at the config root",
            ));
        }
        let config = Self {
            raw,
            path: path.to_path_buf(),
        };
        // Malformed protection switches cannot silently become an opt-out.
        // Absent fields retain compatibility with homes predating these features.
        for section in ["auth", "tls"] {
            if config.get(section).is_some_and(|v| !v.is_mapping())
                || config
                    .get(&format!("{section}.enabled"))
                    .is_some_and(|v| v.as_bool().is_none())
            {
                return Err(HarnessError::config(format!(
                    "{section}.enabled must be a literal YAML boolean"
                )));
            }
        }
        Ok(config)
    }

    /// Look up a dotted path such as `models.local_llm.base_url`.
    pub fn get(&self, dotted: &str) -> Option<&Value> {
        let mut cur = &self.raw;
        for key in dotted.split('.') {
            cur = cur.get(key)?;
        }
        Some(cur)
    }

    /// The literal boolean `true` only.
    pub fn flag_is_true(&self, dotted: &str) -> bool {
        matches!(self.get(dotted), Some(Value::Bool(true)))
    }

    /// For a [`MISSING_MEANS_ON`] switch only, never a gate that must stay
    /// closed until an operator opens it. A missing key is on, a literal
    /// boolean is used as written, and any other value is refused by key, so
    /// a quoted `"true"` or `"false"` cannot pass as either.
    pub fn flag_missing_on(&self, dotted: &str) -> Result<bool> {
        match self.get(dotted) {
            None => Ok(true),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(HarnessError::config(format!("{dotted} must be a literal YAML boolean"))),
        }
    }

    pub fn str_or(&self, dotted: &str, default: &str) -> String {
        match self.get(dotted) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => default.to_string(),
        }
    }

    pub fn str_opt(&self, dotted: &str) -> Option<String> {
        match self.get(dotted) {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn f64_or(&self, dotted: &str, default: f64) -> f64 {
        match self.get(dotted) {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
            _ => default,
        }
    }

    pub fn u64_or(&self, dotted: &str, default: u64) -> u64 {
        match self.get(dotted) {
            Some(Value::Number(n)) => n.as_u64().unwrap_or(default),
            _ => default,
        }
    }

    /// A [`NUMERIC_LIMITS`] key: its default when missing, otherwise held to
    /// its range. [`Self::load`] has already refused a malformed value; one
    /// that reaches here through [`Self::from_str`] reads as the default.
    #[track_caller]
    pub fn limit(&self, key: &str) -> u64 {
        let limit = row(NUMERIC_LIMITS, key);
        limit.apply(self.get(key).and_then(Value::as_u64).unwrap_or(limit.default))
    }

    /// A [`FLOAT_LIMITS`] key, read like [`Self::limit`]. A non-finite value
    /// (only possible through [`Self::from_str`]) reads as the default.
    #[track_caller]
    pub fn limit_f64(&self, key: &str) -> f64 {
        let limit = row(FLOAT_LIMITS, key);
        self.get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .map_or(limit.default, |value| value.clamp(limit.min, limit.max))
    }

    /// One line per present limit that [`Self::limit`] or
    /// [`Self::limit_f64`] moves to a bound. It names the key, the range and
    /// the bound used, never the configured value. Malformed values are left
    /// to [`Self::check_numbers`].
    pub fn clamped_limits(&self) -> Vec<String> {
        let clamps = |policy: OutOfRange| policy != OutOfRange::Refuse;
        let ints = NUMERIC_LIMITS
            .iter()
            .filter(|l| clamps(l.out_of_range))
            .filter_map(|limit| {
                let value = self.get(limit.key)?.as_u64()?;
                let used = limit.apply(value);
                (used != value).then(|| format!("{} is outside {}–{}; using {used}", limit.key, limit.min, limit.max))
            });
        let floats = FLOAT_LIMITS
            .iter()
            .filter(|l| clamps(l.out_of_range))
            .filter_map(|limit| {
                let value = self.get(limit.key)?.as_f64().filter(|v| v.is_finite())?;
                let used = value.clamp(limit.min, limit.max);
                (used != value).then(|| format!("{} is outside {}–{}; using {used}", limit.key, limit.min, limit.max))
            });
        ints.chain(floats).collect()
    }

    /// A missing limit uses its default; an explicitly malformed limit is refused.
    pub fn u64_in(&self, key: &str, default: u64, range: std::ops::RangeInclusive<u64>) -> Result<u64> {
        let value = match self.get(key) {
            None => Some(default),
            Some(value) => value.as_u64(),
        };
        value.filter(|n| range.contains(n)).ok_or_else(|| {
            HarnessError::config(format!(
                "{key} must be an integer from {} to {}",
                range.start(),
                range.end()
            ))
        })
    }

    /// A missing integer uses its default; an explicit non-integer is refused.
    /// For keys whose range is checked separately; names the key, never the value.
    pub fn u64_strict(&self, key: &str, default: u64) -> Result<u64> {
        match self.get(key) {
            None => Ok(default),
            Some(value) => value
                .as_u64()
                .ok_or_else(|| HarnessError::config(format!("{key} must be a non-negative integer"))),
        }
    }

    pub fn f64_in(&self, key: &str, default: f64, range: std::ops::RangeInclusive<f64>) -> Result<f64> {
        let value = match self.get(key) {
            None => Some(default),
            Some(value) => value.as_f64(),
        };
        value.filter(|n| n.is_finite() && range.contains(n)).ok_or_else(|| {
            HarnessError::config(format!(
                "{key} must be a finite number from {} to {}",
                range.start(),
                range.end()
            ))
        })
    }

    pub fn bool_opt(&self, dotted: &str) -> Option<bool> {
        match self.get(dotted) {
            Some(Value::Bool(b)) => Some(*b),
            _ => None,
        }
    }

    /// A sequence of strings (non-string entries are skipped).
    pub fn str_list(&self, dotted: &str) -> Vec<String> {
        match self.get(dotted) {
            Some(Value::Sequence(items)) => items.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect(),
            _ => Vec::new(),
        }
    }

    /// Sub-tree as JSON (for audit configuration and views).
    pub fn json(&self, dotted: &str) -> serde_json::Value {
        self.get(dotted)
            .and_then(|v| serde_json::to_value(v).ok())
            .unwrap_or(serde_json::Value::Null)
    }

    /// Bind a console budget to restart-only planner inputs without exposing them in argv.
    pub fn planner_identity(&self) -> Result<String> {
        let inputs = [
            "agentic.deepagent_github.model",
            "agentic.deepagent_github.base_url",
            "agentic.deepagent_github.provider",
            "agentic.deepagent_github.planner_timeout_sec",
            "agentic.deepagent_github.planner_max_tokens",
            // Adds a listing per iteration to the shim's kill timer (`shim::REAL_REPO_RUN_RETRIEVAL_SEC`).
            "agentic.deepagent_github.retrieval.enabled",
            "models.local_llm.reasoning_effort",
        ]
        .map(|key| self.get(key));
        let bytes =
            serde_json::to_vec(&inputs).map_err(|_| HarnessError::config("cannot identify planner configuration"))?;
        Ok(super::sha256_bytes_hex(&bytes))
    }

    /// Dotted paths the shipped default turns on that this config omits.
    /// Switches read as on when missing (`MISSING_MEANS_ON`) are not drift.
    /// `flag_is_true` reads a missing key as off, so a home seeded before a
    /// flag existed silently loses it. A key set to anything, including
    /// `false`, is the operator's choice and is never listed.
    pub fn missing_shipped_true_flags(&self) -> Vec<String> {
        static SHIPPED: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
        let shipped = SHIPPED.get_or_init(|| {
            let mut out = Vec::new();
            if let Ok(root) = serde_yaml_ng::from_str::<Value>(Self::embedded_default()) {
                collect_true_flags(&root, String::new(), &mut out);
            }
            out
        });
        shipped
            .iter()
            .filter(|path| self.get(path).is_none() && !MISSING_MEANS_ON.contains(&path.as_str()))
            .cloned()
            .collect()
    }

    /// The embedded shipped default, used to seed a fresh home.
    pub fn embedded_default() -> &'static str {
        include_str!("../../assets/config.default.yaml")
    }
}

fn collect_true_flags(node: &Value, prefix: String, out: &mut Vec<String>) {
    let Value::Mapping(map) = node else { return };
    for (key, value) in map {
        let Some(key) = key.as_str() else { continue };
        let path = if prefix.is_empty() {
            key.to_string()
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            Value::Bool(true) => out.push(path),
            Value::Mapping(_) => collect_true_flags(value, path, out),
            _ => {}
        }
    }
}

fn collect_numbers(node: &Value, prefix: String, out: &mut Vec<String>) {
    let Value::Mapping(map) = node else { return };
    for (key, value) in map {
        let Some(key) = key.as_str() else { continue };
        let path = if prefix.is_empty() {
            key.to_string()
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            Value::Number(_) => out.push(path),
            Value::Mapping(_) => collect_numbers(value, path, out),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A missing-means-on switch: absent is on, a literal boolean is kept, and
    /// anything else is refused by key without echoing the value. Such a key is
    /// not reported as drift, because it does not read as off.
    #[test]
    fn a_missing_means_on_switch_is_on_when_absent_and_strict_when_present() {
        let load = |text: &str| AppConfig::from_str(text, std::path::Path::new("config.yaml")).unwrap();
        for key in MISSING_MEANS_ON {
            let nested = |value: &str| {
                let mut text = value.to_string();
                for part in key.rsplit('.') {
                    text = format!("{{{part}: {text}}}");
                }
                text
            };
            assert!(load("app: {}").flag_missing_on(key).unwrap(), "{key} absent");
            assert!(load(&nested("true")).flag_missing_on(key).unwrap(), "{key} true");
            assert!(!load(&nested("false")).flag_missing_on(key).unwrap(), "{key} false");
            for bad in ["'true'", "'false'", "1", "null", "SECRETISH"] {
                let failure = load(&nested(bad)).flag_missing_on(key).unwrap_err();
                assert!(failure.message.contains(key), "{key} names itself");
                assert!(!failure.message.contains("SECRETISH"), "the value is not echoed");
            }
            assert!(
                !load("app: {}").missing_shipped_true_flags().iter().any(|k| k == key),
                "{key} is not drift when absent"
            );
        }
        // An ordinary gate is still off when missing and is still reported.
        let bare = load("app: {}");
        assert!(!bare.flag_is_true("auth.enabled"));
        assert!(bare.missing_shipped_true_flags().iter().any(|k| k == "auth.enabled"));
    }

    #[test]
    fn misplaced_local_model_block_is_not_silently_ignored() {
        let error = AppConfig::from_str(
            "models: {}\nlocal_llm:\n  reasoning_effort: none\n  auto_tune: true\n",
            std::path::Path::new("config.yaml"),
        )
        .unwrap_err();
        assert_eq!(error.code, "CONFIG_ERROR");
        assert!(error.message.contains("models.local_llm"));
        let config = AppConfig::from_str(
            "models:\n  local_llm:\n    reasoning_effort: none\n    auto_tune: true\n",
            std::path::Path::new("config.yaml"),
        )
        .unwrap();
        assert_eq!(config.str_or("models.local_llm.reasoning_effort", ""), "none");
        assert!(config.flag_is_true("models.local_llm.auto_tune"));
    }

    #[test]
    fn planner_identity_ignores_reloadable_limits_but_binds_reasoning() {
        let mut config = cfg(AppConfig::embedded_default());
        let identity = config.planner_identity().unwrap();
        config.raw["web"]["chat_tool_calls"] = 1.into();
        assert_eq!(config.planner_identity().unwrap(), identity);
        config.raw["models"]["local_llm"]["reasoning_effort"] = "high".into();
        let reasoning = config.planner_identity().unwrap();
        assert_ne!(reasoning, identity);
        // Retrieval ships on (operator decision, 2026-11-14), so turning it off must change the identity.
        config.raw["agentic"]["deepagent_github"]["retrieval"]["enabled"] = false.into();
        assert_ne!(config.planner_identity().unwrap(), reasoning);
    }

    #[test]
    fn private_config_roundtrip_and_content_free_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let canary = "synthetic-private-config-value";
        AppConfig::write_private(&path, &format!("secret: {canary}\n")).unwrap();
        let cfg = AppConfig::load(&path).unwrap();
        assert_eq!(cfg.str_or("secret", ""), canary);
        assert!(!format!("{cfg:?}").contains(canary));
        AppConfig::write_private(&path, &format!("secret: [{canary}\n")).unwrap();
        let error = AppConfig::load(&path).unwrap_err();
        assert_eq!(error.code, "CONFIG_ERROR");
        assert!(!format!("{error:?}").contains(canary));
        AppConfig::write_private(&path, &" ".repeat(MAX_CONFIG_BYTES as usize + 1)).unwrap_err();
    }

    #[cfg(unix)]
    #[test]
    fn disk_config_refuses_readable_files_links_and_special_files() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        AppConfig::write_private(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(AppConfig::load(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        assert!(AppConfig::load(&nested.join("../config.yaml")).is_ok());
        let link = dir.path().join("alias");
        symlink(&path, &link).unwrap();
        assert!(AppConfig::load(&link).is_err());
        std::fs::remove_file(&link).unwrap();
        std::fs::hard_link(&path, &link).unwrap();
        assert!(AppConfig::load(&path).is_err());
        assert!(AppConfig::load(dir.path()).is_err());
    }

    #[test]
    fn environment_references_are_one_pass_and_leave_raw_config_unchanged() {
        let name = "CGAH_304_CONFIG_REFERENCE_TEST";
        std::env::set_var(name, "env:literal-returned-by-environment");
        let cfg = cfg(&format!("secret: env:{name}\n"));
        assert_eq!(cfg.secret("secret").unwrap(), "env:literal-returned-by-environment");
        assert_eq!(cfg.str_or("secret", ""), format!("env:{name}"));
        std::env::remove_var(name);
        assert!(cfg.secret("secret").is_err());
        assert!(resolve_secret("env:").is_err());
        assert!(resolve_secret("env:BAD-NAME").is_err());
        assert_eq!(resolve_secret("literal").unwrap(), "literal");
        assert_eq!(
            super::tests::cfg("secret: 123456789012").secret("secret").unwrap(),
            "123456789012"
        );
    }

    fn cfg(yaml: &str) -> AppConfig {
        AppConfig::from_str(yaml, Path::new("config.yaml")).unwrap()
    }

    #[test]
    fn strict_integer_defaults_only_a_missing_key() {
        let key = "chat.compact_prompt_tokens";
        assert_eq!(cfg("{}").u64_strict(key, 24_000).unwrap(), 24_000);
        assert_eq!(
            cfg("chat: {compact_prompt_tokens: 0}").u64_strict(key, 24_000).unwrap(),
            0
        );
        assert_eq!(
            cfg("chat: {compact_prompt_tokens: 8000}")
                .u64_strict(key, 24_000)
                .unwrap(),
            8_000
        );
        for value in ["'4096'", "\"4096\"", "2.5", "-1", "null", "''", "[1]", "true"] {
            let error = cfg(&format!("chat: {{compact_prompt_tokens: {value}}}"))
                .u64_strict(key, 24_000)
                .unwrap_err();
            assert_eq!(error.code, "CONFIG_ERROR", "{value}");
            assert_eq!(
                error.message,
                format!("{key} must be a non-negative integer"),
                "{value}"
            );
        }
    }

    #[test]
    fn a_loaded_number_must_be_a_number_of_the_right_kind() {
        let keys = shipped_numeric_keys();
        assert!(keys.len() > 100, "the shipped default declares the numeric keys");
        assert!(FLOAT_KEYS.iter().all(|key| keys.iter().any(|k| k == key)));
        cfg(AppConfig::embedded_default()).check_numbers().unwrap();
        cfg("{}").check_numbers().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let load = |text: &str| {
            AppConfig::write_private(&path, text).unwrap();
            AppConfig::load(&path)
        };
        let int = "structured_memory.max_facts_per_owner";
        let float = "auth.session.idle_timeout_sec";
        // Out of range is the reader's business; type is the loader's.
        load("structured_memory: {max_facts_per_owner: 1000}\n").unwrap();
        load("auth: {session: {idle_timeout_sec: 900.5}}\n").unwrap();
        load("structured_memory: true\n").unwrap();
        for value in [
            "\"64\"", "'64'", "2.5", "-1", "", "null", "~", ".inf", "abc", "[1]", "true",
        ] {
            let error = load(&format!("structured_memory: {{max_facts_per_owner: {value}}}\n")).unwrap_err();
            assert_eq!(error.code, "CONFIG_ERROR", "{value}");
            assert_eq!(
                error.message,
                format!("{int} must be an unquoted non-negative integer"),
                "{value}"
            );
        }
        for value in [
            "\"15m\"", "'900'", "", "null", ".inf", "-.inf", ".nan", "1e999", "[1]", "false",
        ] {
            let error = load(&format!("auth: {{session: {{idle_timeout_sec: {value}}}}}\n")).unwrap_err();
            assert_eq!(
                error.message,
                format!("{float} must be an unquoted finite number"),
                "{value}"
            );
            assert!(!error.message.contains("15m") && !error.message.contains("900"));
        }
    }

    #[test]
    fn limit_rows_are_shipped_keys_whose_shipped_value_never_clamps() {
        let shipped = cfg(AppConfig::embedded_default());
        let numeric = shipped_numeric_keys();
        let mut keys: Vec<&str> = NUMERIC_LIMITS
            .iter()
            .map(|l| l.key)
            .chain(FLOAT_LIMITS.iter().map(|l| l.key))
            .collect();
        let rows = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), rows, "one row per key");
        for limit in NUMERIC_LIMITS {
            let key = limit.key;
            assert!(numeric.iter().any(|k| k == key) && !FLOAT_KEYS.contains(&key), "{key}");
            assert!((limit.min..=limit.max).contains(&limit.default), "{key}");
            assert_eq!(cfg("{}").limit(key), limit.default, "{key}");
            assert_eq!(
                Some(shipped.limit(key)),
                shipped.get(key).and_then(Value::as_u64),
                "{key}"
            );
        }
        for limit in FLOAT_LIMITS {
            let key = limit.key;
            assert!(FLOAT_KEYS.contains(&key), "{key}");
            assert!((limit.min..=limit.max).contains(&limit.default), "{key}");
            assert_eq!(cfg("{}").limit_f64(key), limit.default, "{key}");
            assert_eq!(
                Some(shipped.limit_f64(key)),
                shipped.get(key).and_then(Value::as_f64),
                "{key}"
            );
        }
        assert!(shipped.clamped_limits().is_empty());
    }

    #[test]
    fn a_present_limit_clamps_and_is_reported_by_key_and_range_only() {
        let key = "structured_memory.max_facts_per_owner";
        let high = cfg("structured_memory: {max_facts_per_owner: 1000}");
        assert_eq!(high.limit(key), 256);
        assert_eq!(high.clamped_limits(), [format!("{key} is outside 1–256; using 256")]);
        assert!(!high.clamped_limits()[0].contains("1000"));
        let low = cfg("structured_memory: {max_facts_per_owner: 0}");
        assert_eq!(low.limit(key), 1);
        assert_eq!(low.clamped_limits(), [format!("{key} is outside 1–256; using 1")]);
        assert!(cfg("structured_memory: {max_facts_per_owner: 256}")
            .clamped_limits()
            .is_empty());
        // Only `load` refuses a malformed value; a fixture's reads as the default.
        let quoted = cfg("structured_memory: {max_facts_per_owner: '1000'}");
        assert_eq!(quoted.limit(key), 64);
        assert!(quoted.clamped_limits().is_empty());
        // `0` turns the audit queue off rather than clamping to its floor.
        let audit = "logging.audit_queue_lines";
        let off = cfg("logging: {audit_queue_lines: 0}");
        assert_eq!(off.limit(audit), 0);
        assert!(off.clamped_limits().is_empty());
        let small = cfg("logging: {audit_queue_lines: 8}");
        assert_eq!(small.limit(audit), 64);
        assert_eq!(
            small.clamped_limits(),
            [format!("{audit} is outside 64–65536; using 64")]
        );
        let float = "structured_memory.min_consolidation_confidence";
        let over = cfg("structured_memory: {min_consolidation_confidence: 1.5}");
        assert_eq!(over.limit_f64(float), 1.0);
        assert_eq!(over.clamped_limits(), [format!("{float} is outside 0–1; using 1")]);
        assert_eq!(
            cfg("structured_memory: {min_consolidation_confidence: .nan}").limit_f64(float),
            0.40
        );
        assert_eq!(
            cfg("structured_memory: {min_consolidation_confidence: 0.75}").limit_f64(float),
            0.75
        );
    }

    #[test]
    fn a_refuse_row_outside_its_range_stops_load_naming_key_and_range_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let load = |text: &str| {
            AppConfig::write_private(&path, text).unwrap();
            AppConfig::load(&path)
        };
        let planner = "agentic.deepagent_github.planner_timeout_sec";
        for value in ["0", "3601", "7777"] {
            let error = load(&format!(
                "agentic: {{deepagent_github: {{planner_timeout_sec: {value}}}}}\n"
            ))
            .unwrap_err();
            assert_eq!(error.code, "CONFIG_ERROR");
            assert_eq!(
                error.message,
                format!("{planner} must be an integer from 1 to 3600"),
                "{value}"
            );
        }
        let temperature = "models.local_llm.temperature";
        for value in ["-0.5", "2.5", "9"] {
            let error = load(&format!("models: {{local_llm: {{temperature: {value}}}}}\n")).unwrap_err();
            assert_eq!(
                error.message,
                format!("{temperature} must be a finite number from 0 to 2"),
                "{value}"
            );
            assert!(!error.message.contains(value), "{value}");
        }
        let error = load("models: {local_llm: {timeout_sec: 0.5}}\n").unwrap_err();
        assert_eq!(
            error.message,
            "models.local_llm.timeout_sec must be a finite number from 1 to 3600"
        );
        // Bounds are inclusive, a missing key keeps its default, and a refuse
        // row never appears among the clamped lines.
        let edge = load(
            "models: {local_llm: {temperature: 2, timeout_sec: 3600}}\n\
             agentic: {deepagent_github: {planner_timeout_sec: 1, planner_max_tokens: 131072}}\n",
        )
        .unwrap();
        assert_eq!(edge.limit_f64(temperature), 2.0);
        assert_eq!(edge.limit(planner), 1);
        assert!(edge.clamped_limits().is_empty());
        let missing = load("{}\n").unwrap();
        assert_eq!(missing.limit_f64(temperature), 0.1);
        assert_eq!(missing.limit_f64("models.local_llm.timeout_sec"), 1800.0);
        assert_eq!(missing.limit("agentic.deepagent_github.planner_max_tokens"), 3072);
        // Through from_str (fixtures) a refuse row is held to its range, unreported.
        let fixture = cfg("models: {local_llm: {temperature: 9}}");
        assert_eq!(fixture.limit_f64(temperature), 2.0);
        assert!(fixture.clamped_limits().is_empty());
    }

    #[test]
    #[should_panic(expected = "has no row")]
    fn a_limit_read_outside_the_tables_is_a_programming_error() {
        cfg("{}").limit("loop.max_turns");
    }

    #[test]
    fn shipped_default_has_no_drift_against_itself() {
        assert!(cfg(AppConfig::embedded_default())
            .missing_shipped_true_flags()
            .is_empty());
    }

    #[test]
    fn omitted_shipped_true_flags_are_listed_but_explicit_choices_are_not() {
        let drift = cfg("structured_memory:\n  enabled: true\n  retrieval: false\n  explicit_recall: \"true\"\n")
            .missing_shipped_true_flags();
        assert!(drift.contains(&"structured_memory.auto_retrieval".to_string()));
        assert!(!drift.contains(&"structured_memory.enabled".to_string()));
        assert!(
            !drift.contains(&"structured_memory.retrieval".to_string()),
            "explicit false is a choice"
        );
        assert!(
            !drift.contains(&"structured_memory.explicit_recall".to_string()),
            "a quoted value is set, not missing"
        );
        assert!(
            !drift.iter().any(|p| p == "agentic.enabled"),
            "write gates ship false and never appear"
        );
    }
}
