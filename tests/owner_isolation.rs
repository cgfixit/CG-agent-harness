//! Two real guarded accounts: storage, every session surface, jobs and schedules.
mod common;
use common::*;
use reqwest::{Method, Response};
use serde_json::{json, Value};
use std::time::Duration;

async fn account(server: &TestServer, name: &str, role: &str) -> (String, String) {
    let auth = server.state.auth.as_ref().unwrap();
    let password = cgagentharness::common::random_hex(24);
    auth.create_user(name, &password, role).unwrap();
    let owner = auth.get_user(name).unwrap().user_id;
    let response = server
        .client
        .post(server.url("/api/auth/login"))
        .json(&json!({"username":name,"password":password}))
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
async fn request(s: &TestServer, cookie: &str, method: Method, path: &str, body: Value) -> Response {
    s.req(method, path)
        .header("cookie", cookie)
        .json(&body)
        .send()
        .await
        .unwrap()
}
async fn json_request(s: &TestServer, cookie: &str, method: Method, path: &str, body: Value) -> Value {
    let response = request(s, cookie, method, path, body).await;
    assert!(response.status().is_success(), "{}", response.text().await.unwrap());
    response.json().await.unwrap()
}

#[tokio::test]
async fn accounts_cannot_read_mutate_search_export_or_schedule_foreign_sessions() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("auth.enabled", "true")
            .with("structured_memory.enabled", "true"),
    )
    .await;
    let (alice_id, alice) = account(&s, "alice", "admin").await;
    let (bob_id, bob) = account(&s, "bob", "operator").await;
    let session = json_request(
        &s,
        &alice,
        Method::POST,
        "/api/sessions",
        json!({"title":"alice-private"}),
    )
    .await;
    let id = session["session_id"].as_str().unwrap();
    json_request(
        &s,
        &alice,
        Method::POST,
        "/api/chat",
        json!({"session_id":id,"message":"private-needle-102"}),
    )
    .await;
    let path = format!("/api/sessions/{id}");
    assert_eq!(
        request(&s, &bob, Method::DELETE, &format!("{path}/attachment-pins"), json!({}))
            .await
            .status(),
        404
    );
    assert_eq!(
        request(
            &s,
            &alice,
            Method::DELETE,
            &format!("{path}/attachment-pins"),
            json!({})
        )
        .await
        .status(),
        200
    );
    for suffix in ["", "/export", "/goal-stage"] {
        assert_eq!(
            request(&s, &bob, Method::GET, &format!("{path}{suffix}"), json!({}))
                .await
                .status(),
            404
        );
    }
    for (url, body) in [
        (format!("{path}/rename"), json!({"title":"stolen"})),
        (format!("{path}/goal"), json!({"goal":"stolen"})),
        (format!("{path}/goal-stage"), json!({"branch":"codex/stolen"})),
        ("/api/chat".into(), json!({"session_id":id,"message":"steal"})),
        ("/api/style".into(), json!({"session_id":id,"name":"off"})),
        (format!("{path}/skills"), json!({"ids":[]})),
        (format!("{path}/structured-facts"), json!({"facts":[]})),
        ("/api/prompt/preview".into(), json!({"session_id":id})),
    ] {
        let response = request(&s, &bob, Method::POST, &url, body).await;
        assert_eq!(response.status(), 404, "{url}: {}", response.text().await.unwrap());
    }
    json_request(
        &s,
        &alice,
        Method::POST,
        &format!("{path}/structured-facts"),
        json!({"facts":[]}),
    )
    .await;
    json_request(
        &s,
        &alice,
        Method::POST,
        "/api/prompt/preview",
        json!({"session_id":id}),
    )
    .await;
    let list = json_request(&s, &bob, Method::GET, "/api/sessions", json!({})).await;
    assert_eq!(list["sessions"], json!([]));
    let hits = json_request(
        &s,
        &bob,
        Method::POST,
        "/api/sessions/search",
        json!({"query":"private-needle-102"}),
    )
    .await;
    assert_eq!(hits["hits"], json!([]));
    let mine = json_request(
        &s,
        &alice,
        Method::POST,
        "/api/sessions/search",
        json!({"query":"private-needle-102"}),
    )
    .await;
    assert!(!mine["hits"].as_array().unwrap().is_empty());
    assert!(!s.home.join("exports").join(format!("{id}.md")).exists());
    let export = request(&s, &alice, Method::GET, &format!("{path}/export"), json!({})).await;
    assert_eq!(export.status(), 200);
    assert!(export.text().await.unwrap().contains("private-needle-102"));
    assert!(s.state.store.for_owner(&bob_id).get(id).is_err());
    assert!(s.state.store.for_owner(&bob_id).list().is_empty());

    json_request(
        &s,
        &alice,
        Method::POST,
        &format!("{path}/goal"),
        json!({"goal":"Review arithmetic"}),
    )
    .await;
    let stage = json_request(
        &s,
        &alice,
        Method::POST,
        &format!("{path}/goal-stage"),
        json!({"branch":"codex/owner-fixture"}),
    )
    .await;
    let mut run = stage["request"].clone();
    run["confirm"] = json!(true);
    run["reason"] = json!("fixture review");
    assert_eq!(
        request(
            &s,
            &bob,
            Method::POST,
            "/api/agent/schedules",
            json!({"interval_secs":60,"request":run})
        )
        .await
        .status(),
        409
    );
    let preview = json_request(
        &s,
        &alice,
        Method::POST,
        "/api/agent/schedules/preview",
        json!({"interval_secs":60,"request":run}),
    )
    .await;
    let schedule = json_request(
        &s,
        &alice,
        Method::POST,
        "/api/agent/schedules",
        json!({"interval_secs":60,"request":run,"preview_id":preview["preview_id"]}),
    )
    .await;
    let sid = schedule["schedule_id"].as_str().unwrap();
    for (method, suffix) in [(Method::GET, ""), (Method::POST, "/cancel")] {
        assert_eq!(
            request(
                &s,
                &bob,
                method,
                &format!("/api/agent/schedules/{sid}{suffix}"),
                json!({})
            )
            .await
            .status(),
            404
        );
    }
    assert_eq!(
        json_request(&s, &bob, Method::GET, "/api/agent/schedules", json!({})).await["schedules"],
        json!([])
    );
    assert!(s.state.schedules.get(&bob_id, sid).is_none());
    assert!(s.state.schedules.cancel(&bob_id, sid).unwrap().is_none());

    let jid = "c".repeat(32);
    s.state
        .jobs
        .insert_running(&alice_id, &jid, "fixture", tokio::spawn(std::future::pending()));
    for (method, suffix) in [(Method::GET, ""), (Method::POST, "/cancel")] {
        assert_eq!(
            request(&s, &bob, method, &format!("/api/agent/jobs/{jid}{suffix}"), json!({}))
                .await
                .status(),
            404
        );
    }
    let jobs = json_request(&s, &bob, Method::GET, "/api/agent/jobs", json!({})).await;
    assert_eq!(jobs["jobs"], json!([]));
    assert_eq!(jobs["running"], 0);
    assert!(s.state.jobs.get(&bob_id, &jid).is_none());
    assert!(s.state.jobs.cancel(&bob_id, &jid).is_none());
    s.state.jobs.cancel(&alice_id, &jid).unwrap();
    // Revocation after activation cancels the row. It does not start a job.
    s.state.auth.as_ref().unwrap().disable_user("alice").unwrap();
    let fire_at = schedule["next_fire_at"].as_f64().unwrap();
    cgagentharness::server::routes::agent::tick_schedules(&s.state, fire_at).await;
    cgagentharness::server::routes::agent::tick_schedules(&s.state, fire_at).await;
    assert_eq!(
        s.state.jobs.list(&alice_id).len(),
        1,
        "the earlier cancelled job stays; no schedule run starts"
    );
    assert!(s.state.schedules.due(fire_at).is_empty());
    let row = s.state.schedules.get(&alice_id, sid).unwrap();
    assert_eq!(row.status, "cancelled");
    assert_eq!(row.last_dispatch.as_deref(), Some("skipped_revoked"));
    assert!(s.audit_log().contains("SCHEDULE_OWNER_REVOKED"));
}

