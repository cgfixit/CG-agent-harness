//! Shared application state for the console.

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::common::audit::Audit;
use crate::common::auth_store::AuthManager;
use crate::common::config::{AppConfig, SharedConfig};
use crate::common::errors::{HarnessError, Result};
use crate::common::home::{HarnessSettings, Home};
use crate::common::ratelimit::RateLimiter;
use crate::llm::backend::ResolvedLocalBackend;
use crate::llm::cloud_chat::CloudChat;
use crate::llm::openai_chat::ChatClient;

use super::attachments::AttachmentStore;
use super::generation_gate::GenerationGate;
use super::mcp::McpRuntime;
use super::memory_notes::MemoryNotes;
use super::sessions::SessionStore;
use super::structured_memory::StructuredMemoryStore;
use super::web_search::WebTool;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub const HARNESS_LOOP_TOOL: &str = "harness_loop";
pub const AGENT_RUN_TOOL: &str = "agent_run";

pub fn auth_operation_concurrency(cfg: &AppConfig) -> Result<usize> {
    Ok(cfg.u64_in("auth.max_concurrent_operations", 1, 1..=4)? as usize)
}

/// `attachments.max_concurrent_uploads`: bound on upload bodies buffered at
/// once (each up to `MAX_REQUEST_BYTES`); the per-home byte quota is checked
/// only after a body is in memory, so this is what caps transient memory.
pub fn upload_concurrency(cfg: &AppConfig) -> Result<usize> {
    Ok(cfg.u64_in("attachments.max_concurrent_uploads", 2, 1..=8)? as usize)
}

/// `attachments.body_timeout_sec`: server-side deadline for reading one
/// upload body. It bounds how long a stalled client can hold an upload
/// permit; a body that does not arrive in time is refused and its permit
/// released.
pub fn upload_body_timeout(cfg: &AppConfig) -> Result<std::time::Duration> {
    Ok(std::time::Duration::from_secs(cfg.u64_in(
        "attachments.body_timeout_sec",
        360,
        5..=600,
    )?))
}

/// Longest a `/api/ps` window read may take (a turn may hold the generation gate).
const WINDOW_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Error code when the loaded window shrank below what a request was sized for.
pub const WINDOW_CHANGED: &str = "OLLAMA_WINDOW_CHANGED";

/// A tuned model whose window Ollama does not report even after a load.
fn unreported_window(model: &str) -> HarnessError {
    HarnessError::new(
        WINDOW_CHANGED,
        format!(
            "Ollama did not report the window {model} is loaded with, even after loading it; nothing was sent. \
             Check that Ollama is running, then send it again."
        ),
    )
}
/// How old a `/api/ps` read may be and still set a tuned model's caps.
/// [`AppState::verify_window`] takes a fresh one just before each use.
const VERIFIED_WINDOW_MAX_AGE_SEC: u64 = 10;

