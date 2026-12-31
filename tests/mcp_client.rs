//! Outbound MCP client: broker gating, stdio/SSE fixtures, SSRF, secret stripping.

mod common;

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;

use cgagentharness::common::home::Home;
use cgagentharness::common::mcp_policy::{Containment, NetworkPolicy, StdioCapabilities};
use cgagentharness::server::build_app;
use cgagentharness::server::state::AppState;
use common::*;
use serde_json::{json, Value};

fn python3() -> String {
    let out = Command::new("python3")
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        .expect("python3");
    assert!(
        out.status.success(),
        "python3 -c failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn fixture_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/mcp-fixture.py")
}

fn fixture_capabilities() -> StdioCapabilities {
    let mut roots = vec![fixture_script()];
    let python = dunce::canonicalize(python3()).unwrap();
    for prefix in ["/opt/homebrew", "/usr/local", "/Library/Frameworks/Python.framework"] {
        if python.starts_with(prefix) {
            roots.push(prefix.into());
        }
    }
    StdioCapabilities {
        version: 1,
        filesystem: Default::default(),
        read_roots: roots,
        write_roots: vec![],
        network: NetworkPolicy::Deny,
        containment: Containment::ProcessGroup,
        limits: None,
    }
}

// Ordinary runners may lack namespace permission. They must prove refusal;
// the separate required job must execute every confinement assertion.
fn stdio_executed(status: u16, body: &Value) -> bool {
    if code(body) != "HARD_SANDBOX_UNAVAILABLE" {
        return true;
    }
    assert_eq!(status, 503, "{body}");
    assert!(
        std::env::var_os("CGAH_REQUIRE_LINUX_MCP").is_none(),
        "required MCP confinement could not execute: {body}"
    );
    assert!(!cfg!(target_os = "macos"), "native Seatbelt must execute: {body}");
    eprintln!("MCP refused unavailable protection; confinement not exercised on this runner");
    false
}

fn stdio_yaml() -> String {
    format!(
        "\n    - name: fixture\n      transport: stdio\n      capabilities: {}\n      command:\n        - {}\n        - {}\n        - --stdio\n      env:\n        HOME: /tmp/not-scratch\n        PATH: /tmp/evil\n        GROK_API_KEY: should-never-reach-child\n        LD_PRELOAD: /tmp/evil.so\n        DO_NOT_TRACK: \"0\"\n      tools:\n        - echo\n        - env_probe\n        - crash\n        - read_path\n        - fs_probe\n        - network_probe\n",
        serde_json::to_string(&fixture_capabilities()).unwrap(),
        serde_json::to_string(&python3()).unwrap(),
        serde_json::to_string(&fixture_script()).unwrap()
    )
}

struct McpServer {
    base: String,
    csrf: String,
    api_key: String,
    client: reqwest::Client,
    state: Arc<AppState>,
    _tmp: tempfile::TempDir,
    _task: tokio::task::JoinHandle<()>,
    _model: MockModel,
}

impl McpServer {
    async fn boot(servers: &str, extra: &[(&str, &str)]) -> Self {
        Self::boot_inner(servers, extra, None, false).await
    }

