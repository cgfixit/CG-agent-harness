//! Native Ollama HTTP: tags inventory, abortable pull, keep_alive warmup.
//!
//! Talks only to a loopback origin derived from the configured OpenAI-compatible
//! `/v1` base. Never sends `num_ctx`. Provider error bodies are not echoed.

use std::time::Duration;

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::common::audit::Audit;
use crate::common::config::AppConfig;
use crate::common::errors::{HarnessError, Result};
use crate::llm::backend::ResolvedLocalBackend;
use crate::llm::inventory::{local_endpoint, model_readiness_for, InventoryLimits};

pub const OLLAMA_ERROR: &str = "OLLAMA_UNAVAILABLE";
const MAX_MODEL_NAME: usize = 128;
const MAX_TAG_ROWS: usize = 256;

#[derive(Clone, Copy)]
pub struct PullLimits {
    pub timeout: Duration,
    pub max_bytes: usize,
}

impl PullLimits {
    pub fn from_config(cfg: &AppConfig) -> Self {
        Self {
            timeout: Duration::from_secs(cfg.limit("models.local_llm.pull.timeout_sec")),
            max_bytes: cfg.limit("models.local_llm.pull.max_response_bytes") as usize,
        }
    }
}

/// Origin used for `/api/tags`, `/api/pull`, `/api/generate`. Strips a trailing `/v1`.
pub fn native_base_url(endpoint: &str) -> Option<String> {
    if !local_endpoint(endpoint) {
        return None;
    }
    let url = url::Url::parse(endpoint).ok()?;
    // Rebuilt from literals (the scheme and the loopback allowlist's own host
    // string) plus the port number, so no configured text reaches a request URL.
    let scheme = match url.scheme() {
        "http" => "http",
        "https" => "https",
        _ => return None,
    };
    let configured = url.host_str()?.trim_matches(['[', ']']);
    let host = crate::llm::backend::LOOPBACK_HOSTS
        .iter()
        .copied()
        .find(|allowed| *allowed == configured)?;
    let mut origin = if host.contains(':') {
        format!("{scheme}://[{host}]")
    } else {
        format!("{scheme}://{host}")
    };
    if let Some(port) = url.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    let path = url.path().trim_end_matches('/');
    if path.is_empty() || path == "/v1" {
        Some(origin)
    } else {
        None
    }
}

/// A name's body and tag. The tag ends the last path segment: a registry host
/// may carry a port (`localhost:5000/library/big:q8`), so the first `:` is not
/// always the tag's.
fn split_tag(name: &str) -> (&str, Option<&str>) {
    let last = name.rfind('/').map_or(0, |slash| slash + 1);
    match name[last..].find(':') {
        Some(colon) => (&name[..last + colon], Some(&name[last + colon + 1..])),
        None => (name, None),
    }
}

/// Ollama names: `name`, `ns/name` or `host/ns/name`, optional `:tag`. Only a
/// three-segment name's host may carry a `:port` (`localhost:5000/library/big`),
/// as `ollama pull` writes one. No URLs or paths.
pub fn model_name_ok(name: &str) -> bool {
    let name = name.trim();
    if name.is_empty() || name.len() > MAX_MODEL_NAME {
        return false;
    }
    let (body, tag) = split_tag(name);
    if let Some(tag) = tag {
        if tag.is_empty() || !tag_token(tag) {
            return false;
        }
    }
    let segments: Vec<&str> = body.split('/').collect();
    let Some((first, rest)) = segments.split_first() else {
        return false;
    };
    let first_ok = match first.split_once(':') {
        Some((host, port)) => segments.len() == 3 && tag_token(host) && port.parse::<u16>().is_ok_and(|port| port > 0),
        None => tag_token(first),
    };
    first_ok && rest.iter().all(|segment| tag_token(segment))
}

/// A name `/api/pull` may fetch: [`model_name_ok`] with at most `ns/name`.
/// Ollama reads a third segment as `host/ns/name` and dials that host, so a
/// pull of such a name reaches any registry, loopback or LAN address
/// included. Inventory and warmup keep host-qualified names an operator
/// pulled outside the harness; neither contacts a registry. Segments are
/// counted before the last segment's tag, so a host's `:port` cannot hide one.
pub fn pull_name_ok(name: &str) -> bool {
    model_name_ok(name) && !cloud_tag(name) && split_tag(name.trim()).0.split('/').count() <= 2
}

/// The backend's own credential (`models.local_llm.api_key`), sent as chat
/// sends it on every native call: `native` is the same loopback origin as the
/// chat endpoint, so an authenticated loopback proxy answers each of them.
pub(crate) fn with_backend_key(request: reqwest::RequestBuilder, api_key: &str) -> reqwest::RequestBuilder {
    match api_key.trim() {
        "" => request,
        key => request.bearer_auth(key),
    }
}

