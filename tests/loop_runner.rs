//! Server-side `/loop` runner: config exposure, start/status/stop round-trip,
//! unlimited-turn behavior, validation refusals, owner binding and per-turn
//! account revalidation.

mod common;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use axum::routing::post;
use axum::Json;
use common::{code, ok_reply, shipped_u64, spawn_server, start_mock_model, ServerOptions};
use serde_json::{json, Value};

/// A mock OpenAI-compatible endpoint whose completion text increments per
/// request ("step 1", "step 2", ...), with reported usage.
async fn start_counting_mock() -> (String, std::sync::Arc<std::sync::atomic::AtomicU64>) {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    let count = Arc::new(AtomicU64::new(0));
    let c2 = count.clone();
    let app = common::ollama_router().route(
        "/v1/chat/completions",
        axum::routing::post(move |_body: axum::Json<Value>| {
            let c2 = c2.clone();
            async move {
                let n = c2.fetch_add(1, Ordering::SeqCst) + 1;
                (
                    axum::http::StatusCode::OK,
                    axum::Json(ok_reply(&format!("step {n}"), 10, 2)),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://127.0.0.1:{}/v1", addr.port()), count) // DevSkim: ignore DS137138,DS162092 because this test-only model has no credentials and binds only to loopback.
}

async fn session_with_goal(s: &common::TestServer) -> String {
    let (_, created) = s.post_json("/api/sessions", json!({"title": "loop"})).await;
    let sid = created["session_id"].as_str().unwrap().to_string();
    let (status, goal) = s
        .post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal": "ship it"}))
        .await;
    assert_eq!(status, 200);
    assert_eq!(goal["goal"], "ship it");
    sid
}

async fn wait_for<F>(s: &common::TestServer, run_id: &str, what: &str, mut ready: F) -> Value
where
    F: FnMut(&Value) -> bool,
{
    for _ in 0..200 {
        let run = loop_status(s, run_id).await;
        if ready(&run) {
            return run;
        }
        if run["state"]
            .as_str()
            .is_some_and(|st| ["stopped", "failed", "done"].contains(&st))
            && !ready(&run)
        {
            panic!("run reached terminal state while waiting for {what}: {run}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn loop_status(s: &common::TestServer, run_id: &str) -> Value {
    let (status, body) = s.get_json(&format!("/api/loop/status?run_id={run_id}")).await;
    assert_eq!(status, 200, "{body}");
    body["run"].clone()
}

/// Pause the read made after inference, rather than guessing when to cancel.
async fn window_check_fixture() -> (
    common::TestServer,
    std::sync::Arc<tokio::sync::Notify>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let checking = std::sync::Arc::new(tokio::sync::Notify::new());
    let signal = checking.clone();
    let inferred = Arc::new(AtomicBool::new(false));
    let completed = inferred.clone();
    let first_check = Arc::new(AtomicBool::new(true));
    let app = common::ollama_router()
        .route(
            "/v1/chat/completions",
            axum::routing::post(move || {
                completed.store(true, Ordering::SeqCst);
                async { axum::Json(ok_reply("private completed answer", 100, 220)) }
            }),
        )
        .route(
            "/api/ps",
            axum::routing::get(move || {
                let signal = signal.clone();
                let inferred = inferred.clone();
                let first_check = first_check.clone();
                async move {
                    assert!(inferred.load(Ordering::SeqCst), "window read must follow inference");
                    if first_check.swap(false, Ordering::SeqCst) {
                        signal.notify_one();
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    }
                    axum::Json(json!({"models":[]}))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture binds only an ephemeral loopback port.
    let addr = listener.local_addr().unwrap();
    let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = spawn_server(
        &format!("http://{addr}/v1"), // DevSkim: ignore DS137138 because this synthetic model uses no credentials and binds only to loopback.
        ServerOptions::default().with("models.local_llm.model", "mock-model"),
    )
    .await;
    (s, checking, mock)
}

async fn assert_cancelled_spend(s: &common::TestServer, sid: &str, source: &str) {
    s.state.audit.flush_async().await;
    let ledger = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
    let rows: Vec<Value> = ledger.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(rows.len(), 1, "{ledger}");
    assert_eq!(rows[0]["source"], source);
    assert_eq!(rows[0]["input_tokens"], 100);
    assert_eq!(rows[0]["output_tokens"], 220);
    assert_eq!(rows[0]["outcome"], "failed_after_billing", "{ledger}");
    for private in ["private completed answer", "private request", &s.api_key] {
        assert!(!ledger.contains(private));
    }
    assert_eq!(s.state.store.for_owner("local").get(sid).unwrap().tally.exchanges, 0);
    assert!(!s.state.generation_gate.is_held());
    assert!(s.state.loop_inflight.lock().unwrap().is_empty());
}

#[tokio::test]
async fn late_cancellation_preserves_chat_and_loop_usage() {
    for web in [true, false] {
        for loop_turn in [false, true] {
            let (s, checking, mock) = window_check_fixture().await;
            assert_eq!(s.post_json("/api/web", json!({"enabled":web})).await.0, 200);
            let sid = session_with_goal(&s).await;
            let read = s.post_json(
                "/api/chat",
                json!({
                    "message":"private request", "session_id":sid, "loop":loop_turn
                }),
            );
            let cancel = async {
                checking.notified().await;
                assert_eq!(s.post_json("/api/chat/cancel", json!({})).await.0, 200);
            };
            let ((status, reply), ()) =
                tokio::time::timeout(std::time::Duration::from_secs(5), async { tokio::join!(read, cancel) })
                    .await
                    .expect("cancel must not wait for the window read");
            assert_eq!(status, 502, "{reply}");
            assert_eq!(code(&reply), "WEB_CANCELLED");
            assert_cancelled_spend(&s, &sid, if loop_turn { "loop" } else { "chat" }).await;
            assert_eq!(
                reply["detail"]["details"]["known_completion_tokens"], 220,
                "web={web}, loop={loop_turn}: {reply}"
            );
            let (status, recovery) = s
                .post_json("/api/chat", json!({"message":"recovery", "session_id":sid}))
                .await;
            assert_eq!(status, 200, "{recovery}");
            s.state.audit.flush_async().await;
            let ledger = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
            assert_eq!(
                ledger.lines().count(),
                2,
                "recovery must add only its own row: {ledger}"
            );
            assert_eq!(s.state.store.for_owner("local").get(&sid).unwrap().tally.exchanges, 1);
            mock.abort();
        }
    }
}

#[tokio::test]
async fn dropping_chat_handler_preserves_completed_usage() {
    for loop_turn in [false, true] {
        let (s, checking, mock) = window_check_fixture().await;
        let sid = session_with_goal(&s).await;
        // HTTP/2 RST_STREAM drops a pending handler instead of calling /chat/cancel.
        let chat = tokio::spawn(cgagentharness::server::routes::core::chat(
            axum::extract::State(s.state.clone()),
            axum::extract::ConnectInfo(s.addr),
            None,
            axum::http::HeaderMap::new(),
            cgagentharness::server::schemas::ValidJson(
                serde_json::from_value(json!({"message":"private request", "session_id":sid, "loop":loop_turn}))
                    .unwrap(),
            ),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), checking.notified())
            .await
            .unwrap();
        assert_eq!(
            s.state.loop_inflight.lock().unwrap().is_empty(),
            !loop_turn,
            "the handler keeps its loop claim while checking the completed reply's context window"
        );
        chat.abort();
        assert!(chat.await.expect_err("handler was dropped").is_cancelled());
        assert_cancelled_spend(&s, &sid, if loop_turn { "loop" } else { "chat" }).await;
        mock.abort();
    }
}

#[tokio::test]
async fn late_cancellation_counts_toward_detached_loop_budget() {
    let (s, checking, mock) = window_check_fixture().await;
    let sid = session_with_goal(&s).await;
    let (status, body) = s
        .post_json(
            "/api/loop/start",
            json!({
                "session_id":sid,"max_turns":3,"max_total_completion_tokens":200,"max_failures":3,"cooldown_ms":0
            }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let run_id = body["run"]["run_id"].as_str().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), checking.notified())
        .await
        .unwrap();
    assert_eq!(s.post_json("/api/chat/cancel", json!({})).await.0, 200);
    let run = wait_for(&s, run_id, "the cancelled turn's accounting", |run| {
        run["stats"]["consecutive_failures"].as_u64().unwrap_or(0) > 0
    })
    .await;
    assert_eq!(run["stats"]["total_completion_tokens"], 220, "{run}");
    let run = wait_for(&s, run_id, "cancelled inference exhausts the budget", |run| {
        run["state"] == "done" || run["state"] == "failed"
    })
    .await;
    assert_eq!(run["stats"]["turns_completed"], 0, "{run}");
    assert_eq!(run["stats"]["consecutive_failures"], 1, "{run}");
    assert_eq!(run["state"], "done", "{run}");
    assert_cancelled_spend(&s, &sid, "loop").await;
    mock.abort();
}

#[tokio::test]
async fn a_reply_that_cannot_be_stored_still_counts_toward_the_loop_budget() {
    let doomed: Arc<OnceLock<PathBuf>> = Arc::default();
    let target = doomed.clone();
    let app = common::ollama_router().route(
        "/v1/chat/completions",
        post(move || {
            let _ = std::fs::remove_file(target.get().unwrap());
            async { Json(ok_reply("completed answer", 100, 220)) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
    let addr = listener.local_addr().unwrap();
    let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = spawn_server(&format!("http://{addr}/v1"), ServerOptions::default()).await; // DevSkim: ignore DS137138 because this synthetic model uses no credentials and binds only to loopback.
    assert_eq!(s.post_json("/api/web", json!({"enabled":false})).await.0, 200);
    let sid = session_with_goal(&s).await;
    doomed.set(s.home.join("sessions").join(format!("{sid}.json"))).unwrap();
    let (status, body) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"max_turns":3,"max_total_completion_tokens":200,"max_failures":3,"cooldown_ms":0}),
        )
        .await;
    assert_eq!(status, 200, "the loop starts");
    let run_id = body["run"]["run_id"].as_str().unwrap();
    let run = wait_for(&s, run_id, "the unstored turn's budget stop", |run| {
        run["state"] == "done" || run["state"] == "failed"
    })
    .await;
    assert_eq!(run["stats"]["turns_completed"], 0, "{run}");
    assert_eq!(run["stats"]["total_completion_tokens"], 220, "{run}");
    assert_eq!(run["state"], "done", "{run}");
    mock.abort();
}

#[tokio::test]
async fn failed_loop_turn_counts_compaction_before_the_rejected_reply() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    for (finish, text, reported, expected) in [
        ("length", "unfinished", true, 240),
        ("stop", "", true, 240),
        ("length", "unfinished", false, 20),
        ("stop", "", false, 20),
    ] {
        let count = Arc::new(AtomicUsize::new(0));
        let calls = count.clone();
        let app = common::ollama_router().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                calls.fetch_add(1, Ordering::SeqCst);
                let summary = body["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .starts_with("Summarize this chat history");
                let mut reply = ok_reply(
                    if summary { "Earlier steps were reviewed." } else { text },
                    100,
                    if summary { 20 } else { 220 },
                );
                if !summary {
                    reply["choices"][0]["finish_reason"] = json!(finish);
                    if !reported {
                        reply["usage"].as_object_mut().unwrap().remove("completion_tokens");
                    }
                }
                async move { axum::Json(reply) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
        let addr = listener.local_addr().unwrap();
        let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let s = spawn_server(
            &format!("http://{addr}/v1"), // DevSkim: ignore DS137138 because this synthetic model uses no credentials and binds only to loopback.
            ServerOptions::default()
                .with("chat.compact_prompt_tokens", "4096")
                .with("chat.compact_keep_messages", "2")
                .with("api.harness_loop_rate_limit.max_tokens", "256"),
        )
        .await;
        assert_eq!(s.post_json("/api/web", json!({"enabled":false})).await.0, 200);
        let sid = session_with_goal(&s).await;
        for i in 0..6 {
            s.state
                .store
                .for_owner("local")
                .record_exchange(
                    &sid,
                    &format!("u{i} {}", "u".repeat(2000)),
                    &format!("a{i} {}", "a".repeat(2000)),
                    "fixture",
                    &cgagentharness::server::sessions::TokenTally::default(),
                    &[],
                )
                .unwrap();
        }
        let before = s.state.store.for_owner("local").get(&sid).unwrap().messages;
        let (status, body) = s.post_json("/api/loop/start", json!({
            "session_id":sid,"max_turns":3,"max_total_completion_tokens":expected - 10,"max_failures":3,"cooldown_ms":0
        })).await;
        assert_eq!(status, 200, "{body}");
        let run_id = body["run"]["run_id"].as_str().unwrap();
        let run = wait_for(&s, run_id, "the failed turn's budget stop", |run| {
            run["state"] == "done" || run["state"] == "failed"
        })
        .await;
        assert_eq!(count.load(Ordering::SeqCst), 2, "{finish}/{reported}: {run}");
        assert_eq!(run["stats"]["total_completion_tokens"], expected, "{run}");
        assert_eq!(run["stats"]["turns_completed"], 0);
        assert_eq!(run["stats"]["consecutive_failures"], 1);
        assert_eq!(run["state"], "done");
        assert_eq!(s.state.store.for_owner("local").get(&sid).unwrap().messages, before);
        mock.abort();
    }
}

/// The success twin of the test above: a turn whose reply is accepted charges
/// its compaction summary to the run budget too, as the session tally does.
#[tokio::test]
async fn successful_loop_turn_counts_compaction_in_the_run_budget() {
    let app = common::ollama_router().route(
        "/v1/chat/completions",
        axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            let summary = body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .starts_with("Summarize this chat history");
            axum::Json(if summary {
                ok_reply("Earlier steps were reviewed.", 100, 20)
            } else {
                ok_reply("progress", 100, 220)
            })
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
    let addr = listener.local_addr().unwrap();
    let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = spawn_server(
        &format!("http://{addr}/v1"), // DevSkim: ignore DS137138 because this synthetic model uses no credentials and binds only to loopback.
        ServerOptions::default()
            .with("chat.compact_prompt_tokens", "4096")
            .with("chat.compact_keep_messages", "2")
            .with("api.harness_loop_rate_limit.max_tokens", "256"),
    )
    .await;
    assert_eq!(s.post_json("/api/web", json!({"enabled":false})).await.0, 200);
    let sid = session_with_goal(&s).await;
    for i in 0..6 {
        s.state
            .store
            .for_owner("local")
            .record_exchange(
                &sid,
                &format!("u{i} {}", "u".repeat(2000)),
                &format!("a{i} {}", "a".repeat(2000)),
                "fixture",
                &cgagentharness::server::sessions::TokenTally::default(),
                &[],
            )
            .unwrap();
    }
    let (status, body) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"max_turns":1,"max_total_completion_tokens":100000,"cooldown_ms":0}),
        )
        .await;
    assert_eq!(status, 200, "the loop start was refused");
    let run_id = body["run"]["run_id"].as_str().unwrap();
    let run = wait_for(&s, run_id, "the one compacted turn", |run| run["state"] == "done").await;
    assert_eq!(run["stats"]["turns_completed"], 1, "{run}");
    let tally = s.state.store.for_owner("local").get(&sid).unwrap().tally;
    assert_eq!(
        tally.completion_tokens, 240,
        "the session tally counts the summary and the reply"
    );
    assert_eq!(
        run["stats"]["total_completion_tokens"], 240,
        "the run budget counts what the tally counts: {run}"
    );
    mock.abort();
}

/// #1225: a model server that answers 503 while it restarts outlasts
/// `loop.max_failures`, yet the run waits it out with its doubling backoff and
/// finishes the turn once the server is back. That holds whether the 503 comes
/// from the chat request or from the Ollama `/api/show` read that precedes it
/// (`ollama::refuse_remote_model`), which fails first when Ollama is down. A
/// failure the server's state does not explain (HTTP 400 on chat, a missing tag
/// on show) still ends the run at `max_failures`, at once.
#[tokio::test]
async fn a_model_server_outage_outlasting_max_failures_does_not_end_the_run() {
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    for (target, refusal, refused, state, turns) in [
        ("chat", 503u16, 3usize, "done", 1),
        ("show", 503, 3, "done", 1),
        ("chat", 400, 2, "failed", 0),
        ("show", 404, 2, "failed", 0),
    ] {
        // Armed once the run's session exists: startup reads of /api/show pass.
        let armed = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicUsize::new(0));
        // The first three armed calls to `target` are refused; later ones answer.
        let fail = {
            let (armed, failed) = (armed.clone(), failed.clone());
            move |route: &str| {
                route == target
                    && armed.load(Ordering::SeqCst)
                    && failed
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| (n < 3).then_some(n + 1))
                        .is_ok()
            }
        };
        let refused_reply = move || {
            let status = axum::http::StatusCode::from_u16(refusal).unwrap();
            (status, axum::Json(json!({"error": "restarting"}))).into_response()
        };
        let (show_fail, chat_fail) = (fail.clone(), fail);
        let app = axum::Router::new()
            .route(
                "/api/show",
                axum::routing::post(move || {
                    let refuse = show_fail("show");
                    async move {
                        if refuse {
                            refused_reply()
                        } else {
                            common::local_show().await.into_response()
                        }
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                axum::routing::post(move || {
                    let refuse = chat_fail("chat");
                    async move {
                        if refuse {
                            refused_reply()
                        } else {
                            axum::Json(ok_reply("progress", 10, 5)).into_response()
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
        let addr = listener.local_addr().unwrap();
        let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let s = spawn_server(
            &format!("http://{addr}/v1"), // DevSkim: ignore DS137138 because this synthetic model uses no credentials and binds only to loopback.
            ServerOptions::default().with("api.harness_loop_rate_limit.max_tokens", "256"),
        )
        .await;
        assert_eq!(s.post_json("/api/web", json!({"enabled":false})).await.0, 200);
        let sid = session_with_goal(&s).await;
        armed.store(true, Ordering::SeqCst);
        let (status, body) = s
            .post_json(
                "/api/loop/start",
                json!({"session_id":sid,"max_turns":1,"max_failures":2,"cooldown_ms":250}),
            )
            .await;
        assert_eq!(status, 200, "the loop start was refused");
        let run_id = body["run"]["run_id"].as_str().unwrap();
        let run = wait_for(&s, run_id, "the run's end", |run| {
            run["state"] == "done" || run["state"] == "failed"
        })
        .await;
        let case = format!("{target} HTTP {refusal}");
        assert_eq!(run["state"], state, "{case}: {run}");
        assert_eq!(run["stats"]["turns_completed"], turns, "{case}: {run}");
        assert_eq!(failed.load(Ordering::SeqCst), refused, "{case}: {run}");
        if state == "failed" {
            assert!(
                run["reason"]
                    .as_str()
                    .unwrap()
                    .starts_with("loop aborted — 2 consecutive chat failures"),
                "{case}: {run}"
            );
        }
        mock.abort();
    }
}

#[tokio::test]
async fn loop_budget_counts_failed_inference_without_successful_exchanges() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let mut unknown = ok_reply("", 0, 0);
    unknown.as_object_mut().unwrap().remove("usage");
    let mut truncated = ok_reply("unfinished", 100, 220);
    truncated["choices"][0]["finish_reason"] = json!("length");
    for (name, replies, total, turns, failures, state) in [
        ("empty", vec![ok_reply("", 100, 220)], 220, 0, 1, "done"),
        // A reply cut off at the answer cap is one failed call: it is not generated again.
        ("truncated", vec![truncated], 220, 0, 1, "done"),
        ("unknown", vec![unknown.clone(), unknown], 0, 0, 2, "failed"),
        (
            "success then failure",
            vec![ok_reply("progress", 100, 20), ok_reply("", 100, 220)],
            240,
            1,
            1,
            "done",
        ),
        (
            "failure then success",
            vec![ok_reply("", 100, 20), ok_reply("progress", 100, 80)],
            100,
            1,
            0,
            "done",
        ),
    ] {
        let expected_requests = replies.len();
        let count = Arc::new(AtomicUsize::new(0));
        let calls = count.clone();
        let app = common::ollama_router().route(
            "/v1/chat/completions",
            axum::routing::post(move || {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                // An unexpected retry remains observable without crashing the mock.
                let reply = replies[n.min(replies.len() - 1)].clone();
                async move { axum::Json(reply) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
        let addr = listener.local_addr().unwrap();
        let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let s = spawn_server(&format!("http://{addr}/v1"), ServerOptions::default()).await; // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        let sid = session_with_goal(&s).await;
        let (status, body) = s
            .post_json(
                "/api/loop/start",
                json!({
                    "session_id": sid,
                    "max_turns": 3,
                    "max_total_completion_tokens": 100,
                    "max_failures": 2,
                    "cooldown_ms": 0,
                }),
            )
            .await;
        assert_eq!(status, 200, "{name}: {body}");
        let run_id = body["run"]["run_id"].as_str().unwrap();
        let run = wait_for(&s, run_id, "budget or failure stop", |run| run["state"] == state).await;
        assert_eq!(count.load(Ordering::SeqCst), expected_requests, "{name}: {run}");
        assert_eq!(run["stats"]["total_completion_tokens"], total, "{name}: {run}");
        assert_eq!(run["stats"]["turns_completed"], turns, "{name}: {run}");
        assert_eq!(run["stats"]["consecutive_failures"], failures, "{name}: {run}");
        let reason = run["reason"].as_str().unwrap();
        assert!(
            reason.contains(if state == "done" {
                "token budget exhausted"
            } else {
                // The abort names what the last failed turn ended with (#1225).
                "loop aborted — 2 consecutive chat failures (last: EMPTY_MODEL_RESPONSE on turn 1)"
            }),
            "{name}: {run}"
        );
        let (_, session) = s.get_json(&format!("/api/sessions/{sid}")).await;
        assert_eq!(session["tokens"]["exchanges"], turns, "{name}: {session}");
        assert_eq!(
            session["messages"].as_array().unwrap().len(),
            turns as usize * 2,
            "{name}: {session}"
        );
        let persisted: Value = serde_json::from_str(
            &std::fs::read_to_string(s.home.join("loops").join(format!("{run_id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted["stats"], run["stats"], "{name}");
        mock.abort();
    }
}

#[tokio::test]
async fn status_exposes_loop_config_and_server_loop_flag() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, body) = s.get_json("/api/status").await;
    assert_eq!(status, 200);
    assert_eq!(body["server_loop"], true);
    assert_eq!(body["loop"]["unbounded"], false);
    assert!(!s.audit_log().contains("loop_budgets_unlimited"));
    // The shipped numbers are pinned in tests/shipped_config.rs; this checks wiring.
    assert_eq!(body["loop"]["max_turns"], shipped_u64("loop.max_turns"));
    assert_eq!(
        body["loop"]["max_total_completion_tokens"],
        shipped_u64("loop.max_total_completion_tokens")
    );
    assert_eq!(body["loop"]["max_failures"], shipped_u64("loop.max_failures"));
    assert_eq!(body["loop"]["cooldown_ms"], shipped_u64("loop.cooldown_ms"));
}

#[tokio::test]
async fn unbounded_startup_status_and_run_audit_use_effective_limits() {
    let model = start_mock_model().await;
    for (turns, tokens, unbounded) in [("0", "0", true), ("1", "0", false), ("0", "100", false)] {
        let s = spawn_server(
            &model.base_url(),
            ServerOptions::default()
                .with("loop.max_turns", turns)
                .with("loop.max_total_completion_tokens", tokens),
        )
        .await;
        let before = std::fs::read(&s.state.cfg.path).unwrap();
        let (status, body) = s.get_json("/api/status").await;
        assert_eq!(status, 200);
        assert_eq!(body["loop"]["unbounded"], unbounded);
        let warnings: Vec<Value> = s
            .audit_log()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["event"] == "loop_budgets_unlimited")
            .collect();
        assert_eq!(warnings.len(), usize::from(unbounded));
        if let Some(warning) = warnings.first() {
            assert_eq!(
                warning.as_object().unwrap().len(),
                2,
                "only event and timestamp: {warning}"
            );
        }
        // Override in both directions: audit the run, not the home's defaults.
        let sid = session_with_goal(&s).await;
        let run_unbounded = !unbounded;
        let (status, body) = s
            .post_json(
                "/api/loop/start",
                json!({
                    "session_id": sid, "max_turns": if run_unbounded { 0 } else { 1 },
                    "max_total_completion_tokens": 0
                }),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        let run_id = body["run"]["run_id"].as_str().unwrap();
        // The audit redacts every value it writes. Its payment-card rule also
        // matches a UUID whose first sixteen characters are digits that pass
        // the Luhn check (about 1 run id in 8000), so the row is looked up by
        // the form the log holds, not by the id the route returned.
        let logged_id = s.state.audit.redact(run_id);
        let started: Vec<Value> = s
            .audit_log()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["event"] == "loop_run_started")
            .collect();
        let row = started
            .iter()
            .find(|row| row["run_id"] == logged_id.as_str())
            .unwrap_or_else(|| {
                panic!(
                    "no loop_run_started row for the run among {} such rows; audit gaps: {}",
                    started.len(),
                    s.state.audit.gap_status()
                )
            });
        assert_eq!(row["unbounded"], run_unbounded);
        s.post_json("/api/loop/stop", json!({"run_id": run_id})).await;
        wait_for(&s, run_id, "stopped warning fixture", |run| run["state"] != "running").await;
        assert_eq!(std::fs::read(&s.state.cfg.path).unwrap(), before);
    }
}

#[tokio::test]
async fn unbounded_reload_warns_only_on_transition_and_preserves_config() {
    use cgagentharness::{common::config::AppConfig, server::config_reload::reload};
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let mut raw = s.state.cfg.raw.clone();
    // Missing keys get the shipped finite budgets, also after a reload (#1225);
    // only an explicit 0 for both is unbounded, and only that transition warns.
    for (turns, tokens, expected, warnings) in [
        (None, None, false, 0),
        (Some(0), Some(0), true, 1),
        (Some(1), Some(0), false, 1),
        (Some(0), Some(1), false, 1),
        (Some(0), Some(0), true, 2),
        (Some(0), Some(0), true, 2),
    ] {
        for (key, value) in [("max_turns", turns), ("max_total_completion_tokens", tokens)] {
            let key = serde_yaml_ng::Value::from(key);
            let limits = raw["loop"].as_mapping_mut().unwrap();
            if let Some(value) = value {
                limits.insert(key, serde_yaml_ng::Value::from(value));
            } else {
                limits.remove(&key);
            }
        }
        let text = serde_yaml_ng::to_string(&raw).unwrap();
        AppConfig::write_private(&s.state.cfg.path, &text).unwrap();
        // The HTTP route and SIGHUP use this same serialized publication path.
        let results = tokio::join!(reload(s.state.clone(), "http"), reload(s.state.clone(), "sighup"));
        assert!(results.0.unwrap()["ok"].as_bool().unwrap());
        assert_eq!(results.1.unwrap()["ok"], true);
        assert_eq!(s.get_json("/api/status").await.1["loop"]["unbounded"], expected);
        assert_eq!(
            s.audit_log()
                .lines()
                .filter(|line| line.contains("\"loop_budgets_unlimited\""))
                .count(),
            warnings
        );
        assert_eq!(std::fs::read_to_string(&s.state.cfg.path).unwrap(), text);
    }
}

#[tokio::test]
async fn changed_goal_stops_the_run_before_another_model_request() {
    let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
    let release = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let model_release = release.clone();
    let app = common::ollama_router().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let requests = requests.clone();
            let release = model_release.clone();
            async move {
                requests.send(body).unwrap();
                release.acquire().await.unwrap().forget();
                axum::Json(ok_reply("Completed one concrete step.", 10, 2))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
    let addr = listener.local_addr().unwrap();
    let model = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = spawn_server(
        &format!("http://{addr}/v1"), // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        ServerOptions::default().with("loop.cooldown_ms", "0"),
    )
    .await;
    let sid = session_with_goal(&s).await;
    let (status, body) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id": sid, "goal": "OLD_GOAL_441", "max_turns": 3}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let run_id = body["run"]["run_id"].as_str().unwrap();
    let first = tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(first["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("OLD_GOAL_441"));
    assert!(first["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap()
        .contains("Session goal: OLD_GOAL_441"));

    // Change the goal while the first model call owns its old session snapshot.
    let (status, body) = s
        .post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal": "NEW_GOAL_882"}))
        .await;
    assert_eq!(status, 200, "{body}");
    release.add_permits(1);
    let run = wait_for(&s, run_id, "a goal-change stop", |run| run["state"] == "stopped").await;
    assert_eq!(run["goal"], "OLD_GOAL_441");
    assert_eq!(run["stats"]["turns_completed"], 1);
    assert_eq!(run["stats"]["consecutive_failures"], 0);
    assert!(run["reason"].as_str().unwrap().contains("session goal changed"));
    assert!(received.try_recv().is_err(), "no mixed-goal request reached the model");
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(s.home.join("loops").join(format!("{run_id}.json"))).unwrap())
            .unwrap();
    assert_eq!(saved, run);

    // Restarting explicitly binds both the next real turn and status to the new goal.
    let (status, body) = s
        .post_json("/api/loop/start", json!({"session_id": sid, "max_turns": 1}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["run"]["goal"], "NEW_GOAL_882");
    let next_id = body["run"]["run_id"].as_str().unwrap();
    let next = tokio::time::timeout(std::time::Duration::from_secs(5), received.recv())
        .await
        .unwrap()
        .unwrap();
    let system = next["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("NEW_GOAL_882"));
    assert!(!system.contains("OLD_GOAL_441"));
    let prompt = next["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(prompt.contains("Session goal: NEW_GOAL_882"));
    assert!(!prompt.contains("OLD_GOAL_441"));
    release.add_permits(1);
    let run = wait_for(&s, next_id, "the restarted turn", |run| run["state"] == "done").await;
    assert_eq!(run["stats"]["turns_completed"], 1);
    assert_eq!(run["goal"], "NEW_GOAL_882");
    model.abort();
}

/// A loop turn that finds the single local model busy (the operator's own chat
/// turn, a memory consolidation, the tuning sample) waits for it. Before, it
/// failed with `CHAT_BUSY`; two of those two seconds apart aborted the run.
#[tokio::test]
async fn a_busy_model_makes_a_loop_turn_wait_not_fail() {
    let (base, calls) = start_counting_mock().await;
    let s = spawn_server(&base, ServerOptions::default()).await;
    let sid = session_with_goal(&s).await;
    let held = s.state.generation_gate.claim("consolidation").unwrap();
    let (status, body) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id": sid, "max_turns": 1, "max_failures": 1, "cooldown_ms": 0}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let run_id = body["run"]["run_id"].as_str().unwrap().to_string();
    // The gate stays held until this test drops it, so the run cannot move
    // on: wait for its wait to show, then check it sent and counted nothing.
    let waiting = wait_for(&s, &run_id, "the visible wait for the model", |run| {
        run["reason"] == "Waiting for the local model to become available. This run will continue automatically."
    })
    .await;
    assert_eq!(s.get_json("/api/status").await.1["measuring_model_speed"], false);
    assert_eq!(waiting["state"], "running", "{waiting}");
    assert_eq!(waiting["stats"]["consecutive_failures"], 0, "{waiting}");
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing is sent while it waits"
    );
    drop(held);
    let run = wait_for(&s, &run_id, "the turn after the model frees", |run| {
        run["state"] == "done"
    })
    .await;
    assert_eq!(run["stats"]["turns_completed"], 1, "{run}");
    assert_eq!(run["stats"]["consecutive_failures"], 0, "{run}");

    // The wait ends at once on /loop stop.
    let sid = session_with_goal(&s).await;
    let held = s.state.generation_gate.claim("model_tune").unwrap();
    let (_, body) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id": sid, "max_turns": 1, "cooldown_ms": 0}),
        )
        .await;
    let run_id = body["run"]["run_id"].as_str().unwrap().to_string();
    wait_for(&s, &run_id, "visible measurement wait", |run| {
        run["reason"] == "Waiting for model speed measurement. This run will continue automatically."
    })
    .await;
    assert_eq!(s.get_json("/api/status").await.1["measuring_model_speed"], true);
    let (status, stopped) = s.post_json("/api/loop/stop", json!({"run_id": run_id})).await;
    assert_eq!(status, 200, "{stopped}");
    let run = wait_for(&s, &run_id, "stop during the wait", |run| run["state"] == "stopped").await;
    assert_eq!(run["stats"]["turns_completed"], 0, "{run}");

    // A browser-driven loop turn is refused at once and told who holds the
    // model. The console waits on exactly these two facts (the owner in the
    // refusal, the status flag clearing), then sends the same turn again.
    let sid = session_with_goal(&s).await;
    let turn = json!({"message": "next step", "session_id": sid, "loop": true});
    let before = calls.load(std::sync::atomic::Ordering::SeqCst);
    let (status, refused) = s.post_json("/api/chat", turn.clone()).await;
    assert_eq!((status, code(&refused).as_str()), (409, "CHAT_BUSY"), "{refused}");
    assert_eq!(
        refused["detail"]["details"]["busy"],
        cgagentharness::server::model_limits::TUNE_OWNER,
        "{refused}"
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), before);
    drop(held);
    assert_eq!(s.get_json("/api/status").await.1["measuring_model_speed"], false);
    let (status, sent) = s.post_json("/api/chat", turn).await;
    assert_eq!(status, 200, "{sent}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), before + 1);
}

#[tokio::test]
async fn loop_exchange_reports_the_whole_facts_delivered_to_its_model() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("structured_memory.enabled", "true")
            .with("structured_memory.retrieval", "true")
            .with("structured_memory.auto_retrieval", "true")
            .with("structured_memory.max_fact_chars", "4000"),
    )
    .await;
    let store = s.state.structured_memory.as_ref().unwrap();
    // Two of these fill the memory body; a third does not fit.
    let body = "文".repeat(cgagentharness::server::prompts::MAX_MEMORY_CHARS * 3 / 8);
    let facts = (0..4)
        .map(|i| {
            store
                .add_fact(
                    "local",
                    &format!("Observatory record {i} {body} end{i}"),
                    "archive",
                    "operator entry",
                )
                .unwrap()
        })
        .collect::<Vec<_>>();
    let sid = session_with_goal(&s).await;
    // Subscribe before the first reply. An exchange is never replayed.
    let held = s.state.generation_gate.claim("consolidation").unwrap();
    let (status, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"goal":"Which observatory records apply?","max_turns":1,"cooldown_ms":0}),
        )
        .await;
    assert_eq!(status, 200);
    let run_id = started["run"]["run_id"].as_str().unwrap();
    let mut stream = s
        .req(reqwest::Method::GET, &format!("/api/loop/events/{run_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), reqwest::StatusCode::OK);
    drop(held);
    let frames = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.chunk().await.unwrap() {
            bytes.extend_from_slice(&chunk);
        }
        String::from_utf8(bytes).unwrap()
    })
    .await
    .unwrap();
    let exchange = frames
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.strip_prefix("data: ")?).ok())
        .find(|event| event["type"] == "exchange")
        .unwrap();
    let receipt = &exchange["structured_facts"];
    let included = receipt["injected"].as_array().unwrap();
    let omitted = receipt["dropped"].as_array().unwrap();
    assert_eq!((included.len(), omitted.len()), (2, 2));
    let wire = model.last_request().unwrap()["messages"].to_string();
    for fact in facts {
        let delivered = included.iter().any(|item| item["id"] == fact.id);
        assert_eq!(wire.contains(&fact.id), delivered);
        assert_eq!(wire.contains(&fact.content), delivered);
        assert_eq!(
            omitted
                .iter()
                .any(|item| item["id"] == fact.id && item["reason"] == "over_budget"),
            !delivered
        );
        assert!(!receipt.to_string().contains(&fact.content));
    }
}

/// The loop limiter paces a run, it does not fail it (#1225). This window
/// admits two turns a second, so five turns cross it twice. Each refusal is
/// waited out under the same turn number, and with `max_failures: 1` a single
/// counted failure would have ended the run.
#[tokio::test]
async fn a_rate_limited_loop_turn_waits_out_the_window_and_is_not_a_failure() {
    let (base, calls) = start_counting_mock().await;
    let s = spawn_server(
        &base,
        ServerOptions::default()
            .with("api.harness_loop_rate_limit.max_requests", "2")
            .with("api.harness_loop_rate_limit.window_seconds", "1"),
    )
    .await;
    let sid = session_with_goal(&s).await;
    // Hold the first turn until the event stream is open: a subscriber sees
    // only what is sent after it joined, and the first wait comes within
    // milliseconds of the start.
    let held = s.state.generation_gate.claim("consolidation").unwrap();
    let (status, body) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id": sid, "max_turns": 5, "max_failures": 1, "cooldown_ms": 0}),
        )
        .await;
    assert_eq!(status, 200, "loop start under a tight limiter");
    let run_id = body["run"]["run_id"].as_str().unwrap().to_string();
    let mut stream = s
        .req(reqwest::Method::GET, &format!("/api/loop/events/{run_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), reqwest::StatusCode::OK);
    drop(held);
    // The console shows each wait from this event; the stream ends with the run.
    let mut frames = String::new();
    while let Some(bytes) = tokio::time::timeout(std::time::Duration::from_secs(30), stream.chunk())
        .await
        .expect("the run ends and closes its event stream")
        .unwrap()
    {
        frames.push_str(std::str::from_utf8(&bytes).unwrap());
    }
    let paced: Vec<Value> = frames
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.strip_prefix("data: ")?).ok())
        .filter(|event| event["type"] == "paced")
        .collect();
    assert!(!paced.is_empty(), "a limiter wait is announced: {frames}");
    for event in &paced {
        assert_eq!(event["wait_sec"], 1, "{event}");
        assert_eq!(event["run"]["state"], "running", "{event}");
        let reason = event["run"]["reason"].as_str().unwrap();
        assert!(
            reason.ends_with("is paced by the loop rate limit; retrying in 1 s"),
            "{event}"
        );
    }
    let run = wait_for(&s, &run_id, "five paced turns", |run| run["state"] == "done").await;
    assert_eq!(run["stats"]["turns_completed"], 5, "{run}");
    assert_eq!(run["stats"]["consecutive_failures"], 0, "{run}");
    assert_eq!(
        run["stats"]["total_completion_tokens"], 10,
        "only the five replies cost tokens"
    );
    assert_eq!(run["reason"], "loop budget exhausted (5 turn(s))", "{run}");
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        5,
        "a refused turn sends nothing to the model"
    );
}

/// A window longer than a run will wait ends the run with the limiter's code
/// instead of holding it idle for hours.
#[tokio::test]
async fn a_rate_limit_wait_over_the_cap_ends_the_run_with_its_code() {
    let (base, calls) = start_counting_mock().await;
    let s = spawn_server(
        &base,
        ServerOptions::default()
            .with("api.harness_loop_rate_limit.max_requests", "1")
            .with("api.harness_loop_rate_limit.window_seconds", "3600"),
    )
    .await;
    let sid = session_with_goal(&s).await;
    let (status, body) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id": sid, "max_turns": 5, "max_failures": 5, "cooldown_ms": 0}),
        )
        .await;
    assert_eq!(status, 200, "loop start under an hour-long window");
    let run_id = body["run"]["run_id"].as_str().unwrap().to_string();
    let run = wait_for(&s, &run_id, "the over-long wait", |run| run["state"] == "failed").await;
    assert_eq!(run["stats"]["turns_completed"], 1, "{run}");
    assert_eq!(run["stats"]["consecutive_failures"], 0, "{run}");
    let reason = run["reason"].as_str().unwrap();
    assert!(reason.starts_with("loop aborted — LOOP_RATE_LIMIT"), "{run}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// `/loop stop` ends the turn in flight instead of waiting for the model
/// (#1225): the held request here would otherwise keep the run for a minute.
/// A stop is not a failed turn, and the turn's claims are released.
#[tokio::test]
async fn stopping_a_run_ends_its_turn_in_flight() {
    use std::sync::Arc;
    let arrived = Arc::new(tokio::sync::Notify::new());
    let signal = arrived.clone();
    let app = common::ollama_router().route(
        "/v1/chat/completions",
        axum::routing::post(move || {
            let signal = signal.clone();
            async move {
                signal.notify_one();
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                axum::Json(ok_reply("too late", 10, 2))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
    let addr = listener.local_addr().unwrap();
    let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = spawn_server(&format!("http://{addr}/v1"), ServerOptions::default()).await; // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
    let sid = session_with_goal(&s).await;
    let (status, body) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id": sid, "max_turns": 3, "max_failures": 1, "cooldown_ms": 0}),
        )
        .await;
    assert_eq!(status, 200, "loop start against a held model");
    let run_id = body["run"]["run_id"].as_str().unwrap().to_string();
    tokio::time::timeout(std::time::Duration::from_secs(5), arrived.notified())
        .await
        .expect("the turn reaches the model");
    let asked = std::time::Instant::now();
    let (status, _) = s.post_json("/api/loop/stop", json!({"run_id": run_id})).await;
    assert_eq!(status, 200, "loop stop mid-turn");
    let run = wait_for(&s, &run_id, "the stop to land mid-turn", |run| {
        run["state"] == "stopped"
    })
    .await;
    assert!(
        asked.elapsed() < std::time::Duration::from_secs(5),
        "stop waited {:?} for the turn",
        asked.elapsed()
    );
    assert_eq!(run["reason"], "stopped by operator", "{run}");
    assert_eq!(run["stats"]["turns_completed"], 0, "{run}");
    assert_eq!(run["stats"]["consecutive_failures"], 0, "{run}");
    assert!(
        !s.state.generation_gate.is_held(),
        "the stopped turn released the model"
    );
    assert!(s.state.loop_inflight.lock().unwrap().is_empty());
    assert_eq!(s.state.store.for_owner("local").get(&sid).unwrap().tally.exchanges, 0);
    mock.abort();
}

#[tokio::test]
async fn loop_start_status_stop_round_trip() {
    let (url, _count) = start_counting_mock().await;
    let s = spawn_server(
        &url,
        ServerOptions::default()
            .with("loop.cooldown_ms", "0")
            .with("api.harness_loop_rate_limit.max_requests", "1000"),
    )
    .await;
    let sid = session_with_goal(&s).await;
    let (status, body) = s
        .post_json("/api/loop/start", json!({"session_id": sid, "max_turns": 50}))
        .await;
    assert_eq!(status, 200, "{body}");
    let run = body["run"].clone();
    assert_eq!(run["state"], "running");
    assert_eq!(run["session_id"], sid);
    let run_id = run["run_id"].as_str().unwrap().to_string();

    let run = wait_for(&s, &run_id, "the first loop turn", |run| {
        run["stats"]["turns_completed"].as_u64().unwrap_or(0) >= 1
    })
    .await;
    assert!(run["stats"]["turns_completed"].as_u64().unwrap_or(0) >= 1);

    // The SSE stream replays the run snapshot and streams per-turn events.
    let mut stream = s
        .req(reqwest::Method::GET, &format!("/api/loop/events/{run_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), reqwest::StatusCode::OK);
    let mut frames = String::new();
    while !frames.contains("\"type\":\"turn\"") {
        let chunk = stream.chunk().await.unwrap();
        let Some(bytes) = chunk else {
            panic!("SSE stream ended early: {frames}")
        };
        frames.push_str(std::str::from_utf8(&bytes).unwrap());
    }
    assert!(frames.contains("\"state\":\"running\""), "{frames}");

    let (status, stopped) = s.post_json("/api/loop/stop", json!({"run_id": run_id})).await;
    assert_eq!(status, 200, "{stopped}");
    let run = wait_for(&s, &run_id, "a stopped run", |run| {
        run["state"].as_str() == Some("stopped")
    })
    .await;
    assert_eq!(run["state"], "stopped");

    // The run state was persisted next to the home's loops/ directory.
    let persisted = std::fs::read_dir(s.home.join("loops")).unwrap();
    assert!(
        persisted
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy() == format!("{run_id}.json")),
        "run state persisted under loops/"
    );
    // The record carries the goal and a reply preview: owner-only, as
    // session files are.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let record = s.home.join("loops").join(format!("{run_id}.json"));
        assert_eq!(mode(&record), 0o600, "loop record mode");
        assert_eq!(mode(&s.home.join("loops")), 0o700, "loops/ mode");
    }
    // A new run for the session replaces the finished one in memory; the old
    // run's record stays on disk.
    let (status, body) = s
        .post_json("/api/loop/start", json!({"session_id": sid, "max_turns": 50}))
        .await;
    assert_eq!(status, 200, "{body}");
    let (status, _) = s.get_json(&format!("/api/loop/status?run_id={run_id}")).await;
    assert_eq!(status, 404, "a finished run is evicted when its session starts another");
    assert!(s.home.join("loops").join(format!("{run_id}.json")).is_file());
    let next = body["run"]["run_id"].as_str().unwrap().to_string();
    s.post_json("/api/loop/stop", json!({"run_id": next})).await;
}

/// Two starts for one session with different goals: the second is refused
/// before it saves its goal, so the first run keeps the goal it started with
/// (a saved second goal would end it with LOOP_GOAL_CHANGED). Session writes
/// are parked so the first start is held between its claim and its run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_racing_loop_start_is_refused_before_it_saves_its_goal() {
    let (url, _count) = start_counting_mock().await;
    let s = spawn_server(
        &url,
        ServerOptions::default()
            .with("loop.cooldown_ms", "0")
            .with("api.harness_loop_rate_limit.max_requests", "1000"),
    )
    .await;
    let sid = session_with_goal(&s).await;
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let state = s.state.clone();
        std::thread::spawn(move || {
            let _writes = state.store.hold_writes();
            held_tx.send(()).unwrap();
            let _ = release_rx.recv();
        })
    };
    held_rx.recv().unwrap();
    let start = |goal: &'static str| {
        let request = s
            .req(reqwest::Method::POST, "/api/loop/start")
            .json(&json!({"session_id": sid, "goal": goal, "max_turns": 50}));
        tokio::spawn(async move {
            let response = request.send().await.unwrap();
            (response.status().as_u16(), response.json::<Value>().await.unwrap())
        })
    };
    let first = start("first goal");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let second = tokio::time::timeout(std::time::Duration::from_secs(5), start("second goal"))
        .await
        .expect("the racing start is answered while the first still holds its claim")
        .unwrap();
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    assert_eq!(second.0, 409, "the racing start is refused");
    assert_eq!(
        code(&second.1),
        "LOOP_IN_FLIGHT",
        "the racing start is refused as in flight"
    );
    let (status, body) = first.await.unwrap();
    assert_eq!(status, 200, "the first start runs");
    let run_id = body["run"]["run_id"].as_str().unwrap().to_string();
    let run = wait_for(&s, &run_id, "the first loop turn", |run| {
        run["stats"]["turns_completed"].as_u64().unwrap_or(0) >= 1
    })
    .await;
    assert_eq!(run["goal"], "first goal", "the run keeps its goal");
    let (_, session) = s.get_json(&format!("/api/sessions/{sid}")).await;
    assert_eq!(session["goal"], "first goal", "the refused start saved nothing");
    s.post_json("/api/loop/stop", json!({"run_id": run_id})).await;
}

/// A server-run loop sends the full framing (turn, goal reminder, rules) but
/// stores a short label: the reminder is already in the system prompt, and
/// stored once per turn it was re-sent with every later turn.
#[tokio::test]
async fn a_server_run_loop_stores_a_short_label_not_the_goal_reminder() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let sid = session_with_goal(&s).await;
    let (status, body) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id": sid, "max_turns": 2, "cooldown_ms": 0}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let run_id = body["run"]["run_id"].as_str().unwrap().to_string();
    wait_for(&s, &run_id, "two turns", |run| run["stats"]["turns_completed"] == 2).await;
    let (_, session) = s.get_json(&format!("/api/sessions/{sid}")).await;
    let users: Vec<&str> = session["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert_eq!(users, ["Loop turn 1 of 2.", "Loop turn 2 of 2."], "{session}");
    // The model still got the whole framing for the live turn, and the earlier
    // turn as its short label.
    let request = model.last_request().unwrap();
    let messages = request["messages"].as_array().unwrap();
    let live = messages.last().unwrap()["content"].as_str().unwrap();
    assert!(live.starts_with("Loop turn 2 of 2. Session goal: ship it"), "{live}");
    assert!(live.contains("GOAL_DONE"));
    assert_eq!(messages[1]["content"], "Loop turn 1 of 2.");
}

#[tokio::test]
async fn unlimited_turns_do_not_stop_at_five() {
    let (url, count) = start_counting_mock().await;
    let s = spawn_server(
        &url,
        ServerOptions::default()
            .with("loop.max_turns", "0")
            .with("loop.max_total_completion_tokens", "0")
            .with("loop.cooldown_ms", "0")
            .with("api.harness_loop_rate_limit.max_requests", "1000"),
    )
    .await;
    let sid = session_with_goal(&s).await;
    let (status, body) = s.post_json("/api/loop/start", json!({"session_id": sid})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["run"]["config"]["max_turns"], 0);
    let run_id = body["run"]["run_id"].as_str().unwrap().to_string();

    // With both budgets at 0 the run keeps turning past any finite cap.
    for _ in 0..200 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        if count.load(std::sync::atomic::Ordering::SeqCst) >= 8 {
            break;
        }
    }
    assert!(
        count.load(std::sync::atomic::Ordering::SeqCst) >= 8,
        "the mock served at least 8 loop turns"
    );
    let run = loop_status(&s, &run_id).await;
    assert_eq!(run["state"], "running", "{run}");
    assert!(run["stats"]["turns_completed"].as_u64().unwrap_or(0) >= 7, "{run}");

    s.post_json("/api/loop/stop", json!({"run_id": run_id})).await;
    let run = wait_for(&s, &run_id, "a stopped run", |run| {
        run["state"].as_str() == Some("stopped")
    })
    .await;
    assert_eq!(run["state"], "stopped");
}

#[tokio::test]
async fn loop_start_validates_goal_config_and_run_ids() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (_, created) = s.post_json("/api/sessions", json!({"title": "t"})).await;
    let sid = created["session_id"].as_str().unwrap().to_string();

    // No stored goal and none on the request.
    let (status, body) = s.post_json("/api/loop/start", json!({"session_id": sid})).await;
    assert_eq!(status, 400);
    assert_eq!(code(&body), "LOOP_REQUIRES_GOAL");

    // A goal on the request persists on the session, then the run starts. The
    // long cooldown keeps it live for the refusals below: with no cooldown the
    // mock's repeated reply could end it as a stall after two quick turns,
    // before the next start reached it (seen on CI as 200 for an expected 409).
    // The stop at the end ends the cooldown at once.
    let (status, body) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id": sid, "goal": "ship it", "cooldown_ms": 300_000}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let run_id = body["run"]["run_id"].as_str().unwrap().to_string();
    let (status, session) = s.get_json(&format!("/api/sessions/{sid}")).await;
    assert_eq!(status, 200);
    assert_eq!(session["goal"], "ship it");

    // A live run for the session is refused.
    let (status, body) = s
        .post_json("/api/loop/start", json!({"session_id": sid, "max_turns": 1}))
        .await;
    assert_eq!(status, 409);
    assert_eq!(code(&body), "LOOP_IN_FLIGHT");
    let web_mode = s.get_json(&format!("/api/sessions/{sid}")).await.1["goal_web_mode"].clone();

    // A refused start changes nothing: a new goal or web mode on a request that
    // meets a live run, or that carries an invalid override, is not persisted
    // (a saved goal would end the live run with LOOP_GOAL_CHANGED).
    let (status, body) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id": sid, "goal": "something else", "web_mode": "all", "max_turns": 1}),
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "LOOP_IN_FLIGHT");
    let (status, body) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id": sid, "goal": "something else", "max_turns": 1000001}),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "LOOP_CONFIG_INVALID");
    let session = s.get_json(&format!("/api/sessions/{sid}")).await.1;
    assert_eq!(session["goal"], "ship it", "a refused start persisted its goal");
    assert_eq!(
        session["goal_web_mode"], web_mode,
        "a refused start persisted its web mode"
    );
    let live = s.get_json(&format!("/api/loop/status?run_id={run_id}")).await.1;
    assert_ne!(live["run"]["reason"], "LOOP_GOAL_CHANGED", "{live}");

    // Out-of-range overrides and unknown web modes refuse before anything runs.
    let (status, body) = s
        .post_json("/api/loop/start", json!({"session_id": sid, "max_turns": 1000001}))
        .await;
    assert_eq!(status, 400);
    assert_eq!(code(&body), "LOOP_CONFIG_INVALID");
    let (status, body) = s
        .post_json("/api/loop/start", json!({"session_id": sid, "web_mode": "sideways"}))
        .await;
    assert_eq!(status, 400);
    assert_eq!(code(&body), "LOOP_WEB_MODE_INVALID");

    let (_, _) = s.post_json("/api/loop/stop", json!({"run_id": run_id})).await;

    // Unknown run ids 404 on status and stop.
    let (status, body) = s.get_json("/api/loop/status?run_id=nope").await;
    assert_eq!(status, 404);
    assert_eq!(code(&body), "LOOP_RUN_NOT_FOUND");
    let (status, body) = s.post_json("/api/loop/stop", json!({"run_id": "nope"})).await;
    assert_eq!(status, 404);
    assert_eq!(code(&body), "LOOP_RUN_NOT_FOUND");
}

async fn account(s: &common::TestServer, name: &str, role: &str) -> (String, String) {
    let auth = s.state.auth.as_ref().unwrap();
    let password = cgagentharness::common::random_hex(24);
    auth.create_user(name, &password, role).unwrap();
    let owner = auth.get_user(name).unwrap().user_id;
    let response = s
        .client
        .post(s.url("/api/auth/login"))
        .json(&json!({"username": name, "password": password}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    (owner, cookie)
}

async fn as_account(
    s: &common::TestServer,
    cookie: &str,
    method: reqwest::Method,
    path: &str,
    body: Value,
) -> (u16, Value) {
    let response = s
        .req(method, path)
        .header("cookie", cookie)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn an_account_disabled_during_the_busy_wait_gets_no_turn() {
    use reqwest::Method;
    let (model_url, calls) = start_counting_mock().await;
    let s = spawn_server(
        &model_url,
        ServerOptions::default()
            .with("auth.enabled", "true")
            .with("loop.cooldown_ms", "0"),
    )
    .await;
    let (alice_id, alice) = account(&s, "alice", "operator").await;
    let (status, created) = as_account(&s, &alice, Method::POST, "/api/sessions", json!({"title": "loop"})).await;
    assert_eq!(status, 201);
    let sid = created["session_id"].as_str().unwrap().to_string();
    // Web off: a web turn re-reads the account itself, so only a plain local
    // turn shows whether the runner's own check follows the wait.
    let (status, _) = as_account(
        &s,
        &alice,
        Method::POST,
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal": "ship it", "web_mode": "off"}),
    )
    .await;
    assert_eq!(status, 200, "setting the goal with web off");
    let held = s.state.generation_gate.claim("consolidation").unwrap();
    let (status, started) = as_account(
        &s,
        &alice,
        Method::POST,
        "/api/loop/start",
        json!({"session_id": sid, "max_turns": 1}),
    )
    .await;
    assert_eq!(status, 200, "starting the loop");
    let run_id = started["run"]["run_id"].as_str().unwrap().to_string();
    // The turn is queued behind the busy model when the account is disabled.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(s.state.loops.get(&alice_id, &run_id).unwrap().state.as_str(), "running");
    s.state.auth.as_ref().unwrap().disable_user("alice").unwrap();
    drop(held);
    for _ in 0..200 {
        let run = s.state.loops.get(&alice_id, &run_id).unwrap();
        if run.state.terminal() {
            assert_eq!(run.state.as_str(), "failed", "{}", run.reason);
            assert!(run.reason.contains("disabled"), "{}", run.reason);
            assert_eq!(
                calls.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "the queued turn must not reach the model"
            );
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the run did not end after its account was disabled during the wait");
}

#[tokio::test]
async fn runs_are_owner_bound_and_end_when_the_account_is_disabled() {
    use reqwest::Method;
    let (model_url, _count) = start_counting_mock().await;
    let s = spawn_server(
        &model_url,
        ServerOptions::default()
            .with("auth.enabled", "true")
            .with("loop.cooldown_ms", "200")
            .with("api.harness_loop_rate_limit.max_requests", "1000"),
    )
    .await;
    let (alice_id, alice) = account(&s, "alice", "operator").await;
    let (_, bob) = account(&s, "bob", "operator").await;
    let (status, created) = as_account(&s, &alice, Method::POST, "/api/sessions", json!({"title": "loop"})).await;
    assert_eq!(status, 201);
    let sid = created["session_id"].as_str().unwrap().to_string();
    let (status, started) = as_account(
        &s,
        &alice,
        Method::POST,
        "/api/loop/start",
        json!({"session_id": sid, "goal": "ship it", "max_turns": 1000}),
    )
    .await;
    assert_eq!(status, 200);
    let run_id = started["run"]["run_id"].as_str().unwrap().to_string();

    // Another account cannot read, stream, discover or stop the run.
    let (status, body) = as_account(
        &s,
        &bob,
        Method::GET,
        &format!("/api/loop/status?run_id={run_id}"),
        json!({}),
    )
    .await;
    assert_eq!((status, code(&body).as_str()), (404, "LOOP_RUN_NOT_FOUND"));
    let (status, body) = as_account(&s, &bob, Method::GET, &format!("/api/loop/events/{run_id}"), json!({})).await;
    assert_eq!((status, code(&body).as_str()), (404, "LOOP_RUN_NOT_FOUND"));
    let (status, body) = as_account(&s, &bob, Method::POST, "/api/loop/stop", json!({"run_id": run_id})).await;
    assert_eq!((status, code(&body).as_str()), (404, "LOOP_RUN_NOT_FOUND"));
    let (status, body) = as_account(
        &s,
        &bob,
        Method::GET,
        &format!("/api/loop/status?session_id={sid}"),
        json!({}),
    )
    .await;
    assert_eq!(status, 200);
    assert!(body["run"].is_null(), "a foreign session's run is not discoverable");

    // The owner discovers the live run by session, as a reopened console does.
    let (status, body) = as_account(
        &s,
        &alice,
        Method::GET,
        &format!("/api/loop/status?session_id={sid}"),
        json!({}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["run"]["run_id"], run_id.as_str());
    assert_eq!(s.state.loops.get(&alice_id, &run_id).unwrap().state.as_str(), "running");

    // Disabling the starting account ends the run before its next turn.
    s.state.auth.as_ref().unwrap().disable_user("alice").unwrap();
    for _ in 0..200 {
        let run = s.state.loops.get(&alice_id, &run_id).unwrap();
        if run.state.terminal() {
            assert_eq!(run.state.as_str(), "failed", "{}", run.reason);
            assert!(run.reason.contains("disabled"), "{}", run.reason);
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("a disabled account's loop kept running");
}

/// The last user message of a recorded chat-completions request: the framed
/// loop prompt (history carries only the short stored labels).
fn framed_prompt(body: &Value) -> String {
    body["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// A failed turn is tried again under the same number, as the console's loop
/// does: the budget counts completed turns, so the last completed turn is the
/// one asked for the best answer, and no stored label reads "4 of 3". Before
/// the fix the attempt counter ran ahead after a failure: attempt 3 got the
/// final-answer prompt and the real last turn, attempt 4, asked for the next step.
#[tokio::test]
async fn a_failed_turn_keeps_its_number_so_the_last_counted_turn_asks_for_the_answer() {
    use std::sync::{Arc, Mutex};
    let replies = [
        ok_reply("first finding", 10, 5),
        ok_reply("", 10, 5),
        ok_reply("second finding, a different one", 10, 5),
        ok_reply("the final answer to the goal", 10, 5),
    ];
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = bodies.clone();
    let app = common::ollama_router().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let reply = {
                let mut seen = seen.lock().unwrap();
                seen.push(body);
                replies[(seen.len() - 1).min(replies.len() - 1)].clone()
            };
            async move { axum::Json(reply) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
    let addr = listener.local_addr().unwrap();
    let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = spawn_server(&format!("http://{addr}/v1"), ServerOptions::default()).await; // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
    let sid = session_with_goal(&s).await;
    let (status, body) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id": sid, "max_turns": 3, "max_failures": 2, "cooldown_ms": 0}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let run_id = body["run"]["run_id"].as_str().unwrap();
    let run = wait_for(&s, run_id, "the turn budget", |run| run["state"] == "done").await;
    assert_eq!(run["stats"]["turns_completed"], 3, "{run}");
    assert!(
        run["reason"].as_str().unwrap().contains("loop budget exhausted"),
        "{run}"
    );

    let prompts: Vec<String> = bodies.lock().unwrap().iter().map(framed_prompt).collect();
    assert_eq!(prompts.len(), 4, "three turns and one retried failure: {prompts:#?}");
    for (prompt, label) in prompts.iter().zip([
        "Loop turn 1 of 3.",
        "Loop turn 2 of 3.",
        "Loop turn 2 of 3.",
        "Loop turn 3 of 3.",
    ]) {
        assert!(prompt.starts_with(label), "expected {label}: {prompt}");
    }
    let finals: Vec<bool> = prompts
        .iter()
        .map(|prompt| prompt.contains(cgagentharness::server::loop_runner::LOOP_FINAL_STEP))
        .collect();
    assert_eq!(
        finals,
        [false, false, false, true],
        "only the last counted turn asks for the answer"
    );

    let (_, session) = s.get_json(&format!("/api/sessions/{sid}")).await;
    let stored: Vec<&str> = session["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str())
        .collect();
    assert_eq!(stored, ["Loop turn 1 of 3.", "Loop turn 2 of 3.", "Loop turn 3 of 3."]);
    mock.abort();
}

/// A plain (web off) loop turn built its reply under the authority the run
/// had when the turn began. A role change while the model is answering
/// revokes the account's sign-ins, so the turn's write withholds the reply as
/// a chat turn's does: nothing is counted, `chat_reply_withheld` is audited,
/// and the next turn's authority check ends the run. Before the fix a server
/// loop turn passed no revocation count, so only a disable or deletion was
/// noticed and the demoted account's reply was delivered and counted.
#[tokio::test]
async fn a_plain_loop_turn_withholds_its_reply_when_the_account_is_demoted_mid_turn() {
    use reqwest::Method;
    use std::sync::Arc;
    let (arrived, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let (arrived_tx, release_rx) = (arrived.clone(), release.clone());
    let app = common::ollama_router().route(
        "/v1/chat/completions",
        axum::routing::post(move || {
            let (arrived_tx, release_rx) = (arrived_tx.clone(), release_rx.clone());
            async move {
                arrived_tx.notify_one();
                release_rx.notified().await;
                axum::Json(ok_reply("a reply built under the old role", 10, 5))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
    let addr = listener.local_addr().unwrap();
    let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = spawn_server(
        &format!("http://{addr}/v1"), // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        ServerOptions::default()
            .with("auth.enabled", "true")
            .with("loop.cooldown_ms", "0"),
    )
    .await;
    let (alice_id, alice) = account(&s, "alice", "operator").await;
    let (status, created) = as_account(&s, &alice, Method::POST, "/api/sessions", json!({"title": "loop"})).await;
    assert_eq!(status, 201);
    let sid = created["session_id"].as_str().unwrap().to_string();
    let (status, _) = as_account(
        &s,
        &alice,
        Method::POST,
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal": "ship it", "web_mode": "off"}),
    )
    .await;
    assert_eq!(status, 200, "setting the goal with web off");
    let (status, started) = as_account(
        &s,
        &alice,
        Method::POST,
        "/api/loop/start",
        json!({"session_id": sid, "max_turns": 1}),
    )
    .await;
    assert_eq!(status, 200, "starting the loop");
    let run_id = started["run"]["run_id"].as_str().unwrap().to_string();
    tokio::time::timeout(std::time::Duration::from_secs(10), arrived.notified())
        .await
        .expect("the turn reached the model");
    s.state.auth.as_ref().unwrap().set_role("alice", "auditor").unwrap();
    release.notify_one();
    let mut run = s.state.loops.get(&alice_id, &run_id).unwrap();
    for _ in 0..200 {
        run = s.state.loops.get(&alice_id, &run_id).unwrap();
        if run.state.terminal() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(run.state.as_str(), "failed", "{}", run.reason);
    assert!(run.reason.contains("auditor"), "{}", run.reason);
    assert_eq!(
        run.stats.turns_completed, 0,
        "the withheld reply is not a completed turn"
    );
    let withheld = s
        .audit_log()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["event"] == "chat_reply_withheld")
        .count();
    assert_eq!(withheld, 1, "the demoted turn's reply is withheld and audited");
    mock.abort();
}
