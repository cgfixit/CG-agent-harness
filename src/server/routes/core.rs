//! Status, sessions, soul/ model toggles, chat + cancel.

use std::sync::Arc;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::net::SocketAddr;

use crate::common::tool_broker::assert_allowed;
use crate::llm::openai_chat::ChatMessage;
use crate::server::attachments;
use crate::server::errors::{session_status, ApiError, ApiResult};
use crate::server::guards::retry_after_error;
use crate::server::prompts::{compose_system_prompt_with, PromptInputs};
use crate::server::schemas::*;
use crate::server::sessions::TokenTally;
use crate::server::slash::{parse_line, SlashParseRequest};
use crate::server::state::{AppState, HARNESS_LOOP_TOOL};

pub async fn slash_parse(
    State(state): State<Arc<AppState>>,
    ValidJson(req): ValidJson<SlashParseRequest>,
) -> Json<Value> {
    let parsed = parse_line(&req.line).to_json();
    if state.audit.redactors().contains_secret_json(&parsed) || req.line.contains('•') {
        return Json(
            crate::server::slash::suggest_only(
                "Credentials belong in Settings → API Keys; command not dispatched.",
                &[],
            )
            .to_json(),
        );
    }
    Json(parsed)
}

pub async fn reload_config(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(_req): ValidJson<ConfigReloadRequest>,
) -> ApiResult<Json<Value>> {
    if user.is_none_or(|user| {
        !crate::common::authz::grants_stored(&user.role, crate::common::authz::Capability::ManageConfig)
            || user.must_change_password
    }) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "AUTH_PERMISSION_DENIED",
            "configuration reload requires an administrator account",
        ));
    }
    crate::server::config_reload::reload(state, "http")
        .await
        .map(Json)
        .map_err(|e| ApiError::from_err(StatusCode::BAD_REQUEST, &e))
}

pub async fn status(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    role: Option<axum::Extension<crate::common::authz::Role>>,
) -> Json<Value> {
    let owner = super::auth::context_owner(user.clone());
    if state.auth.is_some() && user.as_ref().is_none_or(|u| u.must_change_password) {
        return Json(
            json!({"version":crate::VERSION,"auth_enabled":true,"api_key_optional":true,"status":"login required for operational details"}),
        );
    }
    super::structured_memory::off_worker(move || {
        // An auditor learns which model it chats with, not paths, backend URL,
        // persona or memory state.
        if matches!(role, Some(axum::Extension(crate::common::authz::Role::Auditor))) {
            let model = state.current_model();
            let sessions = state.store.for_owner(&owner).list();
            return Json(json!({
                "version": crate::VERSION,
                "auth_enabled": state.auth.is_some(),
                "model": model,
                "provider": state.provider_for(&model),
                "chat_mode": "conversation",
                "soul_enabled": false,
                "memory_enabled": false,
                "chat_tools_available": false,
                "sessions": sessions.len(),
                "audit_gap": state.audit.gap_status(),
            }));
        }
        let sessions = state.store.for_owner(&owner).list();
        let total_tokens: u64 = sessions.iter().filter_map(|s| s["tokens"]["total"].as_u64()).sum();
        let settings = state.settings.lock().unwrap_or_else(|p| p.into_inner()).clone();
        // One settings snapshot, so model and saved-override notice agree.
        // An automatic fallback is an effective backend, not a saved selection.
        let model = if settings.selected_model.trim().is_empty() {
            state.backend.model.clone()
        } else {
            settings.selected_model.clone()
        };
        let cloud = state.cloud_chat.is_cloud_selection(&model);
        let model_status = model_status(&state, &owner, &model);
        let loop_limits = state.runtime_limits().loop_limits;
        Json(json!({
            "version": crate::VERSION,
            "model": model_status["model"],
            "configured_model": state.cfg.str_or("models.local_llm.model", &state.backend.model),
            "selection_overrides_config": !settings.selected_model.trim().is_empty()
                && settings.selected_model != state.cfg.str_or("models.local_llm.model", &state.backend.model).trim(),
            "provider": state.provider_for(&model),
            "model_status": model_status,
            "measuring_model_speed": !cloud && state.generation_gate.owner() == crate::server::model_limits::TUNE_OWNER,
            // Compatibility field: `security.api_key_optional` is never read (INVARIANTS.md).
            "api_key_optional": true,
            "base_url": if cloud { Value::Null } else { json!(state.backend.base_url) },
            "soul_enabled": settings.soul_enabled,
            "soul": soul_status(&state, settings.soul_enabled),
            "memory_enabled": settings.memory_enabled,
            "home": state.home.root.display().to_string(),
            "repo_root": Value::Null,
            "chat_mode": "conversation",
            "chat_tools_available": settings.web_enabled && !cloud && !state.chat_tools_unsupported(&model),
            "loop": {
                "unbounded": loop_limits.is_unbounded(),
                "max_turns": loop_limits.max_turns,
                "max_total_completion_tokens": loop_limits.max_total_completion_tokens,
                "max_failures": loop_limits.max_failures,
                "cooldown_ms": loop_limits.cooldown_ms,
            },
            "server_loop": true,
            "sessions": sessions.len(),
            "total_tokens": total_tokens,
            "audit_gap": state.audit.gap_status(),
            "layout": {
                "sessions": state.home.sessions_dir().display().to_string(),
                "skills": state.home.skills_dir().display().to_string(),
                "tools": state.home.tools_dir().display().to_string(),
                "memory": state.home.memory_dir().display().to_string(),
            },
        }))
    })
    .await
}

pub async fn spend_summary(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let path = state.spend_file.clone();
    tokio::task::spawn_blocking(move || crate::llm::spend::summarize_file(&path))
        .await
        .map(Json)
        .map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "SPEND_UNAVAILABLE",
                "spend summary could not be read",
            )
        })
}

/// Compose existing reads without importing the agentic implementation or
/// reading its records in the server. A disabled/failed child is unavailable,
/// never evidence of zero runs. Listing retains its normal reconciliation.
pub async fn analytics_summary(State(state): State<Arc<AppState>>, user: Caller) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user.clone());
    let snapshot = state.clone();
    let local = tokio::task::spawn_blocking(move || {
        let sessions = snapshot.store.for_owner(&owner).list();
        let mut days = std::collections::BTreeMap::<String, u64>::new();
        let mut unknown_dates = 0_u64;
        let mut total_tokens = 0_u64;
        for session in &sessions {
            total_tokens = total_tokens.saturating_add(session["tokens"]["total"].as_u64().unwrap_or(0));
            let date = session["created_ts"]
                .as_f64()
                .filter(|v| v.is_finite() && *v > 0.0)
                .and_then(|v| time::OffsetDateTime::from_unix_timestamp(v.floor() as i64).ok());
            if let Some(date) = date {
                *days.entry(date.date().to_string()).or_default() += 1;
            } else {
                unknown_dates += 1;
            }
        }
        json!({
            "spend":crate::llm::spend::summarize_file(&snapshot.spend_file),
            "sessions":{"sessions":sessions},
            "session_days":days.into_iter().map(|(day,count)| json!({"day":day,"count":count})).collect::<Vec<_>>(),
            "sessions_without_created_date":unknown_dates,
            "status":{"model":snapshot.current_model(),"provider":snapshot.current_provider(),"total_tokens":total_tokens},
        })
    });
    let (local, runs) = tokio::join!(local, super::agent::agent_runs(State(state)));
    let mut data = local.map_err(|_| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "ANALYTICS_UNAVAILABLE",
            "analytics snapshot could not be read",
        )
    })?;
    data["code"] = match runs {
        Ok(Json(envelope)) if envelope["ok"] == true && envelope["parsed"]["runs"].is_array() => {
            let mut code = envelope["parsed"].clone();
            let mut outcomes = std::collections::BTreeMap::<String, u64>::new();
            for run in code["runs"].as_array().expect("array checked above") {
                *outcomes
                    .entry(run["status"].as_str().unwrap_or("unknown").to_string())
                    .or_default() += 1;
            }
            code["outcomes"] = json!(outcomes);
            code
        }
        Ok(_) => json!({"error":{"code":"AGENTIC_UNAVAILABLE","message":"Retained runs could not be read."}}),
        Err(error) => json!({"error":{"code":error.code,"message":error.message}}),
    };
    Ok(Json(data))
}

pub async fn spend_predict(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<SpendPredictRequest>,
) -> ApiResult<Json<crate::llm::cloud_chat::SpendPrediction>> {
    let owner = super::auth::context_owner(user.clone());
    let model = req.model.unwrap_or_else(|| state.current_model());
    if !state.cloud_chat.is_cloud_selection(&model) {
        return Err(ApiError::bad_request(
            "SPEND_LOCAL_UNPRICED",
            "local inference is unpriced; select a cloud model to estimate its cost",
        ));
    }
    require_cloud_consent(&state, &owner, &model)?;
    let _gate = state.generation_gate.claim("chat").ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            "CHAT_BUSY",
            "a model operation is already running",
        )
    })?;
    let lease = state
        .chat_owner
        .start(&owner)
        .map_err(|e| ApiError::from_err(StatusCode::CONFLICT, &e))?;
    // Counted as it would be sent: the same redaction as the cloud turn.
    let outbound = state.audit.redactors().redact(&req.message).into_owned();
    let prediction = tokio::select! {
        biased;
        _ = lease.token.cancelled() => return Err(ApiError::new(StatusCode::BAD_GATEWAY,"WEB_CANCELLED","prediction cancelled")),
        result = state.cloud_chat.predict(&model, &outbound) => result.map_err(|e| ApiError::from_err(llm_status(&e), &e))?,
    };
    state.audit.log(
        json!({"event":"cloud_chat_prediction", "owner":super::auth::context_owner(user),
        "provider":prediction.provider, "model":prediction.model, "estimate_source":prediction.estimate_source,
        "budget_exceeded":prediction.budget_exceeded}),
    );
    Ok(Json(prediction))
}

pub async fn upload_attachments(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    req: axum::extract::Request,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    // Take the buffering permit before a single body byte is read: with the
    // route rate limit alone, one client could hold dozens of maximum-size
    // bodies in memory while the quota check waits behind the store lock.
    let Ok(permit) = state.upload_permits.clone().try_acquire_owned() else {
        return Err(attachments::upload_error(&crate::common::errors::HarnessError::new(
            "ATTACHMENT_BUSY",
            "too many attachment uploads are in flight; retry shortly",
        )));
    };
    let content_type = req
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let declared = attachments::parse_content_length(
        req.headers()
            .get(axum::http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
    )
    .map_err(|e| attachments::upload_error(&e))?;
    if let Some(n) = declared {
        if n > attachments::MAX_REQUEST_BYTES {
            return Err(attachments::upload_error(&crate::common::errors::HarnessError::new(
                "ATTACHMENT_TOO_LARGE",
                "Content-Length exceeds the attachment request limit",
            )));
        }
    }
    let limit = attachments::MAX_REQUEST_BYTES as usize;
    let recheck = req.extensions().get::<super::auth::SessionRecheck>().cloned();
    // The body read is bounded so a client that trickles or never finishes
    // its upload cannot hold the permit indefinitely.
    let bytes = tokio::time::timeout(
        state.upload_body_timeout,
        axum::body::to_bytes(req.into_body(), limit.saturating_add(1)),
    )
    .await
    .map_err(|_| {
        attachments::upload_error(&crate::common::errors::HarnessError::new(
            "ATTACHMENT_TIMEOUT",
            "request body was not received within the upload deadline",
        ))
    })?
    .map_err(|_| {
        attachments::upload_error(&crate::common::errors::HarnessError::new(
            "ATTACHMENT_TOO_LARGE",
            "request body exceeds the attachment request limit",
        ))
    })?;
    if let Some(recheck) = recheck {
        recheck.verify().await?;
    }
    attachments::check_content_length(declared, bytes.len() as u64).map_err(|e| attachments::upload_error(&e))?;
    let boundary = attachments::multipart_boundary(&content_type).map_err(|e| attachments::upload_error(&e))?;
    // Parsing, hashing, blob writes and fsync are synchronous and run under
    // the store mutex, so they go to the blocking pool rather than a Tokio
    // worker. The permit and the audit line move with the work: a client that
    // disconnects neither releases one before the store has finished nor
    // drops the other.
    let blobs = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let files = attachments::parse_multipart(&bytes, &boundary)?;
        // Re-check the account under the store lock: one deleted, disabled or
        // demoted while this body was in flight must not gain a blob.
        let owner_live = || match state.auth.as_ref() {
            Some(manager) => manager.owner_permits(&owner, crate::common::authz::Capability::ChatAttachments),
            None => owner == "local",
        };
        let stored = state.attachments.store_guarded(&owner, &files, &owner_live);
        if let Ok(blobs) = &stored {
            state.audit.log(attachments::audit_record(&owner, blobs));
        }
        stored
    })
    .await
    .map_err(|_| {
        attachments::upload_error(&crate::common::errors::HarnessError::new(
            "IO_ERROR",
            "attachment storage task failed",
        ))
    })?
    .map_err(|e| attachments::upload_error(&e))?;
    Ok(Json(json!({
        "attachments": blobs.iter().map(|b| json!({
            "id": b.id,
            "sha256": b.sha256,
            "magic_mime": b.magic_mime,
            "byte_len": b.byte_len,
        })).collect::<Vec<_>>(),
        "count": blobs.len(),
        "bytes": blobs.iter().map(|b| b.byte_len).sum::<u64>(),
    })))
}

