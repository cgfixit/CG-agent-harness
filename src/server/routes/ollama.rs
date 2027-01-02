//! Live Ollama inventory, read-only model profile, abortable pull, and keep_alive warmup status.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::llm::inventory::InventoryLimits;
use crate::llm::ollama::{self, PullLimits};
use crate::llm::profile;
use crate::server::compaction;
use crate::server::errors::{ApiError, ApiResult};
use crate::server::schemas::{OllamaPullRequest, ValidJson};
use crate::server::state::AppState;

pub async fn inventory(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let refresh = state.cfg.limit("models.local_llm.inventory.refresh_sec");
    if let Some(cached) = state.ollama.cached_inventory(refresh) {
        return Ok(Json(cached));
    }
    let value = refresh_inventory(&state).await?;
    Ok(Json(value))
}

/// Declared and loaded facts for the selected chat model, limits scaled to its
/// loaded window, and the `auto_tune` result installed for it, if any. Read-only:
/// it never loads, pulls or retunes a model, and the planner model is not
/// profiled here.
pub async fn profile(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let model = state.current_model();
    if state.cloud_chat.is_cloud_selection(&model) || state.backend.provider != "ollama" {
        return Ok(Json(profile::not_probed(
            &model,
            "Profiles are available only for a local Ollama chat model.",
        )));
    }
    let limits =
        InventoryLimits::from_config(&state.cfg).map_err(|e| ApiError::from_err(StatusCode::BAD_GATEWAY, &e))?;
    let mut value = profile::probe(&state.backend.base_url, &model, limits, &state.backend.api_key).await;
    let tuning = state.tuning_for(&model);
    if value["state"] == "profiled" {
        let speed = tuning.as_ref().and_then(|t| t.speed.as_ref());
        value["proposed"] = crate::server::model_limits::propose(
            &value,
            speed,
            &state.cfg,
            &state.runtime_limits().web,
            &state.backend,
        );
    }
    value["auto_tune"] = json!(state.cfg.flag_is_true("models.local_llm.auto_tune"));
    value["tuning"] = json!(tuning.as_deref());
    // What a coding run will actually use, which can differ from the tuning's
    // value when the planner runs on another endpoint or model.
    value["planner_timeout_sec"] = json!(super::agent::planner_timeout_sec(&state));
    // What a chat turn on this model is held to now, computed the way chat does
    // (before a session calibrates its token ratio): configured values, lowered
    // by any tuning, under caps that grow only with a measured window above 32768.
    state.verify_window(&model).await;
    let web_total = state
        .model_web_limits(&model, state.runtime_limits().web.clone())
        .total_tokens;
    let web_chat =
        state.settings.lock().unwrap_or_else(|p| p.into_inner()).web_enabled && !state.chat_tools_unsupported(&model);
    let tool_tokens = if web_chat {
        crate::server::chat_web::offered_tool_tokens(
            crate::server::sessions::GoalWebMode::All,
            state.web.limits.typed_selection,
        )
    } else {
        0
    };
    let (prompt_limit, limit_source) = compaction::turn_prompt_limit(
        state.compact_prompt_tokens(&model, state.chat_max_tokens(&model)),
        state.prompt_cap(&model),
        web_chat.then_some(web_total),
        // The trigger counts one reply on every backend.
        state.chat_max_tokens(&model),
        tool_tokens,
        crate::server::web_search::MIN_EVIDENCE_TOKENS,
        "models.local_llm.max_tokens",
    );
    value["in_force"] = json!({
        "prompt_cap": state.prompt_cap(&model),
        "prompt_limit": prompt_limit,
        "limit_source": limit_source,
        "web_total_tokens": web_total,
        "web_total_ceiling": state.web_total_ceiling(&model),
    });
    Ok(Json(value))
}

async fn refresh_inventory(state: &AppState) -> ApiResult<Value> {
    if state.backend.provider != "ollama" {
        let value = json!({
            "endpoint": Value::Null,
            "configured_model": state.backend.model,
            "configured_state": "not_probed",
            "models": [],
            "detail": "Native Ollama inventory is available only for provider ollama.",
        });
        state.ollama.store_inventory(value.clone());
        return Ok(value);
    }
    let value = ollama::snapshot(
        &state.backend.base_url,
        &state.backend.model,
        &state.backend.api_key,
        &state.cfg,
    )
    .await
    .map_err(|e| ApiError::from_err(StatusCode::BAD_GATEWAY, &e))?;
    state.ollama.store_inventory(value.clone());
    Ok(value)
}

type StillPermitted = Arc<dyn Fn() -> bool + Send + Sync>;

