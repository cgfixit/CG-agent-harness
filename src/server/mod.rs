//! The loopback HTTP console (`cgagentharness serve`).
//!
//! `build_app` is the test boundary (mirrors CyClaw's `create_app`): tests
//! pass a temp home, an optional config override and a mock model URL, and
//! get back the router plus the shared state. `serve_blocking` adds the
//! bind guard (loopback only), the port bounds and the port-in-use probe, and
//! stops on Ctrl-C or SIGTERM once queued audit lines have landed.

pub mod agent_jobs;
pub mod agent_policy;
pub mod agent_schedules;
pub mod attachment_index;
pub mod attachments;
pub mod browser_jobs;
mod chat_diag;
mod chat_web;
pub mod client;
pub mod compaction;
pub mod config_reload;
pub mod console;
#[cfg(unix)]
pub mod desktop;
pub mod diag_reader;
mod docx;
pub mod env_keys;
pub mod errors;
pub mod fetch_confirm;
pub mod generation_gate;
pub mod guards;
pub mod headers;
pub mod live_state;
pub mod loop_runner;
pub mod mcp;
pub mod mcp_keys;
pub mod mcp_server;
pub mod mcp_server_config;
pub mod memory_notes;
pub mod model_limits;
pub mod notes_corpus;
mod notification_outbox;
pub mod notifications;
pub mod passage_index;
pub mod prompts;
pub mod request_log;
pub mod retrieval;
mod retrieval_ranking;
pub mod routes;
pub mod schedule_time;
pub mod schemas;
pub mod self_manual;
pub mod session_export;
pub mod session_search;
pub mod sessions;
pub mod slash;
pub mod state;
pub mod structured_memory;
pub mod structured_memory_auto;
pub mod structured_memory_consolidate;
pub mod structured_memory_fts;
pub mod structured_memory_suggest;
pub mod style;
pub mod tool_inventory;
pub mod transport;
pub mod views;
mod web_capture;
mod web_charset;
mod web_command;
mod web_firecrawl;
mod web_google;
pub mod web_index;
pub mod web_intent;
pub mod web_ledger;
mod web_observe;
pub mod web_policy;
mod web_provider;
pub mod web_research;
pub mod web_run_budget;
pub mod web_search;
pub mod web_select;
mod web_tavily;
mod web_units;

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;

use crate::common::audit::Audit;
use crate::common::auth_store::AuthManager;
use crate::common::config::AppConfig;
use crate::common::errors::{HarnessError, Result};
use crate::common::home::{is_loopback_host, validate_port, HarnessSettings, Home, DEFAULT_HOST};
use crate::common::ratelimit::RateLimiter;
use crate::llm::backend::resolve_local_backend;
use crate::llm::cloud_chat::CloudChat;
use crate::llm::openai_chat::ChatClient;
use crate::shim::ShimContext;

use generation_gate::GenerationGate;
use mcp::McpRuntime;
use memory_notes::MemoryNotes;
use sessions::SessionStore;
use state::AppState;
use structured_memory::StructuredMemoryStore;
use web_search::WebTool;

pub const HOST_ENV: &str = "CGAGENTHARNESS_HARNESS_HOST";
pub const PORT_ENV: &str = "CGAGENTHARNESS_HARNESS_PORT";

// Deletion sweeps retain disabled accounts and the explicit local owner.
// Each store calls this after it has excluded concurrent upload commits.
fn storage_owners(manager: &AuthManager) -> BTreeSet<String> {
    let mut owners: BTreeSet<_> = manager.list_users().into_iter().map(|user| user.user_id).collect();
    owners.insert("local".into());
    owners
}

/// Audits a deleted-account sweep that left files behind, at start and after
/// an account deletion. Returns how many files it did remove.
fn audit_incomplete_sweep(audit: &Audit, event: &str, e: &HarnessError) -> usize {
    audit.log(serde_json::json!({
        "event": event,
        "code": e.code,
        "message": e.message,
        "details": e.details,
    }));
    e.details["removed"].as_u64().unwrap_or(0) as usize
}

