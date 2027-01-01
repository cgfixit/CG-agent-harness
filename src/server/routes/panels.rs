//! Registry/tools/skills views, /web, /memory, /api keys, harness runs.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{FromRequest, State};
use axum::http::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::common::errors::HarnessError;
use crate::server::env_keys;
use crate::server::errors::{ApiError, ApiResult};
use crate::server::memory_notes::rag_flags;
use crate::server::schemas::*;
use crate::server::state::AppState;
use crate::server::views;

const MAX_RUNS: usize = 50;

/// The registry file the agentic child would use now. It loads config.yaml at
/// each spawn, so read the file, not the startup snapshot.
fn governed_registry(state: &AppState) -> std::path::PathBuf {
    let live = crate::common::config::AppConfig::load(&state.home.config_path());
    state
        .home
        .governed_registry_path(live.as_ref().unwrap_or(state.cfg.as_ref()))
}

/// These panels read config.yaml and registry files from disk on every call:
/// off the async workers.
pub async fn registry(State(state): State<Arc<AppState>>) -> Json<Value> {
    super::structured_memory::off_worker(move || Json(views::full_registry(&state.home, &governed_registry(&state))))
        .await
}

pub async fn tools(State(state): State<Arc<AppState>>) -> Json<Value> {
    super::structured_memory::off_worker(move || tools_report(&state)).await
}

fn tools_report(state: &AppState) -> Json<Value> {
    let extras = crate::netconnect::NetconnectConfig::from_config(state.cfg.as_ref())
        .map(|cfg| crate::netconnect::tools::catalog_rows(&cfg))
        .unwrap_or_default();
    let mut report = views::list_wired_tools_with(&super::registered_paths(), &extras);
    let config = crate::common::config::AppConfig::load(&state.home.config_path());
    for row in report["tools"].as_array_mut().unwrap() {
        let path = row["path"].as_str().unwrap_or("");
        if path.starts_with("/api/agent/") && path != "/api/agent/checks" {
            let enabled = config.as_ref().is_ok_and(|cfg| cfg.flag_is_true("agentic.enabled"));
            row["enabled"] = json!(enabled);
            if !enabled {
                row["ready"] = json!(false);
                row["unavailable_reason"] = json!("agentic layer disabled or config unreadable");
            }
        }
    }
    Json(report)
}

/// Read-only LAN panel. The query string is ignored. No method but GET is routed.
///
/// Rows come only from `state.netconnect_sources` through `panel_sources`
/// (which calls `collect_passive`). Those sources are fixed at startup.
/// Collection runs on the blocking pool: it reads local files and, on macOS,
/// waits on fixed `arp`/`netstat` children, so no async worker waits on it.
pub async fn netconnect_panel(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let cfg = crate::netconnect::NetconnectConfig::from_config(state.cfg.as_ref())
        .map_err(|err| ApiError::from_err(StatusCode::BAD_REQUEST, &err))?;
    let body = super::structured_memory::off_worker(move || {
        crate::netconnect::tools::panel_sources(&cfg, &state.netconnect_sources)
    })
    .await
    .map_err(|err| ApiError::from_err(StatusCode::BAD_GATEWAY, &err))?;
    Ok(Json(body))
}

/// Diagnostics tier: one TCP connect per configured target and port.
///
/// The query string is ignored and no method but GET is routed, so the
/// browser supplies nothing: targets, ports and limits come from config. The
/// dial loop runs inside this request future, so the server dropping the
/// request stops it; the run deadline (at most 60 seconds) bounds it
/// otherwise. A gate refusal is 409. A run cut short by the budget is 200
/// with `ok: false`, `code: NETCONNECT_BUDGET`, and the partial results.
pub async fn netconnect_diag(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let cfg = crate::netconnect::NetconnectConfig::from_config(state.cfg.as_ref())
        .map_err(|err| ApiError::from_err(StatusCode::BAD_REQUEST, &err))?;
    let body = crate::netconnect::tools::call_diag(&cfg, &state.netconnect_rate, crate::netconnect::LiveConnector)
        .await
        .map_err(|err| {
            let status = if err.is("NETCONNECT_DISABLED") || err.is("NETCONNECT_REFUSED") {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_GATEWAY
            };
            ApiError::from_err(status, &err)
        })?;
    Ok(Json(body))
}

pub async fn skills(State(state): State<Arc<AppState>>) -> Json<Value> {
    super::structured_memory::off_worker(move || {
        Json(views::list_wired_skills(&state.home, &governed_registry(&state)))
    })
    .await
}

// ---------------------------------------------------------------- web