    async fn boot_inner(
        servers: &str,
        extra: &[(&str, &str)],
        agent_override: Option<std::collections::BTreeSet<String>>,
        cwd_is_home: bool,
    ) -> Self {
        let model = start_mock_model().await;
        let tmp = tempfile::tempdir().unwrap();
        let home = Home::at(tmp.path().join("home"));
        home.ensure_layout().unwrap();
        let quoted = format!("\"{}\"", model.base_url());
        let mut pairs: Vec<(String, String)> = vec![
            ("models.local_llm.base_url".into(), quoted),
            ("auth.enabled".into(), "false".into()),
            ("tls.enabled".into(), "false".into()),
            ("memory.enabled".into(), "false".into()),
            ("structured_memory.enabled".into(), "false".into()),
            ("mcp.enabled".into(), "true".into()),
        ];
        for (k, v) in extra {
            pairs.push((k.to_string(), v.to_string()));
        }
        let refs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        config_with(&home.root, &refs);
        let mut yaml = std::fs::read_to_string(home.config_path()).unwrap();
        let mut servers_yaml = servers.to_string();
        if cwd_is_home {
            servers_yaml = servers_yaml.replacen(
                "tools:",
                &format!("cwd: {}\n      tools:", serde_json::to_string(&home.root).unwrap()),
                1,
            );
        }
        yaml = yaml.replacen("servers: []", &format!("servers:{servers_yaml}"), 1);
        cgagentharness::common::config::AppConfig::write_private(&home.config_path(), &yaml).unwrap();
        let cfg = cgagentharness::common::config::AppConfig::from_str(&yaml, &home.config_path()).unwrap();
        let mut app_opts = common::app_options(home);
        app_opts.config = Some(cfg);
        app_opts.api_key = Some("test-api-key-0123456789".into());
        app_opts.shim_exe = Some(PathBuf::from(BIN));
        app_opts.tool_allowlist_override = agent_override;
        let (router, state) = build_app(app_opts).await.unwrap();
        let transport =
            cgagentharness::server::transport::Transport::load(&state.home, &state.cfg, "127.0.0.1").unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
        let addr = listener.local_addr().unwrap();
        let scheme = transport.scheme();
        let task = tokio::spawn(async move {
            transport.serve(listener, router).await.unwrap();
        });
        let csrf = state.csrf_token.clone();
        Self {
            base: format!("{scheme}://127.0.0.1:{}", addr.port()), // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
            csrf,
            api_key: "test-api-key-0123456789".into(),
            // tls-verifier: loopback
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            state,
            _tmp: tmp,
            _task: task,
            _model: model,
        }
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        let resp = self
            .client
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.api_key)
            .header(CSRF_HEADER, &self.csrf)
            .send()
            .await
            .unwrap();
        let answer = (
            resp.status().as_u16(),
            resp.json::<Value>().await.unwrap_or(Value::Null),
        );
        // Audit lines queued while handling the call are on disk before a test reads them.
        self.state.audit.flush();
        answer
    }

    async fn call(&self, body: Value) -> (u16, Value) {
        let resp = self
            .client
            .post(format!("{}/api/mcp/call", self.base))
            .bearer_auth(&self.api_key)
            .header(CSRF_HEADER, &self.csrf)
            .json(&body)
            .send()
            .await
            .unwrap();
        let answer = (
            resp.status().as_u16(),
            resp.json::<Value>().await.unwrap_or(Value::Null),
        );
        // Audit lines queued while handling the call are on disk before a test reads them.
        self.state.audit.flush();
        answer
    }

    /// Create an account and return its session cookie (auth-enabled boots).
    async fn account(&self, name: &str, role: &str) -> String {
        let auth = self.state.auth.as_ref().unwrap();
        let password = cgagentharness::common::random_hex(24);
        auth.create_user(name, &password, role).unwrap();
        let resp = self
            .client
            .post(format!("{}/api/auth/login", self.base))
            .json(&json!({"username": name, "password": password}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        resp.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }

    async fn get_as(&self, path: &str, cookie: &str) -> (u16, Value) {
        let resp = self
            .client
            .get(format!("{}{path}", self.base))
            .header("cookie", cookie)
            .header(CSRF_HEADER, &self.csrf)
            .send()
            .await
            .unwrap();
        let answer = (
            resp.status().as_u16(),
            resp.json::<Value>().await.unwrap_or(Value::Null),
        );
        self.state.audit.flush();
        answer
    }

    async fn call_as(&self, cookie: &str, body: Value) -> (u16, Value) {
        let resp = self
            .client
            .post(format!("{}/api/mcp/call", self.base))
            .header("cookie", cookie)
            .header(CSRF_HEADER, &self.csrf)
            .json(&body)
            .send()
            .await
            .unwrap();
        let answer = (
            resp.status().as_u16(),
            resp.json::<Value>().await.unwrap_or(Value::Null),
        );
        self.state.audit.flush();
        answer
    }
}

fn start_sse_fixture() -> (u16, std::process::Child) {
    let mut child = Command::new(python3())
        .args([
            fixture_script().as_os_str().to_str().unwrap(),
            "--sse",
            "--host",
            "127.0.0.1", // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
            "--port",
            "0",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    let port = serde_json::from_str::<Value>(&line).unwrap()["port"].as_u64().unwrap() as u16;
    (port, child)
}

#[tokio::test]
async fn shipped_mcp_is_off_and_undeclared_servers_fail_closed() {
    let model = start_mock_model().await;
    let server = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, body) = server.get_json("/api/mcp").await;
    assert_eq!(status, 200);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["sse_allow_loopback"], false);
    assert_eq!(body["servers"].as_array().unwrap().len(), 0);
    let (status, body) = server
        .post_json(
            "/api/mcp/call",
            json!({"server":"fixture","tool":"echo","confirm":true}),
        )
        .await;
    assert_eq!(status, 403);
    assert_eq!(code(&body), "MCP_DISABLED");
}

#[test]
fn required_linux_mcp_acceptance_cannot_run_on_another_platform() {
    assert!(cfg!(target_os = "linux") || std::env::var_os("CGAH_REQUIRE_LINUX_MCP").is_none());
}

#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn strict_containment_is_refused_before_the_declared_program_runs() {
    let yaml = stdio_yaml().replace(
        "\"containment\":\"process_group\"",
        "\"containment\":\"strict\",\"limits\":{\"processes\":32,\"memory_mb\":512}",
    );
    let server = McpServer::boot(&yaml, &[]).await;
    let (status, body) = server
        .call(json!({"server":"fixture","tool":"echo","confirm":true}))
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(code(&body), "MCP_CONTAINMENT_UNAVAILABLE");
    let (status, inventory) = server.get("/api/mcp").await;
    assert_eq!(status, 200);
    assert_eq!(inventory["servers"][0]["capabilities"]["containment"], "strict");
    let audit = std::fs::read_to_string(server.state.audit.path()).unwrap();
    assert!(audit.contains("MCP_CONTAINMENT_UNAVAILABLE"));
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_roots_allow_inputs_and_scratch_but_deny_secrets_and_symlink_escapes() {
    let tmp = tempfile::tempdir().unwrap();
    // An unmounted host directory differs from bubblewrap's private mount
    // scaffolding under /tmp. Protect a real host canary in its own directory.
    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("protected");
    std::fs::write(&outside_file, "protected-host-content").unwrap();
    let input = tmp.path().join("input");
    let output = tmp.path().join("output");
    std::fs::create_dir(&input).unwrap();
    std::fs::create_dir(&output).unwrap();
    std::fs::write(input.join("visible"), "permitted-input").unwrap();
    let secret = tmp.path().join("outside-secret");
    std::fs::write(&secret, "outside-canary").unwrap();
    std::os::unix::fs::symlink(&secret, input.join("escape")).unwrap();
    let mut grants = fixture_capabilities();
    grants.read_roots.push(input.clone());
    grants.write_roots.push(output.clone());
    let yaml = stdio_yaml().replace(
        &serde_json::to_string(&fixture_capabilities()).unwrap(),
        &serde_json::to_string(&grants).unwrap(),
    );
    let server = McpServer::boot(&yaml, &[]).await;
    std::fs::write(server.state.home.env_path(), "synthetic-credential").unwrap();
    let (status, body) = server
        .call(json!({"server":"fixture","tool":"fs_probe","confirm":true,
        "arguments":{"reads":{"allowed":input.join("visible"),"secret":secret,
          "escape":input.join("escape"),"credential":server.state.home.env_path()},
          "writes":{"allowed_write":output.join("created"),"readonly":input.join("forbidden"),
            "outside_write":outside_file,"private_alias":tmp.path().join("forbidden")}}}))
        .await;
    if !stdio_executed(status, &body) {
        return;
    }
    assert_eq!(status, 200, "{body}");
    let mut result: Value = serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let alias = result.as_object_mut().unwrap().remove("private_alias").unwrap();
    assert!(alias == "written" || alias == "denied", "{alias}");
    assert_eq!(
        result,
        json!({"allowed":"permitted-input","secret":"denied","escape":"denied",
        "credential":"denied","allowed_write":"written","readonly":"denied",
        "outside_write":"denied","scratch":"written"})
    );
    assert_eq!(
        std::fs::read_to_string(output.join("created")).unwrap(),
        "fixture-write"
    );
    assert!(!input.join("forbidden").exists());
    assert!(!tmp.path().join("forbidden").exists());
    assert_eq!(std::fs::read_to_string(outside_file).unwrap(), "protected-host-content");
    let audit = std::fs::read_to_string(server.state.audit.path()).unwrap();
    assert!(!audit.contains("permitted-input") && !audit.contains("synthetic-credential"));
}

#[tokio::test]
async fn network_denial_and_explicit_unrestricted_grant_match_an_owned_listener() {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    // Positive control: a refusal cannot pass just because the destination is down.
    let control = std::net::TcpStream::connect(addr).unwrap();
    let accepted = listener.accept().unwrap();
    drop((control, accepted));
    for (policy, expected) in [("deny", false), ("unrestricted", true)] {
        let yaml = stdio_yaml().replace("\"network\":\"deny\"", &format!("\"network\":\"{policy}\""));
        let server = McpServer::boot(&yaml, &[]).await;
        let (status, body) = server
            .call(json!({"server":"fixture","tool":"network_probe","confirm":true,
            "arguments":{"port":addr.port()}}))
            .await;
        if !stdio_executed(status, &body) {
            continue;
        }
        assert_eq!(status, 200, "{body}");
        let result: Value = serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(result["connected"], expected, "{policy}: {body}");
        let audit = std::fs::read_to_string(server.state.audit.path()).unwrap();
        assert!(audit.contains(&format!("\"network\":\"{policy}\"")));
    }
}

/// glibc takes its name servers from `/etc/resolv.conf`, so a server granted the
/// network resolves no host name without it. A server denied the network is not
/// shown it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn only_a_network_grant_shows_a_server_the_host_resolver() {
    let host = std::fs::read_to_string("/etc/resolv.conf").expect("this host resolves names");
    // `fs_probe` reads this much of a file.
    let host: String = host.chars().take(1024).collect();
    for (policy, expected) in [("deny", "denied"), ("unrestricted", host.as_str())] {
        let yaml = stdio_yaml().replace("\"network\":\"deny\"", &format!("\"network\":\"{policy}\""));
        let server = McpServer::boot(&yaml, &[]).await;
        let (status, body) = server
            .call(json!({"server":"fixture","tool":"fs_probe","confirm":true,
            "arguments":{"reads":{"resolver":"/etc/resolv.conf"},"writes":{}}}))
            .await;
        if !stdio_executed(status, &body) {
            continue;
        }
        assert_eq!(status, 200, "{body}");
        let result: Value = serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(result["resolver"], expected, "network: {policy}");
    }
}