pub async fn list_sessions(State(state): State<Arc<AppState>>, user: Caller) -> Json<Value> {
    let owner = super::auth::context_owner(user.clone());
    super::structured_memory::off_worker(move || Json(json!({"sessions": state.store.for_owner(&owner).list()}))).await
}

pub async fn create_session(
    State(state): State<Arc<AppState>>,
    user: Caller,
    ValidJson(req): ValidJson<SessionCreateRequest>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let owner = super::auth::context_owner(user.clone());
    let session = super::structured_memory::off_worker(move || {
        state
            .store
            .for_owner(&owner)
            .create(&state.current_model(), &req.title)
            .map_err(|e| ApiError::from_err(StatusCode::BAD_GATEWAY, &e))
    })
    .await?;
    Ok((StatusCode::CREATED, Json(session.summary())))
}

pub async fn clear_sessions(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<SessionClearRequest>,
) -> ApiResult<Json<Value>> {
    // Every step is synchronous and several wait on SQLite or the disk, so the
    // whole clear runs on the blocking pool. It also finishes if the client
    // disconnects part-way.
    super::structured_memory::off_worker(move || {
    let owner = super::auth::context_owner(user.clone());
    // Refuse before changing anything. The cascade applies the store's reason
    // rule (the configured length, no NUL), which is stricter than this
    // request's own and used to run only after the sessions were deleted.
    if req.delete_derived_episodes {
        if let Some(store) = state.structured_memory.as_ref() {
            store
                .validate_reason(&req.reason)
                .map_err(|e| ApiError::from_err(StatusCode::BAD_REQUEST, &e))?;
        }
    }
    crate::server::structured_memory_suggest::clear_chat_queue(&state, &owner);
    state.diag.forget(&owner);
    let _ = state.chat_owner.cancel_with(&owner, || state.abort_chat());
    let owned = state.store.for_owner(&owner);
    let deleted = owned
        .clear()
        .map_err(|e| ApiError::from_err(StatusCode::BAD_GATEWAY, &e))?;
    owned.forget_search_index();
    let mut derived_deleted = 0usize;
    let mut derived_retained = 0usize;
    // The sessions are already gone, so a cascade the store fails is reported
    // in the answer, like an incomplete attachment cleanup, not as a failed
    // clear: the remaining cleanup and the audit line still run.
    let mut derived_error: Option<String> = None;
    if req.delete_derived_episodes {
        if let Some(store) = state.structured_memory.as_ref() {
            match store.delete_unreferenced_episodes(&owner, &req.reason) {
                Ok((deleted_eps, retained)) => {
                    derived_deleted = deleted_eps;
                    derived_retained = retained;
                }
                Err(e) => {
                    state.audit.log(json!({
                        "event": "session_clear_cascade_incomplete",
                        "owner_id": owner,
                        "code": e.code,
                        "message": e.message,
                    }));
                    derived_retained = store.episode_count(&owner).unwrap_or(0);
                    derived_error = Some(e.code.to_string());
                }
            }
        }
    } else if let Some(store) = state.structured_memory.as_ref() {
        derived_retained = store.episode_count(&owner).unwrap_or(0);
    }
    // Session clear is the operator's recovery path for a full attachment
    // quota, so an incomplete blob or uploaded-notes cleanup is reported
    // rather than hidden.
    let notes_cleanup = super::notes_corpus::cleanup_owner(&state, &owner);
    let attachment_cleanup = match state.attachments.unlink_owner(&owner) {
        Ok(removed) => json!({"removed": removed}),
        Err(e) => {
            state.audit.log(json!({
                "event": "chat_attachments_cleanup_incomplete",
                "owner": owner,
                "code": e.code,
                "message": e.message,
                "details": e.details,
            }));
            json!({
                "removed": e.details.get("removed").cloned().unwrap_or(json!(0)),
                "retained": e.details.get("retained").cloned().unwrap_or(json!(0)),
                "error": e.code,
            })
        }
    };
    // The reason is required and is not kept: its length shows one was given.
    state.audit.log(json!({
        "event": "sessions_cleared",
        "owner_id": owner,
        "deleted_sessions": deleted,
        "delete_derived_episodes": req.delete_derived_episodes,
        "derived_episodes_deleted": derived_deleted,
        "derived_episodes_error": derived_error,
        "reason_chars": req.reason.trim().chars().count(),
    }));
    let mut body = json!({
        "deleted_sessions": deleted,
        "attachment_cleanup": attachment_cleanup,
        "notes_cleanup": notes_cleanup,
        "derived_episodes_deleted": derived_deleted,
        "derived_episodes_retained": derived_retained,
        "delete_derived_episodes": req.delete_derived_episodes,
        "note": if derived_error.is_some() {
            "Session history was cleared. Derived episodes could not be deleted and remain; clear again with delete_derived_episodes to retry. Facts and proposals are never cleared here."
        } else if req.delete_derived_episodes {
            "Session history was cleared. This owner's unreferenced derived episodes were deleted. Facts, proposals, and episodes referenced by pending proposals were kept."
        } else {
            "Session history was cleared. Derived structured-memory episodes remain unless delete_derived_episodes is confirmed. Facts and proposals are never cleared here."
        }
    });
    if let Some(code) = derived_error {
        body["derived_episodes_error"] = json!(code);
    }
    Ok(Json(body))
    })
    .await
}

pub async fn get_session(
    State(state): State<Arc<AppState>>,
    user: Caller,
    Path(session_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user.clone());
    let read_owner = owner.clone();
    let read_state = Arc::clone(&state);
    // The session read and the attachment lookup both block (the store mutex
    // is held across an upload's fsyncs): one hop off the async workers.
    let (session, live_attachment_pins, messages) = super::structured_memory::off_worker(move || {
        let session = read_state.store.for_owner(&read_owner).get(&session_id)?;
        let pinned = session.pinned_ids_for(&read_owner);
        let live_blobs = read_state.attachments.owned_blobs(&read_owner, &pinned);
        let live = pinned.iter().filter(|id| live_blobs.contains_key(*id)).count();
        let historical =
            crate::server::compaction::historical_note::HistoricalNote::from_session(&session, &read_owner, || {
                read_state.web.policy().ok()
            });
        let mut messages = Vec::with_capacity(session.messages.len());
        let slot = crate::server::compaction::summary_slot(&session.messages);
        let mut previous = None;
        for (index, message) in session.messages.iter().enumerate() {
            let mut item = json!({"role": message.role, "content": message.text, "ts": message.ts});
            if slot.is_some_and(|i| index > i) && message.role == "assistant" {
                if let Some(excerpt) =
                    previous.and_then(|q| historical.as_ref()?.for_reply(q, &message.text, &session.goal))
                {
                    item["historical_source_note"] = json!(excerpt);
                }
            }
            previous = (message.role == "user").then_some(message.text.as_str());
            messages.push(item);
        }
        Ok::<_, crate::common::errors::HarnessError>((session, live, messages))
    })
    .await
    .map_err(|e| ApiError::from_err(session_status(&e), &e))?;
    let mut out = session.summary();
    out["messages"] = json!(messages);
    out["prompt_history"] = json!(session.prompt_history);
    out["goal"] = json!(session.goal);
    out["goal_web_mode"] = json!(session.goal_web_mode);
    out["style"] = json!(session.style);
    out["web_sources"] = json!(session.web_sources);
    out["live_attachment_pins"] = json!(live_attachment_pins);
    Ok(Json(out))
}

pub async fn clear_attachment_pins(
    State(state): State<Arc<AppState>>,
    user: Caller,
    Path(session_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    // The session reads and the write run on the blocking pool, holding the
    // gate there, so a dropped request cannot free it before the clear lands.
    super::structured_memory::off_worker(move || {
        state
            .store
            .for_owner(&owner)
            .get(&session_id)
            .map_err(|e| ApiError::from_err(session_status(&e), &e))?;
        // A completing turn must not re-pin attachments after this response.
        let _gate = state.generation_gate.claim("attachment_unpin").ok_or_else(|| {
            ApiError::new(
                StatusCode::CONFLICT,
                "CHAT_BUSY",
                "stop the active turn before /session unpin",
            )
        })?;
        let removed = state
            .store
            .for_owner(&owner)
            .clear_attachment_pins(&session_id)
            .map_err(|e| ApiError::from_err(session_status(&e), &e))?;
        state
            .audit
            .log(json!({"event": "chat_attachment_pins_cleared", "session_id": session_id, "removed": removed}));
        Ok(Json(json!({"removed": removed, "blobs_retained": true})))
    })
    .await
}

/// Saves one submitted prompt for ArrowUp recall in this session,
/// whatever happened to it. `/api` values and URL userinfo are dropped here as
/// well as in the console (`sessions::redacted_prompt`).
pub async fn record_prompt(
    State(state): State<Arc<AppState>>,
    user: Caller,
    Path(session_id): Path<String>,
    ValidJson(req): ValidJson<PromptHistoryRequest>,
) -> ApiResult<Json<Value>> {
    if state
        .audit
        .redactors()
        .contains_secret(&crate::server::sessions::redacted_prompt(&req.text))
    {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "PROMPT_HISTORY_REJECTED",
            "credentials cannot be saved in prompt recall",
        ));
    }
    let owner = super::auth::context_owner(user);
    super::structured_memory::off_worker(move || {
        state
            .store
            .for_owner(&owner)
            .record_prompt(&session_id, &req.text)
            .map_err(|e| ApiError::from_err(session_status(&e), &e))
    })
    .await?;
    Ok(Json(json!({"recorded": true})))
}

pub async fn rename_session(
    State(state): State<Arc<AppState>>,
    user: Caller,
    Path(session_id): Path<String>,
    ValidJson(req): ValidJson<RenameRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user.clone());
    let session = super::structured_memory::off_worker(move || {
        state
            .store
            .for_owner(&owner)
            .rename(&session_id, Some(&req.title), None)
            .map_err(|e| ApiError::from_err(session_status(&e), &e))
    })
    .await?;
    Ok(Json(session.summary()))
}

pub async fn session_goal(
    State(state): State<Arc<AppState>>,
    user: Caller,
    Path(session_id): Path<String>,
    ValidJson(req): ValidJson<GoalRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user.clone());
    let web_mode = req.web_mode.unwrap_or(state.runtime_limits().web.goal_web_default);
    let session = super::structured_memory::off_worker(move || {
        state
            .store
            .for_owner(&owner)
            .set_goal(&session_id, &req.goal, web_mode)
            .map_err(|e| ApiError::from_err(session_status(&e), &e))
    })
    .await?;
    let mut out = session.summary();
    out["goal"] = json!(session.goal);
    out["goal_web_mode"] = json!(session.goal_web_mode);
    Ok(Json(out))
}

fn soul_status(state: &AppState, enabled: bool) -> Value {
    json!(crate::server::prompts::load_text(
        &state.home.root,
        std::path::Path::new("soul.md"),
        enabled,
        crate::server::prompts::effective_soul_max_chars(&state.cfg)
    ))
}

/// `soul_status` reads `soul.md`: off the async workers.
pub async fn soul_state(State(state): State<Arc<AppState>>) -> Json<Value> {
    super::structured_memory::off_worker(move || {
        let enabled = state.settings.lock().unwrap_or_else(|p| p.into_inner()).soul_enabled;
        Json(soul_status(&state, enabled))
    })
    .await
}

pub async fn soul_toggle(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<ToggleRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    // The persona is shared by every account: audited with who switched it.
    let event = json!({"event": "soul.enabled_set", "owner": owner, "enabled": req.enabled});
    let snapshot = super::panels::commit_setting(&state, event, move |s| s.soul_enabled = req.enabled).await?;
    Ok(super::structured_memory::off_worker(move || Json(soul_status(&state, snapshot.soul_enabled))).await)
}

/// An Ollama cloud tag selected as a local model: refused, because Ollama
/// would forward the local prompt to ollama.com (`ollama::cloud_tag`).
pub(super) fn ollama_cloud_refusal() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "MODEL_SELECTION_REJECTED",
        "Ollama cloud models (a :cloud or -cloud tag) send the prompt to ollama.com; local chat keeps prompts on this machine. Use a cloud provider through /model for cloud chat.",
    )
}

/// An Ollama model whose `/api/show` names a remote host (an alias such as a
/// Modelfile `FROM glm-4.6:cloud`), or whose show cannot be read, is refused
/// for local use like a cloud tag. A non-Ollama backend has no `/api/show`.
pub(super) async fn refuse_remote_ollama(state: &AppState, model: &str) -> ApiResult<()> {
    if state.backend.provider != "ollama" {
        return Ok(());
    }
    let refused = |e: &crate::common::errors::HarnessError| ApiError::from_err(StatusCode::UNPROCESSABLE_ENTITY, e);
    let native = crate::llm::ollama::native_base_url(&state.backend.base_url).ok_or_else(|| {
        refused(&crate::common::errors::HarnessError::new(
            crate::llm::ollama::MODEL_SELECTION_REJECTED,
            "the Ollama backend is not a loopback Ollama origin, so the model cannot be confirmed local",
        ))
    })?;
    let limits = crate::llm::inventory::InventoryLimits::from_config(&state.cfg).map_err(|e| refused(&e))?;
    crate::llm::ollama::refuse_remote_model(&native, model, limits, &state.backend.api_key)
        .await
        .map_err(|e| refused(&e))
}

