//! The request guard chain, in order: rate limit -> origin -> key -> CSRF.

mod common;

use common::*;
use reqwest::Method;
use serde_json::{json, Value};

fn guarded_routes() -> Vec<(Method, &'static str, serde_json::Value)> {
    vec![
        (Method::POST, "/api/sessions", json!({})),
        (Method::POST, "/api/sessions/search", json!({"query": "hi"})),
        (Method::GET, "/api/sessions/abcdefabcdef/export", json!(null)),
        (Method::POST, "/api/soul", json!({"enabled": true})),
        (Method::POST, "/api/model", json!({"model": "m"})),
        (Method::GET, "/api/ollama/inventory", json!(null)),
        (Method::GET, "/api/ollama/profile", json!(null)),
        (Method::POST, "/api/ollama/pull", json!({"model": "tinyllama"})),
        (Method::POST, "/api/ollama/pull/cancel", json!({})),
        (Method::POST, "/api/chat", json!({"message": "hi"})),
        (Method::POST, "/api/chat/cancel", json!({})),
        (Method::GET, "/api/memory", json!(null)),
        (Method::POST, "/api/memory/add", json!({"text": "note"})),
        (Method::GET, "/api/structured-memory", json!(null)),
        (Method::GET, "/api/structured-memory/search", json!(null)),
        (
            Method::POST,
            "/api/structured-memory/gates",
            json!({"gate": "retrieval", "enabled": true}),
        ),
        (
            Method::POST,
            "/api/sessions/abcdefabcdef/structured-facts",
            json!({"facts": []}),
        ),
        (
            Method::POST,
            "/api/structured-memory/proposals",
            json!({"action": "add", "content": "suggested fact"}),
        ),
        (Method::GET, "/api/structured-memory/episodes", json!(null)),
        (Method::GET, "/api/structured-memory/export", json!(null)),
        (Method::GET, "/api/structured-memory/consolidation", json!(null)),
        (
            Method::POST,
            "/api/structured-memory/consolidation",
            json!({"episode_ids": ["labeled_not_a_token_id_32ch_xx"]}),
        ),
        (Method::POST, "/api/web/allow", json!({"url": "https://example.com"})),
        (Method::GET, "/api/keys", json!(null)),
        (
            Method::POST,
            "/api/keys",
            json!({"keys": {"GROK_API_KEY": "abcdefghijklmnop"}}),
        ),
        (
            Method::POST,
            "/api/browser/run",
            json!({"task": "read the page", "origins": ["https://example.com"]}),
        ),
        (
            Method::POST,
            "/api/browser/jobs",
            json!({"task": "read the page", "origins": ["https://example.com"]}),
        ),
        (
            Method::GET,
            "/api/browser/jobs/0123456789abcdef0123456789abcdef",
            json!(null),
        ),
        (
            Method::POST,
            "/api/browser/jobs/0123456789abcdef0123456789abcdef/cancel",
            json!(null),
        ),
        (
            Method::POST,
            "/api/browser/jobs/0123456789abcdef0123456789abcdef/approve",
            json!({"request": 1, "sha256": "ab".repeat(32), "confirm": true, "reason": "fixture"}),
        ),
        (
            Method::POST,
            "/api/browser/jobs/0123456789abcdef0123456789abcdef/deny",
            json!({"request": 1}),
        ),
        (
            Method::POST,
            "/api/agent/run",
            json!({"instruction": "x", "branch": "claude/x", "commit_message": "m", "reason": "r"}),
        ),
        (
            Method::POST,
            "/api/agent/jobs",
            json!({"instruction": "x", "branch": "claude/x", "commit_message": "m", "reason": "r"}),
        ),
        (Method::GET, "/api/agent/jobs", json!(null)),
        (
            Method::GET,
            "/api/agent/jobs/00000000000000000000000000000000",
            json!(null),
        ),
        (
            Method::POST,
            "/api/agent/jobs/00000000000000000000000000000000/cancel",
            json!({}),
        ),
        (
            Method::GET,
            "/api/agent/runs/00000000000000000000000000000000",
            json!(null),
        ),
        (
            Method::POST,
            "/api/agent/runs/00000000000000000000000000000000/push",
            json!({}),
        ),
        (Method::GET, "/api/github/status", json!(null)),
        (Method::GET, "/api/sessions/abcdefabcdef", json!(null)),
    ]
}

