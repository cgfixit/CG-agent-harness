//! `/api/auth/*`: per-user sessions and RBAC, plus `/api/audit`. Port of
//! `harness/auth_routes.py`. The account routes return 503 `AUTH_DISABLED`
//! unless `auth.enabled` is the literal true; `/api/audit` reads the audit log
//! without the account store.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde_json::{json, Value};

use crate::common::auth_store::{AccountChange, AuthManager, UserSummary};
use crate::common::authn::validate_role;
use crate::common::authz;
use crate::common::errors::HarnessError;
use crate::server::errors::{ApiError, ApiResult};
use crate::server::schemas::*;
use crate::server::state::AppState;

pub const SESSION_COOKIE: &str = "cgagentharness_session";
const ROLE_OPERATOR: &str = "operator";
const PERM_DENIED: &str = "AUTH_PERMISSION_DENIED";

async fn run_password_operation<T>(
    permits: Arc<tokio::sync::Semaphore>,
    operation: impl FnOnce() -> ApiResult<T> + Send + 'static,
) -> ApiResult<T>
where
    T: Send + 'static,
{
    let permit = permits
        .acquire_owned()
        .await
        .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "AUTH_ERROR", "auth task failed"))?;
    tokio::task::spawn_blocking(move || {
        // Keep the permit with the unabortable blocking task, not its HTTP
        // handler. A reset client must not bypass the scrypt memory bound.
        let _permit = permit;
        operation()
    })
    .await
    .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "AUTH_ERROR", "auth task failed"))?
}

/// Account changes that rewrite the account database (`AuthManager::persist`
/// replaces every row in one transaction while holding the lock each guarded
/// request's session check needs) run on the blocking pool. They do not take a
/// password permit: no scrypt runs, and a disable or logout must not queue
/// behind sign-ins. The closure holds the whole change, its audit line and any
/// owner retirement, so a dropped request never commits half of it.
async fn account_change<T: Send + 'static>(change: impl FnOnce() -> ApiResult<T> + Send + 'static) -> ApiResult<T> {
    super::structured_memory::off_worker(change).await
}

fn manager(state: &AppState) -> ApiResult<&AuthManager> {
    state.auth.as_deref().ok_or_else(manager_missing)
}

fn cookie_value(req: &Request<Body>) -> Option<String> {
    session_cookie(req.headers())
}

pub(super) fn session_cookie(headers: &axum::http::HeaderMap) -> Option<String> {
    let mut found = None;
    let parts = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|raw| raw.split(';'));
    for part in parts {
        // A segment with no `=` is skipped, not fatal. `?` here would return
        // from the whole function, so one nameless cookie ahead of ours -- a
        // trailing `;`, or `document.cookie = "v"` from any other app on
        // 127.0.0.1, since cookies are not port-scoped -- would hide a valid
        // session and lock the operator out of the console.
        let Some((k, v)) = part.trim().split_once('=') else {
            continue;
        };
        if k.trim() == SESSION_COOKIE {
            // A second one is planted (cookies are not port-scoped, and the
            // browser sends a longer-path one first): trust neither.
            if found.is_some() {
                return None;
            }
            found = Some(v.trim().to_string());
        }
    }
    found
}

fn set_cookie(resp: &mut Response, value: &str, secure: bool) {
    let suffix = if secure { "; Secure" } else { "" };
    let v = format!("{SESSION_COOKIE}={value}; HttpOnly; SameSite=Strict; Path=/{suffix}");
    if let Ok(hv) = HeaderValue::from_str(&v) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
}

fn clear_cookie(resp: &mut Response, secure: bool) {
    let suffix = if secure { "; Secure" } else { "" };
    let v = format!("{SESSION_COOKIE}=; Max-Age=0; HttpOnly; SameSite=Strict; Path=/{suffix}");
    if let Ok(hv) = HeaderValue::from_str(&v) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
}

fn map_auth_error(e: &HarnessError) -> ApiError {
    match e.code.as_str() {
        "PASSWORD_POLICY" => ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "AUTH_POLICY", e.message.clone()),
        "AUTH_PERMISSION_DENIED" => denied(),
        "AUTH_USER_NOT_FOUND" => ApiError::new(StatusCode::NOT_FOUND, &e.code, e.message.clone()),
        "AUTH_LAST_ADMIN" => ApiError::new(StatusCode::FORBIDDEN, &e.code, e.message.clone()),
        "AUTH_USER_EXISTS" | "AUTH_LIMIT" => ApiError::new(StatusCode::CONFLICT, &e.code, e.message.clone()),
        // Only the wait crosses the wire; the stored details also name the account.
        "AUTH_ACCOUNT_LOCKED" => ApiError::new(StatusCode::LOCKED, &e.code, e.message.clone())
            .details(json!({"retry_after_sec": e.details.get("retry_after_sec").cloned().unwrap_or(Value::Null)})),
        "AUTH_LOGIN_FAILED" => ApiError::new(StatusCode::UNAUTHORIZED, &e.code, e.message.clone()),
        _ => ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "AUTH_ERROR", e.message.clone()),
    }
}

pub(crate) fn actor(state: &AppState, req: &Request<Body>) -> ApiResult<UserSummary> {
    if let Some(user) = req.extensions().get::<UserSummary>() {
        return Ok(user.clone());
    }
    let mgr = manager(state)?;
    let token = cookie_value(req).unwrap_or_default();
    let unauthorized = || ApiError::new(StatusCode::UNAUTHORIZED, "AUTH_REQUIRED", "authentication required");
    mgr.validated_account(&token).ok_or_else(unauthorized)
}

