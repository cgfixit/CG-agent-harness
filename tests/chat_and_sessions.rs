//! Chat turns against the mock model, cancel, busy gate, loop gating, sessions
//! routes, and the 422 validation envelope.

mod common;

#[tokio::test]
async fn new_session_isolates_history_goal_and_skills_but_keeps_explicit_shared_notes() {
    let model = common::start_mock_model().await;
    let s = common::spawn_server(&model.base_url(), common::ServerOptions::default()).await;
    let (_, first) = s.post_json("/api/sessions", serde_json::json!({})).await;
    let id = first["session_id"].as_str().unwrap();
    s.post_json(
        &format!("/api/sessions/{id}/goal"),
        serde_json::json!({"goal":"OLD_SESSION_GOAL"}),
    )
    .await;
    s.post_json(
        "/api/chat",
        serde_json::json!({"session_id":id,"message":"OLD_SESSION_MESSAGE"}),
    )
    .await;
    s.post_json(
        "/api/memory/add",
        serde_json::json!({"text":"SHARED_NOTE_2_PLUS_2_EQUALS_4"}),
    )
    .await;
    let (_, second) = s.post_json("/api/sessions", serde_json::json!({})).await;
    let fresh = second["session_id"].as_str().unwrap();
    assert_ne!(fresh, id);
    assert_eq!(second["message_count"], 0);
    assert_eq!(second["tokens"]["total"], 0);
    assert!(s
        .state
        .store
        .for_owner("local")
        .get(fresh)
        .unwrap()
        .selected_skills
        .is_empty());
    for enabled in [true, false] {
        s.post_json("/api/memory", serde_json::json!({"enabled":enabled})).await;
        let (_, preview) = s
            .post_json("/api/prompt/preview", serde_json::json!({"session_id":fresh}))
            .await;
        let (status, reply) = s
            .post_json(
                "/api/chat",
                serde_json::json!({"session_id":fresh,"message":"List memories"}),
            )
            .await;
        assert_eq!(status, 200, "{reply}");
        let request = model.last_request().unwrap();
        let prompt = request["messages"][0]["content"].as_str().unwrap();
        assert_eq!(preview["prompt"], prompt);
        assert!(!request.to_string().contains("OLD_SESSION_MESSAGE"));
        assert!(!request.to_string().contains("OLD_SESSION_GOAL"));
        assert_eq!(prompt.contains("SHARED_NOTE_2_PLUS_2_EQUALS_4"), enabled);
        assert!(prompt.contains(&format!("memory={enabled}")));
        assert!(prompt.contains("You have no filesystem, shell, gh, account or policy-editing tools in this chat"));
        for command in [
            "/memory add",
            "/memory forget",
            "/session new",
            "/prompt",
            "/goal stage",
            "/skill use",
            "/style",
            "/web",
        ] {
            assert!(prompt.contains(command), "missing operator guidance for {command}");
        }
        assert!(prompt.contains("not a placeholder"));
    }
    assert_eq!(
        s.get_json("/api/memory").await.1["count"],
        1,
        "disabling inclusion preserves notes"
    );
    assert_eq!(
        s.state.store.for_owner("local").get(id).unwrap().messages.len(),
        2,
        "old sessions are preserved"
    );
}

use common::*;
use reqwest::Method;
use serde_json::json;