#[tokio::test]
async fn account_routes_refuse_missing_sessions_regardless_of_key() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("auth.enabled", "true")
            .with("api.rate_limit.max_requests", "200"),
    )
    .await;
    for (method, path, body) in guarded_routes() {
        // No key at all.
        let mut r = s
            .client
            .request(method.clone(), s.url(path))
            .header(CSRF_HEADER, &s.csrf);
        if !body.is_null() {
            r = r.json(&body);
        }
        let resp = r.send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 401, "{method} {path} without key");
        let b: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(code(&b), "AUTH_REQUIRED");
        // Wrong key.
        let mut r = s
            .client
            .request(method.clone(), s.url(path))
            .bearer_auth("wrong")
            .header(CSRF_HEADER, &s.csrf);
        if !body.is_null() {
            r = r.json(&body);
        }
        assert_eq!(
            r.send().await.unwrap().status().as_u16(),
            401,
            "{method} {path} wrong key"
        );
        // Non-ASCII key is a 401, never a 500.
        let mut r = s
            .client
            .request(method.clone(), s.url(path))
            .header("authorization", "Bearer \u{2019}quote")
            .header(CSRF_HEADER, &s.csrf);
        if !body.is_null() {
            r = r.json(&body);
        }
        assert_eq!(
            r.send().await.unwrap().status().as_u16(),
            401,
            "{method} {path} non-ascii key"
        );
    }
}

#[tokio::test]
async fn open_routes_need_nothing_and_leak_no_message_content() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    for path in [
        "/api/status",
        "/api/registry",
        "/api/tools",
        "/api/skills",
        "/api/web",
        "/api/sessions",
        "/api/soul",
        "/api/agent/checks",
        "/api/harness/runs",
    ] {
        let (status, _) = s.open_get(path).await;
        assert_eq!(status, 200, "{path}");
    }
    // Chat once, then the open list must carry counts but no text.
    let (status, body) = s
        .post_json("/api/chat", json!({"message": "super secret question"}))
        .await;
    assert_eq!(status, 200, "{body}");
    let (_, list) = s.open_get("/api/sessions").await;
    let text = list.to_string();
    assert!(text.contains("message_count"));
    assert!(!text.contains("super secret question"));
    assert!(!text.contains("pong"));
}

#[tokio::test]
async fn obsolete_key_requirement_does_not_block_explicit_auth_opt_out() {
    let model = start_mock_model().await;
    let opts = ServerOptions {
        api_key: Some(String::new()),
        ..ServerOptions::default()
    };
    let s = spawn_server(&model.base_url(), opts).await;
    let resp = s
        .client
        .post(s.url("/api/soul"))
        .bearer_auth("anything")
        .header(CSRF_HEADER, &s.csrf)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
}