#[tokio::test]
async fn legacy_sessions_require_explicit_admin_adoption_and_clear_only_affects_owner() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default().with("auth.enabled", "true")).await;
    let (alice_id, alice) = account(&s, "alice", "admin").await;
    let (bob_id, bob) = account(&s, "bob", "operator").await;
    let old = s
        .state
        .store
        .for_owner("local")
        .create("fixture", "legacy retained")
        .unwrap();
    let mut legacy = serde_json::to_value(old).unwrap();
    legacy.as_object_mut().unwrap().remove("owner");
    legacy.as_object_mut().unwrap().remove("schema_version");
    legacy["goal_stage"] = json!({"approved":true,"job_id":"old-shared-approval"});
    let id = legacy["session_id"].as_str().unwrap();
    let file = s.home.join("sessions").join(format!("{id}.json"));
    std::fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let own = s
        .state
        .store
        .for_owner(&bob_id)
        .create("fixture", "bob retained")
        .unwrap();
    s.state
        .store
        .for_owner(&alice_id)
        .create("fixture", "alice clear")
        .unwrap();
    let cleared = json_request(
        &s,
        &alice,
        Method::POST,
        "/api/sessions/clear",
        json!({"confirm":true,"reason":"own only"}),
    )
    .await;
    assert_eq!(cleared["deleted_sessions"], 1);
    assert!(file.exists());
    assert!(s.state.store.for_owner(&bob_id).get(&own.session_id).is_ok());
    assert!(s.state.store.for_owner(&alice_id).get(id).is_err());
    assert!(s.state.store.for_owner("local").get(id).is_err());
    assert_eq!(
        request(&s, &bob, Method::GET, "/api/sessions/legacy", json!({}))
            .await
            .status(),
        403
    );
    let listed = json_request(&s, &alice, Method::GET, "/api/sessions/legacy", json!({})).await;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert!(listed["sessions"][0].get("messages").is_none());
    let url = format!("/api/sessions/{id}/adopt");
    for (cookie, body, code) in [
        (&bob, json!({"confirm":true,"reason":"steal"}), 403),
        (&alice, json!({"confirm":false,"reason":"no"}), 422),
        (&alice, json!({"confirm":true,"reason":"adopt","owner":bob_id}), 422),
    ] {
        assert_eq!(
            request(&s, cookie, Method::POST, &url, body).await.status().as_u16(),
            code
        );
    }
    json_request(
        &s,
        &alice,
        Method::POST,
        &url,
        json!({"confirm":true,"reason":"authorized legacy migration"}),
    )
    .await;
    let adopted = s.state.store.for_owner(&alice_id).get(id).unwrap();
    assert!(adopted.goal_stage.is_none());
    assert_eq!(adopted.schema_version, 1);
    assert!(s.state.store.for_owner(&bob_id).get(id).is_err());
    assert_eq!(
        request(&s, &alice, Method::POST, &url, json!({"confirm":true,"reason":"again"}))
            .await
            .status(),
        404
    );
}

