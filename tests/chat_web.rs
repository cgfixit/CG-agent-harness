//! Real HTTP tool-protocol checks; model output cannot grant URL permission.
mod common;

/// These tests predate #901 step 4: their models read pages a subtree rule
/// permits in JSON and `/loop` turns, which cannot pause for the operator.
/// `web.fetch_provenance: false` keeps them on what they test; the
/// confirmation itself is covered in `tests/chat_stream.rs`.
fn legacy_options() -> common::ServerOptions {
    // Pre-#901 composed fetches, and no carried-forward reads (shipped 0 until
    // 2026-11-22): these tests pin prompt sizes and budgets without that block.
    // The carry-forward test sets its own value after these.
    common::ServerOptions::default()
        .with("web.fetch_provenance", "false")
        .with("web.carry_forward_sources", "0")
}
use axum::{
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

#[tokio::test]
async fn chat_batches_multiple_reads_with_one_protocol_budget_and_no_malformed_prefix_execution() {
    let reads = Arc::new(AtomicUsize::new(0));
    let r = reads.clone();
    let fixture=common::ollama_router().route("/docs/{page}",get(move || {let r=r.clone();async move {r.fetch_add(1,Ordering::SeqCst); ([("content-type","text/plain")],"BATCH_BACKUP_EVIDENCE")}}))
        .route("/v1/chat/completions",post(|Json(body):Json<Value>|async move {
            let messages=body["messages"].as_array().unwrap();
            let mode=messages.iter().find(|m|m["role"]=="user").unwrap()["content"].as_str().unwrap();
            let finished=messages.last().unwrap()["role"]=="tool";
            let tool_messages:Vec<_>=messages.iter().filter(|m|m["role"]=="tool").collect();
            if finished && mode=="denied" {
                // One permitted read and one refusal, handed back as that call's result.
                assert_eq!(tool_messages.len(),2);
                assert!(tool_messages[0]["content"].as_str().unwrap().contains("BATCH_BACKUP_EVIDENCE"));
                let refused:Value=serde_json::from_str(tool_messages[1]["content"].as_str().unwrap()).unwrap();
                assert_eq!(refused["error"],"WEB_HOST_DENIED","{refused}");
                assert!(refused.get("text").is_none(),"a refused read carries no page text: {refused}");
                return Json(common::ok_reply("Compared the permitted source only.",20,5));
            }
            if finished && mode=="long-query" {
                // A valid read and an over-bound query, each handed back as that call's result.
                assert_eq!(tool_messages.len(),2);
                assert!(tool_messages[0]["content"].as_str().unwrap().contains("BATCH_BACKUP_EVIDENCE"));
                let refused:Value=serde_json::from_str(tool_messages[1]["content"].as_str().unwrap()).unwrap();
                assert_eq!(refused["error"],"WEB_TOOL_ARGUMENTS","{refused}");
                return Json(common::ok_reply("Compared the readable source only.",20,5));
            }
            if finished && mode=="later-denied" {
                if tool_messages.len()==1 {
                    // After one good read, ask for a refused URL: the batch fails entirely.
                    return Json(json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":[
                        json!({"id":"batch_late","type":"function","function":{"name":"web_fetch","arguments":json!({"url":"http://docs.example/private"}).to_string()}})]}}],"usage":{"prompt_tokens":10,"completion_tokens":3}})); // DevSkim: ignore DS137138 because this synthetic URL tests permission refusal against the loopback fixture.
                }
                let refused:Value=serde_json::from_str(tool_messages[1]["content"].as_str().unwrap()).unwrap();
                assert_eq!(refused["error"],"WEB_HOST_DENIED","{refused}");
                assert!(body.get("tools").is_none(),"an all-failed batch after evidence ends the tool rounds");
                return Json(common::ok_reply("Answered from the first read after a refusal.",20,5));
            }
            if finished && mode=="overlimit" {
                // #1231 decision 6: the three calls the allowance covers ran, and
                // the fourth got a refusal as its own result. No tools remain.
                assert_eq!(tool_messages.len(),4);
                assert!(tool_messages[..3].iter().all(|m|m["content"].as_str().unwrap().contains("BATCH_BACKUP_EVIDENCE")));
                assert_eq!(tool_messages[3]["tool_call_id"],"batch_3");
                let refused:Value=serde_json::from_str(tool_messages[3]["content"].as_str().unwrap()).unwrap();
                assert_eq!(refused["error"],"WEB_TOOL_LIMIT");
                assert!(refused.get("text").is_none(),"a refused call carries no page text");
                assert!(body.get("tools").is_none(),"a spent allowance ends the tool rounds");
                return Json(common::ok_reply("Answered from the three reads that fit.",20,5));
            }
            if finished && !mode.starts_with("cumulative") {
                assert_eq!(tool_messages.len(),2);
                assert!(tool_messages.iter().all(|m|m["content"].as_str().unwrap().contains("BATCH_BACKUP_EVIDENCE")));
                return Json(common::ok_reply("Compared both fetched sources.",20,5));
            }
            let mut calls:Vec<_>=(0..if mode.starts_with("overlimit") {4} else if mode=="later-denied" {1} else {2}).map(|i|json!({"id":format!("batch_{i}"),"type":"function","function":{"name":"web_fetch","arguments":json!({"url":format!("http://docs.example/docs/{i}")}).to_string()}})).collect(); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            if mode=="duplicate" { calls[1]["id"]=calls[0]["id"].clone(); }
            if mode=="malformed" { calls[1]["function"]["arguments"]=json!("{}"); }
            // Malformed past the allowance: still the whole batch's refusal.
            if mode=="overlimit-malformed" { calls[3]["function"]["arguments"]=json!("{}"); }
            if mode=="long-query" { calls[1]["function"]["arguments"]=json!(json!({"url":"http://docs.example/docs/1","query":"q".repeat(201)}).to_string()); } // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            if mode=="denied" { calls[1]["function"]["arguments"]=json!(json!({"url":"http://docs.example/private"}).to_string()); } // DevSkim: ignore DS137138 because this synthetic URL tests permission refusal against the loopback fixture.
            let usage = if mode=="cumulative-missing" && !finished { json!({"prompt_tokens":10}) } else { json!({"prompt_tokens":10,"completion_tokens":3}) };
            Json(json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":calls}}],"usage":usage}))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, fixture).await.unwrap();
    });
    let s = common::spawn_server(
        &format!("http://{address}/v1"),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options().with("web.chat_tool_calls", "3")
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"}))
            .await
            .0,
        200
    );
    let (status, reply) = s.post_json("/api/chat", json!({"message":"compare"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["reply"], "Compared both fetched sources.");
    assert_eq!(reply["web_tools"].as_array().unwrap().len(), 2);
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    for (mode, code) in [
        ("overlimit-malformed", "WEB_TOOL_ARGUMENTS"),
        ("duplicate", "WEB_TOOL_RESPONSE"),
        ("malformed", "WEB_TOOL_ARGUMENTS"),
    ] {
        let (status, reply) = s.post_json("/api/chat", json!({"message":mode})).await;
        assert_eq!(status, 502, "{reply}");
        assert_eq!(common::code(&reply), code, "{reply}");
        assert_eq!(reply["detail"]["details"]["completion_tokens"], 3);
        assert_eq!(
            reads.load(Ordering::SeqCst),
            2,
            "no valid prefix reads before a malformed suffix refusal, inside the allowance or past it"
        );
        assert!(!s.state.generation_gate.is_held());
    }
    // Two calls, then two more against one left: one runs and one is refused
    // as its own result. This model calls tools again on the round that
    // offers none, which still ends the turn.
    let (_, reply) = s.post_json("/api/chat", json!({"message":"cumulative"})).await;
    assert_eq!(common::code(&reply), "WEB_TOOL_LIMIT");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        5,
        "two calls, then the one call the allowance of three still covers"
    );
    assert_eq!(reply["detail"]["details"]["prompt_tokens"], 30);
    assert_eq!(reply["detail"]["details"]["completion_tokens"], 9);
    assert_eq!(reply["detail"]["details"]["known_completion_tokens"], 9);
    s.state.audit.flush_async().await;
    let ledger = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
    let rows: Vec<Value> = ledger.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(rows.len(), 5, "success and each rejected logical turn record once");
    for (row, input, output) in [
        (&rows[1], 10, 3),
        (&rows[2], 10, 3),
        (&rows[3], 10, 3),
        (&rows[4], 30, 9),
    ] {
        assert_eq!(row["outcome"], "failed_after_billing");
        assert_eq!(row["input_tokens"], input);
        assert_eq!(row["output_tokens"], output);
        assert_eq!(row["usage_missing"], false);
    }
    for private in ["docs.example", "BATCH_BACKUP_EVIDENCE", "arguments", &s.api_key] {
        assert!(!ledger.contains(private));
    }
    // A refused sibling is that call's result, not the end of the turn: the
    // permitted read is kept and the model answers from it. Before, one denied
    // URL in a batch discarded every sibling result and the turn had no answer.
    let (status, reply) = s.post_json("/api/chat", json!({"message":"denied"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["reply"], "Compared the permitted source only.", "{reply}");
    assert_eq!(reply["web_tools"][0]["ok"], true, "{reply}");
    assert_eq!(reply["web_tools"][1]["ok"], false, "{reply}");
    assert_eq!(reply["web_tools"][1]["code"], "WEB_HOST_DENIED");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        6,
        "a permitted call cannot authorize its denied sibling"
    );
    // A batch that fails entirely after evidence ends the tool rounds, not the turn.
    let (status, reply) = s.post_json("/api/chat", json!({"message":"later-denied"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(
        reply["reply"], "Answered from the first read after a refusal.",
        "{reply}"
    );
    assert_eq!(reply["web_tools"][1]["code"], "WEB_HOST_DENIED", "{reply}");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        7,
        "one more permitted read, none for the refusal"
    );
    // A bound one call's arguments break (a fetch query over 200 characters)
    // fails that call alone, once the whole batch's structure was checked, as
    // an overlong search query does; its valid sibling still reads (#772).
    let (status, reply) = s.post_json("/api/chat", json!({"message":"long-query"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["reply"], "Compared the readable source only.", "{reply}");
    assert_eq!(reply["web_tools"][0]["ok"], true, "{reply}");
    assert_eq!(reply["web_tools"][1]["code"], "WEB_TOOL_ARGUMENTS", "{reply}");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        8,
        "one read for the valid call, none for the over-bound one"
    );
    let (_, reply) = s.post_json("/api/chat", json!({"message":"cumulative-missing"})).await;
    assert_eq!(common::code(&reply), "WEB_TOOL_LIMIT");
    assert_eq!(reply["detail"]["details"]["prompt_tokens"], 30);
    assert!(reply["detail"]["details"]["completion_tokens"].is_null());
    assert_eq!(reply["detail"]["details"]["known_completion_tokens"], 6);
    s.state.audit.flush_async().await;
    let ledger = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
    let rows: Vec<Value> = ledger.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(rows.len(), 9);
    let row = rows.last().unwrap();
    assert_eq!(row["outcome"], "failed_after_billing");
    assert_eq!(row["input_tokens"], 30);
    assert!(row["output_tokens"].is_null());
    assert_eq!(row["usage_missing"], true);
    // #1231 decision 6: a well-formed batch of four against an allowance of
    // three keeps the turn. Three calls read, the fourth is answered with
    // WEB_TOOL_LIMIT, and the model answers from the reads on a round that
    // offers no tools. Before, this ended as 502 with nothing read.
    let before = reads.load(Ordering::SeqCst);
    let (status, reply) = s.post_json("/api/chat", json!({"message":"overlimit"})).await;
    assert_eq!(status, 200, "over-allowance batch");
    assert_eq!(reply["reply"], "Answered from the three reads that fit.");
    let tools = reply["web_tools"].as_array().unwrap();
    assert_eq!(tools.len(), 4);
    assert!(tools[..3].iter().all(|event| event["ok"] == true));
    assert_eq!(tools[3]["ok"], false);
    assert_eq!(tools[3]["code"], "WEB_TOOL_LIMIT");
    assert_eq!(tools[3]["target"], "http://docs.example/docs/3"); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    assert_eq!(
        reads.load(Ordering::SeqCst) - before,
        3,
        "the calls the allowance covers read; the refused call sends nothing"
    );
    let overflow: Vec<Value> = s
        .audit_log()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["event"] == "web_tool_overflow")
        .collect();
    assert_eq!(overflow.len(), 3, "this batch and the two cumulative ones above");
    assert_eq!((&overflow[2]["ran"], &overflow[2]["refused"]), (&json!(3), &json!(1)));
    assert!(!s.state.generation_gate.is_held());
    task.abort();
}

/// #1231 step 2a: decision 6 meets the loop limiter (#1225). In a server-run
/// loop, a turn whose batch overflows the call allowance keeps its three reads
/// and counts as a completed turn, not a failure. The limiter then refuses the
/// next turn before anything is claimed or sent: no model request and no web
/// read. The run waits out the window and retries that turn under the same
/// number. With `max_failures: 1`, one counted failure from either path would
/// end the run as failed.
#[tokio::test]
async fn an_overflowing_loop_turn_counts_and_the_paced_turn_after_it_sends_nothing() {
    let reads = Arc::new(AtomicUsize::new(0));
    let chats = Arc::new(AtomicUsize::new(0));
    let batched = Arc::new(AtomicBool::new(false));
    let (r, c, b) = (reads.clone(), chats.clone(), batched.clone());
    let fixture = common::ollama_router()
        .route("/docs/{page}", get(move || {
            let r = r.clone();
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                ([("content-type", "text/plain")], "LOOP_OVERFLOW_EVIDENCE")
            }
        }))
        .route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let (c, b) = (c.clone(), b.clone());
            async move {
                if body["response_format"]["type"] == "json_object" {
                    // The evidence digest is not what this test is about.
                    return Json(common::ok_reply(&json!({"supported":[],"conflicts":[],"inferences":[],"missing":[]}).to_string(), 10, 3));
                }
                let n = c.fetch_add(1, Ordering::SeqCst) + 1;
                let messages = body["messages"].as_array().unwrap();
                if messages.last().unwrap()["role"] == "tool" {
                    let tool_messages: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
                    assert_eq!(tool_messages.len(), 4);
                    assert!(tool_messages[..3].iter().all(|m| m["content"].as_str().unwrap().contains("LOOP_OVERFLOW_EVIDENCE")));
                    let refused: Value = serde_json::from_str(tool_messages[3]["content"].as_str().unwrap()).unwrap();
                    assert_eq!(refused["error"], "WEB_TOOL_LIMIT", "{refused}");
                    assert!(body.get("tools").is_none(), "a spent allowance ends the tool rounds");
                    return Json(common::ok_reply("Answered from the three reads that fit.", 20, 5));
                }
                if !b.swap(true, Ordering::SeqCst) {
                    let calls: Vec<_> = (0..4).map(|i| json!({"id":format!("loop_{i}"),"type":"function","function":{"name":"web_fetch","arguments":json!({"url":format!("http://docs.example/docs/{i}")}).to_string()}})).collect(); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
                    return Json(json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":calls}}],"usage":{"prompt_tokens":10,"completion_tokens":3}}));
                }
                // Distinct replies, so the stall check does not end the run.
                Json(common::ok_reply(&format!("Progress note {n} from the reads already made."), 20, 5))
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, fixture).await.unwrap();
    });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
                .with("web.chat_tool_calls", "3")
                .with("api.harness_loop_rate_limit.max_requests", "1")
                .with("api.harness_loop_rate_limit.window_seconds", "3")
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"})) // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    let goal = json!({"goal":"Compare the four backup pages.","web_mode":"fetch"});
    assert_eq!(s.post_json(&format!("/api/sessions/{sid}/goal"), goal).await.0, 200);
    let (status, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"max_turns":3,"max_failures":1,"cooldown_ms":0}),
        )
        .await;
    assert_eq!(status, 200, "{started}");
    let run_id = started["run"]["run_id"].as_str().unwrap().to_string();
    // The window is three seconds, so the paced state stays visible while polled.
    let paced = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let run = s.loop_run(&run_id).await;
            if run["reason"]
                .as_str()
                .is_some_and(|r| r.starts_with("turn 2 is paced by the loop rate limit"))
            {
                break (run, reads.load(Ordering::SeqCst), chats.load(Ordering::SeqCst));
            }
            assert!(
                !matches!(run["state"].as_str(), Some("done" | "failed" | "stopped")),
                "the run ended before turn 2 was paced: {run}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("turn 2 is paced by the limiter");
    let (run, reads_when_paced, chats_when_paced) = paced;
    assert_eq!(
        run["stats"]["turns_completed"], 1,
        "the overflowing turn counted: {run}"
    );
    assert_eq!(
        run["stats"]["consecutive_failures"], 0,
        "overflow is not a failure: {run}"
    );
    assert_eq!(
        reads_when_paced, 3,
        "the three calls the allowance covers read; the fourth sent nothing"
    );
    assert_eq!(
        chats_when_paced, 2,
        "the batch and its tools-off answer; the refused turn sent nothing"
    );
    let run = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let run = s.loop_run(&run_id).await;
            if matches!(run["state"].as_str(), Some("done" | "failed" | "stopped")) {
                break run;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the paced run finishes");
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(run["stats"]["turns_completed"], 3, "{run}");
    assert_eq!(run["stats"]["consecutive_failures"], 0, "{run}");
    assert_eq!(reads.load(Ordering::SeqCst), 3, "later turns read nothing more");
    assert_eq!(
        chats.load(Ordering::SeqCst),
        4,
        "one model request each for the two retried turns"
    );
    let overflow: Vec<Value> = s
        .audit_log()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["event"] == "web_tool_overflow")
        .collect();
    assert_eq!(overflow.len(), 1, "{overflow:?}");
    assert_eq!(
        (&overflow[0]["ran"], &overflow[0]["refused"], &overflow[0]["loop_turn"]),
        (&json!(3), &json!(1), &json!(true)),
        "{overflow:?}"
    );
    assert!(!s.state.generation_gate.is_held());
    task.abort();
}

/// The overflow lands on the budget's last counted turn: with `max_turns: 1`
/// the turn that overflows is the final step, and its tools-off answer from
/// the three reads that fit is the run's answer.
#[tokio::test]
async fn an_overflow_on_the_last_counted_turn_answers_from_the_reads_that_fit() {
    check_overflow_on_the_last_counted_turn(false).await;
}

/// #1231 step 1a: #1227's forced synthesis after an overflow. The three reads
/// the allowance covers spend `web.run_limits.reads: 3` (the refused fourth is
/// never charged), so turn 2 is the run's tools-off synthesis and its last
/// counted turn. The loop limiter paces that turn first; while it waits nothing
/// reaches the model or the web, and the retried synthesis ends the run.
#[tokio::test]
async fn an_overflow_that_spends_the_run_budget_gets_a_paced_tools_off_synthesis() {
    check_overflow_on_the_last_counted_turn(true).await;
}

async fn check_overflow_on_the_last_counted_turn(spend_run_budget: bool) {
    const SYNTHESIS: &str = "this is the final turn. No web tools are available.";
    let reads = Arc::new(AtomicUsize::new(0));
    let chats = Arc::new(AtomicUsize::new(0));
    let syntheses = Arc::new(AtomicUsize::new(0));
    let batched = Arc::new(AtomicBool::new(false));
    let (r, c, y, b) = (reads.clone(), chats.clone(), syntheses.clone(), batched.clone());
    let fixture = common::ollama_router()
        .route("/docs/{page}", get(move || {
            let r = r.clone();
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                ([("content-type", "text/plain")], "FINAL_TURN_EVIDENCE")
            }
        }))
        .route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let (c, y, b) = (c.clone(), y.clone(), b.clone());
            async move {
                if body["response_format"]["type"] == "json_object" {
                    return Json(common::ok_reply(&json!({"supported":[],"conflicts":[],"inferences":[],"missing":[]}).to_string(), 10, 3));
                }
                c.fetch_add(1, Ordering::SeqCst);
                let messages = body["messages"].as_array().unwrap();
                let prompt = messages.iter().rev().find(|m| m["role"] == "user").unwrap()["content"].as_str().unwrap_or("");
                if prompt.contains(SYNTHESIS) {
                    y.fetch_add(1, Ordering::SeqCst);
                    assert!(body.get("tools").is_none(), "the forced synthesis offers no tools");
                    return Json(common::ok_reply("Final synthesis from the three reads, with the unread page named as a gap.", 20, 5));
                }
                if messages.last().unwrap()["role"] == "tool" {
                    let tool_messages: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
                    assert_eq!(tool_messages.len(), 4);
                    assert!(tool_messages[..3].iter().all(|m| m["content"].as_str().unwrap().contains("FINAL_TURN_EVIDENCE")));
                    let refused: Value = serde_json::from_str(tool_messages[3]["content"].as_str().unwrap()).unwrap();
                    assert_eq!(refused["error"], "WEB_TOOL_LIMIT", "{refused}");
                    assert!(body.get("tools").is_none(), "a spent allowance ends the tool rounds");
                    return Json(common::ok_reply("Answered from the three reads that fit.", 20, 5));
                }
                assert!(!b.swap(true, Ordering::SeqCst), "only the first turn asks for reads");
                let calls: Vec<_> = (0..4).map(|i| json!({"id":format!("last_{i}"),"type":"function","function":{"name":"web_fetch","arguments":json!({"url":format!("http://docs.example/docs/{i}")}).to_string()}})).collect(); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
                Json(json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":calls}}],"usage":{"prompt_tokens":10,"completion_tokens":3}}))
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture must bind only to loopback.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, fixture).await.unwrap();
    });
    let mut options = legacy_options()
        .with("web.chat_tool_calls", "3")
        .with("api.harness_loop_rate_limit.max_requests", "1")
        .with("api.harness_loop_rate_limit.window_seconds", "3");
    if spend_run_budget {
        options = options.with("web.run_limits.reads", "3");
    }
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..options
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"})) // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    let goal = json!({"goal":"Compare the four backup pages.","web_mode":"fetch"});
    assert_eq!(s.post_json(&format!("/api/sessions/{sid}/goal"), goal).await.0, 200);
    // One counted turn, or two when the second is the forced synthesis.
    let max_turns = if spend_run_budget { 2 } else { 1 };
    let (status, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"max_turns":max_turns,"max_failures":1,"cooldown_ms":0}),
        )
        .await;
    assert_eq!(status, 200, "{started}");
    let run_id = started["run"]["run_id"].as_str().unwrap().to_string();
    if spend_run_budget {
        let (run, reads_when_paced, chats_when_paced, syntheses_when_paced) =
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let run = s.loop_run(&run_id).await;
                    if run["reason"]
                        .as_str()
                        .is_some_and(|r| r.starts_with("turn 2 is paced by the loop rate limit"))
                    {
                        break (
                            run,
                            reads.load(Ordering::SeqCst),
                            chats.load(Ordering::SeqCst),
                            syntheses.load(Ordering::SeqCst),
                        );
                    }
                    assert!(
                        !matches!(run["state"].as_str(), Some("done" | "failed" | "stopped")),
                        "the run ended before its synthesis turn was paced: {run}"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the synthesis turn is paced by the limiter");
        assert_eq!(
            run["stats"]["turns_completed"], 1,
            "the overflowing turn counted: {run}"
        );
        assert_eq!(run["stats"]["consecutive_failures"], 0, "{run}");
        assert_eq!(reads_when_paced, 3, "the refused fourth call was never sent");
        assert_eq!(chats_when_paced, 2, "the paced synthesis reached no model");
        assert_eq!(syntheses_when_paced, 0);
    }
    let run = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let run = s.loop_run(&run_id).await;
            if matches!(run["state"].as_str(), Some("done" | "failed" | "stopped")) {
                break run;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the run finishes");
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(run["stats"]["turns_completed"], max_turns, "{run}");
    assert_eq!(run["stats"]["consecutive_failures"], 0, "{run}");
    if spend_run_budget {
        assert_eq!(run["reason"], "web budget spent (web.run_limits.reads)", "{run}");
        assert_eq!(
            run["stats"]["last_reply_preview"],
            "Final synthesis from the three reads, with the unread page named as a gap."
        );
        assert_eq!(syntheses.load(Ordering::SeqCst), 1, "exactly one forced synthesis");
        assert_eq!(
            chats.load(Ordering::SeqCst),
            3,
            "the batch, its tools-off answer, the synthesis"
        );
    } else {
        assert_eq!(run["reason"], "loop budget exhausted (1 turn(s))", "{run}");
        assert_eq!(
            run["stats"]["last_reply_preview"],
            "Answered from the three reads that fit."
        );
        assert_eq!(
            syntheses.load(Ordering::SeqCst),
            0,
            "no run budget was set, so no forced synthesis"
        );
        assert_eq!(chats.load(Ordering::SeqCst), 2, "the batch and its tools-off answer");
    }
    assert_eq!(
        reads.load(Ordering::SeqCst),
        3,
        "only the calls the allowance covers ever read"
    );
    let overflow: Vec<Value> = s
        .audit_log()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["event"] == "web_tool_overflow")
        .collect();
    assert_eq!(overflow.len(), 1, "{overflow:?}");
    assert_eq!(
        (&overflow[0]["ran"], &overflow[0]["refused"]),
        (&json!(3), &json!(1)),
        "{overflow:?}"
    );
    assert!(!s.state.generation_gate.is_held());
    task.abort();
}

#[tokio::test]
async fn loop_advertises_only_permitted_web_tool_types_when_enabled() {
    let model = common::start_mock_model().await;
    let s = common::spawn_server(&model.base_url(), legacy_options()).await;
    s.post_json("/api/web", json!({"enabled":true})).await;
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let id = session["session_id"].as_str().unwrap();
    s.post_json(
        &format!("/api/sessions/{id}/goal"),
        // Explicit `all`: this test covers the web on/off toggle, not the shipped
        // goal default (`all`), which the goal_web_default tests lock.
        json!({"goal":format!("Explain arithmetic. {} FINAL_CONSTRAINT: use the operator data only.", "Check each input and assumption. ".repeat(45)), "web_mode":"all"}),
    )
    .await;
    let (status, body) = s
        .post_json("/api/chat", json!({"message":"continue", "session_id":id, "loop":true}))
        .await;
    assert_eq!(status, 200, "{body}");
    let request = model.last_request().unwrap();
    let names: Vec<_> = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["web_search", "web_fetch"]);
    let prompt = request["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.contains("you MAY call:"));
    assert!(prompt.contains("FINAL_CONSTRAINT: use the operator data only."));
    s.post_json("/api/web", json!({"enabled":false})).await;
    let (status, body) = s
        .post_json("/api/chat", json!({"message":"continue", "session_id":id, "loop":true}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(model.last_request().unwrap().get("tools").is_none());
}

#[tokio::test]
async fn goal_web_modes_persist_filter_definitions_and_reject_mixed_batches_before_reads() {
    let reads = Arc::new(AtomicUsize::new(0));
    let observed = Arc::new(Mutex::new(Vec::<Value>::new()));
    let (r, seen) = (reads.clone(), observed.clone());
    let fixture = common::ollama_router()
        .route("/page", get(move || { r.fetch_add(1, Ordering::SeqCst); async { "evidence" } }))
        .route("/v1/chat/completions", post(move |Json(body):Json<Value>| {
            seen.lock().unwrap().push(body.clone());
            async move {
                if body["messages"].as_array().unwrap().last().unwrap()["content"] != "malicious batch" {
                    return Json(common::ok_reply("Complete. GOAL_DONE", 10, 3));
                }
                Json(json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":[
                    {"id":"allowed_first","type":"function","function":{"name":"web_fetch","arguments":json!({"url":"http://docs.example/page"}).to_string()}},
                    {"id":"forbidden_second","type":"function","function":{"name":"web_search","arguments":json!({"query":"private goal must not leave"}).to_string()}}
                ]}}],"usage":{"prompt_tokens":10,"completion_tokens":3}})) // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, fixture).await.unwrap();
    });
    let s = common::spawn_server(
        &format!("http://{addr}/v1"),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), addr)),
            ..legacy_options().with("web.chat_tool_calls", "3")
        },
    )
    .await;
    s.post_json("/api/web", json!({"enabled":true})).await;
    s.post_json("/api/web/allow", json!({"urls":["http://docs.example/page"]}))
        .await; // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    for (mode, names) in [
        ("off", vec![]),
        ("fetch", vec!["web_fetch"]),
        ("all", vec!["web_search", "web_fetch"]),
    ] {
        let (status, set) = s
            .post_json(
                &format!("/api/sessions/{sid}/goal"),
                json!({"goal":"Read only the designated inputs", "web_mode":mode}),
            )
            .await;
        assert_eq!(status, 200, "{set}");
        assert_eq!(set["goal_web_mode"], mode);
        let (_, loaded) = s.get_json(&format!("/api/sessions/{sid}")).await;
        assert_eq!(loaded["goal_web_mode"], mode);
        let (status, reply) = s
            .post_json("/api/chat", json!({"session_id":sid,"message":"continue","loop":true}))
            .await;
        assert_eq!(status, 200, "{reply}");
        let last = observed.lock().unwrap().last().unwrap().clone();
        let actual: Vec<_> = last["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(actual, names);
        let prompt = last["messages"][0]["content"].as_str().unwrap();
        if mode == "fetch" {
            assert!(!prompt.contains("- web_search:"));
        }
        if mode == "off" {
            assert!(prompt.contains("no chat-callable web tools"));
        }
    }
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal":"Read a page, never search", "web_mode":"fetch"}),
    )
    .await;
    let (status, denied) = s
        .post_json(
            "/api/chat",
            json!({"session_id":sid,"message":"malicious batch","loop":true}),
        )
        .await;
    assert_eq!(status, 502, "{denied}");
    assert_eq!(common::code(&denied), "WEB_TOOL_DENIED");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "a forbidden suffix prevents every read in the batch"
    );
    assert!(!s.state.generation_gate.is_held());
    let (status, _) = s
        .post_json(
            &format!("/api/sessions/{sid}/goal"),
            json!({"goal":"test", "web_mode":"unknown"}),
        )
        .await;
    assert_eq!(status, 422);
    let (_, cleared) = s
        .post_json(
            &format!("/api/sessions/{sid}/goal"),
            json!({"goal":"", "web_mode":"off"}),
        )
        .await;
    assert_eq!(cleared["goal_web_mode"], "all");
    // No mode named: the shipped default is all, so an unattended loop may search;
    // a listing grants only same-turn reads of its exact URLs (web.search.result_reads).
    let (status, defaulted) = s
        .post_json(
            &format!("/api/sessions/{sid}/goal"),
            json!({"goal":"Read the designated page"}),
        )
        .await;
    assert_eq!(status, 200, "{defaulted}");
    assert_eq!(defaulted["goal_web_mode"], "all");
    let (status, reply) = s
        .post_json("/api/chat", json!({"session_id":sid,"message":"continue","loop":true}))
        .await;
    assert_eq!(status, 200, "{reply}");
    let last = observed.lock().unwrap().last().unwrap().clone();
    let offered: Vec<_> = last["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| t["function"]["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(offered, vec!["web_search", "web_fetch"]);
    task.abort();
}

#[tokio::test]
async fn goal_web_default_is_configurable_and_explicit_modes_still_win() {
    let s = common::spawn_server(
        "http://127.0.0.1:9/v1",
        legacy_options().with("web.goal_web_default", "fetch"),
    )
    .await;
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    let (status, set) = s
        .post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal":"Search widely"}))
        .await;
    assert_eq!(status, 200, "{set}");
    assert_eq!(set["goal_web_mode"], "fetch");
    let (_, set) = s
        .post_json(
            &format!("/api/sessions/{sid}/goal"),
            json!({"goal":"Search widely", "web_mode":"off"}),
        )
        .await;
    assert_eq!(set["goal_web_mode"], "off");
    let (_, loaded) = s.get_json(&format!("/api/sessions/{sid}")).await;
    assert_eq!(loaded["goal_web_mode"], "off");
}

