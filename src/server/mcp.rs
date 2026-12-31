//! Operator-declared MCP client. Unknown servers fail closed. Tools never
//! auto-discover and never appear on `/loop`.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use serde_json::{json, Value};
use url::Url;

use crate::common::audit::Audit;
use crate::common::authz::McpAuthority;
use crate::common::config::AppConfig;
use crate::common::errors::{HarnessError, Result};
use crate::common::mcp::{call_stdio, mcp_err, namespaced, validate_server_name, validate_tool_name};
use crate::common::mcp_policy::{NetworkPolicy, StdioCapabilities};
use crate::common::tool_broker::assert_allowed;
use crate::llm::backend::LOOPBACK_HOSTS;

use super::web_policy::is_public_ip;
use super::web_search::{pinned_client_builder, validate_addresses};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Stdio,
    Sse,
}

#[derive(Clone)]
pub struct DeclaredServer {
    pub name: String,
    pub transport: Transport,
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub url: Option<String>,
    pub tools: BTreeSet<String>,
    pub env: BTreeMap<String, String>,
    pub capabilities: Option<StdioCapabilities>,
    /// Derived once at load from the declaration (#965): read-only means no
    /// write roots and `network: deny` on a stdio server; every SSE server is privileged (it cannot be confined
    /// locally). Anything unparseable already failed closed at load.
    pub authority: McpAuthority,
    /// Literal `operator_allowed: true` widens a privileged server to
    /// operator accounts; every other value is off.
    pub operator_allowed: bool,
}

impl std::fmt::Debug for DeclaredServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeclaredServer")
            .field("name", &self.name)
            .field("transport", &self.transport)
            .field("tools", &self.tools)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct McpRuntime {
    pub enabled: bool,
    pub sse_allow_loopback: bool,
    pub timeout: Duration,
    pub max_result_bytes: usize,
    pub servers: Vec<DeclaredServer>,
    /// Test hook: pin a fixture SSE host to an address instead of resolving it.
    /// The loopback and public-address checks still apply. Compiled only with
    /// `test-support`.
    #[cfg(any(test, feature = "test-support"))]
    pub test_resolve: Option<(String, SocketAddr)>,
}

impl McpRuntime {
    pub fn from_config(cfg: &AppConfig) -> Result<Self> {
        match cfg.get("mcp") {
            None => return Ok(Self::disabled()),
            Some(value) if value.is_mapping() => {}
            Some(_) => return Err(HarnessError::config("mcp must be a YAML mapping")),
        }
        let timeout_sec = cfg.u64_in("mcp.timeout_sec", 30, 1..=60)?;
        let max_result_bytes = cfg.u64_in("mcp.max_result_bytes", 65_536, 1024..=262_144)?;
        Ok(Self {
            enabled: cfg.flag_is_true("mcp.enabled"),
            sse_allow_loopback: cfg.flag_is_true("mcp.sse_allow_loopback"),
            timeout: Duration::from_secs(timeout_sec),
            max_result_bytes: max_result_bytes as usize,
            servers: parse_servers(cfg)?,
            #[cfg(any(test, feature = "test-support"))]
            test_resolve: None,
        })
    }

    fn disabled() -> Self {
        Self {
            enabled: false,
            sse_allow_loopback: false,
            timeout: Duration::from_secs(15),
            max_result_bytes: 65_536,
            servers: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            test_resolve: None,
        }
    }