fn web_err(e: &HarnessError) -> ApiError {
    let status = match e.code.as_str() {
        "WEB_DISABLED"
        | "WEB_ALLOWLIST_EMPTY"
        | "WEB_BUSY"
        | "WEB_SEARCH_PACED"
        | "WEB_SEARCH_COOLDOWN"
        | crate::server::state::WINDOW_CHANGED => StatusCode::CONFLICT,
        "WEB_PERMISSION_DENIED" | "WEB_MODE_CONFIRM_REQUIRED" => StatusCode::FORBIDDEN,
        "WEB_RULE_UNKNOWN" => StatusCode::NOT_FOUND,
        "MODEL_SELECTION_REJECTED" => StatusCode::UNPROCESSABLE_ENTITY,
        "WEB_FETCH_FAILED" | "WEB_DNS" | "WEB_CLEAR_FAILED" => StatusCode::BAD_GATEWAY,
        _ => StatusCode::BAD_REQUEST,
    };
    // Fixed public guidance only; upstream exception bodies never reach the UI.
    let message = match e.code.as_str() {
        "WEB_BAD_URL" => "Use an exact HTTP(S) URL for fetch/check, not a wildcard or prose; /web allow takes patterns such as https://www.example.org/* or https://*.example.org/*. Use /web fetch URL --crawl or /web research --url URL <question> for permitted internal links; /help web shows examples.",
        "WEB_HOST_DENIED" => "This exact URL is outside the current shared-home allowlist. Run /web check URL; www and apex hosts are distinct. Only an administrator can grant a matching rule.",
        "WEB_BLOCKED" => "This URL is on the shared-home web block list. /web status lists blocked rules; an administrator can remove one with /web unblock.",
        "WEB_MODE_CONFIRM_REQUIRED" => "Switching to the block list lets every public URL that is not blocked be read. Confirm it in the console dialog, or pass --confirm to cgagentharness web mode denylist.",
        "WEB_BLOCKLIST_FULL" => "The block list is at its rule cap (web.max_rules, restart-only); nothing was added. Remove entries with /web unblock, or raise web.max_rules in config.yaml and restart.",
        "WEB_ALLOWLIST_EMPTY" => "No content URLs are permitted. An administrator must add an exact URL or explicit wildcard using /web allow, e.g. /web allow https://www.example.org/*. For /web search with web.search.provider auto, a saved SerpAPI or Tavily key needs no URL rule; public Google needs https://www.google.com/*.",
        "WEB_GROUP_UNKNOWN" => "Unknown source group. /web status lists groups; add rules with /web allow PATTERN --group NAME.",
        "WEB_POLICY_INVALID" => "Invalid URL rule, group or seed, or a saved policy over web.max_rules. Each seed must be inside a requested rule; the entire grant was refused. After lowering web.max_rules, raise it again and restart, then /web deny extra rules.",
        "WEB_ALLOWLIST_FULL" => "The shared allowlist is at its rule cap (web.max_rules, restart-only); the entire grant was refused. Remove unused rules with /web deny, or raise web.max_rules in config.yaml and restart.",
        "WEB_DISABLED" => "Web access is disabled for this home. An administrator can enable it with /web on; URL permission is still required.",
        // These messages are constructed by the search router from fixed text, hop names and the local cooldown.
        // A spent day (`web_units`) is fixed text too, and may carry the
        // router's note that the URL policy refused the public Google fallback.
        "WEB_GOOGLE_PERMISSION" | "WEB_GOOGLE_BLOCKED" | "WEB_GOOGLE_CHALLENGE" | "WEB_GOOGLE_UNREADABLE"
        | "WEB_SEARCH_COOLDOWN" | "WEB_SEARCH_DAILY_CAP" => &e.message,
        "WEB_SEARCH_KEY_REJECTED" => "The configured SerpAPI or Tavily key was rejected. Check API Keys; no fallback was attempted.",
        "WEB_SEARCH_QUOTA" => "SerpAPI or Tavily quota or rate limit reached, and no enabled fallback hop answered.",
        "WEB_SEARCH_PROVIDER" => "The search provider could not be reached or returned an error, and no enabled fallback hop answered (web.search.fallback_*). Nothing was fabricated; retry in a moment.",
        // Fixed text: the ledger's own message can carry SQLite's error (`private_sqlite::connect`).
        "WEB_UNITS_UNAVAILABLE" => "The local count of paid web requests cannot be read, so Tavily and SerpAPI requests are refused, and no enabled fallback hop answered. Restore tools/web_units.sqlite in the harness home, or delete it together with tools/web_units.established to count today again from zero. Public Google needs https://www.google.com/* allowed.",
        "WEB_SEARCH_PACED" => "Public Google searches stay at least 3 seconds apart, and the next one could not start within web.request_seconds. Wait a moment, then retry.",
        "WEB_SEARCH_KEY_MISSING" => "web.search.provider names a keyed provider (serpapi or tavily) whose key is not active. Add it in API Keys, or set web.search.provider to auto and restart.",
        "WEB_RULE_UNKNOWN" => "No rule has that ID or pattern, so nothing was removed. /web status lists rule IDs and patterns; www and apex hosts, and patterns with and without /*, are different rules.",
        "WEB_NO_LAST" => "No saved extract yet. Run /web fetch URL or /web pages <query> first, then /web inject.",
        "WEB_DNS" => "The host did not resolve to a usable public address. Check the exact host (www and apex are distinct).",
        "WEB_FETCH_FAILED" => "The page could not be fetched (connection, TLS or HTTP error). Nothing was saved.",
        "WEB_TIMEOUT" => "The read did not finish within web.request_seconds. Nothing was saved; retry or pick a smaller page.",
        "WEB_REDIRECT_REFUSED" => "This redirect was refused. Check the final URL and its permission before fetching it directly.",
        "WEB_POLICY_UNAVAILABLE" => "The shared URL policy file is missing or unreadable, so web reads are refused. An administrator's /web allow creates it; an unreadable file is never reset.",
        "WEB_POLICY_CHANGED" => "The URL policy changed during this request; nothing was delivered. Retry.",
        "WEB_BAD_QUERY" => "The query, result count or --group was refused. Use 1–200 characters with searchable words (research: 1–2,000), --count 1–10 and a group /web status lists.",
        "MODEL_SELECTION_REJECTED" => "The selected model could not be confirmed local: an Ollama cloud model (a :cloud or -cloud tag, or an alias whose /api/show names a remote host) sends the prompt off this machine, and an unreadable /api/show is refused too. Web research needs a local model: choose one with /model use.",
        crate::server::state::WINDOW_CHANGED => "The local model's loaded window changed or could not be read; nothing was sent. Check that Ollama is running, then run the research again.",
        // One search, read, crawl or research run holds the web at a time, and
        // research also holds the local model; `/web` commands do not wait.
        "WEB_BUSY" => "Another web search, read or research run is in progress, or the local model is busy; they run one at a time. /web job shows a running research job. Retry when it finishes.",
        // Any other code is its own message: no upstream text reaches the
        // reply (tests/panels.rs).
        _ => &e.code,
    };
    ApiError::new(status, &e.code, message).details(read_failure_details(e))
}