pub async fn pull(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    headers: HeaderMap,
    ValidJson(req): ValidJson<OllamaPullRequest>,
) -> Response {
    let streaming = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|part| part.trim() == "text/event-stream"));
    // As a chat turn does: the pull keeps only the authority its sign-in still holds.
    let live = super::auth::sign_in_permits(&state, user, &headers, crate::common::authz::Capability::ManageModels);
    if !streaming {
        return pull_inner(state, req, None, live).await.into_response();
    }
    let (sender, receiver) = tokio::sync::mpsc::channel::<Value>(16);
    let delivery = live.clone();
    let task = tokio::spawn(async move {
        let result = pull_inner(state, req, Some(&sender), live).await;
        let event = match result {
            Ok(Json(data)) => json!({"type":"done","data":data}),
            Err(error) => {
                json!({"type":"error","status":error.status.as_u16(),"error":error.body()})
            }
        };
        let _ = sender.send(event).await;
    });
    // Also checked as events leave the channel, for those queued before a revocation.
    super::map_sse_from_channel(receiver, task, move |event| {
        (event["type"] == "error" || delivery()).then_some(event)
    })
}

fn pull_withheld() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "AUTH_REQUIRED",
        "the sign-in or account changed during this pull; its progress and result are withheld",
    )
}

async fn pull_inner(
    state: Arc<AppState>,
    req: OllamaPullRequest,
    sender: Option<&tokio::sync::mpsc::Sender<Value>>,
    live: StillPermitted,
) -> ApiResult<Json<Value>> {
    if state.backend.provider != "ollama" {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "OLLAMA_PROVIDER_REQUIRED",
            "native Ollama pull requires models.local_llm.provider ollama",
        ));
    }
    let Some(native) = ollama::native_base_url(&state.backend.base_url) else {
        return Err(ApiError::bad_request(
            ollama::OLLAMA_ERROR,
            "configured model endpoint is not a loopback Ollama origin",
        ));
    };
    let Some(_gate) = state.ollama.pull_gate.claim("ollama-pull") else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "OLLAMA_PULL_BUSY",
            "an Ollama pull is already running",
        )
        .details(json!({"cancel":"/api/ollama/pull/cancel"})));
    };
    let cancel = CancellationToken::new();
    state.ollama.register_pull(cancel.clone());
    struct ClearAbort(Arc<AppState>);
    impl Drop for ClearAbort {
        fn drop(&mut self) {
            let _ = self.0.ollama.abort_pull();
        }
    }
    let _clear = ClearAbort(state.clone());
    state
        .audit
        .log(json!({"event":"ollama_pull_started","model":req.model}));
    let limits = PullLimits::from_config(&state.cfg);
    let send = sender.cloned();
    // A client that disconnects drops this handler mid-pull, which ends the pull.
    let abandoned = state
        .audit
        .if_abandoned(json!({"event":"ollama_pull_aborted","model":req.model}));
    let result = ollama::pull_model(
        &native,
        &req.model,
        limits,
        &state.backend.api_key,
        cancel.clone(),
        |progress| {
            // The download stops at the first progress line after the starter lost it.
            if !live() {
                cancel.cancel();
            } else if let Some(tx) = &send {
                let _ = tx.try_send(json!({"type":"progress","data":progress}));
            }
        },
    )
    .await;
    abandoned.settle();
    match result {
        Ok(()) => {
            state.ollama.invalidate_inventory();
            state
                .audit
                .log(json!({"event":"ollama_pull_finished","model":req.model,"ok":true}));
            let inventory = refresh_inventory(&state)
                .await
                .unwrap_or_else(|_| json!({"configured_state":"installed"}));
            // After the last wait: the account can go while the pull ends or
            // the inventory loads. Installed, then, but not reported.
            if !live() {
                return Err(pull_withheld());
            }
            Ok(Json(json!({
                "model": req.model,
                "state": "installed",
                "inventory": inventory,
            })))
        }
        Err(err) if err.message.contains("aborted") && !live() => {
            state
                .audit
                .log(json!({"event":"ollama_pull_aborted","model":req.model,"reason":"account_revoked"}));
            Err(pull_withheld())
        }
        Err(err) if err.message.contains("aborted") => {
            state
                .audit
                .log(json!({"event":"ollama_pull_aborted","model":req.model}));
            Err(ApiError::new(
                StatusCode::CONFLICT,
                "OLLAMA_PULL_ABORTED",
                "the Ollama pull was aborted",
            ))
        }
        Err(_) => {
            state
                .audit
                .log(json!({"event":"ollama_pull_finished","model":req.model,"ok":false}));
            Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                ollama::OLLAMA_ERROR,
                "the Ollama pull did not complete",
            ))
        }
    }
}

pub async fn cancel_pull(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let cancelled = state.abort_ollama_pull();
    Ok(Json(json!({"cancelled": cancelled})))
}
