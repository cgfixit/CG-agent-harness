//! Spend ledger: shipped parse/append/rollup on the real chat path.

mod common;

use common::*;
use serde_json::{json, Value};

#[tokio::test]
async fn session_tallies_are_independent_of_each_other_and_the_spend_ledger() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (_, a) = s.post_json("/api/sessions", json!({"title":"A"})).await;
    let (_, b) = s.post_json("/api/sessions", json!({"title":"B"})).await;
    assert_eq!(a["tokens"]["total"], 0);
    assert_eq!(b["tokens"]["total"], 0);
    let ledger = s.home.join("logs/spend.jsonl");
    assert!(!ledger.exists(), "creating sessions is not inference");
    for (session, input, output, total) in [(&a, 11, 3, 14), (&b, 20, 5, 25), (&a, 7, 2, 23)] {
        model.set_reply(ok_reply("synthetic reply", input, output));
        let (status, reply) = s
            .post_json(
                "/api/chat",
                json!({"session_id":session["session_id"],"message":"test"}),
            )
            .await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["tally"]["total"], total);
    }
    let before = std::fs::read(&ledger).unwrap();
    for (session, total, exchanges) in [(&a, 23, 2), (&b, 25, 1)] {
        let (_, saved) = s
            .get_json(&format!("/api/sessions/{}", session["session_id"].as_str().unwrap()))
            .await;
        assert_eq!(saved["tokens"]["total"], total);
        assert_eq!(saved["tokens"]["exchanges"], exchanges);
    }
    let (_, fresh) = s.post_json("/api/sessions", json!({})).await;
    assert_eq!(fresh["tokens"]["total"], 0);
    assert_eq!(s.get_json("/api/status").await.1["total_tokens"], 48);
    let summary = s.get_json("/api/spend/summary").await.1;
    assert_eq!(summary["rows"], 3);
    // Summed over days: three turns that straddle midnight UTC fill two rows.
    let total = |field: &str| -> u64 {
        let days = summary["days"].as_array().unwrap();
        days.iter().map(|day| day[field].as_u64().unwrap()).sum()
    };
    assert_eq!((total("input_tokens"), total("output_tokens")), (38, 10), "{summary}");
    assert_eq!(
        std::fs::read(&ledger).unwrap(),
        before,
        "session navigation cannot rewrite spend"
    );

    // A billed failure belongs in Spend, not a successfully saved exchange.
    model.set_reply(ok_reply("", 4, 1));
    let (status, _) = s
        .post_json(
            "/api/chat",
            json!({"session_id":a["session_id"],"message":"empty response"}),
        )
        .await;
    assert_eq!(status, 502);
    let (_, saved) = s
        .get_json(&format!("/api/sessions/{}", a["session_id"].as_str().unwrap()))
        .await;
    assert_eq!(saved["tokens"]["total"], 23);
    assert_eq!(s.get_json("/api/spend/summary").await.1["rows"], 4);
    let after = std::fs::read(&ledger).unwrap();
    assert!(after.starts_with(&before), "the ledger must remain append-only");
    let last: Value = serde_json::from_str(std::str::from_utf8(&after).unwrap().lines().last().unwrap()).unwrap();
    assert_eq!(last["outcome"], "failed_after_billing");
}

#[tokio::test]
async fn local_chat_appends_unpriced_usage_without_prompt_or_key() {
    let model = start_mock_model().await;
    model.set_reply(ok_reply("pong", 11, 3));
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let secret = "SECRET_PROMPT_ledger_xyz";
    let (status, body) = s.post_json("/api/chat", json!({"message": secret})).await;
    assert_eq!(status, 200, "{body}");
    let path = s.home.join("logs/spend.jsonl");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains(secret));
    assert!(!text.contains(&s.api_key));
    assert!(!text.contains("\"usd\""));
    let row: Value = serde_json::from_str(text.trim().lines().next().unwrap()).unwrap();
    assert_eq!(row["provider"], "local");
    assert_eq!(row["source"], "chat");
    assert_eq!(row["input_tokens"], 11);
    assert_eq!(row["output_tokens"], 3);
    assert_eq!(row["usage_missing"], false);
    let (status, summary) = s.get_json("/api/spend/summary").await;
    assert_eq!(status, 200, "{summary}");
    assert_eq!(summary["rows"], 1);
    let day = &summary["days"][0];
    assert_eq!(day["provider"], "local");
    assert!(day["estimate"]["usd"].is_null());
    assert_eq!(day["estimate"]["usd_source"], "local_unpriced");
    let reread = cgagentharness::llm::spend::summarize_file(&path);
    assert_eq!(reread["rows"], 1);
}

