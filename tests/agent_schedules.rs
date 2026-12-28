//! Scheduled agentic runs: persist, fail-closed unreviewed, at-most-once.

mod common;

use common::*;
use serde_json::json;

async fn staged_request(s: &TestServer) -> serde_json::Value {
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let id = created["session_id"].as_str().unwrap().to_string();
    s.post_json(
        &format!("/api/sessions/{id}/goal"),
        json!({"goal":"Review the arithmetic implementation"}),
    )
    .await;
    let (status, stage) = s
        .post_json(
            &format!("/api/sessions/{id}/goal-stage"),
            json!({"branch":"codex/goal-fixture"}),
        )
        .await;
    assert_eq!(status, 200, "{stage}");
    let mut req = stage["request"].clone();
    req["reason"] = json!("Scheduled fixture");
    req["confirm"] = json!(true);
    req
}

async fn preview_body(s: &TestServer, req: serde_json::Value) -> serde_json::Value {
    let mut body = json!({"interval_secs":60,"request":req});
    let (status, preview) = s.post_json("/api/agent/schedules/preview", body.clone()).await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["occurrences"].as_array().unwrap().len(), 5);
    body["preview_id"] = preview["preview_id"].clone();
    body
}

#[tokio::test]
async fn unreviewed_and_unbound_schedules_fail_closed() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, body) = s
        .post_json(
            "/api/agent/schedules",
            json!({
                "interval_secs": 60,
                "request": {
                    "instruction": "no goal",
                    "branch": "codex/goal-fixture",
                    "commit_message": "no goal",
                    "reason": "x",
                    "confirm": true
                }
            }),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    let mut req = staged_request(&s).await;
    req["confirm"] = json!(false);
    let (status, body) = s
        .post_json("/api/agent/schedules", json!({"interval_secs": 60, "request": req}))
        .await;
    assert_eq!(status, 400, "{body}");
}

#[tokio::test]
async fn one_minute_schedule_fires_once_across_restart_and_audits() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let req = staged_request(&s).await;
    let (status, created) = s.post_json("/api/agent/schedules", preview_body(&s, req).await).await;
    assert_eq!(status, 201, "{created}");
    let schedule_id = created["schedule_id"].as_str().unwrap().to_string();
    let t0 = created["created_at"].as_f64().unwrap();
    cgagentharness::server::routes::agent::tick_schedules(&s.state, t0 + 30.0).await;
    assert!(s.state.jobs.list("local").is_empty(), "mid-window must not fire");
    let recovered = cgagentharness::server::agent_schedules::ScheduleStore::open(
        &s.home.join("data/agentic/console-schedules.json"),
    )
    .unwrap();
    assert!(recovered.due(t0 + 30.0).is_empty());
    cgagentharness::server::routes::agent::tick_schedules(&s.state, t0 + 60.0).await;
    assert_eq!(s.state.jobs.list("local").len(), 1, "first due occurrence fires");
    cgagentharness::server::routes::agent::tick_schedules(&s.state, t0 + 60.0).await;
    assert_eq!(
        s.state.jobs.list("local").len(),
        1,
        "same occurrence must not double-fire"
    );
    let job_id = s.state.jobs.list("local")[0]["job_id"].as_str().unwrap().to_string();
    let job = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let (_, j) = s.get_json(&format!("/api/agent/jobs/{job_id}")).await;
            if j["status"] != "running" {
                break j;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(job["status"], "failed");
    s.state.jobs.finish(&job_id, Ok(json!({"ok": true})));
    assert_eq!(
        s.get_json(&format!("/api/agent/jobs/{job_id}")).await.1["status"],
        "failed",
        "JobStore::finish stays a no-op after the job is no longer running"
    );
    let (status, cancelled) = s
        .post_json(&format!("/api/agent/schedules/{schedule_id}/cancel"), json!({}))
        .await;
    assert_eq!(status, 200, "{cancelled}");
    cgagentharness::server::routes::agent::tick_schedules(&s.state, t0 + 120.0).await;
    assert_eq!(s.state.jobs.list("local").len(), 1, "cancelled schedule must not fire");
    let audit = s.audit_log();
    assert!(audit.contains("agent_schedule_created"), "{audit}");
    assert!(audit.contains("agent_schedule_start"), "{audit}");
    assert!(
        audit.contains("agent_schedule_failed") || audit.contains("agent_schedule_completed"),
        "{audit}"
    );
    assert!(audit.contains("agent_schedule_cancelled"), "{audit}");
}