pub async fn model_select(
    State(state): State<Arc<AppState>>,
    user: Caller,
    ValidJson(req): ValidJson<ModelSelectRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    let selected = req.model.trim();
    if state.audit.redactors().contains_secret(selected) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "MODEL_SELECTION_REJECTED",
            "credentials are not model names; use Settings → API Keys",
        ));
    }
    let cloud = state.cloud_chat.selection_status(selected);
    if cloud.is_none() && crate::llm::ollama::cloud_tag(selected) {
        return Err(ollama_cloud_refusal());
    }
    let mut from_provider = state.current_provider();
    let model = cloud
        .as_ref()
        .and_then(|c| c["model"].as_str())
        .unwrap_or(if selected.eq_ignore_ascii_case("local") {
            &state.backend.model
        } else {
            selected
        })
        .to_string();
    let to_provider = cloud
        .as_ref()
        .and_then(|c| c["provider"].as_str())
        .unwrap_or(&state.backend.provider)
        .to_string();
    if cloud.is_none() {
        refuse_remote_ollama(&state, &model).await?;
    }
    // The settings save is fsync'd: run it, with the checks and publication it
    // orders, off the async workers. As in `panels::commit_setting`,
    // `settings_save` orders it against other writers and the settings lock is
    // held only to copy and to publish, so readers never wait for the write.
    // Its audit line and its tune follow in the same closure: a client that
    // disconnects drops the handler, not the selection.
    let tuning = {
        let (state, owner, cloud) = (Arc::clone(&state), owner.clone(), cloud.clone());
        let (selected, model, to_provider, confirm) =
            (selected.to_string(), model.clone(), to_provider.clone(), req.confirm);
        super::structured_memory::off_worker(move || -> ApiResult<&'static str> {
            let selected = selected.as_str();
            let result = (|| -> ApiResult<()> {
                if cloud.is_some() {
                    check_cloud_ready(&state, selected)?;
                    if !confirm {
                        require_cloud_consent(&state, &owner, selected)?;
                    }
                }
                state
                    .chat_owner
                    .cancel_with(&owner, || state.abort_chat())
                    .map_err(chat_lock_refusal(
                        StatusCode::CONFLICT,
                        "change the model after it finishes",
                    ))?;
                let _order = state.settings_save.lock().unwrap_or_else(|p| p.into_inner());
                let mut snapshot = state.settings.lock().unwrap_or_else(|p| p.into_inner()).clone();
                from_provider = state.provider_for(&snapshot.selected_model);
                snapshot.selected_model = if selected.eq_ignore_ascii_case("local") {
                    String::new()
                } else if cloud.is_some() {
                    // Persist provider identity, so changing its model ID cannot turn a saved cloud selection into a local tag.
                    to_provider.clone()
                } else {
                    model.clone()
                };
                snapshot.selected_model_config = Some(
                    state
                        .cfg
                        .str_or("models.local_llm.model", &state.backend.model)
                        .trim()
                        .to_string(),
                );
                snapshot
                    .save(&state.home)
                    .map_err(|e| ApiError::from_err(StatusCode::BAD_GATEWAY, &e))?;
                // Published with its consent change under one settings lock, as
                // before: no reader sees the new selection without its consent.
                let mut live = state.settings.lock().unwrap_or_else(|p| p.into_inner());
                *live = snapshot;
                let mut consents = state.cloud_consents.lock().unwrap_or_else(|p| p.into_inner());
                if cloud.is_some() {
                    consents.insert((owner.clone(), to_provider.clone()));
                } else {
                    consents.retain(|(account, _)| account != &owner);
                }
                state.set_tuning(None);
                Ok(())
            })();
            state.audit.log(
                json!({"event":"model_switched","owner":owner,"from_provider":from_provider,"to_provider":to_provider,
                "model":model,"cloud":cloud.is_some(),"tuning_profile":cloud.as_ref().map(|c| &c["tuning_profile"]),
                "result":if result.is_ok() {"selected"} else {"refused"}}),
            );
            result?;
            Ok(if cloud.is_some() {
                "profile"
            } else if state.cfg.flag_is_true("models.local_llm.auto_tune") {
                // tune() also clears stale limits for a cloud selection, but measures
                // (and loads) only a local Ollama model.
                tokio::spawn(crate::server::model_limits::tune(state.clone(), model.clone()));
                if state.cloud_chat.is_cloud_selection(&model) || state.backend.provider != "ollama" {
                    "skipped"
                } else {
                    "pending"
                }
            } else {
                "off"
            })
        })
        .await?
    };
    Ok(Json(json!({"model": model, "provider": to_provider, "tuning": tuning,
            "egress_notice":cloud.as_ref().map(|c| format!("Only your newly typed message leaves this machine for {}.",c["egress_host"].as_str().unwrap_or(""))),
            "model_status":model_status(&state, &owner, if cloud.is_some() {&to_provider} else {&model})})))
}

fn cloud_presence(state: &AppState, cloud: &Value) -> Value {
    crate::server::env_keys::active_presence(
        cloud["key_name"].as_str().unwrap_or(""),
        &state.key_file_sources,
        !state.cfg.flag_is_true("security.allow_plaintext_key_file"),
    )
}

fn check_cloud_ready(state: &AppState, model: &str) -> ApiResult<()> {
    state
        .cloud_chat
        .check_selection(model)
        .map_err(|e| ApiError::from_err(StatusCode::CONFLICT, &e))?;
    let cloud = state
        .cloud_chat
        .selection_status(model)
        .expect("configured cloud selection");
    if cloud_presence(state, &cloud)["active_configured"] != true {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "MODEL_PROVIDER_NOT_READY",
            format!(
                "{} is not active; save it in Settings → API Keys and restart; selection unchanged",
                cloud["key_name"].as_str().unwrap_or("provider key")
            ),
        ));
    }
    Ok(())
}

fn require_cloud_consent(state: &AppState, owner: &str, model: &str) -> ApiResult<()> {
    check_cloud_ready(state, model)?;
    let cloud = state
        .cloud_chat
        .selection_status(model)
        .expect("configured cloud selection");
    let provider = cloud["provider"].as_str().unwrap_or("");
    if !state
        .cloud_consents
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains(&(owner.to_string(), provider.to_string()))
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "CLOUD_CHAT_CONFIRM_REQUIRED",
            format!(
                "Only your newly typed message leaves this machine for {}. Confirm /model use {provider} first.",
                cloud["egress_host"].as_str().unwrap_or("")
            ),
        )
        .details(json!({"provider":provider,"egress_host":cloud["egress_host"]})));
    }
    Ok(())
}

fn model_status(state: &AppState, owner: &str, model: &str) -> Value {
    if let Some(mut cloud) = state.cloud_chat.selection_status(model) {
        cloud["key"] = cloud_presence(state, &cloud);
        cloud["key_present"] = json!(cloud["key"]["active_configured"] == true && cloud["key_present"] == true);
        cloud["consent_required"] = json!(!state
            .cloud_consents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&(owner.to_string(), state.provider_for(model))));
        return cloud;
    }
    let tuning = state.tuning_for(model);
    let source = |key: &str, tuned: bool| {
        if tuned {
            "profile"
        } else if state.cfg.get(key).is_some() {
            "config"
        } else {
            "default"
        }
    };
    json!({"model":model,"provider":state.provider_for(model),"cloud":false,"key_present":null,
        "tuning_profile":{"context_window":tuning.as_ref().map(|t| t.window),"max_output_tokens":state.chat_max_tokens(model),
            "temperature":state.cfg.limit_f64("models.local_llm.temperature"),"timeout_sec":state.chat_timeout_sec(model),
            "count_timeout_sec":null,"tool_support":!state.chat_tools_unsupported(model),"rpm":null,
            "sources":{"model":"config","context_window":if tuning.is_some() {"profile"} else {"default"},
                "max_output_tokens":source("models.local_llm.max_tokens", tuning.as_ref().is_some_and(|t| t.max_tokens <= state.cfg.u64_or("models.local_llm.max_tokens", super::super::compaction::DEFAULT_REPLY_TOKENS))),
                "temperature":source("models.local_llm.temperature",false),
                "timeout_sec":source("models.local_llm.timeout_sec",tuning.as_ref().is_some_and(|t| t.timeout_sec.is_some())),"count_timeout_sec":"default","tool_support":if tuning.is_some() {"profile"} else {"default"},"rpm":"default"}}})
}

/// One turn's compaction: what was kept and summarized, for persistence,
/// audit and the response.
struct Compaction {
    keep: usize,
    before: usize,
    after: usize,
    summarized: usize,
    projected: u64,
    compacted_projected: u64,
    threshold: u64,
    summary: String,
    omitted_turns: usize,
    clipped_turns: usize,
    repairs: crate::server::compaction::RepairCounts,
}

/// Prior user/assistant turns for the next prompt, as the model receives
/// them: a stored compaction summary is rendered as a labeled harness note
/// ([`crate::server::compaction::prompt_messages`]). Compaction owns overflow.
/// The persist cap is `MAX_MESSAGES`. There is no 20-turn or 8000-char clip.
pub fn prompt_history(messages: &[crate::server::sessions::Message]) -> Vec<ChatMessage> {
    crate::server::compaction::prompt_messages(messages)
}

fn loop_error(code: &str, message: &str) -> ApiError {
    ApiError::bad_request(code, message)
}

type DeliveryCheck = Arc<dyn Fn() -> bool + Send + Sync>;

pub(crate) enum ChatTurn<'a> {
    Http(DeliveryCheck),
    Loop(LoopTurn<'a>),
}

fn withheld() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "AUTH_REQUIRED",
        "the sign-in or account changed during this turn; the exchange was saved but the reply is withheld",
    )
}

fn chat_error(error: ApiError) -> Value {
    json!({"type":"error","status":error.status.as_u16(),"error":error.body(),"headers":error.headers})
}

pub async fn chat(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    headers: HeaderMap,
    ValidJson(req): ValidJson<ChatRequest>,
) -> Response {
    let streaming = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|part| part.trim() == "text/event-stream"));
    // Per sign-in: a single logout or idle expiry does not change the
    // account-wide revocation counter.
    let live: DeliveryCheck =
        super::auth::sign_in_permits(&state, user.clone(), &headers, crate::common::authz::Capability::Chat);
    if !streaming {
        return chat_inner(state, peer, user, req, None, ChatTurn::Http(live))
            .await
            .into_response();
    }
    let (sender, receiver) = tokio::sync::mpsc::channel::<Value>(16);
    let turn = ChatTurn::Http(live.clone());
    let delivery_state = state.clone();
    let task = tokio::spawn(async move {
        let result = chat_inner(state, peer, user, req, Some(&sender), turn).await;
        let event = match result {
            Ok(Json(data)) => json!({"type":"done","data":data}),
            Err(error) => chat_error(error),
        };
        let _ = sender.send(event).await;
    });
    super::map_sse_from_channel(receiver, task, move |event| {
        if event["type"] == "error" || live() {
            Some(event)
        } else if event["type"] == "done" {
            delivery_state.audit.log(json!({"event":"chat_reply_withheld","session_id":event["data"]["session_id"],"reason":"account_revoked"}));
            Some(chat_error(withheld()))
        } else {
            None
        }
    })
}

/// A restricted chat policy (`ChatPolicy::LOCAL_ONLY`, today the
/// `auditor` surface) chats with the selected local model only: no
/// cloud, loop, model override, attachments or memory selection. Context the
/// account owned under an earlier role is withheld in `chat_inner`, not
/// merely unreachable.
fn refuse_restricted_chat_extras(
    req: &ChatRequest,
    current_model: &str,
    cloud_selected: bool,
    policy: &crate::common::authz::ChatPolicy,
) -> ApiResult<()> {
    let model_override = req
        .model
        .as_deref()
        .is_some_and(|m| !m.trim().is_empty() && m != current_model);
    if (!policy.cloud && cloud_selected)
        || (!policy.loops && req.loop_turn)
        || (!policy.model_choice && model_override)
        || (!policy.attachments && !req.attachment_ids.is_empty())
        || (!policy.memory && (req.retrieve || req.retrieve_query.is_some() || req.selected_facts.is_some()))
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "AUTH_PERMISSION_DENIED",
            "auditor chat is local-only, without loops, model selection, attachments or memory",
        ));
    }
    Ok(())
}

/// How long a chat turn waits for a preempted memory suggestion to release the
/// local model. Preemption aborts the suggestion's HTTP call, so the release
/// normally takes milliseconds; the bound only covers a stalled store write.
const SUGGESTION_YIELD_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// What a generation-gate owner is doing, in the operator's words.
pub(super) fn busy_label(owner: &str) -> &str {
    match owner {
        "chat" => "a chat turn",
        "browser" => "a browser task",
        "attachment_unpin" => "an attachment change",
        "consolidation" => "memory consolidation",
        "web_research" => "web research",
        "agent" => "a coding run",
        crate::server::structured_memory_suggest::GATE_OWNER => "a memory suggestion",
        crate::server::model_limits::TUNE_OWNER => "a model speed measurement",
        other => other,
    }
}