/// The site's HTTP status and the Firecrawl fallback's code and status, when a
/// read failed: numbers and fixed code names only, never upstream text.
fn read_failure_details(e: &HarnessError) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    if matches!(e.code.as_str(), "WEB_FETCH_FAILED" | "WEB_REDIRECT_REFUSED") {
        for key in ["status", "fallback_status"] {
            if let Some(n) = e.details.get(key).and_then(serde_json::Value::as_u64) {
                out.insert(key.into(), n.into());
            }
        }
        let code = e.details.get("fallback").and_then(serde_json::Value::as_str);
        if let Some(code) = code.filter(|c| c.len() <= 64 && c.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')) {
            out.insert("fallback".into(), code.into());
        }
    }
    serde_json::Value::Object(out)
}

fn web_enabled(state: &AppState) -> bool {
    state.settings.lock().unwrap_or_else(|p| p.into_inner()).web_enabled
}

/// Run one web policy read or edit on the blocking pool. Each takes the policy
/// lock, reads or fsyncs the policy file, and `status` may ask the OS
/// credential store for a saved key, which can block on a locked store.
async fn web_blocking<T: Send + 'static>(
    state: &Arc<AppState>,
    work: impl FnOnce(&crate::server::web_search::WebTool, bool) -> T + Send + 'static,
) -> T {
    let (web, enabled) = (state.web_snapshot(), web_enabled(state));
    super::structured_memory::off_worker(move || work(&web, enabled)).await
}

pub async fn web_status(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
) -> ApiResult<Json<Value>> {
    // Every other caller of `status` is administrator-only; this read is not.
    let result_reads = super::auth::may_read_search_results(&state, user.as_deref());
    let owner = super::auth::context_owner(user);
    let mut status = web_blocking(&state, move |web, enabled| web.status(enabled, &owner))
        .await
        .map_err(|e| web_err(&e))?;
    if !result_reads {
        status["search_result_reads"] = json!(false);
    }
    Ok(Json(status))
}

/// Change one console setting the way `model_select` does: mutate a copy, save
/// it, and publish it only after the save succeeded, so a failed save leaves the
/// live value unchanged. `settings_save` orders the writers, so concurrent
/// toggles cannot save out of order or lose one another's change; the settings
/// lock is held only to copy and to publish, never across the fsync'd write, so
/// readers (`current_model`, the web switch) never wait for a save. The write
/// runs off the async workers, and `event` is audited with it: a client that
/// disconnects drops the handler, not the save.
pub(crate) async fn commit_setting(
    state: &Arc<AppState>,
    event: Value,
    change: impl FnOnce(&mut crate::common::home::HarnessSettings) + Send + 'static,
) -> ApiResult<crate::common::home::HarnessSettings> {
    let state = state.clone();
    super::structured_memory::off_worker(move || {
        let _order = state.settings_save.lock().unwrap_or_else(|p| p.into_inner());
        let mut snapshot = state.settings.lock().unwrap_or_else(|p| p.into_inner()).clone();
        change(&mut snapshot);
        snapshot
            .save(&state.home)
            .map_err(|e| ApiError::from_err(StatusCode::BAD_GATEWAY, &e))?;
        *state.settings.lock().unwrap_or_else(|p| p.into_inner()) = snapshot.clone();
        state.audit.log(event);
        Ok(snapshot)
    })
    .await
}