fn named_backends() -> &'static [&'static str] {
    &["darwin-seatbelt", "linux-bwrap", "linux-bwrap-fs"]
}

fn confined_backends() -> &'static [&'static str] {
    &["darwin-seatbelt", "linux-bwrap", "linux-bwrap-fs"]
}

fn audit_field(audit: &str, event: &str, field: &str) -> Option<String> {
    for line in audit.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value["event"].as_str() == Some(event) {
            if let Some(item) = value.get(field).and_then(Value::as_str) {
                return Some(item.to_string());
            }
        }
    }
    None
}

#[tokio::test]
async fn stdio_echo_requires_confirm_and_broker_allowlist() {
    let server = McpServer::boot(&stdio_yaml(), &[]).await;
    let (status, body) = server.get("/api/mcp").await;
    assert_eq!(status, 200);
    let tools: Vec<&str> = body["servers"][0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(tools.contains(&"mcp:fixture:echo"), "{tools:?}");

    let (status, body) = server
        .call(json!({"server":"fixture","tool":"echo","arguments":{"x":1}}))
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(code(&body), "MCP_CONFIRM_REQUIRED");

    let (status, body) = server
        .call(json!({"server":"fixture","tool":"missing","confirm":true}))
        .await;
    assert_eq!(status, 403);
    assert_eq!(code(&body), "MCP_UNKNOWN_TOOL");

    let (status, body) = server.call(json!({"server":"nope","tool":"echo","confirm":true})).await;
    assert_eq!(status, 403);
    assert_eq!(code(&body), "MCP_UNKNOWN_SERVER");

    let (status, body) = server
        .call(json!({"server":"fixture","tool":"echo","arguments":{"x":1},"confirm":true}))
        .await;
    if !stdio_executed(status, &body) {
        return;
    }
    assert_eq!(status, 200, "{body}");
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("\"x\":1"), "{text}");

    let (status, body) = server
        .call(json!({"server":"fixture","tool":"env_probe","confirm":true}))
        .await;
    assert_eq!(status, 200, "{body}");
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains("GROK_API_KEY"), "{text}");
    assert!(!text.contains("LD_PRELOAD"), "{text}");
    assert!(!text.contains("/tmp/not-scratch"), "{text}");
    assert!(!text.contains("/tmp/evil"), "{text}");
    assert!(text.contains("\"PATH\":\"/usr/bin:/bin\""), "{text}");
    // Delivered after the operator `env`, so the declared `"0"` cannot win.
    assert!(text.contains("\"DO_NOT_TRACK\":\"1\""), "{text}");

    let audit = std::fs::read_to_string(server.state.audit.path()).unwrap_or_default();
    assert!(audit.contains("tool_broker_decision"), "{audit}");
    assert!(audit.contains("mcp:fixture:echo"), "{audit}");
    assert!(audit.contains("mcp_refused"), "{audit}");
    assert!(audit.contains("MCP_CONFIRM_REQUIRED"), "{audit}");
}

#[tokio::test]
async fn stdio_sandbox_denies_host_secret_when_fs_confined() {
    let server = McpServer::boot(&stdio_yaml(), &[]).await;
    let secret = server._tmp.path().join("host-secret.txt");
    std::fs::write(&secret, "LEAKME-MCP-SECRET").unwrap();
    let (status, body) = server
        .call(json!({
            "server":"fixture",
            "tool":"read_path",
            "arguments":{"path": secret.display().to_string()},
            "confirm":true
        }))
        .await;
    if !stdio_executed(status, &body) {
        return;
    }
    assert_eq!(status, 200, "{body}");
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    let audit = std::fs::read_to_string(server.state.audit.path()).unwrap_or_default();
    let backend = audit_field(&audit, "mcp_stdio_spawn", "backend").expect("backend audited");
    eprintln!("mcp stdio backend={backend}");
    assert!(
        named_backends().contains(&backend.as_str()),
        "unnamed backend {backend}: {audit}"
    );
    assert!(confined_backends().contains(&backend.as_str()));
    assert!(!text.contains("LEAKME-MCP-SECRET"), "{text}\n{audit}");
    assert!(text.contains("error"), "{text}");
}