#[tokio::test]
async fn foreign_cancel_and_clear_cannot_stop_an_active_generation() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default().with("auth.enabled", "true")).await;
    let (_, alice) = account(&s, "alice", "operator").await;
    let (_, bob) = account(&s, "bob", "operator").await;
    let (_, carol) = account(&s, "carol", "admin").await;
    model.set_delay_ms(5000);
    let chat = json_request(
        &s,
        &alice,
        Method::POST,
        "/api/chat",
        json!({"message":"owner isolated slow turn"}),
    );
    let controls = async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while model.requests.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        // Another account's turn holds the chat lock: a chat refusal, not the
        // research lease's "research belongs to another account".
        let stop = request(&s, &bob, Method::POST, "/api/chat/cancel", json!({})).await;
        assert_eq!(stop.status(), 403);
        let stop: Value = stop.json().await.unwrap();
        assert_eq!(stop["detail"]["code"], "CHAT_OTHER_ACCOUNT", "{stop}");
        assert!(!stop.to_string().contains("research"), "{stop}");
        // Model switching is admin-only (#965): an operator is refused at the
        // capability gate before the chat lock is consulted.
        let switch = request(&s, &bob, Method::POST, "/api/model", json!({"model":"local"})).await;
        assert_eq!(switch.status(), 403);
        let switch: Value = switch.json().await.unwrap();
        assert_eq!(switch["detail"]["code"], "AUTH_PERMISSION_DENIED", "{switch}");
        // An admin reaches the chat lock and gets the foreign-generation refusal.
        let switch = request(&s, &carol, Method::POST, "/api/model", json!({"model":"local"})).await;
        assert_eq!(switch.status(), 409);
        let switch: Value = switch.json().await.unwrap();
        assert_eq!(switch["detail"]["code"], "CHAT_OTHER_ACCOUNT", "{switch}");
        json_request(
            &s,
            &bob,
            Method::POST,
            "/api/sessions/clear",
            json!({"confirm":true,"reason":"own only"}),
        )
        .await;
        assert!(s.state.generation_gate.is_held());
    };
    let (reply, ()) = tokio::join!(chat, controls);
    assert!(reply["session_id"].is_string());
}