pub struct AppState {
    pub home: Home,
    pub cfg: SharedConfig,
    pub runtime: std::sync::RwLock<Arc<super::config_reload::RuntimeLimits>>,
    pub settings: Arc<Mutex<HarnessSettings>>,
    /// Orders settings writers (`panels::commit_setting`, `model_select`)
    /// across copy, save and publish, so `settings` is never held across the
    /// fsync'd save and readers never wait for one.
    pub settings_save: Mutex<()>,
    pub store: SessionStore,
    pub chat_owner: super::web_research::ResearchState,
    /// Native control shutdown/EOF, distinct from an owner's request cancellation.
    pub shutdown: CancellationToken,
    pub attachments: AttachmentStore,
    pub notes_corpus: crate::server::notes_corpus::NotesCorpus,
    /// Bundled manual index and live-state settings (restart-only).
    pub self_knowledge: crate::server::self_manual::SelfKnowledge,
    /// `/diag` config, last reads and staged excerpts (restart-only config).
    pub diag: crate::server::diag_reader::DiagState,
    pub notes_ingest_permits: Arc<tokio::sync::Semaphore>,
    pub backend: ResolvedLocalBackend,
    pub chat: ChatClient,
    pub cloud_chat: CloudChat,
    /// Account/provider consent for this server run; never persisted with settings.
    pub cloud_consents: Mutex<BTreeSet<(String, String)>>,
    pub audit: Audit,
    pub rate_limiter: RateLimiter,
    pub loop_rate_limiter: RateLimiter,
    pub loop_inflight: Mutex<HashSet<String>>,
    /// Server-side `/loop` runs that outlive the browser connection.
    pub loops: super::loop_runner::LoopManager,
    /// Chat turns waiting for the operator to confirm a composed fetch (#901).
    pub fetch_confirms: super::fetch_confirm::FetchConfirms,
    pub generation_gate: GenerationGate,
    pub agent_run_gate: GenerationGate,
    pub csrf_token: String,
    /// `HARNESS_HTML` (CSRF already substituted) split around every
    /// `CSP_NONCE_PLACEHOLDER` occurrence, so each request joins segments with a
    /// fresh nonce instead of re-scanning and reallocating the full ~130KB page.
    pub console_html_segments: Vec<String>,
    /// Snapshot of `CGAGENTHARNESS_API_KEY` at build time (tests inject it).
    pub api_key: Option<String>,
    pub key_file_sources: BTreeSet<String>,
    /// Test hook replacing the OS credential store. Compiled only with `test-support`.
    #[cfg(any(test, feature = "test-support"))]
    pub credential_store: Option<Arc<dyn crate::common::credential_store::CredentialStore>>,
    /// Startup migration warnings. Names and reasons only; never secret values.
    pub credential_warnings: Vec<String>,
    pub auth: Option<Arc<AuthManager>>,
    /// Limits concurrent memory-hard scrypt derivations for this app instance.
    pub auth_operation_permits: Arc<tokio::sync::Semaphore>,
    /// Limits attachment upload bodies held in memory at once.
    pub upload_permits: Arc<tokio::sync::Semaphore>,
    /// Deadline for reading one upload body while holding a permit.
    pub upload_body_timeout: std::time::Duration,
    pub web: WebTool,
    pub(super) web_observer: Option<super::web_observe::Sender>,
    pub mcp: McpRuntime,
    pub notes: MemoryNotes,
    /// Present only when `structured_memory.enabled` is the literal boolean true.
    pub structured_memory: Option<StructuredMemoryStore>,
    /// Home-local administrator overrides for structured-memory sub-gates.
    pub structured_gates: Mutex<crate::server::structured_memory::OperatorGates>,
    /// Orders gate writers (`routes::structured_memory::commit_gates`) across
    /// copy, save and publish, so `structured_gates` is never held across the
    /// fsync'd save and readers (every chat reply) never wait for one.
    pub structured_gates_save: Mutex<()>,
    /// Test hook: when set, replaces the closed tool allowlists (empty = deny all).
    /// Compiled only with `test-support`.
    #[cfg(any(test, feature = "test-support"))]
    pub tool_allowlist_override: Option<BTreeSet<String>>,
    /// Test hook for MCP only. Independent of `tool_allowlist_override`.
    #[cfg(any(test, feature = "test-support"))]
    pub mcp_tool_allowlist_override: Option<BTreeSet<String>>,
    /// The only server -> agentic edge (a child process).
    pub shim: crate::shim::ShimContext,
    /// Detached `/browse` tasks (`/api/browser/jobs`); memory only.
    pub browser_jobs: Arc<crate::server::browser_jobs::BrowserJobs>,
    /// Detached real-repo runs (`/api/agent/jobs`).
    pub jobs: crate::server::agent_jobs::JobStore,
    /// Persisted recurring agent jobs (`/api/agent/schedules`).
    pub schedules: crate::server::agent_schedules::ScheduleStore,
    /// Append-only inference ledger (`logging.spend_file`).
    pub spend_file: PathBuf,
    /// `logging.request_log`: one structured tracing line per request.
    pub request_log: bool,
    /// Idle auto-consolidator. Feature-off never spawns a worker.
    pub auto_consolidation: crate::server::structured_memory_auto::AutoConsolidationControl,
    /// Bounded volatile completion inputs. Only proposals are persisted automatically.
    pub memory_suggestions: crate::server::structured_memory_suggest::Suggestions,
    /// Native Ollama pull/inventory (loopback only; independent of chat generation).
    pub ollama: OllamaControl,
    /// `models.local_llm.auto_tune` result for one model; read through the
    /// accessors below, which ignore it for any other model.
    pub tuning: Mutex<Option<Arc<crate::server::model_limits::Tuning>>>,
    /// Passive collectors for `GET /api/netconnect`. Fixed at startup.
    ///
    /// [`crate::server::build_app`] stores [`crate::netconnect::tools::PassiveSources::live`].
    /// Tests pass fixtures only through [`crate::server::build_app_with_sources`].
    /// No route, slash command, reload, or config key replaces this value.
    /// Any runtime path that does needs a policy review.
    pub(crate) netconnect_sources: crate::netconnect::tools::PassiveSources,
    /// `netconnect.rate_limit_per_min`, shared by every `GET /api/netconnect/diag`.
    pub(crate) netconnect_rate: crate::netconnect::RateBucket,
}