/// The owner's pins whose blobs are still live. The store lock and manifest
/// read block, and an upload holds that lock across its fsyncs, so the lookup
/// runs off the async workers.
pub(super) async fn live_pins(state: &Arc<AppState>, owner: &str, pinned: Vec<String>) -> Vec<String> {
    if pinned.is_empty() {
        return pinned;
    }
    let (state, owner) = (Arc::clone(state), owner.to_string());
    super::structured_memory::off_worker(move || {
        let live = state.attachments.owned_blobs(&owner, &pinned);
        pinned.into_iter().filter(|id| live.contains_key(id)).collect()
    })
    .await
}

/// What a server-run `/loop` turn hands `chat_inner`: the goal the run
/// started with, its account's sign-in revocation count as read with the
/// authority check before this turn (`None` without accounts), and the run's
/// stop token. `/loop stop` ends the turn through `stop`, which only this
/// run's turns hold, so it can never cancel another turn that holds the
/// shared chat lease (#1225).
pub(crate) struct LoopTurn<'a> {
    pub goal: &'a str,
    pub sign_ins: Option<u64>,
    pub web_synthesis: bool,
    pub revision_started: bool,
    /// Remaining aggregate completion budget for the optional post-GOAL_DONE revision turn.
    pub revision_completion_cap: Option<u64>,
    pub stop: &'a tokio_util::sync::CancellationToken,
}

/// A provider may report a partial completion count on failure; a multi-call
/// turn can supply a more complete subtotal. A pre-inference refusal costs zero.
fn known_error_completion(error: &ApiError) -> u64 {
    error.details["known_completion_tokens"]
        .as_u64()
        .or_else(|| error.details["completion_tokens"].as_u64())
        .unwrap_or(0)
}

pub(crate) fn turn_completion(result: &ApiResult<Json<Value>>) -> u64 {
    match result {
        Ok(Json(reply)) => reply["known_completion_tokens"].as_u64().unwrap_or(0),
        Err(error) => known_error_completion(error),
    }
}