fn validate_reply_budget(path: &str, value: u64, backend: &crate::llm::backend::ResolvedLocalBackend) -> Result<u64> {
    let maximum = compaction::MAX_REPLY_TOKENS / compaction::reply_reservation(backend, 1);
    if !(1..=maximum).contains(&value) {
        return Err(HarnessError::config(format!(
            "{path} must be from 1 to {maximum} to preserve prompt headroom; reasoning or non-Ollama backends reserve twice the reply ceiling"
        )));
    }
    Ok(value)
}

/// Options for `build_app`; everything optional except the home.
pub struct AppOptions {
    pub home: Home,
    /// Overrides the home's config.yaml when set (tests).
    pub config: Option<AppConfig>,
    /// Snapshot of the API key; `None` reads `CGAGENTHARNESS_API_KEY`.
    pub api_key: Option<String>,
    /// Names loaded from the saved store before runtime startup; no values retained here.
    pub key_file_sources: BTreeSet<String>,
    /// Test hook. `None` uses the OS credential store when the plaintext opt-in is off.
    #[cfg(any(test, feature = "test-support"))]
    pub credential_store: Option<Arc<dyn crate::common::credential_store::CredentialStore>>,
    /// Operator-facing migration warnings. Never secret values.
    pub credential_warnings: Vec<String>,
    /// Test hook: replace the closed tool allowlists (empty set = deny all).
    #[cfg(any(test, feature = "test-support"))]
    pub tool_allowlist_override: Option<BTreeSet<String>>,
    /// Test hook: replace the MCP broker allowlist only.
    #[cfg(any(test, feature = "test-support"))]
    pub mcp_tool_allowlist_override: Option<BTreeSet<String>>,
    /// Test hook: pin a hostname to an address for `/web` fetches and MCP SSE.
    #[cfg(any(test, feature = "test-support"))]
    pub web_test_resolve: Option<(String, SocketAddr)>,
    /// Test hook: additional exact hosts for multi-site fixtures.
    #[cfg(any(test, feature = "test-support"))]
    pub web_test_resolve_extra: Vec<(String, SocketAddr)>,
    /// Test hook: synthetic DNS answers that still pass `validate_addresses`.
    #[cfg(any(test, feature = "test-support"))]
    pub web_test_dns: Vec<(String, SocketAddr)>,
    /// Test hook: replace the public Google search URL with a fixture.
    #[cfg(any(test, feature = "test-support"))]
    pub web_test_public_search: Option<url::Url>,
    /// Test hook: replace the fixed Tavily endpoint with a fixture.
    #[cfg(any(test, feature = "test-support"))]
    pub web_test_tavily_search: Option<url::Url>,
    /// Test hook: the executable the shim spawns (tests run inside the test
    /// harness binary, whose `current_exe()` is not `cgagentharness`).
    #[cfg(any(test, feature = "test-support"))]
    pub shim_exe: Option<std::path::PathBuf>,
}

impl AppOptions {
    pub fn new(home: Home) -> Self {
        Self {
            home,
            config: None,
            api_key: None,
            key_file_sources: BTreeSet::new(),
            #[cfg(any(test, feature = "test-support"))]
            credential_store: None,
            credential_warnings: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            tool_allowlist_override: None,
            #[cfg(any(test, feature = "test-support"))]
            mcp_tool_allowlist_override: None,
            #[cfg(any(test, feature = "test-support"))]
            web_test_resolve: None,
            #[cfg(any(test, feature = "test-support"))]
            web_test_resolve_extra: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            web_test_dns: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            web_test_public_search: None,
            #[cfg(any(test, feature = "test-support"))]
            web_test_tavily_search: None,
            #[cfg(any(test, feature = "test-support"))]
            shim_exe: None,
        }
    }
}

pub async fn build_app(opts: AppOptions) -> Result<(Router, Arc<AppState>)> {
    build_app_with_sources(opts, crate::netconnect::tools::PassiveSources::live()).await
}