#[tokio::test]
async fn direct_loopback_admits_only_a_loopback_peer_without_forwarding_headers() {
    let model = start_mock_model().await;
    let opts = ServerOptions::default();
    let s = spawn_server(&model.base_url(), opts).await;
    // Loopback peer, no forwarding header: admitted (CSRF still required).
    let resp = s
        .client
        .post(s.url("/api/soul"))
        .header(CSRF_HEADER, &s.csrf)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    // Any forwarding header: `enforce_direct_loopback` refuses.
    for header in [
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-proto",
        "x-real-ip",
        "forwarded",
    ] {
        let resp = s
            .client
            .post(s.url("/api/soul"))
            .header(CSRF_HEADER, &s.csrf)
            .header(header, "anything")
            .json(&json!({"enabled": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 403, "{header}");
    }
    // Without CSRF the route stays closed.
    let resp = s
        .client
        .post(s.url("/api/soul"))
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 403);
}

#[tokio::test]
async fn cross_site_and_cross_origin_are_rejected_even_with_a_key() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let port = s.addr.port();
    let cases: Vec<(&str, &str, u16, &str)> = vec![
        ("sec-fetch-site", "cross-site", 403, "CROSS_SITE_BLOCKED"),
        ("sec-fetch-site", "same-site", 403, "CROSS_SITE_BLOCKED"),
        ("origin", "http://evil.example", 403, "CROSS_ORIGIN_BLOCKED"),
        ("origin", "http://[evil", 403, "CROSS_ORIGIN_BLOCKED"),
        ("origin", "http://127.0.0.1:notaport", 403, "CROSS_ORIGIN_BLOCKED"),
        ("origin", "http://localhost", 403, "CROSS_ORIGIN_BLOCKED"),
        ("origin", "https://127.0.0.1", 403, "CROSS_ORIGIN_BLOCKED"),
        ("origin", "http://127.0.0.1:9999", 403, "CROSS_ORIGIN_BLOCKED"),
        ("origin", "null", 403, "CROSS_ORIGIN_BLOCKED"),
    ];
    for (header, value, status, expect_code) in cases {
        let resp = s
            .req(Method::POST, "/api/soul")
            .header(header, value)
            .json(&json!({"enabled": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), status, "{header}: {value}");
        let b: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(code(&b), expect_code, "{header}: {value}");
    }
    // The exact same-origin Origin (scheme + host + port) is allowed.
    let resp = s
        .req(Method::POST, "/api/soul")
        .header("origin", format!("http://127.0.0.1:{port}"))
        .header("sec-fetch-site", "same-origin")
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    // Absent headers are allowed (curl is not a CSRF vector).
    let resp = s
        .req(Method::POST, "/api/soul")
        .json(&json!({"enabled": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
}

#[tokio::test]
async fn csrf_remains_required_regardless_of_optional_key() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    // Right key, no CSRF -> 403.
    let resp = s
        .client
        .post(s.url("/api/soul"))
        .bearer_auth(&s.api_key)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 403);
    let b: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(code(&b), "CSRF_TOKEN_INVALID");
    // Right key, wrong CSRF -> 403.
    let resp = s
        .client
        .post(s.url("/api/soul"))
        .bearer_auth(&s.api_key)
        .header(CSRF_HEADER, "nope")
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 403);
    // A stale optional key cannot bypass an invalid CSRF token.
    let resp = s
        .client
        .post(s.url("/api/soul"))
        .bearer_auth("bad")
        .header(CSRF_HEADER, "nope")
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 403);
    // Token differs per instance.
    let s2 = spawn_server(&model.base_url(), ServerOptions::default()).await;
    assert_ne!(s.csrf, s2.csrf);
}

#[tokio::test]
async fn rate_limit_runs_before_auth_and_reports_retry_after() {
    let model = start_mock_model().await;
    let opts = ServerOptions::default().with("api.rate_limit.max_requests", "3");
    let s = spawn_server(&model.base_url(), opts).await;
    for _ in 0..3 {
        assert_eq!(
            s.req(Method::POST, "/api/soul")
                .json(&json!({"enabled": true}))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            200
        );
    }
    // Fourth request with a WRONG key: the limiter answers first (429, not 401).
    let resp = s
        .client
        .post(s.url("/api/soul"))
        .bearer_auth("bad")
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 429);
    let retry: u64 = resp.headers()["retry-after"].to_str().unwrap().parse().unwrap();
    assert!(retry >= 1);
    let b: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(code(&b), "RATE_LIMIT");
    assert_eq!(b["detail"]["details"]["retry_after_sec"], retry);
    // Even the minimal public API status is rate-limited.
    for _ in 0..5 {
        assert_eq!(s.open_get("/api/status").await.0, 429);
    }
}

#[tokio::test]
async fn refused_cross_site_requests_do_not_spend_the_shared_rate_budget() {
    let model = start_mock_model().await;
    let opts = ServerOptions::default().with("api.rate_limit.max_requests", "3");
    let s = spawn_server(&model.base_url(), opts).await;
    // Every browser tab shares the loopback bucket; a hostile page must not drain it.
    for (header, value, expect_code) in [
        ("sec-fetch-site", "cross-site", "CROSS_SITE_BLOCKED"),
        ("origin", "http://evil.example", "CROSS_ORIGIN_BLOCKED"),
    ] {
        for _ in 0..5 {
            let resp = s
                .req(Method::GET, "/api/status")
                .header(header, value)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 403, "{header}: {value}");
            let b: serde_json::Value = resp.json().await.unwrap();
            assert_eq!(code(&b), expect_code, "{header}: {value}");
        }
    }
    for _ in 0..3 {
        assert_eq!(s.open_get("/api/status").await.0, 200);
    }
    assert_eq!(s.open_get("/api/status").await.0, 429);
}