pub(crate) async fn chat_inner(
    state: Arc<AppState>,
    peer: SocketAddr,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    req: ChatRequest,
    output: Option<&tokio::sync::mpsc::Sender<Value>>,
    turn: ChatTurn<'_>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user.clone());
    let (loop_turn, authorized) = match turn {
        ChatTurn::Http(live) => (None, live),
        ChatTurn::Loop(turn) => {
            let (auth, account, stamp) = (state.auth.clone(), user.clone(), turn.sign_ins);
            let live: DeliveryCheck = Arc::new(move || {
                auth.as_ref().is_none_or(|mgr| {
                    account
                        .as_ref()
                        .is_some_and(|user| mgr.account_unchanged(&user.0, stamp))
                })
            });
            (Some(turn), live)
        }
    };
    // What the account's sign-in revocation count is as this turn begins. A
    // server-run loop turn has no requesting sign-in: the loop read the count
    // with its authority check before the turn, so a role or password change
    // during the model wait still withholds the reply (it used to pass `None`,
    // which checked only disable and deletion).
    let expected_loop_goal = loop_turn.as_ref().map(|turn| turn.goal);
    let sign_ins = match (state.auth.as_ref(), user.as_ref(), &loop_turn) {
        (_, _, Some(turn)) => turn.sign_ins,
        (Some(auth), Some(user), None) => Some(auth.sign_in_revocations(&user.0.username)),
        _ => None,
    };
    if req.loop_turn && req.session_id.as_deref().unwrap_or("").is_empty() {
        return Err(loop_error(
            "LOOP_REQUIRES_SESSION",
            "loop turns require an existing session",
        ));
    }
    // The role's refusal reads only the request, so it runs before a session
    // is created: a refused turn leaves no file behind.
    let model = req
        .model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| state.current_model());
    let cloud_selected = state.cloud_chat.is_cloud_selection(&model);
    if !cloud_selected && crate::llm::ollama::cloud_tag(&model) {
        return Err(ollama_cloud_refusal());
    }
    let chat_policy = crate::common::authz::ChatPolicy::for_user(user.as_ref().map(|u| &u.0));
    refuse_restricted_chat_extras(&req, &state.current_model(), cloud_selected, &chat_policy)?;
    // A cloud turn's request-only refusals also run here, in the order the turn
    // reports them (attachments sent with it, a staged /diag excerpt, then
    // consent): a refused turn creates no session, takes no chat lease and
    // preempts no suggestion. The checks below still cover pinned files and
    // state changed meanwhile. A cloud surface never consumes the excerpt.
    // A loop turn skips this block: its CLOUD_CHAT_LOOP refusal below comes
    // first, in its original place after the session read.
    if cloud_selected && !req.loop_turn {
        crate::server::retrieval::refuse_forbidden_attachments(
            crate::server::retrieval::RetrievalSurface::CloudChat,
            &req.attachment_ids,
            &[],
        )
        .map_err(|e| attachments::upload_error(&e))?;
        super::diag::excerpt_for_turn(
            &state,
            user.as_ref().map(|u| &u.0),
            &owner,
            req.session_id.as_deref().unwrap_or_default(),
            crate::server::diag_reader::Surface::CloudChat,
        )?;
        require_cloud_consent(&state, &owner, &model)?;
    }
    let busy = |busy_owner: &str, session_id: Option<&str>| {
        let mut details = json!({"session_id": session_id, "timeout_sec": state.chat_timeout_sec(&model) as u64});
        let message = if busy_owner == "chat" {
            details["cancel"] = json!("/api/chat/cancel");
            "a local model turn is already running".to_string()
        } else {
            details["busy"] = json!(busy_owner);
            format!(
                "the local model is busy with {}; try again when it finishes",
                busy_label(busy_owner)
            )
        };
        state.audit.log(json!({
            "event": "chat_busy",
            "session_id": session_id,
            "owner": busy_owner,
        }));
        ApiError::new(StatusCode::CONFLICT, "CHAT_BUSY", message).details(details)
    };
    let new_session = req.session_id.as_deref().unwrap_or("").is_empty();
    // A refused new chat leaves no session file. The claim below still decides:
    // a turn that starts in between is refused there.
    let holder = state.generation_gate.owner();
    if new_session && !holder.is_empty() && holder != crate::server::structured_memory_suggest::GATE_OWNER {
        return Err(busy(&holder, None));
    }
    // Reading or creating the session file stays off the async worker.
    let session = {
        let (state, owner) = (state.clone(), owner.clone());
        let id = req.session_id.clone().filter(|s| !s.is_empty());
        super::structured_memory::off_worker(move || match id {
            Some(id) => state
                .store
                .for_owner(&owner)
                .get(&id)
                .map_err(|e| ApiError::from_err(session_status(&e), &e)),
            None => state
                .store
                .for_owner(&owner)
                .create(&state.current_model(), "")
                .map_err(|e| ApiError::from_err(StatusCode::BAD_GATEWAY, &e)),
        })
        .await?
    };
    // Any refusal from here on would leave that new session empty.
    let mut unanswered = UnansweredSession {
        state: state.clone(),
        owner: owner.clone(),
        created: new_session.then(|| session.clone()),
    };
    // Validate the same snapshot used below for system context, not a separate load.
    if expected_loop_goal.is_some_and(|goal| goal != session.goal) {
        return Err(loop_error(
            "LOOP_GOAL_CHANGED",
            "session goal changed; start a new loop for the current goal",
        ));
    }
    if cloud_selected && req.loop_turn {
        return Err(loop_error(
            "CLOUD_CHAT_LOOP",
            "cloud chat is unavailable for /loop turns",
        ));
    }
    let settings = state.settings.lock().unwrap_or_else(|p| p.into_inner()).clone();
    // Web tools need web on and a model that can take them (auto_tune may have
    // found it declares none, or that no web-chat prompt fits its window).
    let chat_web_mode = if !chat_policy.web {
        crate::server::sessions::GoalWebMode::Off
    } else {
        session.chat_web_mode(settings.web_enabled && !state.chat_tools_unsupported(&model))
    };
    // #772 (from #941): under `web.tool_offer: when_asked` a typed turn with no
    // goal is offered web tools only when it could use them; a gated turn gets
    // no other tools in their place.
    let offer_gated = chat_web_mode.enabled()
        && state.web.limits.tool_offer == crate::server::web_select::ToolOffer::WhenAsked
        && !req.loop_turn
        && session.goal.trim().is_empty()
        && !crate::server::web_select::could_use_web(&req.message);
    let web_synthesis = loop_turn.as_ref().is_some_and(|turn| turn.web_synthesis);
    // Keep the evidence restore and live permission checks for synthesis,
    // even though its prompt and request offer no web tools.
    let web_turn = chat_web_mode.enabled() && !offer_gated;
    let revision_completion_cap = loop_turn.as_ref().and_then(|turn| turn.revision_completion_cap);
    let revision_started = loop_turn.as_ref().is_some_and(|turn| turn.revision_started);
    if (revision_completion_cap.is_some() || revision_started) && !web_turn {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "WEB_CANCELLED",
            "web revision synthesis is no longer available for this goal",
        ));
    }
    let chat_web_mode = if offer_gated || web_synthesis {
        crate::server::sessions::GoalWebMode::Off
    } else {
        chat_web_mode
    };
    let chat_tools = chat_web_mode.enabled();
    // The read-only log-investigation tools attach to the plain local-chat
    // arm only: never a cloud, /loop or web-tool turn, and only for a role
    // holding InvestigateLogs while the operator opted in with the literal
    // `diagnostics.model_tool: true` (#965). Like the `/diag` routes, the
    // tools need an account: with accounts off `/diag` refuses
    // (`DIAG_REFUSED`), so its tools are not offered either.
    let diag_tools = !cloud_selected
        && !req.loop_turn
        && !chat_tools
        && !offer_gated
        && state.diag.config.logs_enabled
        && state.diag.config.model_tool
        // A model auto_tune found declares no tools gets a plain turn, as the
        // web-tool arm above does (#1035 review).
        && !state.chat_tools_unsupported(&model)
        && user.as_ref().is_some_and(|u| {
            crate::common::authz::grants_stored(&u.0.role, crate::common::authz::Capability::InvestigateLogs)
        });
    // Decided from the account on this request: a server-run loop reloads it
    // before every turn, so a demoted account loses the grant on its next turn.
    let result_reads = super::auth::may_read_search_results(&state, user.as_deref());
    let selected_skills = if cloud_selected || !chat_policy.skills {
        Vec::new()
    } else {
        // Each selected skill is a file read: off the async worker.
        let (state, ids) = (state.clone(), session.selected_skills.clone());
        super::structured_memory::off_worker(move || super::skills::resolve(&state, &ids)).await?
    };

    let sized_tuned = state.tuning_for(&model).is_some();
    // A tuned model's caps follow the window Ollama reports right now, read
    // fresh before they are computed (a no-op for an untuned model).
    if !cloud_selected {
        state.verify_window(&model).await;
    }
    let live = state.runtime_limits();
    let mut web = state.web.clone();
    web.limits = state.model_web_limits(&model, live.web.clone());
    let _loop_claim = if req.loop_turn {
        if session.goal.trim().is_empty() {
            return Err(loop_error("LOOP_REQUIRES_GOAL", "set a /goal before /loop"));
        }
        let ip = peer.ip().to_string();
        if !state
            .loop_rate_limiter
            .allow_with_limits(&ip, live.loop_rate.max_requests, live.loop_rate.window_seconds)
        {
            return Err(retry_after_error(
                &state.loop_rate_limiter,
                &live.loop_rate,
                &ip,
                "LOOP_RATE_LIMIT",
                "loop rate limit exceeded",
            ));
        }
        let Some(claim) = state.claim_loop_inflight(&session.session_id) else {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "LOOP_IN_FLIGHT",
                "a loop turn is already in flight for this session",
            )
            .details(json!({"session_id": session.session_id})));
        };
        assert_allowed(
            HARNESS_LOOP_TOOL,
            std::slice::from_ref(&session.session_id),
            &state.loop_tool_allowlist(),
            &state.audit,
        )
        .map_err(|e| ApiError::from_err(StatusCode::FORBIDDEN, &e))?;
        Some(claim)
    } else {
        None
    };
    let account_live = || {
        authorized().then_some(()).ok_or_else(|| {
            crate::common::errors::HarnessError::new(CHAT_ACCOUNT_CHANGED, "the account changed during this turn")
        })
    };
    // A role change can cancel the turn while inference is still running
    // or after the exchange was handed to the writer. Do not claim a rollback.
    let account_changed = |web: bool| {
        state.audit.log(json!({"event":"chat_reply_withheld","owner_id":owner,
            "session_id":session.session_id,"reason":"account_changed","web":web}));
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "AUTH_REQUIRED",
            "the sign-in or account changed during this turn. The reply is withheld. Any saved exchange remains in the owner's history.",
        )
    };
    // An account change stops the owner's turn (`auth::stop_owner_work`).
    let cancelled = || match account_live() {
        Err(_) => account_changed(false),
        Ok(()) => ApiError::new(StatusCode::BAD_GATEWAY, "WEB_CANCELLED", "chat cancelled"),
    };
    // Register the turn before waiting for the model, so /api/chat/cancel reaches
    // it while a preempted suggestion is still letting go. The lease is held by
    // one turn at a time, like the generation gate.
    let Ok(chat_owner) = state.chat_owner.start(&owner) else {
        return Err(busy("chat", Some(&session.session_id)));
    };
    // What ends this turn early: `/api/chat/cancel` or an account change
    // through the lease, and for a server-run loop turn its run's stop.
    let run_stop = loop_turn.as_ref().map(|turn| turn.stop);
    let turn_cancelled = || async {
        match run_stop {
            Some(stop) => tokio::select! {
                _ = chat_owner.token.cancelled() => {}
                _ = stop.cancelled() => {}
            },
            None => chat_owner.token.cancelled().await,
        }
    };
    // A best-effort memory suggestion yields to the operator's turn: it is
    // stopped and requeued, and this turn takes the model once it lets go.
    let claimed = tokio::select! {
        biased;
        _ = turn_cancelled() => return Err(cancelled()),
        claimed = state.generation_gate.claim_preempting(
            "chat",
            crate::server::structured_memory_suggest::GATE_OWNER,
            SUGGESTION_YIELD_WAIT,
            || {
                crate::server::structured_memory_suggest::preempt(&state);
            },
        ) => claimed,
    };
    let gate = match claimed {
        Ok(gate) => gate,
        Err(busy_owner) => {
            return Err(busy(&busy_owner, Some(&session.session_id)));
        }
    };
    // With the gate held, wake a tuned model whose keep_alive expired, so this
    // turn is sized for the window it will serve, not the 32768 defaults. A
    // cold load can take the whole warmup timeout, so /api/chat/cancel ends it.
    let loaded = tokio::select! {
        biased;
        _ = turn_cancelled() => return Err(cancelled()),
        loaded = async {
            if cloud_selected {
                Ok(false)
            } else {
                state.load_if_absent(&model, 0).await
            }
        } => loaded,
    };
    let loaded = loaded.map_err(|e| ApiError::from_err(llm_status(&e), &e))?;
    if loaded {
        web.limits = state.model_web_limits(&model, live.web.clone());
    }

    let mut summary_completion_tokens = 0u64;
    let spend_source = if req.loop_turn { "loop" } else { "chat" };
    // Cancellation can drop inference or post-response work; retain completed usage.
    let local_usage = std::sync::Mutex::new(crate::server::chat_web::UsageSnapshot::default());
    let mut failed_model = None;
    let _pending_spend = PendingLocalSpend {
        state: &state,
        usage: &local_usage,
        model: &model,
        source: spend_source,
    };
    let result = tokio::select! {
        biased;
        _ = turn_cancelled() => {
            let usage = local_usage.lock().unwrap();
            Err(cancelled().details(json!({"known_completion_tokens": usage.known_completion_tokens})))
        },
        result = async {
    let surface = if cloud_selected {
        crate::server::retrieval::RetrievalSurface::CloudChat
    } else if req.loop_turn {
        crate::server::retrieval::RetrievalSurface::Loop
    } else {
        crate::server::retrieval::RetrievalSurface::LocalChat
    };
    let live_pins: Vec<String> = if !chat_policy.attachments {
        Vec::new()
    } else {
        live_pins(&state, &owner, session.pinned_ids_for(&owner)).await
    };
    crate::server::retrieval::refuse_forbidden_attachments(surface, &req.attachment_ids, &live_pins)
        .map_err(|e| attachments::upload_error(&e))?;
    // A staged /diag excerpt: carried by this local turn and consumed when its
    // exchange is stored, withheld from /loop, refused on cloud chat (never
    // silently dropped).
    let diag_surface = match surface {
        crate::server::retrieval::RetrievalSurface::CloudChat => crate::server::diag_reader::Surface::CloudChat,
        crate::server::retrieval::RetrievalSurface::Loop => crate::server::diag_reader::Surface::Loop,
        _ => crate::server::diag_reader::Surface::LocalChat,
    };
    let diag = super::diag::excerpt_for_turn(
        &state,
        user.as_ref().map(|u| &u.0),
        &owner,
        &session.session_id,
        diag_surface,
    )?;
    let web_context = if cloud_selected || !chat_policy.web {
        String::new()
    } else {
        // The saved page is opened, read and parsed, and the policy file with
        // it: off the async worker.
        let (web, owner) = (web.clone(), owner.clone());
        let enabled = session.chat_web_mode(settings.web_enabled).enabled();
        super::structured_memory::off_worker(move || web.context_text(enabled, &owner)).await
    };
    let selections = if !chat_policy.memory {
        Vec::new()
    } else {
        req.selected_facts
            .as_ref()
            .map(|items| super::structured_memory::selections_from_items(items))
            .unwrap_or_else(|| session.selected_facts.clone())
    };
    let ids = crate::server::retrieval::attachment_ids_for_prompt(&live_pins, &req.attachment_ids);
    // Clients may abbreviate loop reminders; retrieve against the full stored goal.
    let attachment_query = if req.loop_turn {
        format!("{}\n{}", session.goal, req.message)
    } else {
        req.message.clone()
    };
    // A restricted chat policy gets no attachment or notes-corpus bytes,
    // including any the account owned under an earlier role.
    let attachment_fence = if !chat_policy.attachments {
        String::new()
    } else {
        // Blocking: verified rereads hash every blob and may run PDF extraction.
        let (st, owner, ids) = (state.clone(), owner.clone(), ids.clone());
        tokio::task::spawn_blocking(move || {
            crate::server::retrieval::assemble_local_untrusted(
                surface,
                &st.attachments,
                &st.notes_corpus,
                &owner,
                &ids,
                Some(attachment_query.as_str()),
            )
        })
        .await
        .map_err(|_| attachments::upload_error(&crate::common::pdf_text::refusal("PDF_WORKER_FAILED")))?
        .map_err(|e| attachments::upload_error(&e))?
    };
    // The bundled manual and live state reach local chat turns only: never
    // cloud chat (which sends only the new message) and never /loop. A
    // restricted policy gets the manual but not live state (home path, soul
    // state).
    let local_turn = !cloud_selected && !req.loop_turn;
    let live_block = (local_turn && chat_policy.live_state)
        .then(|| {
            state.live_state_block(
                &model,
                settings.web_enabled,
                chat_web_mode,
                session.style.as_deref(),
                settings.soul_enabled,
                Some(&session.session_id),
            )
        })
        .flatten();
    let manual = local_turn.then(|| state.self_knowledge.select(&req.message)).flatten();
    if let (Some(selection), Some(index)) = (&manual, state.self_knowledge.manual.as_ref()) {
        state.audit.log(json!({
            "event": "self_manual_injected",
            "chunks": selection.ids,
            "chars": selection.chars,
            "manual_sha256": index.sha256,
        }));
    }
    // Fact recall and retrieval read SQLite: run them off the async worker.
    let (assembled, retrieval_error) = {
        let (state, owner, selections) = (state.clone(), owner.clone(), selections.clone());
        // A loop turn's message is framing ("Loop turn 2 of 5. Session goal: …"),
        // which would spend the retrieval token cap on "loop" and "turn".
        let message = if req.loop_turn && !session.goal.trim().is_empty() {
            session.goal.clone()
        } else {
            req.message.clone()
        };
        let (force, query) = (req.retrieve, req.retrieve_query.clone());
        let memory_enabled = settings.memory_enabled && chat_policy.memory;
        super::structured_memory::off_worker(move || {
            super::structured_memory::prompt_memory(
                &state,
                &owner,
                memory_enabled,
                // Withheld context, as for cloud: a restricted policy reads no
                // memory.
                cloud_selected || !chat_policy.memory,
                &selections,
                crate::server::structured_memory::RetrievalIntent {
                    force,
                    query: query.as_deref(),
                    message: Some(message.as_str()),
                },
            )
        })
        .await
    };
    let recalled = &assembled.recalled;
    // Earlier reads from the session's ledger, for web turns only (off unless
    // web.carry_forward_sources is above 0).
    let web_reads = if !cloud_selected && web_turn {
        crate::server::web_ledger::carried_web_reads(&web, &session, web.limits.carry_forward_sources).await
    } else {
        None
    };
    // Local chat turns send what varies with each message (manual excerpts,
    // retrieved facts, attachment excerpts, a staged /diag excerpt) fenced
    // ahead of the new message instead of in the system prompt, so the prompt
    // up to the last exchange stays the same from one turn to the next. A
    // /loop turn's context does not vary: it keeps one system prompt.
    let (system_prompt, turn_context) = if cloud_selected {
        (String::new(), String::new())
    } else {
        let inputs = PromptInputs {
            selected_skills: &selected_skills,
            soul_enabled: settings.soul_enabled && chat_policy.persona,
            soul_override: None,
            soul_path: &state.home.soul_path(),
            soul_max_chars: crate::server::prompts::effective_soul_max_chars(&state.cfg),
            style_name: session.style.as_deref(),
            goal: Some(&session.goal),
            web_context: Some(&web_context),
            memory: Some(&assembled),
            memory_enabled: settings.memory_enabled && chat_policy.memory,
            auto_suggest_chat: chat_policy.memory && crate::server::structured_memory_suggest::available(&state, crate::server::structured_memory_suggest::Source::Chat),
            auto_suggest_coding: chat_policy.memory && crate::server::structured_memory_suggest::available(&state, crate::server::structured_memory_suggest::Source::Coding),
            chat_web_mode,
            typed_selection: web.limits.typed_selection,
            web_enabled: settings.web_enabled,
            attachment_fence: Some(attachment_fence.as_str()),
            live_state: live_block.as_deref(),
            self_manual: manual.as_ref().map(|selection| selection.block.as_str()),
            diag_context: diag.as_ref().map(|staged| staged.block.as_str()),
            web_reads: web_reads.as_deref(),
        };
        // The persona and style files are read on the blocking pool; the
        // composition itself touches no file.
        let request = inputs.file_request();
        let files = super::structured_memory::off_worker(move || request.load()).await;
        if local_turn {
            let (composed, turn_context) = crate::server::prompts::compose_prompt_parts_with(&inputs, files);
            (composed.prompt, turn_context)
        } else {
            (compose_system_prompt_with(&inputs, files), String::new())
        }
    };
    // What this turn sends as its new message. The session stores `req.message`.
    let sent_message = crate::server::prompts::with_turn_context(&turn_context, &req.message);
    let max_tokens = if req.loop_turn {
        // A tuned model's loop reply never exceeds its chat reply cap: the
        // measured chat timeout was sized for that many tokens. Untuned, the
        // loop cap is unchanged.
        live.loop_max_tokens.min(
            state
                .tuning_for(&model)
                .map_or(u64::MAX, |_| state.chat_max_tokens(&model)),
        )
    } else {
        state.chat_max_tokens(&model)
    };
    let max_tokens = max_tokens.min(revision_completion_cap.unwrap_or(u64::MAX));
    let reservation = crate::server::compaction::reply_reservation(&state.backend, max_tokens);
    let ratio =
        crate::server::compaction::token_ratio(session.token_calibration.as_ref(), &state.chat.base_url, &model);
    let tool_tokens = if !cloud_selected && chat_tools {
        crate::server::chat_web::offered_tool_tokens(chat_web_mode, web.limits.typed_selection)
    } else if diag_tools {
        crate::server::compaction::estimate_tokens(&serde_json::to_string(&crate::server::chat_diag::tools()).unwrap())
    } else {
        0
    };
    // Projection uses stored prompt history (up to SessionStore::MAX_MESSAGES).
    // Compaction owns overflow against chat.compact_prompt_tokens, floored at
    // one reply+4096 (the hard limit at the effective reservation+4096). The
    // incoming paste is never compacted.
    let mut history = if cloud_selected {
        Vec::new()
    } else {
        prompt_history(&session.messages)
    };
    let mut compaction = None;
    // Why this turn was sent uncompacted although it passed the trigger.
    let mut compaction_skipped: Option<&'static str> = None;
    let mut summary_prompt_tokens = 0u64;
    // The prompt limit this turn was sized for, checked again before the reply.
    let mut turn_prompt_limit = 0u64;
    if !cloud_selected {
        let configured_threshold = state.compact_prompt_tokens(&model, max_tokens);
        let prompt_cap = state.prompt_cap(&model);
        // The reply budget of this turn: /loop turns reserve their own.
        let reply_setting = if req.loop_turn {
            "api.harness_loop_rate_limit.max_tokens"
        } else {
            "models.local_llm.max_tokens"
        };
        // A diagnostic turn runs under the same web budget (`chat_diag::run`),
        // so it is planned and compacted against it too (#1036 review).
        let web_chat = web_turn || diag_tools;
        // The trigger's floor counts one reply, like its projection below.
        let (threshold, limit_source) = crate::server::compaction::turn_prompt_limit(
            configured_threshold,
            prompt_cap,
            web_chat.then_some(web.limits.total_tokens),
            max_tokens,
            crate::server::compaction::calibrated_tokens(tool_tokens, ratio),
            crate::server::compaction::calibrated_tokens(crate::server::web_search::MIN_EVIDENCE_TOKENS, ratio),
            reply_setting,
        );
        // The trigger starts compaction; the hard limit (the prompt cap, or the
        // web room for web chat) is the most a turn may send. History that
        // compaction cannot bring under the trigger, or a summary the model
        // could not produce usably, is sent while it fits the hard limit.
        let (hard_limit, hard_source) = crate::server::compaction::turn_prompt_limit(
            prompt_cap,
            prompt_cap,
            web_chat.then_some(web.limits.total_tokens),
            reservation,
            crate::server::compaction::calibrated_tokens(tool_tokens, ratio),
            crate::server::compaction::calibrated_tokens(crate::server::web_search::MIN_EVIDENCE_TOKENS, ratio),
            reply_setting,
        );
        turn_prompt_limit = hard_limit;
        // What can raise the web budget, so the remedy never suggests a change that cannot help.
        let web_raise = crate::server::compaction::WebRaise::for_budget(
            web.limits.total_tokens,
            state.web_total_ceiling(&model),
            state.verified_window(&model),
        );
        // Name the setting that actually bounds this prompt: "start a new session"
        // cannot help when the system prompt and reply reservation fill the limit.
        // `reply` is what the bound counts: one reply for the trigger, the reservation otherwise.
        let too_large = |what: &str, projected: u64, compacted: u64, threshold: u64, limit_source: &'static str, reply: u64| {
            state.audit.log(json!({
                "event": "chat_prompt_too_large",
                "session_id": session.session_id,
                "projected": projected,
                "compacted_projected": compacted,
                "threshold": threshold,
                "limit_source": limit_source,
            }));
            let remedy =
                crate::server::compaction::prompt_limit_remedy(
                limit_source,
                threshold,
                // Raising the setting helps only below every ceiling it is held to.
                state.compact_ceiling(&model),
                web_raise,
                reply_setting,
                web_chat,
            );
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "CHAT_PROMPT_TOO_LARGE",
                format!(
                    "{what} the {threshold}-token prompt limit (set by {limit_source}; {reply_setting} reserves \
                     {reply} of those tokens for the reply); {remedy}"
                ),
            )
            .details(json!({
                "projected_tokens": projected,
                "compacted_tokens": compacted,
                "limit_tokens": threshold,
                "limit_source": limit_source,
                "reply_reservation_tokens": reply,
            }))
        };
        let keep_max = state.cfg.limit("chat.compact_keep_messages") as usize;
        // Every backend reaches the trigger at the same input size: it counts one
        // reply. The hard limit, the window checks and dispatch keep the
        // effective reservation, twice where hidden reasoning may spend it, so
        // a doubled one can compact sooner, at the hard limit.
        let project = |history: &[ChatMessage], reply: u64| {
            crate::server::compaction::projected_prompt_tokens(
                &system_prompt,
                history,
                &sent_message,
                reply,
                ratio,
                tool_tokens,
            )
        };
        let projected = project(&history, reservation);
        let projected_trigger = project(&history, max_tokens);
        if projected_trigger > threshold || projected > hard_limit {
            let (paste_trigger, paste_alone) = (project(&[], max_tokens), project(&[], reservation));
            if paste_trigger > threshold || paste_alone > hard_limit {
                // Past the hard limit a larger trigger cannot help: name the hard
                // limit. Each size counts the reply of the limit it is held to.
                let (limit, source, reply, whole, size) = if paste_alone > hard_limit {
                    (hard_limit, hard_source, reservation, projected, paste_alone)
                } else {
                    (threshold, limit_source, max_tokens, projected_trigger, paste_trigger)
                };
                return Err(too_large(
                    "the new message and system prompt alone exceed",
                    whole,
                    size,
                    limit,
                    source,
                    reply,
                ));
            }
            let before = session.messages.len();
            // The verbatim tail is whole exchanges sized in tokens, so the
            // compacted prompt lands well under the trigger: at most
            // chat.compact_tail_percent of it, and no more than what is left
            // after the system prompt, first message, new message, reply and a
            // full summary. Never less than the last exchange.
            let summary_tokens = crate::server::compaction::summary_max_tokens(&state.cfg);
            let summary_send = crate::server::compaction::reply_reservation(&state.backend, summary_tokens);
            let scaffold =
                crate::server::compaction::calibrated_tokens(crate::server::compaction::scaffold_tokens(), ratio);
            let pinned_only: Vec<_> = session.messages.iter().find(|m| m.role == "user").cloned().into_iter().collect();
            let fixed = project(&prompt_history(&pinned_only), max_tokens);
            // The summary also carries the summarized user turns verbatim; the
            // middle is not known yet, so the tail leaves room for all of them.
            let user_words_cap = crate::server::compaction::calibrated_tokens(
                crate::server::compaction::user_words_cap_tokens(summary_tokens),
                ratio,
            );
            let room = threshold.saturating_sub(fixed + summary_send + scaffold + user_words_cap);
            let tail_budget = (threshold * crate::server::compaction::tail_percent(&state.cfg) / 100).min(room);
            let keep = crate::server::compaction::tail_keep(&session.messages, keep_max, tail_budget, ratio);
            let retained = crate::server::compaction::retained_messages(&session.messages, keep);
            let retained_history = prompt_history(&retained);
            let middle = crate::server::compaction::middle_turns(&session.messages, keep);
            let retained_projected = crate::server::compaction::projected_prompt_tokens(
                &system_prompt,
                &retained_history,
                &sent_message,
                reservation,
                ratio,
                tool_tokens,
            ) + if middle.is_empty() { 0 } else { scaffold };
            let fits_uncompacted = projected <= hard_limit;
            // A middle smaller than the scaffold makes compaction grow the
            // prompt: refuse only when the uncompacted turn does not fit either
            // (when it does, that middle is never worth summarizing).
            if retained_projected > hard_limit && !fits_uncompacted {
                return Err(too_large(
                    "the next prompt still exceeds, after history compaction,",
                    projected,
                    retained_projected,
                    hard_limit,
                    hard_source,
                    reservation,
                ));
            }
            let mut summary_meta = crate::server::compaction::Summary::default();
            let user_words = crate::server::compaction::calibrated_tokens(
                crate::server::compaction::user_words_tokens(middle, summary_tokens),
                ratio,
            );
            let summary = if fits_uncompacted
                && !crate::server::compaction::worth_summarizing(middle, summary_send + scaffold + user_words, ratio)
            {
                // Too little to summarize to be worth a model call.
                compaction_skipped = Some("no_gain");
                None
            } else if middle.is_empty() {
                Some(crate::server::compaction::COMPACT_PREFIX.to_string())
            } else {
                // The summary is a model call too: check the window first and
                // size its input to the model's cap, not the 32768 default.
                state
                    .ensure_window_allows(&model, turn_prompt_limit, 0, sized_tuned)
                    .await
                    .map_err(|e| ApiError::from_err(llm_status(&e), &e))?;
                let pinned = crate::server::compaction::PinnedContext {
                    goal: &session.goal,
                    first_user: session.messages.iter().find(|m| m.role == "user").map(|m| m.text.as_str()),
                };
                let budget = if web_turn && req.loop_turn && web.limits.typed_selection {
                    account_live().map_err(|_| account_changed(false))?;
                    let run = state.loops.active_for_session(&owner, &session.session_id);
                    if loop_turn.is_some() && run.is_none() { return Err(cancelled()); }
                    crate::server::chat_web::revision_credits(
                        &state, &owner, run.as_ref().map(|r| r.run_id.as_str()), &session.goal,
                        web.limits.typed_selection, max_tokens,
                    ).map_err(|e| ApiError::from_err(llm_status(&e), &e))?
                } else { None };
                match crate::server::compaction::summarize_turns_with_budget(
                    &state.chat,
                    &model,
                    pinned,
                    middle,
                    summary_tokens,
                    summary_send,
                    ratio,
                    state.prompt_cap(&model),
                    budget.as_deref(),
                    &local_usage,
                )
                .await
                {
                    Ok(meta) => {
                        summary_meta = meta;
                        summary_prompt_tokens = summary_meta.prompt_tokens;
                        summary_completion_tokens = summary_meta.completion_tokens;
                        Some(std::mem::take(&mut summary_meta.text))
                    }
                    // A summary the model could not produce usably leaves the
                    // session unrewritten; the turn goes uncompacted if it fits.
                    // The attempt was still a model call, so the tally counts it.
                    Err(e) if e.code == "WEB_REVISION_RESERVE" && fits_uncompacted => {
                        compaction_skipped = Some("revision_reserve");
                        None
                    }
                    Err(e) if e.code == crate::server::compaction::SUMMARY_UNUSABLE && fits_uncompacted => {
                        summary_prompt_tokens = e.details["prompt_tokens"].as_u64().unwrap_or(0);
                        summary_completion_tokens = e.details["completion_tokens"].as_u64().unwrap_or(0);
                        compaction_skipped = Some("summary_unusable");
                        None
                    }
                    Err(e) => return Err(ApiError::from_err(StatusCode::BAD_GATEWAY, &e)),
                }
            };
            if let Some(summary) = summary {
            let compacted = crate::server::compaction::compact_messages(&session.messages, keep, &summary);
            let compacted_history = prompt_history(&compacted);
            let compacted_projected = crate::server::compaction::projected_prompt_tokens(
                &system_prompt,
                &compacted_history,
                &sent_message,
                reservation,
                ratio,
                tool_tokens,
            );
            if compacted_projected > hard_limit {
                return Err(too_large(
                    "the next prompt still exceeds, after history compaction,",
                    projected,
                    compacted_projected,
                    hard_limit,
                    hard_source,
                    reservation,
                ));
            }
            compaction = Some(Compaction {
                keep,
                before,
                after: compacted.len(),
                summarized: middle.len(),
                projected,
                compacted_projected,
                threshold,
                summary,
                omitted_turns: summary_meta.omitted_turns,
                clipped_turns: summary_meta.clipped_turns,
                repairs: summary_meta.repairs,
            });
            history = compacted_history;
            }
        }
    }
    history.push(ChatMessage {
        role: "user".into(),
        content: sent_message.clone(),
    });
    let temperature = state.cfg.limit_f64("models.local_llm.temperature");
    // Compaction can take a while: the window must still allow what this turn
    // was sized for before the reply is requested, even if tuning was cleared.
    if !cloud_selected {
        let web_total = if web_turn || diag_tools { web.limits.total_tokens } else { 0 };
        state
            .ensure_window_allows(&model, turn_prompt_limit, web_total, sized_tuned)
            .await
            .map_err(|e| ApiError::from_err(llm_status(&e), &e))?;
    }
    let local_failure = |e: crate::common::errors::HarnessError| {
        // Usage metadata is attached only after receiving a model response.
        if e.details.get("usage_reported").is_some() {
            local_usage.lock().unwrap().pending = Some(crate::llm::spend::UsageTokens::from_failure(&e.details));
        }
        // A web turn re-reads the account before each read and before its
        // answer (`web_research::authorize_owner`); a plain or log-tool turn
        // before each streamed chunk.
        if matches!(
            e.code.as_str(),
            "WEB_PERMISSION_DENIED" | CHAT_ACCOUNT_CHANGED | "DIAG_PERMISSION_DENIED"
        ) {
            return account_changed(e.code == "WEB_PERMISSION_DENIED");
        }
        ApiError::from_err(llm_status(&e), &e)
    };
    // A cloud reply's spend row: started with the reply, awaited after the
    // exchange write, as the local row below is and for the same reason.
    let mut cloud_spend = None;
    let (mut reply, web_tools) = if cloud_selected {
        require_cloud_consent(&state, &owner, &model)?;
        // The message leaves this machine: secrets, emails, IPs and financial
        // numbers are redacted first (`policy.privacy`). The session keeps the
        // text as typed; the audit line says only that something was redacted.
        let outbound = state.audit.redactors().redact(&req.message).into_owned();
        if outbound != req.message {
            state
                .audit
                .log(json!({"event":"cloud_chat_redacted", "owner":owner, "model":model}));
        }
        // Re-read before the token count and before the paid generation: a
        // turn whose account changed or whose consent was withdrawn since it
        // began sends nothing more.
        let provider = state.provider_for(&model);
        let authorize = || {
            account_live()?;
            if state
                .cloud_consents
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&(owner.clone(), provider.clone()))
            {
                Ok(())
            } else {
                Err(crate::common::errors::HarnessError::new(
                    "CLOUD_CHAT_CONFIRM_REQUIRED",
                    "cloud chat consent was withdrawn during this turn; nothing more was sent",
                ))
            }
        };
        let (reply, spend) = state
            .cloud_chat
            .chat_with_pending_spend(&model, &outbound, spend_source, &authorize)
            .await
            .map_err(|e| {
                if e.code == "CLOUD_CHAT_BUDGET" {
                    state
                        .audit
                        .log(json!({"event":"cloud_chat_budget_refused", "owner":owner, "model":model}));
                    ApiError::from_err(StatusCode::UNPROCESSABLE_ENTITY, &e)
                } else if e.code == CHAT_ACCOUNT_CHANGED {
                    account_changed(false)
                } else if e.code == "CLOUD_CHAT_CONFIRM_REQUIRED" {
                    ApiError::from_err(StatusCode::CONFLICT, &e)
                } else {
                    ApiError::from_err(llm_status(&e), &e)
                }
            })?;
        cloud_spend = Some(spend);
        (reply, Vec::new())
    } else if web_turn {
        let active_loop = if req.loop_turn { state.loops.active_for_session(&owner, &session.session_id) } else { None };
        if loop_turn.is_some() && active_loop.is_none() { return Err(cancelled()); }
        let evidence_id = match (&active_loop, &req.loop_id) {
            (Some(run), _) => Some(run.run_id.clone()),
            (None, Some(id)) => Some(state.loops.browser_loop(&owner, sign_ins, &session.session_id, id, &session.goal)),
            (None, None) => None,
        };
        crate::server::chat_web::run_stream(
            &state,
            &web,
            &owner,
            user.as_ref().zip(sign_ins).map(|(user, seen)| (&user.0, seen)),
            &system_prompt,
            &history,
            &model,
            max_tokens,
            temperature,
            ratio,
            chat_web_mode,
            result_reads,
            sized_tuned,
            req.loop_turn,
            &session.goal,
            &req.message,
            &session.session_id,
            active_loop.as_ref().map(|run| run.run_id.as_str()),
            evidence_id.as_deref(),
            output,
            &local_usage,
        )
        .await
        .map_err(local_failure)?
    } else if diag_tools {
        crate::server::chat_diag::run(
            &state,
            &owner,
            user.as_ref().zip(sign_ins).map(|(user, seen)| (&user.0, seen)),
            &system_prompt,
            &history,
            &model,
            max_tokens,
            temperature,
            ratio,
            web.limits.total_tokens,
            web.limits.chat_tool_calls,
            output,
            &local_usage,
        )
        .await
        .map_err(local_failure)?
    } else {
        // Streamed text is built under the authority this turn started with
        // (persona, memory, attachments, a staged /diag excerpt): the account is
        // re-read before every chunk reaches the client, as web and log-tool
        // chat do, not only once the reply is complete.
        let result = state
            .chat
            .chat_stream(
                &system_prompt,
                &history,
                Some(&model),
                max_tokens,
                temperature,
                crate::llm::openai_chat::ReplyTarget {
                    stream: output.map(|sender| crate::llm::openai_stream::Output {
                        sender,
                        validate: &account_live,
                    }),
                    on_billed: Some(&|| crate::server::chat_web::UsageSnapshot::mark_billed(&local_usage)),
                },
            )
            .await;
        // A plain reply is accepted only on `stop`, so success is that label.
        let call = crate::server::chat_web::ModelCall {
            path: "plain",
            model: &model,
            loop_turn: req.loop_turn,
            round: 0,
            tools_offered: 0,
            finish_reason: "stop",
            tool_calls: 0,
            completion_tokens: None,
            error: None,
        };
        match &result {
            Ok(reply) => crate::server::chat_web::ModelCall {
                completion_tokens: reply.reported_completion_tokens,
                ..call
            },
            Err(err) => crate::server::chat_web::ModelCall {
                finish_reason: crate::server::chat_web::error_finish_label(err),
                completion_tokens: err.details["completion_tokens"].as_u64(),
                error: Some(&err.code),
                ..call
            },
        }
        .audit(&state);
        (result.map_err(local_failure)?, Vec::new())
    };

    // Ground against the tools the answering request offered: web chat withholds
    // them when no tool round fits, and withdraws them after a refused batch.
    let inventory = if diag_tools && reply.final_prompt_tools {
        crate::server::chat_diag::callable_names()
    } else {
        let mode = if !cloud_selected && reply.final_prompt_tools { chat_web_mode } else { crate::server::sessions::GoalWebMode::Off };
        crate::server::tool_inventory::names_from_definitions(&crate::server::chat_web::offered_tools(mode, web.limits.typed_selection))
    };
    reply.body_text = crate::server::tool_inventory::ground_assistant_text(&reply.body_text, &inventory);

    if !cloud_selected {
        let tokens = crate::llm::spend::UsageTokens {
            input_tokens: reply.reported_prompt_tokens,
            output_tokens: reply.reported_completion_tokens,
            ..crate::llm::spend::UsageTokens::default()
        };
        // Plain chat needs the same protection as completed web rounds while
        // loaded_window awaits Ollama. Unknown dimensions remain unknown.
        local_usage.lock().unwrap().update_reply(tokens, reply.completion_tokens);
        if reply.body_text.trim().is_empty() {
            failed_model = Some(reply.model.clone());
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "EMPTY_MODEL_RESPONSE",
                "local model returned HTTP 2xx with empty text after billing",
            )
            .details(json!({
                // Per-field counts; the caller adds summary_completion_tokens once (known_completion_tokens).
                "prompt_tokens": reply.reported_prompt_tokens,
                "completion_tokens": reply.reported_completion_tokens,
                "known_completion_tokens": reply.completion_tokens,
                "usage_reported": reply.usage_reported,
            })));
        }
    }

    let known_completion_tokens = reply.completion_tokens.saturating_add(summary_completion_tokens);
    let usage = TokenTally {
        prompt_tokens: reply.prompt_tokens.saturating_add(summary_prompt_tokens),
        completion_tokens: known_completion_tokens,
        exchanges: 0,
    };
    let prompt_skills = selected_skills
        .iter()
        .map(|(id, body)| {
            json!({"id":id,"outcome":"included_in_successful_chat","chars":body.chars().count(),"sha256":crate::common::sha256_hex(body)})
        })
        .collect::<Vec<_>>();
    let calibration = if cloud_selected {
        None
    } else {
        // Calibrate against what the first call sent: web chat leaves out the tool
        // definitions when a tool round cannot fit.
        // A /loop web turn also restores earlier evidence ahead of that call.
        let sent_tools = if reply.initial_prompt_tools { tool_tokens } else { 0 };
        let estimated_input =
            crate::server::compaction::projected_prompt_tokens(&system_prompt, &history, "", 0, 1.0, sent_tools)
                .saturating_add(reply.initial_prompt_extra_tokens);
        crate::server::compaction::calibrate(
            session.token_calibration.as_ref(),
            &state.chat.base_url,
            &model,
            estimated_input,
            reply.initial_prompt_tokens,
        )
    };
    // Ollama keeps the system prompt and the newest message of an oversized
    // prompt and drops whole older messages, this session's first one first,
    // without an error (its MLX engine does not truncate). The harness sends
    // no num_ctx, so compare this turn with the window Ollama actually loaded.
    let context_window = if cloud_selected || state.backend.provider != "ollama" {
        None
    } else {
        // This turn's own usage may already show denser text than `ratio`.
        let ratio = calibration.as_ref().map_or(ratio, |c| {
            crate::server::compaction::token_ratio(Some(c), &state.chat.base_url, &model)
        });
        let project = |extra| {
            crate::server::compaction::projected_prompt_tokens(&system_prompt, &history, "", reservation, ratio, extra)
        };
        // The turn's largest request: the first one's tool definitions, or a later
        // web round's definitions plus the tool calls and results sent so far.
        let first = if reply.initial_prompt_tools { tool_tokens } else { 0 };
        let projected = project(first.max(reply.peak_prompt_extra_tokens));
        loaded_window(&state, &model)
            .await
            .filter(|window| projected > *window)
            .map(|window| {
                state.audit.log(json!({"event":"chat_context_window_exceeded","session_id":session.session_id,
                    "model":model,"window":window,"projected":projected}));
                json!({"model":model,"window_tokens":window,"projected_tokens":projected,
                    "message":format!("Ollama loaded {model} with a {window}-token context window, but this turn needed about \
                        {projected} tokens (prompt plus reply reserve). Ollama keeps the system prompt and silently drops whole \
                        older messages, starting with this session's first message. Restart Ollama with a larger OLLAMA_CONTEXT_LENGTH (32768 is recommended; see \
                        docs/MODELS.md), or start a new session. A Modelfile PARAMETER num_ctx wins over that variable, so \
                        a derived tag needs its own num_ctx raised; the harness sends no num_ctx.")})
            })
    };
    // The cancellable window read finished. Consume only the pending row:
    // later cancellation still needs the known subtotal for loop budgets.
    // It is started here but awaited only after the exchange write: an
    // await between them would let a dropped request record its spend and
    // release the gate without ever storing the exchange. Both are handed to
    // the blocking pool in this one poll, and the row is still written before
    // the reply returns.
    let spend = (!cloud_selected).then(|| {
        let tokens = local_usage.lock().unwrap().take_pending().expect("completed local usage");
        let event = crate::llm::spend::SpendEvent {
            provider: "local",
            model: &reply.model,
            served_model: None,
            source: spend_source,
            tokens,
            outcome: None,
        };
        spawn_spend_row(&state, event)
    });
    // Counts only, never bodies: the audit and the response say what this
    // turn's compaction kept, summarized and repaired.
    let compaction_report = compaction.as_ref().map(|c| {
        json!({
            "before": c.before,
            "after": c.after,
            "kept_messages": c.keep.min(c.before),
            "summarized_messages": c.summarized,
            "projected": c.projected,
            "compacted_projected": c.compacted_projected,
            "threshold": c.threshold,
            "omitted_turns": c.omitted_turns,
            "clipped_turns": c.clipped_turns,
            "masked_identifiers": c.repairs.masked_identifiers,
            "dropped_sentences": c.repairs.dropped_sentences,
            "dropped_corrections": c.repairs.dropped_corrections,
        })
    });
    // The exchange and a local turn's pins are one session write: it reads,
    // serializes and fsyncs the whole file under the store-wide lock, so it runs
    // on the blocking pool. The generation gate goes with it and comes back, so
    // a turn cancelled while the write waits still holds the gate until the
    // write lands: `/session unpin` cannot run between them and be undone. The
    // audit lines describing the write are logged with it for the same reason.
    //
    // The exchange stays in its owner's history. Check pins under the write
    // lock, then check memory and delivery separately after their own waits.
    let (gate, written) = {
        let state = state.clone();
        let owner = owner.clone();
        let owner_live = authorized.clone();
        let session_id = session.session_id.clone();
        // A server-run loop turn stores its short label, not the framing sent.
        let user_text = req.stored_message.clone().unwrap_or_else(|| req.message.clone());
        let (assistant_text, reply_model) = (reply.body_text.clone(), reply.model.clone());
        let compact = compaction.as_ref().map(|c| (c.keep, c.summary.clone()));
        let web_events = web_tools.clone();
        let report = compaction_report.clone();
        let loop_turn = req.loop_turn;
        let carried_diag = diag.map(|staged| staged.serial);
        // Pins this turn's snapshot already knows, plus the ones it adds.
        let pin_request = (!cloud_selected).then(|| {
            let mut known = session.pinned_ids_for(&owner);
            known.extend(req.attachment_ids.iter().cloned());
            (req.attachment_ids.clone(), known)
        });
        super::structured_memory::off_worker(move || {
            let gate = gate;
            let live_blobs = pin_request
                .as_ref()
                .map(|(_, known)| state.attachments.owned_blobs(&owner, known))
                .unwrap_or_default();
            // Pins a turn that finished after this one loaded its session added
            // are not in `known`: look those up, in one read, rather than drop
            // them as dead.
            let live = |candidates: &[String]| -> std::collections::BTreeSet<String> {
                let known = pin_request.as_ref().map(|(_, known)| known.as_slice()).unwrap_or_default();
                let unseen: Vec<String> = candidates.iter().filter(|id| !known.contains(id)).cloned().collect();
                let late = state.attachments.owned_blobs(&owner, &unseen);
                candidates
                    .iter()
                    .filter(|id| live_blobs.contains_key(*id) || late.contains_key(*id))
                    .cloned()
                    .collect()
            };
            let pins = pin_request.as_ref().map(|(ids, _)| crate::server::sessions::PinMerge {
                owner: &owner,
                ids,
                live: &live,
            });
            let written = state
                .store
                .for_owner(&owner)
                .record_exchange_inner(
                    &session_id,
                    &user_text,
                    &assistant_text,
                    &reply_model,
                    &usage,
                    &prompt_skills,
                    compact,
                    calibration,
                    &web_events,
                    pins,
                    owner_live.as_ref(),
                )
                .map(|(updated, web_turn, owner_live)| {
                    if let Some(serial) = carried_diag {
                        state.diag.consume(&owner, serial);
                    }
                    if let Some(reason) = compaction_skipped {
                        state.audit.log(json!({"event": "chat_compaction_skipped", "session_id": session_id, "reason": reason}));
                    }
                    if let Some(report) = &report {
                        let mut event = json!({"event": "chat_session_compacted", "session_id": session_id});
                        if let (Some(event), Some(report)) = (event.as_object_mut(), report.as_object()) {
                            event.extend(report.clone());
                        }
                        state.audit.log(event);
                    }
                    // Counts and codes only; the targets stay in the owner's session ledger.
                    if let Some(turn) = &web_turn {
                        let mut event = json!({"event": "chat_web_turn", "session_id": session_id});
                        let fields = turn.audit_fields(updated.tally.exchanges, loop_turn, updated.compactions);
                        if let (Some(event), Some(fields)) = (event.as_object_mut(), fields.as_object()) {
                            event.extend(fields.clone());
                        }
                        state.audit.log(event);
                    }
                    if !owner_live {
                        state.audit.log(json!({
                            "event": "chat_reply_withheld",
                            "session_id": session_id,
                            "reason": "account_revoked",
                        }));
                    }
                    let historical_source_note = if owner_live {
                        crate::server::compaction::historical_note::HistoricalNote::from_session(&updated, &owner, || state.web.policy().ok())
                            .and_then(|note| note.for_reply(&user_text, &assistant_text, &updated.goal))
                    } else {
                        None
                    };
                    (updated, owner_live, historical_source_note)
                });
            (gate, written)
        }).await
    };
    let _gate = gate;
    if let Some(spend) = spend {
        if let Err(failed) = spend.await {
            if let Ok(panic) = failed.try_into_panic() {
                std::panic::resume_unwind(panic);
            }
        }
    }
    if let Some(spend) = cloud_spend {
        spend.landed().await;
    }
    // Account for the reply even on a late refusal. The outer error path
    // adds summary tokens separately. The writer audited its own refusal.
    let (updated, owner_live, historical_source_note) = written.map_err(|e| {
        ApiError::from_err(StatusCode::BAD_GATEWAY, &e.detail("known_completion_tokens", reply.completion_tokens))
    })?;
    let check_delivery = || {
        if owner_live && authorized() {
            return Ok(());
        }
        if owner_live {
            state.audit.log(json!({"event":"chat_reply_withheld","session_id":session.session_id,"reason":"account_revoked"}));
        }
        Err(withheld().details(json!({"known_completion_tokens":reply.completion_tokens})))
    };
    check_delivery()?;
    let sensitivity = {
        let scanner = crate::common::injection::Scanner::core();
        if scanner.count_matches(&req.message) > 0 || scanner.count_matches(&reply.body_text) > 0 {
            "sensitive"
        } else {
            "normal"
        }
    };
    let episode = if !chat_policy.memory {
        json!({"available": false, "staged": false, "reason": "local_only"})
    } else {
        let (state, owner, model) = (state.clone(), owner.clone(), reply.model.clone());
        let (user_chars, assistant_chars) = (req.message.chars().count(), reply.body_text.chars().count());
        let guard = authorized.clone();
        super::structured_memory::off_worker(move || {
            super::structured_memory::stage_after_exchange_guarded(
                &state, &owner, &model, user_chars, assistant_chars, sensitivity, guard.as_ref(),
            )
        })
        .await
    };
    check_delivery()?;
    // Intermediate loop turns repeat generated framing. Only the terminal reply
    // supplies completion evidence, paired with the human goal, never that framing.
    let memory_suggestion = if req.loop_turn && !reply_has_goal_done(&reply.body_text) {
        json!({"queued": false, "reason": "loop_turn"})
    } else if !chat_policy.memory {
        json!({"queued": false, "reason": "local_only"})
    } else {
        // Queuing reads and writes the memory store, so it leaves the async worker too.
        let (state, owner, model) = (state.clone(), owner.clone(), model.clone());
        let episode_id = episode["id"].as_str().map(str::to_owned);
        let input = if req.loop_turn { session.goal.clone() } else { req.message.clone() };
        let output = reply.body_text.clone();
        let used_facts = !recalled.injected.is_empty();
        let guard = authorized.clone();
        super::structured_memory::off_worker(move || {
            use crate::server::structured_memory_suggest::{enqueue_with_output, CompletionOutput, Source};
            let reply = if used_facts {
                CompletionOutput::ScanOnly(&output)
            } else {
                CompletionOutput::Evidence(&output)
            };
            enqueue_with_output(
                &state,
                &owner,
                Source::Chat,
                episode_id.as_deref(),
                &input,
                reply,
                &model,
                guard.as_ref(),
            )
        })
        .await
    };
    let delivery = recalled.preview_json();
    let response = json!({
        "session_id": session.session_id,
        "reply": reply.body_text,
        "historical_source_note": historical_source_note,
        "web_tools": web_tools,
        "model": reply.model,
        "usage": {"prompt_tokens": reply.prompt_tokens, "completion_tokens": reply.completion_tokens},
        // What a loop budget charges: the reply plus this turn's compaction
        // summary, as the tally and the error path's field of the same name count.
        "known_completion_tokens": known_completion_tokens,
        "tally": updated.tally.to_json(),
        "episode": episode,
        "memory_suggestion": memory_suggestion,
        "context_window": context_window,
        "compaction": compaction_report,
        "compaction_skipped": compaction_skipped,
        "structured_facts": {
            "explicit_recall": crate::server::structured_memory::recall_available(
                &state.cfg,
                state.structured_memory.is_some(),
                &crate::server::structured_memory::current_gates(&state),
            ),
            "retrieval": crate::server::structured_memory::retrieval_available(
                &state.cfg,
                state.structured_memory.is_some(),
                &crate::server::structured_memory::current_gates(&state),
            ),
            "auto_retrieval": crate::server::structured_memory::auto_retrieval_available(
                &state.cfg,
                state.structured_memory.is_some(),
                &crate::server::structured_memory::current_gates(&state),
            ),
            "retrieve": req.retrieve,
            "retrieval_error": retrieval_error,
            "requested": selections.iter().map(|f| json!({"id": f.id, "expected_revision": f.expected_revision})).collect::<Vec<_>>(),
            "injected": delivery["injected"],
            "dropped": delivery["dropped"],
        },
    });
    check_delivery()?;
    Ok(Json(response))
        } => result,
    };
    if result.is_ok() {
        unanswered.created = None;
    }
    // A failed turn may have paid only for its summary. Consume the pending
    // row once, before awaiting the write, so a disconnect cannot repeat it.
    if result.is_err() {
        let pending = local_usage.lock().unwrap().take_pending();
        if let Some(tokens) = pending {
            let event = failed_local_spend(spend_source, tokens, failed_model.as_deref().unwrap_or(&model));
            let _ = spawn_spend_row(&state, event).await;
        }
    }
    result.map_err(|mut error: ApiError| {
        // Loop limits use known subtotals even when the complete usage is unknown.
        error.details["known_completion_tokens"] =
            json!(known_error_completion(&error).saturating_add(summary_completion_tokens));
        error
    })
}