/// The gate's session lookup, on the blocking pool. `validated_account` slides
/// the idle window with a SQLite write, waiting for any write in flight
/// first; neither may stall an async worker. The future borrows nothing from
/// the request, so the gate stays `Send`.
pub(crate) fn session_account(
    state: &AppState,
    req: &Request<Body>,
) -> impl std::future::Future<Output = ApiResult<UserSummary>> + Send + 'static {
    let known = req.extensions().get::<UserSummary>().cloned();
    let mgr = state.auth.clone();
    let token = cookie_value(req).unwrap_or_default();
    async move {
        if let Some(user) = known {
            return Ok(user);
        }
        let unauthorized = || ApiError::new(StatusCode::UNAUTHORIZED, "AUTH_REQUIRED", "authentication required");
        let Some(mgr) = mgr else {
            return Err(manager_missing());
        };
        if token.is_empty() {
            return Err(unauthorized());
        }
        super::structured_memory::off_worker(move || mgr.validated_account(&token))
            .await
            .ok_or_else(unauthorized)
    }
}

/// What the gate authorized, kept so a body extractor can reread it once the
/// body has arrived. A client may take as long as it likes to send a body;
/// an account disabled, deleted, demoted or reset meanwhile must not complete
/// the request it was authorized for (`schemas::ValidJson`, the attachment
/// and notes uploads).
#[derive(Clone)]
pub(crate) struct SessionRecheck {
    mgr: Arc<AuthManager>,
    token: String,
    user_id: String,
    capability: Option<authz::Capability>,
}

impl SessionRecheck {
    pub(crate) fn new(
        state: &AppState,
        req: &Request<Body>,
        account: &UserSummary,
        capability: Option<authz::Capability>,
    ) -> Option<Self> {
        Some(Self {
            mgr: state.auth.clone()?,
            token: cookie_value(req)?,
            user_id: account.user_id.clone(),
            capability,
        })
    }

    /// Reread the session and the account on the blocking pool: 401 when the
    /// sign-in no longer validates or names another account, 403 when the
    /// current role no longer grants what the gate granted.
    pub(crate) async fn verify(self) -> ApiResult<()> {
        super::structured_memory::off_worker(move || self.verify_now()).await
    }

    fn verify_now(&self) -> ApiResult<()> {
        let unauthorized = || ApiError::new(StatusCode::UNAUTHORIZED, "AUTH_REQUIRED", "authentication required");
        let current = self
            .mgr
            .validated_account(&self.token)
            .filter(|user| user.user_id == self.user_id)
            .ok_or_else(unauthorized)?;
        let own = self.capability == Some(authz::Capability::OwnAccount);
        if current.must_change_password && !own {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "AUTH_PASSWORD_CHANGE_REQUIRED",
                "replace the bootstrap password before using the harness",
            ));
        }
        // No capability means a method passthrough: the router answers 405
        // and no handler reads the body.
        let granted = self
            .capability
            .is_none_or(|capability| authz::grants_stored(&current.role, capability));
        if granted {
            Ok(())
        } else {
            Err(denied())
        }
    }
}

fn manager_missing() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "AUTH_DISABLED",
        "authentication is not enabled",
    )
}

/// Request-owned web state uses the authenticated account; explicitly disabled
/// authentication has one documented local operator namespace.
pub(super) fn web_owner(state: &AppState, req: &Request<Body>) -> ApiResult<String> {
    if state.auth.is_some() {
        actor(state, req).map(|u| u.user_id)
    } else {
        Ok("local".into())
    }
}

pub(super) fn context_owner(user: Option<Extension<UserSummary>>) -> String {
    user.map(|u| u.user_id.clone()).unwrap_or_else(|| "local".into())
}

/// Whether this request's sign-in still holds `capability`, for long work to
/// ask after every wait. Keeps only the cookie's digest, and reads committed
/// state without a SQLite touch. A home without accounts always does.
pub(super) fn sign_in_permits(
    state: &AppState,
    user: Option<Extension<UserSummary>>,
    headers: &axum::http::HeaderMap,
    capability: authz::Capability,
) -> Arc<dyn Fn() -> bool + Send + Sync> {
    let auth = state.auth.clone();
    let owner = context_owner(user);
    let key = session_cookie(headers).map(|t| crate::common::authn::hash_token(&t));
    Arc::new(move || {
        auth.as_ref().is_none_or(|mgr| {
            key.as_ref()
                .is_some_and(|key| mgr.session_permits(key, &owner, capability))
        })
    })
}

/// Whether this caller's web turns may read the exact URLs their own searches
/// list (`web.search.result_reads`). Only an administrator, who could add the
/// same URL to the policy anyway, so a listing grants nothing the account
/// lacks. Every other role stays bound by the URL policy administrators keep.
/// A home without accounts has one local user, who owns the policy file.
pub(crate) fn may_read_search_results(state: &AppState, user: Option<&UserSummary>) -> bool {
    match user {
        Some(account) => authz::is_role(&account.role, authz::Role::Admin),
        None => state.auth.is_none(),
    }
}

fn denied() -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, PERM_DENIED, "denied")
}

fn require_user_admin(account: &UserSummary) -> ApiResult<()> {
    if !authz::is_role(&account.role, authz::Role::Admin) || account.must_change_password {
        return Err(denied());
    }
    Ok(())
}

/// The actor's authority as stored now. The check before the body parse, the
/// blocking-pool queue and the password-permit wait can be stale by the time
/// the change runs.
fn require_current_admin(mgr: &AuthManager, account: &UserSummary) -> ApiResult<()> {
    match mgr.get_user(&account.username) {
        Some(current) if !current.disabled && current.user_id == account.user_id => require_user_admin(&current),
        _ => Err(denied()),
    }
}