#[tokio::test]
async fn chat_turn_records_the_exchange_and_tally() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, body) = s.post_json("/api/chat", json!({"message": "ping"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["reply"], "pong");
    assert_eq!(body["usage"]["prompt_tokens"], 10);
    assert_eq!(body["tally"]["total"], 12);
    let sid = body["session_id"].as_str().unwrap().to_string();
    assert_eq!(sid.len(), 12);
    // Fresh chat has no implicit repository or coding-skill assignment.
    let req = model.last_request().unwrap();
    let system = req["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("general conversation"));
    assert!(!system.contains("Discipline contract:"));
    assert!(!system.contains("Begin the review now"));
    assert!(!system.contains("CyClaw"));
    assert_eq!(
        req["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["web_search", "web_fetch"]
    );
    let (_, status) = s.open_get("/api/status").await;
    assert!(status["repo_root"].is_null());
    assert_eq!(status["chat_mode"], "conversation");
    assert_eq!(status["chat_tools_available"], true);
    assert_eq!(req["messages"][1]["content"], "ping");
    assert_eq!(req["stream"], false);
    assert_eq!(
        req["reasoning_effort"], "none",
        "shipped config sends reasoning_effort for ollama"
    );
    // Second turn on the same session carries history.
    let (status, body2) = s
        .post_json("/api/chat", json!({"message": "again", "session_id": sid}))
        .await;
    assert_eq!(status, 200, "{body2}");
    let req2 = model.last_request().unwrap();
    assert_eq!(req2["messages"].as_array().unwrap().len(), 4);
    assert_eq!(body2["tally"]["exchanges"], 2);
    // Session read is guarded and returns content; status counts tokens.
    let (status, full) = s.get_json(&format!("/api/sessions/{sid}")).await;
    assert_eq!(status, 200);
    assert_eq!(full["messages"].as_array().unwrap().len(), 4);
    let (_, st) = s.open_get("/api/status").await;
    assert_eq!(st["total_tokens"], 24);
    assert_eq!(st["sessions"], 1);
}

#[tokio::test]
async fn model_errors_are_502_without_echoing_the_body() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    model.set_reply(json!({"__status": 401}));
    let (status, body) = s.post_json("/api/chat", json!({"message": "x"})).await;
    assert_eq!(status, 502);
    assert_eq!(code(&body), "HARNESS_LLM_ERROR");
    assert!(message(&body).contains("HTTP 401"));
    assert!(!body.to_string().contains("\"error\":\"x\""));
    model.set_reply(json!({"choices": [{"message": {"content": 5}}]}));
    let (status, body) = s.post_json("/api/chat", json!({"message": "x"})).await;
    assert_eq!(status, 502);
    assert!(message(&body).contains("malformed"));
    // Usage is cosmetic: a malformed usage block degrades to 0, not an error.
    model.set_reply(json!({"choices": [{"finish_reason": "stop", "message": {"content": "ok"}}], "usage": "nope"}));
    let (status, body) = s.post_json("/api/chat", json!({"message": "x"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["usage"]["prompt_tokens"], 0);
    // Gate was released after every failure.
    assert!(!s.state.generation_gate.is_held());
}

#[tokio::test]
async fn minimum_compaction_threshold_still_allows_an_ordinary_turn() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default().with("chat.compact_prompt_tokens", "4096"),
    )
    .await;

    let (status, body) = s.post_json("/api/chat", json!({"message":"hello"})).await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(model.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn maximum_reply_budget_still_allows_an_ordinary_turn() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("models.local_llm.max_tokens", "25904")
            .with("chat.compact_prompt_tokens", "4096"),
    )
    .await;
    // Web chat has its own independently configurable total-token budget.
    s.post_json("/api/web", json!({"enabled":false})).await;

    let (status, body) = s.post_json("/api/chat", json!({"message":"hello"})).await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(model.last_request().unwrap()["max_tokens"], 25904);
}

#[tokio::test]
async fn reply_budget_that_consumes_prompt_headroom_fails_at_startup() {
    for path in ["models.local_llm.max_tokens", "api.harness_loop_rate_limit.max_tokens"] {
        let tmp = tempfile::tempdir().unwrap();
        let home = cgagentharness::common::home::Home::at(tmp.path().join("home"));
        home.ensure_layout().unwrap();
        let cfg = config_with(&home.root, &[(path, "25905")]);
        let mut options = common::app_options(home);
        options.config = Some(cfg);

        let err = cgagentharness::server::build_app(options)
            .await
            .err()
            .expect("oversized reply budget must fail startup");

        assert!(err.message.contains(&format!("{path} must be from 1 to 25904")));
    }
}

/// A quoted, fractional, negative or null budget is refused, never read as the default.
#[tokio::test]
async fn malformed_reply_and_compaction_budgets_fail_at_startup() {
    for path in ["models.local_llm.max_tokens", "chat.compact_prompt_tokens"] {
        for value in ["'4096'", "2.5", "-1", "null"] {
            let tmp = tempfile::tempdir().unwrap();
            let home = cgagentharness::common::home::Home::at(tmp.path().join("home"));
            home.ensure_layout().unwrap();
            let mut options = common::app_options(home.clone());
            options.config = Some(config_with(&home.root, &[(path, value)]));

            let err = cgagentharness::server::build_app(options)
                .await
                .err()
                .expect("malformed budget must fail startup");

            assert_eq!(err.code, "CONFIG_ERROR", "{path}={value}");
            assert_eq!(
                err.message,
                format!("{path} must be a non-negative integer"),
                "{path}={value}"
            );
        }
    }
}

#[tokio::test]
async fn reasoning_and_compatible_backends_enforce_the_effective_reply_reservation() {
    for (provider, effort) in [("ollama", "high"), ("ollama", "null"), ("lmstudio", "none")] {
        for path in ["models.local_llm.max_tokens", "api.harness_loop_rate_limit.max_tokens"] {
            let tmp = tempfile::tempdir().unwrap();
            let home = cgagentharness::common::home::Home::at(tmp.path().join("home"));
            home.ensure_layout().unwrap();
            let cfg = config_with(
                &home.root,
                &[
                    ("auth.enabled", "false"),
                    ("models.local_llm.provider", provider),
                    ("models.local_llm.reasoning_effort", effort),
                    (path, "12953"),
                ],
            );
            let mut options = common::app_options(home);
            options.config = Some(cfg);
            let error = cgagentharness::server::build_app(options)
                .await
                .err()
                .expect("oversized effective reservation");
            assert_eq!(error.code, "CONFIG_ERROR");
            assert!(
                error.message.contains(&format!("{path} must be from 1 to 12952")),
                "{error:?}"
            );
        }
    }
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("models.local_llm.reasoning_effort", "high")
            .with("models.local_llm.max_tokens", "12952")
            .with("chat.compact_prompt_tokens", "4096"),
    )
    .await;
    s.post_json("/api/web", json!({"enabled":false})).await;
    let (status, body) = s.post_json("/api/chat", json!({"message":"hi"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(model.last_request().unwrap()["max_tokens"], 12952);
    let (status, body) = s.post_json("/api/chat", json!({"message":"x".repeat(20000)})).await;
    assert_eq!(status, 422, "doubling must also reach projection: {body}");
    assert_eq!(body["detail"]["details"]["limit_tokens"], 30000);
    // Past the hard limit, a larger trigger cannot help.
    assert!(!message(&body).contains("raise chat.compact_prompt_tokens"), "{body}");
}

/// The compaction trigger counts one reply on every backend, so a backend that
/// reserves the reply twice (LM Studio/MLX) compacts at the same history size as
/// Ollama with reasoning off; the hard limit still holds both reservations.
#[tokio::test]
async fn every_backend_compacts_at_the_same_history_size() {
    use cgagentharness::server::{compaction, routes::core::prompt_history};
    for provider in ["ollama", "lmstudio"] {
        let model = start_mock_model().await;
        let s = spawn_server(
            &model.base_url(),
            ServerOptions::default()
                .with("models.local_llm.provider", provider)
                .with("chat.compact_prompt_tokens", "16000")
                .with("chat.compact_keep_messages", "2"),
        )
        .await;
        s.post_json("/api/web", json!({"enabled":false})).await;
        let (_, created) = s.post_json("/api/sessions", json!({})).await;
        let sid = created["session_id"].as_str().unwrap();
        let (_, preview) = s.post_json("/api/prompt/preview", json!({"session_id":sid})).await;
        let system = preview["prompt"].as_str().unwrap().to_string();
        let usage = cgagentharness::server::sessions::TokenTally::default();
        let one_reply = |id: &str| {
            let history = prompt_history(&s.state.store.for_owner("local").get(id).unwrap().messages);
            compaction::projected_prompt_tokens(&system, &history, "next", 4096, 1.0, 0)
        };
        // Grow the history until one reply's projection is past 16000 - 4096:
        // under the trigger with one reply, over it with two.
        let mut i = 0;
        while one_reply(sid) <= 12_500 {
            s.state
                .store
                .for_owner("local")
                .record_exchange(
                    sid,
                    &format!("u{i} {}", "u".repeat(4000)),
                    &format!("a{i} {}", "a".repeat(4000)),
                    "fixture",
                    &usage,
                    &[],
                )
                .unwrap();
            i += 1;
        }
        assert!(one_reply(sid) < 16_000, "{provider}: fixture overshot the trigger");
        let (status, body) = s
            .post_json("/api/chat", json!({"session_id":sid,"message":"next"}))
            .await;
        assert_eq!(status, 200, "{provider}: {body}");
        assert!(
            body["compaction"].is_null(),
            "{provider} compacted below the one-reply trigger: {body}"
        );
        assert_eq!(model.last_request().unwrap()["max_tokens"], 4096);
        for j in 0..2 {
            s.state
                .store
                .for_owner("local")
                .record_exchange(
                    sid,
                    &format!("v{j} {}", "v".repeat(4000)),
                    &format!("b{j} {}", "b".repeat(4000)),
                    "fixture",
                    &usage,
                    &[],
                )
                .unwrap();
        }
        let (status, body) = s
            .post_json("/api/chat", json!({"session_id":sid,"message":"next"}))
            .await;
        assert_eq!(status, 200, "{provider}: {body}");
        assert!(
            !body["compaction"].is_null(),
            "{provider} must compact past the trigger: {body}"
        );
    }
}

/// A trigger below its floor is floored at one reply + 4096 on every backend:
/// with an 8192-token reply both compact past 12288, where LM Studio/MLX waited
/// for its doubled reservation's 20480.
#[tokio::test]
async fn every_backend_compacts_at_the_same_floored_trigger() {
    use cgagentharness::server::{compaction, routes::core::prompt_history};
    for provider in ["ollama", "lmstudio"] {
        let model = start_mock_model().await;
        let s = spawn_server(
            &model.base_url(),
            ServerOptions::default()
                .with("models.local_llm.provider", provider)
                .with("models.local_llm.max_tokens", "8192")
                .with("chat.compact_prompt_tokens", "4096")
                .with("chat.compact_keep_messages", "2"),
        )
        .await;
        s.post_json("/api/web", json!({"enabled":false})).await;
        let (_, created) = s.post_json("/api/sessions", json!({})).await;
        let sid = created["session_id"].as_str().unwrap();
        let (_, preview) = s.post_json("/api/prompt/preview", json!({"session_id":sid})).await;
        let usage = cgagentharness::server::sessions::TokenTally::default();
        for i in 0..4 {
            s.state
                .store
                .for_owner("local")
                .record_exchange(
                    sid,
                    &format!("u{i} {}", "u".repeat(4000)),
                    &format!("a{i} {}", "a".repeat(4000)),
                    "fixture",
                    &usage,
                    &[],
                )
                .unwrap();
        }
        let history = prompt_history(&s.state.store.for_owner("local").get(sid).unwrap().messages);
        let system = preview["prompt"].as_str().unwrap();
        let one_reply = compaction::projected_prompt_tokens(system, &history, "next", 8192, 1.0, 0);
        assert!((12_289..20_480).contains(&one_reply), "{provider}: {one_reply}");
        let (status, body) = s
            .post_json("/api/chat", json!({"session_id":sid,"message":"next"}))
            .await;
        assert_eq!(status, 200, "{provider}: {body}");
        assert!(
            !body["compaction"].is_null(),
            "{provider} must compact past the one-reply floor: {body}"
        );
    }
}

/// A new message past the trigger but under the hard limit is refused at the
/// trigger, and the sizes the refusal reports count the trigger's one reply,
/// not the doubled reservation of LM Studio/MLX.
#[tokio::test]
async fn a_message_past_only_the_trigger_reports_its_one_reply_size() {
    use cgagentharness::server::compaction;
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("models.local_llm.provider", "lmstudio")
            .with("models.local_llm.max_tokens", "4096")
            .with("chat.compact_prompt_tokens", "8192"),
    )
    .await;
    s.post_json("/api/web", json!({"enabled":false})).await;
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    let (_, preview) = s.post_json("/api/prompt/preview", json!({"session_id":sid})).await;
    let system = preview["prompt"].as_str().unwrap();
    let base = compaction::projected_prompt_tokens(system, &[], "", 4096, 1.0, 0);
    // One reply puts the message 100 tokens past the 8192 trigger; with the
    // doubled reservation it is still far under the 30000 hard limit.
    let message = "m".repeat(4 * (8_192 + 100 - base) as usize);
    let one_reply = compaction::projected_prompt_tokens(system, &[], &message, 4096, 1.0, 0);
    assert!(one_reply > 8_192 && one_reply + 4096 < 30_000, "{one_reply}");
    let (status, body) = s
        .post_json("/api/chat", json!({"session_id":sid,"message":message}))
        .await;
    assert_eq!(status, 422, "{body}");
    let details = &body["detail"]["details"];
    assert_eq!(details["limit_tokens"], 8192, "{body}");
    assert_eq!(details["reply_reservation_tokens"], 4096, "{body}");
    assert_eq!(details["projected_tokens"], one_reply, "{body}");
    assert_eq!(details["compacted_tokens"], one_reply, "{body}");
    let audit = s.audit_log();
    assert!(
        audit.lines().any(|l| l.contains("\"event\":\"chat_prompt_too_large\"")
            && l.contains(&format!("\"projected\":{one_reply},"))
            && l.contains(&format!("\"compacted_projected\":{one_reply},"))),
        "{audit}"
    );
    assert!(model.requests.lock().unwrap().is_empty());
}

/// #212 F8. A backend that reserves the reply twice (LM Studio/MLX, or Ollama with
/// thinking on) had that doubled reservation charged three times against
/// `web.total_tokens`, so the shipped 28000 budget refused a 400-character message.
#[tokio::test]
async fn web_chat_charges_the_reply_reservation_once_against_the_web_budget() {
    // (provider, max_tokens, web on): every size must pass, history accumulating.
    for (provider, max_tokens, web) in [
        ("lmstudio", "4096", true), // refused every size before the fix
        ("lmstudio", "2048", true),
        ("lmstudio", "4096", false),
        ("ollama", "4096", true), // reasoning_effort "none": reserved once
    ] {
        let model = start_mock_model().await;
        let s = spawn_server(
            &model.base_url(),
            ServerOptions::default()
                .with("models.local_llm.provider", provider)
                .with("models.local_llm.max_tokens", max_tokens),
        )
        .await;
        s.seed_default_soul();
        if !web {
            s.post_json("/api/web", json!({"enabled":false})).await;
        }
        for chars in [400, 2000, 8000] {
            let (status, body) = s.post_json("/api/chat", json!({"message":"x".repeat(chars)})).await;
            assert_eq!(
                status, 200,
                "{provider} max_tokens={max_tokens} web={web} {chars} chars: {body}"
            );
        }
    }

    // Web chat that genuinely cannot fit names the settings that bound it.
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("models.local_llm.provider", "lmstudio")
            .with("models.local_llm.max_tokens", "12952"),
    )
    .await;
    s.seed_default_soul();
    let (status, body) = s.post_json("/api/chat", json!({"message":"x".repeat(400)})).await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(code(&body), "CHAT_PROMPT_TOO_LARGE");
    // The reservation plus minimum input sets this limit, not web.total_tokens:
    // raising that setting to its 32000 maximum would not change it.
    assert_eq!(body["detail"]["details"]["limit_source"], "models.local_llm.max_tokens");
    assert_eq!(body["detail"]["details"]["reply_reservation_tokens"], 25904);
    let text = message(&body);
    for knob in ["models.local_llm.max_tokens", "turn web off"] {
        assert!(text.contains(knob), "{text}");
    }
    assert!(!text.contains("raise web.total_tokens"), "{text}");
    assert!(
        !text.contains("after history compaction"),
        "nothing was compacted: {text}"
    );
    assert!(model.requests.lock().unwrap().is_empty());
}

/// A /loop turn reserves api.harness_loop_rate_limit.max_tokens, so its refusal
/// names that setting, not models.local_llm.max_tokens.
#[tokio::test]
async fn loop_prompt_refusals_name_the_loop_reply_budget() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("chat.compact_prompt_tokens", "8000")
            .with("api.harness_loop_rate_limit.max_tokens", "2048"),
    )
    .await;
    let (_, created) = s.post_json("/api/sessions", json!({"title": "t"})).await;
    let sid = created["session_id"].as_str().unwrap().to_string();
    s.post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal": "g"}))
        .await;
    let (status, body) = s
        .post_json(
            "/api/chat",
            json!({"message": "x".repeat(30_000), "loop": true, "session_id": sid}),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(code(&body), "CHAT_PROMPT_TOO_LARGE");
    assert_eq!(body["detail"]["details"]["limit_source"], "chat.compact_prompt_tokens");
    let text = message(&body);
    assert!(
        text.contains("api.harness_loop_rate_limit.max_tokens reserves"),
        "{text}"
    );
    assert!(!text.contains("models.local_llm.max_tokens"), "{text}");
    assert!(model.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn observed_cjk_usage_compacts_repeatedly_and_persists_only_successful_calibration() {
    use axum::{routing::post, Json};
    use cgagentharness::server::{compaction, routes::core::prompt_history, sessions::TokenTally};
    use std::sync::{Arc, Mutex};
    let requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let captured = requests.clone();
    let router = common::ollama_router().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<serde_json::Value>| {
            let captured = captured.clone();
            async move {
                captured.lock().unwrap().push(body.clone());
                let messages = body["messages"].as_array().unwrap();
                let last = messages.last().unwrap()["content"].as_str().unwrap();
                let estimate = messages
                    .iter()
                    .map(|m| compaction::estimate_tokens(m["content"].as_str().unwrap()))
                    .sum::<u64>()
                    + body
                        .get("tools")
                        .map(|t| compaction::estimate_tokens(&t.to_string()))
                        .unwrap_or(0);
                let summary = messages[0]["content"]
                    .as_str()
                    .unwrap()
                    .starts_with("Summarize this chat history");
                let answer = if summary {
                    format!("{}TAIL_FACT", "決定".repeat(450))
                } else {
                    "ok".into()
                };
                let mut reply = ok_reply(&answer, estimate * 2, 2);
                if last == "missing" {
                    reply.as_object_mut().unwrap().remove("usage");
                }
                (
                    if last == "fail" {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        axum::http::StatusCode::OK
                    },
                    Json(reply),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
    let url = format!("http://{}/v1", listener.local_addr().unwrap()); // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = spawn_server(
        &url,
        ServerOptions::default()
            .with("chat.compact_prompt_tokens", "16000")
            .with("chat.compact_keep_messages", "2")
            .with("compaction.summary_max_tokens", "1024"),
    )
    .await;
    for web in [false, true] {
        s.post_json("/api/web", json!({"enabled":web})).await;
        let (status, first) = s.post_json("/api/chat", json!({"message":"first"})).await;
        assert_eq!(status, 200, "{first}");
        let id = first["session_id"].as_str().unwrap();
        assert_eq!(
            s.state
                .store
                .for_owner("local")
                .get(id)
                .unwrap()
                .token_calibration
                .unwrap()
                .ratio,
            2.0
        );
        let tool_tokens = requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .get("tools")
            .map(|t| compaction::estimate_tokens(&t.to_string()))
            .unwrap_or(0);
        for cycle in 0..2 {
            let previous = s
                .state
                .store
                .for_owner("local")
                .get(id)
                .unwrap()
                .messages
                .iter()
                .find(|m| m.text.starts_with(compaction::COMPACT_PREFIX))
                .map(|m| m.text.clone());
            for _ in 0..10 {
                s.state
                    .store
                    .for_owner("local")
                    .record_exchange(
                        id,
                        &"界".repeat(400),
                        &"界".repeat(400),
                        "fixture",
                        &TokenTally::default(),
                        &[],
                    )
                    .unwrap();
            }
            let session = s.state.store.for_owner("local").get(id).unwrap();
            let (_, preview) = s.post_json("/api/prompt/preview", json!({"session_id":id})).await;
            let system = preview["prompt"].as_str().unwrap();
            let history = prompt_history(&session.messages);
            let raw = compaction::projected_prompt_tokens(system, &history, "next", 4096, 1.0, tool_tokens);
            let calibrated = compaction::projected_prompt_tokens(system, &history, "next", 4096, 2.0, tool_tokens);
            assert!(
                raw < 16000 && calibrated > 16000,
                "cycle {cycle}: raw={raw} calibrated={calibrated}"
            );
            let start = requests.lock().unwrap().len();
            let (status, body) = s
                .post_json("/api/chat", json!({"session_id":id,"message":"next"}))
                .await;
            assert_eq!(status, 200, "{body}");
            let sent = requests.lock().unwrap()[start..].to_vec();
            assert_eq!(sent.len(), 2, "one summary followed by one reply");
            assert_eq!(sent[0]["max_tokens"], 1024);
            if let Some(previous) = previous {
                // The harness carries the copied user turns; the summarizer reads the rest.
                let read = sent[0]["messages"][1]["content"].as_str().unwrap();
                let (body, _) = previous.split_once(compaction::USER_WORDS_LABEL).unwrap();
                assert!(read.contains(body) && !read.contains(compaction::USER_WORDS_LABEL.trim()));
            }
            let saved = s.state.store.for_owner("local").get(id).unwrap();
            assert_eq!(saved.messages[0].text, "first");
            assert_eq!(
                saved.token_calibration.unwrap().ratio,
                2.0,
                "summary usage must not inflate calibration"
            );
        }
        let calibration = s.state.store.for_owner("local").get(id).unwrap().token_calibration;
        let (status, _) = s
            .post_json("/api/chat", json!({"session_id":id,"message":"missing"}))
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            s.state.store.for_owner("local").get(id).unwrap().token_calibration,
            calibration
        );
        let path = s.home.join("sessions").join(format!("{id}.json"));
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            s.post_json("/api/chat", json!({"session_id":id,"message":"fail"}))
                .await
                .0,
            502
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let reopened = cgagentharness::server::sessions::SessionStore::new(&s.home.join("sessions")).unwrap();
        assert_eq!(
            reopened.for_owner("local").get(id).unwrap().token_calibration,
            calibration
        );
    }
    task.abort();
}

#[tokio::test]
async fn zero_loop_reply_budget_keeps_the_legacy_default() {
    let tmp = tempfile::tempdir().unwrap();
    let home = cgagentharness::common::home::Home::at(tmp.path().join("home"));
    home.ensure_layout().unwrap();
    let cfg = config_with(&home.root, &[("api.harness_loop_rate_limit.max_tokens", "0")]);
    let mut options = common::app_options(home);
    options.config = Some(cfg);

    let (_, state) = cgagentharness::server::build_app(options).await.unwrap();

    assert_eq!(state.runtime_limits().loop_max_tokens, 2048);
}

#[tokio::test]
async fn irreducible_prompt_is_rejected_without_rewriting_the_session() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default().with("chat.compact_prompt_tokens", "4096"),
    )
    .await;
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    let usage = cgagentharness::server::sessions::TokenTally::default();
    for i in 0..6 {
        s.state
            .store
            .for_owner("local")
            .record_exchange(sid, &format!("old-user-{i}"), "old-reply", "fixture", &usage, &[])
            .unwrap();
    }
    let path = s.home.join("sessions").join(format!("{sid}.json"));
    let before = std::fs::read(&path).unwrap();

    // About 9000 tokens: past the trigger, but far under the hard limit, so the
    // refusal names the trigger at its floor of one reply, headroom and tools.
    let (status, body) = s
        .post_json("/api/chat", json!({"session_id":sid,"message":"🦀".repeat(9000)}))
        .await;

    assert_eq!(status, 422, "{body}");
    assert_eq!(code(&body), "CHAT_PROMPT_TOO_LARGE");
    assert_eq!(
        body["detail"]["details"]["limit_source"], "models.local_llm.max_tokens",
        "{body}"
    );
    let limit = body["detail"]["details"]["limit_tokens"].as_u64().unwrap();
    assert!(
        limit > 8192,
        "web tool definitions get their own prompt headroom: {body}"
    );
    assert!(body["detail"]["details"]["compacted_tokens"].as_u64().unwrap() > limit);
    assert!(model.requests.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(path).unwrap(), before);
    let audit = s.audit_log();
    assert!(
        audit
            .lines()
            .any(|line| line.contains("\"event\":\"chat_prompt_too_large\"")
                && line.contains(&format!("\"session_id\":\"{sid}\""))),
        "422 CHAT_PROMPT_TOO_LARGE must write chat_prompt_too_large: {audit}"
    );
    assert!(
        !audit.contains("🦀"),
        "refusal audit must not carry the user paste: {audit}"
    );
}

#[tokio::test]
async fn compaction_is_persisted_only_with_a_successful_exchange() {
    check_compaction_spend(true).await;
    check_compaction_spend(false).await;
}

async fn check_compaction_spend(complete: bool) {
    let model = start_mock_model().await;
    let probe = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (_, created) = probe.post_json("/api/sessions", json!({})).await;
    let (_, preview) = probe
        .post_json("/api/prompt/preview", json!({"session_id":created["session_id"]}))
        .await;
    let base = cgagentharness::server::compaction::projected_prompt_tokens(
        preview["prompt"].as_str().unwrap(),
        &[],
        "next",
        4096,
        1.0,
        0,
    );
    let threshold = base + 1500;
    assert!(threshold < 30_000, "fixture prompt unexpectedly large: {base}");
    drop(probe);

    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("chat.compact_prompt_tokens", &threshold.to_string())
            .with("chat.compact_keep_messages", "2"),
    )
    .await;
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    let usage = cgagentharness::server::sessions::TokenTally::default();
    for i in 0..10 {
        s.state
            .store
            .for_owner("local")
            .record_exchange(
                sid,
                &format!("user-{i}-{}", "u".repeat(490)),
                &format!("reply-{i}-{}", "a".repeat(900)),
                "fixture",
                &usage,
                &[],
            )
            .unwrap();
    }
    let path = s.home.join("sessions").join(format!("{sid}.json"));
    let before = std::fs::read(&path).unwrap();

    model.set_reply(json!({"__status": 503}));
    let (status, body) = s
        .post_json("/api/chat", json!({"session_id":sid,"message":"next"}))
        .await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(
        !s.state
            .store
            .for_owner("local")
            .get(sid)
            .unwrap()
            .messages
            .iter()
            .any(|m| m.text.starts_with(cgagentharness::server::compaction::COMPACT_PREFIX)),
        "failed summary must not persist a compact"
    );

    assert!(!s.home.join("logs/spend.jsonl").exists(), "503 is not a billed summary");
    let mut reply = ok_reply("compacted", 10, 2);
    if !complete {
        reply["usage"]["prompt_tokens"] = serde_json::Value::Null;
    }
    model.set_reply(reply);
    let (status, body) = s
        .post_json("/api/chat", json!({"session_id":sid,"message":"next"}))
        .await;
    assert_eq!(status, 200, "{body}");
    let row = only_compacted_turn(&s);
    if complete {
        assert_eq!(body["tally"]["total"], 24);
        assert_eq!(row["input_tokens"], 20);
    } else {
        assert!(row["input_tokens"].is_null());
    }
    assert_eq!(row["output_tokens"], 4);
    assert_eq!(row["usage_missing"], !complete);
    let session = s.state.store.for_owner("local").get(sid).unwrap();
    assert!(session.messages.iter().any(|message| message
        .text
        .starts_with(cgagentharness::server::compaction::COMPACT_PREFIX)));
    assert!(model.last_request().unwrap()["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| message["content"]
            .as_str()
            .is_some_and(|text| text.starts_with(cgagentharness::server::compaction::COMPACT_PREFIX))));
}

fn only_compacted_turn(s: &TestServer) -> serde_json::Value {
    let ledger = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
    assert_eq!(ledger.lines().count(), 1);
    serde_json::from_str(&ledger).unwrap()
}

/// A model that answers chat turns with "fine" and summary calls with `summary`
/// (or a reply cut off at the token cap when `summary` is None).
async fn summary_model(
    summary: Option<&'static str>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
    match summary {
        Some(text) => summary_model_finishing(text, "stop").await,
        None => summary_model_finishing("cut", "length").await,
    }
}

/// [`summary_model`] whose summary calls finish with `finish_reason`.
async fn summary_model_finishing(
    summary: &'static str,
    finish_reason: &'static str,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
    use axum::{routing::post, Json};
    use std::sync::{Arc, Mutex};
    let requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let captured = requests.clone();
    let router = common::ollama_router().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<serde_json::Value>| {
            let captured = captured.clone();
            async move {
                captured.lock().unwrap().push(body.clone());
                let is_summary = body["messages"][0]["content"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("Summarize this chat history"));
                let mut reply = ok_reply(if is_summary { summary } else { "fine" }, 100, 2);
                if is_summary {
                    reply["choices"][0]["finish_reason"] = json!(finish_reason);
                }
                Json(reply)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
    let url = format!("http://{}/v1", listener.local_addr().unwrap()); // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, requests)
}

#[tokio::test]
async fn an_unusable_summary_sends_the_turn_uncompacted_within_the_hard_limit() {
    // Cut off at the token cap, then finished but empty.
    unusable_summary_falls_back(None).await;
    unusable_summary_falls_back(Some("")).await;
}

async fn unusable_summary_falls_back(summary: Option<&'static str>) {
    let (url, requests) = summary_model(summary).await;
    let s = spawn_server(
        &url,
        ServerOptions::default()
            .with("chat.compact_prompt_tokens", "4096")
            .with("chat.compact_keep_messages", "2"),
    )
    .await;
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    let usage = cgagentharness::server::sessions::TokenTally::default();
    for i in 0..6 {
        s.state
            .store
            .for_owner("local")
            .record_exchange(
                sid,
                &format!("u{i} {}", "u".repeat(2000)),
                &format!("a{i} {}", "a".repeat(2000)),
                "fixture",
                &usage,
                &[],
            )
            .unwrap();
    }
    let path = s.home.join("sessions").join(format!("{sid}.json"));
    let stored_before = s.state.store.for_owner("local").get(sid).unwrap().messages;

    let (status, body) = s
        .post_json("/api/chat", json!({"session_id":sid,"message":"next"}))
        .await;
    assert_eq!(
        status, 200,
        "an unusable summary must not fail a turn that fits the hard limit: {body}"
    );
    assert_eq!(body["compaction_skipped"], "summary_unusable");
    assert!(body["compaction"].is_null(), "{body}");
    let sent = requests.lock().unwrap().clone();
    assert_eq!(sent.len(), 2, "one summary attempt, then the reply");
    // Each call reports 100 prompt and 2 completion tokens: the tally counts both.
    let row = only_compacted_turn(&s);
    assert_eq!(row["input_tokens"], 200);
    assert_eq!(row["output_tokens"], 4);
    assert_eq!(body["tally"]["prompt_tokens"], 200, "{body}");
    assert_eq!(body["tally"]["completion_tokens"], 4, "{body}");
    assert!(
        !sent[1]["messages"].as_array().unwrap().iter().any(|m| m["content"]
            .as_str()
            .is_some_and(|t| t.starts_with(cgagentharness::server::compaction::COMPACT_PREFIX))),
        "the reply is sent uncompacted"
    );
    let saved = s.state.store.for_owner("local").get(sid).unwrap().messages;
    assert_eq!(
        &saved[..stored_before.len()],
        &stored_before[..],
        "the session is not rewritten"
    );
    assert!(path.exists());
    assert!(s
        .audit_log()
        .lines()
        .any(|l| l.contains("\"event\":\"chat_compaction_skipped\"") && l.contains("\"reason\":\"summary_unusable\"")));
}

/// Only a summary cut off at the token cap is unusable. A filtered one is a
/// failed call: the turn is refused, not sent uncompacted, and the session is
/// not rewritten.
#[tokio::test]
async fn a_filtered_summary_refuses_the_turn_without_rewriting_the_session() {
    let (url, requests) = summary_model_finishing("partial", "content_filter").await;
    let s = spawn_server(
        &url,
        ServerOptions::default()
            .with("chat.compact_prompt_tokens", "4096")
            .with("chat.compact_keep_messages", "2"),
    )
    .await;
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    let usage = cgagentharness::server::sessions::TokenTally::default();
    for i in 0..6 {
        s.state
            .store
            .for_owner("local")
            .record_exchange(
                sid,
                &format!("u{i} {}", "u".repeat(2000)),
                &format!("a{i} {}", "a".repeat(2000)),
                "fixture",
                &usage,
                &[],
            )
            .unwrap();
    }
    let path = s.home.join("sessions").join(format!("{sid}.json"));
    let before = std::fs::read(&path).unwrap();

    let (status, body) = s
        .post_json("/api/chat", json!({"session_id":sid,"message":"next"}))
        .await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(requests.lock().unwrap().len(), 1, "the summary call only, no reply");
    let row = only_compacted_turn(&s);
    assert_eq!(row["outcome"], "failed_after_billing");
    assert_eq!(row["input_tokens"], 100);
    assert_eq!(row["output_tokens"], 2);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[tokio::test]
async fn history_compaction_cannot_shrink_below_the_trigger_is_sent_within_the_hard_limit() {
    let (url, requests) = summary_model(Some("Facts and constraints from the user:\n- None")).await;
    let s = spawn_server(
        &url,
        ServerOptions::default()
            .with("chat.compact_prompt_tokens", "4096")
            .with("chat.compact_keep_messages", "2"),
    )
    .await;
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    let usage = cgagentharness::server::sessions::TokenTally::default();
    s.state
        .store
        .for_owner("local")
        .record_exchange(sid, "PINNED", "ok", "fixture", &usage, &[])
        .unwrap();
    // Each exchange is ~4000 tokens: the last one alone keeps the compacted
    // prompt above the ~8.4k trigger, but far under the 30000 hard limit.
    for i in 0..3 {
        s.state
            .store
            .for_owner("local")
            .record_exchange(
                sid,
                &format!("u{i} {}", "u".repeat(16_000)),
                "ok",
                "fixture",
                &usage,
                &[],
            )
            .unwrap();
    }
    let (status, body) = s
        .post_json("/api/chat", json!({"session_id":sid,"message":"next"}))
        .await;
    assert_eq!(status, 200, "{body}");
    let report = &body["compaction"];
    assert!(
        report["compacted_projected"].as_u64().unwrap() > report["threshold"].as_u64().unwrap(),
        "{report}"
    );
    let saved = s.state.store.for_owner("local").get(sid).unwrap().messages;
    assert_eq!(saved[0].text, "PINNED");
    assert!(saved[1]
        .text
        .starts_with(cgagentharness::server::compaction::COMPACT_PREFIX));
    assert_eq!(requests.lock().unwrap().len(), 2);
}

/// At the same retained size, only an actual quoted-source note incurs its
/// extra framing. The final hard-cap check happens before the reply is sent.
#[tokio::test]
async fn compaction_near_the_hard_limit_counts_only_the_framing_that_will_be_sent() {
    use cgagentharness::server::{compaction, routes::core::prompt_history, sessions::Message};
    const SUMMARY: &str = "Facts and constraints from the user:\n- None";
    const HARD_LIMIT: u64 = 30_000;
    let (url, requests) = summary_model(Some(SUMMARY)).await;
    let s = spawn_server(
        &url,
        ServerOptions::default()
            .with("chat.compact_prompt_tokens", "24000")
            .with("models.local_llm.max_tokens", "4096"),
    )
    .await;
    s.post_json("/api/web", json!({"enabled":false})).await;
    let store = s.state.store.for_owner("local");
    for (middle_reply, expected_status, expected_calls) in [("ok", 200, 2), ("> Sample line", 422, 1)] {
        let (_, created) = s.post_json("/api/sessions", json!({})).await;
        let sid = created["session_id"].as_str().unwrap();
        let (_, preview) = s.post_json("/api/prompt/preview", json!({"session_id":sid})).await;
        let system = preview["prompt"].as_str().unwrap();
        let note = format!("{}{SUMMARY}\n", compaction::COMPACT_PREFIX);
        let stored = [
            ("user", "pinned"),
            ("assistant", &note),
            ("user", "tail"),
            ("assistant", "ok"),
        ]
        .map(|(role, text)| Message {
            role: role.into(),
            text: text.into(),
            ts: 0.0,
        });
        let history = prompt_history(&stored);
        let base = compaction::projected_prompt_tokens(system, &history, "next", 4096, 1.0, 0);
        let middle = "m".repeat(8000);
        // The summary also carries the middle user turn, copied by the harness.
        let copied = compaction::user_words_tokens(
            &[Message {
                role: "user".into(),
                text: middle.clone(),
                ts: 0.0,
            }],
            compaction::summary_max_tokens(&s.state.cfg),
        );
        // Give the ordinary note 32 tokens of headroom, less than the quote guide.
        let tail = format!("tail{}", "x".repeat(4 * (HARD_LIMIT - base - copied - 32) as usize));
        let usage = Default::default();
        for (user, reply) in [("pinned", "ok"), (middle.as_str(), middle_reply), (tail.as_str(), "ok")] {
            store.record_exchange(sid, user, reply, "fixture", &usage, &[]).unwrap();
        }
        requests.lock().unwrap().clear();
        let (status, body) = s
            .post_json("/api/chat", json!({"session_id":sid,"message":"next"}))
            .await;
        assert_eq!(status, expected_status, "{body}");
        assert_eq!(requests.lock().unwrap().len(), expected_calls);
        if status == 200 {
            assert!(body["compaction"]["compacted_projected"].as_u64().unwrap() <= HARD_LIMIT);
        } else {
            assert_eq!(code(&body), "CHAT_PROMPT_TOO_LARGE");
            assert_eq!(store.get(sid).unwrap().compactions, 0);
        }
    }
}

/// A turn between the trigger and the hard limit whose removable middle is
/// smaller than the summary scaffold is sent uncompacted, not refused because
/// a compaction that frees nothing would not fit.
#[tokio::test]
async fn a_middle_smaller_than_the_summary_scaffold_sends_the_turn_uncompacted_within_the_hard_limit() {
    use cgagentharness::server::{compaction, routes::core::prompt_history};
    let (url, requests) = summary_model(Some("Facts and constraints from the user:\n- None")).await;
    // 32k limits: trigger 24000, hard limit 30000, one 4096-token reply.
    let s = spawn_server(
        &url,
        ServerOptions::default()
            .with("chat.compact_prompt_tokens", "24000")
            .with("models.local_llm.max_tokens", "4096"),
    )
    .await;
    s.post_json("/api/web", json!({"enabled":false})).await;
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    let (_, preview) = s.post_json("/api/prompt/preview", json!({"session_id":sid})).await;
    let system = preview["prompt"].as_str().unwrap().to_string();
    let usage = cgagentharness::server::sessions::TokenTally::default();
    // Two pastes near the message length cap and a full-length reply: the tail
    // is the last exchange and the middle only the two-token "Got it.".
    for (user, reply) in [
        ("p".repeat(28_000), "Got it.".to_string()),
        ("q".repeat(32_000), "r".repeat(16_000)),
    ] {
        s.state
            .store
            .for_owner("local")
            .record_exchange(sid, &user, &reply, "fixture", &usage, &[])
            .unwrap();
    }
    let history = prompt_history(&s.state.store.for_owner("local").get(sid).unwrap().messages);
    let base = compaction::projected_prompt_tokens(&system, &history, "", 4096, 1.0, 0);
    // The next message lands the turn 60 tokens under the hard limit: it fits
    // uncompacted, but dropping "Got it." and adding the scaffold would not.
    let message = "m".repeat(4 * (30_000 - 60 - base) as usize);
    let projected = compaction::projected_prompt_tokens(&system, &history, &message, 4096, 1.0, 0);
    assert!(
        projected > 24_000 && projected <= 30_000 && projected - 2 + compaction::scaffold_tokens() > 30_000,
        "fixture missed the window: {projected}"
    );
    let (status, body) = s
        .post_json("/api/chat", json!({"session_id":sid,"message":message}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["compaction_skipped"], "no_gain");
    assert!(body["compaction"].is_null(), "{body}");
    let sent = requests.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "no summary call, only the reply");
    assert!(
        !sent[0]["messages"].as_array().unwrap().iter().any(|m| m["content"]
            .as_str()
            .is_some_and(|t| t.starts_with(compaction::COMPACT_PREFIX))),
        "the reply is sent uncompacted"
    );
    assert_eq!(
        s.state.store.for_owner("local").get(sid).unwrap().messages[1].text,
        "Got it."
    );
}

#[tokio::test]
async fn a_long_normal_session_compacts_instead_of_clipping_at_8000_chars() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("chat.compact_prompt_tokens", "9600")
            .with("chat.compact_keep_messages", "2"),
    )
    .await;
    s.seed_default_soul();
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    let usage = cgagentharness::server::sessions::TokenTally::default();
    s.state
        .store
        .for_owner("local")
        .record_exchange(sid, "UNIQUE_FIRST_USER_TURN", "ack", "fixture", &usage, &[])
        .unwrap();
    for i in 0..40 {
        s.state
            .store
            .for_owner("local")
            .record_exchange(
                sid,
                &format!("user-{i}-{}", "n".repeat(120)),
                &format!("reply-{i}-{}", "a".repeat(300)),
                "fixture",
                &usage,
                &[],
            )
            .unwrap();
    }
    let stored_chars: usize = s
        .state
        .store
        .for_owner("local")
        .get(sid)
        .unwrap()
        .messages
        .iter()
        .map(|m| m.text.chars().count())
        .sum();
    assert!(
        stored_chars > 8000,
        "fixture must exceed the old 8000-char clip: {stored_chars}"
    );

    let (status, body) = s
        .post_json("/api/chat", json!({"session_id":sid,"message":"continue"}))
        .await;
    assert_eq!(status, 200, "{body}");
    let session = s.state.store.for_owner("local").get(sid).unwrap();
    assert_eq!(session.messages[0].text, "UNIQUE_FIRST_USER_TURN");
    assert!(session.messages.iter().any(|message| message
        .text
        .starts_with(cgagentharness::server::compaction::COMPACT_PREFIX)));
    let audit = s.audit_log();
    assert!(
        audit
            .lines()
            .any(|line| line.contains("\"event\":\"chat_session_compacted\"")
                && line.contains(&format!("\"session_id\":\"{sid}\""))),
        "long normal session must compact, not clip: {audit}"
    );
    let sent = model.last_request().unwrap();
    let history_chars: usize = sent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .skip(1)
        .filter_map(|m| m["content"].as_str())
        .map(|t| t.chars().count())
        .sum();
    assert!(
        sent["messages"].as_array().unwrap().iter().any(|m| m["content"]
            .as_str()
            .is_some_and(|t| t.starts_with(cgagentharness::server::compaction::COMPACT_PREFIX))),
        "model must see the compact summary, not a silent 8000-char tail: {sent}"
    );
    assert!(
        history_chars < stored_chars,
        "compacted send window should be smaller than stored history: sent={history_chars} stored={stored_chars}"
    );
}

#[tokio::test]
async fn cancel_aborts_the_in_flight_turn_and_releases_the_gate() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    // Longer than the test ever waits: only the cancel ends this turn.
    model.set_delay_ms(30_000);
    let chat = {
        let s = &s;
        async move { s.post_json("/api/chat", json!({"message": "slow"})).await }
    };
    let cancel = async {
        // The turn is in flight once its request reaches the model.
        eventually("the first turn to reach the model", || {
            !model.requests.lock().unwrap().is_empty()
        })
        .await;
        // While the turn is in flight, a second chat is CHAT_BUSY with a cancel hint.
        let (status, body) = s.post_json("/api/chat", json!({"message": "second"})).await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(code(&body), "CHAT_BUSY");
        assert_eq!(body["detail"]["details"]["cancel"], "/api/chat/cancel");
        let (_, listed) = s.get_json("/api/sessions").await;
        let sessions = listed["sessions"].as_array().unwrap();
        assert_eq!(
            sessions.len(),
            1,
            "a refused new chat leaves no empty session: {listed}"
        );
        let audit = s.audit_log();
        assert!(
            audit.lines().any(|line| line.contains("\"event\":\"chat_busy\"")),
            "409 CHAT_BUSY must write chat_busy: {audit}"
        );
        let (status, body) = s.post_json("/api/chat/cancel", json!({})).await;
        assert_eq!(status, 200);
        assert_eq!(body["cancelled"], true);
    };
    let ((status, body), ()) = tokio::join!(chat, cancel);
    assert_eq!(status, 502, "{body}");
    assert_eq!(code(&body), "WEB_CANCELLED");
    assert!(message(&body).contains("cancelled"));
    assert!(!s.state.generation_gate.is_held());
    // Idempotent when idle.
    let (status, _) = s.post_json("/api/chat/cancel", json!({})).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn a_tools_offered_answer_is_generated_once_at_the_answer_ceiling() {
    // Before, the hop was capped at 512 tokens: a longer direct answer came
    // back cut off, was thrown away and was generated again without tools.
    let model = start_mock_model().await;
    model.set_reply(ok_reply("full answer", 10, 900));
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("models.local_llm.max_tokens", "4096")
            .with("models.local_llm.temperature", "0.3"),
    )
    .await;
    let (status, body) = s.post_json("/api/chat", json!({"message": "explain the notes"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["reply"], "full answer");
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 1, "one model call, no discarded draft: {requests:?}");
    assert_eq!(requests[0]["max_tokens"], 4096, "the hop may write the whole answer");
    // The call offers tools and may still be the whole answer, so it is
    // sampled at the configured temperature, not a fixed 0.
    assert_eq!(requests[0]["temperature"].as_f64(), Some(0.3));
    assert!(requests[0].get("tools").is_some());
    assert_eq!(body["usage"]["completion_tokens"], 900);
}

#[tokio::test]
async fn loop_turns_need_a_session_a_goal_and_the_tool_allowlist() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default().with("api.harness_loop_rate_limit.max_tokens", "2048"),
    )
    .await;
    let (status, body) = s.post_json("/api/chat", json!({"message": "x", "loop": true})).await;
    assert_eq!(status, 400);
    assert_eq!(code(&body), "LOOP_REQUIRES_SESSION");
    assert_eq!(
        s.open_get("/api/sessions").await.1["sessions"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "no orphan session"
    );
    let (_, created) = s.post_json("/api/sessions", json!({"title": "t"})).await;
    let sid = created["session_id"].as_str().unwrap().to_string();
    let (status, body) = s
        .post_json("/api/chat", json!({"message": "x", "loop": true, "session_id": sid}))
        .await;
    assert_eq!(status, 400);
    assert_eq!(code(&body), "LOOP_REQUIRES_GOAL");
    let (status, g) = s
        .post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal": "ship it"}))
        .await;
    assert_eq!(status, 200);
    assert_eq!(g["goal"], "ship it");
    let (status, body) = s
        .post_json("/api/chat", json!({"message": "x", "loop": true, "session_id": sid}))
        .await;
    assert_eq!(status, 200, "{body}");
    let req = model.last_request().unwrap();
    assert_eq!(
        req["max_tokens"], 2048,
        "a loop hop that offers tools may write the whole reply"
    );
    assert!(req["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("Operator goal (session, read-only)"));
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal":"ship it","web_mode":"off"}),
    )
    .await;
    let (status, body) = s
        .post_json("/api/chat", json!({"message":"x","loop":true,"session_id":sid}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        model.last_request().unwrap()["max_tokens"],
        2048,
        "tool-free answers retain the loop budget"
    );
    // Empty allowlist denies loop turns with 403 and releases the in-flight claim.
    let deny = ServerOptions {
        deny_all_tools: true,
        ..Default::default()
    };
    let d = spawn_server(&model.base_url(), deny).await;
    let (_, created) = d.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap().to_string();
    d.post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal": "g"}))
        .await;
    let (status, body) = d
        .post_json("/api/chat", json!({"message": "x", "loop": true, "session_id": sid}))
        .await;
    assert_eq!(status, 403);
    assert_eq!(code(&body), "TOOL_DENIED");
    assert!(d.state.loop_inflight.lock().unwrap().is_empty());
}

#[tokio::test]
async fn prompt_recall_preserves_multiline_text_and_strips_credentials() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, created) = s.post_json("/api/sessions", json!({})).await;
    assert_eq!(status, 201);
    let session = format!("/api/sessions/{}", created["session_id"].as_str().unwrap());
    let save = format!("{session}/prompt-history");
    let draft = "  review this\n\njobs:\n  verify:\n\tsteps: []\n  \n";
    let limit = "🌍".repeat(32_768);
    for text in [
        draft,
        "  https://a:b@one.example/x\n\thttps://c:d@two.example/y\n",
        "/api set GROK_API_KEY fixture-value",
        &limit,
    ] {
        assert_eq!(s.post_json(&save, json!({"text": text})).await.0, 200);
    }
    for text in ["  \n\t".to_string(), format!("{limit}x")] {
        assert_eq!(s.post_json(&save, json!({"text": text})).await.0, 422);
    }
    let (status, reopened) = s.get_json(&session).await;
    assert_eq!(status, 200);
    let history = reopened["prompt_history"].as_array().unwrap();
    assert_eq!(history.len(), 4);
    assert_eq!(history[0], draft);
    assert!(history[1] == "  https://one.example/x\n\thttps://two.example/y\n");
    assert!(history[2] == "/api set GROK_API_KEY");
    assert!(history[3] == limit);
}

#[tokio::test]
async fn sessions_routes_round_trip_and_validate_ids() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, created) = s.post_json("/api/sessions", json!({"title": "  My session  "})).await;
    assert_eq!(status, 201);
    assert_eq!(created["title"], "My session");
    let sid = created["session_id"].as_str().unwrap().to_string();
    let (status, renamed) = s
        .post_json(&format!("/api/sessions/{sid}/rename"), json!({"title": "Renamed"}))
        .await;
    assert_eq!(status, 200);
    assert_eq!(renamed["title"], "Renamed");
    for bad in [
        "nothex",
        "..%2F..%2Fetc",
        "abcdefabcdefab",
        "ABCDEFABCDEF",
        "abcdefabcdef%0A",
    ] {
        let (status, body) = s.get_json(&format!("/api/sessions/{bad}")).await;
        assert_eq!(status, 404, "{bad}");
        assert_eq!(code(&body), "HARNESS_SESSION_ERROR");
    }
    let (status, _) = s.get_json("/api/sessions/0123456789ab").await;
    assert_eq!(status, 404, "unknown but well-formed id");
    // Corrupt file is skipped by the listing, not a 500.
    std::fs::write(s.home.join("sessions").join("ffffffffffff.json"), "{not json").unwrap();
    let (status, list) = s.open_get("/api/sessions").await;
    assert_eq!(status, 200);
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    // Goal clears with an empty string.
    s.post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal": "x"}))
        .await;
    let (_, cleared) = s
        .post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal": ""}))
        .await;
    assert_eq!(cleared["goal"], "");
    // Model + soul toggles persist.
    let (status, m) = s.post_json("/api/model", json!({"model": " qwen-x "})).await;
    assert_eq!(status, 200);
    assert_eq!(m["model"], "qwen-x");
    let (_, st) = s.open_get("/api/status").await;
    assert_eq!(st["model"], "qwen-x");
    let (_, soul) = s.post_json("/api/soul", json!({"enabled": false})).await;
    assert_eq!(soul["enabled"], false);
    assert_eq!(s.open_get("/api/soul").await.1["enabled"], false);
}