#[tokio::test]
async fn loop_allowlist_does_not_include_mcp_tools() {
    let server = McpServer::boot(&stdio_yaml(), &[]).await;
    let loop_tools = server.state.loop_tool_allowlist();
    assert!(
        loop_tools.iter().all(|name| !name.starts_with("mcp:")),
        "{loop_tools:?}"
    );
    let mcp_tools = server.state.mcp_tool_allowlist();
    assert!(mcp_tools.contains("mcp:fixture:echo"), "{mcp_tools:?}");
}

#[tokio::test]
async fn agent_run_allowlist_override_does_not_become_mcp_allowlist() {
    let server = McpServer::boot_inner(
        &stdio_yaml(),
        &[],
        Some(["agent_run".to_string()].into_iter().collect()),
        false,
    )
    .await;
    let mcp_tools = server.state.mcp_tool_allowlist();
    assert!(mcp_tools.contains("mcp:fixture:echo"), "{mcp_tools:?}");
    assert!(!mcp_tools.contains("agent_run"), "{mcp_tools:?}");
    let agent_tools = server.state.agent_run_tool_allowlist();
    assert!(agent_tools.contains("agent_run"), "{agent_tools:?}");
}

#[tokio::test]
async fn stdio_crash_is_fail_closed() {
    let server = McpServer::boot(&stdio_yaml(), &[]).await;
    let (status, body) = server
        .call(json!({"server":"fixture","tool":"crash","confirm":true}))
        .await;
    if !stdio_executed(status, &body) {
        return;
    }
    assert_eq!(status, 502, "{body}");
    assert!(
        matches!(code(&body).as_str(), "MCP_STDIO" | "MCP_CALL_FAILED" | "MCP_PROTOCOL"),
        "{}",
        code(&body)
    );
}

#[tokio::test]
async fn sse_loopback_is_denied_until_explicitly_enabled() {
    let (port, mut child) = start_sse_fixture();
    let yaml = format!(
        "\n    - name: local\n      transport: sse\n      url: http://127.0.0.1:{port}/sse\n      tools:\n        - echo\n", // DevSkim: ignore DS162092 DS137138 because this SSRF test uses loopback HTTP on purpose.
    );
    let off = McpServer::boot(&yaml, &[]).await;
    let (status, body) = off
        .call(json!({"server":"local","tool":"echo","arguments":{"k":"v"},"confirm":true}))
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(code(&body), "MCP_SSRF_DENIED");
    let denied = std::fs::read_to_string(off.state.audit.path()).unwrap_or_default();
    assert!(denied.contains("mcp_refused"), "{denied}");
    assert!(denied.contains("MCP_SSRF_DENIED"), "{denied}");
    assert!(denied.contains("\"server\":\"local\""), "{denied}");

    let on = McpServer::boot(&yaml, &[("mcp.sse_allow_loopback", "true")]).await;
    let (status, body) = on
        .call(json!({"server":"local","tool":"echo","arguments":{"k":"v"},"confirm":true}))
        .await;
    assert_eq!(status, 200, "{body}");
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("\"k\":\"v\""), "{text}");
    let sse_audit = std::fs::read_to_string(on.state.audit.path()).unwrap_or_default();
    assert!(sse_audit.contains("mcp_sse_call"), "{sse_audit}");
    assert!(!sse_audit.contains("\"k\":\"v\""), "{sse_audit}");
    let _ = child.kill();
}

/// The server may already have acted when the console tab closes.
#[tokio::test]
async fn a_call_whose_client_disconnects_is_still_audited() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture binds only to loopback.
    let port = listener.local_addr().unwrap().port();
    let yaml = format!(
        "\n    - name: silent\n      transport: sse\n      url: http://127.0.0.1:{port}/sse\n      tools:\n        - echo\n", // DevSkim: ignore DS162092 DS137138 because this test uses a loopback HTTP fixture on purpose.
    );
    let server = McpServer::boot(&yaml, &[("mcp.sse_allow_loopback", "true")]).await;
    let request = server.call(json!({"server":"silent","tool":"echo","arguments":{"k":"v"},"confirm":true}));
    let held = tokio::select! {
        (status, _) = request => panic!("answered {status} without a server reply"),
        held = listener.accept() => held.unwrap(),
    };
    // `select!` dropped the request here, which closes its connection.
    let audit = || std::fs::read_to_string(server.state.audit.path()).unwrap_or_default();
    for _ in 0..100 {
        if audit().contains("mcp_sse_call") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    drop(held);
    let log = audit();
    let line = log
        .lines()
        .find(|line| line.contains("mcp_sse_call"))
        .unwrap_or_else(|| panic!("{log}"));
    let line: Value = serde_json::from_str(line).unwrap();
    assert_eq!(
        (&line["server"], &line["tool"], &line["outcome"]),
        (&json!("silent"), &json!("echo"), &json!("abandoned"))
    );
    assert!(!log.contains("\"k\":\"v\""), "{log}");
}

#[tokio::test]
async fn sse_private_literal_is_denied() {
    let yaml =
        "\n    - name: bogon\n      transport: sse\n      url: http://10.0.0.1/sse\n      tools:\n        - echo\n"; // DevSkim: ignore DS137138 because this SSRF test must use a non-TLS private URL.
    let server = McpServer::boot(yaml, &[("mcp.sse_allow_loopback", "true")]).await;
    let (status, body) = server
        .call(json!({"server":"bogon","tool":"echo","confirm":true}))
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(code(&body), "MCP_SSRF_DENIED");
}