#[tokio::test]
async fn host_header_must_be_loopback() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    for host in ["evil.example", "127.0.0.1.evil.example", "localhost.evil"] {
        let resp = s
            .client
            .get(s.url("/api/status"))
            .header("host", host)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 400, "{host}");
    }
    for host in ["127.0.0.1", "localhost", "127.0.0.1:8790", "[::1]:8790"] {
        let resp = s
            .client
            .get(s.url("/api/status"))
            .header("host", host)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200, "{host}");
    }
}

#[tokio::test]
async fn only_explicit_auth_opt_out_allows_login_free_operations() {
    let model = start_mock_model().await;
    for auth_enabled in ["false", "true"] {
        for configured_key in ["", "optional-existing-key"] {
            let opts = ServerOptions {
                api_key: Some(configured_key.to_string()),
                ..Default::default()
            }
            .with("auth.enabled", auth_enabled)
            .with("api.rate_limit.max_requests", "200")
            // browser.enabled ships true; keep it off so the route check below never starts Chrome.
            .with("browser.enabled", "false");
            let s = spawn_server(&model.base_url(), opts).await;
            assert_eq!(s.open_get("/api/status").await.1["api_key_optional"], true);
            // No Bearer header and no session cookie. Each handler is reached;
            // its own validation, feature gates and explicit intent still apply.
            for (method, path, body) in guarded_routes() {
                let mut r = s
                    .client
                    .request(method.clone(), s.url(path))
                    .header(CSRF_HEADER, &s.csrf);
                if !body.is_null() {
                    r = r.json(&body);
                }
                let resp = r.send().await.unwrap();
                let status = resp.status().as_u16();
                let result: serde_json::Value = resp.json().await.unwrap();
                if auth_enabled == "true" {
                    assert_eq!(status, 401, "{method} {path}: {result}");
                    continue;
                }
                assert!(![401, 403].contains(&status), "{method} {path}: {status} {result}");
                if path == "/api/chat" {
                    assert_eq!(status, 200, "{result}");
                }
                if path == "/api/agent/run" {
                    assert_eq!(status, 409, "write gates must still refuse: {result}");
                }
                if path == "/api/browser/run" || path == "/api/browser/jobs" {
                    assert_eq!(status, 409, "browser.enabled: false refuses: {result}");
                }
                if path.ends_with("/approve") {
                    assert_eq!(status, 409, "browser.enabled: false refuses: {result}");
                } else if path.starts_with("/api/browser/jobs/") {
                    assert_eq!(status, 404, "no job was ever started: {result}");
                }
                if path == "/api/agent/jobs" && method == Method::POST {
                    assert_eq!(status, 202, "{result}");
                    let job_id = result["job_id"].as_str().unwrap();
                    let mut outcome = serde_json::Value::Null;
                    for _ in 0..100 {
                        outcome = s
                            .client
                            .get(s.url(&format!("/api/agent/jobs/{job_id}")))
                            .header(CSRF_HEADER, &s.csrf)
                            .send()
                            .await
                            .unwrap()
                            .json()
                            .await
                            .unwrap();
                        if outcome["status"] != "running" {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                    assert_eq!(outcome["error"]["http_status"], 409, "worker gate: {outcome}");
                }
            }
            // Account and operation authority both require login when enabled.
            let status = s.open_get("/api/auth/users").await.0;
            assert_eq!(status, if auth_enabled == "true" { 401 } else { 503 });
        }
    }
}

#[tokio::test]
async fn obsolete_optional_flag_never_controls_account_permissions() {
    let model = start_mock_model().await;
    // Literal `true` is the shipped value and the one a wired-up key would
    // honor; `false` and the quoted string must not differ from it.
    for value in ["true", "false", "\"true\""] {
        let s = spawn_server(
            &model.base_url(),
            ServerOptions::default()
                .with("security.api_key_optional", value)
                .with("auth.enabled", "true"),
        )
        .await;
        let resp = s
            .client
            .get(s.url("/api/keys"))
            .header(CSRF_HEADER, &s.csrf)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 401, "api_key_optional: {value}");
        assert_eq!(s.open_get("/api/status").await.1["api_key_optional"], true, "{value}");
    }
}

/// Each admin account change re-reads the acting account when it runs. The
/// guard's view (the request extension) can be stale after the body parse, the
/// blocking-pool queue or the password-permit wait that sign-ins share.
#[tokio::test]
async fn account_changes_recheck_the_acting_admin_when_they_run() {
    use axum::body::Body;
    use axum::extract::{Path, State};
    use axum::http::Request;
    use cgagentharness::server::routes::auth;
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default().with("auth.enabled", "true")).await;
    let mgr = s.state.auth.clone().unwrap();
    let password = cgagentharness::common::random_hex(24);
    mgr.create_user("boss", &password, "admin").unwrap();
    mgr.create_user("target", &password, "operator").unwrap();
    // Clear the first-sign-in flag so only the role decides.
    mgr.set_password("boss", &password).unwrap();
    let seen = mgr.get_user("boss").unwrap();
    assert!(seen.role == "admin" && !seen.must_change_password && !seen.disabled);
    let req =
        |method: &str, body: Option<serde_json::Value>, actor: &cgagentharness::common::auth_store::UserSummary| {
            let mut r = Request::builder()
                .method(method)
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
                .unwrap();
            r.extensions_mut().insert(actor.clone());
            r
        };
    let refused = |result: Result<axum::Json<serde_json::Value>, cgagentharness::server::errors::ApiError>| {
        result.err().map(|error| error.code)
    };
    let state = || State(s.state.clone());
    let target = || Path("target".to_string());
    let denied = Some("AUTH_PERMISSION_DENIED".to_string());

    // Control: the same calls with a current admin succeed.
    let role = auth::set_role(state(), target(), req("POST", Some(json!({"role": "auditor"})), &seen)).await;
    assert_eq!(refused(role), None);
    mgr.set_role("target", "operator").unwrap();

    for stale_by in ["demoted", "disabled"] {
        if stale_by == "demoted" {
            mgr.set_role("boss", "operator").unwrap();
        } else {
            mgr.set_role("boss", "admin").unwrap();
            mgr.disable_user("boss").unwrap();
        }
        let role = auth::set_role(state(), target(), req("POST", Some(json!({"role": "auditor"})), &seen)).await;
        assert_eq!(refused(role), denied, "{stale_by}: role");
        let off = auth::set_disabled(state(), target(), req("POST", Some(json!({"disabled": true})), &seen)).await;
        assert_eq!(refused(off), denied, "{stale_by}: disable");
        let gone = auth::delete_user(state(), target(), req("DELETE", None, &seen)).await;
        assert_eq!(refused(gone), denied, "{stale_by}: delete");
        let reset = auth::set_password(
            state(),
            target(),
            req(
                "POST",
                Some(json!({"password": cgagentharness::common::random_hex(24)})),
                &seen,
            ),
        )
        .await;
        assert_eq!(refused(reset), denied, "{stale_by}: password");
        let made = auth::create_user(
            state(),
            req(
                "POST",
                Some(json!({"username": "intruder", "password": password, "role": "admin"})),
                &seen,
            ),
        )
        .await;
        assert_eq!(refused(made), denied, "{stale_by}: create");
        let target_now = mgr.get_user("target").unwrap();
        assert_eq!((target_now.role.as_str(), target_now.disabled), ("operator", false));
        assert!(mgr.get_user("intruder").is_none());
    }
}