/// A plain turn's account was disabled, deleted, demoted or had its sign-ins
/// revoked while its reply streamed, or a cloud turn's before one of its
/// provider requests. Internal: answered as `AUTH_REQUIRED`.
const CHAT_ACCOUNT_CHANGED: &str = "CHAT_ACCOUNT_CHANGED";

/// Keep window, quota and context refusals distinct from upstream failures (502).
/// The chat lock reuses the research lease, whose refusal reads "research
/// belongs to another account". Stop and a model change are chat actions, so
/// they name the chat turn instead (the code `WEB_PERMISSION_DENIED` read as a
/// web or account problem when only another account's turn was running).
fn chat_lock_refusal(
    status: StatusCode,
    action: &str,
) -> impl Fn(crate::common::errors::HarnessError) -> ApiError + '_ {
    move |e| {
        if e.code == "WEB_PERMISSION_DENIED" {
            ApiError::new(
                status,
                "CHAT_OTHER_ACCOUNT",
                format!("another account's chat turn is running; {action}"),
            )
        } else {
            ApiError::from_err(status, &e)
        }
    }
}

fn llm_status(error: &crate::common::errors::HarnessError) -> StatusCode {
    if error.code == "CLOUD_RATE_LIMITED" {
        StatusCode::TOO_MANY_REQUESTS
    } else if error.code == "CLOUD_CHAT_CONTEXT" {
        StatusCode::UNPROCESSABLE_ENTITY
    } else if error.code == crate::server::state::WINDOW_CHANGED {
        StatusCode::CONFLICT
    } else {
        StatusCode::BAD_GATEWAY
    }
}