/// A web turn re-reads the account before its answer. An account disabled
/// mid-turn is refused as an account change (401 AUTH_REQUIRED, the same as a
/// plain turn), not as a model-server failure (502 WEB_PERMISSION_DENIED), and
/// nothing from the turn is stored.
#[tokio::test]
async fn an_account_disabled_during_a_web_turn_is_refused_as_an_account_change() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default().with("auth.enabled", "true")).await;
    let (owner, alice) = account(&s, "alice", "operator").await;
    s.state.settings.lock().unwrap().web_enabled = true;
    model.set_delay_ms(1500);
    let turn = request(&s, &alice, Method::POST, "/api/chat", json!({"message":"look this up"}));
    let revoke = async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while model.requests.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            model.last_request().unwrap().get("tools").is_some(),
            "the turn must be a web turn"
        );
        s.state.auth.as_ref().unwrap().disable_user("alice").unwrap();
    };
    let (response, ()) = tokio::join!(turn, revoke);
    assert_eq!(response.status(), 401);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["detail"]["code"], "AUTH_REQUIRED", "{body}");
    assert!(!body.to_string().contains("pong"), "the reply is withheld: {body}");
    let stored = s.state.store.for_owner(&owner).list();
    assert!(
        stored.iter().all(|row| row["message_count"].as_u64() == Some(0)),
        "nothing from the turn is stored: {stored:?}"
    );
    s.state.audit.flush();
    let audit = std::fs::read_to_string(s.home.join("logs/audit.jsonl")).unwrap();
    assert!(audit
        .lines()
        .any(|l| l.contains(r#""event":"chat_reply_withheld""#) && l.contains(r#""reason":"account_changed""#)));
}

/// A password reset or a role change that keeps web access revokes the
/// account's sign-ins without disabling it. A web turn in flight makes no
/// further read or model call under that sign-in: the tool call the model
/// asked for is not run, and the turn is refused like any account change.
#[tokio::test]
async fn sign_ins_revoked_during_a_web_turn_stop_it_before_the_next_read() {
    web_turn_stops_after("password reset", |auth| {
        auth.set_password("alice", &cgagentharness::common::random_hex(24))
            .unwrap()
    })
    .await;
    web_turn_stops_after("role change", |auth| auth.set_role("alice", "admin").unwrap()).await;
}

async fn web_turn_stops_after(what: &str, revoke: impl FnOnce(&cgagentharness::common::auth_store::AuthManager)) {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default().with("auth.enabled", "true")).await;
    let (owner, alice) = account(&s, "alice", "operator").await;
    s.state.settings.lock().unwrap().web_enabled = true;
    model.set_reply(json!({"model":"mock","choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
        "tool_calls":[{"id":"call_1","type":"function","function":{"name":"web_search","arguments":"{\"query\":\"anything\",\"count\":1}"}}]}}],
        "usage":{"prompt_tokens":10,"completion_tokens":2}}));
    model.set_delay_ms(1500);
    let turn = request(&s, &alice, Method::POST, "/api/chat", json!({"message":"look this up"}));
    let change = async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while model.requests.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        revoke(s.state.auth.as_ref().unwrap());
    };
    let (response, ()) = tokio::join!(turn, change);
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, 401, "{what}: {body}");
    assert_eq!(body["detail"]["code"], "AUTH_REQUIRED", "{what}: {body}");
    assert_eq!(
        model.requests.lock().unwrap().len(),
        1,
        "{what}: the turn went on to another model call after its sign-ins were revoked"
    );
    let stored = s.state.store.for_owner(&owner).list();
    assert!(
        stored.iter().all(|row| row["message_count"].as_u64() == Some(0)),
        "{what}: nothing from the turn is stored: {stored:?}"
    );
    s.state.audit.flush();
    let audit = std::fs::read_to_string(s.home.join("logs/audit.jsonl")).unwrap();
    assert!(
        !audit.contains(r#""event":"web_search""#) && !audit.contains(r#""event":"chat_web_turn""#),
        "{what}: a read ran after the revocation"
    );
    assert!(audit
        .lines()
        .any(|l| l.contains(r#""event":"chat_reply_withheld""#) && l.contains(r#""reason":"account_changed""#)));
}

/// A previewed `POST /api/agent/schedules` body for this account.
async fn previewed_schedule(s: &TestServer, cookie: &str) -> Value {
    let response = request(s, cookie, Method::POST, "/api/sessions", json!({})).await;
    assert!(response.status().is_success());
    let created: Value = response.json().await.unwrap();
    let id = created["session_id"].as_str().unwrap();
    json_request(
        s,
        cookie,
        Method::POST,
        &format!("/api/sessions/{id}/goal"),
        json!({"goal":"Review arithmetic"}),
    )
    .await;
    let stage = json_request(
        s,
        cookie,
        Method::POST,
        &format!("/api/sessions/{id}/goal-stage"),
        json!({"branch":"codex/owner-fixture"}),
    )
    .await;
    let mut run = stage["request"].clone();
    run["confirm"] = json!(true);
    run["reason"] = json!("fixture review");
    let preview = json_request(
        s,
        cookie,
        Method::POST,
        "/api/agent/schedules/preview",
        json!({"interval_secs":60,"request":run}),
    )
    .await;
    json!({"interval_secs":60,"request":run,"preview_id":preview["preview_id"]})
}

async fn owned_schedule(s: &TestServer, cookie: &str) -> Value {
    let body = previewed_schedule(s, cookie).await;
    json_request(s, cookie, Method::POST, "/api/agent/schedules", body).await
}

/// Disabling an account cancels the schedules it has. An activation that passed
/// sign-in before the disable must not store one after it: it would run
/// unattended as soon as the account is enabled again.
#[tokio::test]
async fn an_activation_that_outlives_its_account_stores_no_schedule() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default().with("auth.enabled", "true")).await;
    let (_, alice) = account(&s, "alice", "admin").await;
    let (bob_id, bob) = account(&s, "bob", "operator").await;
    let body = previewed_schedule(&s, &bob).await;
    // The caller as the sign-in check left it, before the account changed.
    let caller = s.state.auth.as_ref().unwrap().get_user("bob").unwrap();
    let set_disabled = |disabled: bool| {
        json_request(
            &s,
            &alice,
            Method::POST,
            "/api/auth/users/bob/disabled",
            json!({ "disabled": disabled }),
        )
    };
    set_disabled(true).await;
    let refused = cgagentharness::server::routes::agent::schedule_create(
        axum::extract::State(s.state.clone()),
        Some(axum::Extension(caller)),
        valid_json(body),
    )
    .await
    .map(|(status, _)| status)
    .map_err(|e| (e.status.as_u16(), e.code));
    set_disabled(false).await;
    let due = cgagentharness::common::now_ts() + 61.0;
    cgagentharness::server::routes::agent::tick_schedules(&s.state, due).await;
    assert!(s.state.jobs.list(&bob_id).is_empty(), "nothing runs unattended");
    assert!(s.state.schedules.list(&bob_id).is_empty(), "nothing is stored");
    assert_eq!(refused, Err((401, "AUTH_REQUIRED".into())));
    s.state.audit.flush_async().await;
    assert_eq!(s.audit_log().matches("\"agent_schedule_refused\"").count(), 1);
    assert!(!s.audit_log().contains("\"agent_schedule_created\""));
}

#[tokio::test]
async fn password_change_between_activate_and_fire_cancels_the_schedule() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default().with("auth.enabled", "true")).await;
    let (alice_id, alice) = account(&s, "alice", "admin").await;
    let schedule = owned_schedule(&s, &alice).await;
    let sid = schedule["schedule_id"].as_str().unwrap();
    s.state.auth.as_ref().unwrap().require_password_change("alice").unwrap();
    let fire_at = schedule["next_fire_at"].as_f64().unwrap();
    cgagentharness::server::routes::agent::tick_schedules(&s.state, fire_at).await;
    cgagentharness::server::routes::agent::tick_schedules(&s.state, fire_at).await;
    assert!(s.state.jobs.list(&alice_id).is_empty());
    assert!(s.state.schedules.due(fire_at).is_empty());
    let row = s.state.schedules.get(&alice_id, sid).unwrap();
    assert_eq!(row.status, "cancelled");
    assert_eq!(row.last_dispatch.as_deref(), Some("skipped_revoked"));
}

