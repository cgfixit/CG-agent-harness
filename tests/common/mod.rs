//! Shared fixtures: a temp home, an in-process server on 127.0.0.1:0, a mock
//! OpenAI-compatible model, a fake `gh`, and a bare git repo.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::routing::{get, post};
use axum::{Json, Router};
use cgagentharness::common::config::AppConfig;
use cgagentharness::common::credential_store::{CredentialStore, OsCredentialStore, StoreError};
use cgagentharness::common::home::Home;
use cgagentharness::server::state::AppState;
use cgagentharness::server::{build_app, AppOptions};
use serde_json::{json, Value};

pub const BIN: &str = env!("CARGO_BIN_EXE_cgagentharness");
pub const CSRF_HEADER: &str = "x-cyclaw-csrf";

/// Drop the operator emergency write kill-switch for this test process.
///
/// `CGAGENTHARNESS_AGENTIC_WRITE_DISABLE` is disable-only and inherited at
/// process creation. A dogfood shell that exports it makes `cargo test` fail
/// at `execution_enabled` before later gates (`confirm`, jail, plan integrity)
/// can be asserted. Isolation lives only in tests; `EXECUTION_ENABLED` stays
/// true and the env remains AND-ed, never OR-ed.
pub fn isolate_write_kill_switch() {
    std::env::remove_var(cgagentharness::agentic::writer::WRITE_DISABLE_ENV);
}