/// Single-flight native Ollama pull plus a short-lived tags cache.
pub struct OllamaControl {
    pub pull_gate: GenerationGate,
    pull_abort: Mutex<Option<CancellationToken>>,
    cache: Mutex<Option<(Instant, Value)>>,
    /// Last loaded window read from `/api/ps`: when, for which model, and size
    /// (`None` when that read failed or did not report one).
    window: Mutex<Option<(Instant, String, Option<u64>)>>,
}

impl Default for OllamaControl {
    fn default() -> Self {
        Self::new()
    }
}

impl OllamaControl {
    pub fn new() -> Self {
        Self {
            pull_gate: GenerationGate::new(),
            pull_abort: Mutex::new(None),
            cache: Mutex::new(None),
            window: Mutex::new(None),
        }
    }

    /// `Some` while a read for `model` is fresh, including a failed one.
    pub fn cached_window(&self, model: &str, max_age_sec: u64) -> Option<Option<u64>> {
        let window = self.window.lock().unwrap_or_else(|p| p.into_inner());
        let (at, cached, size) = window.as_ref()?;
        (cached == model && at.elapsed().as_secs() < max_age_sec).then_some(*size)
    }

    pub fn store_window(&self, model: &str, size: Option<u64>) {
        *self.window.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), model.to_string(), size));
    }

    pub fn register_pull(&self, token: CancellationToken) {
        *self.pull_abort.lock().unwrap_or_else(|p| p.into_inner()) = Some(token);
    }

    pub fn abort_pull(&self) -> bool {
        match self.pull_abort.lock().unwrap_or_else(|p| p.into_inner()).take() {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    pub fn cached_inventory(&self, max_age_sec: u64) -> Option<Value> {
        let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let (at, value) = cache.as_ref()?;
        if at.elapsed().as_secs() < max_age_sec {
            Some(value.clone())
        } else {
            None
        }
    }

    pub fn store_inventory(&self, value: Value) {
        *self.cache.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), value));
    }

    pub fn invalidate_inventory(&self) {
        *self.cache.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

impl AppState {
    /// The live-state block for a local chat turn or preview, or `None` when
    /// `diagnostics.live_state` is off. Every field comes from state already in
    /// memory; the soul is checked for presence only, never read here.
    pub fn live_state_block(
        &self,
        model: &str,
        web_enabled: bool,
        web_mode: super::sessions::GoalWebMode,
        style: Option<&str>,
        soul_enabled: bool,
        session_id: Option<&str>,
    ) -> Option<String> {
        if !self.self_knowledge.config.live_state {
            return None;
        }
        let provider = self.provider_for(model);
        let home = self.home.root.display().to_string();
        // The home is operator-set; one with a parent component reports the persona absent.
        let soul_present =
            crate::common::refuse_parent_components(&self.home.soul_path()).is_some_and(|soul| soul.is_file());
        Some(super::live_state::render(&super::live_state::LiveState {
            model,
            provider: &provider,
            web_enabled,
            web_mode: web_mode.as_str(),
            agentic_enabled: self.cfg.flag_is_true("agentic.enabled"),
            structured_memory_open: self.structured_memory.is_some(),
            mcp_enabled: self.cfg.flag_is_true("mcp.enabled"),
            netconnect_enabled: self.cfg.flag_is_true("netconnect.enabled"),
            style,
            soul_enabled,
            soul_present,
            session_id,
            home: &home,
        }))
    }

    pub fn runtime_limits(&self) -> Arc<super::config_reload::RuntimeLimits> {
        self.runtime.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// One web operation keeps its limits while sharing cancellation, fetch
    /// permits and cache/policy mutation locks with every other snapshot.
    pub fn web_snapshot(&self) -> WebTool {
        let mut web = self.web.clone();
        web.limits = self.model_web_limits(&self.current_model(), self.runtime_limits().web.clone());
        web
    }

    pub fn tuning_for(&self, model: &str) -> Option<Arc<crate::server::model_limits::Tuning>> {
        self.tuning
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .filter(|tuning| tuning.model == model)
            .cloned()
    }

    /// Install (or clear) the auto-tuned limits and the matching chat deadline.
    pub fn set_tuning(&self, tuning: Option<crate::server::model_limits::Tuning>) {
        let deadline = tuning
            .as_ref()
            .and_then(|t| t.timeout_sec.map(|seconds| (t.model.clone(), seconds as f64)));
        *self.tuning.lock().unwrap_or_else(|p| p.into_inner()) = tuning.map(Arc::new);
        self.chat.set_timeout_override(deadline);
    }

    /// `web` (the live snapshot), lowered to `model`'s tuning, with
    /// `web.total_tokens` held at the cap for its measured window (32000 when
    /// none is measured).
    pub fn model_web_limits(&self, model: &str, mut web: super::web_search::Limits) -> super::web_search::Limits {
        let tuning = self.tuning_for(model);
        if let Some(tuning) = &tuning {
            tuning.apply_web(&mut web);
        }
        web.total_tokens = web
            .total_tokens
            .min(super::compaction::web_total_cap(self.verified_window(model)));
        web
    }

    /// The context window Ollama has `model` loaded with, read from `/api/ps`
    /// and cached for the inventory refresh interval. `None` when unknown (not
    /// loaded, not reported, not a loopback Ollama endpoint); a read that
    /// cannot run never blocks a turn. A failed read is cached too, so an
    /// endpoint without `/api/ps` is not probed (up to the inventory timeout)
    /// on every turn.
    pub async fn live_window(&self, model: &str) -> Option<u64> {
        let refresh = self.cfg.limit("models.local_llm.inventory.refresh_sec");
        if let Some(window) = self.ollama.cached_window(model, refresh) {
            return window;
        }
        self.probe_window(model).await
    }

    /// Before a turn, research run, reload or profile sizes its limits: re-read
    /// `/api/ps` now, ignoring the cache, when `model` has a tuning (its caps
    /// follow the verified window). Untuned, the caps are the defaults and
    /// nothing is read. Read-only: a model Ollama does not report loaded gets
    /// the defaults here, and [`Self::ensure_window_allows`] loads it later,
    /// under the caller's generation gate.
    pub async fn verify_window(&self, model: &str) {
        if self.tuning_for(model).is_some() {
            self.probe_window_state(model).await;
        }
    }

    /// Just before a model call on a tuned `model`, whose limits follow the
    /// verified window: re-read `/api/ps` and refuse the call if the window
    /// Ollama reports no longer allows `prompt_limit` and `web_total`, so a
    /// restart with a different window mid-turn cannot truncate the prompt.
    /// Callers hold the generation gate, so a model Ollama reports not loaded
    /// (a restart, a keep_alive expiry) is loaded here with the bounded warmup
    /// request and read again: the check uses the window it will actually serve.
    /// A tuned model's window was measured, so one Ollama still does not report
    /// is refused too, not treated as the 32768 defaults.
    /// Only a call sized without tuning and within the default caps skips the read.
    pub async fn ensure_window_allows(
        &self,
        model: &str,
        prompt_limit: u64,
        web_total: u64,
        sized_tuned: bool,
    ) -> Result<()> {
        let within_defaults =
            prompt_limit <= super::compaction::prompt_cap(None) && web_total <= super::compaction::web_total_cap(None);
        if self.tuning_for(model).is_none() {
            // Tuning can be cleared mid-turn even for a window below the defaults.
            if !sized_tuned && within_defaults {
                return Ok(());
            }
            return match self.probe_window(model).await {
                Some(window)
                    if prompt_limit <= super::compaction::prompt_cap(Some(window))
                        && web_total <= super::compaction::web_total_cap(Some(window)) =>
                {
                    Ok(())
                }
                _ => Err(HarnessError::new(
                    WINDOW_CHANGED,
                    format!(
                        "{model} is no longer tuned for the window this request was sized for; nothing was sent. \
                         Send it again: limits now follow the default window."
                    ),
                )),
            };
        }
        if self.probe_window_state(model).await == crate::llm::ollama::LoadedWindow::NotLoaded {
            self.load_for_window(model, 0).await;
        }
        let Some(window) = self.verified_window(model) else {
            return Err(self.unreported_window_cause(model).await);
        };
        let window = Some(window);
        if prompt_limit <= super::compaction::prompt_cap(window)
            && web_total <= super::compaction::web_total_cap(window)
        {
            return Ok(());
        }
        Err(HarnessError::new(
            WINDOW_CHANGED,
            format!(
                "Ollama no longer reports {model} loaded with the window this request was sized for; nothing was sent. \
                 Send it again: limits now follow the window Ollama reports."
            ),
        ))
    }

    /// Under the caller's generation gate, before it sizes a call: load a tuned
    /// `model` that Ollama reports not loaded, then read the window it serves.
    /// `Ok(true)` when it loaded, so the caller recomputes limits it took before
    /// the gate. Without this, an absent model keeps the 30000 default cap, and a
    /// prompt that fits its tuned window is refused before anything wakes it. A
    /// load that leaves the window unreported is refused here, so the check
    /// before the model call does not run the same bounded load a second time.
    pub async fn load_if_absent(&self, model: &str, min_keep_alive_sec: u64) -> Result<bool> {
        if self.tuning_for(model).is_none() || self.verified_window(model).is_some() {
            return Ok(false);
        }
        if self.probe_window_state(model).await != crate::llm::ollama::LoadedWindow::NotLoaded {
            return Ok(false);
        }
        self.load_for_window(model, min_keep_alive_sec).await;
        match self.verified_window(model) {
            Some(_) => Ok(true),
            None => Err(self.unreported_window_cause(model).await),
        }
    }

    /// Load `model` with the bounded warmup request, then read its window.
    async fn load_for_window(&self, model: &str, min_keep_alive_sec: u64) {
        let Some(native) = crate::llm::ollama::native_base_url(&self.chat.base_url) else {
            return;
        };
        let keep_alive = self
            .cfg
            .limit("models.local_llm.warmup.keep_alive_sec")
            .max(min_keep_alive_sec)
            .min(3600);
        let timeout = Duration::from_secs(self.cfg.limit("models.local_llm.warmup.timeout_sec"));
        // Ollama forwards a load of an alias of a cloud model to its remote host.
        let Ok(limits) = crate::llm::inventory::InventoryLimits::from_config(&self.cfg) else {
            return;
        };
        if crate::llm::ollama::refuse_remote_model(&native, model, limits, &self.chat.api_key)
            .await
            .is_err()
        {
            return;
        }
        if crate::llm::ollama::load_model(&native, model, keep_alive, timeout, &self.chat.api_key).await {
            self.probe_window_state(model).await;
        }
    }

    /// Why a tuned model's window is unreported. A stopped or restarting
    /// Ollama fails `/api/ps` before the chat request can name the outage, so
    /// the `/api/show` read every local request makes runs here first: its
    /// refusal carries the connect error or 502–504 status that a server
    /// `/loop` waits out (`loop_runner::model_server_outage`). Otherwise the
    /// window is unreported by a server that answers, which stays the turn's
    /// own failure.
    async fn unreported_window_cause(&self, model: &str) -> HarnessError {
        let show = match (
            crate::llm::ollama::native_base_url(&self.chat.base_url),
            crate::llm::inventory::InventoryLimits::from_config(&self.cfg),
        ) {
            (Some(native), Ok(limits)) => {
                crate::llm::ollama::refuse_remote_model(&native, model, limits, &self.chat.api_key).await
            }
            _ => Ok(()),
        };
        show.err().unwrap_or_else(|| unreported_window(model))
    }

    /// One bounded `/api/ps` read for `model`, cached (failures too).
    async fn probe_window(&self, model: &str) -> Option<u64> {
        match self.probe_window_state(model).await {
            crate::llm::ollama::LoadedWindow::Loaded(window) => Some(window),
            _ => None,
        }
    }

    async fn probe_window_state(&self, model: &str) -> crate::llm::ollama::LoadedWindow {
        use crate::llm::ollama::LoadedWindow;
        let Some(native) = crate::llm::ollama::native_base_url(&self.chat.base_url) else {
            return LoadedWindow::Unknown;
        };
        let Ok(mut limits) = crate::llm::inventory::InventoryLimits::from_config(&self.cfg) else {
            return LoadedWindow::Unknown;
        };
        // A turn may hold the generation gate here: a loopback /api/ps answers in
        // milliseconds, so a slow one is skipped (and cached) rather than waited on.
        limits.timeout = limits.timeout.min(WINDOW_PROBE_TIMEOUT);
        let state = crate::llm::ollama::loaded_window_state(&native, model, limits, &self.chat.api_key).await;
        let window = match state {
            LoadedWindow::Loaded(window) => Some(window),
            _ => None,
        };
        self.ollama.store_window(model, window);
        state
    }

    /// The window a tuned model's caps follow: the smaller of the one `auto_tune`
    /// measured and a `/api/ps` read from the last few seconds
    /// ([`Self::verify_window`]), so a restart with a smaller window shrinks
    /// them. An unloaded model, an unanswered or old read give `None`: the
    /// 32768-window defaults.
    pub fn verified_window(&self, model: &str) -> Option<u64> {
        let tuned = self.tuning_for(model)?.window;
        let live = self
            .ollama
            .cached_window(model, VERIFIED_WINDOW_MAX_AGE_SEC)
            .flatten()?;
        Some(tuned.min(live))
    }

    /// The prompt cap for `model`: 30000 scaled to its verified window.
    pub fn prompt_cap(&self, model: &str) -> u64 {
        super::compaction::prompt_cap(self.verified_window(model))
    }

    /// The most `chat.compact_prompt_tokens` can be for `model`, whatever is
    /// configured: its prompt cap, lowered to a tuned compaction budget when
    /// the tuning tightens (a window below 32768).
    pub fn compact_ceiling(&self, model: &str) -> u64 {
        let cap = self.prompt_cap(model);
        self.tuning_for(model)
            .filter(|tuning| tuning.tightens())
            .map_or(cap, |tuning| cap.min(tuning.compact_prompt_tokens))
    }

    /// The most `web.total_tokens` can be for `model`, whatever is configured:
    /// its window cap (like [`Self::prompt_cap`]), lowered to a tuned budget
    /// when the tuning tightens (a window below 32768).
    pub fn web_total_ceiling(&self, model: &str) -> u64 {
        let cap = super::compaction::web_total_cap(self.verified_window(model));
        self.tuning_for(model)
            .filter(|tuning| tuning.tightens())
            .and_then(|tuning| tuning.web.as_ref().map(|web| web.total_tokens))
            .map_or(cap, |budget| cap.min(budget))
    }

    /// `models.local_llm.max_tokens`, lowered to `model`'s tuning when its
    /// window is smaller than the 32768 the shipped budgets were sized for
    /// (`Tuning::tightens`). Startup refuses a malformed value, so the default
    /// stands only for a missing key.
    pub fn chat_max_tokens(&self, model: &str) -> u64 {
        let configured = self
            .cfg
            .u64_or("models.local_llm.max_tokens", super::compaction::DEFAULT_REPLY_TOKENS);
        self.tuning_for(model)
            .filter(|tuning| tuning.tightens())
            .map_or(configured, |tuning| configured.min(tuning.max_tokens))
    }

    /// `chat.compact_prompt_tokens`, lowered to `model`'s tuning, then scaled
    /// up to a larger verified window unless `chat.compact_follow_window` is
    /// literally false ([`super::model_limits::window_trigger`]). `reply` is the
    /// turn's reply budget, which the trigger counts. Startup refuses a
    /// malformed value, so the default stands only for a missing key.
    pub fn compact_prompt_tokens(&self, model: &str, reply: u64) -> u64 {
        let configured = self
            .cfg
            .u64_or("chat.compact_prompt_tokens", super::compaction::DEFAULT_PROMPT_TOKENS);
        let Some(tuning) = self.tuning_for(model) else {
            return configured;
        };
        // Only a window below 32768 tightens the configured trigger; at or
        // above it, the value startup held to the prompt cap stands.
        let tightened = if tuning.tightens() {
            configured.min(tuning.compact_prompt_tokens)
        } else {
            configured
        };
        if self.cfg.bool_opt("chat.compact_follow_window") == Some(false) {
            return tightened;
        }
        // The tuning proposed its trigger for the window it measured. The
        // verified window is never larger: a reload at a smaller one scales that
        // proposal down with it, and an unknown one keeps the 32768 defaults.
        let window = self.verified_window(model).unwrap_or(super::model_limits::TUNED_WINDOW);
        let measured = tuning.window.clamp(1, super::compaction::MAX_WINDOW);
        let proposed = tuning.compact_prompt_tokens * window.min(measured) / measured;
        // A configured value that reaches the tuning's own proposal was sized
        // for the measured window (an operator who raised it as the profile
        // advises), so it follows a smaller window down too. A value below the
        // proposal is the operator's own choice and stands.
        // A value the operator raised above the proposal at such a window
        // follows a smaller verified window down from itself, not from the
        // proposal, so it is not pulled back to the proposal while the window
        // is the measured one.
        let follows = if tuning.tightens() {
            proposed
        } else {
            // Held to the measured window's cap before it is scaled: startup
            // accepts any unsigned value here, and an uncapped one overflows.
            let raised = configured.min(super::compaction::prompt_cap(Some(measured)));
            proposed.max(raised * window.min(measured) / measured)
        };
        let tightened = if configured >= tuning.compact_prompt_tokens {
            tightened.min(follows)
        } else {
            tightened
        };
        super::model_limits::window_trigger(
            tightened,
            proposed,
            window,
            self.prompt_cap(model),
            reply,
            tuning.speed.as_ref(),
            self.cfg.limit("chat.compact_max_prefill_sec"),
        )
    }

    /// True when tuning found `model` cannot take web tools (none declared, or
    /// no web-chat prompt fits its window): chat then sends it no tools.
    pub fn chat_tools_unsupported(&self, model: &str) -> bool {
        self.tuning_for(model).is_some_and(|tuning| tuning.tools_off)
    }

    pub fn current_model(&self) -> String {
        let selected = self
            .settings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .selected_model
            .clone();
        if selected.trim().is_empty() {
            self.backend.model.clone()
        } else {
            selected
        }
    }

    pub fn current_provider(&self) -> String {
        self.provider_for(&self.current_model())
    }

    /// Memory generation stays on the local client even when chat selects cloud.
    pub fn local_memory_model_for(&self, selected: &str) -> String {
        if selected.trim().is_empty()
            || self.cloud_chat.is_cloud_selection(selected)
            || crate::llm::ollama::cloud_tag(selected)
        {
            self.backend.model.clone()
        } else {
            selected.to_string()
        }
    }

    pub fn local_memory_model(&self) -> String {
        self.local_memory_model_for(&self.current_model())
    }

    pub fn provider_for(&self, model: &str) -> String {
        self.cloud_chat
            .provider_name(model)
            .unwrap_or(&self.backend.provider)
            .to_string()
    }

    pub fn chat_timeout_sec(&self, model: &str) -> f64 {
        if self.cloud_chat.is_cloud_selection(model) {
            self.cloud_chat.timeout_sec(model)
        } else {
            self.chat.timeout_for(model)
        }
    }

    /// The deadline for a whole web-enabled chat turn on `model`: its per-call
    /// timeout plus the tool-round allowance `model_limits::web_turn_deadline_sec`
    /// derives from the measured speed, when `auto_tune` has one.
    pub fn web_turn_deadline_sec(&self, model: &str, limits: &super::web_search::Limits) -> f64 {
        let speed = self.tuning_for(model).and_then(|tuning| tuning.speed.clone());
        super::model_limits::web_turn_deadline_sec(self.chat_timeout_sec(model), speed.as_ref(), limits)
    }

    pub fn abort_chat(&self) {
        self.chat.abort_in_flight();
        self.cloud_chat.abort_in_flight();
    }

    pub fn abort_ollama_pull(&self) -> bool {
        self.ollama.abort_pull()
    }

    pub fn loop_tool_allowlist(&self) -> BTreeSet<String> {
        self.tool_allowlist_test_override()
            .unwrap_or_else(|| [HARNESS_LOOP_TOOL.to_string()].into_iter().collect())
    }

    pub fn agent_run_tool_allowlist(&self) -> BTreeSet<String> {
        self.tool_allowlist_test_override()
            .unwrap_or_else(|| [AGENT_RUN_TOOL.to_string()].into_iter().collect())
    }

    pub fn mcp_tool_allowlist(&self) -> BTreeSet<String> {
        self.mcp_tool_allowlist_test_override()
            .unwrap_or_else(|| self.mcp.broker_allowlist())
    }

    // Test seams. Release builds compile the `None` arms only, so no runtime
    // path can widen an allowlist or swap the credential store.
    #[cfg(any(test, feature = "test-support"))]
    fn tool_allowlist_test_override(&self) -> Option<BTreeSet<String>> {
        self.tool_allowlist_override.clone()
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn tool_allowlist_test_override(&self) -> Option<BTreeSet<String>> {
        None
    }

    #[cfg(any(test, feature = "test-support"))]
    fn mcp_tool_allowlist_test_override(&self) -> Option<BTreeSet<String>> {
        self.mcp_tool_allowlist_override.clone()
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn mcp_tool_allowlist_test_override(&self) -> Option<BTreeSet<String>> {
        None
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn credential_store_test_override(&self) -> Option<&dyn crate::common::credential_store::CredentialStore> {
        self.credential_store.as_deref()
    }

    #[cfg(not(any(test, feature = "test-support")))]
    pub fn credential_store_test_override(&self) -> Option<&dyn crate::common::credential_store::CredentialStore> {
        None
    }

    /// A session owns one loop turn for the lifetime of its handler.
    pub(super) fn claim_loop_inflight(&self, session_id: &str) -> Option<LoopClaim<'_>> {
        let mut claims = self.loop_inflight.lock().unwrap_or_else(|p| p.into_inner());
        if !claims.insert(session_id.to_string()) {
            return None;
        }
        Some(LoopClaim {
            claims: &self.loop_inflight,
            session_id: session_id.to_string(),
        })
    }
}

pub(super) struct LoopClaim<'a> {
    claims: &'a Mutex<HashSet<String>>,
    session_id: String,
}

impl Drop for LoopClaim<'_> {
    fn drop(&mut self) {
        self.claims
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.session_id);
    }
}

#[cfg(test)]
mod upload_concurrency_tests {
    use super::{upload_body_timeout, upload_concurrency};
    use crate::common::config::AppConfig;

    #[test]
    fn upload_body_timeout_is_configured_and_bounded() {
        for (raw, expected) in [("{}", Some(360)), ("attachments: {body_timeout_sec: 30}", Some(30))] {
            let cfg = AppConfig::from_str(raw, std::path::Path::new("fixture.yaml")).unwrap();
            assert_eq!(upload_body_timeout(&cfg).ok().map(|d| d.as_secs()), expected);
        }
        for raw in ["4", "601", "'60'"] {
            let cfg = AppConfig::from_str(
                &format!("attachments: {{body_timeout_sec: {raw}}}"),
                std::path::Path::new("fixture.yaml"),
            )
            .unwrap();
            assert!(upload_body_timeout(&cfg).is_err(), "raw={raw}");
        }
    }

    #[test]
    fn upload_cap_is_configured_and_bounded() {
        for (raw, expected) in [("{}", Some(2)), ("attachments: {max_concurrent_uploads: 4}", Some(4))] {
            let cfg = AppConfig::from_str(raw, std::path::Path::new("fixture.yaml")).unwrap();
            assert_eq!(upload_concurrency(&cfg).ok(), expected);
        }
        for raw in ["0", "9", "'2'"] {
            let cfg = AppConfig::from_str(
                &format!("attachments: {{max_concurrent_uploads: {raw}}}"),
                std::path::Path::new("fixture.yaml"),
            )
            .unwrap();
            assert!(upload_concurrency(&cfg).is_err(), "raw={raw}");
        }
    }
}