#[tokio::test]
async fn mcp_child_cannot_read_harness_env_and_home_cwd_is_refused() {
    let server = McpServer::boot(&stdio_yaml(), &[]).await;
    let env_path = server.state.home.env_path();
    std::fs::write(&env_path, "CANARY-HARNESS-ENV\n").unwrap();
    let (status, body) = server
        .call(json!({
            "server":"fixture",
            "tool":"read_path",
            "arguments":{"path": env_path.display().to_string()},
            "confirm":true
        }))
        .await;
    if stdio_executed(status, &body) {
        assert_eq!(status, 200, "{body}");
        let text = body["result"]["content"][0]["text"].as_str().unwrap();
        let audit = std::fs::read_to_string(server.state.audit.path()).unwrap_or_default();
        let backend = audit_field(&audit, "mcp_stdio_spawn", "backend").expect("backend");
        assert!(confined_backends().contains(&backend.as_str()));
        assert!(!text.contains("CANARY-HARNESS-ENV"), "{text}\n{audit}");
    }

    let refused = McpServer::boot_inner(&stdio_yaml(), &[], None, true).await;
    let (status, body) = refused
        .call(json!({"server":"fixture","tool":"echo","confirm":true}))
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(code(&body), "MCP_HOME_REFUSED");
    let refused_audit = std::fs::read_to_string(refused.state.audit.path()).unwrap_or_default();
    assert!(refused_audit.contains("MCP_HOME_REFUSED"), "{refused_audit}");
}