/// Sets or removes process environment variables and restores every original
/// value on drop, including when the test panics. `Debug` is not derived and
/// nothing here formats a value, so an operator's real key is never printed.
///
/// Integration-test binaries run their tests on parallel threads that share one
/// environment. Use this only in a target whose other tests do not read the
/// variables it changes.
pub struct EnvGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    /// `Some(value)` sets the variable; `None` removes it.
    pub fn set(vars: &[(&'static str, Option<&str>)]) -> Self {
        let mut saved = Vec::with_capacity(vars.len());
        for &(name, value) in vars {
            if !saved.iter().any(|(seen, _)| *seen == name) {
                saved.push((name, std::env::var_os(name)));
            }
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, original) in self.saved.drain(..).rev() {
            match original {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

/// The string at `dotted` in the shipped `assets/config.default.yaml`. A test
/// that asserts a shipped default reads it here instead of copying it (#685).
pub fn shipped_str(dotted: &str) -> String {
    let cfg = AppConfig::from_str(AppConfig::embedded_default(), Path::new("config.yaml")).unwrap();
    match cfg.get(dotted) {
        Some(serde_yaml_ng::Value::String(value)) => value.clone(),
        other => panic!("shipped {dotted} is not a string: {other:?}"),
    }
}

/// The unsigned integer at `dotted` in the shipped `assets/config.default.yaml`;
/// the numeric twin of [`shipped_str`] for the same reason (#685).
pub fn shipped_u64(dotted: &str) -> u64 {
    let cfg = AppConfig::from_str(AppConfig::embedded_default(), Path::new("config.yaml")).unwrap();
    match cfg.get(dotted).and_then(|value| value.as_u64()) {
        Some(value) => value,
        None => panic!("shipped {dotted} is not an unsigned integer"),
    }
}

/// A config built from the shipped default with YAML overrides applied as
/// dotted `key: value` replacements (simple scalar overrides only).
pub fn config_with(dir: &Path, overrides: &[(&str, &str)]) -> AppConfig {
    isolate_write_kill_switch();
    let mut text = AppConfig::embedded_default().to_string();
    // Armed test fixtures select a disposable target explicitly; production has no default repository.
    if overrides.iter().any(|(k, v)| *k == "agentic.enabled" && *v == "true")
        && !overrides.iter().any(|(k, _)| *k == "agentic.repo")
    {
        text = override_yaml(&text, "agentic.repo", "\"fixture/repository\"");
    }
    // auto_tune ships on, and its startup sample claims the generation gate
    // against the fixture model. Tests about tuning opt in explicitly.
    if !overrides.iter().any(|(k, _)| *k == "models.local_llm.auto_tune") {
        text = override_yaml(&text, "models.local_llm.auto_tune", "false");
    }
    // Protocol fixtures opt in to the historical compaction shape; a user's
    // shipped tuning choices must not silently change what these tests exercise.
    // Dedicated shipped-config tests validate the seed without these overrides.
    for (key, value) in [
        // Memory fixtures run many fixture model names. D7 enforcement has its
        // own tests, which set this key; a fixture that does not lists any model.
        (
            "structured_memory.suggestion_supported",
            "[{ model: \"*\", modes: [summaries, insights, both] }]",
        ),
        ("chat.compact_keep_messages", "8"),
        ("chat.compact_follow_window", "true"),
        ("chat.compact_max_prefill_sec", "120"),
        ("compaction.summary_max_tokens", "768"),
        ("web.model_tokens", "1024"),
        // Fixtures poll status routes every few milliseconds. At the shipped
        // 300 requests per 240 s a seven-second loop run was refused mid-poll.
        // Tests of the limiter set their own ceiling.
        ("api.rate_limit.max_requests", "100000"),
    ] {
        if !overrides.iter().any(|(k, _)| *k == key) {
            text = override_yaml(&text, key, value);
        }
    }
    for (dotted, value) in overrides {
        text = override_yaml(&text, dotted, value);
    }
    let path = dir.join("config.yaml");
    AppConfig::write_private(&path, &text).unwrap();
    AppConfig::from_str(&text, &path).unwrap()
}

/// Replace `key:` under the nested path with `value`, matching indentation.
fn override_yaml(text: &str, dotted: &str, value: &str) -> String {
    let parts: Vec<&str> = dotted.split('.').collect();
    let mut out: Vec<String> = Vec::new();
    let mut depth = 0usize;
    let mut done = false;
    let mut stack_indent: Vec<usize> = Vec::new();
    for line in text.lines() {
        if done {
            out.push(line.to_string());
            continue;
        }
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            out.push(line.to_string());
            continue;
        }
        while let Some(last) = stack_indent.last() {
            if indent <= *last {
                stack_indent.pop();
                depth = depth.saturating_sub(1);
            } else {
                break;
            }
        }
        let key = trimmed.split(':').next().unwrap_or("").trim();
        if depth < parts.len() && key == parts[depth] && stack_indent.last().is_none_or(|parent| indent == parent + 2) {
            if depth == parts.len() - 1 {
                out.push(format!("{}{}: {}", " ".repeat(indent), key, value));
                done = true;
                continue;
            }
            stack_indent.push(indent);
            depth += 1;
        }
        out.push(line.to_string());
    }
    assert!(done, "override key not found: {dotted}");
    out.join("\n") + "\n"
}

pub struct TestServer {
    pub base: String,
    pub addr: SocketAddr,
    pub state: Arc<AppState>,
    pub home: PathBuf,
    pub api_key: String,
    pub csrf: String,
    pub client: reqwest::Client,
    _tmp: tempfile::TempDir,
    _task: tokio::task::JoinHandle<()>,
}

pub struct ServerOptions {
    pub shim_exe: Option<PathBuf>,
    pub overrides: Vec<(String, String)>,
    pub api_key: Option<String>,
    pub deny_all_tools: bool,
    pub web_resolve: Option<(String, SocketAddr)>,
    /// Test hook: a fixture URL standing in for public Google search.
    pub public_search: Option<url::Url>,
    /// Test hook: more exact fixture hosts, beside `web_resolve`.
    pub resolve_extra: Vec<(String, SocketAddr)>,
    /// Test hook: synthetic DNS answers that still pass `validate_addresses`.
    pub dns_answers: Vec<(String, SocketAddr)>,
    /// Test hook: a fixture URL standing in for the fixed Tavily endpoint.
    pub tavily_search: Option<url::Url>,
    /// Test hook: the credential store the server uses. `None` gives a fresh
    /// [`MemoryCredentialStore`], never the operator's real OS store.
    pub credential_store: Option<Arc<dyn CredentialStore>>,
    /// Opt in to the real OS credential store (Keychain, Secret Service). A
    /// test that sets this holds an [`OsCredentialCleanup`]
    /// for every name it saves; `tests/invariant_guard.rs` checks the pairing.
    pub os_credential_store: bool,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            shim_exe: None,
            // Existing operation fixtures exercise their independent contracts
            // under the explicit legacy opt-out. Secure-default tests opt in
            // and authenticate through the actual account routes.
            overrides: vec![
                ("auth.enabled".into(), "false".into()),
                ("tls.enabled".into(), "false".into()),
                // Each focused fixture enables only the memory path it exercises.
                // The shipped-default lifecycle test removes these opt-outs.
                ("memory.enabled".into(), "false".into()),
                ("structured_memory.enabled".into(), "false".into()),
                ("structured_memory.episode_capture".into(), "false".into()),
                ("structured_memory.explicit_recall".into(), "false".into()),
                ("structured_memory.retrieval".into(), "false".into()),
                ("structured_memory.auto_retrieval".into(), "false".into()),
                ("structured_memory.consolidation".into(), "false".into()),
                ("structured_memory.auto_consolidation".into(), "false".into()),
                ("structured_memory.auto_suggest_chat".into(), "false".into()),
                ("structured_memory.auto_suggest_coding".into(), "false".into()),
                ("models.local_llm.warmup.enabled".into(), "false".into()),
                // Prompt-shape fixtures compare exact prompts; tests/self_manual.rs opts in.
                ("diagnostics.self_knowledge".into(), "false".into()),
                ("diagnostics.live_state".into(), "false".into()),
            ],
            api_key: Some("test-api-key-0123456789".to_string()),
            deny_all_tools: false,
            web_resolve: None,
            public_search: None,
            resolve_extra: Vec::new(),
            dns_answers: Vec::new(),
            tavily_search: None,
            credential_store: None,
            os_credential_store: false,
        }
    }
}

impl ServerOptions {
    pub fn with(mut self, key: &str, value: &str) -> Self {
        self.overrides.push((key.to_string(), value.to_string()));
        self
    }
}

/// In-memory [`CredentialStore`]. Every test server gets one unless the test
/// injects its own store or sets [`ServerOptions::os_credential_store`], so
/// `cargo test` never leaves entries in the operator's OS credential store.
#[derive(Default)]
pub struct MemoryCredentialStore(std::sync::Mutex<BTreeMap<String, String>>);

impl CredentialStore for MemoryCredentialStore {
    fn get(&self, name: &str) -> Result<Option<String>, StoreError> {
        Ok(self.0.lock().unwrap_or_else(|p| p.into_inner()).get(name).cloned())
    }
    fn set(&self, name: &str, value: &str) -> Result<(), StoreError> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(name.to_string(), value.to_string());
        Ok(())
    }
    fn delete(&self, name: &str) -> Result<(), StoreError> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).remove(name);
        Ok(())
    }
}