#[tokio::test]
async fn validation_errors_use_the_envelope_and_never_echo_values() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    // Unknown key: replaced wholesale, never echoed.
    let secret_key = "sk-ant-api03-SUPERSECRETKEYVALUE0000000000";
    let (status, body) = s.post_json("/api/chat", json!({"message": "x", secret_key: 1})).await;
    assert_eq!(status, 422);
    assert_eq!(code(&body), "VALIDATION_ERROR");
    assert_eq!(body["detail"]["details"]["fields"][0], "(unexpected field)");
    assert!(!body.to_string().contains("SUPERSECRET"));
    // Oversized unknown key cannot flood the console.
    let huge = "k".repeat(10_000);
    let (status, body) = s.post_json("/api/chat", json!({"message": "x", huge: 1})).await;
    assert_eq!(status, 422);
    assert!(body.to_string().len() < 1000);
    // Missing declared field is named; the value of a bad field is never shown.
    let (status, body) = s.post_json("/api/chat", json!({})).await;
    assert_eq!(status, 422);
    assert_eq!(body["detail"]["details"]["fields"][0], "message");
    let (status, body) = s.post_json("/api/chat", json!({"message": ""})).await;
    assert_eq!(status, 422);
    assert_eq!(body["detail"]["details"]["fields"][0], "message");
    let (status, body) = s
        .post_json("/api/model", json!({"model": "VALUE-THAT-IS-TOO-LONG".repeat(20)}))
        .await;
    assert_eq!(status, 422);
    assert!(!body.to_string().contains("VALUE-THAT-IS-TOO-LONG"));
    // Non-JSON body.
    let resp = s
        .req(Method::POST, "/api/model")
        .body("not json")
        .header("content-type", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 422);
    let (status, body) = s
        .post_json(
            "/api/agent/runs/00000000000000000000000000000000/decision",
            json!({"decision": "maybe"}),
        )
        .await;
    assert_eq!(status, 422, "{body}");
}