#[tokio::test]
async fn disabling_one_account_cancels_only_that_owners_schedules() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default().with("auth.enabled", "true")).await;
    let (alice_id, alice) = account(&s, "alice", "admin").await;
    let (bob_id, bob) = account(&s, "bob", "operator").await;
    let alice_schedule = owned_schedule(&s, &alice).await;
    let bob_schedule = owned_schedule(&s, &bob).await;
    json_request(
        &s,
        &alice,
        Method::POST,
        "/api/auth/users/bob/disabled",
        json!({"disabled": true}),
    )
    .await;
    assert_eq!(
        s.state
            .schedules
            .get(&bob_id, bob_schedule["schedule_id"].as_str().unwrap())
            .unwrap()
            .status,
        "cancelled"
    );
    assert_eq!(
        s.state
            .schedules
            .get(&alice_id, alice_schedule["schedule_id"].as_str().unwrap())
            .unwrap()
            .status,
        "active"
    );
}

#[tokio::test]
async fn an_account_disabled_during_a_turn_keeps_the_exchange_but_not_the_reply() {
    reply_is_withheld_after("disable", |auth| auth.disable_user("alice").unwrap()).await;
}

/// A role change and a password reset revoke the account's sign-ins as a
/// disable does. A turn in flight keeps its exchange but not its reply.
#[tokio::test]
async fn sign_ins_revoked_during_a_turn_keep_the_exchange_but_not_the_reply() {
    reply_is_withheld_after("role change", |auth| auth.set_role("alice", "auditor").unwrap()).await;
    reply_is_withheld_after("password reset", |auth| {
        auth.set_password("alice", &cgagentharness::common::random_hex(24))
            .unwrap()
    })
    .await;
}