/// Whether `name` is an Ollama cloud model (`gpt-oss:120b-cloud`,
/// `glm-4.6:cloud`). A signed-in Ollama forwards those requests to ollama.com,
/// so the harness would send a local turn's whole prompt (memory, notes,
/// attachments, history) off the machine unredacted and without the cloud
/// consent and spend checks. Local selection, pulls and memory work refuse
/// them; cloud chat goes through `cloud_chat` instead.
pub fn cloud_tag(name: &str) -> bool {
    // The tag ends the last path segment: a registry host can carry a port
    // (`localhost:5000/library/glm-4.6:cloud`).
    // Ollama names are printable ASCII: anything else (a zero-width space, a
    // BOM, a soft hyphen, a control) is dropped rather than allowed to split
    // `cloud`. An `@digest` suffix pins the same tag.
    let visible: String = name.chars().filter(char::is_ascii_graphic).collect();
    let last = visible.rsplit('/').next().unwrap_or_default();
    let last = last.split_once('@').map_or(last, |(named, _)| named);
    last.rsplit_once(':').is_some_and(|(_, tag)| {
        let tag = tag.to_ascii_lowercase();
        tag == "cloud" || tag.ends_with("-cloud")
    })
}

/// Whether an Ollama `/api/show` body says the model runs elsewhere. Ollama
/// routes a model by the `remote_host`/`remote_model` stored in its config,
/// not by its name: `FROM glm-4.6:cloud` in a Modelfile, a copy of that
/// alias, or an `/api/create` with `remote_host` gives a plain name that
/// [`cloud_tag`] calls local while every prompt still goes to the remote host.
/// Any non-empty value counts; an unexpected shape is not evidence of local.
pub fn show_names_remote(show: &Value) -> bool {
    ["remote_host", "remote_model"].iter().any(|key| match show.get(*key) {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(_) => true,
    })
}