#[tokio::test]
async fn loop_budget_refuses_extra_model_calls_without_blocking_ordinary_chat() {
    let model = start_mock_model().await;
    let opts = ServerOptions::default()
        .with("api.harness_loop_rate_limit.max_requests", "1")
        .with("api.harness_loop_rate_limit.max_tokens", "37");
    let s = spawn_server(&model.base_url(), opts).await;
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    s.post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal":"Explain a patch"}))
        .await;
    let turn = json!({"message":"Next step", "session_id":sid, "loop":true});
    assert_eq!(s.post_json("/api/chat", turn.clone()).await.0, 200);
    assert_eq!(model.last_request().unwrap()["max_tokens"], 37);
    let response = s.req(Method::POST, "/api/chat").json(&turn).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 429);
    assert!(
        response.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            > 0
    );
    assert_eq!(code(&response.json().await.unwrap()), "LOOP_RATE_LIMIT");
    assert_eq!(
        model.requests.lock().unwrap().len(),
        1,
        "refused turn never reaches model"
    );
    assert!(s.state.loop_inflight.lock().unwrap().is_empty());
    assert_eq!(
        s.post_json("/api/chat", json!({"message":"Normal chat", "session_id":sid}))
            .await
            .0,
        200
    );
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    let (_, session) = s.get_json(&format!("/api/sessions/{sid}")).await;
    assert_eq!(session["tokens"]["exchanges"], 2, "refused loop adds no history/tokens");
}