fn user_payload(u: &UserSummary) -> Value {
    json!({
        "username": u.username,
        "role": u.role,
        "user_id": u.user_id,
        "disabled": u.disabled,
        "created_ts": u.created_ts,
        "last_login_ts": u.last_login_ts,
        "locked": crate::common::authn::is_locked(u.locked_until_ts, crate::common::now_ts()),
        "must_change_password": u.must_change_password,
    })
}

/// The caller's own account identity. `user_id` is the stable owner namespace,
/// not a credential. This is not the administrator directory. `capabilities`
/// lets the console hide controls the role would only see refused (#965);
/// the gate stays authoritative.
fn account_identity(account: &UserSummary) -> Value {
    json!({
        "username": account.username,
        "role": account.role,
        "user_id": account.user_id,
        "must_change_password": account.must_change_password,
        "capabilities": crate::common::authz::capabilities_for_stored(&account.role),
    })
}

/// Public, so the sign-in screen can name the setup code before any session
/// exists. It reports only whether that code still works, never the code.
pub async fn setup_status(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let mgr = manager(&state)?;
    Ok(Json(json!({
        "enabled": true,
        "setup_code": mgr.setup_code_active(),
    })))
}

pub async fn login(
    State(state): State<Arc<AppState>>,
    scheme: Option<Extension<crate::server::transport::ListenerScheme>>,
    ValidJson(req): ValidJson<AuthLoginRequest>,
) -> ApiResult<Response> {
    manager(&state)?;
    let st = state.clone();
    // The audit lines go with the commit, as `account_change` keeps them: the
    // blocking task finishes a sign-in (and any session it ends at the cap)
    // even when the client hangs up and this handler is dropped.
    let (result, user) = run_password_operation(state.auth_operation_permits.clone(), move || {
        let mgr = manager(&st)?;
        let result = mgr
            .login(&req.username, &req.password)
            .map_err(|e| map_auth_error(&e))?;
        // Fail closed: a sign-in with no audit line is revoked before the cookie is set.
        // Sessions the cap already ended are counted even on that refusal:
        // logout removes only the new session and does not bring those back.
        if let Err(error) = record_sign_in(&st.audit, &result.username, result.evicted) {
            let _ = mgr.logout(&result.session_id);
            return Err(error);
        }
        let user = mgr.get_user(&result.username);
        Ok((result, user))
    })
    .await?;
    let role = user
        .as_ref()
        .map(|u| u.role.clone())
        .unwrap_or_else(|| ROLE_OPERATOR.to_string());
    let must_change_password = user.as_ref().is_some_and(|u| u.must_change_password);
    let user_id = user.as_ref().map(|u| u.user_id.clone()).unwrap_or_default();
    let mut resp = Json(json!({
        "username": result.username,
        "role": role,
        "user_id": user_id,
        "must_change_password": must_change_password,
        "capabilities": crate::common::authz::capabilities_for_stored(&role),
    }))
    .into_response();
    set_cookie(&mut resp, &result.session_id, scheme.is_some_and(|s| s.0 .0 == "https"));
    Ok(resp)
}

pub async fn logout(State(state): State<Arc<AppState>>, req: Request<Body>) -> ApiResult<Response> {
    manager(&state)?;
    if let Ok(account) = actor(&state, &req) {
        state.diag.forget_owner(&account.user_id);
        state.loops.forget_browser_loops(&account.user_id);
    }
    if let Some(token) = cookie_value(&req) {
        let st = state.clone();
        account_change(move || manager(&st)?.logout(&token).map_err(|e| map_auth_error(&e))).await?;
    }
    let mut resp = Json(json!({"ok": true})).into_response();
    clear_cookie(&mut resp, crate::server::guards::request_scheme(&req) == "https");
    Ok(resp)
}

pub async fn whoami(State(state): State<Arc<AppState>>, req: Request<Body>) -> ApiResult<Json<Value>> {
    let account = actor(&state, &req)?;
    Ok(Json(account_identity(&account)))
}

/// The request line holds only the route template, so an account change names
/// who made it and whom it changed, as stored (lowercased). Never a password.
fn account_audit_line(event: &str, actor: &str, target: &str, detail: Value) -> Value {
    let mut line = json!({"event": event, "actor": actor, "target": target});
    if let (Some(map), Some(detail)) = (line.as_object_mut(), detail.as_object()) {
        map.extend(detail.clone());
    }
    line
}

/// The sign-in line is required. Sessions the cap already ended are counted
/// even when that line is refused: they are already gone, and the caller
/// revokes only the new session.
fn record_sign_in(audit: &crate::common::audit::Audit, username: &str, evicted: usize) -> ApiResult<()> {
    let accepted = audit
        .log_required(json!({"event":"account.login", "actor":username,"outcome":"success"}))
        .is_ok();
    if evicted > 0 {
        // Names the account and how many, so an operator who finds a session
        // gone can see why; the console has no screen for it.
        audit.log(json!({
            "event": "account.session_evicted",
            "actor": username,
            "evicted": evicted,
            "limit": "auth.session.max_per_account",
        }));
    }
    if accepted {
        Ok(())
    } else {
        Err(ApiError::audit_not_recorded())
    }
}

/// Outcome lines are best effort. The matching change_id lives in SQLite
/// only if the account change committed. Passwords never enter either record.
fn audit_account(state: &AppState, event: &str, actor: &str, target: &str, detail: Value) {
    state.audit.log(account_audit_line(event, actor, target, detail));
}