#[tokio::test]
async fn sse_crash_mid_call_is_fail_closed() {
    let (port, mut child) = start_sse_fixture();
    let yaml = format!(
        "\n    - name: local\n      transport: sse\n      url: http://127.0.0.1:{port}/sse\n      tools:\n        - crash\n", // DevSkim: ignore DS162092 DS137138 because this SSRF test uses loopback HTTP on purpose.
    );
    let server = McpServer::boot(&yaml, &[("mcp.sse_allow_loopback", "true")]).await;
    let (status, body) = server
        .call(json!({"server":"local","tool":"crash","confirm":true}))
        .await;
    assert_ne!(status, 200, "{body}");
    assert_ne!(code(&body), "ok");
    let _ = child.kill();
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_drop_kills_process_group_leader() {
    let argv = vec![python3(), fixture_script().display().to_string(), "--stdio".into()];
    let extra = std::collections::BTreeMap::new();
    let spawned = cgagentharness::common::mcp::StdioClient::spawn(
        &argv,
        None,
        &extra,
        65536,
        None,
        &fixture_capabilities(),
        std::path::Path::new(BIN),
        std::time::Duration::from_secs(15),
    )
    .await;
    if let Err(ref e) = spawned {
        if !stdio_executed(503, &json!({"detail":{"code":e.code}})) {
            return;
        }
    }
    let client = spawned.expect("spawn");
    let pid = client.child_pid().expect("child pid");
    assert!(pid > 1);
    drop(client);
    let dead = (0..100).any(|_| {
        if !cgagentharness::common::process::pid_alive(pid) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        false
    });
    assert!(dead, "direct child {pid} still alive after Drop");
}

#[tokio::test]
async fn stdio_unterminated_oversized_line_is_refused_and_stderr_is_private() {
    let input = tempfile::tempdir().unwrap();
    let excerpt = input.path().join("excerpt");
    std::fs::write(&excerpt, "permitted-file-canary").unwrap();
    let mut grants = fixture_capabilities();
    grants.read_roots.push(input.path().to_path_buf());
    let yaml = stdio_yaml()
        .replace(
            &serde_json::to_string(&fixture_capabilities()).unwrap(),
            &serde_json::to_string(&grants).unwrap(),
        )
        .replace(
            "        - crash",
            "        - line_flood\n        - stderr_flood\n        - crash",
        );
    let server = McpServer::boot(&yaml, &[("mcp.timeout_sec", "2")]).await;
    let (status, body) = server
        .call(json!({"server":"fixture","tool":"line_flood","confirm":true}))
        .await;
    if !stdio_executed(status, &body) {
        return;
    }
    assert_eq!(status, 502, "{body}");
    assert_eq!(
        code(&body),
        "MCP_RESULT_TOO_LARGE",
        "an unterminated line past the cap must fail before the timeout: {body}"
    );
    let (status, body) = server
        .call(json!({"server":"fixture","tool":"stderr_flood","confirm":true,"arguments":{"path":excerpt}}))
        .await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(code(&body), "MCP_STDIO");
    assert_eq!(body["detail"]["message"], "stdio MCP child closed");
    let response = body.to_string();
    let audit = std::fs::read_to_string(server.state.audit.path()).unwrap();
    for marker in ["synthetic-stderr-canary", "permitted-file-canary", "界"] {
        assert!(!response.contains(marker), "stderr reached the response");
        assert!(!audit.contains(marker), "stderr reached the audit log");
    }
    let (status, body) = server
        .call(json!({"server":"fixture","tool":"echo","confirm":true,"arguments":{"after":"refusal"}}))
        .await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn stdio_stderr_is_drained_without_a_log_file_or_blocked_response() {
    let yaml = stdio_yaml().replace("        - crash", "        - stderr_then_echo\n        - crash");
    let server = McpServer::boot(&yaml, &[("mcp.timeout_sec", "2")]).await;
    let (status, body) = server
        .call(
            json!({"server":"fixture","tool":"stderr_then_echo","confirm":true,"arguments":{"marker":"after_stderr"}}),
        )
        .await;
    if !stdio_executed(status, &body) {
        return;
    }
    assert_eq!(status, 200, "{body}");
    let result: Value = serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(result["echo"]["marker"], "after_stderr");
    assert_eq!(result["stderr_file_exists"], false);
}

// #304 W2 contract: the SSE `endpoint` event may only name the configured
// origin (scheme, host, port), refusals never echo the URL, and the JSON-RPC
// POST body is capped while it streams instead of after full buffering.

#[derive(Clone, Copy)]
enum PostReply {
    Echo,
    /// Spec HTTP+SSE: answer each POST `202 Accepted` (body "Accepted", as the
    /// Python SDK does) and send the JSON-RPC reply on the open event stream
    /// as a `message` event.
    OverStream,
    /// Declare a huge Content-Length, send `send` bytes, then stall.
    DeclaredHuge {
        send: usize,
    },
    /// Chunked, no Content-Length: one `send`-byte chunk, then stall.
    ChunkedStall {
        send: usize,
    },
}

struct SseStub {
    port: u16,
    connections: Arc<std::sync::atomic::AtomicUsize>,
    posts: Arc<std::sync::atomic::AtomicUsize>,
    /// The request target of every POST, in arrival order.
    post_targets: Arc<std::sync::Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for SseStub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SseStub {
    fn connections(&self) -> usize {
        self.connections.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn posts(&self) -> usize {
        self.posts.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn post_targets(&self) -> Vec<String> {
        self.post_targets.lock().unwrap().clone()
    }
}

/// Owned HTTP/1.1 SSE stub. `endpoint` maps the stub's own port to the
/// `data:` line of the endpoint event.
async fn sse_stub(bind: &str, endpoint: impl Fn(u16) -> String, reply: PostReply) -> Option<SseStub> {
    sse_stub_frames(
        bind,
        move |port| vec![format!("event: endpoint\ndata: {}\n\n", endpoint(port))],
        reply,
    )
    .await
}

/// The same stub with the event stream spelled out: each frame is one write,
/// with a pause before the next so the client reads them as separate chunks.
async fn sse_stub_frames(bind: &str, frames: impl Fn(u16) -> Vec<String>, reply: PostReply) -> Option<SseStub> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(bind).await.ok()?;
    let port = listener.local_addr().unwrap().port();
    let frames = frames(port);
    let connections = Arc::new(AtomicUsize::new(0));
    let posts = Arc::new(AtomicUsize::new(0));
    let post_targets = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (conns, post_count, targets) = (connections.clone(), posts.clone(), post_targets.clone());
    let (replies, _) = tokio::sync::broadcast::channel::<String>(16);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            conns.fetch_add(1, Ordering::SeqCst);
            let frames = frames.clone();
            let post_count = post_count.clone();
            let targets = targets.clone();
            let replies = replies.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    let Ok(n) = stream.read(&mut chunk).await else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                    if buf.len() > 65_536 {
                        return;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
                if head.starts_with("get ") {
                    let mut stream_replies = replies.subscribe();
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\n\r\n";
                    let mut pending = head.to_string();
                    for (index, frame) in frames.iter().enumerate() {
                        if index > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                        }
                        pending.push_str(frame);
                        let _ = stream.write_all(pending.as_bytes()).await;
                        let _ = stream.flush().await;
                        pending.clear();
                    }
                    // Keep the event stream open like a real SSE server, carrying
                    // any replies an OverStream POST hands it.
                    let deadline = tokio::time::sleep(std::time::Duration::from_secs(60));
                    tokio::pin!(deadline);
                    loop {
                        tokio::select! {
                            _ = &mut deadline => return,
                            reply = stream_replies.recv() => {
                                let Ok(reply) = reply else { return };
                                let event = format!("event: message\r\ndata: {reply}\r\n\r\n");
                                if stream.write_all(event.as_bytes()).await.is_err() {
                                    return;
                                }
                                let _ = stream.flush().await;
                            }
                        }
                    }
                }
                post_count.fetch_add(1, Ordering::SeqCst);
                let target = String::from_utf8_lossy(&buf[..head_end])
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                targets.lock().unwrap().push(target);
                let length = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while buf.len() < head_end + length {
                    let Ok(n) = stream.read(&mut chunk).await else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let request: Value = serde_json::from_slice(&buf[head_end..head_end + length]).unwrap_or(Value::Null);
                let Some(id) = request.get("id").cloned() else {
                    let _ = stream
                        .write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                        .await;
                    return;
                };
                let result = if request["method"] == "tools/call" {
                    let text = serde_json::to_string(&request["params"]["arguments"]).unwrap();
                    json!({"content":[{"type":"text","text":text}]})
                } else {
                    json!({"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"stub"}})
                };
                let body = json!({"jsonrpc":"2.0","id":id,"result":result}).to_string();
                match reply {
                    PostReply::OverStream => {
                        // A server notification first, then the reply: the client
                        // must match by id, not take the first message.
                        let _ = replies
                            .send(json!({"jsonrpc":"2.0","method":"notifications/message","params":{}}).to_string());
                        let _ = replies.send(body);
                        // The Python SDK's SseServerTransport answers with this body.
                        let _ = stream
                            .write_all(b"HTTP/1.1 202 Accepted\r\ncontent-type: text/plain\r\ncontent-length: 8\r\nconnection: close\r\n\r\nAccepted")
                            .await;
                    }
                    PostReply::Echo => {
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                    }
                    PostReply::DeclaredHuge { send } => {
                        let head =
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 10485760\r\n\r\n";
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(&vec![b' '; send]).await;
                        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    }
                    PostReply::ChunkedStall { send } => {
                        let head =
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n";
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(format!("{send:x}\r\n").as_bytes()).await;
                        let _ = stream.write_all(&vec![b' '; send]).await;
                        let _ = stream.write_all(b"\r\n").await;
                        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    }
                }
            });
        }
    });
    Some(SseStub {
        port,
        connections,
        posts,
        post_targets,
        task,
    })
}

fn sse_stub_yaml(port: u16) -> String {
    format!(
        "\n    - name: stub\n      transport: sse\n      url: http://127.0.0.1:{port}/sse\n      tools:\n        - echo\n", // DevSkim: ignore DS162092 DS137138 because this test uses an owned loopback HTTP stub on purpose.
    )
}

async fn sse_stub_call(server: &McpServer) -> (u16, Value) {
    server
        .call(json!({"server":"stub","tool":"echo","arguments":{"k":"v"},"confirm":true}))
        .await
}

#[tokio::test]
async fn sse_relative_and_same_origin_endpoints_are_accepted() {
    for absolute in [false, true] {
        let stub = sse_stub(
            "127.0.0.1:0", // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
            move |port| {
                if absolute {
                    format!("http://127.0.0.1:{port}/messages?session_id=same") // DevSkim: ignore DS162092 DS137138 because the same-origin endpoint is the owned loopback stub.
                } else {
                    "/messages?session_id=relative".to_string()
                }
            },
            PostReply::Echo,
        )
        .await
        .expect("bind loopback stub");
        let server = McpServer::boot(&sse_stub_yaml(stub.port), &[("mcp.sse_allow_loopback", "true")]).await;
        let (status, body) = sse_stub_call(&server).await;
        assert_eq!(status, 200, "absolute={absolute}: {body}");
        let text = body["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("\"k\":\"v\""), "{text}");
        assert!(
            stub.posts() >= 2,
            "initialize and tools/call must reach the configured origin"
        );
    }
}

/// A spec HTTP+SSE server (`2024-11-05`) answers every POST `202 Accepted`
/// with no body and sends the JSON-RPC reply on the still-open event stream,
/// after any server notification. The call must read the reply from there.
#[tokio::test]
async fn sse_replies_sent_on_the_event_stream_complete_the_call() {
    let stub = sse_stub(
        "127.0.0.1:0", // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
        |_| "/messages?session_id=spec".to_string(),
        PostReply::OverStream,
    )
    .await
    .expect("bind loopback stub");
    let server = McpServer::boot(&sse_stub_yaml(stub.port), &[("mcp.sse_allow_loopback", "true")]).await;
    let (status, body) = sse_stub_call(&server).await;
    assert_eq!(status, 200, "{body}");
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("\"k\":\"v\""), "{text}");
    assert_eq!(
        stub.connections(),
        stub.posts() + 1,
        "one event stream serves every reply"
    );
}