#[tokio::test]
async fn failed_and_cancelled_loop_turns_release_claims_for_a_later_turn() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    s.post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal":"Review changes"}))
        .await;
    let turn = json!({"message":"Continue", "session_id":sid, "loop":true});
    model.set_reply(json!({"__status":500}));
    assert_eq!(s.post_json("/api/chat", turn.clone()).await.0, 502);
    assert!(s.state.loop_inflight.lock().unwrap().is_empty());
    assert!(!s.state.generation_gate.is_held());

    model.set_reply(ok_reply("next", 10, 2));
    model.set_delay_ms(30_000);
    let chat = s.post_json("/api/chat", turn.clone());
    let cancel = async {
        // Synchronize with the actual model request, not a guessed sleep.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while model.requests.lock().unwrap().len() < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("loop request reached mock model");
        let (status, body) = s.post_json("/api/chat", turn.clone()).await;
        assert_eq!(status, 409);
        assert_eq!(code(&body), "LOOP_IN_FLIGHT");
        assert_eq!(s.post_json("/api/chat/cancel", json!({})).await.0, 200);
    };
    let ((status, body), ()) = tokio::join!(chat, cancel);
    assert_eq!(status, 502, "{body}");
    assert!(s.state.loop_inflight.lock().unwrap().is_empty());
    assert!(!s.state.generation_gate.is_held());
    model.set_delay_ms(0);
    assert_eq!(s.post_json("/api/chat", turn).await.0, 200);
    let (_, session) = s.get_json(&format!("/api/sessions/{sid}")).await;
    assert_eq!(session["tokens"]["exchanges"], 1, "only the successful turn persists");
}