/// [`AppOptions::new`] with a [`MemoryCredentialStore`]. Tests build options
/// only through this or [`prepare_server`]; `tests/invariant_guard.rs` refuses
/// a bare `AppOptions::new` under `tests/`.
pub fn app_options(home: Home) -> AppOptions {
    let mut options = AppOptions::new(home);
    options.credential_store = Some(Arc::new(MemoryCredentialStore::default()));
    options
}

/// Deletes the named entries from the real OS credential store on drop,
/// including when the test panics. The store is resolved at construction,
/// while the home still exists, so the canonical service name matches the
/// server's (`/var` and `/private/var` differ on macOS).
pub struct OsCredentialCleanup {
    store: OsCredentialStore,
    names: Vec<String>,
}

impl OsCredentialCleanup {
    pub fn new(home: &Path, names: &[&str]) -> Self {
        Self {
            store: OsCredentialStore::for_home(home),
            names: names.iter().map(|name| name.to_string()).collect(),
        }
    }
}

impl Drop for OsCredentialCleanup {
    fn drop(&mut self) {
        for name in &self.names {
            // Best effort: an absent entry or a locked store leaves nothing to remove.
            let _ = self.store.delete(name);
        }
    }
}

/// Home and [`AppOptions`] ready for [`build_app`] or `build_app_with_sources`.
/// The listener is not running, so passive sources are fixed in the constructor.
pub struct PreparedServer {
    pub tmp: tempfile::TempDir,
    pub home_dir: PathBuf,
    pub app_opts: AppOptions,
    pub api_key: Option<String>,
}