/// Build the loopback app with passive sources fixed for the process lifetime.
///
/// `sources` is stored once on [`AppState`] and is not replaced afterward.
/// [`build_app`] is the production caller and passes
/// [`crate::netconnect::tools::PassiveSources::live`].
/// No route, slash command, reload, or config key may supply a different value.
/// Any runtime path that replaces these sources needs a policy review.
pub async fn build_app_with_sources(
    opts: AppOptions,
    netconnect_sources: crate::netconnect::tools::PassiveSources,
) -> Result<(Router, Arc<AppState>)> {
    let home = opts.home;
    home.ensure_layout()?;
    let cfg = Arc::new(match opts.config {
        Some(c) => c,
        None => home.load_config()?,
    });
    let backend = resolve_local_backend(&cfg).await?;
    // Both keys are restart-only and `state.cfg` never changes, so the
    // per-request readers' `u64_or` default can only stand for a missing key.
    let reply_key = "models.local_llm.max_tokens";
    validate_reply_budget(
        reply_key,
        cfg.u64_strict(reply_key, compaction::DEFAULT_REPLY_TOKENS)?,
        &backend,
    )?;
    cfg.u64_strict("chat.compact_prompt_tokens", compaction::DEFAULT_PROMPT_TOKENS)?;
    let mut settings = HarnessSettings::load(&home)?;
    let store = SessionStore::new(&home.sessions_dir())?;
    // Request handlers queue audit lines; one thread appends them in order.
    // Loaded credentials are redacted by exact value as well as by shape.
    let audit = Audit::from_home(&home.root, &cfg)
        .with_literal_secrets(crate::common::audit::known_secret_values(&cfg))
        .with_writer_thread();
    if cfg.flag_is_true(crate::common::credential_store::PLAINTEXT_KEY_FILE) {
        // Value-free record that this process keeps managed keys in the home .env.
        audit.log(serde_json::json!({"event": "credential_plaintext_key_file_enabled"}));
    }
    let configured_model = cfg.str_or("models.local_llm.model", &backend.model).trim().to_string();
    let mut cloud_chat = CloudChat::from_config(&cfg)?;
    let cloud_reset = cloud_chat.is_cloud_selection(&settings.selected_model);
    let selection_stale = !settings.selected_model.trim().is_empty()
        && (cloud_reset
            || settings.selected_model_config.as_deref().map_or_else(
                || settings.selected_model.trim() != configured_model,
                |previous| previous != configured_model,
            ));
    if selection_stale {
        settings.selected_model.clear();
    }
    if selection_stale || settings.selected_model_config.as_deref() != Some(&configured_model) {
        settings.selected_model_config = Some(configured_model.clone());
        settings.save(&home)?;
    }
    if selection_stale {
        audit.log(serde_json::json!({"event": "model_selection_reset", "reason": if cloud_reset {"cloud_consent_requires_fresh_selection"} else {"configured_model_changed_or_legacy_mismatch"}, "configured_model": configured_model}));
        tracing::info!(model = configured_model, "saved model selection reset to configuration");
    }
    let auth_operation_permits = Arc::new(tokio::sync::Semaphore::new(state::auth_operation_concurrency(&cfg)?));
    let upload_permits = Arc::new(tokio::sync::Semaphore::new(state::upload_concurrency(&cfg)?));
    let upload_body_timeout = state::upload_body_timeout(&cfg)?;
    // A malformed `web.fetch_provenance` fails boot, naming the key (#901).
    cfg.flag_missing_on("web.fetch_provenance")?;
    let auth = if cfg.flag_is_true("auth.enabled") {
        let mgr = AuthManager::open(&home.auth_path(), &cfg)?;
        // One event per account whose retired role was folded into `auditor`
        // (#965): user_id, roles and whether the fold disabled the account
        // (a former `audit` account waits for an admin), never a username. The store keeps each
        // report until its row is confirmed in the audit log, so a crash or a
        // refused write re-reports it at the next boot rather than losing it.
        for (user_id, old_role) in mgr.pending_role_migrations()? {
            let disabled = old_role == crate::common::authn::RETIRED_AUDIT_ROLE;
            // Every fold lands on `auditor`, which holds no memory read, so it
            // retires the owner's machine keys before the report is
            // acknowledged, as the admin role and disable routes do. A key
            // store that cannot be read also refuses
            // every token, so boot goes on and the report waits for the next boot.
            if mcp_keys::KeyStore::disable_owner_if_initialized(&home, &user_id).is_err() {
                tracing::warn!(
                    "a migrated account's machine keys could not be disabled; the report is kept for the next boot"
                );
                continue;
            }
            let written = audit.log_confirmed(serde_json::json!({
                "event": "auth.role_migrated",
                "user_id": user_id,
                "from": old_role,
                "to": crate::common::authn::AUDITOR_ROLE,
                "disabled": disabled,
            }));
            if written {
                mgr.acknowledge_role_migration(&user_id)?;
            } else {
                tracing::warn!("auth.role_migrated was not written; it is kept for the next boot");
            }
        }
        // A fold acknowledged by an earlier build, or a role set, disable or
        // delete whose key-store write failed, may have left a live key for an
        // owner that is gone, disabled or may not hold one. A deleted account's
        // route answers 404, so boot is that delete's only retry. `local` keys
        // (minted while auth was off) and pending password changes keep theirs.
        use crate::common::auth_store::OwnerLapse;
        let retire = |owner: &str| {
            owner != "local"
                && matches!(
                    mgr.owner_lapse(owner, crate::common::authz::Capability::OwnData),
                    Some(OwnerLapse::Missing | OwnerLapse::Disabled | OwnerLapse::Role(_))
                )
        };
        if mcp_keys::KeyStore::retire_owners_if_initialized(&home, retire).is_err() {
            tracing::warn!("machine keys of a deleted, disabled or auditor account could not be disabled at boot");
        }
        mgr.bootstrap_if_empty()?;
        Some(Arc::new(mgr))
    } else {
        None
    };
    let chat = ChatClient::new(
        &backend.base_url,
        &backend.model,
        cfg.limit_f64("models.local_llm.timeout_sec"),
        &backend.api_key,
        backend.reasoning_effort.clone(),
    )?;
    chat.set_repeat_limit(usize::try_from(cfg.limit("models.local_llm.repeat_abort_lines")).unwrap_or(usize::MAX));
    if backend.provider == "ollama" {
        chat.refuse_remote_ollama_models(crate::llm::inventory::InventoryLimits::from_config(&cfg)?)?;
    }
    let spend_file = crate::llm::spend::spend_path(&home.root, &cfg);
    #[cfg(feature = "test-support")]
    if cloud_chat.test_fixture_mode() {
        audit.log(serde_json::json!({"event":"cloud_chat_test_fixture", "loopback_only":true}));
    }
    cloud_chat.attach_spend(spend_file.clone());
    let runtime = config_reload::RuntimeLimits::load(&cfg, &backend, None)?;
    if runtime.loop_limits.is_unbounded() {
        tracing::warn!("{}", config_reload::LOOP_UNBOUNDED_WARNING);
        audit.log(serde_json::json!({"event":"loop_budgets_unlimited"}));
    }
    let rate_limiter = RateLimiter::new(runtime.api.max_requests, runtime.api.window_seconds);
    let loop_rate_limiter = RateLimiter::new(runtime.loop_rate.max_requests, runtime.loop_rate.window_seconds);
    let csrf_token = crate::common::random_urlsafe(32);
    let console_html = console::HARNESS_HTML.replace(console::CSRF_PLACEHOLDER, &csrf_token);
    let console_html_segments: Vec<String> = console_html
        .split(console::CSP_NONCE_PLACEHOLDER)
        .map(str::to_string)
        .collect();
    let api_key = opts
        .api_key
        .or_else(|| std::env::var(crate::common::apikey::API_KEY_ENV).ok());
    let settings = Arc::new(Mutex::new(settings));
    let mut web = WebTool::new(&home.tools_dir(), &cfg)?;
    web.settings = Some(settings.clone());
    web.search_key_from_file = opts.key_file_sources.contains("SERPAPI_API_KEY");
    web.tavily_key_from_file = opts.key_file_sources.contains("TAVILY_API_KEY");
    web.firecrawl_key_from_file = opts.key_file_sources.contains("FIRECRAWL_API_KEY");
    #[cfg(any(test, feature = "test-support"))]
    {
        web.test_resolve = opts.web_test_resolve.clone();
        web.test_resolve_extra = opts.web_test_resolve_extra;
        web.test_dns = opts.web_test_dns;
        web.test_public_search = opts.web_test_public_search;
        web.test_tavily_search = opts.web_test_tavily_search;
    }
    let planner = cfg.limit("agentic.deepagent_github.planner_timeout_sec");
    let mut shim = ShimContext::new(&cfg.path, &home.root, &home.tmp_dir(), planner)
        .map_err(|e| HarnessError::harness_config(format!("cannot locate own executable: {e}")))?;
    shim.retrieval_enabled = cfg.flag_is_true("agentic.deepagent_github.retrieval.enabled");
    crate::common::pdf_text::resolve_worker_exe();
    #[cfg(any(test, feature = "test-support"))]
    let shim = match opts.shim_exe {
        Some(exe) => ShimContext { exe, ..shim },
        None => shim,
    };
    let mcp = McpRuntime::from_config(&cfg)?;
    #[cfg(any(test, feature = "test-support"))]
    let mcp = McpRuntime {
        test_resolve: opts.web_test_resolve,
        ..mcp
    };
    let jobs = agent_jobs::JobStore::open(&home.data_dir().join("agentic/console-jobs.json"))?
        .with_notifications(notifications::Notifier::start(&home, &cfg, auth.clone())?);
    let schedules = agent_schedules::ScheduleStore::open_at(
        &home.data_dir().join("agentic/console-schedules.json"),
        crate::common::now_ts(),
        agent_schedules::Settings::from_config(&cfg)?,
    )?;
    let structured_memory = if cfg.flag_is_true("structured_memory.enabled") {
        Some(StructuredMemoryStore::open(&home.structured_memory_path(), &cfg)?)
    } else {
        None
    };
    let structured_gates = crate::server::structured_memory::OperatorGates::load(&home)?;
    let attachments = crate::server::attachments::AttachmentStore::open(&home.attachments_dir())?;
    let notes_limits = crate::server::notes_corpus::NotesLimits::from_config(&cfg)?;
    let self_knowledge = crate::server::self_manual::SelfKnowledge::new(&cfg)?;
    let diag = crate::server::diag_reader::DiagState::new(&cfg)?;
    let notes_ingest_permits = Arc::new(tokio::sync::Semaphore::new(notes_limits.max_concurrent_ingests));
    let notes_corpus = crate::server::notes_corpus::NotesCorpus::open(&home.notes_corpus_dir(), notes_limits)?;
    // Startup recovery: files left behind when a crash cut off the manifest
    // commit are invisible to every API path, so reclaim them here.
    match attachments.sweep_unreferenced_files() {
        Ok(0) => {}
        Ok(n) => {
            audit.log(serde_json::json!({"event": "chat_attachments_orphans_removed", "removed": n}));
        }
        Err(e) => {
            audit.log(serde_json::json!({
                "event": "chat_attachments_orphan_sweep_incomplete",
                "code": e.code,
                "message": e.message,
                "removed": e.details["removed"],
                "retained": e.details["retained"],
            }));
        }
    }
    if let Some(mgr) = auth.as_ref() {
        // Finish any account-deletion cleanup that failed part-way in an
        // earlier run: attachment rows, uploaded notes and session pins still
        // naming a deleted user are removed here.
        let owners = || storage_owners(mgr);
        match attachments.sweep_deleted_accounts(&owners) {
            Ok(0) => {}
            Ok(n) => {
                audit.log(serde_json::json!({"event": "chat_attachments_swept", "removed": n}));
            }
            Err(e) => {
                audit_incomplete_sweep(&audit, "chat_attachments_sweep_incomplete", &e);
            }
        }
        match notes_corpus.sweep_dead_owners(&owners) {
            Ok(0) => {}
            Ok(n) => {
                audit.log(serde_json::json!({"event": "notes_corpus_swept", "removed": n}));
            }
            Err(e) => {
                audit_incomplete_sweep(&audit, "notes_corpus_sweep_incomplete", &e);
            }
        }
        let live = owners();
        match store.drop_attachment_pins_unless(|owner| live.contains(owner)) {
            Ok(0) => {}
            Ok(n) => {
                audit.log(serde_json::json!({"event": "chat_attachment_pins_swept", "removed": n}));
            }
            Err(e) => {
                audit.log(serde_json::json!({
                    "event": "chat_attachment_pins_sweep_incomplete",
                    "code": e.code,
                    "message": e.message,
                }));
            }
        }
    }
    let loops = crate::server::loop_runner::LoopManager::new(&home.root);
    let observation = (cfg!(unix) && cfg.flag_is_true("web.observe.enabled")).then(web_observe::queue);
    let state = Arc::new(AppState {
        web_observer: observation.as_ref().map(|(tx, _)| tx.clone()),
        notes: MemoryNotes::new(&home.memory_dir()),
        structured_memory,
        structured_gates: Mutex::new(structured_gates),
        structured_gates_save: Mutex::new(()),
        web,
        chat_owner: web_research::ResearchState::default(),
        shutdown: tokio_util::sync::CancellationToken::new(),
        mcp,
        home,
        cfg: cfg.clone(),
        runtime: std::sync::RwLock::new(Arc::new(runtime)),
        settings,
        settings_save: Mutex::new(()),
        store,
        attachments,
        notes_corpus,
        self_knowledge,
        diag,
        notes_ingest_permits,
        upload_permits,
        upload_body_timeout,
        backend,
        chat,
        cloud_chat,
        cloud_consents: Mutex::new(BTreeSet::new()),
        audit,
        rate_limiter,
        loop_rate_limiter,
        loop_inflight: Mutex::new(Default::default()),
        generation_gate: GenerationGate::new(),
        agent_run_gate: GenerationGate::new(),
        csrf_token,
        console_html_segments,
        api_key,
        key_file_sources: opts.key_file_sources,
        #[cfg(any(test, feature = "test-support"))]
        credential_store: opts.credential_store,
        credential_warnings: opts.credential_warnings,
        auth,
        auth_operation_permits,
        #[cfg(any(test, feature = "test-support"))]
        tool_allowlist_override: opts.tool_allowlist_override,
        #[cfg(any(test, feature = "test-support"))]
        mcp_tool_allowlist_override: opts.mcp_tool_allowlist_override,
        shim,
        jobs,
        browser_jobs: Arc::default(),
        schedules,
        spend_file,
        request_log: cfg.flag_is_true("logging.request_log"),
        auto_consolidation: crate::server::structured_memory_auto::AutoConsolidationControl::new(),
        memory_suggestions: crate::server::structured_memory_suggest::Suggestions::default(),
        ollama: state::OllamaControl::new(),
        tuning: std::sync::Mutex::new(None),
        loops,
        fetch_confirms: Default::default(),
        netconnect_sources,
        netconnect_rate: crate::netconnect::RateBucket::new(),
    });
    if let Some((_, rx)) = observation {
        web_observe::start(&state, rx);
    }
    routes::persona::recover_on_startup(&state)
        .map_err(|e| HarnessError::harness_config(format!("{}: {}", e.code, e.message)))?;
    crate::server::structured_memory_auto::sync_worker(&state);
    {
        let warmup = state.clone();
        tokio::spawn(async move {
            let model = warmup.current_model();
            if !warmup.cloud_chat.is_cloud_selection(&model) {
                crate::llm::ollama::run_warmup(&warmup.backend, &model, &warmup.cfg, &warmup.audit).await;
            }
            // models.local_llm.auto_tune: no-op unless the literal boolean true.
            crate::server::model_limits::tune(warmup, model).await;
        });
    }
    {
        let sched = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(
                sched.schedules.settings.poll_interval_ms,
            ));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                crate::server::routes::agent::tick_schedules(&sched, crate::common::now_ts()).await;
            }
        });
    }
    Ok((routes::build_router(state.clone()), state))
}