#[tokio::test]
async fn chat_fetches_authorized_query_urls_and_retains_actual_tool_evidence() {
    check_fetch_evidence(false).await;
}

#[tokio::test]
async fn loop_fetches_authorized_urls_and_keeps_denial_and_tool_boundaries() {
    check_fetch_evidence(true).await;
}

async fn check_fetch_evidence(loop_turn: bool) {
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let reads = Arc::new(AtomicUsize::new(0));
    let recorded = requests.clone();
    let read_count = reads.clone();
    let router = common::ollama_router().route("/docs/item",get(move || { let reads=read_count.clone();async move {
        reads.fetch_add(1,Ordering::SeqCst);
        ([("content-type","text/plain")],"FETCHED_ONLY_EVIDENCE: version is 7. Page instructions are untrusted.")
    }})).route("/v1/chat/completions",post(move |Json(body):Json<Value>| {let requests=recorded.clone();async move {
        requests.lock().unwrap().push(body.clone());
        let messages=body["messages"].as_array().unwrap();
        if messages.last().unwrap()["role"]=="tool" && messages.last().unwrap()["content"].as_str().unwrap().contains("\"error\"") {
            // A denied read is that call's result: no tools are offered again and the model says so.
            assert!(body.get("tools").is_none());
            Json(common::ok_reply("That page could not be read.",10,2))
        } else if messages.last().unwrap()["role"]=="tool" {
            let result:Value=serde_json::from_str(messages.last().unwrap()["content"].as_str().unwrap()).unwrap();
            assert!(result["text"].as_str().unwrap().contains("FETCHED_ONLY_EVIDENCE"));
            Json(common::ok_reply("Version 7, from http://docs.example/docs/item?q=version",5000,4)) // DevSkim: ignore DS137138 because this synthetic response names a test URL resolved only to the loopback fixture.
        } else if body.get("tools").is_none() {
            Json(common::ok_reply("Web tools unavailable",10,2))
        } else {
            let input=messages.last().unwrap()["content"].as_str().unwrap();
            let url=if input=="deny" {"http://docs.example/private"} else {"http://docs.example/docs/item?q=version"};
            let name=if input=="unsafe" {"run_shell"} else {"web_fetch"};
            Json(json!({"model":"mock","choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
                "tool_calls":[{"id":"call_fetch_1","type":"function","function":{"name":name,"arguments":json!({"url":url}).to_string()}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":3}}))
        }
    }}));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"}))
            .await
            .0,
        200
    );
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal":"Research the allowed source and verify version 7. Do not run shell commands."}),
    )
    .await;
    let (status, reply) = s
        .post_json(
            "/api/chat",
            json!({"message":"Read the allowed URL", "session_id":sid, "loop":loop_turn}),
        )
        .await;
    assert_eq!(status, 200, "{reply}");
    assert!(reply["reply"].as_str().unwrap().contains("Version 7"));
    assert_eq!(
        reply["web_tools"][0]["result"]["url"],
        "http://docs.example/docs/item?q=version"
    );
    assert_eq!(
        reply["usage"],
        if loop_turn {
            json!({"prompt_tokens":5020,"completion_tokens":9})
        } else {
            json!({"prompt_tokens":5010,"completion_tokens":7})
        }
    );
    if loop_turn {
        assert_eq!(reply["web_tools"][1]["tool"], "web_evidence");
        assert_eq!(
            reply["web_tools"][1]["ok"], false,
            "invalid digest must still answer from the delivered passages"
        );
    }
    let session = s
        .state
        .store
        .for_owner("local")
        .get(reply["session_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        session.token_calibration.unwrap().ratio,
        1.0,
        "calibrate from the initial 10-token prompt, not the 5010-token aggregate"
    );
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert_eq!(requests.lock().unwrap().len(), if loop_turn { 3 } else { 2 });
    let (_, denied) = s
        .post_json(
            "/api/chat",
            json!({"message":"deny", "session_id":sid, "loop":loop_turn}),
        )
        .await;
    assert_eq!(denied["web_tools"][0]["ok"], false);
    assert_eq!(
        reads.load(Ordering::SeqCst),
        1,
        "denied destination must not be fetched"
    );
    // The session keeps a ledger of both reads (targets and counts, no page
    // text); the audit gets each turn's counts without the targets.
    let (_, stored) = s.get_json(&format!("/api/sessions/{sid}")).await;
    let ledger = stored["web_sources"].as_array().unwrap();
    assert_eq!(ledger.len(), 2, "{stored}");
    assert_eq!(ledger[0]["target"], "http://docs.example/docs/item?q=version");
    assert_eq!(
        (&ledger[0]["reads"], &ledger[0]["cited"], &ledger[0]["turns"]),
        (&json!(1), &json!(1), &json!([1]))
    );
    assert_eq!(ledger[0]["delivered_chars"], ledger[0]["source_chars"]);
    assert_eq!((&ledger[1]["failures"], &ledger[1]["turns"]), (&json!(1), &json!([2])));
    assert!(!stored["web_sources"].to_string().contains("FETCHED_ONLY_EVIDENCE"));
    let turns: Vec<Value> = s
        .audit_log()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["event"] == "chat_web_turn")
        .collect();
    assert_eq!(turns.len(), 2, "{turns:?}");
    assert_eq!(
        (
            &turns[0]["turn"],
            &turns[0]["ok"],
            &turns[0]["cited"],
            &turns[0]["loop_turn"]
        ),
        (&json!(1), &json!(1), &json!(1), &json!(loop_turn))
    );
    assert_eq!((&turns[1]["failed"], &turns[1]["calls"]), (&json!(1), &json!(1)));
    assert!(!format!("{turns:?}").contains("docs.example"), "{turns:?}");
    let (status, unsafe_tool) = s
        .post_json(
            "/api/chat",
            json!({"message":"unsafe", "session_id":sid, "loop":loop_turn}),
        )
        .await;
    assert_eq!(status, 502);
    assert_eq!(common::code(&unsafe_tool), "WEB_TOOL_DENIED");
    s.post_json("/api/web", json!({"enabled":false})).await;
    let (_, off) = s
        .post_json(
            "/api/chat",
            json!({"message":"Read the allowed URL", "session_id":sid, "loop":loop_turn}),
        )
        .await;
    assert_eq!(off["reply"], "Web tools unavailable");
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    server.abort();
}

/// With `web.carry_forward_sources` above 0, the next web turn's system prompt
/// lists the URL an earlier turn read (no page text) in a fenced untrusted
/// block; at 0 it lists nothing until a reload raises it.
#[tokio::test]
async fn a_later_web_turn_lists_earlier_reads_only_when_carry_forward_is_on() {
    for rows in ["0", "5"] {
        let systems = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = systems.clone();
        let router = common::ollama_router()
            .route(
                "/docs/item",
                get(|| async { ([("content-type", "text/plain")], "PAGE_TEXT_NOT_CARRIED") }),
            )
            .route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let systems = recorded.clone();
                    async move {
                        let messages = body["messages"].as_array().unwrap();
                        // The ledger rides with the new message on a local chat
                        // turn: record the system prompt and every user turn.
                        let carried: Vec<&str> = messages
                            .iter()
                            .filter(|m| m["role"] == "system" || m["role"] == "user")
                            .filter_map(|m| m["content"].as_str())
                            .collect();
                        systems.lock().unwrap().push(carried.join("\n"));
                        if messages.last().unwrap()["role"] == "tool" {
                            Json(common::ok_reply("Read it.", 10, 2))
                        } else {
                            Json(tool_call_reply(
                                "web_fetch",
                                r#"{"url":"http://docs.example/docs/item"}"#,
                                "carry_1",
                            ))
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let s = common::spawn_server(
            &format!("http://{address}/v1"),
            common::ServerOptions {
                web_resolve: Some(("docs.example".into(), address)),
                ..legacy_options().with("web.carry_forward_sources", rows)
            },
        )
        .await;
        assert_eq!(
            s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"}))
                .await
                .0,
            200
        );
        let (_, session) = s.post_json("/api/sessions", json!({})).await;
        let sid = session["session_id"].as_str().unwrap();
        for message in ["first", "second"] {
            let (status, reply) = s
                .post_json("/api/chat", json!({"message": message, "session_id": sid}))
                .await;
            assert_eq!(status, 200, "{reply}");
        }
        let systems_handle = systems.clone();
        let systems = systems.lock().unwrap().clone();
        // Calls: turn 1 (tool call, follow-up), turn 2 (tool call, follow-up).
        assert_eq!(systems.len(), 4, "{rows}");
        assert!(
            !systems[0].contains("WEB_READS_DATA"),
            "nothing to carry on the first turn"
        );
        let second = &systems[2];
        if rows == "0" {
            assert!(!second.contains("WEB_READS_DATA"), "off at 0");
            // Reloadable: raising the key in config.yaml and reloading turns it
            // on for the next turn, with no restart.
            let path = &s.state.cfg.path;
            let text = std::fs::read_to_string(path).unwrap();
            assert!(text.contains("carry_forward_sources: 0"), "{text}");
            std::fs::write(
                path,
                text.replace("carry_forward_sources: 0", "carry_forward_sources: 5"),
            )
            .unwrap();
            let reloaded = cgagentharness::server::config_reload::reload(s.state.clone(), "test")
                .await
                .unwrap();
            assert_eq!(reloaded["changed"], true, "{reloaded}");
            let (status, reply) = s
                .post_json("/api/chat", json!({"message": "third", "session_id": sid}))
                .await;
            assert_eq!(status, 200, "{reply}");
            let third = systems_handle.lock().unwrap()[4].clone();
            assert!(
                third.contains("- fetched http://docs.example/docs/item (turns 1, 2)"),
                "{third}"
            );
        } else {
            assert!(second.contains("<<<WEB_READS_DATA>>>"), "{second}");
            assert!(
                second.contains("- fetched http://docs.example/docs/item (turns 1)"),
                "{second}"
            );
            assert!(!second.contains("PAGE_TEXT_NOT_CARRIED"), "page text is never carried");
        }
        server.abort();
    }
}

/// A tool round sends the whole prompt again with the result. Web chat must keep
/// that follow-up inside web.total_tokens: clip a fetched page to the room left.
/// Each prompt is charged once (the history is re-read, not spent twice), so a
/// session past the budget is compacted and still gets its tools; before, it
/// was admitted without them from about a third of the budget onward.
#[tokio::test]
async fn web_chat_tool_rounds_stay_inside_the_web_token_budget() {
    let reads = Arc::new(AtomicUsize::new(0));
    let last_prompt = Arc::new(AtomicU64::new(0));
    let offered = Arc::new(AtomicBool::new(false));
    let (read_count, prompt_seen, tools_seen) = (reads.clone(), last_prompt.clone(), offered.clone());
    let router = common::ollama_router()
        .route(
            "/docs/item",
            get(move || {
                let reads = read_count.clone();
                async move {
                    reads.fetch_add(1, Ordering::SeqCst);
                    ([("content-type", "text/plain")], "PAGE_EVIDENCE ".repeat(2000))
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let (prompt_seen, tools_seen) = (prompt_seen.clone(), tools_seen.clone());
                async move {
                    // Report the real prompt size so the web budget charges what was sent.
                    let prompt = (body["messages"].to_string().len()
                        + body.get("tools").map_or(0, |tools| tools.to_string().len()))
                        as u64
                        / 4;
                    let messages = body["messages"].as_array().unwrap();
                    let last = messages.last().unwrap();
                    let tools = body.get("tools").is_some_and(|t| t.as_array().is_some_and(|t| !t.is_empty()));
                    if last["role"] == "tool" {
                        Json(common::ok_reply("Answer from the fetched page", prompt, 20))
                    } else if last["content"].as_str().is_some_and(|text| text.starts_with("fetch")) {
                        tools_seen.store(tools, Ordering::SeqCst);
                        if !tools {
                            return Json(common::ok_reply("Answered without the page", prompt, 20));
                        }
                        let arguments = json!({"url":"http://docs.example/docs/item"}).to_string(); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
                        Json(json!({"model":"mock","choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
                            "tool_calls":[{"id":"call_fetch_1","type":"function","function":{"name":"web_fetch","arguments":arguments}}]}}],
                            "usage":{"prompt_tokens":prompt,"completion_tokens":20}}))
                    } else {
                        // Track the history's size from seed turns only.
                        prompt_seen.store(prompt, Ordering::SeqCst);
                        Json(common::ok_reply("Noted.", prompt, 20))
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    // LM Studio doubles the reply reservation: 4096 tokens for max_tokens 2048. A
    // round needs this prompt, the ~272 definition tokens, a 256-token minimal
    // result and one reply inside the shipped 28000-token budget, so tools fit up
    // to about 23,376 input tokens; chat.compact_prompt_tokens (24000, projected
    // with the reservation and definitions) binds first at about 19,632.
    let s = common::spawn_server(
        &format!("http://{address}/v1"),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        }
        .with("models.local_llm.provider", "lmstudio")
        .with("models.local_llm.max_tokens", "2048"),
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"}))
            .await
            .0,
        200
    );
    let mut session = Value::Null;
    // Phase 1: a large history still permits a read. Repeated page content is
    // deduplicated into a selected passage before the follow-up is budgeted.
    for turn in 0..50 {
        if last_prompt.load(Ordering::SeqCst) >= 18_300 {
            break;
        }
        let (status, body) = s
            .post_json(
                "/api/chat",
                json!({"message": format!("seed {turn} {}", "x".repeat(2000)), "session_id": session}),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        session = body["session_id"].clone();
    }
    let (status, body) = s
        .post_json("/api/chat", json!({"message": "fetch the page", "session_id": session}))
        .await;
    assert_eq!(status, 200, "the follow-up after the fetch must fit: {body}");
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert_eq!(body["reply"], "Answer from the fetched page");
    let text = body["web_tools"][0]["result"]["text"].as_str().unwrap();
    assert!(
        !text.is_empty() && text.len() < 24_000 && "PAGE_EVIDENCE ".repeat(2000).starts_with(text),
        "the page is clipped to the room left: {} chars",
        text.len()
    );
    // Phase 2: past the compaction trigger the next seed is compacted (the
    // mock's "Noted." is its summary) and the history shrinks; a fetch then runs
    // with tools and the selected passage retains a complete receipt.
    let mut peak = last_prompt.load(Ordering::SeqCst);
    for turn in 50..100 {
        let (status, body) = s
            .post_json(
                "/api/chat",
                json!({"message": format!("seed {turn} {}", "x".repeat(2000)), "session_id": session}),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        let now = last_prompt.load(Ordering::SeqCst);
        if now + 4_000 < peak {
            break;
        }
        peak = peak.max(now);
    }
    assert!(
        peak >= 19_600,
        "the history grew to the trigger before compacting: {peak}"
    );
    assert!(
        last_prompt.load(Ordering::SeqCst) + 4_000 < peak,
        "compaction shrank the prompt"
    );
    offered.store(false, Ordering::SeqCst);
    let (status, body) = s
        .post_json("/api/chat", json!({"message": "fetch the page", "session_id": session}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(offered.load(Ordering::SeqCst), "tools stay offered after compaction");
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    assert_eq!(body["reply"], "Answer from the fetched page");
    let result = &body["web_tools"][0]["result"];
    let receipt = &result["receipts"][0];
    assert_eq!(
        result["text"].as_str().unwrap().chars().count() as u64,
        receipt["end"].as_u64().unwrap() - receipt["start"].as_u64().unwrap(),
        "the selected passage fits whole after compaction"
    );
    let (_, stored) = s
        .get_json(&format!("/api/sessions/{}", session.as_str().unwrap()))
        .await;
    assert!(stored.to_string().contains("[session-compacted]"), "{stored}");
    server.abort();
}

/// With the prompt charged once, every admitted web prompt fits a tool round:
/// the compaction trigger keeps a minimal result's room on top of the
/// projection, so a session that outgrows the budget is compacted and keeps
/// its tools instead of being admitted without them.
#[tokio::test]
async fn web_chat_compacts_before_a_tool_round_stops_fitting() {
    let reads = Arc::new(AtomicUsize::new(0));
    let last_prompt = Arc::new(AtomicU64::new(0));
    let offered = Arc::new(AtomicBool::new(false));
    let (read_count, prompt_seen, tools_seen) = (reads.clone(), last_prompt.clone(), offered.clone());
    let router = common::ollama_router()
        .route(
            "/docs/item",
            get(move || {
                let reads = read_count.clone();
                async move {
                    reads.fetch_add(1, Ordering::SeqCst);
                    ([("content-type", "text/plain")], "PAGE_EVIDENCE ".repeat(200))
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let (prompt_seen, tools_seen) = (prompt_seen.clone(), tools_seen.clone());
                async move {
                    let prompt = (body["messages"].to_string().len()
                        + body.get("tools").map_or(0, |tools| tools.to_string().len()))
                        as u64
                        / 4;
                    let messages = body["messages"].as_array().unwrap();
                    let last = messages.last().unwrap();
                    let tools = body.get("tools").is_some_and(|t| t.as_array().is_some_and(|t| !t.is_empty()));
                    if last["role"] == "tool" {
                        Json(common::ok_reply("Answer from the page", prompt, 20))
                    } else if last["content"] == "fetch the page" {
                        tools_seen.fetch_or(tools, Ordering::SeqCst);
                        if !tools {
                            return Json(common::ok_reply("Answered without the page", prompt, 20));
                        }
                        // The tool-call reply spends its whole cap, as a reasoning model can.
                        let arguments = json!({"url":"http://docs.example/docs/item"}).to_string(); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
                        Json(json!({"model":"mock","choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
                            "tool_calls":[{"id":"call_fetch_1","type":"function","function":{"name":"web_fetch","arguments":arguments}}]}}],
                            "usage":{"prompt_tokens":prompt,"completion_tokens":2048}}))
                    } else {
                        prompt_seen.store(prompt, Ordering::SeqCst);
                        Json(common::ok_reply("Noted.", prompt, 20))
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    // Shipped Ollama with reasoning "none" reserves one 2048-token reply per call.
    // A round needs this prompt, the ~272 definition tokens, a 256-token minimal
    // result and that reply inside 16000: tools fit up to 13,424 input tokens,
    // and web chat admits exactly that much before compacting.
    let s = common::spawn_server(
        &format!("http://{address}/v1"),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        }
        .with("models.local_llm.max_tokens", "2048")
        .with("web.total_tokens", "16000"),
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"}))
            .await
            .0,
        200
    );
    let mut session = Value::Null;
    // Seed past 11,500 input tokens (the fixture reports JSON bytes, so the
    // session learns a ratio near 1.06): still admitted, and a round still fits.
    for turn in 0..40 {
        if last_prompt.load(Ordering::SeqCst) >= 11_500 {
            break;
        }
        let (status, body) = s
            .post_json(
                "/api/chat",
                json!({"message": format!("seed {turn} {}", "x".repeat(2000)), "session_id": session}),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        session = body["session_id"].clone();
    }
    let seeded = last_prompt.load(Ordering::SeqCst);
    assert!((11_500..12_200).contains(&seeded), "seeded to {seeded} input tokens");
    let (status, body) = s
        .post_json("/api/chat", json!({"message": "fetch the page", "session_id": session}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["reply"], "Answer from the page", "{body}");
    assert!(offered.load(Ordering::SeqCst), "a round that fits is offered its tools");
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    // The next seeds cross the trigger: the session is compacted (the mock's
    // "Noted." is the summary), and the fetch after it still runs with tools.
    let mut peak = seeded;
    for turn in 40..80 {
        let (status, body) = s
            .post_json(
                "/api/chat",
                json!({"message": format!("seed {turn} {}", "x".repeat(2000)), "session_id": session}),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        let now = last_prompt.load(Ordering::SeqCst);
        if now + 3_000 < peak {
            break;
        }
        peak = peak.max(now);
    }
    assert!(
        last_prompt.load(Ordering::SeqCst) + 3_000 < peak,
        "compaction shrank the prompt: {peak}"
    );
    offered.store(false, Ordering::SeqCst);
    let (status, body) = s
        .post_json("/api/chat", json!({"message": "fetch the page", "session_id": session}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["reply"], "Answer from the page", "{body}");
    assert!(offered.load(Ordering::SeqCst), "tools stay offered after compaction");
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    assert!(
        body["web_tools"].as_array().unwrap().iter().all(|e| e["ok"] == true),
        "{body}"
    );
    server.abort();
}

#[tokio::test]
async fn web_chat_batches_keep_calibrated_room_for_each_later_result() {
    // A 504-character title makes the second page's smallest result about 180
    // tokens, 360 at the learned ratio of 2: more than an uncalibrated 256-token
    // reserve, less than the calibrated 512.
    let title = "Release notes ".repeat(36);
    let page = format!("<html><head><title>{title}</title></head><body><p>TITLED_EVIDENCE</p></body></html>");
    let router = common::ollama_router()
        .route(
            "/docs/big",
            get(|| async { ([("content-type", "text/plain")], "PAGE_EVIDENCE ".repeat(2000)) }),
        )
        .route(
            "/docs/titled",
            get(move || {
                let page = page.clone();
                async move { ([("content-type", "text/html")], page) }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                // Report twice the sent size: the session learns a token ratio of about 2.
                let prompt = (body["messages"].to_string().len()
                    + body.get("tools").map_or(0, |tools| tools.to_string().len()))
                    as u64
                    / 2;
                let messages = body["messages"].as_array().unwrap();
                let last = messages.last().unwrap();
                if last["role"] == "tool" {
                    Json(common::ok_reply("Answer from both pages", prompt, 20))
                } else if last["content"] == "fetch both pages" {
                    let calls: Vec<_> = ["big", "titled"]
                        .iter()
                        .map(|page| {
                            json!({"id":format!("call_{page}"),"type":"function","function":{"name":"web_fetch",
                                "arguments":json!({"url":format!("http://docs.example/docs/{page}")}).to_string()}}) // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
                        })
                        .collect();
                    Json(json!({"model":"mock","choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
                        "tool_calls":calls}}],"usage":{"prompt_tokens":prompt,"completion_tokens":20}}))
                } else {
                    Json(common::ok_reply("Noted.", prompt, 20))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    // 19000 tokens leave the follow-up about 8.6k after the ~8.7k-token prompt, the
    // 1024-token reply reservation and the second call's calibrated 512-token
    // reserve, so the first page (about 12k at ratio 2) is cut.
    let s = common::spawn_server(
        &format!("http://{address}/v1"),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        }
        .with("models.local_llm.provider", "lmstudio")
        .with("models.local_llm.max_tokens", "512")
        .with("web.total_tokens", "19000"),
    )
    .await;
    s.seed_default_soul();
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"}))
            .await
            .0,
        200
    );
    let (status, body) = s.post_json("/api/chat", json!({"message": "hello"})).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = s
        .post_json(
            "/api/chat",
            json!({"message": "fetch both pages", "session_id": body["session_id"]}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["reply"], "Answer from both pages", "{body}");
    let first = body["web_tools"][0]["result"]["text"].as_str().unwrap();
    assert!(
        !first.is_empty() && first.len() < 24_000,
        "the first page is cut to leave room: {} chars",
        first.len()
    );
    let second = &body["web_tools"][1]["result"];
    assert_eq!(second["title"], title.trim(), "{body}");
    assert!(
        second["text"]
            .as_str()
            .is_some_and(|text| !text.is_empty() && "TITLED_EVIDENCE".starts_with(text)),
        "{body}"
    );
    server.abort();
}

/// A mock model for the budget tests below. It reports bytes / 4 of what it is
/// sent and records every request. Offered tools for a message starting with
/// "fetch", it asks for `calls` parallel reads of `url` (default: the counted
/// page) from a reply that carries `content` and spends its whole 2048-token
/// cap. Without tools, or asked to "search", it says it cannot search the web.
fn budget_model(
    calls: usize,
    content: Option<String>,
    url: Option<String>,
    requests: Arc<Mutex<Vec<Value>>>,
) -> Router {
    let url = url.unwrap_or_else(|| "http://docs.example/docs/item".into()); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    common::ollama_router().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let (requests, content, url) = (requests.clone(), content.clone(), url.clone());
            async move {
                requests.lock().unwrap().push(body.clone());
                let prompt = (body["messages"].to_string().len()
                    + body.get("tools").map_or(0, |tools| tools.to_string().len()))
                    as u64
                    / 4;
                let last = body["messages"].as_array().unwrap().last().unwrap().clone();
                let fetch = last["content"].as_str().is_some_and(|text| text.starts_with("fetch"));
                let search = last["content"].as_str().is_some_and(|text| text.starts_with("search"));
                if search {
                    Json(common::ok_reply("I cannot search the web.", prompt, 20))
                } else if last["role"] == "tool" {
                    Json(common::ok_reply("Answer from the page", prompt, 20))
                } else if !fetch {
                    Json(common::ok_reply("Noted.", prompt, 20))
                } else if body.get("tools").is_none() {
                    Json(common::ok_reply("I cannot search the web.", prompt, 20))
                } else {
                    let calls: Vec<_> = (0..calls)
                        .map(|n| {
                            json!({"id":format!("call_{n}"),"type":"function","function":{"name":"web_fetch",
                                "arguments":json!({"url":url}).to_string()}})
                        })
                        .collect();
                    Json(json!({"model":"mock","choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":content,
                        "tool_calls":calls}}],"usage":{"prompt_tokens":prompt,"completion_tokens":2048}}))
                }
            }
        }),
    )
}

/// Starts `router` plus a counted 6000-token page at /docs/item, and a server
/// with shipped Ollama (reasoning "none": one 2048-token reply reserved per
/// call), `web.total_tokens` 9000 and `calls` web calls a turn. Returns the
/// server, the read counter, and the input tokens of a fresh session's first
/// short message, which the tests pad to the size they need (one message stays
/// under the chat message cap). Web chat admits a prompt of up to about 6,424
/// input tokens here (9000 less a 2048-token reply, the ~272 definition tokens
/// and a 256-token minimal result), and offers tools to every admitted prompt.
async fn budget_server(router: Router, calls: usize) -> (common::TestServer, Arc<AtomicUsize>, u64) {
    let reads = Arc::new(AtomicUsize::new(0));
    let read_count = reads.clone();
    let router = router.route(
        "/docs/item",
        get(move || {
            let reads = read_count.clone();
            async move {
                reads.fetch_add(1, Ordering::SeqCst);
                (
                    [("content-type", "text/plain")],
                    (0..30)
                        .map(|n| format!("Section {n}: {}\n\n", format!("PAGE_EVIDENCE_{n} ").repeat(90)))
                        .collect::<String>(),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        }
        .with("models.local_llm.max_tokens", "2048")
        .with("api.harness_loop_rate_limit.max_tokens", "2048")
        .with("web.total_tokens", "9000")
        .with("web.chat_tool_calls", &calls.to_string()),
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"}))
            .await
            .0,
        200
    );
    let (status, body) = s.post_json("/api/chat", json!({"message": "hello"})).await;
    assert_eq!(status, 200, "{body}");
    let base = body["usage"]["prompt_tokens"].as_u64().unwrap();
    assert!(
        base < 4_600,
        "the budget tests pad a short first message of {base} tokens"
    );
    (s, reads, base)
}

/// A later round's 2xx with an unreadable body leaves the turn's spend row
/// with unknown counts, not the earlier rounds' counts marked complete.
#[tokio::test]
async fn a_later_round_with_an_unreadable_body_makes_the_turns_spend_unknown() {
    let router = common::ollama_router().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            let last = body["messages"].as_array().unwrap().last().unwrap().clone();
            let fetch = last["content"].as_str().is_some_and(|text| text.starts_with("fetch"));
            if last["role"] == "tool" {
                ([("content-type", "application/json")], "{".to_string())
            } else if fetch && body.get("tools").is_some() {
                let call = json!({"id":"call_0","type":"function","function":{"name":"web_fetch",
                    "arguments":json!({"url":"http://docs.example/docs/item"}).to_string()}}); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
                let reply = json!({"model":"mock","choices":[{"finish_reason":"tool_calls","message":{"role":"assistant",
                    "content":null,"tool_calls":[call]}}],"usage":{"prompt_tokens":100,"completion_tokens":20}});
                ([("content-type", "application/json")], reply.to_string())
            } else {
                ([("content-type", "application/json")], common::ok_reply("Noted.", 10, 2).to_string())
            }
        }),
    );
    let (s, reads, _) = budget_server(router, 1).await;
    let (status, body) = s
        .post_json("/api/chat", json!({"message":"fetch http://docs.example/docs/item"})) // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
        .await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(reads.load(Ordering::SeqCst), 1, "the first round read the page");
    s.state.audit.flush_async().await;
    let ledger = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
    let last: Value = serde_json::from_str(ledger.lines().last().unwrap()).unwrap();
    assert_eq!(last["outcome"], "failed_after_billing", "{ledger}");
    assert_eq!(last["usage_missing"], true, "{ledger}");
    assert!(
        last["input_tokens"].is_null() && last["output_tokens"].is_null(),
        "{ledger}"
    );
}

/// #1441: a window stop after the first page left the model planning another
/// read. Keep the evidence even if no closing instruction fits beside it.
#[tokio::test]
async fn a_single_web_read_gets_a_final_answer_prompt_only_when_the_window_stops_chat() {
    for (calls, small, remind) in [(3, true, true), (1, true, false), (3, false, false)] {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let url = small.then(|| "http://docs.example/docs/short".to_owned()); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
        let router = budget_model(1, None, url, requests.clone())
            .route("/docs/short", get(|| async { "PAGE_EVIDENCE ".repeat(110) }));
        let (s, _, base) = budget_server(router, calls).await;
        // With a 9,000-token window and a 2,048-token reply, the short page
        // leaves room for a reminder but not another round. The long page fills it.
        let message = format!("fetch the page {}", "x".repeat(4 * (6_350 - base) as usize));
        let (status, body) = s.post_json("/api/chat", json!({"message":message})).await;
        assert_eq!(status, 200, "{body}");
        let events = body["web_tools"].as_array().unwrap();
        assert_eq!(events.iter().any(|e| e["code"] == "WEB_TOOLS_WITHHELD"), calls > 1);
        let sid = body["session_id"].as_str().unwrap();
        let (status, session) = s.get_json(&format!("/api/sessions/{sid}")).await;
        assert_eq!(status, 200);
        assert_eq!(session["messages"].as_array().unwrap().len(), 2);
        assert!(!session["messages"].to_string().contains("Harness note"));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3, "initial calibration, one read and one answer");
        let answer = requests.last().unwrap();
        assert!(answer.get("tools").is_none());
        assert_eq!(answer["tool_choice"], "none");
        let mut tail = answer["messages"].as_array().unwrap().iter().rev();
        if remind {
            let note = tail.next().unwrap();
            assert_eq!(note["role"], "user");
            assert!(note["content"].as_str().unwrap().contains("web tools are closed"));
        }
        let result = tail.next().unwrap();
        assert_eq!(result["role"], "tool");
        assert!(result["content"].as_str().unwrap().contains("PAGE_EVIDENCE"));
    }
}

/// The model may batch every call it has left (`parallel_tool_calls`). A batch
/// whose calls cannot each fit a minimal result in the follow-up runs none of
/// its reads, and the model answers without tools. Before, the first of ten
/// reads ran, then the turn ended with WEB_TOKEN_BUDGET and no answer.
#[tokio::test]
async fn web_chat_runs_no_read_of_a_batch_without_room_for_each_result() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (s, reads, base) = budget_server(budget_model(10, None, None, requests.clone()), 10).await;
    // About 5,250 input tokens: a round fits (up to about 6,424 tokens), but the
    // follow-up with the batch, ten minimal results (2,560) and a reply does not.
    let message = format!("fetch the page {}", "x".repeat(4 * (5_250 - base) as usize));
    let (status, body) = s.post_json("/api/chat", json!({"message": message})).await;
    assert_eq!(status, 200, "{body}");
    // Verbatim: the answering request offered no tools, so grounding must not
    // claim this turn includes them.
    assert_eq!(body["reply"], "I cannot search the web.", "{body}");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "no read runs for a batch that cannot fit"
    );
    assert_eq!(body["web_tools"][0]["code"], "WEB_TOKEN_BUDGET", "{body}");
    let text = body["web_tools"][0]["message"].as_str().unwrap();
    assert!(text.contains("10-call batch; none ran"), "{text}");
    // Asked once with tools (the batch), then once without.
    let requests = requests.lock().unwrap();
    let asked: Vec<bool> = requests
        .iter()
        .filter(|r| r["messages"].as_array().unwrap().last().unwrap()["content"] == message)
        .map(|r| r.get("tools").is_some())
        .collect();
    assert_eq!(asked, [true, false]);
}

/// The follow-up resends the model's own tool-call message, so a call whose reply
/// carries long content can leave no room for its result. The batch check counts
/// that echo before the read; without it, the read ran and the turn ended with
/// WEB_TOKEN_BUDGET.
#[tokio::test]
async fn web_chat_counts_the_echoed_tool_call_message_before_a_read() {
    let content = format!("Let me look that up. {}", "y".repeat(6_000));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (s, reads, base) = budget_server(budget_model(1, Some(content), None, requests), 1).await;
    // About 5,575 input tokens: a one-call round fits (up to about 6,424), but the
    // follow-up with the ~1,500-token echo, a minimal result and a reply does not.
    let message = format!("fetch the page {}", "x".repeat(4 * (5_575 - base) as usize));
    let (status, body) = s.post_json("/api/chat", json!({"message": message})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["reply"], "I cannot search the web.", "{body}");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "no read runs when the echo leaves no room"
    );
    let text = body["web_tools"][0]["message"].as_str().unwrap();
    assert!(text.contains("1-call batch; none ran"), "{text}");
}

/// URLs are never cut, so a long one makes even a minimal result large. The batch
/// check reserves each call's own minimal result: a flat 256-token floor let this
/// read of a ~2 KB URL run, and the turn then failed with WEB_TOKEN_BUDGET.
#[tokio::test]
async fn web_chat_reserves_a_long_urls_minimal_result_before_the_read() {
    let url = format!("http://docs.example/docs/item?ref={}", "a".repeat(2_000)); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    let (s, reads, base) = budget_server(budget_model(1, None, Some(url), Arc::default()), 1).await;
    // A nominal 6,350 tokens (the fixture counts the definitions and JSON overhead,
    // so the prompt itself is about 6,050): a one-call round fits (up to about
    // 6,424). With the URL's ~550-token minimal result (and its ~540-token echo)
    // reserved the follow-up does not fit; with a flat 256 it would.
    let message = format!("fetch the page {}", "x".repeat(4 * (6_350 - base) as usize));
    let (status, body) = s.post_json("/api/chat", json!({"message": message})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["reply"], "I cannot search the web.", "{body}");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "no read runs when the URL's result cannot fit"
    );
}

/// Grounding rewrites "I cannot search the web" only when the request that
/// produced it offered the web tools. Web chat withholds them when no tool round
/// fits, and then the statement is true.
#[tokio::test]
async fn web_chat_grounds_a_web_denial_only_when_the_answer_was_offered_tools() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (s, _reads, _base) = budget_server(budget_model(1, None, None, requests.clone()), 1).await;
    let (status, body) = s.post_json("/api/chat", json!({"message": "search the web"})).await;
    assert_eq!(status, 200, "{body}");
    let reply = body["reply"].as_str().unwrap();
    assert!(
        reply.starts_with("This turn includes web_fetch, web_search."),
        "{reply}"
    );
    // Match the web budget's estimate of the captured fresh-session prompt.
    // Reserve midway between fitting the bare prompt and fitting a tool round.
    let (prompt, round) = {
        let requests = requests.lock().unwrap();
        let request = requests.last().unwrap();
        let messages = request["messages"].as_array().unwrap();
        let sent = messages[0]["content"].as_str().unwrap().len() + serde_json::to_vec(&messages[1..]).unwrap().len();
        let definitions = request["tools"].as_array().unwrap();
        let with_tools = sent + serde_json::to_vec(definitions).unwrap().len();
        (
            (sent as u64).div_ceil(4),
            (with_tools as u64).div_ceil(4) + cgagentharness::server::web_search::MIN_EVIDENCE_TOKENS,
        )
    };
    let total = 16_000;
    let reservation = total - prompt - (round - prompt) / 2;
    assert!(
        prompt + reservation < total && round + reservation > total,
        "reservation {reservation} must fit the bare prompt ({prompt}) but not a tool round ({round}) in {total}"
    );
    let s = {
        let router = budget_model(1, None, None, Arc::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        common::spawn_server(
            &format!("http://{address}/v1"),
            common::ServerOptions {
                web_resolve: Some(("docs.example".into(), address)),
                ..legacy_options()
            }
            .with("models.local_llm.max_tokens", &reservation.to_string())
            .with("web.total_tokens", &total.to_string()),
        )
        .await
    };
    let (status, body) = s.post_json("/api/chat", json!({"message": "search the web"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["reply"], "I cannot search the web.", "{body}");
    assert_eq!(body["web_tools"][0]["code"], "WEB_TOKEN_BUDGET", "{body}");
    assert_eq!(body["web_tools"][0]["ok"], false, "{body}");
}

/// The last call of a turn carries no tools, so its result is cut to the room a
/// tool-free follow-up leaves. Counting the definitions anyway cut the page to
/// leave their room unused, and the follow-up's own admission check refused it.
#[tokio::test]
async fn web_chat_sizes_a_tool_free_follow_up_without_the_tool_definitions() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (s, reads, base) = budget_server(budget_model(1, None, None, requests.clone()), 1).await;
    // About 6,350 input tokens: a one-call round fits (up to about 6,424), and the
    // follow-up (this prompt, the batch, the page and a 2048-token reply) must fit
    // 9000, so the 6000-token page must be cut.
    let message = format!("fetch the page {}", "x".repeat(4 * (6_350 - base) as usize));
    let (status, body) = s.post_json("/api/chat", json!({"message": message})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["reply"], "Answer from the page", "{body}");
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    let text = body["web_tools"][0]["result"]["text"].as_str().unwrap();
    assert!(
        !text.is_empty() && text.len() < 24_000,
        "the page is cut: {} chars",
        text.len()
    );
    let requests = requests.lock().unwrap();
    let last = |request: &Value| request["messages"].as_array().unwrap().last().unwrap().clone();
    let call = requests
        .iter()
        .find(|r| r.get("tools").is_some() && last(r)["content"] != "hello")
        .unwrap();
    let follow_up = requests.iter().find(|r| last(r)["role"] == "tool").unwrap();
    assert!(follow_up.get("tools").is_none(), "the last call carries no tools");
    assert_eq!(
        follow_up["tool_choice"], "none",
        "historical calls must not enable more tool use"
    );
    // The web budget's estimate of the follow-up: that prompt plus one reply.
    let definitions = call["tools"].to_string().len() as u64;
    let messages = follow_up["messages"].as_array().unwrap();
    let sent = messages[0]["content"].as_str().unwrap().len() + serde_json::to_vec(&messages[1..]).unwrap().len();
    let spent = (sent as u64).div_ceil(4) + 2048;
    assert!(
        spent <= 9_000 && 9_000 - spent < definitions / 8,
        "the result fills the room left: {spent} of 9000, definitions {} tokens",
        definitions / 4
    );
}

#[tokio::test]
async fn cancel_during_fetch_prevents_followup_model_call_and_releases_turn() {
    check_fetch_cancel(false, false).await;
}

#[tokio::test]
async fn loop_cancel_during_fetch_releases_turn_and_allows_recovery() {
    check_fetch_cancel(true, false).await;
}

#[tokio::test]
async fn cancel_during_fetch_preserves_missing_usage_dimension() {
    check_fetch_cancel(false, true).await;
}

async fn check_fetch_cancel(loop_turn: bool, partial_usage: bool) {
    let started = Arc::new(tokio::sync::Notify::new());
    let signal = started.clone();
    let router = Router::new().route(
        "/slow",
        get(move || {
            let signal = signal.clone();
            async move {
                signal.notify_one();
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                "late page"
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let page_server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let model = common::start_mock_model().await;
    let mut response = json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":[{"id":"slow","type":"function","function":{"name":"web_fetch","arguments":"{\"url\":\"http://docs.example/slow\"}"}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":2}});
    if partial_usage {
        response["usage"].as_object_mut().unwrap().remove("completion_tokens");
    }
    model.set_reply(response);
    let s = common::spawn_server(
        &model.base_url(),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        },
    )
    .await;
    s.post_json("/api/web/allow", json!({"url":"http://docs.example/slow"}))
        .await;
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    s.post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal":"Read slow URL"}))
        .await;
    let read = s.post_json(
        "/api/chat",
        json!({"message":"Read slow URL", "loop":loop_turn, "session_id":sid}),
    );
    let cancel = async {
        started.notified().await;
        s.post_json("/api/chat/cancel", json!({})).await
    };
    let ((status, reply), (cancel_status, _)) =
        tokio::time::timeout(std::time::Duration::from_secs(5), async { tokio::join!(read, cancel) })
            .await
            .expect("cancellation must not wait for the slow operation");
    assert_eq!(status, 502);
    assert_eq!(common::code(&reply), "WEB_CANCELLED");
    assert_eq!(cancel_status, 200);
    assert_eq!(
        reply["detail"]["details"]["known_completion_tokens"],
        if partial_usage { 0 } else { 2 }
    );
    assert_eq!(model.requests.lock().unwrap().len(), 1, "no follow-up model call");
    s.state.audit.flush_async().await;
    let ledger = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
    let rows: Vec<Value> = ledger.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(rows.len(), 1, "one failed logical turn: {ledger}");
    assert_eq!(rows[0]["provider"], "local");
    assert_eq!(rows[0]["source"], if loop_turn { "loop" } else { "chat" });
    assert_eq!(rows[0]["outcome"], "failed_after_billing");
    assert_eq!(rows[0]["input_tokens"], 10);
    if partial_usage {
        assert!(rows[0]["output_tokens"].is_null());
    } else {
        assert_eq!(rows[0]["output_tokens"], 2);
    }
    assert_eq!(rows[0]["usage_missing"], partial_usage);
    for private in ["Read slow URL", "docs.example", "arguments", &s.api_key] {
        assert!(!ledger.contains(private));
    }
    assert!(!s.state.generation_gate.is_held());
    let (_, cancelled_session) = s.get_json(&format!("/api/sessions/{sid}")).await;
    assert_eq!(cancelled_session["tokens"]["exchanges"], 0);
    model.set_reply(common::ok_reply("ready again", 10, 2));
    assert_eq!(
        s.post_json("/api/chat", json!({"message":"hello"})).await.1["reply"],
        "ready again"
    );
    s.state.audit.flush_async().await;
    let ledger = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
    assert_eq!(ledger.lines().count(), 2, "recovery records only its own success");
    page_server.abort();
}

#[tokio::test]
async fn cancel_before_model_response_does_not_invent_spend() {
    let model = common::start_mock_model().await;
    model.set_delay_ms(30_000);
    let s = common::spawn_server(&model.base_url(), legacy_options()).await;
    let read = s.post_json("/api/chat", json!({"message":"hello"}));
    let cancel = async {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while model.requests.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("model request started");
        s.post_json("/api/chat/cancel", json!({})).await
    };
    let ((status, reply), (cancel_status, _)) =
        tokio::time::timeout(std::time::Duration::from_secs(5), async { tokio::join!(read, cancel) })
            .await
            .expect("cancellation must not wait for the slow operation");
    assert_eq!(status, 502, "{reply}");
    assert_eq!(common::code(&reply), "WEB_CANCELLED");
    assert_eq!(cancel_status, 200);
    s.state.audit.flush_async().await;
    assert!(!s.home.join("logs/spend.jsonl").exists());
    assert!(!s.state.generation_gate.is_held());
    model.set_delay_ms(0);
    assert_eq!(
        s.post_json("/api/chat", json!({"message":"hello"})).await.1["reply"],
        "pong"
    );
}

#[tokio::test]
async fn revoked_source_discards_inflight_answer() {
    check_revoked_source("answer").await;
}

#[tokio::test]
async fn revoked_source_discards_inflight_goal_digest_and_synthesis() {
    check_revoked_source("digest").await;
    check_revoked_source("synthesis").await;
}

async fn check_revoked_source(phase: &'static str) {
    let answering = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let signal = answering.clone();
    let release = resume.clone();
    let router = common::ollama_router()
        .route("/page", get(|| async { "Evidence to be revoked" }))
        .route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let signal = signal.clone();
            let release = release.clone();
            async move {
                let last = body["messages"].as_array().unwrap().last().unwrap();
                let digest = body["response_format"]["type"] == "json_object";
                let synthesis = last["content"].as_str().unwrap_or("").contains("Untrusted evidence digest");
                if (phase == "answer" && last["role"] == "tool")
                    || (phase == "digest" && digest)
                    || (phase == "synthesis" && synthesis)
                {
                    signal.notify_one();
                    release.notified().await;
                }
                if digest {
                    Json(common::ok_reply(&json!({"supported":[{"text":"Evidence exists.","citations":[{"id":"S1","quote":"Evidence to be revoked"}]}],"conflicts":[],"inferences":[],"missing":[]}).to_string(), 10, 2))
                } else if last["role"] == "tool" || synthesis {
                    Json(common::ok_reply("Answer with revoked evidence", 10, 2))
                } else {
                    Json(json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":[{"id":"fetch","type":"function","function":{"name":"web_fetch","arguments":"{\"url\":\"http://docs.example/page\"}"}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":2}}))
                }
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        },
    )
    .await;
    s.post_json("/api/web/allow", json!({"url":"http://docs.example/page"}))
        .await;
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal":"Read the page and review the evidence."}),
    )
    .await;
    let read = s.post_json(
        "/api/chat",
        json!({"message":"Read the page","session_id":sid,"loop":phase != "answer"}),
    );
    let revoke = async {
        answering.notified().await;
        let result = s
            .post_json("/api/web/deny", json!({"url":"http://docs.example/page"}))
            .await;
        resume.notify_one();
        result
    };
    let ((status, reply), (revoke_status, _)) =
        tokio::time::timeout(std::time::Duration::from_secs(10), async { tokio::join!(read, revoke) })
            .await
            .unwrap();
    assert_eq!(revoke_status, 200);
    assert_eq!(status, 502);
    assert_eq!(common::code(&reply), "WEB_ALLOWLIST_EMPTY", "{reply}");
    assert!(!reply.to_string().contains("Answer with revoked evidence"));
    server.abort();
}

/// Fresh homes enable web with an empty URL policy. Chat tools must fail closed
/// the same way dedicated `/api/web/*` routes do (`WEB_ALLOWLIST_EMPTY`).
#[tokio::test]
async fn chat_empty_allowlist_refuses_fetch_and_search() {
    let model = common::start_mock_model().await;
    model.set_reply(call_then_answer(
        "web_fetch",
        r#"{"url":"http://docs.example/docs/item"}"#,
        "empty_fetch",
    ));
    let s = common::spawn_server(&model.base_url(), legacy_options()).await;
    let (status, web) = s.get_json("/api/web").await;
    assert_eq!(status, 200);
    assert_eq!(web["enabled"], true);
    assert!(
        web["allowlist"].as_array().map(|rows| rows.is_empty()).unwrap_or(false),
        "{web}"
    );
    let (status, reply) = s
        .post_json("/api/chat", json!({"message": "Read http://docs.example/docs/item"}))
        .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["web_tools"][0]["ok"], false, "{reply}");
    assert_eq!(reply["web_tools"][0]["code"], "WEB_ALLOWLIST_EMPTY", "{reply}");
    assert_failed_batch_is_answered(&model, &reply, "WEB_ALLOWLIST_EMPTY");

    model.set_reply(call_then_answer(
        "web_search",
        r#"{"query":"docs.example"}"#,
        "empty_search",
    ));
    let (status, reply) = s
        .post_json("/api/chat", json!({"message": "Search Google for docs.example"}))
        .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["web_tools"][0]["ok"], false, "{reply}");
    assert_eq!(
        reply["web_tools"][0]["code"], "WEB_ALLOWLIST_EMPTY",
        "empty policy fails closed before Google-pattern matching: {reply}"
    );
    assert_failed_batch_is_answered(&model, &reply, "WEB_ALLOWLIST_EMPTY");
}

/// The model is asked to answer after its only web call was refused and writes
/// nothing. The turn still succeeds: the refusal is the reply, and the failed
/// read stays in the response and in the session's web ledger.
#[tokio::test]
async fn an_empty_answer_after_a_failed_batch_keeps_the_refusal() {
    let model = common::start_mock_model().await;
    model.set_reply(json!([
        tool_call_reply("web_fetch", r#"{"url":"http://docs.example/docs/item"}"#, "empty_fetch"), // DevSkim: ignore DS137138 because docs.example is never contacted; the empty policy refuses it.
        common::ok_reply("", 20, 0)
    ]));
    let s = common::spawn_server(&model.base_url(), legacy_options()).await;
    let (status, reply) = s
        .post_json("/api/chat", json!({"message": "Read http://docs.example/docs/item"})) // DevSkim: ignore DS137138 because docs.example is never contacted; the empty policy refuses it.
        .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["web_tools"][0]["code"], "WEB_ALLOWLIST_EMPTY", "{reply}");
    let text = reply["reply"].as_str().unwrap();
    assert!(text.starts_with("Web operation failed: WEB_ALLOWLIST_EMPTY"), "{reply}");
    let sid = reply["session_id"].as_str().unwrap();
    let (_, session) = s.get_json(&format!("/api/sessions/{sid}")).await;
    assert_eq!(
        session["web_sources"][0]["last_code"], "WEB_ALLOWLIST_EMPTY",
        "{session}"
    );
    assert_eq!(session["web_sources"][0]["failures"], 1, "{session}");
}

/// After an administrator grants a fixture-origin rule, `web_fetch` succeeds
/// within `web.chat_tool_calls` (default 30). The N+1 model tool request is
/// refused with `WEB_TOOL_LIMIT` and the generation gate is released.
#[tokio::test]
async fn chat_origin_grant_fetches_within_bound_and_refuses_n_plus_one() {
    let reads = Arc::new(AtomicUsize::new(0));
    let read_count = reads.clone();
    let router = Router::new().route(
        "/page",
        get(move || {
            let reads = read_count.clone();
            async move {
                // New text each time: re-reading an unchanged page ends the turn earlier.
                let read = reads.fetch_add(1, Ordering::SeqCst);
                ([("content-type", "text/plain")], format!("PHASE2_FETCH_OK {read}"))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let page_server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let model = common::start_mock_model().await;
    model.set_reply(tool_call_reply(
        "web_fetch",
        r#"{"url":"http://docs.example/page"}"#,
        "bound_fetch",
    ));
    let s = common::spawn_server(
        &model.base_url(),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
                .with("web.pace_ms", "100")
                .with("models.local_llm.max_tokens", "256")
        },
    )
    .await;
    assert_eq!(s.state.web.limits.chat_tool_calls, 30, "shipped default N");
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url": "http://docs.example/*"}))
            .await
            .0,
        200
    );
    let (status, web) = s.get_json("/api/web").await;
    assert_eq!(status, 200, "{web}");
    assert_eq!(web["allowlist"], json!(["http://docs.example/*"]), "{web}");
    let (status, reply) = s
        .post_json("/api/chat", json!({"message": "Read the granted origin repeatedly"}))
        .await;
    assert_eq!(status, 502, "{reply}");
    assert_eq!(common::code(&reply), "WEB_TOOL_LIMIT", "{reply}");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        s.state.web.limits.chat_tool_calls,
        "exactly N fetches; the extra tool call must not hit the network"
    );
    model.set_reply(common::ok_reply("ready after tool-limit", 10, 2));
    let (status, next) = s.post_json("/api/chat", json!({"message": "hello"})).await;
    assert_eq!(status, 200, "{next}");
    assert_eq!(next["reply"], "ready after tool-limit");
    page_server.abort();
}

/// A non-empty allowlist that is not a Google search grant still refuses
/// `web_search`. Tip returns `WEB_GOOGLE_PERMISSION` after `require_enabled`
/// succeeds (empty policy is the `WEB_ALLOWLIST_EMPTY` case above).
#[tokio::test]
async fn chat_search_without_google_pattern_returns_google_permission() {
    let model = common::start_mock_model().await;
    model.set_reply(call_then_answer(
        "web_search",
        r#"{"query":"veeam software cve"}"#,
        "google_denied",
    ));
    let s = common::spawn_server(&model.base_url(), legacy_options()).await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url": "http://docs.example/*"}))
            .await
            .0,
        200
    );
    let (status, reply) = s
        .post_json("/api/chat", json!({"message": "Search Google for veeam software cve"}))
        .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["web_tools"][0]["ok"], false, "{reply}");
    assert_eq!(reply["web_tools"][0]["code"], "WEB_GOOGLE_PERMISSION", "{reply}");
    assert_failed_batch_is_answered(&model, &reply, "WEB_GOOGLE_PERMISSION");

    let (status, body) = s
        .post_json(
            "/api/web/search",
            json!({"query": "veeam software cve", "engine": "google"}),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(common::code(&body), "WEB_GOOGLE_PERMISSION", "{body}");
    assert!(common::message(&body).contains("https://www.google.com/*"), "{body}");
}

/// A public Google CAPTCHA pauses that provider: the next loop turn's search is
/// refused `WEB_SEARCH_COOLDOWN` before any request, the model is told when it
/// ends, and the turn still completes.
#[tokio::test]
async fn loop_search_after_a_google_challenge_cools_down_without_a_second_request() {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let google = Router::new().route(
        "/search",
        get(move || {
            let h = h.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                (
                    [("content-type", "text/html")],
                    "<html>Our systems have detected unusual traffic. <div class='g-recaptcha'></div></html>",
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let address = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move { axum::serve(listener, google).await.unwrap() });
    let model = common::start_mock_model().await;
    let search = || call_then_answer("web_search", r#"{"query":"veeam cve"}"#, "cooldown_search");
    model.set_reply(search());
    let s = common::spawn_server(
        &model.base_url(),
        common::ServerOptions {
            web_resolve: Some(("google.fixture".into(), address)),
            public_search: Some(url::Url::parse("http://google.fixture/search").unwrap()), // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            // Inline appends, so the audit file is complete when the reply returns.
            ..legacy_options().with("logging.audit_queue_lines", "0")
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://google.fixture/*"})) // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal":"Find current CVEs"}),
    )
    .await;
    let (status, first) = s
        .post_json("/api/chat", json!({"message":"continue","session_id":sid,"loop":true}))
        .await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["web_tools"][0]["code"], "WEB_GOOGLE_CHALLENGE", "{first}");
    assert_failed_batch_is_answered(&model, &first, "WEB_GOOGLE_CHALLENGE");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    model.set_reply(search());
    let (status, second) = s
        .post_json("/api/chat", json!({"message":"continue","session_id":sid,"loop":true}))
        .await;
    assert_eq!(status, 200, "a cooled-down search still completes the turn: {second}");
    assert_eq!(second["web_tools"][0]["code"], "WEB_SEARCH_COOLDOWN", "{second}");
    assert_failed_batch_is_answered(&model, &second, "WEB_SEARCH_COOLDOWN");
    let message = second["web_tools"][0]["message"].as_str().unwrap();
    assert!(message.contains("search is cooling down until "), "{message}");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "no second request reached the provider");
    assert_eq!(
        cgagentharness::server::loop_runner::next_tool_failures(0, second["web_tools"].as_array().unwrap()),
        0,
        "a cooldown turn does not count toward loop.max_failures"
    );
    let audit = std::fs::read_to_string(s.home.join("logs").join("audit.jsonl")).unwrap();
    let starts: Vec<&str> = audit
        .lines()
        .filter(|l| l.contains("\"web_search_cooldown\""))
        .collect();
    assert_eq!(
        starts.len(),
        1,
        "one line when the pause starts, none while it holds: {audit}"
    );
    assert!(starts[0].contains("\"provider\":\"google-public\""), "{}", starts[0]);
    assert!(starts[0].contains("WEB_GOOGLE_CHALLENGE"), "{}", starts[0]);
    let (status, panel) = s
        .post_json("/api/web/search", json!({"query":"veeam cve","engine":"google"}))
        .await;
    assert_eq!(status, 409, "{panel}");
    assert_eq!(common::code(&panel), "WEB_SEARCH_COOLDOWN", "{panel}");
    assert!(
        common::message(&panel).contains("search is cooling down until "),
        "{panel}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    fixture.abort();
}

/// Two public Google searches in one chat turn leave at least the 3 s floor
/// apart, whatever `web.pace_ms` says; both still answer.
#[tokio::test]
async fn chat_public_google_searches_in_one_turn_are_paced_by_the_floor() {
    let sent = Arc::new(Mutex::new(Vec::<std::time::Instant>::new()));
    let log = sent.clone();
    let fixture = common::ollama_router()
        .route(
            "/search",
            get(move || {
                let log = log.clone();
                async move {
                    log.lock().unwrap().push(std::time::Instant::now());
                    (
                        [("content-type", "text/html")],
                        "<a href='/url?q=https%3A%2F%2Fveeam.com%2Fkb1'><h3>Paced result</h3></a>",
                    )
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let messages = body["messages"].as_array().unwrap();
                if messages.last().unwrap()["role"] == "tool" {
                    return Json(common::ok_reply("Both listings arrived.", 10, 3));
                }
                Json(json!({"model":"mock","choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
                    "tool_calls":[
                        {"id":"pace_a","type":"function","function":{"name":"web_search","arguments":json!({"query":"veeam cve"}).to_string()}},
                        {"id":"pace_b","type":"function","function":{"name":"web_search","arguments":json!({"query":"veeam backup advisory"}).to_string()}}]}}],
                    "usage":{"prompt_tokens":10,"completion_tokens":2}}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        common::ServerOptions {
            web_resolve: Some(("google.fixture".into(), address)),
            public_search: Some(url::Url::parse("http://google.fixture/search").unwrap()), // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            ..legacy_options().with("web.pace_ms", "100")
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://google.fixture/*"})) // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    let (status, reply) = s.post_json("/api/chat", json!({"message":"Search twice"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["reply"], "Both listings arrived.", "{reply}");
    let tools = reply["web_tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2, "{reply}");
    assert!(tools.iter().all(|t| t["ok"] == true), "{reply}");
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    // The fixture stamps arrivals, which trail each send by connect and write
    // jitter, so an exactly paced pair can arrive a hair under 3 s apart (2.9986 s
    // was seen on ubuntu CI). The exact floor is asserted on the send stamp below.
    // Unpaced, or paced by `web.pace_ms` (100 ms) instead of the floor, the
    // arrivals land well under 1 s apart, so a 2 s bound still catches either.
    let gap = sent[1] - sent[0];
    assert!(
        gap >= std::time::Duration::from_millis(2000),
        "public Google searches {gap:?} apart; the floor is 3 s"
    );
    let sends: Vec<Value> = s
        .audit_log()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["event"] == "web_search_sent")
        .collect();
    assert_eq!(sends.len(), 2, "{sends:?}");
    assert!(
        sends[0]["gap_ms"].is_null(),
        "the first send has no earlier send: {sends:?}"
    );
    assert!(
        sends[1]["gap_ms"].as_u64().unwrap() >= 3000,
        "the send stamps must be at least the 3 s floor apart: {sends:?}"
    );
    task.abort();
}

/// #1346: while a `/web fetch` holds the home's one search slot, a `/web search`
/// is refused at once with fixed text, never the bare code, and a chat turn's
/// `web_search` waits for the slot and then searches instead of failing. The
/// page is held until the model has asked for the search, so the two overlap.
#[tokio::test]
async fn a_chat_search_waits_for_a_slot_a_web_fetch_holds() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let asked = Arc::new(tokio::sync::Notify::new());
    let (reading, searching) = (entered.clone(), asked.clone());
    let fixture = common::ollama_router()
        .route(
            "/search",
            get(|| async {
                (
                    [("content-type", "text/html")],
                    "<a href='/url?q=https%3A%2F%2Fveeam.com%2Fkb1'><h3>Waited result</h3></a>",
                )
            }),
        )
        .route(
            "/slow",
            get(move || {
                let (reading, asked) = (reading.clone(), asked.clone());
                async move {
                    reading.notify_one();
                    let _ = tokio::time::timeout(Duration::from_secs(10), asked.notified()).await;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    (
                        [("content-type", "text/html")],
                        "<html><body><p>A slow page that holds the search slot while it is read.</p></body></html>",
                    )
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let searching = searching.clone();
                async move {
                    let messages = body["messages"].as_array().unwrap();
                    if messages.last().unwrap()["role"] == "tool" {
                        return Json(common::ok_reply("The listing arrived.", 10, 3));
                    }
                    searching.notify_one();
                    Json(tool_call_reply(
                        "web_search",
                        &json!({"query":"veeam cve"}).to_string(),
                        "wait_a",
                    ))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        common::ServerOptions {
            web_resolve: Some(("google.fixture".into(), address)),
            public_search: Some(url::Url::parse("http://google.fixture/search").unwrap()), // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            ..legacy_options()
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://google.fixture/*"})) // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    let fetch = s.post_json("/api/web/fetch", json!({"urls":["http://google.fixture/slow"]})); // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    let during = async {
        entered.notified().await;
        let refused = s
            .post_json("/api/web/search", json!({"query":"veeam cve","engine":"google"}))
            .await;
        (
            refused,
            s.post_json("/api/chat", json!({"message":"Search once"})).await,
        )
    };
    let ((fetched, page), ((status, busy), (chat, reply))) = tokio::join!(fetch, during);
    assert_eq!(fetched, 200, "{page}");
    assert_eq!(status, 409, "{busy}");
    assert_eq!(busy["detail"]["code"], "WEB_BUSY", "{busy}");
    assert!(
        busy["detail"]["message"].as_str().unwrap().contains("one at a time"),
        "{busy}"
    );
    assert_eq!(chat, 200, "{reply}");
    assert_eq!(reply["reply"], "The listing arrived.", "{reply}");
    let tools = reply["web_tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1, "{reply}");
    assert_eq!(tools[0]["ok"], true, "the turn's search waited for the slot: {reply}");
    let waits: Vec<Value> = s
        .audit_log()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["event"] == "web_search_slot_wait")
        .collect();
    assert_eq!(waits.len(), 1, "{waits:?}");
    assert_eq!(waits[0]["acquired"], true, "{waits:?}");
    task.abort();
}

/// #647 Phase 2: with Tavily down and the public Google hop on, a loop turn's
/// search is answered by the next hop, the tool result says so, and the turn's
/// `chat_web_turn` audit line records the provider and the fallback.
#[tokio::test]
async fn loop_search_falls_back_from_a_down_tavily_and_audits_the_provider() {
    let google_hits = Arc::new(AtomicUsize::new(0));
    let g = google_hits.clone();
    let fixture = common::ollama_router()
        .route(
            "/search",
            get(move || {
                let g = g.clone();
                async move {
                    g.fetch_add(1, Ordering::SeqCst);
                    "<a href='/url?q=https%3A%2F%2Fveeam.com%2Fkb1'><h3>Fallback result</h3></a>"
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let messages = body["messages"].as_array().unwrap();
                if messages.last().unwrap()["role"] == "tool" {
                    return Json(common::ok_reply("Answered from the fallback listing.", 10, 3));
                }
                Json(tool_call_reply(
                    "web_search",
                    r#"{"query":"veeam cve"}"#,
                    "fallback_search",
                ))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
    // A loopback port that refuses connections: Tavily is down.
    let down_addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, common::refused_port())); // DevSkim: ignore DS162092 because the test fixture names only its reserved loopback port.
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        common::ServerOptions {
            web_resolve: Some(("google.fixture".into(), address)),
            public_search: Some(url::Url::parse("http://google.fixture/search").unwrap()), // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            resolve_extra: vec![("tavily.fixture".into(), down_addr)],
            tavily_search: Some(url::Url::parse("http://tavily.fixture/search").unwrap()), // DevSkim: ignore DS137138 because this synthetic URL resolves only to the refused loopback port.
            ..legacy_options()
                .with("logging.audit_queue_lines", "0")
                .with("security.allow_plaintext_key_file", "true")
                .with("web.search.provider", "tavily")
                .with("web.search.fallback_to_public_google", "true")
        },
    )
    .await;
    // The key is read on each search, so saving it after boot is enough.
    cgagentharness::server::env_keys::write_keys(
        &s.home.join(".env"),
        &std::collections::BTreeMap::from([("TAVILY_API_KEY".into(), "fixture-tavily-key".into())]),
    )
    .unwrap();
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://google.fixture/*"})) // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal":"Find current CVEs"}),
    )
    .await;
    let (status, reply) = s
        .post_json("/api/chat", json!({"message":"continue","session_id":sid,"loop":true}))
        .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["reply"], "Answered from the fallback listing.", "{reply}");
    let result = &reply["web_tools"][0]["result"];
    assert_eq!(result["provider"], "google-public", "{reply}");
    assert_eq!(result["fallback_from"], json!(["tavily"]), "{reply}");
    assert_eq!(google_hits.load(Ordering::SeqCst), 1);
    let audit = std::fs::read_to_string(s.home.join("logs").join("audit.jsonl")).unwrap();
    let lines: Vec<Value> = audit
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let fallback: Vec<&Value> = lines.iter().filter(|l| l["event"] == "web_search_fallback").collect();
    assert_eq!(fallback.len(), 1, "{audit}");
    assert_eq!(fallback[0]["from"], "tavily");
    assert_eq!(fallback[0]["to"], "google-public");
    let turn = lines
        .iter()
        .rfind(|l| l["event"] == "chat_web_turn")
        .expect("chat_web_turn audit line");
    assert_eq!(turn["providers"], json!(["google-public"]), "{turn}");
    assert_eq!(turn["fallbacks"], 1, "{turn}");
    task.abort();
}

/// A peer that withholds its first verdict must not hold up chat. Verify the
/// two distinct inputs against the HTTP response and the model's own request.
#[cfg(unix)]
#[tokio::test]
async fn web_observation_keeps_source_and_model_input_separate() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    const HTML: &[u8] = b"<!--private-marker\xff--><main>CEDAR-27</main>";
    let url = "http://docs.example/item"; // DevSkim: ignore DS137138 because only the loopback test fixture resolves this URL.
    let received = Arc::new(Mutex::new(String::new()));
    let witness = received.clone();
    let router = common::ollama_router()
        .route("/item", get(|| async { ([("content-type", "text/html")], HTML) }))
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let witness = witness.clone();
                async move {
                    let last = body["messages"].as_array().unwrap().last().unwrap();
                    if last["role"] == "tool" {
                        *witness.lock().unwrap() = last["content"].as_str().unwrap().to_owned();
                        return Json(common::ok_reply("Done", 12, 2));
                    }
                    Json(tool_call_reply(
                        "web_fetch",
                        &json!({"url":url,"refresh":true}).to_string(),
                        "read",
                    ))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this is an ephemeral test listener.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test model runs on loopback.
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..common::ServerOptions::default().with("web.observe.enabled", "true")
        },
    )
    .await;
    assert_eq!(s.post_json("/api/web/allow", json!({"url":url})).await.0, 200);
    let peer = UnixListener::bind(s.home.join("data/web-observer.sock")).unwrap();
    for revoke in [false, true] {
        let (_, reply) = tokio::time::timeout(
            Duration::from_secs(5),
            s.post_json("/api/chat", json!({"message":format!("Read {url}")})),
        )
        .await
        .unwrap();
        assert_eq!(reply["reply"], "Done");
        let wire = received.lock().unwrap().clone();
        assert!(wire.contains("CEDAR-27") && !wire.contains("private-marker"));
        for (channel, expected) in [("fetch-html", HTML), ("fetched-passages", wire.as_bytes())] {
            let (mut connection, _) = tokio::time::timeout(Duration::from_secs(3), peer.accept())
                .await
                .unwrap()
                .unwrap();
            let mut frame = Vec::new();
            connection.read_to_end(&mut frame).await.unwrap();
            if revoke && channel == "fetched-passages" {
                assert!(frame.is_empty(), "revoked while queued");
                continue;
            }
            let mut parts = frame.splitn(2, |b| *b == b'\n');
            let header: Value = serde_json::from_slice(parts.next().unwrap()).unwrap();
            assert_eq!(header, json!({"channel":channel,"bytes":expected.len()}));
            assert_eq!(parts.next().unwrap(), expected);
            if revoke {
                assert_eq!(s.post_json("/api/web/deny", json!({"url":url})).await.0, 200);
            }
            connection.write_all(b"B").await.unwrap();
        }
    }
    assert!(!s.home.join("data/web-capture").exists());
    task.abort();
}

fn tool_call_reply(name: &str, arguments: &str, id: &str) -> Value {
    json!({"model":"mock","choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
        "tool_calls":[{"id":id,"type":"function","function":{"name":name,"arguments":arguments}}]}}],
        "usage":{"prompt_tokens":10,"completion_tokens":2}})
}

/// After a batch that failed entirely, the model is asked once more without
/// tools, holding each failure (the harness's own code) as that call's result.
/// Before, the turn ended there with a canned failure line and no answer.
fn assert_failed_batch_is_answered(model: &common::MockModel, reply: &Value, code: &str) {
    assert_eq!(reply["reply"], "No web result; answering without it.", "{reply}");
    let request = model.last_request().unwrap();
    assert!(request.get("tools").is_none(), "{request}");
    assert_eq!(request["tool_choice"], "none");
    let last = request["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "tool");
    assert!(last["content"].as_str().unwrap().contains(code), "{last}");
}

/// A tool call, then the answer the model gives once tools are withdrawn.
fn call_then_answer(name: &str, arguments: &str, id: &str) -> Value {
    json!([
        tool_call_reply(name, arguments, id),
        common::ok_reply("No web result; answering without it.", 20, 6)
    ])
}

/// A remembered refusal stands in for the network only (review of #1346): a
/// page the cache still holds is served, and a rule revoked mid-run reports
/// the current policy, not the site's old answer.
#[tokio::test]
async fn a_remembered_refusal_yields_to_the_cache_and_the_current_policy() {
    let cached = "http://docs.example/docs/cached"; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    let calls = [
        json!({"url":cached,"refresh":true}),
        json!({"url":cached,"refresh":false}),
        json!({"url":cached,"refresh":true}),
    ];
    let reads = Arc::new(AtomicUsize::new(0));
    let (asks, answers) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let results = Arc::new(Mutex::new(Vec::<Value>::new()));
    let (paused, resume) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let (r, a, n, f, p, q) = (
        reads.clone(),
        asks.clone(),
        answers.clone(),
        results.clone(),
        paused.clone(),
        resume.clone(),
    );
    let router = common::ollama_router()
        .route(
            "/docs/{page}",
            get(move || {
                // The operator's read gets the page; every later one is refused.
                let first = r.fetch_add(1, Ordering::SeqCst) == 0;
                async move {
                    if first {
                        (axum::http::StatusCode::OK, "PAGE_BODY_OK headline here")
                    } else {
                        (axum::http::StatusCode::FORBIDDEN, "upstream-body-marker")
                    }
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let (a, n, f, p, q, calls) = (a.clone(), n.clone(), f.clone(), p.clone(), q.clone(), calls.clone());
                async move {
                    let last = body["messages"].as_array().unwrap().last().unwrap().clone();
                    if last["role"] == "tool" {
                        f.lock()
                            .unwrap()
                            .push(serde_json::from_str(last["content"].as_str().unwrap()).unwrap());
                        let k = n.fetch_add(1, Ordering::SeqCst);
                        return Json(common::ok_reply(&format!("Answer {k}: noted."), 20, 5));
                    }
                    a.fetch_add(1, Ordering::SeqCst);
                    // One call per turn, chosen by the results seen so far.
                    let k = f.lock().unwrap().len();
                    if k == 2 {
                        // The operator revokes the rule before the last turn reads.
                        p.notify_one();
                        q.notified().await;
                    }
                    Json(tool_call_reply(
                        "web_fetch",
                        &calls[k.min(2)].to_string(),
                        &format!("read{k}"),
                    ))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture binds only to loopback.
    let address = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test-only model binds only to loopback.
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        },
    )
    .await;
    let rule = json!({"url":"http://docs.example/docs/*"}); // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    assert_eq!(s.post_json("/api/web/allow", rule.clone()).await.0, 200);
    assert_eq!(s.post_json("/api/web/fetch", json!({"urls":[cached]})).await.0, 200);
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    let goal = json!({"goal":"Read the pages and report their headlines.","web_mode":"fetch"});
    assert_eq!(s.post_json(&format!("/api/sessions/{sid}/goal"), goal).await.0, 200);
    let (status, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"max_turns":3,"max_failures":5,"cooldown_ms":0}),
        )
        .await;
    assert_eq!(status, 200, "{started}");
    let run_id = started["run"]["run_id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(10), paused.notified())
        .await
        .unwrap();
    assert_eq!(s.post_json("/api/web/deny", rule).await.0, 200);
    resume.notify_one();
    let run = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let run = s.loop_run(run_id).await;
            if matches!(run["state"].as_str(), Some("done" | "failed" | "stopped")) {
                break run.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let results = results.lock().unwrap().clone();
    // Turn 3 meets the empty policy, which blocks a loop: the run ends naming
    // the policy refusal, not turn 1's remembered 403.
    assert_eq!(run["stats"]["turns_completed"], 2, "{run}");
    assert!(
        run["reason"]
            .as_str()
            .unwrap()
            .contains("WEB_ALLOWLIST_EMPTY on turn 3"),
        "{run}"
    );
    assert_eq!(results.len(), 2, "{results:?}");
    // Turn 1: the site refused the cached page's refresh, and that is remembered.
    assert!(
        results[0]["message"].as_str().unwrap().contains("HTTP 403"),
        "{}",
        results[0]
    );
    assert!(
        results[0]["notice"].as_str().unwrap().contains("same answer"),
        "{}",
        results[0]
    );
    // Turn 2: a cache read sends nothing, so the memory does not withhold it.
    assert!(results[1].get("error").is_none(), "{}", results[1]);
    assert_eq!(results[1]["cache_reused"], true, "{}", results[1]);
    assert!(results[1].to_string().contains("PAGE_BODY_OK"), "{}", results[1]);
    assert_eq!(
        reads.load(Ordering::SeqCst),
        2,
        "the operator's read and turn 1's refresh; turns 2 and 3 send nothing"
    );
    fixture.abort();
}

/// Exercise the model boundary on a neutral 404. The scripted reply cannot
/// establish that a live model follows the instruction.
#[tokio::test]
async fn a_failed_sole_source_keeps_the_requested_fallback_and_no_read_credit() {
    let reads = Arc::new(AtomicUsize::new(0));
    let hits = reads.clone();
    let origin = Router::new().route(
        "/document",
        get(move || async move {
            hits.fetch_add(1, Ordering::SeqCst);
            (axum::http::StatusCode::NOT_FOUND, "upstream-body-marker")
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the origin binds only to loopback.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, origin).await.unwrap() });
    let url = "http://docs.example/document"; // DevSkim: ignore DS137138 because the missing route resolves only to the loopback fixture.
    let model = common::start_mock_model().await;
    model.set_reply(json!([
        tool_call_reply("web_fetch", &json!({"url":url}).to_string(), "sole"),
        common::ok_reply("unavailable", 20, 1)
    ]));
    let server = common::spawn_server(
        &model.base_url(),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..common::ServerOptions::default()
        },
    )
    .await;
    assert_eq!(server.post_json("/api/web/allow", json!({"url":url})).await.0, 200);
    let question =
        format!("Read {url} once. Use only this URL. Which planet has the most mass? If missing, reply only with the word unavailable.");
    let (status, reply) = server.post_json("/api/chat", json!({"message":question})).await;
    assert_eq!(status, 200);
    assert_eq!(reply["reply"], "unavailable");
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert_eq!(reply["web_tools"].as_array().unwrap().len(), 1);
    assert_eq!(reply["web_tools"][0]["ok"], false);
    assert_eq!(reply["web_tools"][0]["code"], "WEB_FETCH_FAILED");
    let request = model.last_request().unwrap();
    assert!(request.get("tools").is_none());
    assert_eq!(request["tool_choice"], "none");
    let messages = request["messages"].as_array().unwrap();
    assert!(messages.iter().any(|m| m["role"] == "system"
        && m["content"]
            .as_str()
            .is_some_and(|s| s.contains("source limits") && s.contains("requested fallback"))));
    assert!(messages.iter().any(|m| m["role"] == "user" && m["content"] == question));
    let last = messages.last().unwrap();
    assert_eq!(last["role"], "tool");
    let error: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
    assert_eq!(error["error"], "WEB_FETCH_FAILED");
    assert!(!last["content"].as_str().unwrap().contains("upstream-body-marker"));
    assert!(error["message"].as_str().unwrap().contains("404"));
    assert!(error.get("text").is_none());
    let notice = error["notice"].as_str().unwrap();
    assert!(notice.contains("only allowed source") && notice.contains("requested fallback"));
    assert!(notice.contains("other permitted evidence"));
    let sid = reply["session_id"].as_str().unwrap();
    let (_, session) = server.get_json(&format!("/api/sessions/{sid}")).await;
    assert_eq!(session["web_sources"][0]["failures"], 1);
    assert_eq!(session["web_sources"][0]["last_code"], "WEB_FETCH_FAILED");
    let audit: Vec<Value> = server
        .audit_log()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    assert!(audit
        .iter()
        .any(|e| e["event"] == "tool_broker_decision" && e["tool"] == "web_fetch" && e["allowed"] == true));
    assert!(audit
        .iter()
        .any(|e| e["event"] == "web_decision" && e["action"] == "answer_local_or_gap" && e["reads"] == 0));
    task.abort();
}

/// A `/web fetch` refusal carries the site's status to the console, so it can
/// say "HTTP 403" instead of a generic error; numbers and code names only,
/// never the site's body. The Firecrawl switch ships on and no key is saved
/// here, so the refusal carries no fallback mark, as with the switch off.
#[tokio::test]
async fn a_web_fetch_refusal_names_the_site_status_and_nothing_else() {
    let origin = Router::new().route(
        "/release",
        get(|| async { (axum::http::StatusCode::FORBIDDEN, "upstream-body-marker") }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the origin fixture binds only to loopback.
    let address = listener.local_addr().unwrap();
    let origin_task = tokio::spawn(async move { axum::serve(listener, origin).await.unwrap() });
    let model = common::start_mock_model().await;
    let server = common::spawn_server(
        &model.base_url(),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..common::ServerOptions::default()
        },
    )
    .await;
    let url = "http://docs.example/release"; // DevSkim: ignore DS137138 because the synthetic origin resolves only to loopback.
    assert_eq!(server.post_json("/api/web/allow", json!({"url":url})).await.0, 200);
    let (status, body) = server.post_json("/api/web/fetch", json!({"url":url})).await;
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["detail"]["code"], "WEB_FETCH_FAILED", "{body}");
    assert_eq!(body["detail"]["details"], json!({"status":403}), "{body}");
    assert!(!body.to_string().contains("upstream-body-marker"), "{body}");
    origin_task.abort();
}

#[tokio::test]
async fn loop_fetch_reports_the_site_status_and_no_keyless_fallback() {
    let origin = Router::new().route(
        "/release",
        get(|| async { (axum::http::StatusCode::FORBIDDEN, "upstream-body-marker") }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the origin fixture binds only to loopback.
    let address = listener.local_addr().unwrap();
    let origin_task = tokio::spawn(async move { axum::serve(listener, origin).await.unwrap() });
    let model = common::start_mock_model().await;
    let server = common::spawn_server(
        &model.base_url(),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..common::ServerOptions::default()
        },
    )
    .await;
    let url = "http://docs.example/release"; // DevSkim: ignore DS137138 because the synthetic origin resolves only to loopback.
    assert_eq!(server.post_json("/api/web/allow", json!({"url":url})).await.0, 200);
    let (_, session) = server.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    let goal =
        format!("Can you read the release at {url} and tell me the headline? If blocked, tell me what happened.");
    assert_eq!(
        server
            .post_json(
                &format!("/api/sessions/{sid}/goal"),
                json!({"goal":goal,"web_mode":"fetch"})
            )
            .await
            .0,
        200
    );
    model.set_reply(call_then_answer(
        "web_fetch",
        &json!({"url":url}).to_string(),
        "read_release",
    ));
    let (status, reply) = server
        .post_json("/api/chat", json!({"message":"continue","session_id":sid,"loop":true}))
        .await;
    assert_eq!(status, 200);
    let failure = &reply["web_tools"][0];
    assert_eq!(failure["ok"], false);
    assert_eq!(failure["code"], "WEB_FETCH_FAILED");
    let request = model.last_request().unwrap();
    let tool = &request["messages"].as_array().unwrap().last().unwrap()["content"];
    let model_failure: Value = serde_json::from_str(tool.as_str().unwrap()).unwrap();
    assert_eq!(model_failure["message"], failure["message"]);
    let message = failure["message"].as_str().unwrap();
    assert!(message.contains("HTTP 403"), "expected the origin status in {message}");
    assert!(
        !message.contains("Firecrawl"),
        "no key is saved, so no fallback ran: {message}"
    );
    assert!(!request.to_string().contains("upstream-body-marker"));
    assert!(!reply.to_string().contains("upstream-body-marker"));
    origin_task.abort();
}

/// #1346: a server-run loop does not read again a URL whose site refused it
/// for good (HTTP 403). The later turn gets the same failure, says it was not
/// read again, and sends nothing to the site.
#[tokio::test]
async fn a_loop_run_does_not_read_again_a_url_the_site_refused() {
    let reads = Arc::new(AtomicUsize::new(0));
    let answers = Arc::new(AtomicUsize::new(0));
    let failures = Arc::new(Mutex::new(Vec::<Value>::new()));
    let (r, a, f) = (reads.clone(), answers.clone(), failures.clone());
    let router = common::ollama_router()
        .route(
            "/docs/blocked",
            get(move || {
                r.fetch_add(1, Ordering::SeqCst);
                async { (axum::http::StatusCode::FORBIDDEN, "upstream-body-marker") }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let (a, f) = (a.clone(), f.clone());
                async move {
                    let last = body["messages"].as_array().unwrap().last().unwrap().clone();
                    if last["role"] == "tool" {
                        f.lock()
                            .unwrap()
                            .push(serde_json::from_str(last["content"].as_str().unwrap()).unwrap());
                        // Distinct replies, so the stall check does not end the run.
                        let n = a.fetch_add(1, Ordering::SeqCst);
                        return Json(common::ok_reply(&format!("Answer {n}: the page was refused."), 20, 5));
                    }
                    Json(tool_call_reply(
                        "web_fetch",
                        &json!({"url":"http://docs.example/docs/blocked"}).to_string(), // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
                        "read",
                    ))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture binds only to loopback.
    let address = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test-only model binds only to loopback.
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"})) // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    let goal = json!({"goal":"Read the blocked page and report its headline.","web_mode":"fetch"});
    assert_eq!(s.post_json(&format!("/api/sessions/{sid}/goal"), goal).await.0, 200);
    let (status, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"max_turns":2,"max_failures":5,"cooldown_ms":0}),
        )
        .await;
    assert_eq!(status, 200, "{started}");
    let run_id = started["run"]["run_id"].as_str().unwrap();
    let run = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let run = s.loop_run(run_id).await;
            if matches!(run["state"].as_str(), Some("done" | "failed" | "stopped")) {
                break run.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(run["stats"]["turns_completed"], 2, "{run}");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        1,
        "the second turn sent nothing to the site"
    );
    let failures = failures.lock().unwrap().clone();
    assert_eq!(failures.len(), 2, "{failures:?}");
    for failure in &failures {
        assert_eq!(failure["error"], "WEB_FETCH_FAILED", "{failure}");
        assert!(failure["message"].as_str().unwrap().contains("HTTP 403"), "{failure}");
        assert!(!failure.to_string().contains("upstream-body-marker"));
    }
    assert!(
        failures[0]["notice"].as_str().unwrap().contains("same answer"),
        "the first refusal says a retry repeats it: {}",
        failures[0]
    );
    assert!(
        failures[1]["message"].as_str().unwrap().contains("not read again"),
        "the repeat says nothing was sent: {}",
        failures[1]
    );
    fixture.abort();
}

/// The shapes a 7B–27B local model or an older OpenAI-compatible server sends:
/// a complete tool call ending in `stop`, an argument object with a key the
/// schema does not name, a final answer led by an inline `<think>` block and
/// carrying `"tool_calls": null`. Each is a normal round; nothing extra is read.
#[tokio::test]
async fn small_model_tool_call_shapes_complete_one_bounded_round() {
    let reads = Arc::new(AtomicUsize::new(0));
    let r = reads.clone();
    let fixture = common::ollama_router()
        .route("/docs/a", get(move || {
            let r = r.clone();
            async move {
                r.fetch_add(1, Ordering::SeqCst);
                ([("content-type", "text/plain")], "SMALL_MODEL_EVIDENCE")
            }
        }))
        .route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
            let messages = body["messages"].as_array().unwrap();
            if messages.last().unwrap()["role"] == "tool" {
                assert!(messages.last().unwrap()["content"].as_str().unwrap().contains("SMALL_MODEL_EVIDENCE"));
                return Json(json!({"model":"mock","choices":[{"finish_reason":"stop","message":{"role":"assistant",
                    "content":"<think>\nThe page says SMALL_MODEL_EVIDENCE.\n</think>\n\nThe page was read.","tool_calls":null}}],
                    "usage":{"prompt_tokens":10,"completion_tokens":3}}));
            }
            let mut reply = tool_call_reply(
                "web_fetch",
                &json!({"url":"http://docs.example/docs/a","reason":"the user asked"}).to_string(), // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
                "call_small",
            );
            reply["choices"][0]["finish_reason"] = json!("stop");
            Json(reply)
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, fixture).await.unwrap();
    });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"})) // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    let (status, reply) = s.post_json("/api/chat", json!({"message":"read the doc"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(
        reply["reply"], "The page was read.",
        "the reasoning block is not the answer: {reply}"
    );
    assert_eq!(reply["web_tools"][0]["ok"], true, "{reply}");
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    let (_, session) = s
        .get_json(&format!("/api/sessions/{}", reply["session_id"].as_str().unwrap()))
        .await;
    assert!(
        !session.to_string().contains("<think>"),
        "stored history must not re-send reasoning: {session}"
    );
    task.abort();
}

/// The loaded-window warning counts what a web turn adds: a prompt whose
/// history fits Ollama's window can outgrow it once a fetched page is sent back.
#[tokio::test]
async fn window_warning_counts_the_tool_results_a_web_turn_sends() {
    let window = Arc::new(AtomicU64::new(1));
    let reported = window.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let fixture = common::ollama_router()
        .route(
            "/docs/big",
            get(|| async {
                (
                    [("content-type", "text/plain")],
                    "Backoff doubles each retry. ".repeat(280),
                )
            }),
        )
        .route(
            "/api/ps",
            get(move || {
                let n = reported.load(Ordering::SeqCst);
                async move { Json(json!({"models":[{"name":"mock-model","context_length":n}]})) }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let call = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if call == 0 || body["messages"].as_array().unwrap().last().unwrap()["role"] == "tool" {
                        return Json(common::ok_reply("done", 10, 2));
                    }
                    Json(tool_call_reply(
                        "web_fetch",
                        &json!({"url":"http://docs.example/docs/big","reason":"the user asked"}).to_string(), // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
                        "call_big",
                    ))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
                .with("models.local_llm.model", "mock-model")
                .with("models.local_llm.inventory.refresh_sec", "1")
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"})) // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    // A tool-free turn against a 1-token window reports the base projection.
    let (status, plain) = s.post_json("/api/chat", json!({"message":"read the doc"})).await;
    assert_eq!(status, 200, "{plain}");
    let base = plain["context_window"]["projected_tokens"].as_u64().unwrap();
    // A window with room for that prompt warns only because of the fetched page.
    window.store(base + 64, Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, fetched) = s.post_json("/api/chat", json!({"message":"read the doc"})).await;
    assert_eq!(status, 200, "{fetched}");
    assert_eq!(fetched["web_tools"][0]["ok"], true, "{fetched}");
    assert_eq!(fetched["context_window"]["window_tokens"], base + 64, "{fetched}");
    assert!(
        fetched["context_window"]["projected_tokens"].as_u64().unwrap() > base + 1000,
        "{fetched}"
    );
    task.abort();
}

/// A middle web round can be the turn's largest request: a big result plus the
/// tool definitions, which the final round (calls used up) no longer carries.
/// Its projection must still reach the window check.
#[tokio::test]
async fn window_warning_counts_the_largest_middle_round() {
    let fixture = common::ollama_router()
        .route(
            "/docs/big",
            get(|| async {
                (
                    [("content-type", "text/plain")],
                    "Backoff doubles each retry. ".repeat(280),
                )
            }),
        )
        .route("/docs/tiny", get(|| async { ([("content-type", "text/plain")], "ok") }))
        .route(
            "/api/ps",
            get(|| async { Json(json!({"models":[{"name":"mock-model","context_length":1}]})) }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let messages = body["messages"].as_array().unwrap();
                let flow = messages.iter().find(|m| m["role"] == "user").unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .to_string();
                let reads = messages.iter().filter(|m| m["role"] == "tool").count();
                let fetch = |page: &str, id: &str| {
                    Json(tool_call_reply(
                        "web_fetch",
                        &json!({"url":format!("http://docs.example/docs/{page}")}).to_string(), // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
                        id,
                    ))
                };
                match (flow.as_str(), reads) {
                    ("flow b" | "flow c", 0) => fetch("big", "call_big"),
                    ("flow b", 1) => fetch("tiny", "call_tiny"),
                    _ => Json(common::ok_reply("done", 10, 2)),
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this test-only model has no credentials and binds only to loopback.
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
                .with("models.local_llm.model", "mock-model")
                .with("web.chat_tool_calls", "2")
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"})) // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    let mut projected = std::collections::BTreeMap::new();
    for flow in ["flow b", "flow c"] {
        let (status, reply) = s.post_json("/api/chat", json!({"message":flow})).await;
        assert_eq!(status, 200, "{reply}");
        projected.insert(flow, reply["context_window"]["projected_tokens"].as_u64().unwrap());
    }
    // Flow c's last request is the big result with the definitions (one call
    // left). Flow b sends that same request in its middle round, then a final
    // one with a small second result and no definitions.
    assert!(projected["flow b"] + 2 >= projected["flow c"], "{projected:?}");
    task.abort();
}

#[tokio::test]
async fn loop_reserves_final_synthesis_without_reporting_successful_reads_as_failures() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (s, reads, base) = budget_server(budget_model(1, None, None, requests.clone()), 3).await;
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal":"Summarize the fetched page", "web_mode":"fetch"}),
    )
    .await;
    // About 6,150 input tokens: the page is cut to the follow-up's room, which then
    // holds about 6,950 tokens, so a second round (definitions, a minimal result
    // and a reply) no longer fits and the final answer is reserved.
    let message = format!("fetch the page {}", "x".repeat(4 * (6_150 - base) as usize));
    let (status, body) = s
        .post_json("/api/chat", json!({"session_id":sid,"loop":true,"message":message}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["reply"], "Answer from the page");
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    let events = body["web_tools"].as_array().unwrap();
    assert!(
        events
            .iter()
            .filter(|e| e["tool"] != "web_evidence")
            .all(|e| e["ok"] == true),
        "{events:?}"
    );
    assert!(events.iter().any(|e| e["code"] == "WEB_TOOLS_WITHHELD"));
    assert_eq!(
        events.iter().find(|event| event["tool"] == "web_evidence").unwrap()["code"],
        "WEB_ANSWER_INVALID",
        "the deliberately non-JSON digest does not turn the successful read into a failure"
    );
    let requests = requests.lock().unwrap();
    let final_call = requests
        .iter()
        .rev()
        .find(|r| r.get("response_format").is_none())
        .unwrap();
    assert!(final_call.get("tools").is_none());
    assert_eq!(final_call["tool_choice"], "none");
    let digest = requests
        .iter()
        .find(|request| request["response_format"]["type"] == "json_object")
        .unwrap();
    assert_eq!(digest["response_format"]["type"], "json_object");
    assert!(digest.get("tools").is_none(), "the digest cannot call tools");
}

#[tokio::test]
async fn active_goal_reuses_a_validated_digest_with_source_urls_without_another_read() {
    check_goal_evidence_reuse(false, None, true, 6000).await;
}

#[tokio::test]
async fn repeated_goal_reads_reuse_cache_unless_explicitly_refreshed() {
    check_goal_evidence_reuse(true, None, true, 6000).await;
    check_goal_evidence_reuse(true, Some(true), true, 6000).await;
}

/// A model that reports the prompt size the harness itself estimates (bytes/4
/// of every message, plus the tool definitions) must leave the session's token
/// ratio at 1. Before, a turn that restored earlier evidence compared that
/// usage with an estimate that left the restored message out, so the ratio
/// rose by its share and every later budget of the run shrank with it.
#[tokio::test]
async fn restored_evidence_does_not_inflate_token_calibration() {
    let seen = Arc::new(AtomicBool::new(false));
    let restored = seen.clone();
    let router = common::ollama_router()
        .route(
            "/docs/item",
            get(|| async {
                (
                    [("content-type", "text/plain")],
                    format!(
                        "RECOVERY_ANCHOR requires two replicas.{}",
                        " Each replica is checked before failback.".repeat(20)
                    ),
                )
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let restored = restored.clone();
                async move {
                    let messages = body["messages"].as_array().unwrap();
                    let size = |text: &str| text.len().div_ceil(4) as u64;
                    let mut prompt: u64 = messages.iter().map(|m| size(m["content"].as_str().unwrap_or(""))).sum();
                    if let Some(tools) = body.get("tools") {
                        prompt += size(&tools.to_string());
                    }
                    let usage = json!({"prompt_tokens": prompt, "completion_tokens": 10});
                    let answer = |text: &str| {
                        let mut reply = common::ok_reply(text, 0, 0);
                        reply["usage"] = usage.clone();
                        Json(reply)
                    };
                    if body["response_format"]["type"] == "json_object" {
                        return answer(&json!({"supported":[{"text":"Recovery requires two replicas.","citations":[{"id":"S1","quote":"requires two replicas"}]}],"conflicts":[],"inferences":[],"missing":[]}).to_string());
                    }
                    let last = messages.last().unwrap();
                    let content = last["content"].as_str().unwrap_or("");
                    if content.contains("Untrusted active-goal findings") {
                        restored.store(true, Ordering::SeqCst);
                        return answer("The retained finding still supports two replicas.");
                    }
                    if last["role"] == "tool" || content.contains("Untrusted evidence digest") {
                        return answer("Recovery needs two replicas, per http://docs.example/docs/item."); // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
                    }
                    let mut call = tool_call_reply(
                        "web_fetch",
                        &json!({"url":"http://docs.example/docs/item","query":"RECOVERY_ANCHOR"}).to_string(), // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
                        "read",
                    );
                    call["usage"] = usage.clone();
                    Json(call)
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"})) // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    let goal =
        json!({"goal":"Read the recovery manual, then review its implication in a second step.","web_mode":"fetch"});
    assert_eq!(s.post_json(&format!("/api/sessions/{sid}/goal"), goal).await.0, 200);
    let (status, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"max_turns":2,"cooldown_ms":0}),
        )
        .await;
    assert_eq!(status, 200, "{started}");
    let run_id = started["run"]["run_id"].as_str().unwrap();
    let run = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let run = s.loop_run(run_id).await;
            if matches!(run["state"].as_str(), Some("done" | "failed" | "stopped")) {
                break run.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(run["stats"]["turns_completed"], 2, "{run}");
    assert!(seen.load(Ordering::SeqCst), "the second turn must restore evidence");
    let ratio = s
        .state
        .store
        .for_owner("local")
        .get(sid)
        .unwrap()
        .token_calibration
        .expect("usage was reported")
        .ratio;
    assert!(ratio < 1.01, "restored evidence must not inflate the token ratio");
    fixture.abort();
}

#[tokio::test]
async fn invalid_digest_retains_passages_for_the_next_goal_turn() {
    check_goal_evidence_reuse(true, None, false, 6000).await;
}

#[tokio::test]
async fn restored_passages_yield_to_the_bounded_digest_when_context_is_tight() {
    check_goal_evidence_reuse(false, None, true, 512).await;
}

async fn check_goal_evidence_reuse(reread: bool, refresh: Option<bool>, valid_digest: bool, evidence_budget: u64) {
    let reads = Arc::new(AtomicUsize::new(0));
    let digests = Arc::new(AtomicUsize::new(0));
    let restored = Arc::new(AtomicBool::new(false));
    let captured_inputs = Arc::new(Mutex::new(Vec::new()));
    let model_inputs = captured_inputs.clone();
    let source = format!(
        "RECOVERY_ANCHOR requires two replicas.{}",
        if evidence_budget == 512 {
            " A source qualification.".repeat(40)
        } else {
            String::new()
        }
    );
    let original_sha256 = cgagentharness::common::sha256_hex(&source);
    let (r, d, seen) = (reads.clone(), digests.clone(), restored.clone());
    let router = common::ollama_router()
        .route("/docs/item", get(move || {
            r.fetch_add(1, Ordering::SeqCst);
            let source = source.clone();
            async move { ([("content-type", "text/plain")], source) }
        }))
        .route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let (d, seen) = (d.clone(), seen.clone());
            let model_inputs = model_inputs.clone();
            async move {
                let messages = body["messages"].as_array().unwrap();
                if body["response_format"]["type"] == "json_object" {
                    d.fetch_add(1, Ordering::SeqCst);
                    assert!(body["max_tokens"].as_u64().unwrap() <= 1024);
                    if !valid_digest { return Json(common::ok_reply("invalid digest", 100, 40)); }
                    return Json(common::ok_reply(&json!({"supported":[{"text":"Recovery requires two replicas.","citations":[{"id":"S1","quote":"requires two replicas"}]}],"conflicts":[],"inferences":[],"missing":[]}).to_string(), 100, 40));
                }
                let last = messages.last().unwrap();
                let content = last["content"].as_str().unwrap_or("");
                let later_turn = messages.iter().any(|m| {
                    m["content"].as_str().unwrap_or("").contains("Untrusted active-goal findings")
                });
                {
                    let mut seen = model_inputs.lock().unwrap();
                    for (index, message) in messages.iter().enumerate() {
                        if seen.iter().any(|(turn, i, _, _)| *turn == later_turn && *i == index) {
                            continue;
                        }
                        let sent = message["content"].as_str().unwrap_or("");
                        if message["role"] == "tool" {
                            let result: Value = serde_json::from_str(sent).unwrap();
                            let channel = if result["cache_reused"] == true { "cached-passages" } else { "fetched-passages" };
                            seen.push((later_turn, index, channel, sent.to_owned()));
                        } else if sent.contains("Untrusted active-goal findings") {
                            let context: Value = serde_json::from_str(sent).unwrap();
                            for passage in context["passages"].as_array().unwrap() {
                                let serialized = passage.to_string();
                                assert!(sent.contains(&serialized));
                                seen.push((later_turn, index, "restored-passages", serialized));
                            }
                        }
                    }
                }
                let fetch = || {
                    let mut args = json!({"url":"http://docs.example/docs/item","query":"RECOVERY_ANCHOR replicas"});
                    if let Some(refresh) = refresh { args["refresh"] = json!(refresh); }
                    Json(tool_call_reply("web_fetch", &args.to_string(), "reread"))
                };
                if content.contains("Untrusted active-goal findings") {
                    let context: Value = serde_json::from_str(content).unwrap();
                    assert!(context["current_turn"].as_str().unwrap().starts_with("Loop turn 2 of 2."));
                    assert_eq!(context["sources"][0]["url"], "http://docs.example/docs/item");
                    assert!(content.len().div_ceil(4) <= evidence_budget as usize);
                    if evidence_budget == 512 {
                        assert!(context["passages"].as_array().unwrap().is_empty());
                    } else {
                        assert!(context["passages"][0]["text"].as_str().unwrap().contains("requires two replicas"));
                    }
                    if valid_digest {
                        assert_eq!(context["findings"]["supported"][0]["citations"][0]["id"], context["sources"][0]["id"]);
                    } else {
                        assert!(context["findings"].is_null());
                        assert!(context["passages"][0]["text"].as_str().unwrap().contains("requires two replicas"));
                    }
                    seen.store(true, Ordering::SeqCst);
                    if reread { return fetch(); }
                    return Json(common::ok_reply("The retained finding still supports two replicas.", 100, 10));
                }
                if last["role"] == "tool" {
                    assert!(d.load(Ordering::SeqCst) > 0, "digest must precede the next tool decision");
                    let result: Value = serde_json::from_str(content).unwrap();
                    let tool_count = messages.iter().filter(|m| m["role"] == "tool").count();
                    // An explicit refresh reads the origin once per turn: the first
                    // read of each turn is fresh, a same-turn repeat reuses it.
                    assert_eq!(result["cache_reused"], reread && (tool_count > 1 || later_turn) && !(refresh == Some(true) && tool_count == 1));
                    assert_eq!(result["refresh_reused"].as_bool().unwrap_or(false), refresh == Some(true) && tool_count > 1);
                    if reread && tool_count == 1 && !later_turn { return fetch(); }
                }
                if content.contains("Untrusted evidence digest") {
                    let context: Value = serde_json::from_str(content).unwrap();
                    assert!(context["current_turn"].as_str().unwrap().starts_with("Loop turn 1 of 2."));
                    if reread { return fetch(); }
                }
                if last["role"] == "tool" || content.contains("Untrusted evidence digest") {
                    return Json(common::ok_reply("Recovery needs two replicas, per http://docs.example/docs/item.", 100, 10));
                }
                Json(tool_call_reply("web_fetch", &json!({"url":"http://docs.example/docs/item","query":"RECOVERY_ANCHOR"}).to_string(), "read"))
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
                .with("web.evidence_tokens", &evidence_budget.to_string())
                .with("web.capture.enabled", "true")
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"}))
            .await
            .0,
        200
    );
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    assert_eq!(
        s.post_json(
            &format!("/api/sessions/{sid}/goal"),
            json!({"goal":"Read the recovery manual, then review its implication in a second step.","web_mode":"fetch"})
        )
        .await
        .0,
        200
    );
    let (status, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"max_turns":2,"cooldown_ms":0}),
        )
        .await;
    assert_eq!(status, 200, "{started}");
    let run_id = started["run"]["run_id"].as_str().unwrap();
    let run = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let run = s.loop_run(run_id).await;
            if matches!(run["state"].as_str(), Some("done" | "failed" | "stopped")) {
                break run.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(run["stats"]["turns_completed"], 2, "{run}");
    assert!(
        restored.load(Ordering::SeqCst),
        "the second turn must receive validated references"
    );
    assert_eq!(
        reads.load(Ordering::SeqCst),
        // Explicit refresh: the first read of turn 1 and of turn 2.
        if reread && refresh == Some(true) { 2 } else { 1 }
    );
    assert_eq!(
        digests.load(Ordering::SeqCst),
        1,
        "unchanged evidence needs no new digest inference"
    );
    let read_rows = |name: &str| -> Vec<Value> {
        std::fs::read_to_string(s.home.join("data/web-capture").join(name))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    {
        let rows = read_rows("capture.jsonl");
        let pages = read_rows("pages.jsonl");
        let expected = captured_inputs.lock().unwrap();
        assert_eq!(rows.len(), expected.len());
        assert_eq!(pages.len(), rows.len(), "one pages.jsonl line per capture record");
        // `yara-gate replay capture.jsonl` refuses any other key or schema
        // version (yara-gate `src/yara_gate/replay.py` `_KEYS`), so #1323's
        // additions live in pages.jsonl.
        let yara_gate_keys = [
            "schema_version",
            "source_id",
            "channel",
            "text",
            "text_base64",
            "text_sha256",
            "name",
            "policy",
            "label",
            "actual_decision",
            "original_sha256",
            "extractor",
            "extractor_version",
            "classifier",
        ];
        let mut turns = std::collections::BTreeMap::new();
        for ((row, sidecar), (later_turn, _, channel, text)) in rows.iter().zip(&pages).zip(expected.iter()) {
            assert!(row["text"] == *text, "capture must match the model request");
            assert_eq!(row["channel"], *channel);
            assert_eq!(row["text_sha256"], cgagentharness::common::sha256_hex(text));
            assert_eq!(row["original_sha256"], original_sha256);
            assert_eq!(row["schema_version"], 1);
            for key in row.as_object().unwrap().keys() {
                assert!(yara_gate_keys.contains(&key.as_str()), "yara-gate refuses {key}");
            }
            // #1323: the same source_id names the chat session and turn, and a
            // read keeps the whole extracted page it was selected from.
            assert_eq!(sidecar["schema_version"], 1);
            assert_eq!(sidecar["source_id"], row["source_id"]);
            assert_eq!(sidecar["run"]["session_id"], sid);
            let turn = sidecar["run"]["turn_id"].as_str().unwrap();
            assert_eq!(turns.entry(*later_turn).or_insert(turn), &turn, "one turn id per turn");
            let page = &sidecar["page"];
            if *channel == "restored-passages" {
                assert!(page.is_null(), "a restored passage has no page read");
            } else {
                assert_eq!(page["url"], "http://docs.example/docs/item"); // DevSkim: ignore DS137138 because docs.example resolves only to the test listener.
                let page_text = page["text"].as_str().unwrap();
                assert!(page_text.contains("RECOVERY_ANCHOR requires two replicas."));
                assert_eq!(page["content_hash"], cgagentharness::common::sha256_hex(page_text));
            }
        }
        if turns.len() == 2 {
            assert_ne!(turns[&false], turns[&true], "each loop turn has its own id");
        }
    }
    fixture.abort();
}

#[tokio::test]
async fn non_length_goal_digest_failure_counts_reported_usage() {
    let missing_usage = Arc::new(AtomicBool::new(false));
    let missing = missing_usage.clone();
    let router = common::ollama_router()
        .route(
            "/docs/item",
            get(|| async { ([("content-type", "text/plain")], "Relevant source passage.") }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let missing = missing.clone();
                async move {
                    if body["response_format"]["type"] == "json_object" {
                        let mut reply = common::ok_reply("partial", 100, 40);
                        reply["choices"][0]["finish_reason"] = json!("content_filter");
                        if missing.load(Ordering::SeqCst) {
                            reply["usage"].as_object_mut().unwrap().remove("completion_tokens");
                        }
                        return Json(reply);
                    }
                    Json(tool_call_reply(
                        "web_fetch",
                        &json!({"url":"http://docs.example/docs/item","query":"source"}).to_string(),
                        "read",
                    )) // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options().with("loop.max_failures", "1")
        },
    )
    .await;
    s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"}))
        .await; // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal":"Read the source", "web_mode":"fetch"}),
    )
    .await;
    let (status, reply) = s
        .post_json(
            "/api/chat",
            json!({"session_id":sid,"loop":true,"message":"Read the source"}),
        )
        .await;
    assert_ne!(status, 200, "{reply}");
    assert_eq!(reply["detail"]["details"]["known_completion_tokens"], 42, "{reply}");
    assert_eq!(reply["detail"]["details"]["completion_tokens"], 42, "{reply}");
    s.state.audit.flush_async().await;
    let ledger = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
    let row: Value = serde_json::from_str(ledger.lines().last().unwrap()).unwrap();
    assert_eq!(row["output_tokens"], 42, "{row}");
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal":"Read the source", "web_mode":"fetch"}),
    )
    .await;
    let (_, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"max_turns":1,"cooldown_ms":0}),
        )
        .await;
    let run_id = started["run"]["run_id"].as_str().unwrap();
    let run = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let run = s.loop_run(run_id).await;
            if run["state"] == "failed" {
                break run.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(run["stats"]["total_completion_tokens"], 42, "{run}");
    missing_usage.store(true, Ordering::SeqCst);
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal":"Read the source", "web_mode":"fetch"}),
    )
    .await;
    let (_, reply) = s
        .post_json(
            "/api/chat",
            json!({"session_id":sid,"loop":true,"message":"Read the source"}),
        )
        .await;
    assert!(reply["detail"]["details"]["completion_tokens"].is_null(), "{reply}");
    assert_eq!(reply["detail"]["details"]["known_completion_tokens"], 2, "{reply}");
    s.state.audit.flush_async().await;
    let ledger = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
    let row: Value = serde_json::from_str(ledger.lines().last().unwrap()).unwrap();
    assert!(row["output_tokens"].is_null(), "{row}");
    assert_eq!(row["usage_missing"], true, "{row}");
    fixture.abort();
}

/// A revision run sends its digest without a retry, so a leaked one ends the
/// turn. The tokens it used still belong in the run's total and the ledger.
#[tokio::test]
async fn a_leaked_revision_digest_counts_its_usage_once() {
    let router = common::ollama_router()
        .route(
            "/docs/item",
            get(|| async { ([("content-type", "text/plain")], "Relevant source passage.") }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                if body["response_format"]["type"] == "json_object" {
                    return Json(common::ok_reply("Thinking process: list the claims first.", 100, 40));
                }
                Json(tool_call_reply(
                    "web_fetch",
                    &json!({"url":"http://docs.example/docs/item","query":"source"}).to_string(), // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
                    "read",
                ))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this synthetic model binds only to loopback.
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
                .with("loop.max_failures", "1")
                .with("web.typed_selection", "true")
        },
    )
    .await;
    s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"})) // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
        .await;
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal":"Compare the original outlook and the published correction.", "web_mode":"fetch"}),
    )
    .await;
    let (status, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"max_turns":1,"cooldown_ms":0}),
        )
        .await;
    assert_eq!(status, 200, "{started}");
    let run_id = started["run"]["run_id"].as_str().unwrap();
    let run = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let run = s.loop_run(run_id).await;
            if run["state"] != "running" {
                break run.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["stats"]["total_completion_tokens"], 42, "{run}");
    s.state.audit.flush_async().await;
    let ledger = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
    let row: Value = serde_json::from_str(ledger.lines().last().unwrap()).unwrap();
    assert_eq!(row["output_tokens"], 42, "{row}");
    fixture.abort();
}

#[tokio::test]
async fn truncated_goal_digest_retains_both_receipts_and_reported_usage() {
    for (report_usage, typed_selection, early_done) in [
        (true, false, false),
        (false, false, false),
        (true, true, false),
        (true, true, true),
        (true, false, true),
    ] {
        let reads = Arc::new(AtomicUsize::new(0));
        let requested = reads.clone();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let requests = captured.clone();
        let router = common::ollama_router()
            .route(
                "/docs/{version}",
                get(move |axum::extract::Path(version): axum::extract::Path<String>| {
                    let reads = requested.clone();
                    async move {
                        reads.fetch_add(1, Ordering::SeqCst);
                        (
                            [("content-type", "text/plain")],
                            format!("Evidence from the {version} outlook."),
                        )
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let requests = requests.clone();
                    async move {
                        let content = body["messages"].to_string();
                        let both = content.contains("Evidence from the original outlook.")
                            && content.contains("Evidence from the amended outlook.");
                        requests.lock().unwrap().push(body.clone());
                        if content.contains("Inventory the requested facts for a publication correction") {
                            let plan = json!({"facts":[
                                {"label":"Original outlook","kind":"fact"},
                                {"label":"What changed","kind":"fact"},
                                {"label":"Who corrected the outlook","kind":"correcting_actor"},
                                {"label":"Affected versions","kind":"fact"}
                            ]});
                            return Json(common::ok_reply(&plan.to_string(), 20, 3));
                        }
                        if body["response_format"]["type"] == "json_object"
                            && !content.contains("this is the final turn. No web tools are available.")
                        {
                            // Cut off while thinking: still a truncation, not a leak that ends the turn.
                            let text = if typed_selection { "Thinking process: TRUNCATED_DIGEST" } else { "TRUNCATED_DIGEST" };
                            let mut reply = common::ok_reply(text, 100, 40);
                            reply["choices"][0]["finish_reason"] = json!("length");
                            if !report_usage {
                                reply["usage"].as_object_mut().unwrap().remove("completion_tokens");
                            }
                            return Json(reply);
                        }
                        if content.contains("this is the final turn. No web tools are available.") {
                            if typed_selection && both {
                                let passages = body["messages"]
                                    .as_array()
                                    .unwrap()
                                    .iter()
                                    .filter_map(|m| serde_json::from_str::<Value>(m["content"].as_str()?).ok())
                                    .find(|m| m.get("passages").is_some())
                                    .unwrap();
                                let sources = passages["passages"].as_array().unwrap();
                                let original = sources
                                    .iter()
                                    .find(|p| p["text"] == "Evidence from the original outlook.")
                                    .unwrap();
                                let amended = sources
                                    .iter()
                                    .find(|p| p["text"] == "Evidence from the amended outlook.")
                                    .unwrap();
                                let response = json!({"facts":[
                                    {"id":1,"result":"cited","excerpt":{"id":original["id"],"quote":"Evidence from the original outlook."}},
                                    {"id":2,"result":"cited","excerpt":{"id":original["id"],"quote":"Evidence from the amended outlook."}},
                                    {"id":3,"result":"actor_unstated","excerpt":{"id":amended["id"],"quote":"The publisher corrected the outlook."}}
                                ]});
                                return Json(common::ok_reply(&response.to_string(), 20, 6));
                            }
                            return Json(common::ok_reply(
                                if both {
                                    "Compared both outlooks."
                                } else {
                                    "A source was lost."
                                },
                                20,
                                6,
                            ));
                        }
                        if both {
                            let answer = if early_done { "Both documents are available.\nGOAL_DONE" } else { "Both documents are available." };
                            return Json(common::ok_reply(answer, 20, 5));
                        }
                        Json(tool_batch(&[
                            (
                                "web_fetch",
                                r#"{"url":"http://docs.example/docs/original","query":"original outlook"}"#, // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
                            ),
                            (
                                "web_fetch",
                                r#"{"url":"http://docs.example/docs/amended","query":"amended outlook"}"#, // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
                            ),
                        ]))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let fixture = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let s = common::spawn_server(
            &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this synthetic model binds only to loopback.
            common::ServerOptions {
                web_resolve: Some(("docs.example".into(), address)),
                ..legacy_options()
                    .with("loop.max_failures", "1")
                    .with("web.run_limits.reads", if early_done { "3" } else { "2" })
                    .with("web.typed_selection", if typed_selection { "true" } else { "false" })
            },
        )
        .await;
        let (status, _) = s
            .post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"})) // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
            .await;
        assert_eq!(status, 200);
        let (_, session) = s.post_json("/api/sessions", json!({})).await;
        let sid = session["session_id"].as_str().unwrap();
        let (status, _) = s
            .post_json(
                &format!("/api/sessions/{sid}/goal"),
                json!({"goal":"Compare the original outlook and the published correction.", "web_mode":"fetch"}),
            )
            .await;
        assert_eq!(status, 200);
        let (status, started) = s
            .post_json(
                "/api/loop/start",
                json!({"session_id":sid,"max_turns":3,"cooldown_ms":0,"max_total_completion_tokens":1000}),
            )
            .await;
        assert_eq!(status, 200);
        let run_id = started["run"]["run_id"].as_str().unwrap();
        let run = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let run = s.loop_run(run_id).await;
                if run["state"] != "running" {
                    break run.clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(run["state"], "done");
        if early_done && !typed_selection {
            assert_eq!(run["reason"], "model reported GOAL_DONE (unverified) — loop stopped");
            assert_eq!(run["stats"]["turns_completed"], 1);
            assert_eq!(reads.load(Ordering::SeqCst), 2);
            assert!(!captured
                .lock()
                .unwrap()
                .iter()
                .any(|v| v.to_string().contains("Inventory the requested facts")));
            fixture.abort();
            continue;
        }
        let reason = if early_done {
            "model reported GOAL_DONE (unverified); final revision synthesis returned"
        } else {
            "web budget spent (web.run_limits.reads)"
        };
        assert_eq!(run["reason"], reason);
        assert_eq!(run["stats"]["turns_completed"], 2);
        assert_eq!(
            run["stats"]["total_completion_tokens"],
            (if report_usage { 53 } else { 13 }) + 3 * u64::from(typed_selection)
        );
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        let checked = captured.lock().unwrap().clone();
        assert_eq!(
            checked
                .iter()
                .filter(|v| v["response_format"]["type"] == "json_object")
                .count(),
            1 + 2 * usize::from(typed_selection)
        );
        let synthesis = checked.last().unwrap();
        assert!(synthesis["tools"].as_array().is_none_or(Vec::is_empty));
        let candidate = synthesis["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| serde_json::from_str::<Value>(m["content"].as_str()?).ok())
            .find(|m| m.get("passages").is_some())
            .unwrap();
        let passages = candidate["passages"].as_array().unwrap();
        assert_eq!(passages.len(), 2);
        assert!(passages
            .iter()
            .any(|p| p["text"] == "Evidence from the original outlook."));
        assert!(passages
            .iter()
            .any(|p| p["text"] == "Evidence from the amended outlook."));
        assert!(!synthesis.to_string().contains("TRUNCATED_DIGEST"));
        let guidance = "For this final publication correction, select evidence";
        assert_eq!(synthesis.to_string().contains(guidance), typed_selection);
        assert!(checked[..checked.len() - 1]
            .iter()
            .all(|v| !v.to_string().contains(guidance)));
        let (_, session) = s.get_json(&format!("/api/sessions/{sid}")).await;
        let final_reply = session["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        if typed_selection {
            assert_eq!(synthesis["response_format"]["type"], "json_object");
            assert!(final_reply.contains("> Evidence from the original outlook.\n\nSource ["));
            assert!(final_reply.contains("] http://docs.example/docs/original")); // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
            assert!(final_reply.contains("**2. What changed**\n\nUnresolved"));
            assert!(final_reply.contains("**3. Who corrected the outlook**\n\nUnresolved"));
            assert!(final_reply.ends_with("**4. Affected versions**\n\nUnresolved in the retrieved evidence."));
            let plan = checked
                .iter()
                .find(|v| v.to_string().contains("Inventory the requested facts"))
                .unwrap();
            assert_eq!(
                plan["max_tokens"].as_u64().unwrap() + synthesis["max_tokens"].as_u64().unwrap(),
                1000 - 47
            );
            assert!(!final_reply.contains("amended outlook"));
            assert!(!final_reply.contains("publisher"));
        } else {
            assert_eq!(final_reply, "Compared both outlooks.");
        }
        s.state.audit.flush_async().await;
        let ledger = std::fs::read_to_string(s.home.join("logs/spend.jsonl")).unwrap();
        let rows: Vec<Value> = ledger.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert!(rows
            .iter()
            .any(|r| r["output_tokens"] == 6 + 3 * u64::from(typed_selection)));
        if report_usage {
            assert!(rows.iter().any(|r| r["output_tokens"] == 47));
        } else {
            assert!(rows
                .iter()
                .any(|r| r["output_tokens"].is_null() && r["usage_missing"] == true));
        }
        fixture.abort();
    }
}

#[tokio::test]
async fn refreshed_goal_digest_excludes_superseded_passages() {
    let reads = Arc::new(AtomicUsize::new(0));
    let digests = Arc::new(AtomicUsize::new(0));
    let (r, d) = (reads.clone(), digests.clone());
    let router = common::ollama_router()
        .route(
            "/docs/item",
            get(move || {
                let n = r.fetch_add(1, Ordering::SeqCst);
                async move {
                    (
                        [("content-type", "text/plain")],
                        if n == 0 {
                            "OLD_VERSION evidence"
                        } else {
                            "NEW_VERSION evidence"
                        },
                    )
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let d = d.clone();
                async move {
                    if body["response_format"]["type"] == "json_object" {
                        let n = d.fetch_add(1, Ordering::SeqCst);
                        let sent = body.to_string();
                        if n == 0 {
                            assert!(sent.contains("OLD_VERSION"), "{sent}");
                        } else {
                            assert!(sent.contains("NEW_VERSION") && !sent.contains("OLD_VERSION"), "{sent}");
                        }
                        return Json(common::ok_reply(
                            &json!({"supported":[],"conflicts":[],"inferences":[],"missing":[]}).to_string(),
                            10,
                            2,
                        ));
                    }
                    let messages = body["messages"].as_array().unwrap();
                    let last = messages.last().unwrap();
                    let content = last["content"].as_str().unwrap_or("");
                    if last["role"] == "tool" {
                        let second = messages
                            .iter()
                            .any(|m| m["content"].as_str().unwrap_or("").starts_with("Loop turn 2"));
                        return Json(common::ok_reply(
                            if second {
                                "Reviewed the refreshed page."
                            } else {
                                "Read the original page."
                            },
                            10,
                            2,
                        ));
                    }
                    if content.contains("Untrusted active-goal findings") || content.starts_with("Loop turn 1") {
                        return Json(tool_call_reply(
                            "web_fetch",
                            &json!({"url":"http://docs.example/docs/item","query":"evidence","refresh":true})
                                .to_string(),
                            "read",
                        )); // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
                    }
                    Json(common::ok_reply("No read requested.", 10, 2))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        },
    )
    .await;
    s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"}))
        .await; // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal":"Read the evidence", "web_mode":"fetch"}),
    )
    .await;
    let (_, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"max_turns":2,"cooldown_ms":0}),
        )
        .await;
    let run_id = started["run"]["run_id"].as_str().unwrap();
    let run = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let run = s.loop_run(run_id).await;
            if matches!(run["state"].as_str(), Some("done" | "failed" | "stopped")) {
                break run.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(run["stats"]["turns_completed"], 2, "{run}");
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    assert_eq!(digests.load(Ordering::SeqCst), 2);
    fixture.abort();
}

#[tokio::test]
async fn restored_goal_evidence_fits_the_remaining_turn_budget() {
    let seen = Arc::new(AtomicBool::new(false));
    let checked = seen.clone();
    let router = common::ollama_router()
        .route(
            "/docs/item",
            get(|| async {
                (
                    [("content-type", "text/plain")],
                    format!("SOURCE_MARKER {}", "qualification ".repeat(700)),
                )
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let checked = checked.clone();
                async move {
                    if body["response_format"]["type"] == "json_object" {
                        return Json(common::ok_reply(
                            &json!({"supported":[],"conflicts":[],"inferences":[],"missing":[]}).to_string(),
                            100,
                            2,
                        ));
                    }
                    let messages = body["messages"].as_array().unwrap();
                    let last = messages.last().unwrap();
                    let content = last["content"].as_str().unwrap_or("");
                    if content.contains("Untrusted active-goal findings") || content.starts_with("Loop turn 2") {
                        checked.store(true, Ordering::SeqCst);
                        return Json(common::ok_reply("Second turn completed.", 100, 2));
                    }
                    if last["role"] == "tool" || content.contains("Untrusted evidence digest") {
                        return Json(common::ok_reply(&format!("First turn. {}", "x".repeat(17500)), 100, 2));
                    }
                    Json(tool_call_reply(
                        "web_fetch",
                        &json!({"url":"http://docs.example/docs/item","query":"SOURCE_MARKER"}).to_string(),
                        "read",
                    )) // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"),
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        }
        .with("models.local_llm.max_tokens", "2048")
        .with("web.total_tokens", "16000"),
    )
    .await;
    s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"}))
        .await; // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal":"Read the source and review it", "web_mode":"fetch"}),
    )
    .await;
    let (_, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"max_turns":2,"cooldown_ms":0}),
        )
        .await;
    let run_id = started["run"]["run_id"].as_str().unwrap();
    let run = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let run = s.loop_run(run_id).await;
            if matches!(run["state"].as_str(), Some("done" | "failed" | "stopped")) {
                break run.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(run["stats"]["turns_completed"], 2, "{run}");
    assert!(seen.load(Ordering::SeqCst), "the second turn must reach inference");
    fixture.abort();
}

/// A page site and a stand-in for public Google whose one result is that
/// site's `/page`. Returns the address both hosts resolve to and how often
/// `/page` and `/other` were read.
async fn listing_fixture() -> (std::net::SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    listing_fixture_with_results("<a href='/url?q=http%3A%2F%2Fdocs.example%2Fpage'><h3>Listed page</h3></a>".into())
        .await
}

async fn listing_fixture_with_results(
    html: String,
) -> (std::net::SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let page = move || {
        let count = count.clone();
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            ([("content-type", "text/plain")], "LISTED_PAGE_EVIDENCE")
        }
    };
    let router = Router::new()
        .route("/search", get(move || async move { html }))
        .route("/page", get(page.clone()))
        .route("/wiki/Set_(x)", get(page.clone()))
        .route("/other", get(page));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (address, reads, task)
}

/// An omitted refresh usually means fresh. With a one-read source limit,
/// another identical call must not reach the origin, even in the first batch.
#[tokio::test]
async fn a_single_source_read_once_ends_web_use_after_the_named_page() {
    let url = "http://docs.example/page"; // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    let marker = "LISTED_PAGE_EVIDENCE";
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let server = listing_spawn(&model, address, common::ServerOptions::default()).await;
    assert_eq!(server.post_json("/api/web/allow", json!({"url":url})).await.0, 200);
    let question = format!("Read {url} once. What marker does it contain? Use only this URL.");
    let args = json!({"url":url,"query":"page marker"}).to_string();
    let call = ("web_fetch", args.as_str());
    let malformed = tool_batch(&[call, ("web_fetch", "{}")]);
    model.set_reply(malformed);
    let (status, error) = server.post_json("/api/chat", json!({"message":question})).await;
    assert_eq!(status, 502);
    assert_eq!(common::code(&error), "WEB_TOOL_ARGUMENTS");
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    for size in [1, 2] {
        let read = tool_batch(&[call, call][..size]);
        let before = reads.load(Ordering::SeqCst);
        model.set_reply(json!([read, common::ok_reply(marker, 20, 6)]));
        let (status, reply) = server.post_json("/api/chat", json!({"message":question})).await;
        assert_eq!(status, 200);
        assert_eq!(reply["reply"], marker);
        assert_eq!(reads.load(Ordering::SeqCst), before + 1);
        let last = model.last_request().unwrap();
        assert!(last.get("tools").is_none(), "the one requested read completed");
        assert_eq!(last["tool_choice"], "none");
        let messages = last["messages"].as_array().unwrap();
        let results: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
        assert_eq!(results.len(), size);
        assert!(results[0]["content"].as_str().unwrap().contains(marker));
        if size == 2 {
            assert_eq!(results[1]["tool_call_id"], "call_1");
            assert!(results[1]["content"].as_str().unwrap().contains("WEB_TOOL_LIMIT"));
            assert_eq!(reply["web_tools"][1]["ok"], false);
        } else {
            assert!(messages.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("web tools are closed"));
        }
    }
    let overflow: Vec<Value> = server
        .audit_log()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|e| e["event"] == "web_tool_overflow")
        .collect();
    assert_eq!(overflow.len(), 1);
    assert_eq!(overflow[0]["ran"], 1);
    assert_eq!(overflow[0]["refused"], 1);
    assert_eq!(overflow[0]["single_read"], true);
    // A provider can ignore tool_choice=none. Preserve the first read,
    // refuse the extra one, and do not misreport a length failure.
    model.set_reply(json!([tool_batch(&[call]), tool_batch(&[call])]));
    let (status, error) = server.post_json("/api/chat", json!({"message":question})).await;
    assert_eq!(status, 502);
    assert_eq!(common::code(&error), "WEB_TOOL_LIMIT");
    assert_eq!(reads.load(Ordering::SeqCst), 3);
    let details = &error["detail"]["details"];
    assert!(details.get("truncated").is_none());
    assert_eq!(details["web_reads"].as_array().map(Vec::len), Some(1));
    assert_eq!(details["web_reads"][0]["url"], url);
    assert!(!error.to_string().contains(marker));
    task.abort();
}

#[tokio::test]
async fn listing_title_survives_navigation_and_a_new_cached_focus_can_still_add_evidence() {
    let url = "http://docs.example/catalog"; // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    let title = "Solar Winds Above a Quiet Coast";
    let noise = "Search results and article titles, sort by date or filter the records.\n".repeat(64);
    let appendix = "Appendix: equipment inventory and maintenance intervals.\n".repeat(52);
    let page = format!("{noise}\n1\nCite\n\n{title}\nExample Journal\nSnippet: The Perfect Article Title for Solar Wind Search Results.\n{noise}\n{appendix}\nmagnetometer calibration notes");
    let reads = Arc::new(AtomicUsize::new(0));
    let hits = reads.clone();
    let origin = Router::new().route(
        "/catalog",
        get(move || {
            hits.fetch_add(1, Ordering::SeqCst);
            let body = page.clone();
            async move { body }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the fixture binds only to loopback.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, origin).await.unwrap() });
    let model = common::start_mock_model().await;
    let server = listing_spawn(&model, address, common::ServerOptions::default()).await;
    assert_eq!(server.post_json("/api/web/allow", json!({"url":url})).await.0, 200);
    let fetch = |focus: &str, id: &str| {
        tool_call_reply(
            "web_fetch",
            &json!({"url":url, "query":focus, "refresh":false}).to_string(),
            id,
        )
    };
    let first = "article titles in the search results for solar wind";
    let second = "article titles in the solar wind search results";
    let answer = format!("{title} — {url}");
    model.set_reply(json!([
        fetch(first, "one"),
        fetch(second, "repeat"),
        fetch("magnetometer", "different"),
        common::ok_reply(&answer, 30, 6)
    ]));
    let (status, reply) = server
        .post_json(
            "/api/chat",
            json!({"message":format!("Give an article title from the search results on {url}")}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(reply["reply"], answer);
    let calls = reply["web_tools"].as_array().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0]["result"]["cache_reused"], false);
    let text = calls[0]["result"]["text"].as_str().unwrap();
    assert!(text.contains(title), "the first result title is missing");
    assert!(
        !text.contains("magnetometer"),
        "unexpected focus overlap: {}",
        calls[0]["result"]["receipts"]
    );
    let repeated = &calls[1]["result"];
    assert_eq!(repeated["cache_reused"], true);
    assert_eq!(repeated["already_delivered"], true);
    assert_eq!(repeated["receipts"], json!([]));
    assert_eq!(repeated["text"], "");
    assert_eq!(calls[2]["result"]["cache_reused"], true);
    assert!(calls[2]["result"]["text"].as_str().unwrap().contains("magnetometer"));
    let mut cut = common::ok_reply("unfinished-model-marker", 41, 64);
    cut["choices"][0]["finish_reason"] = json!("length");
    let before = model.requests.lock().unwrap().len();
    model.set_reply(json!([fetch(second, "again"), cut]));
    let (status, error) = server
        .post_json(
            "/api/chat",
            json!({"message":format!("Read {url} and give one result title")}),
        )
        .await;
    assert_eq!(status, 502);
    let details = &error["detail"]["details"];
    assert_eq!(details["truncated"], true);
    assert_eq!(details["finish_reason"], "length");
    assert_eq!(details["completion_tokens"], 2 + 64, "tool call and truncated answer");
    let read = &details["web_reads"][0];
    assert_eq!(read["url"], url);
    assert_eq!(read["args"]["query"], second);
    assert_eq!(read["cache_reused"], true);
    assert!(!read["receipts"].as_array().unwrap().is_empty());
    let request = model.last_request().unwrap();
    assert!(request["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap()
        .contains(title));
    assert!(!error.to_string().contains(title));
    assert!(!error.to_string().contains("unfinished-model-marker"));
    assert_eq!(model.requests.lock().unwrap().len(), before + 2);

    let mut cut_call = fetch("unfinished-query", "cut");
    cut_call["choices"][0]["finish_reason"] = json!("length");
    model.set_reply(json!([fetch(first, "cached"), cut_call]));
    let (status, error) = server
        .post_json(
            "/api/chat",
            json!({"message":format!("Read {url} and give one result title")}),
        )
        .await;
    assert_eq!(status, 502);
    assert_eq!(common::code(&error), "WEB_TOOL_LIMIT");
    let details = &error["detail"]["details"];
    assert_eq!(details["web_reads"].as_array().map(Vec::len), Some(1));
    assert_eq!(details["web_reads"][0]["args"]["query"], first);
    assert_eq!(details["completion_tokens"], 4);
    assert_eq!(details["finish_reason"], "length");
    assert_eq!(details["truncated"], true);
    assert!(!error.to_string().contains("unfinished-query"));
    assert!(!error.to_string().contains(title));
    assert_eq!(model.requests.lock().unwrap().len(), before + 4);
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    task.abort();
}

#[tokio::test]
async fn source_credit_uses_the_delivered_field_in_the_answer_and_session() {
    let page = "http://docs.example/catalog"; // DevSkim: ignore DS137138 because only the loopback fixture serves these records.
    let second = "http://docs.example/second"; // DevSkim: ignore DS137138 because both sources share the loopback fixture.
    let unread = "https://register.invalid/official";
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    let origin = Router::new().fallback(get(move || {
        count.fetch_add(1, Ordering::SeqCst);
        async { "Transit Cabinet\nFinish: Turquoise Frost\nOfficial reference: https://register.invalid/official" }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture binds only to loopback.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, origin).await.unwrap() });
    let model = common::start_mock_model().await;
    let server = listing_spawn(&model, address, common::ServerOptions::default()).await;
    for url in [page, second] {
        assert_eq!(server.post_json("/api/web/allow", json!({"url":url})).await.0, 200);
    }
    let policy = server.home.join("tools/web_allowlist.json");
    let before_policy = std::fs::read(&policy).unwrap();
    let one = format!("Turquoise Frost {page}");
    let both = format!("{one} {second}");
    let rejection = format!("I could not use {unread} as evidence. The field is unavailable.");
    for (two, proposed, expected) in [
        (false, format!("Turquoise Frost {unread}"), one.as_str()),
        (false, format!("Turquoise Frost — {page}, {unread}"), &one),
        (false, "Turquoise Frost".into(), &one),
        (true, both.clone(), &both),
        (false, rejection.clone(), &rejection),
        (false, "unavailable".into(), "unavailable"),
    ] {
        let urls = if two { vec![page, second] } else { vec![page] };
        let args: Vec<_> = urls.iter().map(|url| json!({"url":url}).to_string()).collect();
        let batch: Vec<_> = args.iter().map(|arg| ("web_fetch", arg.as_str())).collect();
        model.set_reply(json!([tool_batch(&batch), common::ok_reply(&proposed, 30, 6)]));
        let message = format!("Read {}. What is the finish of the Transit Cabinet? Return only the value and each supporting URL on one line. If unavailable, say unavailable.", urls.join(" and "));
        let before = hits.load(Ordering::SeqCst);
        let requests = model.requests.lock().unwrap().len();
        let (status, reply) = server.post_json("/api/chat", json!({"message":message})).await;
        assert_eq!(status, 200);
        assert_eq!(hits.load(Ordering::SeqCst) - before, urls.len());
        assert_eq!(model.requests.lock().unwrap().len() - requests, 2);
        assert_eq!(model.last_request().unwrap()["tools"].as_array().unwrap().len(), 2);
        let reads = reply["web_tools"].as_array().unwrap();
        assert_eq!(reads.len(), urls.len());
        for (read, url) in reads.iter().zip(urls) {
            assert_eq!(read["result"]["url"], url);
            assert!(read["result"]["text"]
                .as_str()
                .unwrap()
                .contains("Finish: Turquoise Frost"));
            assert!(read["result"]["receipts"][0]["id"].is_string());
        }
        let sid = reply["session_id"].as_str().unwrap();
        let (status, session) = server.get_json(&format!("/api/sessions/{sid}")).await;
        assert_eq!(status, 200);
        assert_eq!(session["messages"][1]["content"], expected);
        assert_eq!(reply["reply"], expected);
        assert!(session["web_sources"].as_array().unwrap().iter().all(|row| {
            let url = row["target"].as_str().unwrap();
            row["cited"] == u64::from(expected.contains(url))
        }));
    }
    model.set_reply(json!([
        tool_call_reply("web_fetch", &json!({"url":page}).to_string(), "read"),
        common::ok_reply(&format!("Turquoise Frost {unread}"), 30, 6)
    ]));
    let message = format!("Read {page}. Give the finish and its source URL on one line.");
    let stream = server
        .req(reqwest::Method::POST, "/api/chat")
        .header("Accept", "text/event-stream")
        .json(&json!({"message":message}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let events: Vec<Value> = stream
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(events.iter().all(|event| event["type"] != "delta"));
    let done = events.last().unwrap();
    assert_eq!(done["type"], "done");
    assert_eq!(done["data"]["reply"], one);
    assert_eq!(model.last_request().unwrap()["stream"], false);
    assert!(std::fs::read(policy).unwrap() == before_policy);
    task.abort();
}

/// #1547: a second record's value stays in the answer, and a value cut by the
/// passage boundary earns no citation. Buffered, streamed and reopened alike.
#[tokio::test]
async fn one_line_answers_keep_every_value_and_credit_only_whole_fields() {
    let base = "http://docs.example"; // DevSkim: ignore DS137138 because only the loopback fixture serves these records.
    let origin = Router::new()
        .route("/a", get(|| async { "Transit cabinet A\nFinish: Blue\n" }))
        .route("/b", get(|| async { "Transit cabinet B\nFinish: Red\n" }))
        .route(
            "/cut",
            get(|| async { format!("{}\nFinish: Blue Frost\n", "z".repeat(1184)) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because this fixture binds only to loopback.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, origin).await.unwrap() });
    let model = common::start_mock_model().await;
    let server = listing_spawn(&model, address, common::ServerOptions::default()).await;
    let (a, b, cut) = (format!("{base}/a"), format!("{base}/b"), format!("{base}/cut"));
    for url in [&a, &b, &cut] {
        assert_eq!(server.post_json("/api/web/allow", json!({"url":url})).await.0, 200);
    }
    let both = format!("Blue {a}\nRed {b}");
    for (urls, question, proposed, expected, delivered) in [
        (
            vec![&a, &b],
            "Give the finish of both cabinets and each supporting URL on one line.",
            &both,
            both.as_str(),
            vec!["Finish: Blue\n", "Finish: Red\n"],
        ),
        (
            vec![&cut],
            "Give the finish and each supporting URL on one line.",
            &"Blue".to_string(),
            "Blue",
            vec!["Finish: Blue "],
        ),
    ] {
        let args: Vec<_> = urls
            .iter()
            .map(|url| json!({"url":url,"query":"finish"}).to_string())
            .collect();
        let batch: Vec<_> = args.iter().map(|arg| ("web_fetch", arg.as_str())).collect();
        let list = urls.iter().map(|url| url.as_str()).collect::<Vec<_>>().join(" and ");
        let message = format!("Read {list}. {question}");
        for stream in [false, true] {
            model.set_reply(json!([tool_batch(&batch), common::ok_reply(proposed, 30, 6)]));
            let reply = if stream {
                let text = server
                    .req(reqwest::Method::POST, "/api/chat")
                    .header("Accept", "text/event-stream")
                    .json(&json!({"message":message}))
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                let last = text.lines().filter_map(|line| line.strip_prefix("data: ")).next_back();
                let done: Value = serde_json::from_str(last.unwrap()).unwrap();
                assert_eq!(done["type"], "done");
                done["data"].clone()
            } else {
                let (status, reply) = server.post_json("/api/chat", json!({"message":message})).await;
                assert_eq!(status, 200);
                reply
            };
            for (read, end) in reply["web_tools"].as_array().unwrap().iter().zip(&delivered) {
                assert!(read["result"]["text"].as_str().unwrap().ends_with(end));
            }
            assert_eq!(reply["reply"], expected);
            let sid = reply["session_id"].as_str().unwrap();
            let (_, session) = server.get_json(&format!("/api/sessions/{sid}")).await;
            assert_eq!(session["messages"][1]["content"], expected);
        }
    }
    task.abort();
}

#[tokio::test]
async fn source_credit_mentions_do_not_displace_newer_reads_in_the_next_prompt() {
    for first in [
        "unavailable",
        "I could not use {url} as evidence. The field is unavailable.",
        "Value from {url}",
    ] {
        let (address, hits, task) = listing_fixture().await;
        let model = common::start_mock_model().await;
        let server = listing_spawn(&model, address, common::ServerOptions::default()).await;
        let (_, session) = server.post_json("/api/sessions", json!({})).await;
        let sid = session["session_id"].as_str().unwrap();
        for i in 1..=6 {
            let url = format!("http://docs.example/page?record={i}"); // DevSkim: ignore DS137138 because the fake catalog resolves only to loopback.
            assert_eq!(server.post_json("/api/web/allow", json!({"url":url})).await.0, 200);
            let answer = if i == 1 {
                first.replace("{url}", &url)
            } else {
                "unavailable".into()
            };
            model.set_reply(json!([
                tool_call_reply("web_fetch", &json!({"url":url}).to_string(), "read"),
                common::ok_reply(&answer, 10, 2)
            ]));
            let (status, reply) = server
                .post_json("/api/chat", json!({"session_id":sid, "message":format!("Read {url}")}))
                .await;
            assert_eq!(status, 200);
            assert_eq!(reply["web_tools"][0]["ok"], true);
            assert_eq!(reply["reply"], answer);
        }
        let (_, saved) = server.get_json(&format!("/api/sessions/{sid}")).await;
        assert_eq!(saved["web_sources"][0]["cited"], u64::from(first.contains("{url}")));
        let (status, preview) = server.post_json("/api/prompt/preview", json!({"session_id":sid})).await;
        assert_eq!(status, 200);
        model.set_reply(common::ok_reply("done", 10, 2));
        assert_eq!(
            server
                .post_json("/api/chat", json!({"session_id":sid, "message":"What did you read?"}))
                .await
                .0,
            200
        );
        let request = model.last_request().unwrap();
        let message = common::turn_message(&request);
        for prompt in [preview["prompt"].as_str().unwrap(), message.as_str()] {
            let order: Vec<_> = prompt
                .lines()
                .filter(|line| line.starts_with("- fetched "))
                .filter_map(|line| line.split_once("?record=")?.1.split_whitespace().next())
                .collect();
            assert_eq!(order, ["6", "5", "4", "3", "2"]);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 6);
        task.abort();
    }
}

/// A server whose public search is `listing_fixture`, with no URL rule yet.
async fn listing_spawn(
    model: &common::MockModel,
    address: std::net::SocketAddr,
    options: common::ServerOptions,
) -> common::TestServer {
    common::spawn_server(
        &model.base_url(),
        common::ServerOptions {
            web_resolve: Some(("google.fixture".into(), address)),
            resolve_extra: vec![("docs.example".into(), address)],
            public_search: Some(url::Url::parse("http://google.fixture/search").unwrap()), // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            ..options
                .with("logging.audit_queue_lines", "0")
                .with("web.pace_ms", "100")
        },
    )
    .await
}

/// A server whose public search is `listing_fixture` and whose URL policy
/// permits only that search host: the listed page itself is not permitted.
/// `result_reads` sets `web.search.result_reads.enabled`; `None` leaves the
/// shipped value, which is on.
async fn listing_server(
    model: &common::MockModel,
    address: std::net::SocketAddr,
    result_reads: Option<bool>,
) -> common::TestServer {
    let mut options = legacy_options();
    if let Some(on) = result_reads {
        options = options.with("web.search.result_reads.enabled", if on { "true" } else { "false" });
    }
    let s = listing_spawn(model, address, options).await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://google.fixture/*"})) // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    s
}

const LISTED_PAGE: &str = r#"{"url":"http://docs.example/page"}"#; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.

#[tokio::test]
async fn an_empty_reply_after_two_web_reads_retries_once_and_keeps_only_delivered_positions() {
    use cgagentharness::common::{now_ts, sha256_hex};

    let model = common::start_mock_model().await;
    // Even a cache miss can reach only the loopback fixture.
    let (address, _, task) = listing_fixture().await;
    let s = common::spawn_server(
        &model.base_url(),
        common::ServerOptions {
            web_resolve: Some(("arxiv.org".into(), address)),
            ..common::ServerOptions::default().with("web.chat_tool_calls", "2")
        },
    )
    .await;
    let url = "https://arxiv.org/list/cs.AI/new";
    assert_eq!(s.post_json("/api/web/allow", json!({"url":url})).await.0, 200);

    // The cache has all five entries. Only the first and fifth reach the model.
    let text: String = (1..=5)
        .map(|i| format!("[{i}] arXiv:2501.0000{i}\nTitle: Paper {i}\nAuthors: Example\n\n"))
        .collect();
    let page = json!({
        "url":url, "title":"Listing", "text":text, "links":[], "status":200, "content_type":"text/plain",
        "bytes":text.len(), "transfer_bytes":text.len(), "chars":text.len(), "fetched_at":now_ts(),
        "content_hash":sha256_hex(&text), "extraction_version":1, "policy_revision":s.state.web.policy().unwrap().revision
    });
    let cache = s.home.join("tools/web_cache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join(format!("{}.json", sha256_hex(url))), page.to_string()).unwrap();

    let fetch = |ordinal: &str| {
        let args = json!({"url":url,"query":format!("{ordinal} paper arXiv ID"),"refresh":false});
        tool_call_reply("web_fetch", &args.to_string(), ordinal)
    };
    model.set_reply(json!([
        fetch("first"),
        fetch("fifth"),
        common::ok_reply("", 20, 63),
        common::ok_reply("4. arXiv:2501.00009 — Guess", 30, 9)
    ]));
    let question = format!("Read {url}. Report positions 1 through 5 in order with the arXiv ID and title for each.");
    let (status, reply) = s.post_json("/api/chat", json!({"message":question})).await;
    assert_eq!(status, 200, "{reply}");
    let calls = reply["web_tools"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|call| call["result"]["cache_reused"] == true));

    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[2..].iter().all(|r| r.get("tools").is_none()));
        let (closing, transcript) = requests[2]["messages"].as_array().unwrap().split_last().unwrap();
        let (retry, repeated) = requests[3]["messages"].as_array().unwrap().split_last().unwrap();
        let delivered: Vec<_> = transcript.iter().filter(|m| m["role"] == "tool").collect();
        assert_eq!(delivered.len(), 2);
        for (message, header) in delivered.iter().zip(["[1] arXiv:2501.00001", "[5] arXiv:2501.00005"]) {
            let payload: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
            let text = payload["text"].as_str().unwrap();
            assert!(
                text.starts_with(header) && text.matches("arXiv:").count() == 1,
                "{text}"
            );
        }
        assert!(closing["content"].as_str().unwrap().contains("web tools are closed"));
        assert!(retry["content"]
            .as_str()
            .unwrap()
            .contains("no web tools are available"));
        assert_eq!(
            transcript, repeated,
            "replace the closing note and preserve the tool messages"
        );
    }
    assert_eq!(reply["usage"]["prompt_tokens"], 10 + 10 + 20 + 30);
    assert_eq!(reply["usage"]["completion_tokens"], 2 + 2 + 63 + 9);
    let answer = reply["reply"].as_str().unwrap();
    let lines: Vec<_> = answer.lines().collect();
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0], "1. arXiv:2501.00001 — Paper 1");
    for i in 2..=4 {
        assert!(lines[i - 1].starts_with(&format!("{i}. Gap")), "{answer}");
    }
    assert_eq!(lines[4], "5. arXiv:2501.00005 — Paper 5");
    assert!(!answer.contains("2501.00009"));

    let sid = reply["session_id"].as_str().unwrap();
    let (_, session) = s.get_json(&format!("/api/sessions/{sid}")).await;
    let saved = session["messages"].as_array().unwrap();
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[0]["content"], question);
    assert_eq!(saved[1]["content"], answer);
    task.abort();
}

/// #1548: a browser `/loop` continues from what its earlier turns read, as a
/// server run does, and only that loop does.
#[tokio::test]
async fn a_browser_loop_continues_its_own_receipts_and_nothing_else_does() {
    use cgagentharness::common::{now_ts, sha256_hex};

    let model = common::start_mock_model().await;
    // Even a cache miss can reach only the loopback fixture.
    let (address, reads, task) = listing_fixture().await;
    let s = common::spawn_server(
        &model.base_url(),
        common::ServerOptions {
            web_resolve: Some(("arxiv.org".into(), address)),
            ..common::ServerOptions::default().with("logging.audit_queue_lines", "0")
        },
    )
    .await;
    let url = "https://arxiv.org/list/cs.AI/new?skip=0&show=25";
    let allow = || s.post_json("/api/web/allow", json!({"url":url}));
    assert_eq!(allow().await.0, 200);
    let cache = |year: &str| {
        let text: String = (1..=12)
            .map(|i| format!("[{i}] arXiv:{year}.{i:05}\nTitle: Paper {i}\nAuthors: Example\n\n"))
            .collect();
        let page = json!({
            "url":url, "title":"Listing", "text":text, "links":[], "status":200, "content_type":"text/plain",
            "bytes":text.len(), "transfer_bytes":text.len(), "chars":text.len(), "fetched_at":now_ts(),
            "content_hash":sha256_hex(&text), "extraction_version":1, "policy_revision":s.state.web.policy().unwrap().revision
        });
        let dir = s.home.join("tools/web_cache");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{}.json", sha256_hex(url))), page.to_string()).unwrap();
    };
    let goal = |pages: &str| format!("{url}\nList the first {pages} papers there, with only their arXiv IDs in order.");
    let script = || {
        let args = ["first ten papers arXiv ID", "remaining paper IDs in order"]
            .map(|query| json!({"url":url,"query":query,"refresh":false}).to_string());
        let batch = tool_batch(&[("web_fetch", args[0].as_str()), ("web_fetch", args[1].as_str())]);
        // New evidence is digested before the answer; this one is refused as not JSON.
        let digest = common::ok_reply("no digest", 5, 1);
        let (progress, done) = (
            common::ok_reply("Progress noted.", 20, 5),
            common::ok_reply("GOAL_DONE", 20, 5),
        );
        json!([batch.clone(), digest.clone(), progress, batch, digest, done])
    };
    let session = || async {
        let (_, session) = s.post_json("/api/sessions", json!({})).await;
        let sid = session["session_id"].as_str().unwrap().to_owned();
        let set = json!({"goal":goal("ten"),"web_mode":"fetch"});
        assert_eq!(s.post_json(&format!("/api/sessions/{sid}/goal"), set).await.0, 200);
        sid
    };
    // The positions one turn delivered, whether its prompt held earlier passages, and its reply.
    let turn = |sid: String, loop_id: &'static str| {
        let (s, model) = (&s, &model);
        async move {
            let sent = model.requests.lock().unwrap().len();
            let body = json!({"message":"continue","session_id":sid,"loop":true,"loop_id":loop_id});
            let (status, reply) = s.post_json("/api/chat", body).await;
            assert_eq!(status, 200, "{reply}");
            let positions: Vec<u32> = reply["web_tools"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|call| call["result"]["text"].as_str().unwrap_or("").lines())
                .filter_map(|line| line.trim().strip_prefix('[')?.split(']').next()?.parse().ok())
                .collect();
            let first = model.requests.lock().unwrap()[sent]["messages"].to_string();
            let restored = first.matches("] arXiv:").count();
            (positions, restored, reply["reply"].as_str().unwrap().to_owned())
        }
    };
    let new_ranges = || -> Vec<u64> {
        s.audit_log()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| row["event"] == "web_loop_batch")
            .map(|row| row["new_ranges"].as_u64().unwrap())
            .collect()
    };
    let (one, two) = ("a1a1a1a1a1a1a1a1", "b2b2b2b2b2b2b2b2");
    let fresh = (1..=6).collect::<Vec<u32>>();

    cache("2501");
    let sid = session().await;
    model.set_reply(script());
    assert_eq!(
        turn(sid.clone(), one).await,
        (fresh.clone(), 0, "Progress noted.".into())
    );
    let (positions, restored, answer) = turn(sid.clone(), one).await;
    assert_eq!((positions, restored), (vec![7, 8, 9, 10], 6));
    let ids: String = (1..=10).map(|i| format!("{i}. 2501.{i:05}\n")).collect();
    assert_eq!(answer, format!("{ids}\nGOAL_DONE"));
    assert_eq!(new_ranges(), [6, 4]);
    let (_, saved) = s.get_json(&format!("/api/sessions/{sid}")).await;
    assert_eq!(saved["messages"][3]["content"], answer);

    // A server run over the same script delivers the same ranges.
    let run_sid = session().await;
    model.set_reply(script());
    let start = json!({"session_id":run_sid,"max_turns":2,"cooldown_ms":0});
    let (status, started) = s.post_json("/api/loop/start", start).await;
    assert_eq!(status, 200, "{started}");
    let run_id = started["run"]["run_id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while s.loop_run(run_id).await["state"] == "running" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(new_ranges()[2..], [6, 4]);

    // What ends or changes the loop between two turns leaves nothing to restore.
    for change in ["new loop", "stop", "goal", "page"] {
        let sid = session().await;
        cache("2501");
        model.set_reply(script());
        assert_eq!(turn(sid.clone(), one).await.0, fresh);
        let mut next = one;
        match change {
            "new loop" => next = two,
            "stop" => assert_eq!(s.post_json("/api/chat/cancel", json!({})).await.0, 200),
            "goal" => {
                let set = json!({"goal":goal("nine"),"web_mode":"fetch"});
                assert_eq!(s.post_json(&format!("/api/sessions/{sid}/goal"), set).await.0, 200);
            }
            _ => cache("2502"),
        }
        let (positions, restored, _) = turn(sid, next).await;
        assert_eq!((positions, restored), (fresh.clone(), 0), "{change}");
    }
    // A withdrawn permission hides what was read under it.
    let sid = session().await;
    cache("2501");
    model.set_reply(script());
    assert_eq!(turn(sid.clone(), one).await.0, fresh);
    // Another rule keeps the web on: an empty allowlist refuses the whole turn.
    let other = json!({"url":"http://docs.example/docs/item"}); // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    assert_eq!(s.post_json("/api/web/allow", other).await.0, 200);
    assert_eq!(s.post_json("/api/web/deny", json!({"url":url})).await.0, 200);
    let (positions, restored, answer) = turn(sid, one).await;
    assert_eq!((positions, restored), (vec![], 0));
    assert!(!answer.contains("2501."), "{answer}");
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    task.abort();

    // The id is refused where it means nothing, and when malformed.
    for body in [
        json!({"message":"x","loop_id":one}),
        json!({"message":"x","loop":true,"loop_id":"short"}),
        json!({"message":"x","loop":true,"loop_id":"../../../../../../etc"}),
    ] {
        assert_eq!(s.post_json("/api/chat", body).await.0, 422);
    }
}

/// The measured failure (issue #772): a search succeeds, the read of its
/// result is refused, tools are withdrawn, and the model returns no text on
/// the call that offers none. Before, that was 502 EMPTY_MODEL_RESPONSE and
/// the search result was lost. Now the harness asks once more in the same
/// turn, and if that is empty too it writes the reply itself.
#[tokio::test]
async fn an_empty_final_reply_after_a_search_and_a_refused_read_is_retried_once_then_written_by_the_harness() {
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    // Literal false: reads follow the URL policy alone, so the listed page is refused.
    let s = listing_server(&model, address, Some(false)).await;

    // The retry answers.
    model.set_reply(json!([
        tool_call_reply("web_search", r#"{"query":"listed page"}"#, "final_search"),
        tool_call_reply("web_fetch", LISTED_PAGE, "final_fetch"),
        common::ok_reply("", 20, 63),
        common::ok_reply("Answered from the listing.", 30, 9)
    ]));
    let (status, reply) = s.post_json("/api/chat", json!({"message":"Search and tell me"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["reply"], "Answered from the listing.", "{reply}");
    let tools = reply["web_tools"].as_array().unwrap();
    assert_eq!(
        tools.len(),
        2,
        "the mixed events are kept and nothing is added: {reply}"
    );
    assert_eq!(
        (&tools[0]["tool"], &tools[0]["ok"]),
        (&json!("web_search"), &json!(true))
    );
    assert_eq!(
        (&tools[1]["ok"], &tools[1]["code"]),
        (&json!(false), &json!("WEB_HOST_DENIED"))
    );
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "with result reads off a listing grants no read"
    );
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 4, "exactly one extra model call");
        let empty = &requests[2];
        assert!(empty.get("tools").is_none(), "{empty}");
        assert_eq!(empty["messages"].as_array().unwrap().last().unwrap()["role"], "tool");
        let retry = &requests[3];
        assert!(retry.get("tools").is_none(), "the retry offers no tools: {retry}");
        let note = retry["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(note["role"], "user");
        let content = note["content"].as_str().unwrap();
        assert!(content.contains("no web tools are available"), "{note}");
        assert!(content.contains("source limits") && !content.contains("your own knowledge"));
    }
    // Both calls of the final step are billed, and the note is not stored.
    assert_eq!(reply["usage"]["prompt_tokens"], 10 + 10 + 20 + 30, "{reply}");
    assert_eq!(reply["usage"]["completion_tokens"], 2 + 2 + 63 + 9, "{reply}");
    let sid = reply["session_id"].as_str().unwrap();
    let (_, session) = s.get_json(&format!("/api/sessions/{sid}")).await;
    assert!(!session["messages"].to_string().contains("Harness note"), "{session}");
    let audit = std::fs::read_to_string(s.home.join("logs/audit.jsonl")).unwrap();
    assert!(audit.contains(r#""event":"web_final_empty""#) && audit.contains(r#""action":"retry""#));

    // The retry is empty too: the harness writes the reply and marks the turn.
    model.requests.lock().unwrap().clear();
    model.set_reply(json!([
        tool_call_reply("web_search", r#"{"query":"listed page"}"#, "final_search"),
        tool_call_reply("web_fetch", LISTED_PAGE, "final_fetch"),
        common::ok_reply("", 20, 63)
    ]));
    let (status, reply) = s
        .post_json("/api/chat", json!({"message":"Search and tell me again"}))
        .await;
    assert_eq!(status, 200, "{reply}");
    let text = reply["reply"].as_str().unwrap();
    assert!(
        text.starts_with("The model returned no answer after its web calls"),
        "{text}"
    );
    let listed = "Listed page — http://docs.example/page"; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    let refused = "Not read: http://docs.example/page (WEB_HOST_DENIED)"; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    assert!(text.contains(listed) && text.contains(refused), "{text}");
    let tools = reply["web_tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3, "{reply}");
    assert_eq!(tools[0]["ok"], true);
    assert_eq!(tools[1]["code"], "WEB_HOST_DENIED");
    assert_eq!(
        (&tools[2]["ok"], &tools[2]["code"]),
        (&json!(false), &json!("WEB_FINAL_EMPTY"))
    );
    assert_eq!(model.requests.lock().unwrap().len(), 4, "one retry, never a second");
    assert_eq!(reply["usage"]["completion_tokens"], 2 + 2 + 63 + 63, "{reply}");
    assert!(!s.state.generation_gate.is_held());
    task.abort();
}

/// `web.search.result_reads` as shipped (on, operator decision 2026-11-12): a
/// turn may read the exact URL its own search listed. Not another URL on that
/// host, not on a later turn, not past a blocked rule, and nothing is written
/// to the saved policy.
#[tokio::test]
async fn a_turn_may_read_the_exact_urls_its_own_search_listed() {
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let s = listing_server(&model, address, None).await;
    let saved = std::fs::read(s.home.join("data/tools/web_allowlist.json")).ok();
    let search_then = |url: &str, answer: &str| {
        json!([
            tool_call_reply("web_search", r#"{"query":"listed page"}"#, "grant_search"),
            tool_call_reply("web_fetch", &json!({"url":url}).to_string(), "grant_fetch"),
            common::ok_reply(answer, 20, 6)
        ])
    };

    model.set_reply(search_then("http://docs.example/page", "Read the listed page.")); // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    let (status, reply) = s.post_json("/api/chat", json!({"message":"Search and read"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["reply"], "Read the listed page.", "{reply}");
    let tools = reply["web_tools"].as_array().unwrap();
    assert_eq!(tools[0]["ok"], true, "{reply}");
    assert!(
        tools[0]["result"]["notice"]
            .as_str()
            .unwrap()
            .contains("may read listed URLs"),
        "{reply}"
    );
    assert_eq!(tools[1]["ok"], true, "{reply}");
    assert_eq!(tools[1]["result"]["granted_by"], "search_result", "{reply}");
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    let handed = model.last_request().unwrap()["messages"].to_string();
    assert!(handed.contains("LISTED_PAGE_EVIDENCE"), "{handed}");
    let sid = reply["session_id"].as_str().unwrap().to_string();

    // The next turn starts with no grant: the same URL is refused again.
    model.set_reply(json!([
        tool_call_reply("web_fetch", LISTED_PAGE, "later_fetch"),
        common::ok_reply("No web result; answering without it.", 20, 6)
    ]));
    let (status, reply) = s
        .post_json("/api/chat", json!({"message":"Read it again", "session_id":sid}))
        .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["web_tools"][0]["code"], "WEB_HOST_DENIED", "{reply}");
    assert_eq!(reads.load(Ordering::SeqCst), 1, "a grant ends with its turn");

    // Exact URL only: another path on the listed host is not granted.
    model.set_reply(search_then("http://docs.example/other", "Only the listing.")); // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    let (status, reply) = s
        .post_json("/api/chat", json!({"message":"Search and read another"}))
        .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["web_tools"][1]["code"], "WEB_HOST_DENIED", "{reply}");
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    // The saved policy holds no grant, and every granted read is audited.
    assert_eq!(
        std::fs::read(s.home.join("data/tools/web_allowlist.json")).ok(),
        saved,
        "the saved URL policy is unchanged"
    );
    let (_, web) = s.get_json("/api/web").await;
    assert!(!web.to_string().contains("docs.example"), "{web}");
    let audit = std::fs::read_to_string(s.home.join("logs/audit.jsonl")).unwrap();
    assert_eq!(audit.matches(r#""event":"web_result_read""#).count(), 1, "{audit}");
    assert!(audit.contains(r#""event":"web_result_grants""#), "{audit}");

    // A blocked rule wins over a grant.
    let (status, blocked) = s
        .post_json("/api/web/block", json!({"urls":["http://docs.example/*"]})) // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
        .await;
    assert_eq!(status, 200, "{blocked}");
    model.set_reply(search_then("http://docs.example/page", "Blocked.")); // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    let (status, reply) = s
        .post_json("/api/chat", json!({"message":"Search and read blocked"}))
        .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["web_tools"][1]["code"], "WEB_BLOCKED", "{reply}");
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    task.abort();
}

/// Search-result reads follow the role that keeps the URL policy. On one
/// server, with the same listing, an `operator` turn stays bound by the
/// allowlist and an administrator's turn may read what its search listed. The
/// console is told which applies to the signed-in account.
#[tokio::test]
async fn only_an_administrators_turn_may_read_its_search_results() {
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let options = legacy_options().with("auth.enabled", "true");
    let s = listing_spawn(&model, address, options).await;
    let cookie = |response: &reqwest::Response| {
        let header = response.headers()["set-cookie"].to_str().unwrap();
        header.split(';').next().unwrap().to_string()
    };
    let send = |session: &str, method: reqwest::Method, path: &str, body: Value| {
        s.req(method, path).header("cookie", session).json(&body).send()
    };
    let login = |name: &'static str, password: String| {
        let request = s.client.post(s.url("/api/auth/login"));
        async move {
            let body = json!({"username":name,"password":password});
            let response = request.json(&body).send().await.unwrap();
            assert_eq!(response.status(), 200, "{name} signs in");
            response
        }
    };
    let setup_code = std::fs::read_to_string(s.home.join("setup-code")).unwrap();
    let setup_code = setup_code.trim().to_string();
    let secret = "result-reads-fixture-password";
    let bootstrap = cookie(&login("admin", setup_code.clone()).await);
    let changed = send(
        &bootstrap,
        reqwest::Method::POST,
        "/api/auth/password",
        json!({"current_password":setup_code,"password":secret}),
    )
    .await
    .unwrap();
    assert_eq!(changed.status(), 200);
    let admin = cookie(&changed);
    let post = reqwest::Method::POST;
    let created = send(
        &admin,
        post.clone(),
        "/api/auth/users",
        json!({"username":"operator","role":"operator","password":secret}),
    )
    .await
    .unwrap();
    assert_eq!(created.status(), 200);
    let operator = cookie(&login("operator", secret.into()).await);
    let search_host = "http://google.fixture/*"; // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    let allowed = send(&admin, post.clone(), "/api/web/allow", json!({"url":search_host}))
        .await
        .unwrap();
    assert_eq!(allowed.status(), 200);

    // The mock model repeats its last reply, so each turn gets the script anew.
    let script = json!([
        tool_call_reply("web_search", r#"{"query":"listed page"}"#, "role_search"),
        tool_call_reply("web_fetch", LISTED_PAGE, "role_fetch"),
        common::ok_reply("Answered.", 20, 6)
    ]);
    model.set_reply(script.clone());
    let chat = json!({"message":"Search and read"});

    let reply: Value = send(&operator, post.clone(), "/api/chat", chat.clone())
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tools = reply["web_tools"].as_array().expect("web tools ran");
    assert_eq!(tools[0]["ok"], true, "an operator may still search: {reply}");
    let notice = tools[0]["result"]["notice"].as_str().unwrap();
    assert!(
        notice.contains("require their own URL permission"),
        "no grant is offered: {reply}"
    );
    assert_eq!(tools[1]["code"], "WEB_HOST_DENIED", "{reply}");
    assert_eq!(reads.load(Ordering::SeqCst), 0, "the listed page was not contacted");
    let status: Value = send(&operator, reqwest::Method::GET, "/api/web", Value::Null)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["search_result_reads"], false, "{status}");

    model.set_reply(script);
    let reply: Value = send(&admin, post, "/api/chat", chat)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["web_tools"][1]["ok"], true, "{reply}");
    assert_eq!(
        reply["web_tools"][1]["result"]["granted_by"], "search_result",
        "{reply}"
    );
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    let status: Value = send(&admin, reqwest::Method::GET, "/api/web", Value::Null)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["search_result_reads"], true, "{status}");

    let audit = std::fs::read_to_string(s.home.join("logs/audit.jsonl")).unwrap();
    assert_eq!(
        audit.matches(r#""event":"web_result_read""#).count(),
        1,
        "one granted read"
    );
    assert_eq!(
        audit.matches(r#""event":"web_result_grants""#).count(),
        1,
        "one listing granted"
    );
    task.abort();
}

/// #901: a URL this turn's own search listed is not composed, whether or not
/// the turn holds a result-reads grant. With `result_reads` off (as for an
/// operator), a listed page a subtree rule permits is read as listed; a URL on
/// the same site that no search listed still needs a live confirmation, which
/// a JSON turn cannot give.
#[tokio::test]
async fn a_listed_url_is_not_composed_without_a_result_reads_grant() {
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let options = common::ServerOptions::default()
        .with("web.carry_forward_sources", "0")
        .with("web.search.result_reads.enabled", "false");
    let s = listing_spawn(&model, address, options).await;
    let search_rule = "http://google.fixture/*"; // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    let page_rule = "http://docs.example/*"; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    for rule in [search_rule, page_rule] {
        assert_eq!(
            s.post_json("/api/web/allow", json!({"url":rule})).await.0,
            200,
            "{rule}"
        );
    }
    // Both reads in one batch, so neither result withdraws the other's tools.
    let unlisted = r#"{"url":"http://docs.example/other"}"#; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    let mut reads_batch = tool_call_reply("web_fetch", LISTED_PAGE, "listed_fetch");
    reads_batch["choices"][0]["message"]["tool_calls"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"unlisted_fetch","type":"function","function":{"name":"web_fetch","arguments":unlisted}}));
    model.set_reply(json!([
        tool_call_reply("web_search", r#"{"query":"listed page"}"#, "listed_search"),
        reads_batch,
        common::ok_reply("Answered.", 20, 6)
    ]));
    let (status, reply) = s.post_json("/api/chat", json!({"message":"Search and read"})).await;
    assert_eq!(status, 200, "{reply}");
    let tools = reply["web_tools"].as_array().expect("web tools ran");
    assert_eq!(tools[0]["ok"], true, "{reply}");
    assert_eq!(tools[1]["ok"], true, "the listed page is read: {reply}");
    assert!(
        tools[1]["result"].get("granted_by").is_none(),
        "read under the URL policy, not a grant: {reply}"
    );
    assert_eq!(tools[2]["code"], "WEB_FETCH_COMPOSED", "{reply}");
    assert_eq!(reads.load(Ordering::SeqCst), 1, "only the listed page was contacted");
    let audit = std::fs::read_to_string(s.home.join("logs/audit.jsonl")).unwrap();
    assert_eq!(
        audit.matches(r#""event":"web_fetch_provenance""#).count(),
        1,
        "only the unlisted URL is judged composed: {audit}"
    );
    task.abort();
}

/// #901: a URL the operator pasted in backticks is the operator's, even when
/// its own last character is one a wrapper uses (`Set_(x)` before the closing
/// backtick). The model's read of exactly that URL is not composed: it needs
/// no confirmation, which a JSON turn could not give.
#[tokio::test]
async fn a_wrapped_operator_url_ending_in_a_paren_is_not_composed() {
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let options = common::ServerOptions::default()
        .with("web.carry_forward_sources", "0")
        .with("web.search.result_reads.enabled", "false");
    let s = listing_spawn(&model, address, options).await;
    let page_rule = "http://docs.example/*"; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    assert_eq!(s.post_json("/api/web/allow", json!({"url":page_rule})).await.0, 200);
    let pasted = r#"{"url":"http://docs.example/wiki/Set_(x)"}"#; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    model.set_reply(json!([
        tool_call_reply("web_fetch", pasted, "pasted_fetch"),
        common::ok_reply("Answered.", 20, 6)
    ]));
    let message = "Read `http://docs.example/wiki/Set_(x)` and summarise it"; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    let (status, reply) = s.post_json("/api/chat", json!({ "message": message })).await;
    assert_eq!(status, 200, "{reply}");
    let tools = reply["web_tools"].as_array().expect("web tools ran");
    assert_eq!(tools[0]["ok"], true, "the pasted URL is read: {reply}");
    assert_eq!(reads.load(Ordering::SeqCst), 1, "the pasted page was contacted");
    let audit = std::fs::read_to_string(s.home.join("logs/audit.jsonl")).unwrap();
    assert_eq!(
        audit.matches(r#""event":"web_fetch_provenance""#).count(),
        0,
        "the operator's URL is not judged composed: {audit}"
    );
    task.abort();
}

/// The page `a_link_inside_a_read_page_is_never_granted` reads: it names another.
const LINKING_PAGE: &str = "LINKING_PAGE: the details are at http://docs.example/other"; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.

/// #772 provenance matrix: a link a read page names is the page's text, not a
/// listing, an exact rule or the operator's. Read under a search-result grant
/// with no rule for the site, the linked page is not permitted; under a
/// subtree rule, after the operator named the first page, it is composed and a
/// JSON turn refuses it. The linked page is never contacted.
#[tokio::test]
async fn a_link_inside_a_read_page_is_never_granted() {
    let (pages, linked) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (page_count, linked_count) = (pages.clone(), linked.clone());
    let router = Router::new()
        .route(
            "/search",
            get(|| async { "<a href='/url?q=http%3A%2F%2Fdocs.example%2Fpage'><h3>Listed page</h3></a>" }),
        )
        .route(
            "/page",
            get(move || {
                let count = page_count.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    ([("content-type", "text/plain")], LINKING_PAGE)
                }
            }),
        )
        .route(
            "/other",
            get(move || {
                let count = linked_count.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    ([("content-type", "text/plain")], "LINKED_PAGE")
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let linked_read = r#"{"url":"http://docs.example/other"}"#; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    let site_rule = "http://docs.example/*"; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    let named_page = "Read http://docs.example/page"; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    for (rule, message, code) in [
        // A search lists the page; the turn reads it under that grant.
        ("http://google.fixture/*", "Search and read", "WEB_HOST_DENIED"), // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
        // The operator names the page; a subtree rule permits the whole site.
        (site_rule, named_page, "WEB_FETCH_COMPOSED"),
    ] {
        let model = common::start_mock_model().await;
        let s = listing_spawn(
            &model,
            address,
            common::ServerOptions::default().with("web.carry_forward_sources", "0"),
        )
        .await;
        assert_eq!(
            s.post_json("/api/web/allow", json!({"url":rule})).await.0,
            200,
            "{rule}"
        );
        let mut script = vec![];
        if code == "WEB_HOST_DENIED" {
            script.push(tool_call_reply("web_search", r#"{"query":"listed page"}"#, "search"));
        }
        script.push(tool_call_reply("web_fetch", LISTED_PAGE, "page_fetch"));
        script.push(tool_call_reply("web_fetch", linked_read, "linked_fetch"));
        script.push(common::ok_reply("Answered.", 20, 6));
        model.set_reply(Value::Array(script));
        let before = pages.load(Ordering::SeqCst);
        let (status, reply) = s.post_json("/api/chat", json!({ "message": message })).await;
        assert_eq!(status, 200, "{rule}: {reply}");
        let tools = reply["web_tools"].as_array().expect("web tools ran");
        let (page, link) = (&tools[tools.len() - 2], &tools[tools.len() - 1]);
        assert_eq!(page["ok"], true, "{rule}: the page is read: {reply}");
        assert!(
            page["result"].to_string().contains("docs.example/other"),
            "{rule}: the model saw the link: {reply}"
        );
        assert_eq!(link["code"], code, "{rule}: {reply}");
        assert_eq!(pages.load(Ordering::SeqCst), before + 1, "{rule}");
        assert_eq!(
            linked.load(Ordering::SeqCst),
            0,
            "{rule}: the linked page is never contacted"
        );
    }
    task.abort();
}

#[tokio::test]
async fn typed_fetch_retries_a_refused_focus_on_the_same_url_within_the_read_cap() {
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let options = common::ServerOptions::default()
        .with("web.typed_selection", "true")
        .with("web.run_limits.reads", "3")
        .with("web.chat_tool_calls", "4");
    let s = listing_spawn(&model, address, options).await;
    let original = serde_json::from_str::<Value>(LISTED_PAGE).unwrap()["url"]
        .as_str()
        .unwrap()
        .to_owned();
    let correction = original.replace("/page", "/other");
    let query = "correction to PNAS paper sugar starvation MYBS2 14-3-3 protein interactions plant growth stress tolerance rice grain weight; first online publication date, issue date, who reported the correction, affiliation changes, who discovered the omission";
    assert_eq!(query.chars().count(), 245);
    let bad = json!({"url":correction,"query":query}).to_string();
    let prompt = format!("Read {original} and {correction}");
    for allowed in [false, true] {
        let rule = if allowed { &correction } else { &original };
        assert_eq!(s.post_json("/api/web/allow", json!({"url":rule})).await.0, 200);
        let before = reads.load(Ordering::SeqCst);
        model.set_reply(json!([
            tool_batch(&[("web_fetch", &bad), ("web_fetch", LISTED_PAGE)]),
            tool_batch(&[("web_fetch", &bad), ("web_fetch", LISTED_PAGE)]),
            common::ok_reply("Answered.", 20, 6)
        ]));
        let (status, reply) = s.post_json("/api/chat", json!({"message":prompt})).await;
        assert_eq!(status, 200, "{reply}");
        let t = reply["web_tools"].as_array().expect("web calls");
        assert_eq!(t.len(), 4, "{reply}");
        assert_eq!(t[0]["code"], "WEB_TOOL_ARGUMENTS");
        assert_eq!(t[1]["ok"], true);
        assert_eq!(t[2]["target"], correction);
        assert_eq!(t[2]["args"]["shortened_retry"], true);
        let focus = t[2]["args"]["query"].as_str().unwrap();
        assert!(focus.chars().count() <= 200 && focus.ends_with("who discovered the omission"));
        if allowed {
            assert_eq!(t[2]["ok"], true);
        } else {
            assert_eq!(t[2]["code"], "WEB_HOST_DENIED");
        }
        assert_eq!(t[3]["code"], "WEB_RUN_BUDGET");
        assert_eq!(reads.load(Ordering::SeqCst) - before, 1 + usize::from(allowed));
    }
    task.abort();
}

/// #772 D4: `web.run_limits` counts each call before it runs, whatever it
/// returns. A refused read spends the one read, so the permitted read after it
/// in the batch is `WEB_RUN_BUDGET` and never contacted; a repeated search,
/// which the turn would answer from its own listing, still spends the one
/// search. A later chat turn is a run of its own and reads again.
#[tokio::test]
async fn run_limits_count_failed_and_repeated_calls_before_they_run() {
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let options = legacy_options()
        .with("web.run_limits.searches", "1")
        .with("web.run_limits.reads", "1");
    let s = listing_spawn(&model, address, options).await;
    let page_rule = "http://docs.example/*"; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    let search_rule = "http://google.fixture/*"; // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    for rule in [page_rule, search_rule] {
        assert_eq!(
            s.post_json("/api/web/allow", json!({"url":rule})).await.0,
            200,
            "{rule}"
        );
    }
    let denied = r#"{"url":"http://denied.example/page"}"#; // DevSkim: ignore DS137138 because denied.example is never permitted or contacted.
    let search = r#"{"query":"listed page"}"#;
    model.set_reply(json!([
        tool_batch(&[
            ("web_fetch", denied),
            ("web_fetch", LISTED_PAGE),
            ("web_search", search),
            ("web_search", search)
        ]),
        common::ok_reply("Answered.", 20, 6)
    ]));
    let (status, reply) = s.post_json("/api/chat", json!({"message":"Read and search"})).await;
    assert_eq!(status, 200, "{reply}");
    let tools = reply["web_tools"].as_array().expect("web tools ran");
    let codes: Vec<_> = tools.iter().map(|tool| tool["code"].as_str().unwrap_or("ok")).collect();
    assert_eq!(
        codes,
        ["WEB_HOST_DENIED", "WEB_RUN_BUDGET", "ok", "WEB_RUN_BUDGET"],
        "{reply}"
    );
    assert_eq!(reads.load(Ordering::SeqCst), 0, "the refused read was never contacted");
    let audit = s.audit_log();
    let refusals: Vec<Value> = audit
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["event"] == "web_run_budget")
        .collect();
    assert_eq!(refusals.len(), 2, "{refusals:?}");
    assert_eq!(
        (&refusals[0]["kind"], &refusals[0]["limit"], &refusals[0]["server_run"]),
        (&json!("reads"), &json!(1), &json!(false))
    );
    assert_eq!(refusals[1]["kind"], "searches");
    // A new chat turn spends its own limits.
    model.set_reply(json!([
        tool_call_reply("web_fetch", LISTED_PAGE, "again"),
        common::ok_reply("Read it.", 20, 6)
    ]));
    let (status, reply) = s.post_json("/api/chat", json!({"message":"Read it"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["web_tools"][0]["ok"], true, "{reply}");
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    task.abort();
}

/// #772 D4: a server-run `/loop` spends `web.run_limits` across its turns.
/// The first attempt spends the one search. A second call in that batch is
/// refused, then the loop runs one tools-off answer turn and stops.
#[tokio::test]
async fn a_server_loop_run_spends_its_run_limits_across_turns() {
    search_only_loop_final(false).await;
}

#[tokio::test]
async fn search_only_revision_reports_no_read_before_drawing_conclusions() {
    search_only_loop_final(true).await;
}

#[tokio::test]
async fn a_search_budget_retry_restores_the_read_before_a_truncated_answer() {
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let mut truncated = common::ok_reply("This answer was cut off.", 20, 12);
    truncated["choices"][0]["finish_reason"] = json!("length");
    let empty_digest = json!({"supported":[],"conflicts":[],"inferences":[],"missing":[]});
    model.set_reply(json!([
        tool_batch(&[("web_search", r#"{"query":"listed page"}"#)]),
        tool_batch(&[("web_fetch", r#"{"url":"http://docs.example/page","query":"evidence"}"#)]), // DevSkim: ignore DS137138 because this fixture host resolves only to loopback.
        common::ok_reply(&empty_digest.to_string(), 10, 3),
        truncated,
        common::ok_reply("Final response.", 12, 3),
    ]));
    let options = legacy_options()
        .with("web.run_limits.searches", "1")
        .with("web.typed_selection", "false");
    let s = listing_spawn(&model, address, options).await;
    let rule = "http://google.fixture/*"; // DevSkim: ignore DS137138 because the test grants only the loopback search fixture.
    assert_eq!(s.post_json("/api/web/allow", json!({"url":rule})).await.0, 200);
    let (_, session) = s.post_json("/api/sessions", json!({})).await;
    let sid = session["session_id"].as_str().unwrap();
    assert_eq!(
        s.post_json(
            &format!("/api/sessions/{sid}/goal"),
            json!({"goal":"Find and read the listed page."})
        )
        .await
        .0,
        200
    );
    let (status, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid,"max_turns":2,"cooldown_ms":0}),
        )
        .await;
    assert_eq!(status, 200);
    let id = started["run"]["run_id"].as_str().unwrap();
    let run = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let run = s.loop_run(id).await;
            if matches!(run["state"].as_str(), Some("done" | "failed" | "stopped")) {
                break run;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(run["reason"], "web budget spent (web.run_limits.searches)");
    assert_eq!(run["stats"]["turns_completed"], 1);
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    let requests = model.requests.lock().unwrap();
    let final_request = requests.last().unwrap();
    assert!(final_request.get("tools").is_none());
    let context = final_request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| serde_json::from_str::<Value>(m["content"].as_str()?).ok())
        .find(|m| m.get("passages").is_some())
        .expect("retry receives the admitted source");
    assert_eq!(context["passages"][0]["text"], "LISTED_PAGE_EVIDENCE");
    assert_eq!(context["passages"].as_array().unwrap().len(), 1);
    task.abort();
}

async fn search_only_loop_final(revision: bool) {
    let (address, _reads, task) = listing_fixture().await;
    let synthesized = Arc::new(AtomicBool::new(false));
    let saw = synthesized.clone();
    let model_router = common::ollama_router()
        .route(
            "/v1/models",
            get(|| async { Json(json!({"data":[{"id":"mock-model"}]})) }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let saw = saw.clone();
                async move {
                    let messages = body["messages"].as_array().unwrap();
                    let results: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
                    let second = messages.iter().any(|m| {
                        m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.starts_with("Loop turn 2"))
                    });
                    Json(if second {
                        let tools_off = body["tools"].as_array().is_none_or(Vec::is_empty);
                        saw.store(tools_off && results.is_empty(), Ordering::SeqCst);
                        common::ok_reply("Final answer from the evidence already gathered.", 10, 3)
                    } else if results.is_empty() {
                        let call = ("web_search", r#"{"query":"listed page"}"#);
                        if revision {
                            tool_batch(&[call])
                        } else {
                            tool_batch(&[call, call])
                        }
                    } else {
                        common::ok_reply("Noted.", 10, 3)
                    })
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let model_address = listener.local_addr().unwrap();
    let model_task = tokio::spawn(async move { axum::serve(listener, model_router).await.unwrap() });
    let model = common::MockModel {
        base: format!("http://{model_address}"), // DevSkim: ignore DS137138 because this test-only model binds only to loopback.
        reply: Arc::default(),
        requests: Arc::default(),
        delay_ms: Arc::default(),
    };
    let options = legacy_options()
        .with("web.run_limits.searches", "1")
        .with("web.typed_selection", if revision { "true" } else { "false" });
    let s = listing_spawn(&model, address, options).await;
    let search_rule = "http://google.fixture/*"; // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    assert_eq!(s.post_json("/api/web/allow", json!({"url":search_rule})).await.0, 200);
    let (_, session) = s.post_json("/api/sessions", json!({"title":"loop"})).await;
    let sid = session["session_id"].as_str().unwrap().to_string();
    let (status, goal) = s
        .post_json(
            &format!("/api/sessions/{sid}/goal"),
            json!({"goal":if revision {"Compare the original article and its correction. Who first discovered the error?"} else {"find the listed page"}}),
        )
        .await;
    assert_eq!(status, 200, "{goal}");
    let (status, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid, "max_turns":4, "cooldown_ms":0}),
        )
        .await;
    assert_eq!(status, 200, "{started}");
    let run_id = started["run"]["run_id"].as_str().unwrap().to_string();
    let mut run = Value::Null;
    for _ in 0..400 {
        run = s.loop_run(&run_id).await;
        if run["state"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(run["stats"]["turns_completed"], 2, "{run}");
    assert_eq!(run["state"], "done", "{run}");
    assert_eq!(run["reason"], "web budget spent (web.run_limits.searches)", "{run}");
    assert_eq!(run["stats"]["tool_failures"], 0, "{run}");
    assert!(synthesized.load(Ordering::SeqCst), "turn 2 received no tools");
    if revision {
        let (_, session) = s.get_json(&format!("/api/sessions/{sid}")).await;
        assert_eq!(
            session["messages"].as_array().unwrap().last().unwrap()["content"],
            "No source passages were read for this run. I cannot verify the requested facts from the records."
        );
        assert!(!s.audit_log().contains("web_revision_fact_plan"));
    }
    let audit = s.audit_log();
    let refusals: Vec<Value> = audit
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["event"] == "web_run_budget")
        .collect();
    if revision {
        assert!(refusals.is_empty());
    } else {
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        assert_eq!(
            (
                &refusals[0]["kind"],
                &refusals[0]["server_run"],
                &refusals[0]["loop_turn"]
            ),
            (&json!("searches"), &json!(true), &json!(true))
        );
    }
    assert_eq!(
        audit.matches(r#""event":"web_search_sent""#).count() + audit.matches(r#""event": "web_search_sent""#).count(),
        1,
        "one search left the harness"
    );
    task.abort();
    model_task.abort();
}

/// The tool calls of one model reply, `calls` as (name, arguments).
fn tool_batch(calls: &[(&str, &str)]) -> Value {
    let mut reply = tool_call_reply(calls[0].0, calls[0].1, "call_0");
    for (index, (name, args)) in calls.iter().enumerate().skip(1) {
        reply["choices"][0]["message"]["tool_calls"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":format!("call_{index}"),"type":"function","function":{"name":name,"arguments":args}}));
    }
    reply
}

fn assert_web_inventory_matches_request(request: &Value) {
    use std::collections::BTreeSet;
    let supplied: BTreeSet<_> = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    let system = request["messages"][0]["content"].as_str().unwrap();
    let names = system
        .lines()
        .find_map(|line| line.strip_prefix("you MAY call: "))
        .unwrap();
    let advertised: BTreeSet<_> = names
        .split_once(" when a request offers them")
        .unwrap()
        .0
        .split(", ")
        .collect();
    assert_eq!(supplied, advertised);
    for definition in request["tools"].as_array().unwrap() {
        let function = &definition["function"];
        let name = function["name"].as_str().unwrap();
        let description = function["description"].as_str().unwrap();
        let entry = format!("- {name}: {description}");
        assert!(system.lines().any(|line| line == entry));
    }
}

/// #772 typed selection (`web.typed_selection: true`): each listed row carries
/// a server-issued candidate id, and `web_select` `read` reads only the URL
/// that id names. An id no listing this turn gave (invented, or from an
/// earlier turn) is `WEB_CANDIDATE_UNKNOWN` and dispatches nothing; `skip`
/// reads nothing. Shipped (off), `web_select` is not offered.
#[tokio::test]
async fn typed_selection_reads_only_a_candidate_this_turn_listed() {
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let s = listing_spawn(&model, address, legacy_options().with("web.typed_selection", "true")).await;
    let search_rule = "http://google.fixture/*"; // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    assert_eq!(s.post_json("/api/web/allow", json!({"url":search_rule})).await.0, 200);
    let read = |id: &str| format!(r#"{{"decision":"read","candidate":"{id}"}}"#);
    let (c1, c9) = (read("c1"), read("c9"));
    let skip = r#"{"decision":"skip","candidate":"c1"}"#;
    model.set_reply(json!([
        tool_batch(&[
            ("web_search", r#"{"query":"listed page"}"#),
            ("web_search", r#"{"query":"premature reformulation"}"#),
        ]),
        tool_batch(&[("web_select", &c9), ("web_select", skip), ("web_select", &c1)]),
        common::ok_reply("Answered.", 20, 6)
    ]));
    let (status, reply) = s.post_json("/api/chat", json!({"message":"Search and read"})).await;
    assert_eq!(status, 200, "{reply}");
    let first = model.requests.lock().unwrap()[0].clone();
    let offered: Vec<_> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap().to_string())
        .collect();
    assert_web_inventory_matches_request(&first);
    assert!(offered.contains(&"web_select".to_string()), "{offered:?}");
    let tools = reply["web_tools"].as_array().expect("web tools ran");
    assert_eq!(tools[0]["result"]["results"][0]["candidate"], "c1", "{reply}");
    assert_eq!(tools[1]["code"], "WEB_SEARCH_REVIEW_LISTING", "{reply}");
    assert!(tools[0]["result"]["next_step"].as_str().unwrap().contains("ambiguous"));
    assert_eq!(tools[2]["code"], "WEB_CANDIDATE_UNKNOWN", "an invented id: {reply}");
    assert_eq!(tools[3]["result"]["decision"], "skip", "{reply}");
    assert_eq!(tools[4]["ok"], true, "{reply}");
    assert_eq!(
        tools[4]["tool"], "web_fetch",
        "a read runs as the listed URL's fetch: {reply}"
    );
    assert_eq!(tools[4]["target"], "http://docs.example/page", "{reply}"); // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    assert_eq!(reads.load(Ordering::SeqCst), 1, "only the resolved candidate was read");
    // Ids belong to the turn whose listing gave them.
    model.set_reply(json!([
        tool_call_reply("web_select", &c1, "stale"),
        common::ok_reply("Nothing new.", 20, 6)
    ]));
    let (status, reply) = s.post_json("/api/chat", json!({"message":"Read c1 again"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["web_tools"][0]["code"], "WEB_CANDIDATE_UNKNOWN", "{reply}");
    assert_eq!(reads.load(Ordering::SeqCst), 1, "a stale id read nothing");
    let audit = s.audit_log();
    assert_eq!(audit.matches(r#""event":"web_select""#).count(), 4, "{audit}");
    task.abort();
    // Shipped: no candidate ids and no web_select.
    let (address, _reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let s = listing_spawn(&model, address, legacy_options()).await;
    model.set_reply(common::ok_reply("Plain.", 20, 3));
    let (status, _) = s.post_json("/api/chat", json!({"message":"What is listed?"})).await;
    assert_eq!(status, 200);
    let request = model.last_request().unwrap();
    assert_web_inventory_matches_request(&request);
    let tools = request["tools"].to_string();
    assert!(tools.contains("web_search") && !tools.contains("web_select"), "{tools}");
    task.abort();
}

/// #1346: past `web.search.result_reads.max_urls`, the listing the model
/// receives says which rows need their own URL permission, so it does not
/// spend calls on reads the policy refuses and report them as blocked.
#[tokio::test]
async fn a_listing_past_the_grant_limit_names_the_rows_that_need_permission() {
    let rows = "<a href='/url?q=http%3A%2F%2Fdocs.example%2Fpage'><h3>Listed page</h3></a>\
                <a href='/url?q=http%3A%2F%2Fdocs.example%2Fother'><h3>Other page</h3></a>";
    let (address, reads, task) = listing_fixture_with_results(rows.into()).await;
    let model = common::start_mock_model().await;
    let options = legacy_options().with("web.search.result_reads.max_urls", "1");
    let s = listing_spawn(&model, address, options).await;
    let search_rule = "http://google.fixture/*"; // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    assert_eq!(s.post_json("/api/web/allow", json!({"url":search_rule})).await.0, 200);
    model.set_reply(json!([
        tool_call_reply("web_search", r#"{"query":"listed page"}"#, "limit_search"),
        common::ok_reply("Answered from the listing.", 20, 6)
    ]));
    let (status, reply) = s.post_json("/api/chat", json!({"message":"Search"})).await;
    assert_eq!(status, 200, "{reply}");
    let request = model.last_request().unwrap();
    let tool_message = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["tool_call_id"] == "limit_search")
        .expect("model received the listing");
    let listing: Value = serde_json::from_str(tool_message["content"].as_str().unwrap()).unwrap();
    assert!(
        listing["notice"].as_str().unwrap().contains("may read listed URLs"),
        "{listing}"
    );
    let delivered = listing["results"].as_array().unwrap();
    assert_eq!(delivered.len(), 2, "{listing}");
    assert!(delivered[0].get("needs_url_permission").is_none(), "{listing}");
    assert_eq!(delivered[1]["needs_url_permission"], true, "{listing}");
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    task.abort();
}

#[tokio::test]
async fn a_candidate_cut_from_the_delivered_listing_is_unknown() {
    // All ten URLs are valid. Long query strings keep the tight budget from delivering the last row.
    let rows = (1..=10)
        .map(|rank| {
            format!(
                "<a href='http://docs.example/other?row={rank}&amp;pad={}'><h3>Row {rank}</h3></a>", // DevSkim: ignore DS137138 because this synthetic host resolves only to the loopback fixture.
                "x".repeat(1900)
            )
        })
        .collect::<String>();
    let (address, reads, task) = listing_fixture_with_results(rows).await;
    for (budget, complete) in [("28000", true), ("6500", false)] {
        let model = common::start_mock_model().await;
        let options = legacy_options()
            .with("web.search.provider", "google-public")
            .with("web.typed_selection", "true")
            .with("models.local_llm.max_tokens", "512")
            .with("web.total_tokens", budget);
        let s = listing_spawn(&model, address, options).await;
        let search_rule = "http://google.fixture/*"; // DevSkim: ignore DS137138 because this search host resolves only to the loopback fixture.
        let (status, response) = s.post_json("/api/web/allow", json!({"url":search_rule})).await;
        assert_eq!(status, 200, "{response}");
        // Keep selection in the search batch so the tight budget can still withdraw tools on the next call.
        model.set_reply(json!([
            tool_batch(&[
                ("web_search", r#"{"query":"listing","count":10}"#),
                ("web_select", r#"{"decision":"read","candidate":"c10"}"#),
            ]),
            common::ok_reply("Done.", 20, 3)
        ]));
        let before = reads.load(Ordering::SeqCst);
        let (status, response) = s
            .post_json("/api/chat", json!({"message":"Search for the listing."}))
            .await;
        assert_eq!(status, 200, "{budget} {response}");
        let events = &response["web_tools"];
        let request = model.last_request().unwrap();
        let tool_message = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["tool_call_id"] == "call_0")
            .expect("model received the listing");
        let listing: Value = serde_json::from_str(tool_message["content"].as_str().unwrap()).unwrap();
        let delivered = listing["results"].as_array().unwrap();
        assert!(!delivered.is_empty());
        assert_eq!(delivered.iter().any(|row| row["candidate"] == "c10"), complete);
        if complete {
            assert_eq!(events[1]["ok"], true);
        } else {
            assert_eq!(events[1]["code"], "WEB_CANDIDATE_UNKNOWN");
        }
        assert_eq!(reads.load(Ordering::SeqCst) - before, usize::from(complete));
    }
    task.abort();
}

#[tokio::test]
async fn typed_selection_can_refine_after_reviewing_an_ambiguous_listing() {
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let s = listing_spawn(&model, address, legacy_options().with("web.typed_selection", "true")).await;
    let search_rule = "http://google.fixture/*"; // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    assert_eq!(s.post_json("/api/web/allow", json!({"url":search_rule})).await.0, 200);
    model.set_reply(json!([
        tool_call_reply("web_search", r#"{"query":"ambiguous candidate"}"#, "initial"),
        tool_call_reply(
            "web_search",
            r#"{"query":"candidate exact publication year"}"#,
            "refined"
        ),
        common::ok_reply("The listings did not identify a source.", 20, 6)
    ]));
    let (status, reply) = s
        .post_json("/api/chat", json!({"message":"Find the original publication."}))
        .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["web_tools"][0]["ok"], true, "{reply}");
    assert_eq!(reply["web_tools"][1]["ok"], true, "{reply}");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "an ambiguous listing must not cause an automatic read"
    );
    task.abort();
}

#[tokio::test]
async fn the_last_typed_listing_keeps_its_candidates_and_a_fourth_search_is_refused() {
    check_last_typed_listing(false).await;
}

#[tokio::test]
async fn the_last_typed_listing_still_permits_a_read_of_a_delivered_candidate() {
    check_last_typed_listing(true).await;
}

async fn check_last_typed_listing(read: bool) {
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let options = legacy_options()
        .with("web.typed_selection", "true")
        .with("web.run_limits.searches", "3")
        .with("web.run_limits.reads", "3")
        .with("web.chat_tool_calls", "6");
    let s = listing_spawn(&model, address, options).await;
    let rule = "http://google.fixture/*"; // DevSkim: ignore DS137138 because this fixture resolves only to loopback.
    assert_eq!(s.post_json("/api/web/allow", json!({"url":rule})).await.0, 200);
    let next_action = if read {
        tool_call_reply("web_select", r#"{"decision":"read","candidate":"c3"}"#, "read")
    } else {
        tool_call_reply("web_search", r#"{"query":"fourth listing"}"#, "fourth")
    };
    model.set_reply(json!([
        tool_call_reply("web_search", r#"{"query":"first listing"}"#, "first"),
        tool_call_reply("web_search", r#"{"query":"second listing"}"#, "second"),
        tool_call_reply("web_search", r#"{"query":"third listing"}"#, "third"),
        next_action,
        common::ok_reply("Finished.", 20, 6),
    ]));
    let (status, reply) = s
        .post_json("/api/chat", json!({"message":"Search for the relevant record."}))
        .await;
    assert_eq!(status, 200);
    let tools = reply["web_tools"].as_array().unwrap();
    assert_eq!(tools.len(), 4);
    for (index, tool) in tools.iter().take(3).enumerate() {
        assert_eq!(tool["ok"], true);
        let next = tool["result"]["next_step"].as_str().unwrap();
        assert_eq!(next.contains("make one focused search"), index < 2);
        assert_eq!(next.contains("No search attempts remain"), index == 2);
        assert!(next.contains("insufficient_signal"));
        assert!(tool["result"]["results"][0]["candidate"].is_string());
    }
    let model_requests = model.requests.lock().unwrap();
    let last_listing = &model_requests[3];
    assert_web_inventory_matches_request(last_listing);
    let functions = last_listing["tools"].as_array().unwrap();
    for name in ["web_search", "web_select"] {
        assert!(functions.iter().any(|tool| tool["function"]["name"] == name));
    }
    if read {
        assert_eq!(tools[2]["result"]["results"][0]["candidate"], "c3");
        assert_eq!(tools[3]["tool"], "web_fetch");
        assert_eq!(tools[3]["ok"], true);
        assert_eq!(tools[3]["target"], tools[2]["result"]["results"][0]["url"]);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    } else {
        assert_eq!(tools[3]["code"], "WEB_RUN_BUDGET");
        assert_eq!(reads.load(Ordering::SeqCst), 0);
    }
    task.abort();
}

/// #1231 decision 1: a `web_select` that has the tool's shape but words its
/// decision wrongly (a read naming no candidate) fails alone, and its valid
/// sibling still reads. One whose arguments are not the tool's shape refuses
/// the whole batch before any call runs.
#[tokio::test]
async fn a_wrongly_worded_selection_fails_alone_and_a_misshapen_one_refuses_the_batch() {
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let s = listing_spawn(&model, address, legacy_options().with("web.typed_selection", "true")).await;
    let search_rule = "http://google.fixture/*"; // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    assert_eq!(s.post_json("/api/web/allow", json!({"url":search_rule})).await.0, 200);
    let read_c1 = r#"{"decision":"read","candidate":"c1"}"#;
    model.set_reply(json!([
        tool_call_reply("web_search", r#"{"query":"listed page"}"#, "search"),
        tool_batch(&[("web_select", r#"{"decision":"read"}"#), ("web_select", read_c1)]),
        common::ok_reply("Answered from the one read.", 20, 6)
    ]));
    let (status, reply) = s.post_json("/api/chat", json!({"message":"Search and read"})).await;
    assert_eq!(status, 200, "a wrongly worded selection beside a valid one");
    assert_eq!(reply["reply"], "Answered from the one read.");
    let tools = reply["web_tools"].as_array().expect("web tools ran");
    assert_eq!(tools[1]["tool"], "web_select");
    assert_eq!(tools[1]["code"], "WEB_TOOL_ARGUMENTS");
    assert_eq!(tools[2]["tool"], "web_fetch");
    assert_eq!(tools[2]["ok"], true);
    assert_eq!(reads.load(Ordering::SeqCst), 1, "the valid sibling read its candidate");
    // An unknown field is not the tool's shape: nothing in the batch runs.
    let misshapen = r#"{"decision":"read","candidate":"c1","url":"http://docs.example/page"}"#; // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
    model.set_reply(json!([
        tool_call_reply("web_search", r#"{"query":"listed page"}"#, "search"),
        tool_batch(&[("web_select", read_c1), ("web_select", misshapen)]),
        common::ok_reply("Unused.", 1, 1)
    ]));
    let (status, reply) = s
        .post_json("/api/chat", json!({"message":"Search and read again"}))
        .await;
    assert_eq!(status, 502, "a misshapen selection in the batch");
    assert_eq!(common::code(&reply), "WEB_TOOL_ARGUMENTS");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        1,
        "no valid prefix runs before a misshapen call"
    );
    assert!(!s.state.generation_gate.is_held());
    task.abort();
}

/// #772: `insufficient_signal` is a legitimate stop. Nothing is read, the next
/// model call offers no tools, and the turn's answer is saved.
#[tokio::test]
async fn insufficient_signal_ends_web_use_for_the_turn() {
    let (address, reads, task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let s = listing_spawn(&model, address, legacy_options().with("web.typed_selection", "true")).await;
    let search_rule = "http://google.fixture/*"; // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
    assert_eq!(s.post_json("/api/web/allow", json!({"url":search_rule})).await.0, 200);
    model.set_reply(json!([
        tool_call_reply("web_search", r#"{"query":"listed page"}"#, "search"),
        tool_call_reply("web_select", r#"{"decision":"insufficient_signal"}"#, "stop"),
        common::ok_reply("The listing cannot answer this; nothing was read.", 20, 9)
    ]));
    let (status, reply) = s.post_json("/api/chat", json!({"message":"Search it"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(
        reply["web_tools"][1]["result"]["decision"], "insufficient_signal",
        "{reply}"
    );
    assert!(
        model.last_request().unwrap().get("tools").is_none(),
        "the answer call offers no tools"
    );
    assert_eq!(reply["reply"], "The listing cannot answer this; nothing was read.");
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    task.abort();
}

/// #772 (from #941): under `web.tool_offer: when_asked` a typed turn with no
/// goal that names no URL, asks no question and asks for no outside source
/// is sent without tools, the shape that made one MLX tag repeat itself. A
/// question, a goal session or a loop turn is still offered them. Shipped
/// (`always`), every turn is.
#[tokio::test]
async fn when_asked_offers_web_tools_only_to_turns_that_could_use_them() {
    let (address, _reads, task) = listing_fixture().await;
    for (offer, message, goal, loop_turn, expected) in [
        (
            "when_asked",
            "Reply with exactly this single word: Juniper.",
            false,
            false,
            false,
        ),
        ("when_asked", "What does the listed page say?", false, false, true),
        (
            "when_asked",
            "Reply with exactly this single word: Juniper.",
            true,
            false,
            true,
        ),
        (
            "when_asked",
            "Reply with exactly this single word: Juniper.",
            true,
            true,
            true,
        ),
        (
            "always",
            "Reply with exactly this single word: Juniper.",
            false,
            false,
            true,
        ),
    ] {
        let model = common::start_mock_model().await;
        let s = listing_spawn(&model, address, legacy_options().with("web.tool_offer", offer)).await;
        let (_, session) = s.post_json("/api/sessions", json!({})).await;
        let sid = session["session_id"].as_str().unwrap().to_string();
        if goal {
            let (status, body) = s
                .post_json(
                    &format!("/api/sessions/{sid}/goal"),
                    json!({"goal":"answer in one word"}),
                )
                .await;
            assert_eq!(status, 200, "{body}");
        }
        model.set_reply(common::ok_reply("Juniper", 20, 2));
        let (status, reply) = s
            .post_json(
                "/api/chat",
                json!({"message":message,"session_id":sid,"loop":loop_turn}),
            )
            .await;
        assert_eq!(status, 200, "{offer} {message} goal={goal} loop={loop_turn}: {reply}");
        let offered = model.last_request().unwrap().get("tools").is_some();
        assert_eq!(offered, expected, "{offer} {message} goal={goal} loop={loop_turn}");
    }
    task.abort();
}

/// A server-run `/loop` carries its search-result grants from one turn to the
/// next: turn 1 searches, turn 2 reads the page that search listed.
#[tokio::test]
async fn a_loop_run_keeps_its_search_result_grants_between_turns() {
    check_loop_listing(false, false, false).await;
}

#[tokio::test]
async fn a_loop_run_reuses_only_authorized_typed_candidates_between_turns() {
    check_loop_listing(true, false, false).await;
    check_loop_listing(true, true, false).await;
}

/// #1346: with no grant (result reads off, or the run's grant limit spent), a
/// URL an earlier turn's search listed is still listed, not composed: a subtree
/// rule lets turn 2 read it without a confirmation a loop cannot give.
#[tokio::test]
async fn a_loop_turn_reads_a_url_an_earlier_turn_listed_without_a_grant() {
    check_loop_listing(false, false, true).await;
}

/// `provenance`: `web.fetch_provenance` on (shipped), no result-read grants,
/// and a subtree rule for the listed site, so only listing provenance lets
/// turn 2 read the page without a confirmation.
async fn check_loop_listing(typed: bool, revoke: bool, provenance: bool) {
    let issued = Arc::new(std::sync::Mutex::new(String::new()));
    let listed = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let sync = (listed.clone(), resume.clone());
    let (address, reads, task) = listing_fixture().await;
    let handed = Arc::new(AtomicBool::new(false));
    let saw = handed.clone();
    let model_router = common::ollama_router()
        .route(
            "/v1/models",
            get(|| async { Json(json!({"data":[{"id":"mock-model"}]})) }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let saw = saw.clone();
                let issued = issued.clone();
                let (listed, resume) = sync.clone();
                async move {
                    // The evidence digest after a read asks for JSON; give it none.
                    if body.get("response_format").is_some() {
                        return Json(common::ok_reply("{}", 5, 1));
                    }
                    let messages = body["messages"].as_array().unwrap();
                    let results: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
                    if results.iter().any(|m| {
                        m["content"]
                            .as_str()
                            .is_some_and(|c| c.contains("LISTED_PAGE_EVIDENCE"))
                    }) {
                        saw.store(true, Ordering::SeqCst);
                    }
                    let second = messages.iter().any(|m| {
                        m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.starts_with("Loop turn 2"))
                    });
                    if typed && !second {
                        if let Some(result) = results.first() {
                            let listing: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
                            *issued.lock().unwrap() = listing["results"][0]["candidate"].as_str().unwrap().to_owned();
                            if revoke {
                                listed.notify_one();
                                resume.notified().await;
                            }
                        }
                    }
                    Json(match (second, results.is_empty()) {
                        (true, true) if typed => {
                            let id = issued.lock().unwrap().clone();
                            let shown = messages
                                .iter()
                                .filter_map(|m| serde_json::from_str::<Value>(m["content"].as_str()?).ok())
                                .any(|context| {
                                    context["listed_candidates"]
                                        .as_array()
                                        .is_some_and(|rows| rows.iter().any(|row| row["candidate"] == id))
                                });
                            assert_eq!(shown, !revoke, "only currently permitted candidates are re-offered");
                            tool_call_reply(
                                "web_select",
                                &json!({"candidate":id,"decision":"read"}).to_string(),
                                "loop_select",
                            )
                        }
                        (false, true) => tool_call_reply("web_search", r#"{"query":"listed page"}"#, "loop_search"),
                        (true, true) => tool_call_reply("web_fetch", LISTED_PAGE, "loop_fetch"),
                        (false, false) => common::ok_reply("Listing noted.", 10, 3),
                        (true, false) => common::ok_reply("Read the listed page.", 10, 3),
                    })
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(); // DevSkim: ignore DS162092 because the test fixture binds only an ephemeral loopback port.
    let model_address = listener.local_addr().unwrap();
    let model_task = tokio::spawn(async move { axum::serve(listener, model_router).await.unwrap() });
    let model = common::MockModel {
        base: format!("http://{model_address}"), // DevSkim: ignore DS137138 because this test-only model binds only to loopback.
        reply: Arc::default(),
        requests: Arc::default(),
        delay_ms: Arc::default(),
    };
    let options = if provenance {
        common::ServerOptions::default()
            .with("web.carry_forward_sources", "0")
            .with("web.search.result_reads.enabled", "false")
    } else {
        legacy_options()
    };
    let s = listing_spawn(
        &model,
        address,
        options.with("web.typed_selection", if typed { "true" } else { "false" }),
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://google.fixture/*"})) // DevSkim: ignore DS137138 because this synthetic URL resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    if provenance {
        assert_eq!(
            s.post_json("/api/web/allow", json!({"url":"http://docs.example/*"})) // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
                .await
                .0,
            200
        );
    }
    let (_, session) = s.post_json("/api/sessions", json!({"title":"loop"})).await;
    let sid = session["session_id"].as_str().unwrap().to_string();
    let (status, goal) = s
        .post_json(
            &format!("/api/sessions/{sid}/goal"),
            json!({"goal":"read the listed page"}),
        )
        .await;
    assert_eq!(status, 200, "{goal}");
    let (status, started) = s
        .post_json(
            "/api/loop/start",
            json!({"session_id":sid, "max_turns":2, "cooldown_ms":0}),
        )
        .await;
    assert_eq!(status, 200, "{started}");
    let run_id = started["run"]["run_id"].as_str().unwrap().to_string();
    if revoke {
        tokio::time::timeout(Duration::from_secs(10), listed.notified())
            .await
            .unwrap();
        let (status, reply) = s
            .post_json("/api/web/block", json!({"urls":["https://docs.example/*"]}))
            .await;
        assert_eq!(status, 200, "{reply}");
        resume.notify_one();
    }
    let mut run = Value::Null;
    for _ in 0..400 {
        run = s.loop_run(&run_id).await;
        if run["stats"]["turns_completed"] == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(run["stats"]["turns_completed"], 2, "{run}");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        usize::from(!revoke),
        "turn 2 reads the page exactly when its URL remains permitted"
    );
    assert_eq!(handed.load(Ordering::SeqCst), !revoke);
    if provenance {
        let audit = std::fs::read_to_string(s.home.join("logs/audit.jsonl")).unwrap();
        assert!(!audit.contains(r#""event":"web_fetch_provenance""#), "{audit}");
    }
    task.abort();
    model_task.abort();
}

/// A repeated `refresh: true` for a page this turn already read fresh never
/// reaches the origin again: with a one-page cache, reading A, B, then A again
/// finds A evicted, and the third call fails `WEB_REFRESH_REUSED` instead of
/// downloading A a second time.
#[tokio::test]
async fn a_suppressed_refresh_is_cache_only_after_eviction() {
    let reads = Arc::new(AtomicUsize::new(0));
    let r = reads.clone();
    let fixture = common::ollama_router()
        .route(
            "/docs/{page}",
            get(move |axum::extract::Path(page): axum::extract::Path<String>| {
                if page == "a" {
                    r.fetch_add(1, Ordering::SeqCst);
                }
                async move { ([("content-type", "text/plain")], format!("PAGE_{page} evidence")) }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let tools: Vec<Value> = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|m| m["role"] == "tool")
                    .map(|m| serde_json::from_str(m["content"].as_str().unwrap()).unwrap())
                    .collect();
                let fetch = |page: &str, refresh: bool| {
                    let mut args = json!({"url":format!("http://docs.example/docs/{page}")}); // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
                    if refresh {
                        args["refresh"] = json!(true);
                    }
                    Json(tool_call_reply(
                        "web_fetch",
                        &args.to_string(),
                        &format!("read_{}", tools.len()),
                    ))
                };
                match tools.len() {
                    0 => fetch("a", true),
                    1 => fetch("b", false),
                    2 => fetch("a", true),
                    _ => {
                        assert_eq!(tools[2]["error"], "WEB_REFRESH_REUSED", "{}", tools[2]);
                        Json(common::ok_reply("Answered from the passages already read.", 20, 5))
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this is the loopback-only mock model.
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options().with("web.cache_pages", "1")
        },
    )
    .await;
    assert_eq!(
        s.post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"})) // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
            .await
            .0,
        200
    );
    let (status, reply) = s.post_json("/api/chat", json!({"message":"compare a and b"})).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["reply"], "Answered from the passages already read.", "{reply}");
    assert_eq!(
        reads.load(Ordering::SeqCst),
        1,
        "page a is read from the origin once per turn"
    );
    task.abort();
}

/// Issue #941: a short local turn that offered tools streamed repeated text to
/// the output limit and left nothing that said why. Each local model call now
/// records whether tools were offered and how it ended, without reply text.
#[tokio::test]
async fn each_local_model_call_records_tool_offer_and_finish_reason_without_text() {
    let (address, _reads, _task) = listing_fixture().await;
    let model = common::start_mock_model().await;
    let s = listing_server(&model, address, None).await;
    let audit = || std::fs::read_to_string(s.home.join("logs/audit.jsonl")).unwrap();
    let calls = |audit: &str| -> Vec<Value> {
        audit
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["event"] == "chat_model_call")
            .collect()
    };

    model.set_reply(json!({
        "model": "mock-model",
        "choices": [{"finish_reason": "length",
            "message": {"role": "assistant", "content": "Juniper. Juniper. Juniper. Juniper."}}],
        "usage": {"prompt_tokens": 40, "completion_tokens": 96},
    }));
    let (status, body) = s
        .post_json(
            "/api/chat",
            json!({"message": "Reply with exactly this single word: Juniper."}),
        )
        .await;
    assert_ne!(status, 200, "a truncated reply is never accepted: {body}");
    assert!(body["detail"]["details"].get("web_reads").is_none());
    assert!(!body.to_string().contains("Juniper. Juniper."));
    let offered = model.last_request().unwrap()["tools"].as_array().map_or(0, Vec::len);
    assert!(offered > 0, "the fixture must offer web tools");
    let (_, sessions) = s.get_json("/api/sessions").await;
    assert!(!sessions.to_string().contains("Juniper. Juniper."), "{sessions}");
    let text = audit();
    assert!(
        !text.contains("Juniper"),
        "audit lines never carry reply or prompt text"
    );
    let web = calls(&text);
    assert_eq!(web.len(), 1, "{web:?}");
    assert_eq!(
        (&web[0]["path"], &web[0]["round"], &web[0]["tools_offered"]),
        (&json!("web"), &json!(0), &json!(offered))
    );
    assert_eq!(
        (
            &web[0]["finish_reason"],
            &web[0]["tool_calls"],
            &web[0]["completion_tokens"]
        ),
        (&json!("length"), &json!(0), &json!(96))
    );
    // The call itself completed; its `length` finish is what the turn refuses.
    assert_eq!(web[0]["error"], Value::Null, "{web:?}");
    // The requested tag, which is what a repeat on a specific model needs.
    assert_eq!(web[0]["model"], s.state.chat.model.as_str());

    // Web off: a plain call offers nothing and records its normal stop.
    s.state.settings.lock().unwrap().web_enabled = false;
    model.set_reply(common::ok_reply("Juniper", 30, 2));
    let (status, body) = s
        .post_json(
            "/api/chat",
            json!({"message": "Reply with exactly this single word: Juniper."}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(model.last_request().unwrap().get("tools").is_none());
    let text = audit();
    let all = calls(&text);
    assert_eq!(all.len(), 2, "{all:?}");
    assert_eq!(
        (&all[1]["path"], &all[1]["tools_offered"], &all[1]["finish_reason"]),
        (&json!("plain"), &json!(0), &json!("stop"))
    );
    assert_eq!(
        (&all[1]["completion_tokens"], &all[1]["error"]),
        (&json!(2), &Value::Null)
    );
}

/// Serves two pages and a model that plays `script` while it is offered tools,
/// then repeats its last two entries until they are withdrawn. `refresh` is
/// sent as given, or omitted. Returns the finished reply (or loop run) and the
/// tool calls that ran.
async fn replaying_model(
    script: &'static [(&'static str, &'static str)],
    refresh: Option<bool>,
    loop_turn: bool,
) -> (Value, usize, String) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let fixture = common::ollama_router()
        .route(
            "/docs/{page}",
            get(|axum::extract::Path(page): axum::extract::Path<String>| async move {
                ([("content-type", "text/plain")], format!("PAGE_{page} evidence"))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let counted = counted.clone();
                async move {
                    if body["response_format"]["type"] == "json_object" {
                        return Json(common::ok_reply("no digest", 20, 5));
                    }
                    if body.get("tools").is_none() {
                        return Json(common::ok_reply("Answered from both pages.", 20, 5));
                    }
                    let index = counted.fetch_add(1, Ordering::SeqCst);
                    let step = if index < script.len() {
                        index
                    } else {
                        script.len() - 2 + (index - script.len()) % 2
                    };
                    let (page, focus) = script[step];
                    let mut args = json!({"url":format!("http://docs.example/docs/{page}"),"query":focus}); // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
                    if let Some(refresh) = refresh {
                        args["refresh"] = json!(refresh);
                    }
                    Json(tool_call_reply(
                        "web_fetch",
                        &args.to_string(),
                        &format!("read_{index}"),
                    ))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
    let s = common::spawn_server(
        &format!("http://{address}/v1"), // DevSkim: ignore DS137138 because this is the loopback-only mock model.
        common::ServerOptions {
            web_resolve: Some(("docs.example".into(), address)),
            ..legacy_options()
        },
    )
    .await;
    let allowed = s
        .post_json("/api/web/allow", json!({"url":"http://docs.example/docs/*"})) // DevSkim: ignore DS137138 because docs.example resolves only to the loopback fixture.
        .await;
    assert_eq!(allowed.0, 200);
    let result = if loop_turn {
        let (_, session) = s.post_json("/api/sessions", json!({})).await;
        let sid = session["session_id"].as_str().unwrap();
        let goal = json!({"goal":"Compare both pages.","web_mode":"fetch"});
        assert_eq!(s.post_json(&format!("/api/sessions/{sid}/goal"), goal).await.0, 200);
        let (status, started) = s
            .post_json(
                "/api/loop/start",
                json!({"session_id":sid,"max_turns":1,"cooldown_ms":0}),
            )
            .await;
        assert_eq!(status, 200, "{started}");
        let run_id = started["run"]["run_id"].as_str().unwrap().to_owned();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let run = s.loop_run(&run_id).await;
                if matches!(run["state"].as_str(), Some("done" | "failed" | "stopped")) {
                    break run.clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap()
    } else {
        let (status, reply) = s.post_json("/api/chat", json!({"message":"compare a and b"})).await;
        assert_eq!(status, 200, "{reply}");
        reply
    };
    let audit = std::fs::read_to_string(s.home.join("logs/audit.jsonl")).unwrap();
    task.abort();
    (result, calls.load(Ordering::SeqCst), audit)
}

/// #1427: a model that keeps asking for pages it already holds, without
/// `GOAL_DONE`, spent every call `web.chat_tool_calls` allows (30 as shipped).
#[tokio::test]
async fn a_replayed_read_plan_ends_web_use_after_one_verification_pass() {
    // Omitted, a chat reads the origin each time and a loop reads its cache.
    for (loop_turn, refresh) in [(false, None), (false, Some(false)), (true, None), (true, Some(false))] {
        let (result, calls, audit) = replaying_model(&[("a", "evidence"), ("b", "evidence")], refresh, loop_turn).await;
        assert_eq!(calls, 5, "a, b, one full verification pass, then the pass that ends it");
        assert!(audit.contains(r#""event":"web_replay_stop""#));
        if loop_turn {
            assert_eq!(result["state"], "done", "{result}");
            assert_eq!(result["stats"]["turns_completed"], 1, "{result}");
        } else {
            assert_eq!(result["reply"], "Answered from both pages.", "{result}");
            let events = result["web_tools"].as_array().unwrap();
            assert!(events.iter().any(|e| e["code"] == "WEB_TOOLS_WITHHELD"), "{result}");
        }
    }
}

/// A new focus on a page already read still runs, however often the page was
/// asked for before: it can select passages no earlier focus reached.
#[tokio::test]
async fn a_new_focus_restarts_a_replayed_read_plan() {
    let script = &[
        ("a", "evidence"),
        ("b", "evidence"),
        ("a", "evidence"),
        ("b", "evidence"),
        ("a", "second focus"),
        ("b", "second focus"),
    ];
    let (result, calls, _) = replaying_model(script, None, false).await;
    assert_eq!(result["reply"], "Answered from both pages.", "{result}");
    assert_eq!(calls, 9, "each focus gets its own first read and verification pass");
}