/// #1002: with `browser.takeover.enabled: false` an approval is refused by
/// name before any job lookup, so a held request can only end its task.
#[tokio::test]
async fn approving_a_held_browser_request_is_refused_while_takeover_is_off() {
    use axum::extract::{Path, State};
    use cgagentharness::server::routes::browser::{job_approve, BrowserApproveRequest};
    use cgagentharness::server::schemas::ValidJson;
    let model = start_mock_model().await;
    for (takeover, expected) in [
        ("false", "BROWSER_TAKEOVER_DISABLED"),
        ("true", "BROWSER_JOB_NOT_FOUND"),
    ] {
        let s = spawn_server(
            &model.base_url(),
            ServerOptions::default()
                .with("auth.enabled", "true")
                .with("browser.enabled", "true")
                .with("browser.takeover.enabled", takeover),
        )
        .await;
        let mgr = s.state.auth.clone().unwrap();
        mgr.create_user("boss", &cgagentharness::common::random_hex(24), "admin")
            .unwrap();
        let boss = mgr.get_user("boss").unwrap();
        let refused = job_approve(
            State(s.state.clone()),
            Some(axum::Extension(boss)),
            Path("0123456789abcdef0123456789abcdef".to_string()), // DevSkim: ignore DS173237 because this is a 32-hex browser job-id fixture, not a credential.
            axum::http::HeaderMap::new(),
            ValidJson(BrowserApproveRequest {
                request: 1,
                sha256: "ab".repeat(32),
                confirm: true,
                reason: "the order I asked for".into(),
            }),
        )
        .await
        .unwrap_err();
        // With takeover on, the same call reaches the job lookup instead.
        assert_eq!(refused.code, expected, "takeover {takeover}");
    }
}