pub async fn web_toggle(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<ToggleRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    let event = json!({"event": "web.enabled_set", "owner": owner, "enabled": req.enabled});
    let snapshot = commit_setting(&state, event, move |s| s.web_enabled = req.enabled).await?;
    let (web, enabled) = (state.web_snapshot(), snapshot.web_enabled);
    super::structured_memory::off_worker(move || web.status(enabled, &owner))
        .await
        .map(Json)
        .map_err(|e| web_err(&e))
}

/// Change the shared URL policy, audit `event` once the change is saved, and
/// answer with the new policy. One closure does all three: a client that
/// disconnects drops the handler, not the change.
///
/// Counted, not fail-closed: a refused change must not add a policy line, and
/// this handler cannot roll the policy file back in one step. A dropped line
/// is in `audit_gap`.
async fn change_policy(
    state: &Arc<AppState>,
    owner: String,
    event: Value,
    change: impl FnOnce(&crate::server::web_search::WebTool) -> crate::common::errors::Result<()> + Send + 'static,
) -> ApiResult<Json<Value>> {
    let recorder = state.clone();
    web_blocking(state, move |web, enabled| {
        change(web)?;
        recorder.audit.log(event);
        web.status(enabled, &owner)
    })
    .await
    .map(Json)
    .map_err(|e| web_err(&e))
}

/// Who changed the shared URL rules, how, and how many. Counts only: the
/// patterns stay in the policy file.
fn rules_event(owner: &str, action: &str, rules: usize) -> Value {
    json!({"event": "web.policy_rules", "owner": owner, "action": action, "rules": rules})
}

pub async fn web_allow(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<WebRuleRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    let patterns = req.patterns();
    let event = rules_event(&owner, "allow", patterns.len());
    change_policy(&state, owner, event, move |web| {
        web.save_allow_rules(&patterns, &req.group, &req.seeds)
    })
    .await
}

pub async fn web_deny(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<WebUrlRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    let event = rules_event(&owner, "deny", 1);
    change_policy(&state, owner, event, move |web| web.save_deny(&req.url)).await
}

pub async fn web_mode(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<WebModeRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    let event = json!({"event": "web.policy_mode", "owner": owner, "mode": req.mode, "confirmed": req.confirm});
    change_policy(&state, owner, event, move |web| web.save_mode(req.mode, req.confirm)).await
}

pub async fn web_block(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<WebBlockRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    let event = rules_event(&owner, "block", req.urls.len());
    change_policy(&state, owner, event, move |web| web.save_block_rules(&req.urls)).await
}

pub async fn web_unblock(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<WebUrlRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    let event = rules_event(&owner, "unblock", 1);
    change_policy(&state, owner, event, move |web| web.save_unblock(&req.url)).await
}

pub async fn web_fetch(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<WebFetchRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    let enabled = web_enabled(&state);
    let web = state.web_snapshot();
    if req.crawl {
        return web
            .crawl(&req.targets(), req.group.as_deref(), enabled, &state.audit)
            .await
            .map(Json)
            .map_err(|e| web_err(&e));
    }
    if let Some(url) = req.url.as_deref().filter(|_| req.group.is_none()) {
        return web
            .fetch(url, enabled, &state.audit, &owner)
            .await
            .map(Json)
            .map_err(|e| web_err(&e));
    }
    web.fetch_many(&req.targets(), req.group.as_deref(), enabled, &state.audit, &owner)
        .await
        .map(Json)
        .map_err(|e| web_err(&e))
}

pub async fn web_check(
    State(state): State<Arc<AppState>>,
    ValidJson(req): ValidJson<WebFetchRequest>,
) -> ApiResult<Json<Value>> {
    web_blocking(&state, move |web, enabled| {
        web.check_urls(&req.targets(), req.group.as_deref(), enabled)
    })
    .await
    .map(Json)
    .map_err(|e| web_err(&e))
}

pub async fn web_search(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<WebSearchRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    let enabled = web_enabled(&state);
    if req.engine.as_deref() == Some("google") {
        if req.group.is_some() {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "WEB_BAD_QUERY",
                "Google search cannot use a local source group",
            ));
        }
        let (query, count) = match crate::server::web_intent::parse_with_count(&req.query, req.count) {
            crate::server::web_intent::WebIntentParse::Rewrite(intent) => (intent.query(), intent.count),
            crate::server::web_intent::WebIntentParse::PassThrough => (req.query.clone(), req.count),
            crate::server::web_intent::WebIntentParse::Invalid(message) => {
                return Err(ApiError::new(StatusCode::BAD_REQUEST, "WEB_BAD_QUERY", message));
            }
        };
        return state
            .web_snapshot()
            .google_search(&query, count, enabled, &state.audit)
            .await
            .map(Json)
            .map_err(|e| web_err(&e));
    }
    state
        .web_snapshot()
        .search_with_count(
            &req.query,
            req.group.as_deref(),
            req.count,
            enabled,
            &state.audit,
            &owner,
        )
        .await
        .map(Json)
        .map_err(|e| web_err(&e))
}