/// The window to check a finished turn against: the live `/api/ps` read
/// ([`AppState::live_window`]), else the window `auto_tune` recorded at
/// selection. The live read wins because the recorded one goes stale once
/// Ollama restarts with the larger window this warning asks for.
async fn loaded_window(state: &AppState, model: &str) -> Option<u64> {
    state
        .live_window(model)
        .await
        .or_else(|| state.tuning_for(model).map(|tuning| tuning.window))
}

/// Append one spend row on the blocking pool: the sink waits on the ledger's
/// file lease.
fn spawn_spend_row(state: &Arc<AppState>, event: crate::llm::spend::SpendEvent<'_>) -> tokio::task::JoinHandle<()> {
    let row = crate::llm::spend::row_from_event(&event);
    let state = state.clone();
    tokio::task::spawn_blocking(move || state.audit.append_spend(&state.spend_file, &row))
}

/// A local turn the model answered, and so billed, that then failed.
fn failed_local_spend<'a>(
    source: &'a str,
    tokens: crate::llm::spend::UsageTokens,
    model: &'a str,
) -> crate::llm::spend::SpendEvent<'a> {
    crate::llm::spend::SpendEvent {
        provider: "local",
        model,
        served_model: None,
        source,
        tokens,
        outcome: Some("failed_after_billing"),
    }
}