/// Prepare a temp home and app options. Does not build or listen.
pub async fn prepare_server(model_url: &str, opts: ServerOptions) -> PreparedServer {
    let tmp = tempfile::tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let home = Home::at(home_dir.clone());
    home.ensure_layout().unwrap();
    // A new home seeds the Google search rule (tests/common_layer.rs covers that
    // seed). Fixtures start from an empty allowlist so every grant a test relies
    // on is one it made itself, and `WEB_ALLOWLIST_EMPTY` paths stay reachable.
    cgagentharness::common::atomic::write_json_atomic(
        &home.tools_dir().join("web_allowlist.json"),
        &serde_json::json!({"version": 1, "rules": []}),
    )
    .unwrap();
    let mut overrides: Vec<(&str, &str)> = vec![("models.local_llm.base_url", model_url)];
    let quoted = format!("\"{model_url}\"");
    overrides[0] = ("models.local_llm.base_url", &quoted);
    let owned: Vec<(String, String)> = opts.overrides.clone();
    for (k, v) in &owned {
        overrides.push((k.as_str(), v.as_str()));
    }
    let cfg = config_with(&home_dir, &overrides);
    let mut app_opts = app_options(home);
    app_opts.config = Some(cfg);
    app_opts.api_key = opts.api_key.clone();
    if opts.deny_all_tools {
        app_opts.tool_allowlist_override = Some(BTreeSet::new());
    }
    app_opts.web_test_resolve = opts.web_resolve;
    app_opts.web_test_public_search = opts.public_search;
    app_opts.web_test_resolve_extra = opts.resolve_extra;
    app_opts.web_test_dns = opts.dns_answers;
    app_opts.web_test_tavily_search = opts.tavily_search;
    assert!(
        !(opts.os_credential_store && opts.credential_store.is_some()),
        "os_credential_store and an injected credential_store conflict"
    );
    if opts.os_credential_store {
        app_opts.credential_store = None;
    } else if let Some(store) = opts.credential_store {
        app_opts.credential_store = Some(store);
    }
    app_opts.shim_exe = Some(opts.shim_exe.unwrap_or_else(|| PathBuf::from(BIN)));
    PreparedServer {
        tmp,
        home_dir,
        app_opts,
        api_key: opts.api_key,
    }
}

/// Bind an already-built router on an ephemeral loopback port.
pub async fn start_test_server(
    tmp: tempfile::TempDir,
    home_dir: PathBuf,
    api_key: Option<String>,
    router: Router,
    state: Arc<AppState>,
) -> TestServer {
    let transport = cgagentharness::server::transport::Transport::load(&state.home, &state.cfg, "127.0.0.1").unwrap();
    let scheme = transport.scheme();
    let mut client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());
    if !transport.certificate_der.is_empty() {
        client = client.add_root_certificate(reqwest::Certificate::from_der(&transport.certificate_der).unwrap());
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        transport.serve(listener, router).await.unwrap();
    });
    let csrf = state.csrf_token.clone();
    TestServer {
        base: format!("{scheme}://127.0.0.1:{}", addr.port()),
        addr,
        state,
        home: home_dir,
        api_key: api_key.unwrap_or_default(),
        csrf,
        client: client.build().unwrap(),
        _tmp: tmp,
        _task: task,
    }
}

/// Spawn the app on an ephemeral loopback port with `model_url` as the chat backend.
///
/// Production sources stay [`cgagentharness::netconnect::tools::PassiveSources::live`]
/// through [`build_app`]. Fixture sources go through `build_app_with_sources`
/// before [`start_test_server`].
pub async fn spawn_server(model_url: &str, opts: ServerOptions) -> TestServer {
    let PreparedServer {
        tmp,
        home_dir,
        app_opts,
        api_key,
    } = prepare_server(model_url, opts).await;
    let (router, state) = build_app(app_opts).await.unwrap();
    start_test_server(tmp, home_dir, api_key, router, state).await
}