/// Create, delete, role and disabled changes require admission before any
/// mutation (#1223). Only the successful commit retires staged diagnostics.
fn audited_account_change<T>(
    state: &AppState,
    event: &str,
    actor: &UserSummary,
    username: &str,
    target: Option<&UserSummary>,
    mut detail: Value,
    change: impl FnOnce(&AccountChange<'_>) -> crate::common::errors::Result<T>,
) -> ApiResult<T> {
    let operation = AccountChange::requested(actor, target);
    detail["change_id"] = json!(operation.id());
    state
        .audit
        .log_required(account_audit_line(
            &format!("{event}_requested"),
            &actor.username,
            username,
            detail.clone(),
        ))
        .map_err(|_| ApiError::audit_not_recorded())?;
    match change(&operation) {
        Ok(result) => {
            if let Some(target) = target {
                state.diag.forget_owner(&target.user_id);
            }
            audit_account(state, event, &actor.username, username, detail);
            Ok(result)
        }
        Err(error) => {
            detail["code"] = json!(error.code);
            audit_account(state, &format!("{event}_failed"), &actor.username, username, detail);
            Err(map_auth_error(&error))
        }
    }
}

pub async fn change_password(State(state): State<Arc<AppState>>, req: Request<Body>) -> ApiResult<Response> {
    let account = actor(&state, &req)?;
    let secure = crate::server::guards::request_scheme(&req) == "https";
    let ValidJson(body) = ValidJson::<AuthChangePasswordRequest>::from_request(req, &()).await?;
    let st = state.clone();
    let username = account.username.clone();
    let owner_id = account.user_id.clone();
    // The /diag cleanup and the audit line go with the commit, as
    // `account_change` keeps them: the blocking task finishes the change even
    // when the client hangs up and this handler is dropped.
    let result = run_password_operation(state.auth_operation_permits.clone(), move || {
        let operation = AccountChange::requested(&account, Some(&account));
        let result = manager(&st)?
            .change_password_as(&account.username, &body.current_password, &body.password, &operation)
            .map_err(|e| map_auth_error(&e))?;
        // A password change revokes the account's other sign-ins: what one of
        // them staged with /diag goes with them, as on logout or a role change.
        st.diag.forget_owner(&owner_id);
        audit_account(
            &st,
            "account.password_changed",
            &username,
            &username,
            json!({"change_id": operation.id()}),
        );
        stop_owner_work(&st, &owner_id, false, false);
        Ok(result)
    })
    .await?;
    let mut response = Json(json!({"ok":true,"must_change_password":false})).into_response();
    set_cookie(&mut response, &result.session_id, secure);
    Ok(response)
}

pub async fn set_disabled(
    State(state): State<Arc<AppState>>,
    Path(username): Path<String>,
    req: Request<Body>,
) -> ApiResult<Json<Value>> {
    let account = actor(&state, &req)?;
    require_user_admin(&account)?;
    let ValidJson(body) = ValidJson::<AuthDisabledRequest>::from_request(req, &()).await?;
    manager(&state)?;
    account_change(move || {
        let mgr = manager(&state)?;
        require_current_admin(mgr, &account)?;
        let target = mgr
            .get_user(&username)
            .ok_or_else(|| map_auth_error(&HarnessError::auth_user_not_found(&username)))?;
        if body.disabled && mgr.is_last_enabled_admin_account(&username) {
            return Err(map_auth_error(&HarnessError::auth_last_admin()));
        }
        if target.disabled && !body.disabled {
            require_retired_keys(&state, &target.user_id)?;
        }
        audited_account_change(
            &state,
            "account.disabled_set",
            &account,
            &target.username,
            Some(&target),
            json!({"disabled": body.disabled}),
            |op| mgr.set_disabled_as(&target.username, body.disabled, op),
        )?;
        if body.disabled {
            retire_disabled_owner(&state, &target.user_id)?;
        }
        Ok(Json(json!({"ok":true})))
    })
    .await
}

fn revoke_owner_automation(state: &AppState, owner: &str) -> ApiResult<()> {
    state
        .schedules
        .cancel_owner(owner)
        .map_err(|error| ApiError::from_err(StatusCode::INTERNAL_SERVER_ERROR, &error))?;
    if let Some(notifier) = state.jobs.notifier() {
        notifier
            .disable_owner(owner)
            .map_err(|error| ApiError::from_err(StatusCode::INTERNAL_SERVER_ERROR, &error))?;
    }
    Ok(())
}

fn require_retired_keys(state: &AppState, owner: &str) -> ApiResult<()> {
    crate::server::mcp_keys::KeyStore::ensure_retired(&state.home, owner).map_err(|_| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "MCP_KEYS_REFUSED",
            "Verify machine key retirement before restoring account access.",
        )
    })
}

fn disable_machine_keys(state: &AppState, owner: &str) -> ApiResult<()> {
    crate::server::mcp_keys::KeyStore::disable_owner_if_initialized(&state.home, owner).map_err(|_| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "MCP_KEYS_REFUSED",
            "machine keys could not be disabled",
        )
    })?;
    Ok(())
}