pub async fn web_inject(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    web_blocking(&state, move |web, enabled| web.inject(enabled, &owner))
        .await
        .map(Json)
        .map_err(|e| web_err(&e))
}

pub async fn mcp_status(
    State(state): State<Arc<AppState>>,
    role: Option<axum::Extension<crate::common::authz::Role>>,
) -> Json<Value> {
    // The account gate parses the stored role once and hands it over as an
    // extension. Accounts off: the single local user holds full authority.
    let role = role.map(|r| r.0).unwrap_or(crate::common::authz::Role::Admin);
    let mut status = state.mcp.status(role);
    status["memory_gateway"] = super::super::mcp_server::configuration_status(&state.cfg);
    Json(status)
}

pub async fn mcp_call(
    State(state): State<Arc<AppState>>,
    role: Option<axum::Extension<crate::common::authz::Role>>,
    ValidJson(req): ValidJson<McpCallRequest>,
) -> ApiResult<Json<Value>> {
    // The gate already refused an unparseable stored role; a missing extension
    // means accounts are off and the single local user holds full authority.
    let role = role.map(|r| r.0).unwrap_or(crate::common::authz::Role::Admin);
    let arguments = if req.arguments.is_null() {
        json!({})
    } else {
        req.arguments
    };
    let result = state
        .mcp
        .call(
            role,
            &req.server,
            &req.tool,
            arguments,
            req.confirm,
            &state.mcp_tool_allowlist(),
            &state.home.root,
            &state.audit,
            &state.shim.exe,
        )
        .await
        .map_err(|e| {
            let status = match e.code.as_str() {
                "MCP_CONFIRM_REQUIRED"
                | "TOOL_DENIED"
                | "MCP_UNKNOWN_SERVER"
                | "MCP_UNKNOWN_TOOL"
                | "MCP_DISABLED"
                | "MCP_SSRF_DENIED"
                | "MCP_HOME_REFUSED"
                | "MCP_ROLE_REFUSED"
                | "MCP_CAPABILITY_REFUSED"
                | "MCP_CONTAINMENT_UNAVAILABLE" => StatusCode::FORBIDDEN,
                "VALIDATION_ERROR" | "CONFIG_ERROR" => StatusCode::BAD_REQUEST,
                "HARD_SANDBOX_UNAVAILABLE" => StatusCode::SERVICE_UNAVAILABLE,
                "MCP_TIMEOUT" => StatusCode::GATEWAY_TIMEOUT,
                _ => StatusCode::BAD_GATEWAY,
            };
            ApiError::from_err(status, &e)
        })?;
    Ok(Json(json!({"ok": true, "result": result})))
}

pub async fn web_forget(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    web_blocking(&state, move |web, enabled| web.forget(enabled, &owner))
        .await
        .map(Json)
        .map_err(|e| web_err(&e))
}

pub async fn web_research(State(state): State<Arc<AppState>>, req: Request<Body>) -> ApiResult<Json<Value>> {
    let owner = super::auth::web_owner(&state, &req)?;
    let ValidJson(body) = ValidJson::<WebResearchRequest>::from_request(req, &()).await?;
    crate::server::web_research::run_request(state, &owner, &body)
        .await
        .map(Json)
        .map_err(|e| web_err(&e))
}

/// `POST /api/web/research/jobs`: the same research as `/api/web/research`, run
/// detached. Refusals before the run holds its gates come back here; a started
/// run answers 202 with its job id.
pub async fn web_research_job_start(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let owner = super::auth::web_owner(&state, &req)?;
    let ValidJson(body) = ValidJson::<WebResearchRequest>::from_request(req, &()).await?;
    crate::server::web_research::start_job(state, owner, body)
        .await
        .map(|job| (StatusCode::ACCEPTED, Json(job)))
        .map_err(|e| web_err(&e))
}

pub async fn web_research_jobs(State(state): State<Arc<AppState>>, req: Request<Body>) -> ApiResult<Json<Value>> {
    let owner = super::auth::web_owner(&state, &req)?;
    Ok(Json(json!({"jobs": state.web.research_jobs.list(&owner)})))
}

pub async fn web_research_job(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(job_id): axum::extract::Path<String>,
    req: Request<Body>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::web_owner(&state, &req)?;
    if !crate::common::is_lower_hex(&job_id, 32) {
        return Err(ApiError::bad_request(
            "INVALID_JOB_ID",
            "job_id must be 32 lowercase hex characters",
        ));
    }
    crate::server::web_research::deliver_job(&state, &owner, &job_id)
        .await
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "WEB_JOB_NOT_FOUND", "no such research job"))
}