impl TestServer {
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    /// Fully authenticated request (Bearer + CSRF), like the console's `api()` helper.
    pub fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, self.url(path))
            .bearer_auth(&self.api_key)
            .header(CSRF_HEADER, &self.csrf)
    }

    pub async fn get_json(&self, path: &str) -> (u16, Value) {
        let resp = self.req(reqwest::Method::GET, path).send().await.unwrap();
        self.answered(resp).await
    }

    pub async fn post_json(&self, path: &str, body: Value) -> (u16, Value) {
        let resp = self.req(reqwest::Method::POST, path).json(&body).send().await.unwrap();
        self.answered(resp).await
    }

    /// The status and refusal code of a POST that must not succeed. A refusal
    /// checked by status alone passes when an earlier gate answers instead of
    /// the one the test names, so the code is part of the comparison.
    pub async fn refused(&self, path: &str, body: Value) -> (u16, String) {
        let (status, reply) = self.post_json(path, body).await;
        (status, code(&reply))
    }

    pub async fn open_get(&self, path: &str) -> (u16, Value) {
        let resp = self.client.get(self.url(path)).send().await.unwrap();
        self.answered(resp).await
    }

    /// Status and JSON body, after the audit lines queued while handling the
    /// request are on disk, so a test may read the log right away.
    async fn answered(&self, resp: reqwest::Response) -> (u16, Value) {
        let status = resp.status().as_u16();
        let body = resp.json::<Value>().await.unwrap_or(Value::Null);
        self.state.audit.flush();
        (status, body)
    }

    /// One `/api/loop/status` read of `run_id`. A refusal fails here with its
    /// body: a poll that kept only `["run"]` read a 429 or 404 as "still
    /// running" and timed out with the cause hidden.
    pub async fn loop_run(&self, run_id: &str) -> Value {
        let (status, body) = self.get_json(&format!("/api/loop/status?run_id={run_id}")).await;
        assert_eq!(status, 200, "loop status for {run_id}: {body}");
        body["run"].clone()
    }

    /// The audit log, with every line queued so far written first.
    pub fn audit_log(&self) -> String {
        self.state.audit.flush();
        std::fs::read_to_string(self.state.audit.path()).unwrap_or_default()
    }

    /// Install the shipped persona, which fresh homes no longer seed. Prompt-budget
    /// tests size their fixtures against a system prompt that carries it.
    pub fn seed_default_soul(&self) {
        std::fs::write(self.home.join("soul.md"), cgagentharness::common::home::DEFAULT_SOUL).unwrap();
    }
}