#[tokio::test]
async fn schedule_create_list_cancel_round_trip() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let req = staged_request(&s).await;
    let (status, created) = s.post_json("/api/agent/schedules", preview_body(&s, req).await).await;
    assert_eq!(status, 201, "{created}");
    let id = created["schedule_id"].as_str().unwrap();
    let (status, listed) = s.get_json("/api/agent/schedules").await;
    assert_eq!(status, 200);
    assert_eq!(listed["schedules"].as_array().unwrap().len(), 1);
    let (status, one) = s.get_json(&format!("/api/agent/schedules/{id}")).await;
    assert_eq!(status, 200);
    assert_eq!(one["status"], "active");
    let (status, _) = s
        .post_json(&format!("/api/agent/schedules/{id}/cancel"), json!({}))
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        s.get_json(&format!("/api/agent/schedules/{id}")).await.1["status"],
        "cancelled"
    );
    // A second cancel changes nothing, so it is not audited as a cancellation.
    let (status, again) = s
        .post_json(&format!("/api/agent/schedules/{id}/cancel"), json!({}))
        .await;
    assert_eq!((status, again["status"].as_str()), (200, Some("cancelled")));
    s.state.audit.flush_async().await;
    assert_eq!(
        s.audit_log().matches("agent_schedule_cancelled").count(),
        1,
        "one cancellation, one audit line"
    );
}

/// A browser that disconnects drops the handler, but the schedule it asked for
/// is still stored, or cancelled, and must be on record.
#[test]
fn a_schedule_changed_after_its_client_left_is_audited() {
    use axum::extract::{Path, State};
    use cgagentharness::server::routes::agent::{schedule_cancel, schedule_create};

    with_one_blocking_thread(async {
        let model = start_mock_model().await;
        let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
        let req = staged_request(&s).await;
        let body = preview_body(&s, req).await;
        // The check that the request can be scheduled runs before the store does.
        hang_up_after(1, schedule_create(State(s.state.clone()), None, valid_json(body))).await;
        let stored = s.state.schedules.list("local");
        assert_eq!(stored.len(), 1, "the schedule was stored");
        let id = stored[0].schedule_id.clone();
        hang_up(schedule_cancel(State(s.state.clone()), None, Path(id.clone()))).await;
        assert_eq!(
            s.get_json(&format!("/api/agent/schedules/{id}")).await.1["status"],
            "cancelled"
        );
        let audit = s.audit_log();
        for event in ["agent_schedule_created", "agent_schedule_cancelled"] {
            assert_eq!(audit.matches(event).count(), 1, "{event}");
        }
    });
}