/// A reset can drop the entire handler, bypassing its cancellation select.
/// Only usage not already consumed by success/failure accounting is recorded.
/// A drop cannot await, so it writes the row itself: nothing would wait for a
/// queued one, and an exit could lose it.
/// A new chat's session, removed again unless its turn answers: the console
/// keeps a refused draft and sends the retry as another new chat.
struct UnansweredSession {
    state: Arc<AppState>,
    owner: String,
    created: Option<crate::server::sessions::Session>,
}

impl Drop for UnansweredSession {
    fn drop(&mut self) {
        let Some(created) = self.created.take() else {
            return;
        };
        let (state, owner) = (self.state.clone(), std::mem::take(&mut self.owner));
        // Off the async worker. A failed removal leaves the empty session, as before.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(move || {
                let _ = state.store.for_owner(&owner).discard_unchanged(&created);
            });
        }
    }
}

struct PendingLocalSpend<'a> {
    state: &'a AppState,
    usage: &'a std::sync::Mutex<crate::server::chat_web::UsageSnapshot>,
    model: &'a str,
    source: &'a str,
}

impl Drop for PendingLocalSpend<'_> {
    fn drop(&mut self) {
        let pending = self.usage.lock().unwrap_or_else(|p| p.into_inner()).take_pending();
        if let Some(tokens) = pending {
            crate::llm::spend::record(
                &self.state.audit,
                &self.state.spend_file,
                failed_local_spend(self.source, tokens, self.model),
            );
        }
    }
}

pub async fn cancel_chat(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    state.loops.forget_browser_loops(&owner);
    let refused = chat_lock_refusal(StatusCode::FORBIDDEN, "only that account can stop it");
    let cancelled = state
        .chat_owner
        .cancel_with(&owner, || state.abort_chat())
        .map_err(&refused)?;
    state.web.chat_turn.cancel(&owner).map_err(&refused)?;
    Ok(Json(json!({"cancelled": cancelled})))
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FetchConfirmRequest {
    pub id: String,
    pub approve: bool,
}

impl crate::server::schemas::Validate for FetchConfirmRequest {
    fn validate(&self) -> Vec<String> {
        if (1..=64).contains(&self.id.len()) {
            vec![]
        } else {
            vec!["id".into()]
        }
    }
}

/// `POST /api/chat/fetch-confirm`: answer a paused chat turn's composed-fetch
/// question (#901 step 4). Only an administrator, and only the account whose
/// turn asked; the turn reloads policy before it reads anything.
pub async fn fetch_confirm(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<FetchConfirmRequest>,
) -> ApiResult<Json<Value>> {
    if !super::auth::may_read_search_results(&state, user.as_deref()) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "AUTH_PERMISSION_DENIED",
            "only an administrator confirms a composed fetch",
        ));
    }
    let owner = super::auth::context_owner(user);
    if !state.fetch_confirms.resolve(&owner, &req.id, req.approve) {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "WEB_CONFIRM_GONE",
            "no open question with that id for this account: it was answered, expired or ended with its turn",
        ));
    }
    Ok(Json(json!({"delivered": true, "approve": req.approve})))
}

// Account identity comes only from the guarded request extension.
type Caller = Option<axum::Extension<crate::common::auth_store::UserSummary>>;

// Keep marker recognition aligned with console replyHasGoalDone; this is
// unverified model advice, never proof of execution or authority to apply facts.
pub(crate) fn reply_has_goal_done(reply: &str) -> bool {
    static MARKER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let marker = MARKER.get_or_init(|| {
        regex::Regex::new(r"^(?:(?:[#>*_`~\-]+|[0-9]+[.)])\s*)*GOAL_DONE(?:\s*[*_`~.!:]+)*$")
            .expect("valid goal completion marker")
    });
    reply
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .is_some_and(|line| marker.is_match(line))
}

#[cfg(test)]
mod loop_completion_tests {
    #[test]
    fn completion_marker_requires_last_nonempty_line() {
        for text in [
            "GOAL_DONE",
            "Summary.\r\n**GOAL_DONE**\r\n   \r\n",
            "`GOAL_DONE`",
            "## GOAL_DONE",
            "1. GOAL_DONE",
            "> GOAL_DONE.",
            "  GOAL_DONE  ",
        ] {
            assert!(super::reply_has_goal_done(text), "{text}");
        }
        for text in [
            "",
            "Not GOAL_DONE yet",
            "GOAL_DONE eventually",
            "GOAL_DONE?",
            "goal_done",
            "The page quoted a marker.\n> GOAL_DONE.\nThe investigation continues.",
        ] {
            assert!(!super::reply_has_goal_done(text), "{text}");
        }
    }
}