pub async fn web_cancel(State(state): State<Arc<AppState>>, req: Request<Body>) -> ApiResult<Json<Value>> {
    let owner = super::auth::web_owner(&state, &req)?;
    state
        .web_snapshot()
        .research
        .cancel(&owner)
        .map(|cancelled| Json(json!({"cancelled":cancelled})))
        .map_err(|e| web_err(&e))
}

// ---------------------------------------------------------------- memory

fn memory_payload(state: &AppState) -> ApiResult<Value> {
    let enabled = state.settings.lock().unwrap_or_else(|p| p.into_inner()).memory_enabled;
    let mut payload = state
        .notes
        .status(enabled)
        .map_err(|e| ApiError::from_err(StatusCode::BAD_REQUEST, &e))?;
    payload["rag"] = rag_flags();
    payload["structured_memory"] = json!({
        "separate": true,
        "enabled": state.cfg.flag_is_true("structured_memory.enabled"),
        "episode_capture": crate::server::structured_memory::capture_available(
            &state.cfg,
            state.cfg.flag_is_true("structured_memory.enabled"),
            &crate::server::structured_memory::current_gates(state),
        ),
        "explicit_recall": crate::server::structured_memory::recall_available(
            &state.cfg,
            state.cfg.flag_is_true("structured_memory.enabled"),
            &crate::server::structured_memory::current_gates(state),
        ),
        "retrieval": crate::server::structured_memory::retrieval_available(
            &state.cfg,
            state.cfg.flag_is_true("structured_memory.enabled"),
            &crate::server::structured_memory::current_gates(state),
        ),
        "auto_retrieval": crate::server::structured_memory::auto_retrieval_available(
            &state.cfg,
            state.cfg.flag_is_true("structured_memory.enabled"),
            &crate::server::structured_memory::current_gates(state),
        ),
        "consolidation": crate::server::structured_memory::consolidation_available(
            &state.cfg,
            state.cfg.flag_is_true("structured_memory.enabled"),
            &crate::server::structured_memory::current_gates(state),
        ),
        "auto_consolidation": crate::server::structured_memory::auto_consolidation_available(
            &state.cfg,
            state.cfg.flag_is_true("structured_memory.enabled"),
            &crate::server::structured_memory::current_gates(state),
        ),
        "auto_suggest_chat": crate::server::structured_memory_suggest::available(
            state,
            crate::server::structured_memory_suggest::Source::Chat,
        ),
        "auto_suggest_coding": crate::server::structured_memory_suggest::available(
            state,
            crate::server::structured_memory_suggest::Source::Coding,
        ),
        "status_path": "/api/structured-memory",
        "prompt_toggle": "harness.json.memory_enabled remains pinned-note inclusion only",
        "session_clear": "does not delete derived episodes unless delete_derived_episodes is confirmed",
    });
    Ok(payload)
}

// `memory_payload` reads the note file: every caller runs it off the worker.
pub async fn memory_status(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    super::structured_memory::off_worker(move || memory_payload(&state).map(Json)).await
}

// Pinned notes and their inclusion are shared by every account: each change
// is audited with who made it, as `web.enabled_set` is. Ids and counts only,
// never note text.
pub async fn memory_toggle(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<ToggleRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    let event = json!({"event": "memory.enabled_set", "owner": owner, "enabled": req.enabled});
    commit_setting(&state, event, move |s| s.memory_enabled = req.enabled).await?;
    super::structured_memory::off_worker(move || memory_payload(&state).map(Json)).await
}

pub async fn memory_add(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<MemoryNoteRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    // The note file write is fsync'd: keep it and the status read off the worker.
    super::structured_memory::off_worker(move || {
        let added = state
            .notes
            .add(&req.text)
            .map_err(|e| ApiError::from_err(StatusCode::BAD_REQUEST, &e))?;
        state
            .audit
            .log(json!({"event": "memory.note_added", "owner": owner, "id": added["id"]}));
        let mut payload = memory_payload(&state)?;
        payload["added"] = added;
        Ok(Json(payload))
    })
    .await
}

pub async fn memory_forget(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<MemoryForgetRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    super::structured_memory::off_worker(move || {
        let forgotten = state
            .notes
            .forget(&req.id)
            .map_err(|e| ApiError::from_err(StatusCode::BAD_REQUEST, &e))?;
        state.audit.log(json!({"event": "memory.note_forgotten", "owner": owner,
            "id": forgotten["forgotten"], "remaining": forgotten["count"]}));
        let mut payload = memory_payload(&state)?;
        merge(&mut payload, forgotten);
        Ok(Json(payload))
    })
    .await
}

pub async fn memory_clear(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    super::structured_memory::off_worker(move || {
        let cleared = state
            .notes
            .clear()
            .map_err(|e| ApiError::from_err(StatusCode::BAD_REQUEST, &e))?;
        state
            .audit
            .log(json!({"event": "memory.notes_cleared", "owner": owner}));
        let mut payload = memory_payload(&state)?;
        merge(&mut payload, cleared);
        Ok(Json(payload))
    })
    .await
}