/// Run one plain chat turn as operator `alice`, apply `revoke` after the model
/// answered and before the exchange is written, and check the outcome.
async fn reply_is_withheld_after(what: &str, revoke: impl FnOnce(&cgagentharness::common::auth_store::AuthManager)) {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("auth.enabled", "true")
            .with("structured_memory.enabled", "true")
            .with("structured_memory.episode_capture", "true"),
    )
    .await;
    let (alice_id, alice) = account(&s, "alice", "operator").await;
    let created = json_request(&s, &alice, Method::POST, "/api/sessions", json!({"title":"t"})).await;
    let sid = created["session_id"].as_str().unwrap().to_string();
    // Web off: a web turn re-reads the account before its answer itself.
    s.state.settings.lock().unwrap().web_enabled = false;
    let user = s.state.auth.as_ref().unwrap().get_user("alice").unwrap();

    // Park session writes so the account can change after the model answered
    // and before the exchange is written.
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
    let chat = tokio::spawn(cgagentharness::server::routes::core::chat(
        axum::extract::State(s.state.clone()),
        axum::extract::ConnectInfo(s.addr),
        Some(axum::Extension(user)),
        axum::http::HeaderMap::from_iter([(axum::http::header::COOKIE, alice.parse().unwrap())]),
        cgagentharness::server::schemas::ValidJson(
            serde_json::from_value(json!({"message":"remember metric units","session_id":sid})).unwrap(),
        ),
    ));
    // The spend row is queued in the same poll that hands the write to the
    // blocking pool, so once it is on disk the write is parked on the lock.
    let ledger = s.home.join("logs/spend.jsonl");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            s.state.audit.flush_async().await;
            if std::fs::read_to_string(&ledger).is_ok_and(|text| !text.trim().is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the turn reached its session write");
    revoke(s.state.auth.as_ref().unwrap());
    release_tx.send(()).unwrap();
    holder.join().unwrap();

    let response = chat.await.unwrap();
    assert_eq!(response.status().as_u16(), 401, "{what}");
    let body: Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(body["detail"]["code"], "AUTH_REQUIRED", "{what}: {body}");
    assert!(
        !body.to_string().contains("pong"),
        "{what}: the reply is withheld: {body}"
    );
    // Stored all the same, in the owner's session.
    let stored = s.state.store.for_owner(&alice_id).get(&sid).unwrap();
    let texts: Vec<_> = stored.messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["remember metric units", "pong"]);
    // No memory is staged for an account that no longer holds authority.
    let memory = s.state.structured_memory.as_ref().unwrap();
    assert!(memory.list_episodes(&alice_id).unwrap().is_empty());
    s.state.audit.flush_async().await;
    let audit = std::fs::read_to_string(s.home.join("logs/audit.jsonl")).unwrap();
    assert!(audit.contains("\"chat_reply_withheld\""));
}