/// The `/api/show` read of a model about to run locally, as the gates see it.
pub enum ShowRead<'a> {
    Body(&'a Value),
    /// Ollama answered with this non-2xx status (404: no such tag).
    Status(u16),
    /// No response: the connection was refused or reset (`ConnectError` or
    /// `TransportError`, as the chat client names it).
    Unreachable(&'static str),
    /// Timed out, oversized or not JSON, or not read in detail.
    Failed,
}

/// Local use of `model` is refused unless its `/api/show` was read and names
/// no remote host: a model that cannot be shown cannot be shown to be local.
/// The code matches [`cloud_tag`]'s refusals; `reason` says which check failed.
/// A body that is not a JSON object carries no model facts, so it is unreadable.
/// An unreadable show also names its cause as the chat client would (`status`,
/// or `error` for no response), so a `/loop` can tell an Ollama restart from a
/// model that cannot run; the refusal itself is the same.
pub fn refuse_unless_shown_local(read: ShowRead<'_>) -> Result<()> {
    let unreadable = "Ollama's /api/show for this model could not be read (is Ollama running?), so the harness \
                      cannot confirm it runs on this machine; nothing was sent";
    let (reason, message, cause) = match read {
        ShowRead::Body(show) if show.is_object() && !show_names_remote(show) => return Ok(()),
        ShowRead::Body(show) if show.is_object() => (
            "remote_host",
            "this Ollama model forwards to a remote host (its /api/show names remote_host or remote_model), \
             like a :cloud tag under another name, so a signed-in Ollama would send the prompt off this machine",
            None,
        ),
        ShowRead::Status(404) => ("tag_missing", "Ollama has no model with this exact tag", None),
        ShowRead::Status(code) => ("show_unreadable", unreadable, Some(("status", Value::from(code)))),
        ShowRead::Unreachable(kind) => ("show_unreadable", unreadable, Some(("error", Value::from(kind)))),
        ShowRead::Body(_) | ShowRead::Failed => ("show_unreadable", unreadable, None),
    };
    let refusal = HarnessError::new(MODEL_SELECTION_REJECTED, message).detail("reason", reason);
    Err(match cause {
        Some((key, value)) => refusal.detail(key, value),
        None => refusal,
    })
}

/// The refusal code shared by every "this model is not local" gate.
pub const MODEL_SELECTION_REJECTED: &str = "MODEL_SELECTION_REJECTED";

/// The `/api/show` body request every remote-host check sends. No `verbose`,
/// so tokenizer arrays stay out of the bounded body.
pub fn show_payload(model: &str) -> Value {
    json!({"model": model, "name": model})
}

/// Reads `/api/show` for `model` on the loopback `native` origin and refuses it
/// unless the body names no remote host ([`refuse_unless_shown_local`]).
/// `api_key` is the backend's own credential (`models.local_llm.api_key`), sent
/// as chat sends it: `native` is the same origin as the chat endpoint.
pub async fn refuse_remote_model(native: &str, model: &str, limits: InventoryLimits, api_key: &str) -> Result<()> {
    let client = http_client(limits.timeout)?;
    let request = with_backend_key(client.post(format!("{native}/api/show")), api_key).json(&show_payload(model));
    let read = match request.send().await {
        Ok(response) => bounded_response(response, limits.max_bytes).await,
        // A timeout is a slow reply, not a closed server: it stays unreadable.
        Err(error) if !error.is_timeout() => {
            let kind = if error.is_connect() {
                "ConnectError"
            } else {
                "TransportError"
            };
            return refuse_unless_shown_local(ShowRead::Unreachable(kind));
        }
        Err(_) => Bounded::Failed,
    };
    match read {
        Bounded::Json(body) => refuse_unless_shown_local(ShowRead::Body(&body)),
        Bounded::Status(code) => refuse_unless_shown_local(ShowRead::Status(code)),
        Bounded::Failed => refuse_unless_shown_local(ShowRead::Failed),
    }
}

fn tag_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s != "."
        && s != ".."
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn warmup_payload(model: &str, keep_alive_sec: u64) -> Value {
    json!({
        "model": model,
        "prompt": "",
        "stream": false,
        "keep_alive": keep_alive_sec,
    })
}

pub fn pull_payload(model: &str) -> Value {
    json!({
        "name": model,
        "model": model,
        "stream": true,
    })
}

pub(crate) fn http_client(timeout: Duration) -> Result<reqwest::Client> {
    client_builder()
        .timeout(timeout)
        .build()
        .map_err(|e| HarnessError::new(OLLAMA_ERROR, format!("cannot build http client: {e}")))
}

fn client_builder() -> reqwest::ClientBuilder {
    // tls-verifier: loopback
    reqwest::Client::builder()
        .no_proxy()
        .dns_resolver(std::sync::Arc::new(super::backend::LoopbackOnlyDns))
        .redirect(reqwest::redirect::Policy::none())
}

/// The pull client has no whole-request timeout: a multi-gigabyte download is
/// bounded by `pull_model`'s idle deadline, its byte bound and the cancel token.
fn pull_client(idle: Duration) -> Result<reqwest::Client> {
    client_builder()
        .connect_timeout(idle)
        .build()
        .map_err(|e| HarnessError::new(OLLAMA_ERROR, format!("cannot build http client: {e}")))
}

fn static_err(message: &str) -> HarnessError {
    HarnessError::new(OLLAMA_ERROR, message)
}

/// Outcome of one bounded native-API read. Provider text is never kept.
pub(crate) enum Bounded {
    Json(Value),
    Status(u16),
    Failed,
}

/// Sends `request` and parses at most `max_bytes` of JSON body. Oversized,
/// malformed or unreachable responses are `Failed`; non-2xx is `Status`.
pub(crate) async fn bounded_json(request: reqwest::RequestBuilder, max_bytes: usize) -> Bounded {
    match request.send().await {
        Ok(response) => bounded_response(response, max_bytes).await,
        Err(_) => Bounded::Failed,
    }
}

/// [`bounded_json`] for a response already received.
async fn bounded_response(mut response: reqwest::Response, max_bytes: usize) -> Bounded {
    if !response.status().is_success() {
        return Bounded::Status(response.status().as_u16());
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= max_bytes.saturating_sub(bytes.len()) => bytes.extend_from_slice(&chunk),
            Ok(None) => break,
            _ => return Bounded::Failed,
        }
    }
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) => Bounded::Json(value),
        Err(_) => Bounded::Failed,
    }
}

/// Installed tags from `GET /api/tags`; never echoes provider text. `None`
/// when the query fails, times out, or returns an oversized or malformed body,
/// so an outage is not reported as an empty install.
pub async fn list_tags(native: &str, limits: InventoryLimits, api_key: &str) -> Option<Vec<Value>> {
    let client = http_client(limits.timeout).ok()?;
    let request = with_backend_key(client.get(format!("{native}/api/tags")), api_key);
    let Bounded::Json(value) = bounded_json(request, limits.max_bytes).await else {
        return None;
    };
    let rows = value.get("models")?.as_array()?;
    Some(
        rows.iter()
            .filter_map(|row| {
                let name = row.get("name").and_then(Value::as_str)?.to_string();
                if !model_name_ok(&name) {
                    return None;
                }
                Some(json!({
                    "name": name,
                    "size": row.get("size").and_then(Value::as_u64).unwrap_or(0),
                }))
            })
            .take(MAX_TAG_ROWS)
            .collect(),
    )
}

/// What `/api/ps` says about `model`'s loaded window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadedWindow {
    Loaded(u64),
    /// Ollama answered with a valid list that has no row for `model`.
    NotLoaded,
    /// The read failed, timed out, was oversized or malformed, or the row has no window.
    Unknown,
}