fn merge(target: &mut Value, extra: Value) {
    if let (Some(t), Some(e)) = (target.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            t.insert(k.clone(), v.clone());
        }
    }
}

// ---------------------------------------------------------------- keys

fn plaintext_keys(state: &AppState) -> bool {
    state
        .cfg
        .flag_is_true(crate::common::credential_store::PLAINTEXT_KEY_FILE)
}

fn with_key_store<T>(
    state: &AppState,
    body: impl FnOnce(&dyn crate::common::credential_store::CredentialStore) -> T,
) -> T {
    if let Some(store) = state.credential_store_test_override() {
        body(store)
    } else {
        let store = crate::common::credential_store::OsCredentialStore::for_home(&state.home.root);
        body(&store)
    }
}

fn key_status(state: &AppState) -> Result<Value, crate::common::errors::HarnessError> {
    let path = state.home.env_path();
    let plaintext = plaintext_keys(state);
    let (keys, warnings) = if plaintext {
        (
            env_keys::read_status(&path, &state.key_file_sources)?,
            state.credential_warnings.clone(),
        )
    } else {
        let (keys, store_warnings) = with_key_store(state, |store| {
            env_keys::store_status(store, &state.key_file_sources, &path)
        })?;
        let mut warnings = state.credential_warnings.clone();
        warnings.extend(store_warnings);
        (keys, warnings)
    };
    Ok(json!({
        "keys": keys,
        "env_file": path.display().to_string(),
        "store": if plaintext { "plaintext-file" } else { crate::common::credential_store::OS_STORE_LABEL },
        "credential_warnings": warnings,
    }))
}