/// Take the audit file's lease under `home`, retrying while a writer holds it
/// for an append. While held, the server's audit writer keeps its lines queued
/// (up to `logging.audit_lease_wait_ms` per line).
#[cfg(unix)]
pub async fn hold_audit_lease(home: &Path) -> cgagentharness::common::file_lease::FileLease {
    std::fs::create_dir_all(home.join("logs")).unwrap();
    let path = home.join("logs/audit.jsonl.lock");
    for _ in 0..500 {
        if let Ok(lease) = cgagentharness::common::file_lease::FileLease::acquire(&path, true) {
            return lease;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the audit lease stayed busy");
}

/// Run `test` on a runtime with one blocking thread, so [`hang_up`] decides
/// when queued work runs.
pub fn with_one_blocking_thread(test: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(test);
}

/// Drop `handler` while its first blocking-pool work is queued, as a client that
/// disconnects does, then let that work finish. Only under
/// [`with_one_blocking_thread`]: the pool then runs in order, so nothing here
/// depends on timing.
pub async fn hang_up(handler: impl std::future::Future) {
    hang_up_after(0, handler).await;
}

/// [`hang_up`], once `earlier` pieces of blocking-pool work have answered.
pub async fn hang_up_after(earlier: usize, handler: impl std::future::Future) {
    // The one thread is held during each poll. Work it could already run might
    // answer within that poll, and the handler would then be a step ahead.
    fn hold() -> std::sync::mpsc::Sender<()> {
        let (held, released) = std::sync::mpsc::channel();
        tokio::task::spawn_blocking(move || released.recv());
        held
    }
    async fn release(held: std::sync::mpsc::Sender<()>) {
        drop(held);
        tokio::task::spawn_blocking(|| ()).await.unwrap();
    }
    let mut handler = Box::pin(handler);
    for _ in 0..earlier {
        let held = hold();
        assert!(is_waiting(handler.as_mut()).await, "the handler answered early");
        release(held).await;
    }
    let held = hold();
    assert!(is_waiting(handler.as_mut()).await, "the handler answered early");
    drop(handler);
    release(held).await;
}

async fn is_waiting<F: std::future::Future>(mut call: std::pin::Pin<&mut F>) -> bool {
    std::future::poll_fn(|cx| std::task::Poll::Ready(call.as_mut().poll(cx).is_pending())).await
}

/// A request body as its handler receives it.
pub fn valid_json<T: serde::de::DeserializeOwned>(body: Value) -> cgagentharness::server::schemas::ValidJson<T> {
    cgagentharness::server::schemas::ValidJson(serde_json::from_value(body).unwrap())
}

/// Wait until `ready` holds, polling every 10 ms, and fail naming `what` after
/// ten seconds. For a test that must see another task's effect before its next
/// step: a fixed sleep guesses that task's speed and loses on a loaded runner.
pub async fn eventually(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ready() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// A stand-in for the agentic child that stays up for `secs`, for a test that
/// needs a coding job still running. The real child cannot play that part: with
/// the shipped `agentic.enabled: false` it prints the disabled banner and exits
/// at once, and it never calls the fixture model, so a model delay holds nothing.
/// Pass the path as [`ServerOptions::shim_exe`]; cancelling the job kills it.
pub fn slow_shim(dir: &Path, secs: u32) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let exe = dir.join("slow-shim");
    std::fs::write(
        &exe,
        format!("#!/bin/sh\nsleep {secs}\nprintf '{{\"status\":\"failed\"}}\\n'\n"),
    )
    .unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
    exe
}

/// The pid a fixture script records with `echo $$ > path`. The shell creates
/// the file before it writes it, so a reader that only waits for the path to
/// exist can find it empty; this waits until the pid parses.
pub async fn recorded_pid(path: &Path) -> i32 {
    let read = || std::fs::read_to_string(path).ok()?.trim().parse::<i32>().ok();
    eventually("a fixture to record its pid", || read().is_some()).await;
    read().expect("a recorded pid stays recorded")
}

/// A loopback port that refuses connections for the life of the test process.
/// An accepted connection holds the port after its listener closes, so a
/// parallel test's server cannot take it and answer. A socket that is bound but
/// never listens also holds it, but macOS drops a connection to one instead of
/// refusing it, and the caller waits for a timeout.
pub fn refused_port() -> u16 {
    static RESERVED: std::sync::OnceLock<(std::net::TcpStream, std::net::TcpStream, u16)> = std::sync::OnceLock::new();
    RESERVED
        .get_or_init(|| {
            let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap(); // DevSkim: ignore DS162092 because the fixture reserves a loopback port only to refuse connections.
            let address = listener.local_addr().unwrap();
            let client = std::net::TcpStream::connect(address).unwrap();
            let (held, _) = listener.accept().unwrap();
            (client, held, address.port())
        })
        .2
}

/// Error code from a `{"detail": {...}}` envelope.
pub fn code(body: &Value) -> String {
    body["detail"]["code"].as_str().unwrap_or("").to_string()
}

pub fn message(body: &Value) -> String {
    body["detail"]["message"].as_str().unwrap_or("").to_string()
}

// ---------------------------------------------------------------- mock model

#[derive(Clone)]
pub struct MockModel {
    pub base: String,
    pub reply: Arc<std::sync::Mutex<Value>>,
    pub requests: Arc<std::sync::Mutex<Vec<Value>>>,
    pub delay_ms: Arc<std::sync::Mutex<u64>>,
}

impl MockModel {
    pub fn base_url(&self) -> String {
        format!("{}/v1", self.base)
    }

    pub fn set_reply(&self, v: Value) {
        *self.reply.lock().unwrap() = v;
    }

    pub fn set_delay_ms(&self, ms: u64) {
        *self.delay_ms.lock().unwrap() = ms;
    }

    pub fn last_request(&self) -> Option<Value> {
        self.requests.lock().unwrap().last().cloned()
    }
}

/// The new message of a recorded model request. A local chat turn fences its
/// per-message context (facts, manual and attachment excerpts, a staged `/diag`
/// excerpt) ahead of the operator's text there, not in the system prompt.
pub fn turn_message(request: &Value) -> String {
    request["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .and_then(|message| message["content"].as_str())
        .unwrap_or("")
        .to_string()
}

pub fn ok_reply(text: &str, prompt: u64, completion: u64) -> Value {
    json!({
        "model": "mock-model",
        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": text}}],
        "usage": {"prompt_tokens": prompt, "completion_tokens": completion},
    })
}

/// The `/api/show` body a local Ollama model returns: no `remote_host`, so the
/// harness's remote-host check lets chat through (`ollama::show_names_remote`).
pub async fn local_show() -> Json<Value> {
    Json(json!({"details": {"family": "mock"}, "capabilities": ["completion"]}))
}

/// A fake Ollama router: the default `models.local_llm.provider` is `ollama`,
/// whose every chat request first reads `/api/show`. Add chat routes to it.
pub fn ollama_router<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new().route("/api/show", post(local_show))
}

/// A minimal OpenAI-compatible server on 127.0.0.1:0.
pub async fn start_mock_model() -> MockModel {
    let reply = Arc::new(std::sync::Mutex::new(ok_reply("pong", 10, 2)));
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let delay = Arc::new(std::sync::Mutex::new(0u64));
    let r2 = reply.clone();
    let q2 = requests.clone();
    let d2 = delay.clone();
    let app = ollama_router()
        .route(
            "/v1/models",
            get(|| async { Json(json!({"data": [{"id": "mock-model"}]})) }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let r = r2.clone();
                let q = q2.clone();
                let d = d2.clone();
                async move {
                    q.lock().unwrap().push(body);
                    let ms = *d.lock().unwrap();
                    if ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                    }
                    let reply = {
                        let mut queued = r.lock().unwrap();
                        if queued.as_array().is_some_and(|items| items.len() > 1) {
                            queued.as_array_mut().unwrap().remove(0)
                        } else if let Some(items) = queued.as_array() {
                            items.first().cloned().unwrap_or_else(|| json!({}))
                        } else {
                            queued.clone()
                        }
                    };
                    if let Some(status) = reply.get("__status").and_then(|s| s.as_u64()) {
                        return (
                            axum::http::StatusCode::from_u16(status as u16).unwrap(),
                            Json(json!({"error": "x"})),
                        );
                    }
                    (axum::http::StatusCode::OK, Json(reply))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    MockModel {
        base: format!("http://127.0.0.1:{}", addr.port()),
        reply,
        requests,
        delay_ms: delay,
    }
}

// ---------------------------------------------------------------- git + gh

pub fn git(args: &[&str], cwd: &Path) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git on PATH");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A bare origin plus a seed commit containing `target.txt` and a small tree.
pub fn real_bare_repo(dir: &Path) -> PathBuf {
    real_bare_repo_on(dir, "main")
}

/// The same seeded origin with another default branch name, for paths that
/// must follow the clone's branch rather than assume `main`.
pub fn real_bare_repo_on(dir: &Path, branch: &str) -> PathBuf {
    let bare = dir.join("origin.git");
    let work = dir.join("seed");
    let initial = format!("--initial-branch={branch}");
    std::fs::create_dir_all(&work).unwrap();
    git(&["init", "-q", "--bare", &initial, bare.to_str().unwrap()], dir);
    git(&["init", "-q", &initial], &work);
    git(&["config", "user.email", "seed@example.com"], &work);
    git(&["config", "user.name", "Seed"], &work);
    std::fs::write(work.join("target.txt"), "hello\n").unwrap();
    std::fs::write(work.join("README.md"), "# seed\n").unwrap();
    std::fs::create_dir_all(work.join("src")).unwrap();
    std::fs::write(work.join("src").join("lib.txt"), "lib\n").unwrap();
    git(&["add", "."], &work);
    git(&["commit", "-q", "-m", "seed"], &work);
    git(&["remote", "add", "origin", bare.to_str().unwrap()], &work);
    git(&["push", "-q", "origin", branch], &work);
    bare
}

/// Install a fake `gh` on a private bin dir and return that dir (prepend to PATH).
/// Handles: `--version`, `repo view`, `pr view/list/diff`, `issue view/list`,
/// `repo clone <slug> <dest> -- --depth 1`, `pr create` (prints a URL).
pub fn install_fake_gh(dir: &Path, bare: &Path) -> PathBuf {
    let bin = dir.join("fakebin");
    std::fs::create_dir_all(&bin).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = format!(
            r#"#!/bin/sh
BARE='{bare}'
LOG='{log}'
echo "$@" >> "$LOG"
RETRY_MARKER='{retry_marker}'
if [ -e '{retry_enabled}' ] && [ "$1" = repo ] && [ "$2" = view ] && [ ! -e "$RETRY_MARKER" ]; then
  : > "$RETRY_MARKER"
  echo "HTTP 502 transient fixture" 1>&2
  exit 1
fi
case "$1" in
  --version) echo "gh version 2.60.0 (2026-01-01)"; exit 0 ;;
  repo)
    case "$2" in
      view) echo '{{"name":"repo","description":"fake","defaultBranchRef":{{"name":"main"}},"url":"https://example.invalid/r"}}'; exit 0 ;;
      clone)
        DEST="$4"
        git clone -q --depth 1 "$BARE" "$DEST" || exit $?
        if [ -e '{retry_enabled}' ] && [ ! -e "$RETRY_MARKER" ]; then
          : > "$RETRY_MARKER"
          echo "HTTP 502 transient fixture after the clone" 1>&2
          exit 1
        fi
        exit 0 ;;
    esac ;;
  pr)
    case "$2" in
      view) echo '{{"number":1,"title":"t","body":"b","headRefName":"h","baseRefName":"main","url":"https://example.invalid/pr/1","state":"OPEN"}}'; exit 0 ;;
      list) echo '[]'; exit 0 ;;
      diff) echo 'diff --git a/x b/x'; exit 0 ;;
      create) echo 'https://example.invalid/pull/42'; exit 0 ;;
    esac ;;
  issue)
    case "$2" in
      view) echo '{{"number":1,"title":"t","body":"b","url":"https://example.invalid/issue/1","state":"OPEN"}}'; exit 0 ;;
      list) echo '[]'; exit 0 ;;
    esac ;;
esac
echo "fake gh: unsupported $*" 1>&2
exit 1
"#,
            bare = bare.display(),
            log = dir.join("gh.log").display(),
            retry_marker = dir.join("gh-retry-marker").display(),
            retry_enabled = dir.join("gh-retry-enabled").display(),
        );
        let path = bin.join("gh");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// PATH with `bin` prepended.
pub fn path_with(bin: &Path) -> String {
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin.to_path_buf()];
    paths.extend(std::env::split_paths(&existing));
    std::env::join_paths(paths).unwrap().to_string_lossy().into_owned()
}

/// Run the real binary's hidden `agentic` subcommand.
pub fn run_agentic(config: &Path, args: &[&str], env: &[(&str, &str)], cwd: &Path) -> (i32, String, String) {
    let mut cmd = std::process::Command::new(BIN);
    cmd.arg("agentic")
        .arg("--config")
        .arg(config)
        .args(args)
        .current_dir(cwd);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn binary");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}