pub async fn loaded_window_state(native: &str, model: &str, limits: InventoryLimits, api_key: &str) -> LoadedWindow {
    let Ok(client) = http_client(limits.timeout) else {
        return LoadedWindow::Unknown;
    };
    let request = with_backend_key(client.get(format!("{native}/api/ps")), api_key);
    let Bounded::Json(body) = bounded_json(request, limits.max_bytes).await else {
        return LoadedWindow::Unknown;
    };
    if !body["models"].is_array() {
        return LoadedWindow::Unknown;
    }
    // One parser for `/api/ps` rows: the one `/model profile` uses.
    match crate::llm::profile::parse_ps(&body, model) {
        None => LoadedWindow::NotLoaded,
        Some(row) => row["context_length"]
            .as_u64()
            .map_or(LoadedWindow::Unknown, LoadedWindow::Loaded),
    }
}

/// Load `model` with an empty generate (the `keep_alive` warmup request; never
/// `num_ctx`), so Ollama picks the window it will serve it with. True on a 2xx.
pub async fn load_model(native: &str, model: &str, keep_alive_sec: u64, timeout: Duration, api_key: &str) -> bool {
    if !model_name_ok(model) {
        return false;
    }
    let Ok(client) = http_client(timeout) else {
        return false;
    };
    with_backend_key(client.post(format!("{native}/api/generate")), api_key)
        .json(&warmup_payload(model, keep_alive_sec))
        .send()
        .await
        .is_ok_and(|response| response.status().is_success())
}

pub async fn snapshot(endpoint: &str, model: &str, key: &str, cfg: &AppConfig) -> Result<Value> {
    let Some(native) = native_base_url(endpoint) else {
        return Ok(json!({
            "endpoint": Value::Null,
            "configured_model": model,
            "configured_state": "not_probed",
            "models": [],
            "detail": "Only a configured loopback Ollama endpoint can be inventoried.",
        }));
    };
    let limits = InventoryLimits::from_config(cfg)?;
    // `snapshot` runs only for provider "ollama" (`routes::ollama::refresh_inventory`).
    let readiness = model_readiness_for("ollama", endpoint, model, key, limits).await;
    let models = list_tags(&native, limits, key).await;
    Ok(json!({
        "endpoint": native,
        "configured_model": model,
        "configured_state": readiness.get("state").cloned().unwrap_or(json!("unavailable")),
        "tags_state": if models.is_some() { "listed" } else { "unavailable" },
        "models": models.unwrap_or_default(),
        "detail": "Inventory only; use POST /api/ollama/pull to download. No num_ctx.",
    }))
}

pub async fn run_warmup(backend: &ResolvedLocalBackend, model: &str, cfg: &AppConfig, audit: &Audit) {
    if !cfg.flag_is_true("models.local_llm.warmup.enabled") {
        return;
    }
    if backend.provider != "ollama" {
        return;
    }
    let Some(native) = native_base_url(&backend.base_url) else {
        tracing::warn!("ollama warmup skipped: endpoint is not a loopback Ollama origin");
        audit.log(json!({"event":"ollama_warmup_degraded","reason":"endpoint"}));
        return;
    };
    if !model_name_ok(model) {
        audit.log(json!({"event":"ollama_warmup_degraded","reason":"model"}));
        return;
    }
    // Loading a cloud tag makes a signed-in Ollama forward the request to ollama.com.
    if cloud_tag(model) {
        audit.log(json!({"event":"ollama_warmup_degraded","reason":"cloud_tag"}));
        return;
    }
    // An alias of a cloud model (`FROM glm-4.6:cloud`) forwards the same way.
    let checked = match InventoryLimits::from_config(cfg) {
        Ok(limits) => refuse_remote_model(&native, model, limits, &backend.api_key).await,
        Err(err) => Err(err),
    };
    if let Err(err) = checked {
        let reason = err.details.get("reason").cloned().unwrap_or(json!("inventory_limits"));
        audit.log(json!({"event":"ollama_warmup_degraded","reason":reason}));
        return;
    }
    let keep_alive = cfg.limit("models.local_llm.warmup.keep_alive_sec");
    let timeout = Duration::from_secs(cfg.limit("models.local_llm.warmup.timeout_sec"));
    if load_model(&native, model, keep_alive, timeout, &backend.api_key).await {
        tracing::info!(model = model, "ollama keep_alive warmup ok");
        audit.log(json!({"event":"ollama_warmup_ok","model":model}));
    } else {
        tracing::warn!(model = model, "ollama keep_alive warmup degraded");
        audit.log(json!({"event":"ollama_warmup_degraded","model":model}));
    }
}