pub async fn api_keys_status(State(state): State<Arc<AppState>>) -> ApiResult<Response> {
    let body = super::structured_memory::off_worker(move || key_status(&state))
        .await
        .map_err(|e| ApiError::from_err(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
    Ok(Json(body).into_response())
}

pub async fn api_keys_set(
    State(state): State<Arc<AppState>>,
    ValidJson(req): ValidJson<ApiKeysRequest>,
) -> ApiResult<Json<Value>> {
    // Keychain / Secret Service calls are synchronous and may block on the OS.
    // The audit append shares the blocking task with the write, so a dropped
    // handler cannot leave a stored key without its audit record.
    let worker = Arc::clone(&state);
    let written = super::structured_memory::off_worker(move || {
        let path = worker.home.env_path();
        // A refused request is not an update, and its names are the caller's text.
        env_keys::clean_updates(&req.keys, &req.clear)?;
        // Fail closed: names only, never values. The store write runs only
        // after the record is queued, so a full queue leaves the keys untouched.
        let mut names: Vec<String> = req.keys.keys().cloned().chain(req.clear.iter().cloned()).collect();
        names.sort();
        names.dedup();
        if worker
            .audit
            .log_required(json!({"event": "harness_api_keys_updated", "keys": names}))
            .is_err()
        {
            return Err(HarnessError::new(
                "AUDIT_NOT_RECORDED",
                "the action was not committed because its audit record could not be queued",
            ));
        }
        let written = if plaintext_keys(&worker) {
            env_keys::update_keys(&path, &req.keys, &req.clear)
        } else {
            with_key_store(&worker, |store| {
                env_keys::update_os_keys_at(Some(&path), store, &req.keys, &req.clear)
            })
        }?;
        Ok::<_, crate::common::errors::HarnessError>(written)
    })
    .await
    .map_err(|e| {
        if e.code == "AUDIT_NOT_RECORDED" {
            ApiError::audit_not_recorded()
        } else if e.code == env_keys::ENV_KEY_ERROR {
            ApiError::new(StatusCode::BAD_REQUEST, "ENV_KEY_REJECTED", e.message.clone())
        } else {
            tracing::warn!("saving a managed key failed");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "ENV_KEY_WRITE_FAILED",
                "could not store the managed key",
            )
        }
    })?;
    let mut out = written;
    let worker = Arc::clone(&state);
    let status = super::structured_memory::off_worker(move || key_status(&worker))
        .await
        .unwrap_or_else(|_| {
            let plaintext = plaintext_keys(&state);
            json!({
                "keys": env_keys::unknown_status(&state.key_file_sources, !plaintext),
                "credential_warnings": ["Update completed. Current credential status is unknown. Refresh API Keys before retrying."],
                "store": if plaintext { "plaintext-file" } else { crate::common::credential_store::OS_STORE_LABEL },
            })
        });
    out["keys"] = status["keys"].clone();
    out["credential_warnings"] = status["credential_warnings"].clone();
    out["store"] = status["store"].clone();
    Ok(Json(out))
}

// ---------------------------------------------------------------- harness runs

/// Lists and stats every accepted run record: off the async workers.
pub async fn harness_runs(State(state): State<Arc<AppState>>) -> Json<Value> {
    super::structured_memory::off_worker(move || harness_runs_report(&state)).await
}

fn harness_runs_report(state: &AppState) -> Json<Value> {
    let accepted = state.home.optimizer_runs_dir().join("accepted");
    let mut files: Vec<(std::time::SystemTime, String)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&accepted) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            // One lstat per entry; a symlink is not an accepted run record.
            let Ok(meta) = e.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            files.push((mtime, p.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string()));
        }
    }
    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    // run_id only: the absolute path embeds the operator's home directory.
    let runs: Vec<Value> = files
        .into_iter()
        .take(MAX_RUNS)
        .map(|(_, stem)| json!({"run_id": stem}))
        .collect();
    Json(json!({"count": runs.len(), "runs": runs}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A settings save holds the save order, not the settings lock: a reader
    /// on another thread gets the current value while the save is in flight.
    /// `change` stands in for the fsync'd write, which runs in the same window.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_readers_do_not_wait_for_a_save_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let home = crate::common::home::Home::at(dir.path().to_path_buf());
        let (_, state) = crate::server::build_app(crate::server::AppOptions::new(home))
            .await
            .unwrap();
        let before = state.settings.lock().unwrap().web_enabled;
        let (entered, in_save) = std::sync::mpsc::channel::<()>();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let save = tokio::spawn({
            let state = state.clone();
            async move {
                commit_setting(&state, json!({"event": "fixture"}), move |s| {
                    entered.send(()).unwrap();
                    held.recv().unwrap();
                    s.web_enabled = !s.web_enabled;
                })
                .await
            }
        });
        in_save.recv().unwrap();
        // Timed on an OS thread: a tokio timer stalled here on the old design,
        // where the runtime's own workers can wait on the same lock.
        let (read_tx, read_rx) = std::sync::mpsc::channel();
        let reader = state.clone();
        std::thread::spawn(move || {
            let _ = read_tx.send(reader.settings.lock().unwrap().web_enabled);
        });
        let read = read_rx.recv_timeout(std::time::Duration::from_secs(2));
        release.send(()).unwrap();
        let saved = save.await.unwrap().unwrap();
        assert_eq!(read.ok(), Some(before), "a reader waited for the save");
        assert_eq!(saved.web_enabled, !before);
        assert_eq!(
            state.settings.lock().unwrap().web_enabled,
            !before,
            "published after the save"
        );
    }

    /// Writers are still ordered: concurrent changes to different fields all
    /// land, in memory and on disk, though none holds the settings lock while
    /// it saves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_setting_changes_are_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let home = crate::common::home::Home::at(dir.path().to_path_buf());
        let (_, state) = crate::server::build_app(crate::server::AppOptions::new(home.clone()))
            .await
            .unwrap();
        let start = state.settings.lock().unwrap().clone();
        let mut writers = Vec::new();
        for round in 0..10 {
            for field in 0..2 {
                let state = state.clone();
                writers.push(tokio::spawn(async move {
                    commit_setting(&state, json!({"event": "fixture"}), move |s| match field {
                        0 => s.web_enabled = !s.web_enabled,
                        _ => s.memory_enabled = !s.memory_enabled,
                    })
                    .await
                    .map(|_| round)
                }));
            }
        }
        for writer in writers {
            writer.await.unwrap().unwrap();
        }
        // Ten flips each: back where they started, only if no flip was lost.
        let live = state.settings.lock().unwrap().clone();
        assert_eq!(
            (live.web_enabled, live.memory_enabled),
            (start.web_enabled, start.memory_enabled)
        );
        let saved = crate::common::home::HarnessSettings::load(&home).unwrap();
        assert_eq!(
            (saved.web_enabled, saved.memory_enabled),
            (start.web_enabled, start.memory_enabled)
        );
    }

    #[test]
    fn a_spent_search_day_shows_its_router_text() {
        let message = "web.search.serpapi_units_per_day is spent for today (UTC); no serpapi request was sent \
                       The URL policy permits no public Google fallback; /web allow https://www.google.com/* permits it.";
        let shown = web_err(&HarnessError::new("WEB_SEARCH_DAILY_CAP", message));
        assert_eq!(shown.code, "WEB_SEARCH_DAILY_CAP");
        assert_eq!(shown.message, message);
    }

    #[test]
    fn a_lost_paid_ledger_names_its_files_and_not_the_sqlite_error() {
        let shown = web_err(&HarnessError::new(
            crate::server::web_units::UNITS_UNAVAILABLE,
            "database refused: /private/path",
        ));
        assert_eq!(shown.code, "WEB_UNITS_UNAVAILABLE");
        for file in [
            crate::server::web_units::LEDGER_FILE,
            crate::server::web_units::MARKER_FILE,
        ] {
            assert!(shown.message.contains(&format!("tools/{file}")), "{}", shown.message);
        }
        assert!(!shown.message.contains("/private/path"));
    }
}