#[tokio::test]
async fn cron_activation_requires_exact_fresh_single_use_preview_and_retains_fire_gates() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let req = staged_request(&s).await;
    let mut body = json!({"schema_version":1,"schedule":{"kind":"cron","expression":"*/5 * * * *","timezone":"UTC"},"request":req});
    assert_eq!(
        s.refused("/api/agent/schedules", body.clone()).await,
        (400, "SCHEDULE_PREVIEW_REQUIRED".into())
    );
    let (status, preview) = s.post_json("/api/agent/schedules/preview", body.clone()).await;
    assert_eq!(status, 200, "{preview}");
    assert!(s.state.schedules.list("local").is_empty());
    body["preview_id"] = preview["preview_id"].clone();
    let mut changed = body.clone();
    changed["schedule"]["timezone"] = json!("America/New_York");
    assert_eq!(
        s.refused("/api/agent/schedules", changed).await,
        (400, "SCHEDULE_PREVIEW_REQUIRED".into())
    );
    let (status, created) = s.post_json("/api/agent/schedules", body.clone()).await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["next_fire_at"], preview["occurrences"][0]["at"]);
    assert_eq!(created["next_occurrence_id"], preview["occurrences"][0]["identity"]);
    assert_eq!(
        s.refused("/api/agent/schedules", body).await,
        (400, "SCHEDULE_PREVIEW_REQUIRED".into())
    );
    let next = created["next_fire_at"].as_f64().unwrap();
    // Existing process-wide gate prohibits overlap; occurrence is consumed.
    let held = s.state.agent_run_gate.claim("overlap-fixture").unwrap();
    cgagentharness::server::routes::agent::tick_schedules(&s.state, next).await;
    assert!(s.state.jobs.list("local").is_empty());
    drop(held);
    cgagentharness::server::routes::agent::tick_schedules(&s.state, next).await;
    assert!(
        s.state.jobs.list("local").is_empty(),
        "busy occurrences are skipped, never retried"
    );
    let id = created["schedule_id"].as_str().unwrap();
    let row = s.state.schedules.get("local", id).unwrap();
    assert!(row.next_fire_at > next);
    assert_ne!(row.last_dispatch.as_deref(), Some("attempted"));
}

#[tokio::test]
async fn preview_and_create_refuse_the_shapes_the_run_and_job_routes_refuse() {
    let model = start_mock_model().await;
    let opts = ServerOptions::default().with("agentic.gh_timeout_sec", "50");
    let s = spawn_server(&model.base_url(), opts).await;
    let staged = staged_request(&s).await;
    let routes = ["/api/agent/schedules/preview", "/api/agent/schedules"];
    // The schema refuses a caller-supplied argv nested in the request or beside it.
    let mut nested_argv = staged.clone();
    nested_argv["argv"] = json!(["rm", "-rf", "/"]);
    let mut nested_command = staged.clone();
    nested_command["command"] = json!("rm -rf /");
    for (label, body) in [
        ("nested argv", json!({"interval_secs": 60, "request": nested_argv})),
        (
            "nested command",
            json!({"interval_secs": 60, "request": nested_command}),
        ),
        (
            "top-level argv",
            json!({"interval_secs": 60, "argv": ["rm", "-rf", "/"], "request": staged.clone()}),
        ),
    ] {
        for route in routes {
            let (status, resp) = s.post_json(route, body.clone()).await;
            assert_eq!(status, 422, "{label} {route}: {resp}");
            assert_eq!(code(&resp), "VALIDATION_ERROR", "{label} {route}");
            assert!(!resp.to_string().contains("rm"), "{label} {route}: {resp}");
        }
    }
    // An unknown profile and an over-budget shape are refused before anything is
    // stored, with the same status and code POST /api/agent/run returns.
    let mut unknown = staged.clone();
    unknown["checks"] = json!(["nope"]);
    let mut over_budget = staged.clone();
    over_budget["max_iterations"] = json!(10);
    over_budget["checks"] = json!(["cargo-test", "cargo-clippy", "cargo-fmt", "pytest", "ruff"]);
    let mut setup_over_budget = staged.clone();
    setup_over_budget["pr"] = json!(7);
    setup_over_budget["max_iterations"] = json!(3);
    setup_over_budget["checks"] = json!(["cargo-test"]);
    for (req, expected_status, expected_code) in [
        (unknown, 400, "UNKNOWN_CHECK_PROFILE"),
        (over_budget, 422, "AGENTIC_BUDGET_EXCEEDED"),
        (setup_over_budget, 422, "AGENTIC_BUDGET_EXCEEDED"),
    ] {
        for route in routes {
            let (status, resp) = s
                .post_json(route, json!({"interval_secs": 60, "request": req.clone()}))
                .await;
            assert_eq!(status, expected_status, "{route}: {resp}");
            assert_eq!(code(&resp), expected_code, "{route}: {resp}");
        }
    }
    assert!(s.state.schedules.list("local").is_empty());
    assert!(!s.audit_log().contains("agent_schedule_created"));
    // Control: the staged shape still previews and creates.
    let (status, created) = s
        .post_json("/api/agent/schedules", preview_body(&s, staged).await)
        .await;
    assert_eq!(status, 201, "{created}");
}