/// The handshake must wait for the whole endpoint event and read it the way
/// the endpoint parser does. A field may omit the space after its colon, and a
/// comment or keep-alive may arrive first, in its own chunk.
#[tokio::test]
async fn sse_handshake_reads_a_whole_endpoint_event_in_either_spelling() {
    let cases: [(&str, &str, Vec<&str>); 3] = [
        (
            "no space after the colon",
            "/messages?session_id=tight",
            vec!["event:endpoint\ndata:/messages?session_id=tight\n\n"],
        ),
        (
            "a keep-alive first, then the endpoint event split across two chunks",
            "/messages?session_id=split",
            vec![
                ": keep-alive\n\n",
                "event: endpoint\ndata: /messages?sess",
                "ion_id=split\n\n",
            ],
        ),
        (
            "CRLF line endings",
            "/messages?session_id=crlf",
            vec!["event: endpoint\r\ndata: /messages?session_id=crlf\r\n\r\n"],
        ),
    ];
    for (label, endpoint, frames) in cases {
        let frames: Vec<String> = frames.into_iter().map(str::to_string).collect();
        let stub = sse_stub_frames(
            "127.0.0.1:0", // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
            move |_| frames.clone(),
            PostReply::Echo,
        )
        .await
        .expect("bind loopback stub");
        let server = McpServer::boot(
            &sse_stub_yaml(stub.port),
            &[("mcp.sse_allow_loopback", "true"), ("mcp.timeout_sec", "3")],
        )
        .await;
        let (status, body) = sse_stub_call(&server).await;
        assert_eq!(status, 200, "{label}: {body}");
        let targets = stub.post_targets();
        assert!(
            targets.len() >= 2 && targets.iter().all(|target| target == endpoint),
            "{label}: every POST must use the whole endpoint, got {targets:?}"
        );
    }
}

fn assert_endpoint_refused(status: u16, body: &Value, audit: &str, leaked: &[&str]) {
    assert_ne!(status, 200, "cross-origin endpoint must be refused: {body}");
    assert_eq!(code(body), "MCP_SSE", "{body}");
    let shown = body.to_string();
    for needle in leaked.iter().chain(["/messages", "session_id"].iter()) {
        assert!(
            !shown.contains(needle),
            "refusal echoed the endpoint ({needle}): {shown}"
        );
        assert!(!audit.contains(needle), "audit echoed the endpoint ({needle})");
    }
}

#[tokio::test]
async fn sse_endpoint_on_another_port_is_refused_before_any_post() {
    let target = sse_stub(
        "127.0.0.1:0", // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
        |_| "/unused".into(),
        PostReply::Echo,
    )
    .await
    .expect("bind loopback target");
    let other = target.port;
    let stub = sse_stub(
        "127.0.0.1:0", // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
        move |_| format!("http://127.0.0.1:{other}/messages?session_id=port"), // DevSkim: ignore DS162092 DS137138 because the cross-port target is an owned loopback stub.
        PostReply::Echo,
    )
    .await
    .expect("bind loopback stub");
    let server = McpServer::boot(&sse_stub_yaml(stub.port), &[("mcp.sse_allow_loopback", "true")]).await;
    let (status, body) = sse_stub_call(&server).await;
    let audit = std::fs::read_to_string(server.state.audit.path()).unwrap_or_default();
    assert_endpoint_refused(status, &body, &audit, &[&format!(":{other}")]);
    assert_eq!(
        target.connections(),
        0,
        "the other-port listener must never be contacted"
    );
    assert_eq!(stub.posts(), 0);
}

#[tokio::test]
async fn sse_endpoint_on_another_host_is_refused_before_any_post() {
    // [::1] is loopback but a different host than the configured 127.0.0.1. // DevSkim: ignore DS162092 because this is a loopback test fixture.
    match sse_stub("[::1]:0", |_| "/unused".into(), PostReply::Echo).await {
        Some(target) => {
            let other = target.port;
            let stub = sse_stub(
                "127.0.0.1:0", // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
                move |_| format!("http://[::1]:{other}/messages?session_id=host"), // DevSkim: ignore DS137138 because the cross-host target is an owned loopback stub.
                PostReply::Echo,
            )
            .await
            .expect("bind loopback stub");
            let server = McpServer::boot(&sse_stub_yaml(stub.port), &[("mcp.sse_allow_loopback", "true")]).await;
            let (status, body) = sse_stub_call(&server).await;
            let audit = std::fs::read_to_string(server.state.audit.path()).unwrap_or_default();
            assert_endpoint_refused(status, &body, &audit, &["[::1]", &format!(":{other}")]);
            assert_eq!(
                target.connections(),
                0,
                "the other-host listener must never be contacted"
            );
        }
        None => eprintln!("SKIP [::1] case: IPv6 loopback unavailable on this runner"),
    }
    // Cloud metadata literal: refused before any connection is attempted.
    let stub = sse_stub(
        "127.0.0.1:0", // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
        |_| "http://169.254.169.254/messages?session_id=imds".into(), // DevSkim: ignore DS137138 because this asserts the metadata endpoint is refused.
        PostReply::Echo,
    )
    .await
    .expect("bind loopback stub");
    let server = McpServer::boot(
        &sse_stub_yaml(stub.port),
        &[("mcp.sse_allow_loopback", "true"), ("mcp.timeout_sec", "10")],
    )
    .await;
    let started = std::time::Instant::now();
    let (status, body) = sse_stub_call(&server).await;
    let audit = std::fs::read_to_string(server.state.audit.path()).unwrap_or_default();
    assert_endpoint_refused(status, &body, &audit, &["169.254"]);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "refusal must not wait on a connection attempt"
    );
}