#[tokio::test]
async fn skill_identity_and_soul_status_match_the_actual_prompt() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (_, fresh) = s.open_get("/api/soul").await;
    assert_eq!(fresh["enabled"], true);
    assert_eq!(fresh["loaded"], false);
    assert_eq!(fresh["unavailable_reason"], "missing");
    assert_eq!(fresh["truncated"], false);
    let skills = s.home.join("skills");
    std::fs::create_dir_all(skills.join("custom")).unwrap();
    std::fs::create_dir_all(skills.join("coding")).unwrap();
    std::fs::write(
        skills.join("custom/SKILL.md"),
        "---\nname: coding\n---\nNOT_LOADED_MARKER",
    )
    .unwrap();
    std::fs::write(
        skills.join("coding/SKILL.md"),
        "---\nname: renamed\n---\nACTUAL_DISCIPLINE_MARKER",
    )
    .unwrap();
    std::fs::write(s.home.join("soul.md"), "PERSONA_MARKER").unwrap();
    let (_, inventory) = s.open_get("/api/skills").await;
    let rows = inventory["skills"].as_array().unwrap();
    assert_eq!(rows.iter().find(|r| r["id"] == "custom").unwrap()["role"], "repo");
    assert_eq!(rows.iter().find(|r| r["id"] == "coding").unwrap()["role"], "repo");
    assert!(rows.iter().all(|r| r["invoked"] == false));
    s.post_json("/api/chat", json!({"message":"test"})).await;
    let req = model.last_request().unwrap();
    let prompt = req["messages"][0]["content"].as_str().unwrap();
    assert!(
        !prompt.contains("ACTUAL_DISCIPLINE_MARKER"),
        "even an existing coding skill is opt-in"
    );
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    assert_eq!(
        s.post_json(&format!("/api/sessions/{sid}/skills"), json!({"ids":["coding"]}))
            .await
            .0,
        200
    );
    let (_, preview) = s.post_json("/api/prompt/preview", json!({"session_id":sid})).await;
    s.post_json(
        "/api/chat",
        json!({"message":"Discuss the supplied context", "session_id":sid}),
    )
    .await;
    let selected = model.last_request().unwrap();
    assert_eq!(selected["messages"][0]["content"], preview["prompt"]);
    assert_eq!(
        preview["selected_skill_sections"][0]["chars"],
        "ACTUAL_DISCIPLINE_MARKER".len()
    );
    assert_eq!(
        preview["selected_skill_sections"][0]["sha256"],
        cgagentharness::common::sha256_hex("ACTUAL_DISCIPLINE_MARKER")
    );
    assert!(preview["prompt"].as_str().unwrap().contains("ACTUAL_DISCIPLINE_MARKER"));
    assert!(!preview["prompt"].as_str().unwrap().contains("NOT_LOADED_MARKER"));
    s.post_json(&format!("/api/sessions/{sid}/skills"), json!({"ids":[]}))
        .await;
    s.post_json(
        "/api/chat",
        json!({"message":"Continue general conversation", "session_id":sid}),
    )
    .await;
    assert!(!model.last_request().unwrap()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("ACTUAL_DISCIPLINE_MARKER"));
    assert!(prompt.contains("PERSONA_MARKER"));
    assert!(!prompt.contains("NOT_LOADED_MARKER"));
    assert!(!prompt.contains("name: renamed"));
    std::fs::write(s.home.join("soul.md"), "   ").unwrap();
    assert_eq!(s.open_get("/api/soul").await.1["unavailable_reason"], "empty");
    std::fs::remove_file(s.home.join("soul.md")).unwrap();
    std::fs::create_dir(s.home.join("soul.md")).unwrap();
    assert_eq!(s.open_get("/api/soul").await.1["unavailable_reason"], "unreadable");
}