    /// The address a test pinned for `host`; release builds always resolve.
    #[cfg(any(test, feature = "test-support"))]
    fn fixture_address(&self, host: &str) -> Option<SocketAddr> {
        self.test_resolve
            .as_ref()
            .filter(|(test_host, _)| test_host == host)
            .map(|(_, addr)| *addr)
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn fixture_address(&self, _host: &str) -> Option<SocketAddr> {
        None
    }

    pub fn broker_allowlist(&self) -> BTreeSet<String> {
        if !self.enabled {
            return BTreeSet::new();
        }
        self.servers
            .iter()
            .flat_map(|server| server.tools.iter().map(|tool| namespaced(&server.name, tool)))
            .collect()
    }

    pub fn status(&self, role: crate::common::authz::Role) -> Value {
        json!({
            "enabled": self.enabled,
            "sse_allow_loopback": self.sse_allow_loopback,
            "servers": self.servers.iter().map(|server| json!({
                "name": server.name,
                "transport": match server.transport {
                    Transport::Stdio => "stdio",
                    Transport::Sse => "sse",
                },
                "tools": server.tools.iter().map(|tool| namespaced(&server.name, tool)).collect::<Vec<_>>(),
                "capabilities": server.capabilities,
                "authority": match server.authority {
                    McpAuthority::ReadOnly => "read_only",
                    McpAuthority::Privileged => "privileged",
                },
                "operator_allowed": server.operator_allowed,
                "allowed": crate::common::authz::mcp_server_allowed(role, server.authority, server.operator_allowed),
            })).collect::<Vec<_>>(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn call(
        &self,
        role: crate::common::authz::Role,
        server: &str,
        tool: &str,
        arguments: Value,
        confirm: bool,
        allowlist: &BTreeSet<String>,
        home: &Path,
        audit: &Audit,
        worker_exe: &Path,
    ) -> Result<Value> {
        let refuse = |code: &str, message: String| {
            audit.log(json!({
                "event": "mcp_refused",
                "code": code,
                "server": server,
                "tool": tool,
            }));
            Err(HarnessError::new(code, message))
        };
        if !confirm {
            return refuse(
                "MCP_CONFIRM_REQUIRED",
                "Explicit confirmation is required to call an MCP tool".into(),
            );
        }
        if !self.enabled {
            return refuse("MCP_DISABLED", "mcp.enabled is off".into());
        }
        let declared = match self.servers.iter().find(|item| item.name == server) {
            Some(item) => item,
            None => return refuse("MCP_UNKNOWN_SERVER", format!("mcp server '{server}' is not declared")),
        };
        if !crate::common::authz::mcp_server_allowed(role, declared.authority, declared.operator_allowed) {
            return refuse(
                "MCP_ROLE_REFUSED",
                format!("mcp server '{server}' is privileged; an admin or an explicit operator_allowed declaration is required"),
            );
        }
        if !declared.tools.contains(tool) {
            return refuse(
                "MCP_UNKNOWN_TOOL",
                format!("tool '{tool}' is not declared on mcp server '{server}'"),
            );
        }
        let namespaced = namespaced(server, tool);
        if let Err(err) = assert_allowed(&namespaced, std::slice::from_ref(&namespaced), allowlist, audit) {
            audit.log(json!({
                "event": "mcp_refused",
                "code": err.code,
                "server": server,
                "tool": tool,
            }));
            return Err(err);
        }
        match declared.transport {
            Transport::Stdio => {
                let capabilities = declared
                    .capabilities
                    .as_ref()
                    .ok_or_else(|| HarnessError::config("MCP stdio capabilities are required"))?;
                let abandoned = audit.if_abandoned(json!({
                    "event": "mcp_stdio_spawn",
                    "transport": "stdio",
                    "capabilities": capabilities,
                    "server": server,
                    "tool": tool,
                    "outcome": "abandoned",
                }));
                let called = call_stdio(
                    &declared.argv,
                    declared.cwd.as_deref(),
                    &declared.env,
                    tool,
                    arguments,
                    self.timeout,
                    self.max_result_bytes,
                    Some(home),
                    capabilities,
                    worker_exe,
                )
                .await;
                abandoned.settle();
                match called {
                    Ok(outcome) => {
                        audit.log(json!({
                            "event": "mcp_stdio_spawn",
                            "transport": "stdio",
                            "backend": outcome.backend,
                            "probe_reason": outcome.probe_reason,
                            "capabilities": declared.capabilities,
                            "server": server,
                            "tool": tool,
                            "outcome": "ok",
                        }));
                        Ok(outcome.result)
                    }
                    Err(err) => {
                        let event = if err.code == "MCP_HOME_REFUSED" || err.code == "MCP_TIMEOUT" {
                            "mcp_refused"
                        } else {
                            "mcp_stdio_spawn"
                        };
                        audit.log(json!({
                            "event": event,
                            "transport": "stdio",
                            "code": err.code,
                            "server": server,
                            "tool": tool,
                            "outcome": "error",
                            "capabilities": declared.capabilities,
                        }));
                        Err(err)
                    }
                }
            }
            Transport::Sse => {
                let url = match declared.url.as_deref() {
                    Some(url) => url,
                    None => return refuse("MCP_SSE", "sse server missing url".into()),
                };
                let abandoned = audit.if_abandoned(json!({
                    "event": "mcp_sse_call",
                    "transport": "sse",
                    "server": server,
                    "tool": tool,
                    "outcome": "abandoned",
                }));
                let called = tokio::time::timeout(self.timeout, call_sse(self, url, tool, arguments)).await;
                abandoned.settle();
                match called {
                    Ok(Ok(result)) => {
                        audit.log(json!({
                            "event": "mcp_sse_call",
                            "transport": "sse",
                            "server": server,
                            "tool": tool,
                            "outcome": "ok",
                        }));
                        Ok(result)
                    }
                    Ok(Err(err)) => {
                        let event = if err.code == "MCP_SSRF_DENIED" || err.code == "MCP_TIMEOUT" {
                            "mcp_refused"
                        } else {
                            "mcp_sse_call"
                        };
                        audit.log(json!({
                            "event": event,
                            "transport": "sse",
                            "code": err.code,
                            "server": server,
                            "tool": tool,
                            "outcome": "error",
                        }));
                        Err(err)
                    }
                    Err(_) => {
                        let err = mcp_err("MCP_TIMEOUT", "sse MCP call timed out");
                        audit.log(json!({
                            "event": "mcp_refused",
                            "transport": "sse",
                            "code": "MCP_TIMEOUT",
                            "server": server,
                            "tool": tool,
                            "outcome": "error",
                        }));
                        Err(err)
                    }
                }
            }
        }
    }
}

fn parse_servers(cfg: &AppConfig) -> Result<Vec<DeclaredServer>> {
    match cfg.get("mcp.servers") {
        None => Ok(Vec::new()),
        Some(serde_yaml_ng::Value::Sequence(items)) => {
            let mut out = Vec::with_capacity(items.len());
            let mut seen = BTreeSet::new();
            for item in items {
                let server = parse_server(item)?;
                if !seen.insert(server.name.clone()) {
                    return Err(HarnessError::config(format!(
                        "duplicate mcp server name '{}'",
                        server.name
                    )));
                }
                out.push(server);
            }
            Ok(out)
        }
        Some(_) => Err(HarnessError::config("mcp.servers must be a YAML sequence")),
    }
}

/// The authority a declaration carries (#965): read-only only when a stdio
/// server declares no write roots and `network: deny`. SSE servers cannot be confined locally and are privileged, as
/// is any stdio server with broader grants.
fn declared_authority(transport: Transport, capabilities: Option<&StdioCapabilities>) -> McpAuthority {
    match (transport, capabilities) {
        (Transport::Stdio, Some(caps)) if caps.write_roots.is_empty() && caps.network == NetworkPolicy::Deny => {
            McpAuthority::ReadOnly
        }
        _ => McpAuthority::Privileged,
    }
}

fn parse_server(value: &serde_yaml_ng::Value) -> Result<DeclaredServer> {
    let map = value
        .as_mapping()
        .ok_or_else(|| HarnessError::config("each mcp.servers entry must be a mapping"))?;
    let get = |key: &str| map.get(serde_yaml_ng::Value::String(key.into()));
    let name = validate_server_name(get("name").and_then(|v| v.as_str()).unwrap_or(""))?;
    let transport = match get("transport").and_then(|v| v.as_str()).unwrap_or("") {
        "stdio" => Transport::Stdio,
        "sse" => Transport::Sse,
        _ => {
            return Err(HarnessError::config(format!(
                "mcp server '{name}' transport must be stdio or sse"
            )))
        }
    };
    // Same literal-boolean semantics as `flag_is_true`: only YAML `true` is on.
    let operator_allowed = matches!(get("operator_allowed"), Some(serde_yaml_ng::Value::Bool(true)));
    let tools = match get("tools") {
        Some(serde_yaml_ng::Value::Sequence(items)) => {
            let mut set = BTreeSet::new();
            for item in items {
                set.insert(validate_tool_name(item.as_str().unwrap_or(""))?);
            }
            set
        }
        None => BTreeSet::new(),
        Some(_) => {
            return Err(HarnessError::config(format!(
                "mcp server '{name}' tools must be a sequence of strings"
            )))
        }
    };
    let mut env = BTreeMap::new();
    if let Some(serde_yaml_ng::Value::Mapping(entries)) = get("env") {
        for (key, value) in entries {
            let key = key
                .as_str()
                .ok_or_else(|| HarnessError::config(format!("mcp server '{name}' env keys must be strings")))?;
            let value = value
                .as_str()
                .ok_or_else(|| HarnessError::config(format!("mcp server '{name}' env values must be strings")))?;
            env.insert(key.to_string(), value.to_string());
        }
    } else if get("env").is_some() {
        return Err(HarnessError::config(format!(
            "mcp server '{name}' env must be a mapping"
        )));
    }
    // Keep the existing blocked destination-name policy before resolving values.
    let env = crate::common::mcp::filter_env(&env)
        .into_iter()
        .map(|(key, value)| resolve_mcp_secret(&value).map(|value| (key, value)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    match transport {
        Transport::Stdio => {
            let capabilities: StdioCapabilities =
                serde_yaml_ng::from_value(get("capabilities").cloned().ok_or_else(|| {
                    HarnessError::config("MCP stdio requires explicit versioned capabilities; see docs/MCP.md")
                })?)
                .map_err(|_| HarnessError::config("invalid MCP stdio capabilities"))?;
            capabilities.validate()?;
            let argv = match get("command") {
                Some(serde_yaml_ng::Value::Sequence(items)) => items
                    .iter()
                    .map(|item| {
                        item.as_str().map(str::to_string).ok_or_else(|| {
                            HarnessError::config(format!("mcp server '{name}' command entries must be strings"))
                        })
                    })
                    .collect::<Result<Vec<_>>>()?,
                _ => {
                    return Err(HarnessError::config(format!(
                        "mcp server '{name}' stdio transport requires command as a string sequence"
                    )))
                }
            };
            if argv.is_empty() || !PathBuf::from(&argv[0]).is_absolute() {
                return Err(HarnessError::config(format!(
                    "mcp server '{name}' command must start with an absolute path"
                )));
            }
            let cwd = match get("cwd") {
                Some(value) => {
                    let path = value
                        .as_str()
                        .ok_or_else(|| HarnessError::config("MCP cwd must be an absolute path string"))?;
                    let cwd = PathBuf::from(path);
                    if !cwd.is_absolute() {
                        return Err(HarnessError::config(format!(
                            "mcp server '{name}' cwd must be an absolute path"
                        )));
                    }
                    Some(cwd)
                }
                None => None,
            };
            Ok(DeclaredServer {
                name,
                transport,
                argv,
                cwd,
                url: None,
                tools,
                env,
                authority: declared_authority(transport, Some(&capabilities)),
                operator_allowed,
                capabilities: Some(capabilities),
            })
        }
        Transport::Sse => {
            let url = get("url")
                .and_then(|v| v.as_str())
                .ok_or_else(|| HarnessError::config(format!("mcp server '{name}' sse transport requires url")))?;
            let url = resolve_mcp_secret(url)?;
            Ok(DeclaredServer {
                name,
                transport,
                argv: Vec::new(),
                cwd: None,
                url: Some(url),
                tools,
                env,
                authority: declared_authority(transport, None),
                operator_allowed,
                capabilities: None,
            })
        }
    }
}

fn resolve_mcp_secret(value: &str) -> Result<String> {
    if value
        .strip_prefix("env:")
        .is_some_and(crate::common::mcp::blocked_env_key)
    {
        return Err(HarnessError::config(
            "MCP cannot reference a reserved environment secret",
        ));
    }
    crate::common::config::resolve_secret(value)
}

async fn pinned_client(runtime: &McpRuntime, target: &Url) -> Result<reqwest::Client> {
    let host = target
        .host_str()
        .ok_or_else(|| mcp_err("MCP_SSE", "sse url missing host"))?
        .trim_matches(['[', ']'])
        .to_string();
    let port = target
        .port_or_known_default()
        .ok_or_else(|| mcp_err("MCP_SSE", "sse url missing port"))?;
    let loopback_host = LOOPBACK_HOSTS.contains(&host.to_lowercase().as_str());
    if loopback_host && !runtime.sse_allow_loopback {
        return Err(mcp_err(
            "MCP_SSRF_DENIED",
            "loopback SSE MCP is disabled (mcp.sse_allow_loopback)",
        ));
    }
    let addresses = match runtime.fixture_address(&host) {
        Some(addr) => vec![addr],
        None => lookup_sse_addresses(&host, port).await?,
    };
    if loopback_host {
        if addresses.is_empty()
            || addresses.len() > crate::common::dns::MAX_PINNED_ADDRESSES
            || addresses.iter().any(|a| !a.ip().is_loopback())
        {
            return Err(mcp_err(
                "MCP_SSRF_DENIED",
                "loopback SSE DNS answer was not loopback-only",
            ));
        }
    } else {
        validate_addresses(&addresses).map_err(|e| mcp_err("MCP_SSRF_DENIED", e.message))?;
        if addresses.iter().any(|a| !is_public_ip(a.ip())) {
            return Err(mcp_err(
                "MCP_SSRF_DENIED",
                "sse DNS answer includes prohibited addresses",
            ));
        }
    }
    pinned_client_builder(&host, &addresses, runtime.timeout)
        .user_agent("CGagentHarness-mcp/1.0")
        .build()
        .map_err(sse_transport_error)
}

/// Fixed text for a reqwest failure. Its `Display` embeds the request URL,
/// and an SSE URL may carry a token in its query, so the operator-facing
/// error names only the failure kind.
fn sse_transport_error(e: reqwest::Error) -> HarnessError {
    let what = if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "connection failed"
    } else if e.is_body() || e.is_decode() {
        "response read failed"
    } else if e.is_builder() {
        "client setup failed"
    } else {
        "request failed"
    };
    mcp_err("MCP_SSE", format!("sse {what}"))
}

async fn lookup_sse_addresses(host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    crate::common::dns::lookup_bounded(host, port)
        .await
        .map_err(|_| mcp_err("MCP_SSE", "DNS lookup failed"))
}

async fn call_sse(runtime: &McpRuntime, raw_url: &str, tool: &str, arguments: Value) -> Result<Value> {
    let target = Url::parse(raw_url).map_err(|_| mcp_err("MCP_SSE", "sse url is not a valid URL"))?;
    if !matches!(target.scheme(), "http" | "https") {
        return Err(mcp_err("MCP_SSE", "sse url must be http or https"));
    }
    let client = pinned_client(runtime, &target).await?;
    let sse = client
        .get(target.clone())
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .send()
        .await
        .map_err(sse_transport_error)?;
    if !sse.status().is_success() {
        return Err(mcp_err("MCP_SSE", format!("sse GET status {}", sse.status())));
    }
    let mut stream = SseStream::new(sse, runtime.max_result_bytes);
    let data = stream.endpoint().await?;
    let endpoint = endpoint_url(&target, &data)?;
    jsonrpc_post(
        &client,
        runtime,
        &endpoint,
        Some(&mut stream),
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "cgagentharness", "version": env!("CARGO_PKG_VERSION")},
        }),
    )
    .await?;
    let _ = jsonrpc_post(
        &client,
        runtime,
        &endpoint,
        None,
        "notifications/initialized",
        json!({}),
    )
    .await;
    jsonrpc_post(
        &client,
        runtime,
        &endpoint,
        Some(&mut stream),
        "tools/call",
        json!({"name": tool, "arguments": arguments}),
    )
    .await
}

/// SSE framing: bytes in, complete events out. CRLF and lone CR count as LF,
/// across chunk edges; only events ended by a blank line are returned, so a
/// comment or keep-alive cannot cut one short; unparsed bytes stay under `max`.
struct SseEvents {
    pending: Vec<u8>,
    after_cr: bool,
    max: usize,
}

impl SseEvents {
    fn new(max: usize) -> Self {
        Self {
            pending: Vec::new(),
            after_cr: false,
            max,
        }
    }

    fn push(&mut self, chunk: &[u8]) -> Result<()> {
        for &byte in chunk {
            if std::mem::take(&mut self.after_cr) && byte == b'\n' {
                continue;
            }
            if byte == b'\r' {
                self.after_cr = true;
                self.pending.push(b'\n');
            } else {
                self.pending.push(byte);
            }
        }
        if self.pending.len() > self.max {
            return Err(mcp_err("MCP_RESULT_TOO_LARGE", "sse event exceeds cap"));
        }
        Ok(())
    }

    /// The next complete event as (name, data). A missing `event` field means
    /// `message`; several `data` lines join with a newline; a field may be
    /// written with or without the space after its colon; comments, keep-alives and data-less
    /// events are skipped.
    fn take(&mut self) -> Result<Option<(String, String)>> {
        while let Some(end) = self.pending.windows(2).position(|w| w == b"\n\n") {
            let raw: Vec<u8> = self.pending.drain(..end + 2).collect();
            let text =
                std::str::from_utf8(&raw[..end]).map_err(|_| mcp_err("MCP_PROTOCOL", "sse event is not UTF-8"))?;
            let (mut name, mut data) = (None, Vec::new());
            for line in text.lines().filter(|line| !line.starts_with(':')) {
                let (field, value) = line.split_once(':').unwrap_or((line, ""));
                let value = value.strip_prefix(' ').unwrap_or(value);
                match field {
                    "event" => name = Some(value),
                    "data" => data.push(value),
                    _ => {}
                }
            }
            // As in the SSE spec, an event without a data line is not dispatched.
            if !data.is_empty() {
                return Ok(Some((name.unwrap_or("message").to_string(), data.join("\n"))));
            }
        }
        Ok(None)
    }
}

/// The GET event stream, held open for the whole call. Under the HTTP+SSE
/// transport (`2024-11-05`) a server answers each POST with `202 Accepted` and
/// sends the JSON-RPC reply here as a `message` event, so dropping the stream
/// after the endpoint event would lose every reply. The caller's overall
/// deadline bounds how long it is read.
struct SseStream {
    response: reqwest::Response,
    events: SseEvents,
}

impl SseStream {
    fn new(response: reqwest::Response, max: usize) -> Self {
        Self {
            response,
            events: SseEvents::new(max),
        }
    }

    async fn next_event(&mut self) -> Result<Option<(String, String)>> {
        loop {
            if let Some(event) = self.events.take()? {
                return Ok(Some(event));
            }
            match self.response.chunk().await.map_err(sse_transport_error)? {
                Some(chunk) => self.events.push(&chunk)?,
                None => return Ok(None),
            }
        }
    }

    async fn endpoint(&mut self) -> Result<String> {
        while let Some((name, data)) = self.next_event().await? {
            if name == "endpoint" {
                return Ok(data);
            }
        }
        Err(mcp_err("MCP_SSE", "sse stream closed before endpoint"))
    }

    /// The JSON-RPC reply with `id`, skipping server notifications, requests
    /// and replies to other ids.
    async fn reply(&mut self, id: i64) -> Result<Value> {
        while let Some((name, data)) = self.next_event().await? {
            if name != "message" {
                continue;
            }
            let message: Value = serde_json::from_str(&data).map_err(|e| mcp_err("MCP_PROTOCOL", e.to_string()))?;
            if message.get("id") == Some(&json!(id)) && message.get("method").is_none() {
                return Ok(message);
            }
        }
        Err(mcp_err("MCP_SSE", "sse stream closed before the reply"))
    }
}

/// The endpoint event's URL, resolved against the configured SSE URL.
fn endpoint_url(base: &Url, data: &str) -> Result<Url> {
    let endpoint = base
        .join(data.trim())
        .map_err(|_| mcp_err("MCP_SSE", "sse endpoint is not a valid URL"))?;
    // The pinned client only validated the configured host. An endpoint
    // on another scheme, host, or port (an IP literal skips DNS entirely)
    // would send JSON-RPC to an unvalidated target, so refuse it without
    // echoing either URL.
    if endpoint.origin() != base.origin() {
        return Err(mcp_err(
            "MCP_SSE",
            "sse endpoint must share the configured url's scheme, host, and port",
        ));
    }
    Ok(endpoint)
}

/// Read a JSON-RPC POST body under `max` bytes, refusing early on an
/// oversized Content-Length and otherwise as soon as the bytes read pass it.
async fn read_capped_body(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    let too_large = || mcp_err("MCP_RESULT_TOO_LARGE", "sse MCP frame exceeds cap");
    if response.content_length().is_some_and(|len| len > max as u64) {
        return Err(too_large());
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(sse_transport_error)? {
        if buf.len() + chunk.len() > max {
            return Err(too_large());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn jsonrpc_post(
    client: &reqwest::Client,
    runtime: &McpRuntime,
    endpoint: &Url,
    stream: Option<&mut SseStream>,
    method: &str,
    params: Value,
) -> Result<Value> {
    static SSE_ID: AtomicI64 = AtomicI64::new(1);
    let mut message = json!({"jsonrpc": "2.0", "method": method, "params": params});
    let id = if method == "notifications/initialized" {
        None
    } else {
        let id = SSE_ID.fetch_add(1, Ordering::Relaxed);
        message["id"] = json!(id);
        Some(id)
    };
    let response = client
        .post(endpoint.clone())
        .json(&message)
        .send()
        .await
        .map_err(sse_transport_error)?;
    if method == "notifications/initialized" {
        return Ok(json!({}));
    }
    if !response.status().is_success() {
        return Err(mcp_err("MCP_SSE", format!("sse POST status {}", response.status())));
    }
    // A spec server answers `202 Accepted` (the Python SDK with the text body
    // "Accepted") and sends the reply on the event stream; a server that
    // replies in the POST body is still accepted.
    let accepted = response.status() == reqwest::StatusCode::ACCEPTED;
    let bytes = read_capped_body(response, runtime.max_result_bytes).await?;
    let reply: Value = match (id, stream) {
        (Some(id), Some(stream)) if accepted || bytes.iter().all(u8::is_ascii_whitespace) => stream.reply(id).await?,
        _ => serde_json::from_slice(&bytes).map_err(|e| mcp_err("MCP_PROTOCOL", e.to_string()))?,
    };
    if let Some(id) = id {
        if reply.get("id") != Some(&json!(id)) {
            return Err(mcp_err("MCP_PROTOCOL", "sse response id mismatch"));
        }
    }
    if let Some(err) = reply.get("error") {
        return Err(mcp_err(
            "MCP_CALL_FAILED",
            err.get("message").and_then(Value::as_str).unwrap_or("tool call failed"),
        ));
    }
    reply
        .get("result")
        .cloned()
        .ok_or_else(|| mcp_err("MCP_PROTOCOL", "sse response missing result"))
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[tokio::test]
    async fn sse_transport_errors_never_echo_the_url() {
        // An owned listener that accepts and drops the connection fails the
        // request deterministically; a released port could be re-bound by a
        // concurrent test.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); // DevSkim: ignore DS162092 because this fixture listener is loopback only.
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                drop(stream);
            }
        });
        let runtime = McpRuntime {
            sse_allow_loopback: true,
            ..McpRuntime::disabled()
        };
        let url = format!("http://127.0.0.1:{port}/sse?token=sse-url-secret-token"); // DevSkim: ignore DS162092 because the request must reach that owned loopback listener.
        let err = call_sse(&runtime, &url, "echo", json!({})).await.unwrap_err();
        server.join().unwrap();
        // Fixed failure messages: the error under test may carry the token.
        assert!(err.code == "MCP_SSE", "unexpected error code");
        assert!(
            err.message.starts_with("sse ") && !err.message.contains("http"),
            "transport error message is not a fixed kind"
        );
        let shown = format!("{err:?}");
        assert!(
            !shown.contains("sse-url-secret-token") && !shown.contains("/sse?"),
            "transport error echoed the SSE URL"
        );
    }

    /// The first `endpoint` event's data after pushing `stream`, either whole or
    /// one byte at a time (so CRLF pairs straddle chunk edges).
    fn endpoint_data(stream: &str, bytewise: bool) -> Option<String> {
        let mut events = SseEvents::new(4096);
        let chunks: Vec<&[u8]> = if bytewise {
            stream.as_bytes().chunks(1).collect()
        } else {
            vec![stream.as_bytes()]
        };
        for chunk in chunks {
            events.push(chunk).unwrap();
            while let Some((name, data)) = events.take().unwrap() {
                if name == "endpoint" {
                    return Some(data);
                }
            }
        }
        None
    }

    #[test]
    fn rejects_malformed_limits_without_echoing_values() {
        for key in ["timeout_sec", "max_result_bytes"] {
            for value in [
                "'private-canary'",
                "'15'",
                "2.5",
                "-1",
                "null",
                "true",
                "[]",
                "0",
                "262145",
            ] {
                let cfg = AppConfig::from_str(&format!("mcp: {{{key}: {value}}}"), Path::new("config.yaml")).unwrap();
                let error = McpRuntime::from_config(&cfg).unwrap_err();
                assert_eq!(error.code, "CONFIG_ERROR");
                assert!(error.message.contains(key));
                assert!(!error.message.contains("private-canary"));
            }
        }
        for text in [
            "{}",
            "mcp: {}",
            "mcp: {timeout_sec: 1, max_result_bytes: 1024}",
            "mcp: {timeout_sec: 60, max_result_bytes: 262144}",
        ] {
            let cfg = AppConfig::from_str(text, Path::new("config.yaml")).unwrap();
            assert!(McpRuntime::from_config(&cfg).is_ok());
        }
    }

    #[test]
    fn sse_events_read_only_complete_events_in_either_spelling() {
        for (stream, expected) in [
            ("event: endpoint\ndata: /m?s=1\n\n", Some("/m?s=1")),
            ("event:endpoint\ndata:/m?s=1\n\n", Some("/m?s=1")),
            ("event: endpoint\r\ndata: /m?s=1\r\n\r\n", Some("/m?s=1")),
            ("event: endpoint\rdata: /m?s=1\r\r", Some("/m?s=1")),
            ("data: /m?s=1\nevent: endpoint\n\n", Some("/m?s=1")),
            (": keep-alive\n\nevent: endpoint\ndata: /m?s=1\n\n", Some("/m?s=1")),
            (
                "retry: 3000\n\nevent: message\ndata: {}\n\nevent: endpoint\ndata: /m\n\n",
                Some("/m"),
            ),
            // Still arriving: no blank line has ended the endpoint event yet.
            ("event: endpoint\ndata: /m?s=1", None),
            ("event: endpoint\ndata: /m?s=1\n", None),
            (": keep-alive\n\nevent: endpoint\ndata: /mess", None),
            // An event line and a data line in different events are not one event.
            ("event: endpoint\n\ndata: /m\n\n", None),
            ("event: message\ndata: /m\n\n", None),
            ("event: endpoints\ndata: /m\n\n", None),
            ("", None),
        ] {
            for bytewise in [false, true] {
                assert_eq!(
                    endpoint_data(stream, bytewise).as_deref(),
                    expected,
                    "{stream:?} bytewise={bytewise}"
                );
            }
        }
    }

    #[test]
    fn sse_events_name_messages_join_data_and_bound_pending_bytes() {
        let mut events = SseEvents::new(64);
        events.push(b"data: {\"a\":\ndata: 1}\n\n: ping\n\n").unwrap();
        assert_eq!(events.take().unwrap(), Some(("message".into(), "{\"a\":\n1}".into())));
        assert_eq!(events.take().unwrap(), None);
        let err = SseEvents::new(8).push(b"data: 0123456789").unwrap_err();
        assert_eq!(err.code, "MCP_RESULT_TOO_LARGE");
    }

    #[test]
    fn sse_endpoint_accepts_same_origin() {
        let base = Url::parse("http://127.0.0.1:8791/sse?token=t").unwrap(); // DevSkim: ignore DS137138,DS162092 because this is a loopback test fixture.
        let relative = endpoint_url(&base, "/messages?session=1").unwrap();
        assert_eq!(relative.as_str(), "http://127.0.0.1:8791/messages?session=1"); // DevSkim: ignore DS137138,DS162092 because this is a loopback test fixture.
        let absolute = endpoint_url(&base, "http://127.0.0.1:8791/m").unwrap(); // DevSkim: ignore DS137138,DS162092 because this is a loopback test fixture.
        assert_eq!(absolute.path(), "/m");
        let https = Url::parse("https://mcp.example.org/sse").unwrap();
        let default_port = endpoint_url(&https, "https://MCP.example.org:443/m").unwrap();
        assert_eq!(default_port.host_str(), Some("mcp.example.org"));
    }

    #[test]
    fn sse_endpoint_refuses_cross_origin_without_echoing() {
        let base = Url::parse("http://127.0.0.1:8791/sse").unwrap(); // DevSkim: ignore DS137138,DS162092 because this is a loopback test fixture.
        for data in [
            "http://127.0.0.1:8792/m", // other port DevSkim: ignore DS162092 because this is a loopback test fixture.
            "http://169.254.169.254/latest", // other host (metadata IP literal) DevSkim: ignore DS137138,DS162092 because this metadata IP is a cross-origin input the test expects refused and is never contacted.
            "http://[::1]:8791/m", // other host (v6 loopback) DevSkim: ignore DS137138,DS162092 because this is a loopback test fixture.
            "//evil.example/m",    // scheme-relative other host
            "https://127.0.0.1:8791/m", // scheme switch DevSkim: ignore DS162092 because this is a loopback test fixture.
        ] {
            let err = endpoint_url(&base, data).unwrap_err();
            assert_eq!(err.code, "MCP_SSE", "{data}");
            assert!(
                !err.message.contains("://") && !err.message.contains("169.254") && !err.message.contains("evil"),
                "error echoed a URL for {data}"
            );
        }
        let https = Url::parse("https://mcp.example.org/sse").unwrap();
        let downgrade = "http://mcp.example.org/m"; // DevSkim: ignore DS137138,DS162092 because this is an https-to-http downgrade the test expects refused and is never contacted.
        assert!(endpoint_url(&https, downgrade).is_err());
    }

    /// One-shot loopback HTTP server that answers the first request with `response`.
    fn one_shot_server(response: Vec<u8>) -> (u16, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); // DevSkim: ignore DS162092 because this fixture listener is loopback only.
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut seen = Vec::new();
                let mut buf = [0u8; 4096];
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = stream.write_all(&response);
            }
        });
        (port, handle)
    }

