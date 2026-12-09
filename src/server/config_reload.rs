//! Only listed non-secret limits can change. One validated snapshot is published.
use std::sync::Arc;

use serde::Serialize;
use serde_json::json;
use serde_yaml_ng::Value;

use crate::common::config::AppConfig;
use crate::common::errors::{HarnessError, Result};
use crate::llm::backend::ResolvedLocalBackend;

use super::state::AppState;
use super::web_search::Limits;

pub const RELOADABLE: [&str; 29] = [
    "api.rate_limit.max_requests",
    "api.rate_limit.window_seconds",
    "api.harness_loop_rate_limit.max_requests",
    "api.harness_loop_rate_limit.window_seconds",
    "api.harness_loop_rate_limit.max_tokens",
    "loop.max_turns",
    "loop.max_total_completion_tokens",
    "loop.max_failures",
    "loop.cooldown_ms",
    "web.response_bytes",
    "web.pdf_response_bytes",
    "web.request_seconds",
    "web.pages",
    "web.run_bytes",
    "web.run_seconds",
    "web.per_site_pages",
    "web.pace_ms",
    "web.cache_pages",
    "web.cache_bytes",
    "web.subqueries",
    "web.rounds",
    "web.evidence_tokens",
    "web.model_tokens",
    "web.total_tokens",
    "web.research_seconds",
    "web.synthesis_seconds",
    "web.stale_seconds",
    "web.chat_tool_calls",
    "web.carry_forward_sources",
];

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RateBudget {
    pub max_requests: usize,
    pub window_seconds: f64,
}

impl RateBudget {
    fn load(cfg: &AppConfig, prefix: &str, requests: u64, seconds: f64) -> Result<Self> {
        let max_requests = cfg.u64_in(&format!("{prefix}.max_requests"), requests, 1..=100_000)? as usize;
        let window_seconds = cfg.f64_in(&format!("{prefix}.window_seconds"), seconds, 0.001..=86400.0)?;
        Ok(Self {
            max_requests,
            window_seconds,
        })
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RuntimeLimits {
    pub revision: u64,
    pub api: RateBudget,
    pub loop_rate: RateBudget,
    pub loop_max_tokens: u64,
    pub loop_limits: LoopLimits,
    pub web: Limits,
}

/// Server-side `/loop` runner bounds (`loop.*`). An explicit `0` marks
/// "unlimited" for the turn and aggregate-token caps; a missing key is the
/// shipped value (#1225). The console reads these from `/api/status`.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct LoopLimits {
    pub max_turns: u64,
    pub max_total_completion_tokens: u64,
    pub max_failures: u64,
    pub cooldown_ms: u64,
}

pub const LOOP_UNBOUNDED_WARNING: &str = "Configured /loop budgets are unlimited: loop.max_turns and loop.max_total_completion_tokens are both zero. Other stop conditions still apply. Set a finite cap in config.yaml and use Reload limits.";

impl LoopLimits {
    pub fn is_unbounded(&self) -> bool {
        self.max_turns == 0 && self.max_total_completion_tokens == 0
    }