#[cfg(unix)]
#[tokio::test]
async fn soul_prompt_read_cannot_escape_the_home_through_a_symlink() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("outside.md");
    std::fs::write(&secret, "OUTSIDE_HOME_MARKER").unwrap();
    assert!(!s.home.join("soul.md").exists());
    std::os::unix::fs::symlink(&secret, s.home.join("soul.md")).unwrap();
    let (_, status) = s.open_get("/api/soul").await;
    assert_eq!(status["loaded"], false);
    assert_eq!(status["unavailable_reason"], "unreadable");
    s.post_json("/api/chat", json!({"message":"Check containment"})).await;
    assert!(!model.last_request().unwrap()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("OUTSIDE_HOME_MARKER"));
}

#[tokio::test]
async fn upstream_error_body_never_reaches_debug_logs() {
    let log = tempfile::NamedTempFile::new().unwrap();
    let writer = log.reopen().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .without_time()
        .with_writer(move || writer.try_clone().unwrap())
        .finish();
    // Capture spawned HTTP tasks as well as the calling test thread.
    tracing::subscriber::set_global_default(subscriber).unwrap();
    tracing::debug!("DEBUG_CAPTURE_ACTIVE");
    let model = start_mock_model().await;
    model.set_reply(json!({"__status": 401}));
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, body) = s.post_json("/api/chat", json!({"message": "x"})).await;
    assert_eq!(status, 502);
    assert!(message(&body).contains("HTTP 401"));
    let logged = std::fs::read_to_string(log.path()).unwrap();
    assert!(logged.contains("DEBUG_CAPTURE_ACTIVE"), "debug capture must be active");
    assert!(logged.contains("harness chat upstream HTTP 401"));
    assert!(
        !logged.contains(r#"{"error":"x"}"#),
        "upstream error body leaked into debug logs"
    );
}

#[tokio::test]
async fn upstream_error_headers_release_chat_without_waiting_for_the_body() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move {
        // The Ollama backend reads `/api/show` before the chat request.
        let mut stream = loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 8192];
            let read = stream.read(&mut request).await.unwrap();
            assert!(read > 0);
            if !request[..read].starts_with(b"POST /api/show ") {
                break stream;
            }
            let show = br#"{"details":{"family":"mock"}}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                show.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(show).await.unwrap();
        };
        stream
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 1000000\r\n\r\n")
            .await
            .unwrap();
        // Deliberately never send the advertised body or close the connection.
        std::future::pending::<()>().await;
    });
    let s = spawn_server(&base, ServerOptions::default()).await;
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        s.post_json("/api/chat", json!({"message": "x"})),
    )
    .await;
    upstream.abort();
    s.state.chat.abort_in_flight();
    let (status, body) = response.expect("known HTTP error must not wait for its body");
    assert_eq!(status, 502);
    assert_eq!(code(&body), "HARNESS_LLM_ERROR");
    assert!(message(&body).contains("HTTP 503"));
    assert!(!s.state.generation_gate.is_held());
}