/// Work the owner already started keeps no authority the account lost: its
/// chat turn is stopped (every caller's change revokes the sign-in the turn
/// runs under, so its reply would be withheld anyway), its running coding jobs
/// are aborted (child and gates dropped) and, when asked, its research run is
/// cancelled. Browser work stops on every account change. Audited only when something stopped.
fn stop_owner_work(state: &AppState, owner: &str, coding: bool, research: bool) {
    // Err means another account holds the lease: nothing of ours runs.
    let chat = state
        .chat_owner
        .cancel_with(owner, || state.abort_chat())
        .unwrap_or(false);
    let jobs = if coding { state.jobs.cancel_owner(owner) } else { 0 };
    let browser = state.browser_jobs.cancel_owner(owner);
    let research = research && state.web_snapshot().research.cancel(owner).unwrap_or(false);
    if chat || jobs > 0 || browser > 0 || research {
        // Counted: the work is already stopped. Failing here would not restart it.
        state.audit.log(json!({
            "event": "account.work_stopped",
            "owner": owner,
            "chat": chat,
            "coding_jobs": jobs,
            "browser_jobs": browser,
            "research": research,
        }));
    }
}

/// Account disable/delete retires owner-scoped automation, that owner's
/// machine keys and its running work. Each side runs even when another fails;
/// the first error is returned so a partial retirement stays visible. Work
/// stops after notifications are disabled, so a cancelled job sends none.
fn retire_disabled_owner(state: &AppState, owner: &str) -> ApiResult<()> {
    let automation = revoke_owner_automation(state, owner);
    let keys = disable_machine_keys(state, owner);
    stop_owner_work(state, owner, true, true);
    automation?;
    keys
}

/// How much of the audit file's end the audit view reads.
const AUDIT_TAIL_BYTES: u64 = 65536;

/// The last `AUDIT_TAIL_BYTES` of the audit file, or `None` when there is no
/// file yet. Bytes, not text: the window starts at an arbitrary offset, which
/// can fall inside a multibyte character, and audit lines carry non-ASCII text
/// unescaped. Read as text, such a window failed and the view answered 503.
fn audit_tail(path: &std::path::Path) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(AUDIT_TAIL_BYTES)))?;
    let mut tail = Vec::new();
    file.take(AUDIT_TAIL_BYTES).read_to_end(&mut tail)?;
    Ok(Some(tail))
}

/// The newest 100 request events in `tail`, newest first, as the fixed
/// projection auditor accounts see. Model content, paths in the filesystem,
/// account records and keys are never read. A line the window cut, or one that
/// is not JSON, is skipped.
fn portal_events(tail: &[u8]) -> Vec<Value> {
    tail.split(|byte| *byte == b'\n')
        .rev()
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|v| v["event"] == "portal.request")
        .take(100)
        .map(|v| {
            json!({
                "timestamp": v["timestamp"],
                "actor": v["actor"],
                "method": v["method"],
                "route": v["route"],
                "status": v["status"],
            })
        })
        .collect()
}

pub async fn audit_events(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    // Lines from earlier requests may still be queued for the writer thread.
    state.audit.flush_async().await;
    let path = state.audit.path().to_path_buf();
    // The open, seek and read block: off the async workers.
    let events = super::structured_memory::off_worker(move || {
        audit_tail(&path).map(|tail| tail.map(|tail| portal_events(&tail)))
    })
    .await
    .map_err(|_| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "AUDIT_UNAVAILABLE",
            "audit unavailable",
        )
    })?;
    Ok(Json(match events {
        None => json!({"events": []}),
        Some(events) => json!({"events": events, "bounded": true}),
    }))
}

pub async fn list_users(State(state): State<Arc<AppState>>, req: Request<Body>) -> ApiResult<Json<Value>> {
    let account = actor(&state, &req)?;
    require_user_admin(&account)?;
    let rows: Vec<Value> = manager(&state)?.list_users().iter().map(user_payload).collect();
    Ok(Json(Value::Array(rows)))
}

pub async fn create_user(State(state): State<Arc<AppState>>, req: Request<Body>) -> ApiResult<Json<Value>> {
    let account = actor(&state, &req)?;
    require_user_admin(&account)?;
    let ValidJson(body) = ValidJson::<AuthCreateUserRequest>::from_request(req, &()).await?;
    let role = validate_role(body.role.as_deref().unwrap_or(crate::common::authn::DEFAULT_ROLE))
        .map_err(|e| map_auth_error(&e))?;
    let st = state.clone();
    let checked = account.clone();
    // Refuse before creation, without a compensating delete. Return the
    // committed identity even if a later request reuses the name.
    let payload = run_password_operation(state.auth_operation_permits.clone(), move || {
        let manager = manager(&st)?;
        require_current_admin(manager, &checked)?;
        let username = crate::common::authn::validate_username(&body.username).map_err(|e| map_auth_error(&e))?;
        crate::common::authn::validate_password(&body.password).map_err(|e| map_auth_error(&e))?;
        let user = audited_account_change(
            &st,
            "account.user_created",
            &checked,
            &username,
            None,
            json!({"role":role}),
            |op| manager.create_user_as(&username, &body.password, &role, op),
        )?;
        Ok(user_payload(&user))
    })
    .await?;
    Ok(Json(payload))
}