    async fn post_to(port: u16, max: usize) -> Result<Value> {
        let runtime = McpRuntime {
            max_result_bytes: max,
            ..McpRuntime::disabled()
        };
        let endpoint = Url::parse(&format!("http://127.0.0.1:{port}/m")).unwrap(); // DevSkim: ignore DS137138,DS162092 because this is a loopback test fixture.
                                                                                   // tls-verifier: loopback
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        jsonrpc_post(&client, &runtime, &endpoint, None, "tools/call", json!({})).await
    }

    #[tokio::test]
    async fn jsonrpc_post_refuses_oversized_content_length_before_reading() {
        // Declares 10 MB but sends nothing more: must refuse on the header alone.
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 10485760\r\n\r\n".to_vec();
        let (port, server) = one_shot_server(head);
        let err = post_to(port, 1024).await.unwrap_err();
        assert_eq!(err.code, "MCP_RESULT_TOO_LARGE");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn jsonrpc_post_refuses_streamed_body_past_cap() {
        let mut resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n".to_vec();
        resp.extend(std::iter::repeat_n(b' ', 4096));
        let (port, server) = one_shot_server(resp);
        let err = post_to(port, 1024).await.unwrap_err();
        assert_eq!(err.code, "MCP_RESULT_TOO_LARGE");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn jsonrpc_post_accepts_body_at_cap() {
        let body = br#"{"jsonrpc":"2.0","id":ID,"result":{}}"#;
        // The id is process-global; accept any id by checking the error kind instead.
        let mut resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        resp.extend_from_slice(body);
        let (port, server) = one_shot_server(resp);
        let err = post_to(port, body.len()).await.unwrap_err();
        // Not refused for size: it reached JSON parsing (the placeholder id is not valid JSON).
        assert_eq!(err.code, "MCP_PROTOCOL");
        server.join().unwrap();
    }

    #[test]
    fn secret_references_resolve_at_the_mcp_consumer_without_exposing_or_forwarding_reserved_keys() {
        let name = "CGAH_MCP_REFERENCE_FIXTURE";
        let secret = "test-api-key-0123456789";
        std::env::set_var(name, secret);
        let command = serde_json::to_string(&std::env::current_exe().unwrap()).unwrap();
        let yaml = format!("name: fixture\ntransport: stdio\ncommand: [{command}]\ncapabilities: {{version: 1, network: deny, containment: process_group}}\nenv:\n  FIXTURE_TOKEN: env:{name}\n  GROK_API_KEY: env:MISSING_RESERVED_DESTINATION\n");
        let input = serde_yaml_ng::from_str(&yaml).unwrap();
        let server = parse_server(&input).unwrap();
        assert_eq!(server.env.get("FIXTURE_TOKEN").unwrap(), secret);
        assert!(!server.env.contains_key("GROK_API_KEY"));
        assert!(!format!("{server:?}").contains(secret));
        assert!(yaml.contains(&format!("env:{name}")));
        let alias = serde_yaml_ng::from_str(&yaml.replace(&format!("env:{name}"), "env:GROK_API_KEY")).unwrap();
        assert!(parse_server(&alias).is_err());
        std::env::set_var(name, "https://example.invalid/sse?token=synthetic-url-bearer-304");
        let sse = serde_yaml_ng::from_str(&format!("name: fixture\ntransport: sse\nurl: env:{name}\n")).unwrap();
        let server = parse_server(&sse).unwrap();
        assert!(server.url.unwrap().contains("synthetic-url-bearer-304"));
        std::env::remove_var(name);
        let error = parse_server(&sse).unwrap_err();
        assert!(!error.to_string().contains(name));
        let reserved = serde_yaml_ng::from_str("name: fixture\ntransport: sse\nurl: env:GROK_API_KEY\n").unwrap();
        assert!(parse_server(&reserved).is_err());
    }

    #[test]
    fn stdio_never_invents_missing_or_malformed_capabilities() {
        let command = serde_json::to_string(&std::env::current_exe().unwrap()).unwrap();
        let base = format!("name: fixture\ntransport: stdio\ncommand: [{command}]\ntools: [echo]\n");
        for suffix in [
            "",
            "capabilities: null",
            "capabilities: {}",
            "capabilities: {version: 2, network: deny, containment: process_group}",
            "capabilities: {version: 1, network: [example.org], containment: process_group}",
            "capabilities: {version: 1, network: deny, containment: process_group, read_roots: [/]}",
        ] {
            let input = serde_yaml_ng::from_str(&format!("{base}{suffix}")).unwrap();
            assert!(parse_server(&input).is_err(), "{suffix}");
        }
        let valid = "capabilities: {version: 1, network: deny, containment: process_group}";
        let input = serde_yaml_ng::from_str(&format!("{base}{valid}")).unwrap();
        assert!(parse_server(&input).is_ok());
    }

    #[test]
    fn server_authority_comes_from_the_declaration_and_operator_allowed_is_literal() {
        use crate::common::authz::McpAuthority;
        let command = serde_json::to_string(&std::env::current_exe().unwrap()).unwrap();
        let base = format!("name: fixture\ntransport: stdio\ncommand: [{command}]\ntools: [echo]\n");
        // An absolute root on this platform.
        let root = serde_json::to_string(&std::env::temp_dir()).unwrap();
        // Read-only: no write roots, network deny.
        let read_only = serde_yaml_ng::from_str(&format!(
            "{base}capabilities: {{version: 1, network: deny, containment: process_group, read_roots: [{root}]}}\n"
        ))
        .unwrap();
        let server = parse_server(&read_only).unwrap();
        assert_eq!(server.authority, McpAuthority::ReadOnly);
        assert!(!server.operator_allowed);
        // Write roots or unrestricted network are privileged.
        for caps in [
            format!("capabilities: {{version: 1, network: deny, containment: process_group, write_roots: [{root}]}}"),
            "capabilities: {version: 1, network: unrestricted, containment: process_group}".into(),
        ] {
            let input = serde_yaml_ng::from_str(&format!("{base}{caps}\n")).unwrap();
            assert_eq!(
                parse_server(&input).unwrap().authority,
                McpAuthority::Privileged,
                "{caps}"
            );
        }
        // SSE cannot be confined locally: privileged.
        let sse = serde_yaml_ng::from_str("name: fixture\ntransport: sse\nurl: http://127.0.0.1:9/m\n").unwrap(); // DevSkim: ignore DS137138 because this parse fixture never dials.
        assert_eq!(parse_server(&sse).unwrap().authority, McpAuthority::Privileged);
        // Only literal YAML true widens a privileged server to operators.
        for (suffix, expected) in [
            ("operator_allowed: true", true),
            ("operator_allowed: \"true\"", false),
            ("operator_allowed: 1", false),
            ("operator_allowed: yes", false),
        ] {
            let input = serde_yaml_ng::from_str(&format!(
                "{base}capabilities: {{version: 1, network: deny, containment: process_group, write_roots: [{root}]}}\n{suffix}\n"
            ))
            .unwrap();
            assert_eq!(parse_server(&input).unwrap().operator_allowed, expected, "{suffix}");
        }
        // MCP authority is restart-only: no mcp key is reloadable.
        assert!(
            !crate::server::config_reload::RELOADABLE
                .iter()
                .any(|key| key.starts_with("mcp")),
            "mcp authority settings must stay restart-only"
        );
    }
}