/// Stream NDJSON pull progress. `on_event` receives sanitized status objects.
/// `limits.timeout` is an idle deadline: it bounds the wait for response
/// headers and each gap between body chunks, never the whole transfer.
pub async fn pull_model(
    native: &str,
    model: &str,
    limits: PullLimits,
    api_key: &str,
    cancel: CancellationToken,
    mut on_event: impl FnMut(Value),
) -> Result<()> {
    if !pull_name_ok(model) {
        return Err(static_err("model name rejected"));
    }
    let payload = pull_payload(model);
    debug_assert!(!payload.to_string().contains("num_ctx"));
    let client = pull_client(limits.timeout)?;
    let request = with_backend_key(client.post(format!("{native}/api/pull")), api_key).json(&payload);
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(static_err("pull aborted")),
        response = tokio::time::timeout(limits.timeout, request.send()) => response
            .map_err(|_| static_err("pull request stalled"))?
            .map_err(|_| static_err("pull request failed"))?,
    };
    if !response.status().is_success() {
        return Err(static_err("pull refused"));
    }
    let mut response = response;
    let mut bytes = Vec::new();
    let mut saw_success = false;
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return Err(static_err("pull aborted")),
            chunk = tokio::time::timeout(limits.timeout, response.chunk()) => chunk
                .map_err(|_| static_err("pull stream stalled"))?
                .map_err(|_| static_err("pull stream failed"))?,
        };
        let Some(chunk) = chunk else {
            break;
        };
        // The bound is per line: one chunk may carry many short lines.
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            if part.len() > limits.max_bytes.saturating_sub(bytes.len()) {
                return Err(static_err("pull stream exceeded the configured byte bound"));
            }
            bytes.extend_from_slice(part);
            if part.ends_with(b"\n") {
                if let Some(event) = sanitize_pull_line(&bytes) {
                    if event.get("status").and_then(Value::as_str) == Some("success") {
                        saw_success = true;
                    }
                    on_event(event);
                }
                bytes.clear();
            }
        }
    }
    if !bytes.is_empty() {
        if let Some(event) = sanitize_pull_line(&bytes) {
            if event.get("status").and_then(Value::as_str) == Some("success") {
                saw_success = true;
            }
            on_event(event);
        }
    }
    if saw_success {
        Ok(())
    } else if cancel.is_cancelled() {
        Err(static_err("pull aborted"))
    } else {
        Err(static_err("pull finished without success"))
    }
}