#[tokio::test]
async fn missing_local_usage_marks_usage_missing() {
    let model = start_mock_model().await;
    model.set_reply(json!({
        "model": "mock-model",
        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "ok"}}],
        "usage": {}
    }));
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, body) = s.post_json("/api/chat", json!({"message": "hello"})).await;
    assert_eq!(status, 200, "{body}");
    let text = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
    let row: Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(row["usage_missing"], true);
    assert!(row["input_tokens"].is_null());
}

#[tokio::test]
async fn spend_summary_is_csrf_guarded() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, body) = s.open_get("/api/spend/summary").await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(code(&body), "CSRF_TOKEN_INVALID", "{body}");
}

#[tokio::test]
async fn prediction_is_guarded_bounded_and_never_sends_local_or_attached_context() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let response = s
        .client
        .post(format!("{}/api/spend/predict", s.base))
        .json(&json!({"message":"private"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let (status, body) = s.post_json("/api/spend/predict", json!({"message":"private"})).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["detail"]["code"], "SPEND_LOCAL_UNPRICED");
    for body in [
        json!({"message":" "}),
        json!({"message":"x".repeat(32769)}),
        json!({"message":"private","attachment_ids":[]}),
        json!({"message":"private","selected_facts":[]}),
    ] {
        assert_eq!(s.post_json("/api/spend/predict", body).await.0, 422);
    }
    assert!(!s.home.join("logs/spend.jsonl").exists());
}

#[test]
fn summary_distinguishes_empty_corrupt_unreadable_and_oversized_generations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spend.jsonl");
    let summarize = || cgagentharness::llm::spend::summarize_file(&path);
    assert_eq!(summarize()["complete"], true);
    let good = json!({"provider":"local","model":"fixture","timestamp":"2026-09-20T00:00:00Z","input_tokens":4,"output_tokens":2});
    std::fs::write(&path, format!("{good}\nnot-json\nnull\n{{}}\n")).unwrap();
    let partial = summarize();
    assert_eq!(partial["complete"], false);
    assert_eq!(partial["rows"], 1);
    assert_eq!(partial["skipped_rows"], 3);
    assert_eq!(partial["days"][0]["input_tokens"], 4);
    std::fs::rename(&path, path.with_file_name("spend.jsonl.1")).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_eq!(summarize()["files"][0]["status"], "unreadable");
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, [0xff]).unwrap();
    assert_eq!(summarize()["files"][0]["status"], "invalid_utf8");
    let f = std::fs::File::create(&path).unwrap();
    f.set_len(16 * 1024 * 1024 + 1).unwrap();
    assert_eq!(summarize()["files"][0]["status"], "too_large");
    std::fs::write(&path, format!("{good}\n")).unwrap();
    std::fs::write(path.with_file_name("spend.jsonl.1"), format!("{good}\n")).unwrap();
    assert_eq!(summarize()["complete"], true);
    assert_eq!(summarize()["rows"], 2);
}