#[tokio::test]
async fn a_persisted_request_that_no_longer_validates_is_refused_at_fire_time() {
    // The create route validates the request body once. A stored row can stop
    // validating later (a tightened path rule, a changed branch prefix), so fire
    // must re-run the same `Validate` the job route runs, not plain serde.
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let staged = staged_request(&s).await;
    // A day ahead of the wall clock: `build_app` runs a real ticker on `now_ts()`,
    // and a fixed past time would be overdue to it, so it could consume the row
    // before the explicit fake-clock tick below does.
    let t0 = cgagentharness::common::now_ts() + 86_400.0;
    let mut escape = staged.clone();
    escape["read_files"] = json!(["../outside.rs"]);
    let mut zero = staged.clone();
    zero["max_iterations"] = json!(0);
    for (label, req) in [("read_files escape", escape), ("zero iterations", zero)] {
        let created = s
            .state
            .schedules
            .create(60, req, "local", t0)
            .unwrap_or_else(|e| panic!("{label}: {e:?}"));
        cgagentharness::server::routes::agent::tick_schedules(&s.state, t0 + 60.0).await;
        assert!(
            s.state.jobs.list("local").is_empty(),
            "{label}: an invalid stored request must not start a job"
        );
        let row = s.state.schedules.get("local", &created.schedule_id).unwrap();
        assert_eq!(row.last_dispatch.as_deref(), Some("skipped_refused"), "{label}");
        assert_eq!(row.next_fire_at, t0 + 120.0, "{label}: the occurrence is consumed");
    }
    let audit = s.audit_log();
    assert!(!audit.contains("agent_schedule_start"), "{audit}");
    assert_eq!(
        audit.matches("INVALID_SCHEDULE_REQUEST").count(),
        2,
        "each refused occurrence is audited once: {audit}"
    );
}

#[tokio::test]
async fn preview_and_create_refuse_a_session_with_a_live_pin_like_the_job_route() {
    // Every firing runs `start_job`, which refuses a goal session that still
    // pins an attachment; creating such a schedule would only queue refusals.
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let boundary = "----ScheduleAttachTest";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"note.md\"\r\n\r\npinned-body\r\n--{boundary}--\r\n"
    );
    let resp = s
        .req(reqwest::Method::POST, "/api/chat/attachments")
        .header("content-type", format!("multipart/form-data; boundary={boundary}"))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let stored: serde_json::Value = resp.json().await.unwrap();
    let attachment = stored["attachments"][0]["id"].as_str().unwrap().to_string();
    let (status, local) = s
        .post_json(
            "/api/chat",
            json!({"message": "pin locally", "attachment_ids": [attachment]}),
        )
        .await;
    assert_eq!(status, 200, "{local}");
    let sid = local["session_id"].as_str().unwrap().to_string();
    s.post_json(
        &format!("/api/sessions/{sid}/goal"),
        json!({"goal": "Review the arithmetic"}),
    )
    .await;
    let (status, stage) = s
        .post_json(
            &format!("/api/sessions/{sid}/goal-stage"),
            json!({"branch": "codex/goal-fixture"}),
        )
        .await;
    assert_eq!(status, 200, "{stage}");
    let mut req = stage["request"].clone();
    req["reason"] = json!("Scheduled fixture");
    req["confirm"] = json!(true);

    let (status, job) = s.post_json("/api/agent/jobs", req.clone()).await;
    assert_eq!(status, 400, "{job}");
    assert_eq!(code(&job), "ATTACHMENT_SURFACE_FORBIDDEN");
    for route in ["/api/agent/schedules/preview", "/api/agent/schedules"] {
        let (status, resp) = s
            .post_json(route, json!({"interval_secs": 60, "request": req.clone()}))
            .await;
        assert_eq!(status, 400, "{route}: {resp}");
        assert_eq!(code(&resp), "ATTACHMENT_SURFACE_FORBIDDEN", "{route}");
    }
    assert!(s.state.schedules.list("local").is_empty());
    assert!(!s.audit_log().contains("agent_schedule_created"));
}