fn sanitize_pull_line(line: &[u8]) -> Option<Value> {
    let line = std::str::from_utf8(line).ok()?.trim();
    if line.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(line).ok()?;
    if parsed.get("error").is_some() {
        return Some(json!({"status":"error"}));
    }
    let status = parsed.get("status").and_then(Value::as_str).unwrap_or("progress");
    let status: String = status.chars().take(64).collect();
    let mut out = json!({"status": status});
    if let Some(total) = parsed.get("total").and_then(Value::as_u64) {
        out["total"] = json!(total);
    }
    if let Some(completed) = parsed.get("completed").and_then(Value::as_u64) {
        out["completed"] = json!(completed);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::post;
    use axum::Router;
    use futures_util::stream;

    /// Pull from a fixture that sends `chunks` as separate body chunks.
    async fn pull_chunks(chunks: Vec<String>, max_bytes: usize) -> (Result<()>, usize) {
        let app = Router::new().route(
            "/api/pull",
            post(move || {
                let chunks = chunks.clone();
                async move {
                    let body = stream::unfold(chunks.into_iter(), |mut rest| async move {
                        let chunk = rest.next()?;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        Some((Ok::<_, std::io::Error>(chunk), rest))
                    });
                    Body::from_stream(body)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this unit test serves a loopback Ollama fixture.
        let native = format!("http://{}", listener.local_addr().unwrap()); // DevSkim: ignore DS137138 because this unit test reaches only its own loopback fixture.
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let limits = PullLimits {
            timeout: Duration::from_secs(5),
            max_bytes,
        };
        let mut events = 0;
        let result = pull_model(&native, "tinyllama", limits, "", CancellationToken::new(), |_| {
            events += 1
        })
        .await;
        server.abort();
        (result, events)
    }

    #[tokio::test]
    async fn the_pull_byte_bound_applies_to_each_line_however_the_body_is_chunked() {
        let line = |len: usize| format!("{{\"status\":\"{}\"}}\n", "x".repeat(len - 14));
        let done = "{\"status\":\"success\"}\n".to_string();
        let body = format!("{}{}{done}", line(1024), line(600));
        let (whole, events) = pull_chunks(vec![body.clone()], 1024).await;
        assert!(whole.is_ok(), "{whole:?}");
        assert_eq!(events, 3);
        let (split, events) = pull_chunks(vec![body[..500].into(), body[500..].into()], 1024).await;
        assert!(split.is_ok(), "{split:?}");
        assert_eq!(events, 3);

        let long = format!("{}{done}", line(1025));
        for chunks in [
            vec![long.clone()],
            vec![long[..500].into(), long[500..].into()],
            vec![format!("{done}{}", line(1026).trim_end())],
        ] {
            let (refused, _) = pull_chunks(chunks, 1024).await;
            assert_eq!(refused.unwrap_err().code, OLLAMA_ERROR);
        }
    }

    #[tokio::test]
    async fn a_failed_tag_query_is_none_not_an_empty_install() {
        let port = crate::common::refused_port();
        let limits = InventoryLimits {
            timeout: Duration::from_secs(2),
            max_bytes: 1 << 16,
        };
        let native = format!("http://127.0.0.1:{port}"); // DevSkim: ignore DS162092 because this unit test needs a refused loopback origin.
        assert!(list_tags(&native, limits, "").await.is_none());
    }

    /// Every native call carries the backend's own key, as the `/api/show`
    /// check does: an authenticated loopback proxy that answers 401 without it
    /// otherwise lists nothing, loads nothing and pulls nothing.
    #[tokio::test]
    async fn native_calls_carry_the_backend_key() {
        use axum::{http::HeaderMap, routing::get, routing::post, Json, Router};
        fn keyed(headers: &HeaderMap) -> bool {
            headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer k")
        }
        let deny = || {
            (
                axum::http::StatusCode::UNAUTHORIZED,
                Json(json!({"error": "unauthorized"})),
            )
        };
        let ok = |body: Value| (axum::http::StatusCode::OK, Json(body));
        let app = Router::new()
            .route(
                "/api/tags",
                get(move |h: HeaderMap| async move {
                    if keyed(&h) { ok(json!({"models":[{"name":"tinyllama:latest","size":1}]})) } else { deny() }
                }),
            )
            .route(
                "/api/ps",
                get(move |h: HeaderMap| async move {
                    if keyed(&h) { ok(json!({"models":[{"name":"tinyllama:latest","model":"tinyllama:latest","context_length":8192}]})) } else { deny() }
                }),
            )
            .route(
                "/api/generate",
                post(move |h: HeaderMap| async move { if keyed(&h) { ok(json!({"done":true})) } else { deny() } }),
            )
            .route(
                "/api/pull",
                post(move |h: HeaderMap| async move { if keyed(&h) { ok(json!({"status":"success"})) } else { deny() } }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this unit test serves a loopback Ollama fixture.
        let native = format!("http://{}", listener.local_addr().unwrap()); // DevSkim: ignore DS137138 because this unit test reaches only its own loopback fixture.
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let limits = InventoryLimits {
            timeout: Duration::from_secs(5),
            max_bytes: 1 << 16,
        };
        let pull = PullLimits {
            timeout: Duration::from_secs(5),
            max_bytes: 1 << 16,
        };
        let timeout = Duration::from_secs(5);
        let token = CancellationToken::new;
        assert!(
            list_tags(&native, limits, "").await.is_none(),
            "the fixture refuses an unkeyed read"
        );
        assert!(!load_model(&native, "tinyllama", 60, timeout, "").await);
        assert!(pull_model(&native, "tinyllama", pull, "", token(), |_| {})
            .await
            .is_err());
        assert_eq!(list_tags(&native, limits, "k").await.map(|rows| rows.len()), Some(1));
        assert_eq!(
            loaded_window_state(&native, "tinyllama:latest", limits, "k").await,
            LoadedWindow::Loaded(8192)
        );
        assert!(load_model(&native, "tinyllama", 60, timeout, " k ").await);
        assert!(pull_model(&native, "tinyllama", pull, "k", token(), |_| {})
            .await
            .is_ok());
    }

    /// A registry host may carry a port (`ollama pull localhost:5000/library/big`):
    /// inventory and warmup keep that name, a pull still refuses any host.
    #[test]
    fn a_registry_host_with_a_port_is_a_model_name_but_never_a_pull() {
        for name in [
            "localhost:5000/library/big:q8",
            "localhost:5000/library/big",
            "registry.example.invalid:443/ns/model:tag",
        ] {
            assert!(model_name_ok(name), "{name}");
            assert!(!pull_name_ok(name), "{name}");
        }
        for name in [
            "localhost:5000/big",
            "localhost:5000/a/b/c",
            "localhost:/library/big",
            "localhost:0/library/big",
            "localhost:99999/library/big",
            "localhost:x/library/big",
            "a:b:c",
            "library/big:q8:x",
        ] {
            assert!(!model_name_ok(name), "{name}");
            assert!(!pull_name_ok(name), "{name}");
        }
        assert_eq!(
            split_tag("localhost:5000/library/big:q8"),
            ("localhost:5000/library/big", Some("q8"))
        );
        assert_eq!(
            split_tag("localhost:5000/library/big"),
            ("localhost:5000/library/big", None)
        );
        assert_eq!(split_tag("qwen3.8:27b"), ("qwen3.8", Some("27b")));
    }

    #[test]
    fn native_url_strips_v1_and_refuses_unsafe_endpoints() {
        assert_eq!(
            native_base_url("http://127.0.0.1:11434/v1").as_deref(), // DevSkim: ignore DS162092 because this unit test pins the loopback Ollama origin.
            Some("http://127.0.0.1:11434") // DevSkim: ignore DS162092 because this unit test pins the loopback Ollama origin.
        );
        assert_eq!(
            native_base_url("http://localhost:11434/v1/").as_deref(), // DevSkim: ignore DS162092 because this unit test pins the loopback Ollama origin.
            Some("http://localhost:11434") // DevSkim: ignore DS162092 because this unit test pins the loopback Ollama origin.
        );
        assert_eq!(
            native_base_url("http://127.0.0.1:11434").as_deref(), // DevSkim: ignore DS162092 because this unit test pins the loopback Ollama origin.
            Some("http://127.0.0.1:11434") // DevSkim: ignore DS162092 because this unit test pins the loopback Ollama origin.
        );
        assert!(native_base_url("http://user:secret@127.0.0.1:11434/v1").is_none()); // DevSkim: ignore DS137138 because this unit test must reject userinfo on loopback HTTP.
        assert!(native_base_url("http://127.0.0.1:11434/v1?token=secret").is_none()); // DevSkim: ignore DS137138 because this unit test must reject query tokens on loopback HTTP.
        assert!(native_base_url("https://example.invalid/v1").is_none());
        assert!(native_base_url("ftp://127.0.0.1/v1").is_none()); // DevSkim: ignore DS162092 because this unit test must reject non-HTTP loopback schemes.
    }

    #[test]
    fn model_names_reject_urls_and_paths() {
        assert!(model_name_ok("tinyllama"));
        assert!(model_name_ok("library/tinyllama:latest"));
        assert!(model_name_ok("qwen3.8:27b-mlx"));
        // A local derived tag (same weights, different Modelfile) is still an Ollama name.
        assert!(model_name_ok("qwen3.8:27b-mlx-cg"));
        assert!(!model_name_ok(""));
        assert!(!model_name_ok("../etc/passwd"));
        assert!(!model_name_ok("http://evil.example/model")); // DevSkim: ignore DS137138 because this unit test rejects URL-shaped model names.
        assert!(!model_name_ok("name with space"));
        assert!(!model_name_ok("a:"));
    }

    /// The tag is the last segment's: a registry host may carry a port.
    #[test]
    fn a_cloud_tag_is_read_from_the_last_path_segment() {
        for cloud in [
            "localhost:5000/library/glm-4.6:cloud",
            "registry.ollama.ai:443/library/glm-4.6:cloud",
            "registry.ollama.ai:443/library/gpt-oss:120b-cloud",
            "hf.co/a/b:cloud",
        ] {
            assert!(cloud_tag(cloud), "{cloud}");
        }
        for local in [
            "localhost:5000/library/big-cloud",
            "localhost:5000/library/big-cloud:latest",
            "registry.ollama.ai:443/library/qwen3.8:27b-mlx-cg",
        ] {
            assert!(!cloud_tag(local), "{local}");
        }
    }

    /// A digest suffix or a character nobody sees does not hide the tag.
    #[test]
    fn a_cloud_tag_survives_a_digest_and_invisible_characters() {
        for cloud in [
            "glm-4.6:cloud@sha256:0123abcd",
            "registry.ollama.ai:443/library/gpt-oss:120b-cloud@sha256:ff",
            "glm-4.6:cloud\u{200B}",
            "glm-4.6:cl\u{200B}oud",
            "\u{FEFF}glm-4.6:cloud",
            "glm-4.6:clo\u{00AD}ud",
            "glm-4.6:cloud\u{2060}",
            "glm-4.6:cloud\t",
        ] {
            assert!(cloud_tag(cloud), "{cloud:?}");
        }
        for local in ["qwen3:8b@sha256:0123abcd", "cloudy:7b\u{200B}", "big-cloud@sha256:ff"] {
            assert!(!cloud_tag(local), "{local:?}");
        }
    }

    /// Only a readable show that names no remote host lets a model run locally.
    #[test]
    fn a_model_is_local_only_when_its_show_names_no_remote_host() {
        let reason = |read: ShowRead<'_>| refuse_unless_shown_local(read).unwrap_err().details["reason"].clone();
        for local in [
            json!({"details": {"family": "qwen3"}}),
            json!({"remote_host": "", "remote_model": "  "}),
            json!({"remote_host": null}),
        ] {
            assert!(!show_names_remote(&local), "{local}");
            assert!(refuse_unless_shown_local(ShowRead::Body(&local)).is_ok(), "{local}");
        }
        for remote in [
            json!({"remote_host": "https://ollama.com:443", "remote_model": "glm-4.6"}),
            json!({"remote_host": "http://192.0.2.7:11434"}), // DevSkim: ignore DS137138 because this unit test fixture is a TEST-NET remote host Ollama would forward to.
            json!({"remote_model": "gpt-oss:120b"}),
            json!({"remote_host": {"unexpected": true}}),
            json!({"remote_host": 1}),
        ] {
            assert!(show_names_remote(&remote), "{remote}");
            assert_eq!(reason(ShowRead::Body(&remote)), "remote_host", "{remote}");
        }
        assert_eq!(reason(ShowRead::Status(404)), "tag_missing");
        assert_eq!(reason(ShowRead::Status(500)), "show_unreadable");
        assert_eq!(reason(ShowRead::Failed), "show_unreadable");
        // A 200 whose body is not an object carries no model facts: unreadable, not local.
        for shapeless in [json!(null), json!([]), json!("glm-local"), json!(7)] {
            assert_eq!(reason(ShowRead::Body(&shapeless)), "show_unreadable", "{shapeless}");
        }
        let err = refuse_unless_shown_local(ShowRead::Failed).unwrap_err();
        assert_eq!(err.code, MODEL_SELECTION_REJECTED);
        assert!(!show_payload("glm-local").to_string().contains("num_ctx"));
        // An unreadable show names its cause for a /loop retry; the refusal is the same.
        let cause = |read: ShowRead<'_>| {
            let err = refuse_unless_shown_local(read).unwrap_err();
            (
                err.details["reason"].clone(),
                err.details["error"].clone(),
                err.details["status"].clone(),
            )
        };
        assert_eq!(
            cause(ShowRead::Unreachable("ConnectError")),
            (json!("show_unreadable"), json!("ConnectError"), Value::Null)
        );
        assert_eq!(
            cause(ShowRead::Status(503)),
            (json!("show_unreadable"), Value::Null, json!(503))
        );
        assert_eq!(
            cause(ShowRead::Failed),
            (json!("show_unreadable"), Value::Null, Value::Null)
        );
        assert_eq!(
            cause(ShowRead::Status(404)),
            (json!("tag_missing"), Value::Null, Value::Null)
        );
    }

    /// A stopped Ollama refuses the connection: the show read says so, as the
    /// chat client would, and still refuses the model.
    #[tokio::test]
    async fn a_closed_ollama_port_is_an_unreachable_show() {
        let native = format!("http://127.0.0.1:{}", crate::common::refused_port()); // DevSkim: ignore DS162092 DS137138 because the refusing loopback port carries no credentials.
        let limits = crate::llm::inventory::InventoryLimits {
            timeout: Duration::from_secs(2),
            max_bytes: 1 << 16,
        };
        let err = refuse_remote_model(&native, "qwen3:8b", limits, "").await.unwrap_err();
        assert_eq!(err.code, MODEL_SELECTION_REJECTED);
        assert_eq!(err.details["reason"], "show_unreadable");
        assert_eq!(err.details["error"], "ConnectError");
    }

    #[test]
    fn pull_names_never_select_a_registry_host() {
        assert!(pull_name_ok("tinyllama"));
        // Ollama cloud tags leave the machine; plain names that mention cloud do not.
        for cloud in ["gpt-oss:120b-cloud", "glm-4.6:cloud", "qwen3-coder:480B-Cloud"] {
            assert!(cloud_tag(cloud), "{cloud}");
            assert!(!pull_name_ok(cloud), "{cloud}");
        }
        for local in ["tinyllama", "cloudy:7b", "qwen3.8:27b-mlx-cg", "cloud-model:latest"] {
            assert!(!cloud_tag(local), "{local}");
        }
        assert!(pull_name_ok("library/tinyllama:latest"));
        assert!(pull_name_ok("qwen3.8:27b-mlx-cg"));
        assert!(model_name_ok("hf.co/user/repo:Q4_K_M"));
        assert!(!pull_name_ok("hf.co/user/repo:Q4_K_M"));
        assert!(!pull_name_ok("registry.example.invalid/ns/model"));
        assert!(!pull_name_ok("127.0.0.1/ns/model:tag")); // DevSkim: ignore DS162092 because this unit test must refuse a loopback registry host in a pull name.
        assert!(!pull_name_ok("a/b/c/d"));
    }

    #[test]
    fn warmup_and_pull_payloads_omit_num_ctx() {
        let warm = warmup_payload("qwen3.8:27b-mlx", 300);
        assert_eq!(warm["keep_alive"], 300);
        assert_eq!(warm["prompt"], "");
        assert_eq!(warm["stream"], false);
        assert!(warm.get("num_ctx").is_none());
        assert!(!warm.to_string().contains("num_ctx"));
        let pull = pull_payload("tinyllama");
        assert_eq!(pull["name"], "tinyllama");
        assert_eq!(pull["model"], "tinyllama");
        assert_eq!(pull["stream"], true);
        assert!(pull.get("num_ctx").is_none());
        assert!(!pull.to_string().contains("num_ctx"));
    }

    #[test]
    fn pull_progress_drops_provider_error_text() {
        let event = sanitize_pull_line(br#"{"error":"fixture-private-provider-error"}"#).unwrap();
        assert_eq!(event["status"], "error");
        assert!(!event.to_string().contains("fixture-private"));
        let ok =
            sanitize_pull_line(br#"{"status":"downloading","digest":"sha256:abc","total":10,"completed":3}"#).unwrap();
        assert_eq!(ok["status"], "downloading");
        assert_eq!(ok["total"], 10);
        assert_eq!(ok["completed"], 3);
        assert!(ok.get("digest").is_none());
    }
}