/// #945: with accounts off the admin check in guards.rs does not run, so the
/// browser route refuses on its own before anything is spawned.
#[tokio::test]
async fn browser_tasks_refuse_without_accounts_even_when_enabled() {
    let model = start_mock_model().await;
    // The test defaults turn accounts off; browser.enabled is set to true explicitly.
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default().with("browser.enabled", "true"),
    )
    .await;
    for (path, expected) in [
        ("/api/browser/run", "BROWSER_AUTH_REQUIRED"),
        ("/api/browser/jobs", "BROWSER_AUTH_REQUIRED"),
    ] {
        let (status, body) = s
            .post_json(
                path,
                json!({"task": "read the page", "origins": ["https://example.com"]}),
            )
            .await;
        assert_eq!(status, 409, "{path}: {body}");
        assert_eq!(body["detail"]["code"], expected, "{path}: {body}");
    }
    assert!(
        model.requests.lock().unwrap().is_empty(),
        "no model call before the refusal"
    );
    // browser.enabled: false still refuses first, with its own code.
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default().with("browser.enabled", "false"),
    )
    .await;
    let (status, body) = s
        .post_json(
            "/api/browser/run",
            json!({"task": "read the page", "origins": ["https://example.com"]}),
        )
        .await;
    assert_eq!(
        (status, &body["detail"]["code"]),
        (409, &json!("BROWSER_DISABLED")),
        "{body}"
    );
}

/// #965: an authenticated request whose route template and method are not in
/// the capability table is denied by default at the gate, whatever the role;
/// with accounts off the same unknown path keeps its 404.
#[tokio::test]
async fn unlisted_routes_deny_authenticated_callers_by_default() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default().with("auth.enabled", "true")).await;
    let mgr = s.state.auth.clone().unwrap();
    let password = cgagentharness::common::random_hex(24);
    mgr.create_user("boss", &password, "admin").unwrap();
    mgr.create_user("worker", &password, "operator").unwrap();
    // Clear the first-sign-in flag so the capability check, not the
    // password-change permit, decides.
    mgr.set_password("boss", &password).unwrap();
    mgr.set_password("worker", &password).unwrap();
    for name in ["boss", "worker"] {
        let login = s
            .client
            .post(s.url("/api/auth/login"))
            .json(&json!({"username": name, "password": password}))
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), 200);
        let cookie = login.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let response = s
            .client
            .get(s.url("/api/definitely-not-a-route"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(
            (status, code(&body).as_str()),
            (403, "AUTH_PERMISSION_DENIED"),
            "{name}: {body}"
        );
    }
    // Accounts off: the gate adds no authority and the unknown path is a 404.
    let open = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, _) = open.open_get("/api/definitely-not-a-route").await;
    assert_eq!(status, 404);
}