    pub fn load(cfg: &AppConfig) -> Result<Self> {
        Ok(Self {
            // Every fallback is the shipped value: a home whose config.yaml
            // predates a key gets what a new home gets, never an unlimited run
            // (#1225). Only an explicit 0 lifts the turn or token cap.
            max_turns: cfg.u64_in("loop.max_turns", 200, 0..=1_000_000)?,
            max_total_completion_tokens: cfg.u64_in("loop.max_total_completion_tokens", 200_000, 0..=100_000_000)?,
            max_failures: cfg.u64_in("loop.max_failures", 5, 1..=100)?,
            cooldown_ms: cfg.u64_in("loop.cooldown_ms", 2000, 0..=300_000)?,
        })
    }
}

/// What the selected model holds the web budget and reply to while a tuning
/// is active, so a reload checks the budget chat will actually use.
#[derive(Debug, Clone, Copy)]
pub struct TunedBudget {
    pub web_ceiling: u64,
    pub window: Option<u64>,
    pub max_tokens: u64,
}

impl RuntimeLimits {
    /// `tuned` is `None` at startup (no tuning yet): the budget is checked at
    /// the 32768-window cap and the configured reply.
    pub fn load(cfg: &AppConfig, backend: &ResolvedLocalBackend, tuned: Option<TunedBudget>) -> Result<Self> {
        let key = "api.harness_loop_rate_limit.max_tokens";
        let cap = match cfg.u64_in(key, 4096, 0..=u64::MAX)? {
            0 => 2048,
            n => n,
        };
        let web = Limits::load(cfg)?;
        // Startup and every reload pass through here, so a web budget that cannot
        // hold a usable chat prompt is reported where the operator changed it.
        let configured_reply =
            cfg.u64_strict("models.local_llm.max_tokens", super::compaction::DEFAULT_REPLY_TOKENS)?;
        let (ceiling, window, reply) = match tuned {
            Some(tuned) => (tuned.web_ceiling, tuned.window, tuned.max_tokens),
            None => (super::compaction::web_total_cap(None), None, configured_reply),
        };
        let reservation = super::compaction::reply_reservation(backend, reply);
        let tool_tokens = super::chat_web::offered_tool_tokens(super::sessions::GoalWebMode::All, web.typed_selection);
        if let Some(warning) = super::compaction::configured_web_budget_warning(
            web.total_tokens,
            ceiling,
            window,
            reservation,
            tool_tokens,
        ) {
            tracing::warn!("{warning}");
        }
        Ok(Self {
            revision: 0,
            api: RateBudget::load(cfg, "api.rate_limit", 300, 240.0)?,
            loop_rate: RateBudget::load(cfg, "api.harness_loop_rate_limit", 34, 500.0)?,
            loop_max_tokens: super::validate_reply_budget(key, cap, backend)?,
            loop_limits: LoopLimits::load(cfg)?,
            web,
        })
    }
}

fn remove_path(value: &mut Value, path: &[&str]) {
    let Some(map) = value.as_mapping_mut() else { return };
    let key = Value::String(path[0].into());
    if path.len() == 1 {
        map.remove(&key);
    } else if let Some(child) = map.get_mut(&key) {
        remove_path(child, &path[1..]);
        if child.as_mapping().is_some_and(|m| m.is_empty()) {
            map.remove(&key);
        }
    }
}

fn restart_fields(cfg: &AppConfig) -> Value {
    let mut raw = cfg.raw.clone();
    for key in RELOADABLE {
        remove_path(&mut raw, &key.split('.').collect::<Vec<_>>());
    }
    raw
}

fn candidate(state: &AppState) -> Result<RuntimeLimits> {
    let cfg = AppConfig::load(&state.cfg.path)?;
    if restart_fields(&cfg) != restart_fields(&state.cfg) {
        return Err(HarnessError::new(
            "CONFIG_RESTART_REQUIRED",
            "restart-only settings changed; no limits were reloaded",
        ));
    }
    // A reload checks the budget the selected model will use: a tuning lowers
    // the reply and may raise the web ceiling for a verified larger window.
    let model = state.current_model();
    let tuned = state.tuning_for(&model).map(|_| TunedBudget {
        web_ceiling: state.web_total_ceiling(&model),
        window: state.verified_window(&model),
        max_tokens: state.chat_max_tokens(&model),
    });
    RuntimeLimits::load(&cfg, &state.backend, tuned)
}

pub async fn reload(state: Arc<AppState>, source: &'static str) -> Result<serde_json::Value> {
    // The reload's web-budget check uses the verified window, so read it now.
    state.verify_window(&state.current_model()).await;
    tokio::task::spawn_blocking(move || {
        // Serializes validation and publication, including concurrent SIGHUP/HTTP.
        let mut current = state
            .runtime
            .write()
            .map_err(|_| HarnessError::new("CONFIG_RELOAD_FAILED", "limits unavailable"))?;
        let mut next = match candidate(&state) {
            Ok(next) => next,
            Err(error) => {
                let code = if error.code == "CONFIG_RESTART_REQUIRED" {
                    "CONFIG_RESTART_REQUIRED"
                } else {
                    "CONFIG_RELOAD_INVALID"
                };
                state
                    .audit
                    .log(json!({"event":"config_reload_refused", "source":source, "code":code}));
                // YAML parser errors may contain file content. Never echo them.
                return Err(HarnessError::new(
                    code,
                    if code == "CONFIG_RESTART_REQUIRED" {
                        "restart-only or unknown settings changed; restore those settings or restart. All running limits were preserved"
                    } else {
                        "config.yaml contains invalid YAML or limits, or cannot be read; all running limits were preserved"
                    },
                ));
            }
        };
        next.revision = current.revision;
        let changed = next != **current;
        if changed {
            next.revision = current.revision.saturating_add(1);
        }
        let result = json!({"ok":true, "changed":changed, "limits":next, "reloadable":RELOADABLE});
        let became_unbounded = !current.loop_limits.is_unbounded() && next.loop_limits.is_unbounded();
        *current = Arc::new(next);
        if became_unbounded {
            tracing::warn!("{LOOP_UNBOUNDED_WARNING}");
            state.audit.log(json!({"event":"loop_budgets_unlimited"}));
        }
        state
            .audit
            .log(json!({"event":"config_reloaded", "source":source, "revision":current.revision, "changed":changed}));
        Ok(result)
    })
    .await
    .map_err(|_| HarnessError::new("CONFIG_RELOAD_FAILED", "reload worker failed"))?
}

/// Installed only by process entrypoints, never by in-process app fixtures.
#[cfg(unix)]
pub fn install_sighup(state: &Arc<AppState>) -> Result<tokio::task::JoinHandle<()>> {
    let mut signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let state = Arc::downgrade(state);
    Ok(tokio::spawn(async move {
        while signal.recv().await.is_some() {
            let Some(state) = state.upgrade() else { break };
            if let Err(error) = reload(state, "sighup").await {
                tracing::warn!(code = %error.code, "configuration reload refused; previous limits retained");
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_unbounded_requires_both_budgets_to_be_zero() {
        for (max_turns, max_total_completion_tokens, expected) in
            [(0, 0, true), (0, 100, false), (5, 0, false), (5, 100, false)]
        {
            let limits = LoopLimits {
                max_turns,
                max_total_completion_tokens,
                max_failures: 2,
                cooldown_ms: 2000,
            };
            assert_eq!(limits.is_unbounded(), expected);
        }
        for key in ["loop.max_turns", "loop.max_total_completion_tokens"] {
            assert!(LOOP_UNBOUNDED_WARNING.contains(key));
        }
    }

    #[test]
    fn snapshots_share_fetch_capacity_cancellation_and_mutation_locks() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::from_str("{}", &dir.path().join("config.yaml")).unwrap();
        let first = super::super::web_search::WebTool::new(dir.path(), &cfg).unwrap();
        let mut second = first.clone();
        second.limits.response_bytes = 1024;
        assert_ne!(first.limits.response_bytes, second.limits.response_bytes);
        let _permits = first.permits.try_acquire_many(first.limits.concurrency as u32).unwrap();
        assert!(
            second.permits.try_acquire().is_err(),
            "reload must not double the fetch capacity"
        );
        let _mutation = first.mutation.lock().unwrap();
        assert!(second.mutation.try_lock().is_err());
        let lease = first.research.start("local").unwrap();
        assert!(second.research.start("local").is_err());
        assert!(second.research.cancel("local").unwrap());
        assert!(lease.token.is_cancelled());
        drop(lease);
        assert!(second.research.start("local").is_ok());
    }

    #[test]
    fn loop_limits_load_defaults_and_reject_invalid_values() {
        let parse = |text: &str| AppConfig::from_str(text, std::path::Path::new("fixture.yaml")).unwrap();
        let defaults = LoopLimits::load(&parse("{}")).unwrap();
        assert!(
            !defaults.is_unbounded(),
            "absent keys are finite, not unlimited (#1225)"
        );
        assert_eq!(
            defaults,
            LoopLimits {
                max_turns: 200,
                max_total_completion_tokens: 200_000,
                max_failures: 5,
                cooldown_ms: 2000,
            }
        );
        // A home without the keys gets exactly what a new home is seeded with.
        let shipped = AppConfig::from_str(
            include_str!("../../assets/config.default.yaml"),
            std::path::Path::new("config.default.yaml"),
        )
        .unwrap();
        assert_eq!(
            defaults,
            LoopLimits::load(&shipped).unwrap(),
            "fallbacks match the shipped loop.*"
        );
        let raised = LoopLimits::load(&parse(
            "loop: {max_turns: 0, max_total_completion_tokens: 0, max_failures: 5, cooldown_ms: 500}",
        ))
        .unwrap();
        assert_eq!(raised.max_turns, 0, "0 marks unlimited turns");
        assert_eq!(raised.max_total_completion_tokens, 0, "0 marks unlimited tokens");
        assert_eq!(raised.max_failures, 5);
        assert_eq!(raised.cooldown_ms, 500);
        for text in [
            "loop: {max_turns: -1}",
            "loop: {max_turns: 1000001}",
            "loop: {max_turns: '5'}",
            "loop: {max_total_completion_tokens: -1}",
            "loop: {max_failures: 0}",
            "loop: {max_failures: 101}",
            "loop: {cooldown_ms: 300001}",
            "loop: {cooldown_ms: true}",
        ] {
            assert!(LoopLimits::load(&parse(text)).is_err(), "{text}");
        }
    }

    #[test]
    fn reload_list_is_exact_and_rate_limits_reject_invalid_types() {
        let parse = |text: &str| AppConfig::from_str(text, std::path::Path::new("config.yaml")).unwrap();
        let initial = parse("web: {pages: 2, concurrency: 2}\nauth: {enabled: true}");
        let edited =
            parse("web: {pages: 3, concurrency: 2}\nauth: {enabled: true}\napi: {rate_limit: {max_requests: 10}}");
        assert_eq!(restart_fields(&initial), restart_fields(&edited));
        for text in [
            "web: {concurrency: 3}",
            "auth: {enabled: false}",
            "web: {pages: 3, arbitrary: 1}",
        ] {
            assert_ne!(restart_fields(&initial), restart_fields(&parse(text)));
        }
        for value in [".nan", ".inf", "0", "-1", "86401", "'60'", "null"] {
            let cfg = parse(&format!("api: {{rate_limit: {{window_seconds: {value}}}}}"));
            assert!(RateBudget::load(&cfg, "api.rate_limit", 60, 60.0).is_err());
        }
        for value in ["0", "-1", "100001", "'1'", "true", "null"] {
            let cfg = parse(&format!("api: {{rate_limit: {{max_requests: {value}}}}}"));
            assert!(RateBudget::load(&cfg, "api.rate_limit", 60, 60.0).is_err());
        }
    }
}