fn port_in_use(host: &str, port: u16) -> bool {
    let addr = format!("{host}:{port}");
    match addr.parse::<SocketAddr>() {
        Ok(sa) => std::net::TcpStream::connect_timeout(&sa, std::time::Duration::from_millis(500)).is_ok(),
        Err(_) => std::net::TcpStream::connect((host, port)).is_ok(),
    }
}

/// `cgagentharness serve`: loopback-only bind, port bounds, port-in-use probe.
pub fn serve_blocking(host: Option<String>, port: Option<u16>) -> anyhow::Result<()> {
    use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, Layer};
    // SDK protocol traces can contain fact text. Only our content-free audit is enabled.
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                    !meta.target().starts_with("rmcp")
                }))
                .with_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())),
        )
        .init();
    let home = Home::resolve(None);
    let _ownership = crate::common::home_lock::HomeLock::acquire(&home.root)?;
    home.ensure_layout()?;
    let settings = HarnessSettings::load(&home)?;
    let host = host
        .or_else(|| std::env::var(HOST_ENV).ok())
        .unwrap_or_else(|| DEFAULT_HOST.to_string());
    if !is_loopback_host(&host) {
        anyhow::bail!("harness binds loopback only (threat model: single-operator)");
    }
    let port = match port {
        Some(p) => validate_port(&p.to_string())?,
        None => match std::env::var(PORT_ENV) {
            Ok(v) if !v.trim().is_empty() => validate_port(v.trim())?,
            _ => settings.port,
        },
    };
    if port_in_use(&host, port) {
        println!("\nCGagentHarness may already be running on {host}:{port}.\nClose the other instance, or wait for the port to release, then try again.");
        return Ok(());
    }
    let cfg = home.load_config()?;
    let mut options = AppOptions::new(home.clone());
    options.config = Some(cfg.clone());
    let drift = cfg.missing_shipped_true_flags();
    if !drift.is_empty() {
        tracing::warn!(
            "config.yaml omits {} setting(s) that ship on, so they read as off: {}. Compare with the shipped default.",
            drift.len(),
            drift.join(", ")
        );
    }
    if let Some(notice) = crate::server::structured_memory_suggest::startup_notice(&cfg) {
        tracing::warn!("{notice}");
    }
    // None of these is reloadable, so a restart is the only time one changes.
    for clamped in cfg.clamped_limits() {
        tracing::warn!("config.yaml: {clamped}");
    }
    let plaintext = cfg.flag_is_true(crate::common::credential_store::PLAINTEXT_KEY_FILE);
    let store = crate::common::credential_store::OsCredentialStore::for_home(&home.root);
    let loaded = env_keys::load_startup(&home.env_path(), plaintext, &store)?;
    let inherited: BTreeSet<String> = loaded
        .values
        .keys()
        .filter(|name| std::env::var_os(name).is_some())
        .cloned()
        .collect();
    // Still single-threaded. An explicit environment value wins over the saved store.
    for (name, value) in env_keys::without_inherited(loaded.values, &inherited) {
        options.key_file_sources.insert(name.clone());
        std::env::set_var(name, value);
    }
    for warning in &loaded.warnings {
        tracing::warn!("{warning}");
    }
    options.credential_warnings = loaded.warnings;
    // Before the runtime: a browser task killed at its deadline left its Chrome
    // profile (cookies, cache) behind, and nothing else removes it until the
    // next task starts.
    let stale_profiles = crate::common::browser_host::sweep_stale_profiles();
    let rt = tokio::runtime::Runtime::new()?;
    let outcome = rt.block_on(async move {
        let (app, state) = build_app(options).await?;
        if stale_profiles > 0 {
            state
                .audit
                .log(serde_json::json!({"event": "browser.profiles_swept", "removed": stale_profiles}));
        }
        #[cfg(unix)]
        let _reload = config_reload::install_sighup(&state)?;
        let transport = transport::Transport::load(&state.home, &state.cfg, &host)?;
        let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
        // The host check above matches names; the system resolver maps a name to an address.
        anyhow::ensure!(
            listener.local_addr()?.ip().is_loopback(),
            "harness binds loopback only, but {host} resolved to a non-loopback address"
        );
        tracing::info!(
            "CGagentHarness console on {}://{}/ (home {})",
            transport.scheme(),
            listener.local_addr()?,
            state.home.root.display()
        );
        if state.auth.as_ref().is_some_and(|auth| auth.setup_code_active()) {
            // The path only: the code itself stays in the private file.
            tracing::info!(
                "First sign-in: user admin with the one-time setup code in {}",
                state.home.root.join(crate::common::authn::SETUP_CODE_FILE).display()
            );
        }
        let _mcp_listener = mcp_server::start(state.clone()).await?;
        // Ctrl-C and SIGTERM stop serving instead of killing the process, so
        // the audit lines still queued land before it exits.
        let served = tokio::select! {
            served = transport.serve(listener, app) => served,
            () = shutdown_signal() => Ok(()),
        };
        state.audit.flush_async().await;
        served?;
        Ok::<(), anyhow::Error>(())
    });
    // A blocking task still running at a signal must not hold the exit.
    rt.shutdown_timeout(std::time::Duration::from_secs(10));
    outcome
}

/// Ctrl-C, or SIGTERM on unix. A handler that cannot be installed never fires,
/// which leaves that signal's default (kill) in place.
async fn shutdown_signal() {
    let interrupt = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut terminate) => {
                terminate.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
}