#[tokio::test]
async fn rejected_local_replies_record_usage_once_without_saving_an_exchange() {
    let model = start_mock_model().await;
    for web in [false, true] {
        let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
        assert_eq!(s.post_json("/api/web", json!({"enabled":web})).await.0, 200);
        let (_, session) = s.post_json("/api/sessions", json!({})).await;
        let id = session["session_id"].as_str().unwrap();
        for (index, (content, finish, usage)) in [
            (
                json!("REJECTED_TEXT"),
                "length",
                json!({"prompt_tokens":11,"completion_tokens":3}),
            ),
            (json!(null), "stop", json!({"prompt_tokens":12,"completion_tokens":4})),
            (json!(""), "stop", json!({"prompt_tokens":13,"completion_tokens":5})),
            (
                json!("<think>PRIVATE_REASONING</think>"),
                "stop",
                json!({"prompt_tokens":14,"completion_tokens":6}),
            ),
            (json!(""), "stop", json!({"prompt_tokens":15})),
            (json!(""), "stop", json!({"completion_tokens":7})),
            (
                json!("<think>PRIVATE_REASONING</think>"),
                "stop",
                json!({"prompt_tokens":15}),
            ),
            (
                json!("<think>PRIVATE_REASONING</think>"),
                "stop",
                json!({"completion_tokens":7}),
            ),
            (
                json!(""),
                "stop",
                json!({"prompt_tokens":"99","completion_tokens":"99"}),
            ),
            (json!("REJECTED_TEXT"), "length", json!({"prompt_tokens":15})),
            (json!("REJECTED_TEXT"), "length", json!({"completion_tokens":7})),
            (
                json!("REJECTED_TEXT"),
                "length",
                json!({"prompt_tokens":"99","completion_tokens":"99"}),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            model.set_reply(json!({"model":"served-local-model","choices":[{"finish_reason":finish,"message":{"content":content}}],"usage":usage}));
            let (status, reply) = s
                .post_json("/api/chat", json!({"session_id":id,"message":"PRIVATE_PROMPT"}))
                .await;
            assert_eq!(status, 502, "{reply}");
            s.state.audit.flush_async().await;
            let text = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
            let rows: Vec<Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
            assert_eq!(rows.len(), index + 1, "one row per rejected logical turn");
            let row = rows.last().unwrap();
            assert_eq!(row["outcome"], "failed_after_billing");
            // A truncated tool-offering reply is not asked again, so web mode bills one request too.
            for (source, dest) in [
                ("prompt_tokens", "input_tokens"),
                ("completion_tokens", "output_tokens"),
            ] {
                let expected = usage[source].as_u64();
                assert_eq!(row[dest].as_u64(), expected, "{row}");
                assert_eq!(reply["detail"]["details"][source].as_u64(), expected, "{reply}");
            }
            assert_eq!(
                row["usage_missing"],
                !usage["prompt_tokens"].is_number() || !usage["completion_tokens"].is_number()
            );
            if web && (finish == "length" || !content.is_string()) {
                assert_eq!(
                    reply["detail"]["details"]["known_completion_tokens"].as_u64(),
                    Some(usage["completion_tokens"].as_u64().unwrap_or(0))
                );
            }
            for private in ["PRIVATE_PROMPT", "REJECTED_TEXT", "PRIVATE_REASONING", &s.api_key] {
                assert!(!text.contains(private), "ledger contains private content");
            }
            let (_, saved) = s.get_json(&format!("/api/sessions/{id}")).await;
            assert_eq!(saved["tokens"]["exchanges"], 0);
            assert_eq!(saved["tokens"]["total"], 0);
            assert_eq!(saved["messages"], json!([]));
            if finish == "stop" && content.is_string() {
                assert_eq!(
                    row["model"], "served-local-model",
                    "empty replies retain the parsed model"
                );
            }
        }
    }
}

/// Both replies were metered, so the refused turn records both outputs. The
/// prompt count is the first request's, as it is when the retry succeeds.
#[tokio::test]
async fn a_twice_leaked_local_reply_records_both_metered_outputs() {
    let model = start_mock_model().await;
    for web in [false, true] {
        let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
        assert_eq!(s.post_json("/api/web", json!({"enabled":web})).await.0, 200);
        model.set_reply(ok_reply("Thinking process: PRIVATE_REASONING", 14, 6));
        let before = model.requests.lock().unwrap().len();
        let (status, reply) = s.post_json("/api/chat", json!({"message":"PRIVATE_PROMPT"})).await;
        assert_eq!(status, 502, "{reply}");
        assert_eq!(reply["detail"]["details"]["think_leak"], true);
        assert_eq!(model.requests.lock().unwrap().len(), before + 2);
        s.state.audit.flush_async().await;
        let text = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).expect("the row is on disk");
        assert_eq!(text.lines().count(), 1, "one row per refused turn");
        let row: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(row["outcome"], "failed_after_billing");
        assert_eq!(row["input_tokens"], 14);
        assert_eq!(row["output_tokens"], 12);
        assert!(!text.contains("PRIVATE_"), "ledger contains private content");
    }
}

#[tokio::test]
async fn local_upstream_http_error_does_not_invent_spend() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let app = common::ollama_router().route(
            "/v1/chat/completions",
            axum::routing::post(|| async { axum::http::StatusCode::BAD_GATEWAY }),
        );
        axum::serve(listener, app).await.unwrap();
    });
    let s = spawn_server(&format!("http://{address}/v1"), ServerOptions::default()).await; // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
    let (status, reply) = s.post_json("/api/chat", json!({"message":"private"})).await;
    assert_eq!(status, 502, "{reply}");
    assert_eq!(code(&reply), "HARNESS_LLM_ERROR");
    s.state.audit.flush_async().await;
    assert!(!s.home.join("logs/spend.jsonl").exists());
    task.abort();
}

/// Another process may hold the ledger's lease. A failed turn waits for it on
/// the blocking pool, as a finished one does: here the async thread stays free,
/// so this test can release the lease and the row is still written.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_turns_spend_row_waits_off_the_async_thread() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default().with("logging.audit_lease_wait_ms", "2000"),
    )
    .await;
    model.set_reply(ok_reply("", 4, 1));
    std::fs::create_dir_all(s.home.join("logs")).unwrap();
    let lock = s.home.join("logs/spend.jsonl.lock");
    let lease = cgagentharness::common::file_lease::FileLease::acquire(&lock, true).unwrap();
    let release = async {
        eventually("the model call", || !model.requests.lock().unwrap().is_empty()).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(lease);
    };
    let ((status, reply), ()) = tokio::join!(s.post_json("/api/chat", json!({"message":"empty"})), release);
    assert_eq!(status, 502, "{reply}");
    let ledger = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).expect("the row is on disk");
    assert_eq!(ledger.matches("failed_after_billing").count(), 1);
}