#[tokio::test]
async fn clear_session_history_requires_intent_and_cannot_be_resurrected() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (_, chat) = s.post_json("/api/chat", json!({"message":"private fixture"})).await;
    let id = chat["session_id"].as_str().unwrap();
    let sessions = s.home.join("sessions");
    std::fs::write(sessions.join("ffffffffffff.json"), "corrupt private fixture").unwrap();
    std::fs::write(sessions.join(".staged.fixture.tmp"), "interrupted private write").unwrap();
    std::fs::write(sessions.join("keep.txt"), "unrelated").unwrap();
    s.post_json("/api/memory/add", json!({"text":"keep note"})).await;
    let intent = json!({"confirm":true,"reason":"Clear disposable test history"});
    let unguarded = s
        .client
        .post(s.url("/api/sessions/clear"))
        .json(&intent)
        .send()
        .await
        .unwrap();
    assert!(matches!(unguarded.status().as_u16(), 401 | 403));
    for body in [
        json!({}),
        json!({"reason":"test"}),
        json!({"confirm":false,"reason":"test"}),
        json!({"confirm":true,"reason":" "}),
        json!({"confirm":true,"reason":"\u{200B}\u{FEFF}"}),
        json!({"confirm":"true","reason":"test"}),
    ] {
        assert_eq!(s.post_json("/api/sessions/clear", body).await.0, 422);
        assert!(s.state.store.for_owner("local").get(id).is_ok());
    }
    assert_eq!(s.post_json("/api/sessions/clear", intent.clone()).await.0, 200);
    assert!(s.state.store.for_owner("local").list().is_empty());
    assert!(!sessions.join(format!("{id}.json")).exists());
    // The six refused bodies above cleared nothing and logged nothing. The
    // clear is recorded by count; its reason is required but never kept.
    let audit = s.audit_log();
    let cleared: Vec<serde_json::Value> = audit
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|v| v["event"] == "sessions_cleared")
        .collect();
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0]["owner_id"], "local");
    assert_eq!(cleared[0]["deleted_sessions"], 1);
    assert_eq!(cleared[0]["delete_derived_episodes"], false);
    assert_eq!(cleared[0]["reason_chars"], 29);
    assert!(!audit.contains("disposable test history"));
    // Unknown ownership cannot authorize destructive cleanup of corrupt or staged data.
    assert!(sessions.join("ffffffffffff.json").exists());
    assert!(sessions.join(".staged.fixture.tmp").exists());
    assert_eq!(std::fs::read_to_string(sessions.join("keep.txt")).unwrap(), "unrelated");
    assert_eq!(s.get_json("/api/memory").await.1["count"], 1);
    assert_eq!(s.open_get("/api/status").await.1["total_tokens"], 0);
    assert!(s
        .state
        .store
        .for_owner("local")
        .record_exchange(id, "late", "late", "fixture", &Default::default(), &[])
        .is_err());
    assert!(s.state.store.for_owner("local").rename(id, Some("late"), None).is_err());
    assert!(s.state.store.for_owner("local").list().is_empty());
    assert_eq!(s.post_json("/api/sessions/clear", intent).await.0, 200);
    assert_eq!(s.post_json("/api/sessions", json!({})).await.0, 201);
}

/// Ollama drops the oldest text of an oversized prompt without an error. A turn
/// that projects past the window `/api/ps` reports for the model carries a
/// `context_window` warning; one that fits carries none.
#[tokio::test]
async fn chat_warns_when_the_turn_exceeds_the_loaded_ollama_window() {
    let window = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(2048));
    let reported = window.clone();
    let app = common::ollama_router()
        .route(
            "/v1/chat/completions",
            axum::routing::post(|| async { axum::Json(common::ok_reply("pong", 10, 2)) }),
        )
        .route(
            "/api/ps",
            axum::routing::get(move || {
                let reported = reported.clone();
                async move {
                    let n = reported.load(std::sync::atomic::Ordering::SeqCst);
                    axum::Json(
                        serde_json::json!({"models":[{"name":"mock-model","model":"mock-model","context_length":n}]}),
                    )
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        common::ServerOptions::default()
            .with("models.local_llm.model", "mock-model")
            .with("models.local_llm.inventory.refresh_sec", "1"),
    )
    .await;
    let (status, small) = s
        .post_json("/api/chat", serde_json::json!({"message":"hello","model":"mock-model"}))
        .await;
    assert_eq!(status, 200, "{small}");
    assert_eq!(small["context_window"]["window_tokens"], 2048, "{small}");
    assert!(
        small["context_window"]["projected_tokens"].as_u64().unwrap() > 2048,
        "{small}"
    );
    assert!(
        small["context_window"]["message"]
            .as_str()
            .unwrap()
            .contains("OLLAMA_CONTEXT_LENGTH")
            && small["context_window"]["message"].as_str().unwrap().contains("num_ctx"),
        "{small}"
    );
    window.store(32768, std::sync::atomic::Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, large) = s
        .post_json(
            "/api/chat",
            serde_json::json!({"message":"hello","model":"mock-model","session_id":small["session_id"]}),
        )
        .await;
    assert_eq!(status, 200, "{large}");
    assert!(large["context_window"].is_null(), "{large}");
    task.abort();
}

/// The window check uses the calibration this turn's own usage produced: a first
/// turn that tokenizes denser than bytes/4 warns on that turn, not the next one.
#[tokio::test]
async fn window_warning_uses_this_turns_calibration() {
    let window = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
    let reported = window.clone();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = common::ollama_router()
        .route(
            "/v1/chat/completions",
            axum::routing::post(move || {
                // The first reply reports few prompt tokens (ratio 1); later ones
                // report far more than the estimate (ratio clamped to 3).
                let dense = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0;
                async move { axum::Json(common::ok_reply("pong", if dense { 1_000_000 } else { 10 }, 2)) }
            }),
        )
        .route(
            "/api/ps",
            axum::routing::get(move || {
                let n = reported.load(std::sync::atomic::Ordering::SeqCst);
                async move { axum::Json(serde_json::json!({"models":[{"name":"mock-model","context_length":n}]})) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        common::ServerOptions::default()
            .with("models.local_llm.model", "mock-model")
            .with("models.local_llm.inventory.refresh_sec", "1"),
    )
    .await;
    let body = serde_json::json!({"message":"hello","model":"mock-model"});
    let (status, plain) = s.post_json("/api/chat", body.clone()).await;
    assert_eq!(status, 200, "{plain}");
    let base = plain["context_window"]["projected_tokens"].as_u64().unwrap();
    window.store(base + 64, std::sync::atomic::Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    // A new session, so the only calibration is the one this turn produces.
    let (status, dense) = s.post_json("/api/chat", body).await;
    assert_eq!(status, 200, "{dense}");
    assert_eq!(dense["context_window"]["window_tokens"], base + 64, "{dense}");
    task.abort();
}

/// A failed `/api/ps` read is cached like a good one: an endpoint without it is
/// not probed again, up to the inventory timeout, on every turn.
#[tokio::test]
async fn chat_caches_a_failed_loaded_window_read() {
    let probes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = probes.clone();
    let app = common::ollama_router()
        .route(
            "/v1/chat/completions",
            axum::routing::post(|| async { axum::Json(common::ok_reply("pong", 10, 2)) }),
        )
        .route(
            "/api/ps",
            axum::routing::get(move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { axum::http::StatusCode::NOT_FOUND }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        common::ServerOptions::default().with("models.local_llm.model", "mock-model"),
    )
    .await;
    for _ in 0..2 {
        let (status, reply) = s
            .post_json("/api/chat", serde_json::json!({"message":"hello","model":"mock-model"}))
            .await;
        assert_eq!(status, 200, "{reply}");
        assert!(reply["context_window"].is_null(), "{reply}");
    }
    assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 1);
    task.abort();
}

async fn listed_sessions(s: &TestServer) -> usize {
    let (status, listed) = s.get_json("/api/sessions").await;
    assert_eq!(status, 200, "{listed}");
    listed["sessions"].as_array().unwrap().len()
}

/// The unanswered session is removed on the blocking pool after the refusal
/// returns, so wait a bounded time for the listing to show it gone.
async fn sessions_once_settled(s: &TestServer, want: usize) -> usize {
    for _ in 0..100 {
        let listed = listed_sessions(s).await;
        if listed == want {
            return listed;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    listed_sessions(s).await
}

/// A chat without a session id creates its session before the turn can still be
/// refused, and the console keeps the draft and sends the retry as another new
/// chat. So a refusal after that point must leave no empty session behind:
/// neither one inside the turn (prompt too large) nor one before the model is
/// claimed (a memory suggestion that does not let go in time).
#[tokio::test]
async fn a_refused_new_chat_leaves_no_empty_session() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("models.local_llm.provider", "lmstudio")
            .with("models.local_llm.max_tokens", "12952"),
    )
    .await;
    s.seed_default_soul();
    let (status, body) = s.post_json("/api/chat", json!({"message": "x".repeat(400)})).await;
    assert_eq!((status, code(&body).as_str()), (422, "CHAT_PROMPT_TOO_LARGE"), "{body}");
    assert_eq!(sessions_once_settled(&s, 0).await, 0, "prompt too large");

    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let gate = s
        .state
        .generation_gate
        .claim(cgagentharness::server::structured_memory_suggest::GATE_OWNER)
        .unwrap();
    let (status, body) = s.post_json("/api/chat", json!({"message": "hello"})).await;
    assert_eq!((status, code(&body).as_str()), (409, "CHAT_BUSY"), "{body}");
    assert_eq!(sessions_once_settled(&s, 0).await, 0, "a suggestion that did not yield");
    drop(gate);
    // The cleanup keeps what a turn saved: a new chat that answers stays listed.
    let (status, body) = s.post_json("/api/chat", json!({"message": "hello"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(listed_sessions(&s).await, 1);
}