pub async fn set_password(
    State(state): State<Arc<AppState>>,
    Path(username): Path<String>,
    req: Request<Body>,
) -> ApiResult<Json<Value>> {
    let account = actor(&state, &req)?;
    require_user_admin(&account)?;
    let target = manager(&state)?
        .get_user(&username)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "AUTH_USER_NOT_FOUND", "unknown user"))?;
    let ValidJson(body) = ValidJson::<AuthSetPasswordRequest>::from_request(req, &()).await?;
    let st = state.clone();
    let checked = account.clone();
    // As in `change_password`: the cleanup and the audit line go with the commit.
    run_password_operation(state.auth_operation_permits.clone(), move || {
        let m = manager(&st)?;
        require_current_admin(m, &checked)?;
        let operation = AccountChange::requested(&checked, Some(&target));
        m.set_password_as(&username, &body.password, &operation)
            .map_err(|e| map_auth_error(&e))?;
        // A reset revokes every sign-in of the account, so /diag state one of
        // them staged is dropped too, as on disable, a role change or deletion.
        st.diag.forget_owner(&target.user_id);
        audit_account(
            &st,
            "account.password_reset",
            &checked.username,
            &target.username,
            json!({"change_id":operation.id()}),
        );
        stop_owner_work(&st, &target.user_id, false, false);
        Ok(())
    })
    .await?;
    Ok(Json(json!({"ok": true})))
}

pub async fn set_role(
    State(state): State<Arc<AppState>>,
    Path(username): Path<String>,
    req: Request<Body>,
) -> ApiResult<Json<Value>> {
    let account = actor(&state, &req)?;
    require_user_admin(&account)?;
    let ValidJson(body) = ValidJson::<AuthSetRoleRequest>::from_request(req, &()).await?;
    manager(&state)?;
    account_change(move || {
        let manager = manager(&state)?;
        require_current_admin(manager, &account)?;
        let new_role = validate_role(&body.role).map_err(|e| map_auth_error(&e))?;
        let target = manager
            .get_user(&username)
            .ok_or_else(|| map_auth_error(&HarnessError::auth_user_not_found(&username)))?;
        if !authz::is_role(&new_role, authz::Role::Admin) && manager.is_last_enabled_admin_account(&username) {
            return Err(map_auth_error(&HarnessError::auth_last_admin()));
        }
        if !crate::server::mcp_keys::owner_may_hold_keys(&target.role)
            && crate::server::mcp_keys::owner_may_hold_keys(&new_role)
        {
            require_retired_keys(&state, &target.user_id)?;
        }
        audited_account_change(
            &state,
            "account.role_set",
            &account,
            &target.username,
            Some(&target),
            json!({"role": new_role}),
            |op| manager.set_role_as(&target.username, &new_role, op),
        )?;
        if let Some(user) = manager
            .get_user(&username)
            .filter(|user| user.user_id == target.user_id)
        {
            // Retire keys permanently when the new role loses memory access.
            // After the audit line, as disable does: a failed retirement is
            // returned, with the role change already on record.
            // A running coding job or research run started under the old
            // role stops when the new one could not have started it; the
            // chat turn always stops.
            use crate::common::authz::{grants_stored, Capability};
            stop_owner_work(
                &state,
                &user.user_id,
                !grants_stored(&user.role, Capability::RunCoding),
                !(grants_stored(&user.role, Capability::WebUse) && grants_stored(&user.role, Capability::OwnData)),
            );
            if !crate::server::mcp_keys::owner_may_hold_keys(&user.role) {
                disable_machine_keys(&state, &user.user_id)?;
            }
        }
        Ok(Json(json!({"ok": true})))
    })
    .await
}

pub async fn delete_user(
    State(state): State<Arc<AppState>>,
    Path(username): Path<String>,
    req: Request<Body>,
) -> ApiResult<Json<Value>> {
    let account = actor(&state, &req)?;
    require_user_admin(&account)?;
    manager(&state)?;
    // The deletion, its cleanup and the owner's retirement are one blocking
    // unit: a dropped request cannot delete the account and skip the rest.
    account_change(move || {
        let manager = manager(&state)?;
        require_current_admin(manager, &account)?;
        // Blobs go only once the account is actually gone: a refused deletion
        // (last enabled admin, persistence failure) must not lose user data.
        let target = manager
            .get_user(&username)
            .ok_or_else(|| map_auth_error(&HarnessError::auth_user_not_found(&username)))?;
        if manager.is_last_enabled_admin_account(&username) {
            return Err(map_auth_error(&HarnessError::auth_last_admin()));
        }
        audited_account_change(
            &state,
            "account.user_deleted",
            &account,
            &target.username,
            Some(&target),
            json!({}),
            |op| manager.delete_user_as(&target.username, op),
        )?;
        let owner = &target.user_id;
        // Cleanup is reported, never swallowed: a blob or uploaded note whose
        // unlink failed keeps its manifest row (still charged to the quota) and
        // is retried by the dead-owner sweeps at the next deletion or server start.
        let cleanup = match state.attachments.unlink_owner(owner) {
            Ok(removed) => json!({"removed": removed}),
            Err(e) => {
                state.audit.log(json!({
                    "event": "chat_attachments_cleanup_incomplete",
                    "owner": owner,
                    "code": e.code,
                    "message": e.message,
                    "details": e.details,
                }));
                json!({"removed": e.details.get("removed").cloned().unwrap_or(json!(0)),
                       "retained": e.details.get("retained").cloned().unwrap_or(json!(0)),
                       "error": e.code})
            }
        };
        state.store.for_owner(owner).forget_search_index();
        let _ = state.store.drop_attachment_pins_for_owner(owner);
        let notes_cleanup = super::notes_corpus::cleanup_owner(&state, owner);
        // Each store takes a fresh snapshot under its own lock. A new account
        // may already have uploaded files while this deletion was waiting.
        let owners = || crate::server::storage_owners(manager);
        let incomplete = |event: &str, e: &HarnessError| crate::server::audit_incomplete_sweep(&state.audit, event, e);
        let swept = state
            .attachments
            .sweep_deleted_accounts(&owners)
            .unwrap_or_else(|e| incomplete("chat_attachments_sweep_incomplete", &e));
        let notes_swept = state
            .notes_corpus
            .sweep_dead_owners(&owners)
            .unwrap_or_else(|e| incomplete("notes_corpus_sweep_incomplete", &e));
        retire_disabled_owner(&state, owner)?;
        Ok(Json(json!({
            "ok": true,
            "attachment_cleanup": cleanup,
            "notes_cleanup": notes_cleanup,
            "swept": swept,
            "notes_swept": notes_swept,
        })))
    })
    .await
}