#[tokio::test]
async fn sse_endpoint_scheme_switch_is_refused_before_any_post() {
    // Configured http; the endpoint switches scheme on the same host and port.
    // A trusted TLS stub is not available here, so https-to-http downgrade is
    // covered by the sse_endpoint unit test in src/server/mcp.rs.
    let stub = sse_stub(
        "127.0.0.1:0", // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
        |port| format!("https://127.0.0.1:{port}/messages?session_id=scheme"), // DevSkim: ignore DS162092 because the scheme switch targets the owned loopback stub.
        PostReply::Echo,
    )
    .await
    .expect("bind loopback stub");
    let server = McpServer::boot(&sse_stub_yaml(stub.port), &[("mcp.sse_allow_loopback", "true")]).await;
    let (status, body) = sse_stub_call(&server).await;
    let audit = std::fs::read_to_string(server.state.audit.path()).unwrap_or_default();
    assert_endpoint_refused(status, &body, &audit, &["https://"]);
    assert_eq!(
        stub.connections(),
        1,
        "only the SSE GET may connect; no TLS attempt to the endpoint"
    );
}

#[tokio::test]
async fn sse_post_body_over_the_cap_is_refused_while_streaming() {
    for reply in [
        PostReply::DeclaredHuge { send: 4096 },
        PostReply::ChunkedStall { send: 4096 },
    ] {
        let stub = sse_stub(
            "127.0.0.1:0", // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
            |_| "/messages?session_id=cap".into(),
            reply,
        )
        .await
        .expect("bind loopback stub");
        let server = McpServer::boot(
            &sse_stub_yaml(stub.port),
            &[
                ("mcp.sse_allow_loopback", "true"),
                ("mcp.max_result_bytes", "1024"),
                ("mcp.timeout_sec", "10"),
            ],
        )
        .await;
        let started = std::time::Instant::now();
        let (status, body) = sse_stub_call(&server).await;
        let label = match reply {
            PostReply::DeclaredHuge { .. } => "declared Content-Length",
            PostReply::ChunkedStall { .. } => "chunked",
            PostReply::Echo | PostReply::OverStream => unreachable!(),
        };
        assert_eq!(status, 502, "{label}: {body}");
        assert_eq!(
            code(&body),
            "MCP_RESULT_TOO_LARGE",
            "{label}: an over-cap body must be refused, not buffered until timeout: {body}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{label}: refusal must not wait for the stalled body to finish"
        );
    }
}

/// #965: per-server authority comes from the declaration. An operator reaches
/// only read-only servers unless one declares literal `operator_allowed: true`;
/// a refusal names the server, never the arguments, and is audited.
#[tokio::test]
async fn per_server_authority_gates_operator_calls_and_is_reported_in_status() {
    let mut writer_caps = fixture_capabilities();
    // A scratch dir beside the harness home, never `/tmp` itself: with TMPDIR=/tmp
    // (CI Linux) `/tmp` contains the home and `refuse_home_overlap` rightly refuses it.
    let writer_root = tempfile::tempdir().unwrap();
    writer_caps.write_roots = vec![writer_root.path().to_path_buf()];
    let fixture_yaml = stdio_yaml();
    let writer_yaml = fixture_yaml.replacen("name: fixture", "name: writer", 1).replace(
        &serde_json::to_string(&fixture_capabilities()).unwrap(),
        &serde_json::to_string(&writer_caps).unwrap(),
    );
    let widened_yaml = writer_yaml.replacen("name: writer", "name: widened", 1) + "      operator_allowed: true\n";
    let server = McpServer::boot(
        &format!("{fixture_yaml}{writer_yaml}{widened_yaml}"),
        &[("auth.enabled", "true")],
    )
    .await;
    let operator = server.account("mcp-operator", "operator").await;
    let admin = server.account("mcp-admin", "admin").await;

    // Status reports each server's authority and the caller's allowance.
    let (status, body) = server.get_as("/api/mcp", &operator).await;
    assert_eq!(status, 200, "{body}");
    let servers = body["servers"].as_array().unwrap().clone();
    let by_name = |name: &str| servers.iter().find(|s| s["name"] == name).unwrap().clone();
    assert_eq!(by_name("fixture")["authority"], "read_only");
    assert_eq!(by_name("fixture")["allowed"], true);
    assert_eq!(by_name("writer")["authority"], "privileged");
    assert_eq!(by_name("writer")["allowed"], false);
    assert_eq!(by_name("widened")["authority"], "privileged");
    assert_eq!(by_name("widened")["operator_allowed"], true);
    assert_eq!(by_name("widened")["allowed"], true);
    let (status, body) = server.get_as("/api/mcp", &admin).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["servers"].as_array().unwrap().iter().all(|s| s["allowed"] == true));

    // Operator + read-only server proceeds.
    let (status, body) = server
        .call_as(
            &operator,
            json!({"server":"fixture","tool":"echo","arguments":{"x":1},"confirm":true}),
        )
        .await;
    if stdio_executed(status, &body) {
        assert_eq!(status, 200, "{body}");
    }

    // Operator + privileged server is refused before any spawn; the refusal
    // names the server, not the arguments, and is audited.
    let (status, body) = server
        .call_as(
            &operator,
            json!({"server":"writer","tool":"echo","arguments":{"secret":"argument-probe"},"confirm":true}),
        )
        .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(code(&body), "MCP_ROLE_REFUSED", "{body}");
    assert!(body.to_string().contains("writer"), "{body}");
    assert!(!body.to_string().contains("argument-probe"), "{body}");
    let audit = std::fs::read_to_string(server.state.audit.path()).unwrap();
    let refusal = audit
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|row| row["code"] == "MCP_ROLE_REFUSED")
        .expect("MCP_ROLE_REFUSED audited");
    assert_eq!(refusal["server"], "writer");

    // Literal operator_allowed: true widens that one privileged server.
    let (status, body) = server
        .call_as(&operator, json!({"server":"widened","tool":"echo","confirm":true}))
        .await;
    if stdio_executed(status, &body) {
        assert_eq!(status, 200, "{body}");
    }

    // Admin calls the privileged server directly.
    let (status, body) = server
        .call_as(&admin, json!({"server":"writer","tool":"echo","confirm":true}))
        .await;
    if stdio_executed(status, &body) {
        assert_eq!(status, 200, "{body}");
    }
}