#[tokio::test]
async fn late_chat_checks_buffered_stream_events_when_read() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default().with("auth.enabled", "true")).await;
    s.state.settings.lock().unwrap().web_enabled = false;
    let (owner, cookie) = account(&s, "alice", "operator").await;
    let auth = s.state.auth.as_ref().unwrap();
    let created = json_request(&s, &cookie, Method::POST, "/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("accept", "text/event-stream".parse().unwrap());
    headers.insert("cookie", cookie.parse().unwrap());
    let response = cgagentharness::server::routes::core::chat(
        axum::extract::State(s.state.clone()),
        axum::extract::ConnectInfo(s.addr),
        Some(axum::Extension(auth.get_user("alice").unwrap())),
        headers,
        cgagentharness::server::schemas::ValidJson(
            serde_json::from_value(json!({"message":"hello","session_id":sid})).unwrap(),
        ),
    )
    .await;
    // Leave the body unpolled until the reply is complete and the turn has
    // released its lease. The mock response fits in the bounded channel.
    tokio::time::timeout(Duration::from_secs(10), async {
        while s.state.store.for_owner(&owner).get(sid).unwrap().tally.exchanges == 0
            || s.state.generation_gate.is_held()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(auth.logout(cookie.split_once('=').unwrap().1).unwrap());
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let stream = std::str::from_utf8(&bytes).unwrap();
    assert!(stream.contains("AUTH_REQUIRED"));
    assert!(!stream.contains("pong"));
    assert!(!stream.contains("\"done\""));
}

#[tokio::test]
async fn late_chat_checks_the_sign_in_after_spend_and_memory_waits() {
    for stream in [false, true] {
        late_reply(stream, LateChange::Role).await;
        late_reply(stream, LateChange::LogoutAtQueue).await;
        late_reply(stream, LateChange::Portal).await;
    }
}

enum LateChange {
    Role,
    LogoutAtQueue,
    Portal,
}

async fn late_reply(stream: bool, change: LateChange) {
    let at_queue = matches!(change, LateChange::LogoutAtQueue);
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default()
            .with("auth.enabled", "true")
            .with("logging.audit_lease_wait_ms", "5000")
            .with("structured_memory.enabled", "true")
            .with("structured_memory.episode_capture", "true")
            .with("structured_memory.auto_suggest_chat", "true")
            .with("structured_memory.suggestion_mode", "both")
            .with("structured_memory.suggestion_idle_ms", "30000"),
    )
    .await;
    s.state.settings.lock().unwrap().web_enabled = false;
    let (owner, cookie) = account(&s, "alice", "operator").await;
    let created = json_request(&s, &cookie, Method::POST, "/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    let memory = s.state.structured_memory.as_ref().unwrap();

    let admin = if matches!(change, LateChange::Portal) {
        Some(account(&s, "manager", "admin").await.1)
    } else {
        None
    };

    // Hold exactly one boundary. A saved exchange proves the writer accepted
    // the owner. A saved episode also proves the first memory step completed.
    let (ready, held) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let state = s.state.clone();
    let lease = s.home.join("logs/spend.jsonl.lock");
    let holder = tokio::task::spawn_blocking(move || {
        let _queue = at_queue.then(|| state.memory_suggestions.hold_queue());
        let _spend = (!at_queue).then(|| cgagentharness::common::file_lease::FileLease::acquire(&lease, true).unwrap());
        ready.send(()).unwrap();
        let _ = wait.recv();
    });
    held.await.unwrap();
    let request = s
        .req(Method::POST, "/api/chat")
        .header("cookie", &cookie)
        .header(
            "accept",
            if stream {
                "text/event-stream"
            } else {
                "application/json"
            },
        )
        .json(&json!({"message":"prefer metric units","session_id":sid}));
    let chat = tokio::spawn(async move {
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while s.state.store.for_owner(&owner).get(sid).unwrap().tally.exchanges == 0
            || (at_queue && memory.episode_count(&owner).unwrap() == 0)
        {
            assert!(!chat.is_finished(), "the fixture missed the wait");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("chat reached the held boundary");
    let auth = s.state.auth.as_ref().unwrap();
    if at_queue {
        // Single-session logout leaves account-wide revocation counts alone.
        assert!(auth.logout(cookie.split_once('=').unwrap().1).unwrap());
    } else if let Some(admin) = admin {
        // The portal also cancels the active turn, which may race the writer.
        json_request(
            &s,
            &admin,
            Method::POST,
            "/api/auth/users/alice/role",
            json!({"role":"auditor"}),
        )
        .await;
    } else {
        auth.set_role("alice", "auditor").unwrap();
    }
    release.send(()).unwrap();
    holder.await.unwrap();
    let (status, body) = chat.await.unwrap();
    let error: Value = if stream {
        assert_eq!(status, 200);
        let events: Vec<Value> = body
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(!events.iter().any(|e| e["type"] == "done"));
        let last = events.last().unwrap();
        assert_eq!(last["type"], "error");
        assert_eq!(last["status"], 401);
        last["error"].clone()
    } else {
        assert_eq!(status, 401);
        serde_json::from_str(&body).unwrap()
    };
    assert_eq!(error["detail"]["code"], "AUTH_REQUIRED");
    assert!(!error.to_string().contains("pong"));
    assert!(!error.to_string().contains("nothing was saved"));
    assert!(error.get("web_tools").is_none());
    let stored = s.state.store.for_owner(&owner).get(sid).unwrap();
    assert_eq!(stored.tally.exchanges, 1);
    assert_eq!(stored.messages.last().unwrap().text, "pong");
    let ledger = s.home.join("logs/spend.jsonl");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !std::fs::read_to_string(&ledger).is_ok_and(|s| !s.trim().is_empty()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the pending spend writer completed");
    assert_eq!(std::fs::read_to_string(ledger).unwrap().lines().count(), 1);
    assert_eq!(memory.episode_count(&owner).unwrap(), usize::from(at_queue));
    assert!(memory.list_consolidation_runs(&owner).unwrap().is_empty());
    s.state.audit.flush_async().await;
    let audit = std::fs::read_to_string(s.home.join("logs/audit.jsonl")).unwrap();
    assert_eq!(audit.matches("\"chat_reply_withheld\"").count(), 1);
}