/// Sends `POST path` over raw TCP: the headers and the first half of `body`,
/// then runs `between`, then the rest. Returns the status code and the text.
async fn post_in_two_halves(
    s: &TestServer,
    cookie: &str,
    path: &str,
    body: &str,
    between: impl FnOnce(),
) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
         Content-Length: {len}\r\nCookie: {cookie}\r\nX-CyClaw-CSRF: {csrf}\r\nConnection: close\r\n\r\n",
        port = s.addr.port(),
        len = body.len(),
        csrf = s.csrf,
    );
    let (first, rest) = body.split_at(body.len() / 2);
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(first.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    // Let the gate run on the headers before the account changes.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    between();
    stream.write_all(rest.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(20), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap();
    (status, response)
}

/// The gate authorizes on the headers; a body may arrive any time later. An
/// admin disabled or demoted while its body is in flight must not complete
/// the shared-state write it was authorized for.
#[tokio::test]
async fn an_admin_write_whose_account_changes_mid_body_is_refused() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("auth.enabled", "true")
            .with("api.rate_limit.max_requests", "1000"),
    )
    .await;
    let mgr = s.state.auth.clone().unwrap();
    let password = cgagentharness::common::random_hex(24);
    mgr.create_user("boss", &password, "admin").unwrap();
    mgr.set_password("boss", &password).unwrap();
    let login = |s: &TestServer| {
        let request = s
            .client
            .post(s.url("/api/auth/login"))
            .json(&json!({"username": "boss", "password": password}));
        async move {
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), 200);
            response.headers()["set-cookie"]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_string()
        }
    };
    let body = json!({"mode": "denylist", "confirm": true}).to_string();
    let changes = |s: &TestServer| s.audit_log().matches("\"web.policy_mode\"").count();

    // Control: the same slow body with no account change completes.
    let cookie = login(&s).await;
    let (status, text) = post_in_two_halves(&s, &cookie, "/api/web/mode", &body, || {}).await;
    assert_eq!(status, 200, "control: {}", text.lines().next().unwrap_or(""));
    assert_eq!(changes(&s), 1);

    for change in ["disabled", "demoted", "replaced"] {
        let cookie = login(&s).await;
        let (status, text) = post_in_two_halves(&s, &cookie, "/api/web/mode", &body, || match change {
            "disabled" => mgr.disable_user("boss").unwrap(),
            "demoted" => mgr.set_role("boss", "operator").unwrap(),
            "replaced" => {
                mgr.delete_user("boss").unwrap();
                mgr.create_user("boss", &password, "admin").unwrap();
            }
            _ => unreachable!(),
        })
        .await;
        // The raw reply, headers included; its body is the last line.
        let reply: Value = serde_json::from_str(text.lines().last().unwrap_or("")).unwrap_or_default();
        assert_eq!((status, code(&reply).as_str()), (401, "AUTH_REQUIRED"), "{change}");
        assert_eq!(changes(&s), 1, "{change}: the mode change ran");
        mgr.enable_user("boss").ok();
        mgr.set_role("boss", "admin").unwrap();
    }
}

/// A client that leaves before the reply drops the whole request where it waits.
/// It was admitted and may have changed something, so its line in the trail
/// stays, with a null status because no reply was sent.
#[tokio::test]
async fn a_request_whose_client_left_keeps_its_line_in_the_trail() {
    let model = start_mock_model().await;
    model.set_delay_ms(60_000);
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let chat = s.req(Method::POST, "/api/chat").json(&json!({"message": "hi"}));
    let client = tokio::spawn(chat.send());
    eventually("the model call", || model.last_request().is_some()).await;
    let lines = |s: &TestServer| -> Vec<serde_json::Value> {
        s.audit_log()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .filter(|row: &serde_json::Value| row["event"] == "portal.request" && row["route"] == "/api/chat")
            .collect()
    };
    assert!(lines(&s).is_empty(), "the request is still running");

    client.abort();
    eventually("the line of the request that got no reply", || !lines(&s).is_empty()).await;
    let line = &lines(&s)[0];
    assert_eq!((&line["actor"], &line["method"]), (&json!("local"), &json!("POST")));
    assert!(line.get("status").is_some_and(serde_json::Value::is_null), "{line}");
    assert!(
        !cgagentharness::server::diag_reader::is_error_row(line),
        "a closed tab is not a failure: {line}"
    );
}