/// A schedule fires unattended, so it cannot carry a cloud planner's per-run
/// online consent: preview and create refuse before anything is stored.
#[tokio::test]
async fn a_schedule_refuses_a_cloud_planner() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let mut req = staged_request(&s).await;
    req["provider"] = json!("grok");
    req["confirm_online"] = json!(true);
    for path in ["/api/agent/schedules/preview", "/api/agent/schedules"] {
        let (status, refused) = s.post_json(path, json!({"interval_secs": 60, "request": req})).await;
        assert_eq!(status, 400, "{path}: {refused}");
        assert_eq!(
            refused["detail"]["code"], "SCHEDULED_CLOUD_PLANNER",
            "{path}: {refused}"
        );
    }
}

#[tokio::test]
async fn a_scheduled_job_stopped_mid_run_still_audits_its_end() {
    let model = start_mock_model().await;
    // The shipped child exits at once, so only a slow one is running when the
    // stop arrives: a delayed model held nothing and lost the race under load.
    let dir = tempfile::tempdir().unwrap();
    let options = ServerOptions {
        shim_exe: Some(slow_shim(dir.path(), 30)),
        ..Default::default()
    };
    let s = spawn_server(&model.base_url(), options).await;
    let req = staged_request(&s).await;
    let (status, created) = s.post_json("/api/agent/schedules", preview_body(&s, req).await).await;
    assert_eq!(status, 201, "{created}");
    let t0 = created["created_at"].as_f64().unwrap();
    cgagentharness::server::routes::agent::tick_schedules(&s.state, t0 + 60.0).await;
    let job_id = s.state.jobs.list("local")[0]["job_id"].as_str().unwrap().to_string();
    assert_eq!(
        s.state.jobs.get("local", &job_id).unwrap()["status"],
        "running",
        "the fixture needs a job that is still running when it is stopped"
    );
    let state = s.state.clone();
    let stopped = tokio::task::spawn_blocking(move || state.jobs.cancel_owner("local"))
        .await
        .unwrap();
    assert_eq!(stopped, 1);
    let audit = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let audit = s.audit_log();
            if audit.contains("agent_schedule_failed") {
                break audit;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a stopped scheduled job must leave a failure record next to its start record");
    assert!(audit.contains(&job_id), "{audit}");
    assert!(audit.contains("cancelled"), "{audit}");
}

/// The job is registered, so it can be cancelled, before its goal stage is
/// claimed with a session save. A cancel in that window ends the occurrence too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scheduled_job_cancelled_while_it_registers_still_audits_its_end() {
    let model = start_mock_model().await;
    let dir = tempfile::tempdir().unwrap();
    let options = ServerOptions {
        shim_exe: Some(slow_shim(dir.path(), 30)),
        ..Default::default()
    };
    let s = spawn_server(&model.base_url(), options).await;
    let req = staged_request(&s).await;
    let (status, created) = s.post_json("/api/agent/schedules", preview_body(&s, req).await).await;
    assert_eq!(status, 201, "{created}");
    let t0 = created["created_at"].as_f64().unwrap();
    let state = s.state.clone();
    let cancel = std::thread::spawn(move || {
        let give_up = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while state.jobs.cancel_owner("local") == 0 {
            assert!(std::time::Instant::now() < give_up, "no job was registered");
            std::hint::spin_loop();
        }
    });
    cgagentharness::server::routes::agent::tick_schedules(&s.state, t0 + 60.0).await;
    cancel.join().unwrap();
    eventually("the occurrence's end record", || {
        s.audit_log().contains("agent_schedule_failed")
    })
    .await;
    let audit = s.audit_log();
    assert_eq!(audit.matches("\"agent_schedule_start\"").count(), 1, "{audit}");
    assert_eq!(audit.matches("\"agent_schedule_failed\"").count(), 1, "{audit}");
}