use axum::extract::FromRequest;

#[cfg(test)]
mod tests {
    use super::*;

    const ROLE_ADMIN: &str = "admin";

    #[test]
    fn an_admin_demoted_or_disabled_after_the_route_check_cannot_change_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::common::config::AppConfig::from_str("{}", std::path::Path::new("config.yaml")).unwrap();
        let mgr = AuthManager::open(&dir.path().join("auth.db"), &cfg).unwrap();
        let password = crate::common::random_hex(24);
        mgr.create_user("second-admin", &password, ROLE_ADMIN).unwrap();
        mgr.create_user("operator-one", &password, ROLE_OPERATOR).unwrap();
        // What the route checked before its waits.
        let checked = mgr.get_user("second-admin").unwrap();
        require_user_admin(&checked).unwrap();
        require_current_admin(&mgr, &checked).unwrap();
        mgr.set_role("second-admin", ROLE_OPERATOR).unwrap();
        assert_eq!(require_current_admin(&mgr, &checked).unwrap_err().code, PERM_DENIED);
        mgr.set_role("second-admin", ROLE_ADMIN).unwrap();
        mgr.disable_user("second-admin").unwrap();
        assert_eq!(require_current_admin(&mgr, &checked).unwrap_err().code, PERM_DENIED);
        mgr.enable_user("second-admin").unwrap();
        mgr.delete_user("second-admin").unwrap();
        mgr.create_user("second-admin", &password, ROLE_ADMIN).unwrap();
        // A new account under the same name is not the one that was checked.
        assert_eq!(require_current_admin(&mgr, &checked).unwrap_err().code, PERM_DENIED);
    }

    #[test]
    fn the_audit_view_reads_a_tail_that_starts_inside_a_character() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        assert!(audit_tail(&path).unwrap().is_none(), "no file yet is not an error");
        let request = |n: usize| {
            format!("{{\"event\":\"portal.request\",\"actor\":\"auditor\",\"method\":\"GET\",\"route\":\"/r{n}\",\"status\":200,\"timestamp\":{n},\"secret\":\"never shown\"}}\n")
        };
        let lines: String = (0..200).map(request).collect();
        // Audit lines carry non-ASCII text unescaped. Size the line before the
        // request lines so the 64 KiB window starts on the second byte of its "é".
        let filler = AUDIT_TAIL_BYTES as usize - 2 - lines.len();
        let text = format!(
            "{{\"event\":\"model_switched\",\"model\":\"mod\u{e9}{}\n{lines}",
            "l".repeat(filler)
        );
        std::fs::write(&path, &text).unwrap();
        let tail = audit_tail(&path).unwrap().expect("the file exists");
        assert_eq!(tail.len() as u64, AUDIT_TAIL_BYTES);
        assert!(std::str::from_utf8(&tail).is_err(), "the window starts mid-character");
        let events = portal_events(&tail);
        assert_eq!(events.len(), 100, "the newest hundred, the cut line skipped");
        assert_eq!(events[0]["route"], "/r199");
        assert_eq!(events[99]["route"], "/r100");
        assert_eq!(events[0].as_object().unwrap().len(), 5, "the fixed projection only");
    }

    #[test]
    fn a_refused_sign_in_still_counts_sessions_the_cap_already_ended() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("blocked"), b"not a directory").unwrap();
        let cfg = crate::common::config::AppConfig::from_str("{}", &dir.path().join("config.yaml")).unwrap();
        let audit = crate::common::audit::Audit::new(dir.path().join("blocked/audit.jsonl"), &cfg);
        let refused = record_sign_in(&audit, "ada", 1).unwrap_err();
        assert_eq!(refused.code, "AUDIT_NOT_RECORDED");
        assert!(
            audit.dropped() >= 2,
            "the ended session was not counted when the sign-in record was refused"
        );
        let nobody = record_sign_in(&audit, "ada", 0).unwrap_err();
        assert_eq!(nobody.code, "AUDIT_NOT_RECORDED");
        assert_eq!(audit.dropped(), 3, "a sign-in that ended nobody recorded an eviction");
    }

    #[test]
    fn a_sign_in_that_ends_a_session_records_that_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::common::config::AppConfig::from_str(
            "logging:\n  audit_queue_lines: 0\n",
            &dir.path().join("config.yaml"),
        )
        .unwrap();
        let audit = crate::common::audit::Audit::new(dir.path().join("logs/audit.jsonl"), &cfg);
        record_sign_in(&audit, "ada", 1).unwrap();
        let text = std::fs::read_to_string(audit.path()).unwrap();
        assert!(text.contains("\"event\":\"account.login\""), "{text}");
        assert!(text.contains("\"event\":\"account.session_evicted\""), "{text}");
        assert_eq!(audit.dropped(), 0);
    }

    #[test]
    fn lockout_reply_keeps_the_wait_but_not_the_account() {
        let mapped = map_auth_error(&crate::common::errors::HarnessError::auth_locked(29.5, "admin"));
        assert_eq!(mapped.status, StatusCode::LOCKED);
        assert_eq!(mapped.details["retry_after_sec"], 29.5);
        assert!(mapped.details.get("username").is_none());
    }

    #[test]
    fn a_refused_cap_is_a_conflict_not_an_outage() {
        use crate::common::errors::HarnessError;
        for message in ["account limit reached", "active session limit reached"] {
            let mapped = map_auth_error(&HarnessError::new("AUTH_LIMIT", message));
            assert_eq!(mapped.status, StatusCode::CONFLICT);
            assert_eq!(mapped.code, "AUTH_LIMIT");
            assert_eq!(mapped.message, message);
        }
        let unknown = map_auth_error(&HarnessError::new("SOMETHING_ELSE", "boom"));
        assert_eq!(
            unknown.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "the catch-all is unchanged"
        );
        assert_eq!(unknown.code, "AUTH_ERROR");
    }

    fn with_cookie(raw: &str) -> Option<String> {
        let req = Request::builder()
            .header(header::COOKIE, raw)
            .body(Body::empty())
            .unwrap();
        cookie_value(&req)
    }

    #[test]
    fn reads_the_session_cookie_alone() {
        assert_eq!(with_cookie("cgagentharness_session=abc"), Some("abc".into()));
    }

    #[test]
    fn a_segment_without_an_equals_does_not_end_the_scan() {
        // Cookies are not port-scoped: any other loopback app can set a
        // nameless cookie that the browser sends ahead of ours.
        for raw in [
            "nameless; cgagentharness_session=abc",
            "; cgagentharness_session=abc",
            "cgagentharness_session=abc;",
            "a=1; nameless; cgagentharness_session=abc; b=2",
        ] {
            assert_eq!(with_cookie(raw), Some("abc".into()), "raw={raw}");
        }
    }

    #[test]
    fn two_session_cookies_are_no_session() {
        // Another loopback app can plant a longer-path cookie the browser
        // sends first; picking either one could sign the console in as the
        // planted account.
        assert_eq!(
            with_cookie("cgagentharness_session=planted; cgagentharness_session=abc"),
            None
        );
        let req = Request::builder()
            .header(header::COOKIE, "cgagentharness_session=planted")
            .header(header::COOKIE, "cgagentharness_session=abc")
            .body(Body::empty())
            .unwrap();
        assert_eq!(cookie_value(&req), None);
    }

    #[test]
    fn surrounding_whitespace_is_trimmed() {
        assert_eq!(with_cookie("  cgagentharness_session = abc  "), Some("abc".into()));
    }

    #[test]
    fn absent_or_unparseable_yields_none() {
        assert_eq!(with_cookie("other=1; nameless"), None);
        let bare = Request::builder().body(Body::empty()).unwrap();
        assert_eq!(cookie_value(&bare), None);
    }

    #[test]
    fn password_operation_cap_is_configured_and_bounded() {
        use crate::common::config::AppConfig;
        use crate::server::state::auth_operation_concurrency;

        for (raw, expected) in [("{}", Some(1)), ("auth: {max_concurrent_operations: 3}", Some(3))] {
            let cfg = AppConfig::from_str(raw, std::path::Path::new("fixture.yaml")).unwrap();
            assert_eq!(auth_operation_concurrency(&cfg).ok(), expected);
        }
        for raw in ["0", "5", "'2'"] {
            let cfg = AppConfig::from_str(
                &format!("auth: {{max_concurrent_operations: {raw}}}"),
                std::path::Path::new("fixture.yaml"),
            )
            .unwrap();
            assert!(auth_operation_concurrency(&cfg).is_err(), "raw={raw}");
        }
    }

    #[tokio::test]
    async fn aborted_handler_keeps_the_scrypt_permit_until_blocking_work_exits() {
        let permits = Arc::new(tokio::sync::Semaphore::new(1));
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let task = tokio::spawn(run_password_operation(permits.clone(), move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok(())
        }));
        tokio::task::spawn_blocking(move || started_rx.recv_timeout(std::time::Duration::from_secs(1)))
            .await
            .unwrap()
            .unwrap();
        task.abort();
        assert!(permits.try_acquire().is_err());
        release_tx.send(()).unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), permits.clone().acquire_owned())
                .await
                .is_ok()
        );
    }

    #[test]
    fn only_the_first_equals_splits_the_value() {
        // Session tokens are opaque; an `=` inside one must survive.
        assert_eq!(with_cookie("cgagentharness_session=a=b=c"), Some("a=b=c".into()));
    }

    #[test]
    fn account_payloads_publish_the_caller_or_admin_directory_id() {
        let user = UserSummary {
            user_id: "ab".repeat(16),
            username: "ada".into(),
            created_ts: 1.0,
            disabled: false,
            last_login_ts: None,
            failed_count: 0,
            locked_until_ts: None,
            role: "operator".into(),
            must_change_password: false,
        };
        let identity = account_identity(&user);
        assert_eq!(identity["user_id"], user.user_id);
        assert_eq!(identity["username"], "ada");
        assert!(identity.get("disabled").is_none());
        let listed = user_payload(&user);
        assert_eq!(listed["user_id"], identity["user_id"]);
        assert_eq!(listed["role"], "operator");
        // A failure below the threshold, or a lockout that ran out, leaves a past
        // time behind: that account signs in, so it is not listed as locked.
        let now = crate::common::now_ts();
        for (until, locked) in [(None, false), (Some(now - 1.0), false), (Some(now + 60.0), true)] {
            let user = UserSummary {
                locked_until_ts: until,
                ..user.clone()
            };
            assert_eq!(user_payload(&user)["locked"], locked, "{until:?}");
        }
    }
}
