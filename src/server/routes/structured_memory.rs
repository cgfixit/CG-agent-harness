//! Guarded structured-memory facts and proposals. Suggest ≠ mutate.
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::Json;
use serde_json::{json, Value};

use crate::common::auth_store::UserSummary;
use crate::common::errors::HarnessError;
use crate::server::errors::{session_status, ApiError, ApiResult};
use crate::server::schemas::{
    StructuredConsolidationStartRequest, StructuredEpisodeSummaryRequest, StructuredFactAddRequest,
    StructuredFactDeactivateRequest, StructuredFactSelectRequest, StructuredMemoryDecisionRequest,
    StructuredMemoryProposeRequest, StructuredMemoryReasonRequest, ValidJson,
};
use crate::server::state::AppState;
use crate::server::structured_memory::{
    assemble_retrieval_facts, assemble_selected_facts, auto_consolidation_available, auto_retrieval_available,
    capture_available, consolidation_available, current_gates, disabled_status, enabled_status, merge_recall,
    recall_available, retrieval_available, valid_public_id, EpisodeDraft, FactSelection, Limits, ProposalDraft,
    RetrievalIntent, StructuredMemoryStore,
};

fn error(code: &str, message: &str) -> ApiError {
    ApiError::bad_request(code, message)
}

fn store_err(err: &HarnessError) -> ApiError {
    let status = match err.code.as_str() {
        "STRUCTURED_MEMORY_IO" => StatusCode::BAD_GATEWAY,
        "STRUCTURED_MEMORY_CHANGED"
        | "STRUCTURED_MEMORY_PROPOSAL_CHANGED"
        | "STRUCTURED_MEMORY_DISABLED"
        | "STRUCTURED_MEMORY_BUSY" => StatusCode::CONFLICT,
        "STRUCTURED_MEMORY_NOT_FOUND" | "STRUCTURED_MEMORY_PROPOSAL" => StatusCode::NOT_FOUND,
        _ => StatusCode::BAD_REQUEST,
    };
    ApiError::from_err(status, err)
}

fn require_confirm(confirm: bool) -> ApiResult<()> {
    if confirm {
        Ok(())
    } else {
        Err(error(
            "STRUCTURED_MEMORY_CONFIRM",
            "Explicit confirmation is required to mutate structured memory",
        ))
    }
}

fn owner(user: Option<axum::Extension<UserSummary>>) -> String {
    super::auth::context_owner(user)
}

/// Run synchronous store work (rusqlite) on tokio's blocking pool, so no async
/// worker waits on SQLite. A panic inside resumes on the caller, as if inline.
pub(crate) async fn off_worker<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(work).await {
        Ok(value) => value,
        Err(failed) => match failed.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(cancelled) => panic!("blocking store work did not finish: {cancelled}"),
        },
    }
}

fn require_store(state: &AppState) -> ApiResult<&StructuredMemoryStore> {
    state.structured_memory.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            "STRUCTURED_MEMORY_DISABLED",
            "structured memory is disabled; models may not create a store or mutate facts",
        )
    })
}

fn audit(state: &AppState, event: &str, owner: &str, extra: Value) {
    let mut payload = json!({"event": event, "owner_id": owner});
    if let Some(map) = extra.as_object() {
        for (key, value) in map {
            payload[key] = value.clone();
        }
    }
    state.audit.log(payload);
}

pub fn prompt_memory(
    state: &AppState,
    owner: &str,
    memory_enabled: bool,
    cloud_selected: bool,
    selections: &[FactSelection],
    intent: RetrievalIntent<'_>,
) -> (crate::server::prompts::AssembledMemory, Option<String>) {
    use crate::server::prompts::{assemble_memory_sections, MemoryBudget};
    let limits = match state.structured_memory.as_ref() {
        Some(store) => store.limits(),
        None => Limits::from_config(&state.cfg),
    };
    let budget = MemoryBudget::from_limits(limits.pinned_prompt_chars, limits.selected_fact_prompt_chars);
    // Cloud chat sends only the current message. Do not read local context or
    // claim it was injected into a request that cannot carry it.
    if cloud_selected {
        let recalled = crate::server::structured_memory::RecallResult {
            injected: Vec::new(),
            dropped: selections
                .iter()
                .map(|item| crate::server::structured_memory::DroppedSelection {
                    id: item.id.clone(),
                    reason: "cloud_chat",
                })
                .collect(),
        };
        return (assemble_memory_sections("", recalled, budget), None);
    }
    let pinned = if memory_enabled {
        state.notes.context_text()
    } else {
        String::new()
    };
    let gates = current_gates(state);
    let selected = assemble_selected_facts(state.structured_memory.as_ref(), &state.cfg, owner, selections, &gates);
    let (retrieved, retrieval_error) =
        assemble_retrieval_facts(state.structured_memory.as_ref(), &state.cfg, owner, &intent, &gates);
    // The turn goes on without retrieved facts; the log keeps why (class only).
    if let Some(code) = &retrieval_error {
        audit(
            state,
            "structured_memory_retrieval_failed",
            owner,
            json!({"error_class": code, "forced": intent.force}),
        );
    }
    let max = limits.max_selected_facts.max(limits.max_retrieval_results);
    let recalled = merge_recall(selected, retrieved, max);
    (assemble_memory_sections(&pinned, recalled, budget), retrieval_error)
}

pub fn selections_from_items(items: &[crate::server::schemas::StructuredFactSelection]) -> Vec<FactSelection> {
    items
        .iter()
        .map(|item| FactSelection {
            id: item.id.clone(),
            expected_revision: item.expected_revision,
        })
        .collect()
}

pub fn status_payload(state: &AppState, owner_id: &str) -> ApiResult<Value> {
    let mut payload = status_payload_inner(state, owner_id)?;
    payload["config_drift"] = json!(state.cfg.missing_shipped_true_flags());
    Ok(payload)
}

fn status_payload_inner(state: &AppState, owner_id: &str) -> ApiResult<Value> {
    let limits = Limits::from_config(&state.cfg);
    let gates = current_gates(state);
    if let Some(store) = state.structured_memory.as_ref() {
        let (facts, pending) = store.counts(owner_id).map_err(|e| store_err(&e))?;
        let episodes = store.episode_count(owner_id).map_err(|e| store_err(&e))?;
        let mut payload = enabled_status(
            owner_id,
            &store.limits(),
            facts,
            pending,
            capture_available(&state.cfg, true, &gates),
            episodes,
            &store.episode_health(),
        );
        payload["explicit_recall"] = json!(recall_available(&state.cfg, true, &gates));
        payload["retrieval"] = json!(retrieval_available(&state.cfg, true, &gates));
        payload["auto_retrieval"] = json!(auto_retrieval_available(&state.cfg, true, &gates));
        payload["consolidation"] = json!(consolidation_available(&state.cfg, true, &gates));
        payload["auto_consolidation"] = json!(auto_consolidation_available(&state.cfg, true, &gates));
        payload["retrieval_health"] = store.retrieval_health().as_json();
        if let Ok(Some(run)) = store.running_consolidation(owner_id) {
            payload["consolidation_health"] = json!({
                "running": true,
                "run_id": run.id,
                "state": run.state,
                "error_class": Value::Null,
            });
        } else if let Ok(runs) = store.list_consolidation_runs(owner_id) {
            payload["consolidation_health"] = json!({
                "running": false,
                "run_id": runs.first().map(|r| r.id.clone()),
                "state": runs.first().map(|r| r.state.clone()),
                "error_class": runs.first().and_then(|r| r.error_class.clone()),
            });
        }
        payload["operator_gates"] = gates.as_json();
        payload["automatic_suggestions"] = crate::server::structured_memory_suggest::status(state, owner_id);
        Ok(payload)
    } else {
        let mut payload = disabled_status(owner_id, &limits);
        payload["automatic_suggestions"] = crate::server::structured_memory_suggest::status(state, owner_id);
        Ok(payload)
    }
}

pub async fn status(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
) -> ApiResult<Json<Value>> {
    off_worker(move || Ok(Json(status_payload(&state, &owner(user))?))).await
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FactListQuery {
    q: Option<String>,
    category: Option<String>,
    limit: Option<u64>,
}

/// `/search` is FTS over every category: a `category` it would ignore is refused.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FactSearchQuery {
    q: Option<String>,
    limit: Option<u64>,
}

pub async fn list_facts(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Query(query): Query<FactListQuery>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        let owner = owner(user);
        let store = require_store(&state)?;
        let limits = store.limits();
        if query
            .q
            .as_ref()
            .is_some_and(|q| q.chars().count() > limits.max_search_query_chars)
        {
            return Err(error(
                "STRUCTURED_MEMORY_SEARCH",
                "search query exceeds the configured character bound",
            ));
        }
        let limit = query
            .limit
            .map(|n| n as usize)
            .unwrap_or(limits.max_search_results)
            .min(limits.max_search_results);
        let searching = query.q.as_ref().is_some_and(|q| !q.trim().is_empty())
            || query.category.as_ref().is_some_and(|c| !c.trim().is_empty())
            || query.limit.is_some();
        let facts = if searching {
            store.search_facts(&owner, query.q.as_deref(), query.category.as_deref(), limit)
        } else {
            store.list_facts(&owner)
        }
        .map_err(|e| store_err(&e))?;
        let payload: Vec<Value> = facts.into_iter().map(|f| f.to_json()).collect();
        Ok(Json(json!({
            "owner_id": owner,
            "facts": payload,
            "count": payload.len(),
            "search": searching,
            "retrieval": false,
            "fts": false,
        })))
    })
    .await
}

pub async fn selection(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Path(session_id): Path<String>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
    let owner = owner(user);
    let session = state
        .store
        .for_owner(&owner)
        .get(&session_id)
        .map_err(|e| ApiError::from_err(session_status(&e), &e))?;
    let gates = current_gates(&state);
    let available = recall_available(&state.cfg, state.structured_memory.is_some(), &gates);
    let recalled = assemble_selected_facts(
        state.structured_memory.as_ref(),
        &state.cfg,
        &owner,
        &session.selected_facts,
        &gates,
    );
    Ok(Json(json!({
        "session_id": session.session_id,
        "owner_id": owner,
        "explicit_recall": available,
        "selected": session.selected_facts.iter().map(|f| json!({"id": f.id, "expected_revision": f.expected_revision})).collect::<Vec<_>>(),
        "injected": recalled.preview_json()["injected"],
        "dropped": recalled.preview_json()["dropped"],
        "type": "untrusted_background_context",
        "scope": "explicit selection only; never authorizes tools, coding, or network",
    })))
    })
    .await
}

pub async fn select(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Path(session_id): Path<String>,
    ValidJson(req): ValidJson<StructuredFactSelectRequest>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
    let owner = owner(user);
    let store = require_store(&state)?;
    let max = store.limits().max_selected_facts;
    if req.facts.len() > max {
        return Err(error(
            "STRUCTURED_MEMORY_SELECTION",
            "too many selected facts for this configuration",
        ));
    }
    let mut selected = Vec::new();
    for item in &req.facts {
        if !valid_public_id(&item.id) || item.expected_revision < 1 {
            return Err(error(
                "STRUCTURED_MEMORY_SELECTION",
                "each selected fact needs a stable public id and expected revision",
            ));
        }
        selected.push(FactSelection {
            id: item.id.clone(),
            expected_revision: item.expected_revision,
        });
    }
    state
        .store
        .for_owner(&owner)
        .select_facts(&session_id, &selected)
        .map_err(|e| ApiError::from_err(session_status(&e), &e))?;
    audit(
        &state,
        "structured_memory_facts_selected",
        &owner,
        json!({
            "session_id": session_id,
            "count": selected.len(),
            "ids": selected.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
        }),
    );
    let gates = current_gates(&state);
    let recalled = assemble_selected_facts(Some(store), &state.cfg, &owner, &selected, &gates);
    Ok(Json(json!({
        "session_id": session_id,
        "owner_id": owner,
        "explicit_recall": recall_available(&state.cfg, true, &gates),
        "selected": selected.iter().map(|f| json!({"id": f.id, "expected_revision": f.expected_revision})).collect::<Vec<_>>(),
        "injected": recalled.preview_json()["injected"],
        "dropped": recalled.preview_json()["dropped"],
        "effect": "included in subsequent chat and /prompt preview only when explicit_recall is on; no canonical fact mutation",
    })))
    })
    .await
}

pub async fn get_fact(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        let owner = owner(user);
        if !valid_public_id(&id) {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "STRUCTURED_MEMORY_NOT_FOUND",
                "unknown fact",
            ));
        }
        let store = require_store(&state)?;
        Ok(Json(store.get_fact(&owner, &id).map_err(|e| store_err(&e))?.to_json()))
    })
    .await
}

pub async fn add_fact(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    ValidJson(req): ValidJson<StructuredFactAddRequest>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        require_confirm(req.confirm)?;
        let owner = owner(user);
        let store = require_store(&state)?;
        let fact = store
            .add_fact(&owner, &req.content, req.category.as_deref().unwrap_or(""), &req.reason)
            .map_err(|e| store_err(&e))?;
        audit(
            &state,
            "structured_memory_fact_added",
            &owner,
            json!({"id": fact.id, "revision": fact.revision, "content_chars": fact.content.chars().count()}),
        );
        Ok(Json(fact.to_json()))
    })
    .await
}

pub async fn deactivate_fact(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Path(id): Path<String>,
    ValidJson(req): ValidJson<StructuredFactDeactivateRequest>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        require_confirm(req.confirm)?;
        let owner = owner(user);
        let store = require_store(&state)?;
        let fact = store
            .deactivate_fact(&owner, &id, req.expected_revision, &req.reason)
            .map_err(|e| store_err(&e))?;
        audit(
            &state,
            "structured_memory_fact_deactivated",
            &owner,
            json!({"id": fact.id, "revision": fact.revision, "content_chars": fact.content.chars().count()}),
        );
        Ok(Json(fact.to_json()))
    })
    .await
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalListQuery {
    status: Option<String>,
}

pub async fn list_proposals(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Query(query): Query<ProposalListQuery>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        let owner = owner(user);
        let store = require_store(&state)?;
        let proposals = match query.status.as_deref() {
            None => store.list_proposals(&owner),
            Some("pending") => store.list_pending_proposals(&owner),
            Some(_) => {
                return Err(error(
                    "STRUCTURED_MEMORY_PROPOSAL",
                    "status filter must be pending or omitted",
                ))
            }
        }
        .map_err(|e| store_err(&e))?;
        let proposals: Vec<Value> = proposals.into_iter().map(|p| p.to_json()).collect();
        Ok(Json(
            json!({"owner_id": owner, "proposals": proposals, "count": proposals.len()}),
        ))
    })
    .await
}

pub async fn propose(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    ValidJson(req): ValidJson<StructuredMemoryProposeRequest>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        let owner = owner(user);
        let store = require_store(&state)?;
        let proposal = store
            .create_proposal(
                &owner,
                ProposalDraft {
                    action: &req.action,
                    content: req.content.as_deref(),
                    category: req.category.as_deref(),
                    target_fact_id: req.target_fact_id.as_deref(),
                    expected_revision: req.expected_revision,
                    expected_digest: req.expected_digest.as_deref(),
                    source_episode_ids: &req.source_episode_ids,
                },
            )
            .map_err(|e| store_err(&e))?;
        audit(
            &state,
            "structured_memory_proposal_created",
            &owner,
            json!({
                "id": proposal.id,
                "action": proposal.action,
                "revision": proposal.revision,
                "status": proposal.status
            }),
        );
        Ok(Json(proposal.to_json()))
    })
    .await
}

pub async fn review(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        let owner = owner(user);
        let store = require_store(&state)?;
        Ok(Json(
            store.get_proposal(&owner, &id).map_err(|e| store_err(&e))?.to_json(),
        ))
    })
    .await
}

pub async fn decide(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Path(id): Path<String>,
    ValidJson(req): ValidJson<StructuredMemoryDecisionRequest>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        require_confirm(req.confirm)?;
        let owner = owner(user);
        let store = require_store(&state)?;
        let proposal = store
            .decide_proposal(&owner, &id, &req.revision, req.apply, &req.reason)
            .map_err(|e| store_err(&e))?;
        audit(
            &state,
            "structured_memory_proposal_decision",
            &owner,
            json!({"id": proposal.id, "status": proposal.status, "action": proposal.action}),
        );
        Ok(Json(proposal.to_json()))
    })
    .await
}

pub(super) fn stage_after_exchange_guarded(
    state: &AppState,
    owner: &str,
    model: &str,
    user_chars: usize,
    assistant_chars: usize,
    sensitivity: &str,
    live: &dyn Fn() -> bool,
) -> Value {
    let gates = current_gates(state);
    if !capture_available(&state.cfg, state.structured_memory.is_some(), &gates) {
        return json!({"available": false, "staged": false});
    }
    let Some(store) = state.structured_memory.as_ref() else {
        return json!({"available": false, "staged": false});
    };
    match store.stage_episode_guarded(
        owner,
        EpisodeDraft {
            model_id: if model.is_empty() { "unknown" } else { model },
            outcome: "completed",
            user_chars,
            assistant_chars,
            sensitivity,
        },
        live,
    ) {
        Ok(episode) => {
            audit(
                state,
                "structured_memory_episode_staged",
                owner,
                json!({
                    "id": episode.id,
                    "outcome": episode.outcome,
                    "summary_chars": episode.privacy_summary.chars().count(),
                    "byte_len": episode.byte_len
                }),
            );
            json!({
                "available": true,
                "staged": true,
                "id": episode.id,
                "health": {"ok": true, "error_class": Value::Null}
            })
        }
        Err(err) => {
            audit(
                state,
                "structured_memory_episode_stage_failed",
                owner,
                json!({"error_class": err.code}),
            );
            json!({
                "available": true,
                "staged": false,
                "health": {"ok": false, "error_class": err.code}
            })
        }
    }
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EpisodeListQuery {
    #[serde(default)]
    latest_completed: bool,
}

pub async fn list_episodes(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Query(query): Query<EpisodeListQuery>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        let owner = owner(user);
        let store = require_store(&state)?;
        let episodes = if query.latest_completed {
            store
                .latest_completed_episode(&owner)
                .map(|episode| episode.into_iter().collect())
        } else {
            store.list_episodes(&owner)
        }
        .map_err(|e| store_err(&e))?;
        let episodes: Vec<Value> = episodes.into_iter().map(|e| e.to_json()).collect();
        Ok(Json(json!({
            "owner_id": owner,
            "episodes": episodes,
            "count": episodes.len(),
            "available": capture_available(&state.cfg, true, &current_gates(&state))
        })))
    })
    .await
}

pub async fn search_facts(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Query(query): Query<FactSearchQuery>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        let owner = owner(user);
        let store = require_store(&state)?;
        let gates = current_gates(&state);
        if !retrieval_available(&state.cfg, true, &gates) {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "STRUCTURED_MEMORY_RETRIEVAL_DISABLED",
                "structured retrieval is disabled; FTS search requires the retrieval gate",
            ));
        }
        let q = query.q.as_deref().unwrap_or("").trim();
        if q.chars().count() > store.limits().max_search_query_chars {
            return Err(error(
                "STRUCTURED_MEMORY_SEARCH",
                "search query exceeds the configured character bound",
            ));
        }
        let limit = query
            .limit
            .map(|n| n as usize)
            .unwrap_or(store.limits().max_retrieval_results)
            .min(store.limits().max_search_results);
        let hits = match store.search_facts_fts(&owner, q, limit) {
            Ok(hits) => hits,
            Err(err) if err.code == "STRUCTURED_MEMORY_FTS" => {
                return Ok(Json(json!({
                    "owner_id": owner,
                    "hits": [],
                    "count": 0,
                    "retrieval": true,
                    "fts": true,
                    "health": store.retrieval_health().as_json(),
                    "error_class": err.code,
                })));
            }
            Err(err) => return Err(store_err(&err)),
        };
        let payload: Vec<Value> = hits.iter().map(|h| h.to_json()).collect();
        audit(
            &state,
            "structured_memory_fts_search",
            &owner,
            json!({"count": payload.len(), "query_chars": q.chars().count()}),
        );
        Ok(Json(json!({
            "owner_id": owner,
            "hits": payload,
            "count": payload.len(),
            "retrieval": true,
            "fts": true,
            "health": store.retrieval_health().as_json(),
            "type": "untrusted_background_context",
            "scope": "search candidates only; not injected unless retrieve/auto_retrieval picks them",
        })))
    })
    .await
}

/// Change the operator gates the way `panels::commit_setting` changes a
/// setting: mutate a copy, save it, and publish it only after the save
/// succeeded, so a refused change or a failed save leaves the live gates
/// unchanged. `structured_gates_save` orders the writers, so concurrent posts
/// cannot save out of order or lose one another's change; `structured_gates` is
/// held only to copy and to publish, never across the fsync'd write, so readers
/// (`current_gates` on every chat reply and status read) never wait for a save.
/// Blocking: callers run it off the async workers.
fn commit_gates(
    state: &AppState,
    change: impl FnOnce(&mut crate::server::structured_memory::OperatorGates) -> crate::common::errors::Result<()>,
) -> ApiResult<crate::server::structured_memory::OperatorGates> {
    let _order = state.structured_gates_save.lock().unwrap_or_else(|p| p.into_inner());
    let mut next = current_gates(state);
    change(&mut next).map_err(|e| store_err(&e))?;
    next.save(&state.home)
        .map_err(|e| ApiError::from_err(StatusCode::BAD_GATEWAY, &e))?;
    *state.structured_gates.lock().unwrap_or_else(|p| p.into_inner()) = next.clone();
    Ok(next)
}

pub async fn set_gates(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    ValidJson(req): ValidJson<crate::server::schemas::StructuredMemoryGateRequest>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        let _store = require_store(&state)?;
        let owner = owner(user);
        let snapshot = commit_gates(&state, |gates| gates.set(&req.gate, req.enabled))?;
        if req.gate == "retrieval" && req.enabled {
            if let Some(store) = state.structured_memory.as_ref() {
                if let Err(err) = store.rebuild_facts_fts() {
                    audit(
                        &state,
                        "structured_memory_fts_backfill_failed",
                        &owner,
                        json!({"error_class": err.code}),
                    );
                }
            }
        }
        crate::server::structured_memory_auto::sync_worker(&state);
        audit(
            &state,
            "structured_memory_gate_set",
            &owner,
            json!({"gate": req.gate, "enabled": req.enabled}),
        );
        Ok(Json(json!({
            "owner_id": owner,
            "operator_gates": snapshot.as_json(),
            "episode_capture": capture_available(&state.cfg, true, &snapshot),
            "explicit_recall": recall_available(&state.cfg, true, &snapshot),
            "retrieval": retrieval_available(&state.cfg, true, &snapshot),
            "auto_retrieval": auto_retrieval_available(&state.cfg, true, &snapshot),
            "consolidation": consolidation_available(&state.cfg, true, &snapshot),
            "auto_consolidation": auto_consolidation_available(&state.cfg, true, &snapshot),
            "auto_suggest_chat": crate::server::structured_memory_suggest::available(
                &state,
                crate::server::structured_memory_suggest::Source::Chat,
            ),
            "auto_suggest_coding": crate::server::structured_memory_suggest::available(
                &state,
                crate::server::structured_memory_suggest::Source::Coding,
            ),
            "memory_on_unchanged": true,
        })))
    })
    .await
}

pub async fn get_episode(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        let owner = owner(user);
        if !valid_public_id(&id) {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "STRUCTURED_MEMORY_NOT_FOUND",
                "unknown episode",
            ));
        }
        let store = require_store(&state)?;
        Ok(Json(
            store.get_episode(&owner, &id).map_err(|e| store_err(&e))?.to_json(),
        ))
    })
    .await
}

pub async fn summarize_episode(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Path(id): Path<String>,
    ValidJson(req): ValidJson<StructuredEpisodeSummaryRequest>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
    require_confirm(req.confirm)?;
    let owner = owner(user);
    let store = require_store(&state)?;
    let episode = store
        .set_episode_summary(&owner, &id, &req.summary, &req.reason)
        .map_err(|e| store_err(&e))?;
    audit(
        &state,
        "structured_memory_episode_summarized",
        &owner,
        json!({"id": episode.id, "summary_chars": episode.semantic_summary.as_ref().map(|s| s.chars().count()).unwrap_or(0)}),
    );
    Ok(Json(episode.to_json()))
    })
    .await
}

pub async fn delete_episode(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Path(id): Path<String>,
    ValidJson(req): ValidJson<StructuredMemoryReasonRequest>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        require_confirm(req.confirm)?;
        let owner = owner(user);
        let store = require_store(&state)?;
        store
            .delete_episode(&owner, &id, &req.reason)
            .map_err(|e| store_err(&e))?;
        audit(&state, "structured_memory_episode_deleted", &owner, json!({"id": id}));
        Ok(Json(json!({"deleted": id, "owner_id": owner})))
    })
    .await
}

pub async fn purge_expired(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    ValidJson(req): ValidJson<StructuredMemoryReasonRequest>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        require_confirm(req.confirm)?;
        let owner = owner(user);
        let store = require_store(&state)?;
        let deleted = store
            .purge_expired_episodes(&owner, &req.reason)
            .map_err(|e| store_err(&e))?;
        audit(
            &state,
            "structured_memory_episodes_purged",
            &owner,
            json!({"deleted": deleted}),
        );
        Ok(Json(json!({"owner_id": owner, "deleted": deleted})))
    })
    .await
}

pub async fn purge_owner(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    ValidJson(req): ValidJson<StructuredMemoryReasonRequest>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        require_confirm(req.confirm)?;
        let owner = owner(user);
        let store = require_store(&state)?;
        let body = store.purge_owner(&owner, &req.reason).map_err(|e| store_err(&e))?;
        audit(
            &state,
            "structured_memory_owner_purged",
            &owner,
            json!({"counts": body["deleted"]}),
        );
        Ok(Json(body))
    })
    .await
}

pub async fn export_owner(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
) -> ApiResult<axum::response::Response> {
    off_worker(move || {
        let owner = owner(user);
        let store = require_store(&state)?;
        let export = store.export_owner(&owner).map_err(|e| store_err(&e))?;
        let html = export.html();
        Ok(axum::response::Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .body(axum::body::Body::from(html))
            .unwrap_or_else(|_| axum::response::Response::new(axum::body::Body::empty())))
    })
    .await
}

fn require_consolidation(state: &AppState) -> ApiResult<&StructuredMemoryStore> {
    let store = require_store(state)?;
    let gates = current_gates(state);
    if !consolidation_available(&state.cfg, true, &gates) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "STRUCTURED_MEMORY_DISABLED",
            "structured consolidation is disabled; selected episodes are not summarized",
        ));
    }
    Ok(store)
}

pub async fn list_consolidation(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        let owner = owner(user);
        let store = require_store(&state)?;
        let gates = current_gates(&state);
        let runs: Vec<Value> = store
            .list_consolidation_runs(&owner)
            .map_err(|e| store_err(&e))?
            .into_iter()
            .map(|r| r.to_json())
            .collect();
        Ok(Json(json!({
            "owner_id": owner,
            "runs": runs,
            "count": runs.len(),
            "consolidation": consolidation_available(&state.cfg, true, &gates),
            "auto_consolidation": auto_consolidation_available(&state.cfg, true, &gates),
        })))
    })
    .await
}

pub async fn get_consolidation(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        let owner = owner(user);
        if !valid_public_id(&id) {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "STRUCTURED_MEMORY_NOT_FOUND",
                "unknown consolidation run",
            ));
        }
        let store = require_store(&state)?;
        Ok(Json(
            store
                .get_consolidation_run(&owner, &id)
                .map_err(|e| store_err(&e))?
                .to_json(),
        ))
    })
    .await
}

pub async fn start_consolidation(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    ValidJson(req): ValidJson<StructuredConsolidationStartRequest>,
) -> ApiResult<Json<Value>> {
    let owner = owner(user);
    let store = require_consolidation(&state)?;
    if req.episode_ids.len() > store.limits().max_consolidation_episodes {
        return Err(error(
            "STRUCTURED_MEMORY_CAP",
            "too many episodes for this consolidation configuration",
        ));
    }
    let Some(_gate) = state.generation_gate.claim("consolidation") else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "STRUCTURED_MEMORY_BUSY",
            "a local model turn is already running",
        )
        .details(json!({
            "owner": state.generation_gate.owner(),
            "cancel": "/api/structured-memory/consolidation/{id}/cancel",
        })));
    };
    // why: the run lives in its own task, holding the model gate, because the
    // console abandons a request after 15 s and a local summary can take
    // longer. Dropping this handler then stops waiting, not the run: it still
    // finishes or records its failure, and its audit line is still written.
    let task = tokio::spawn(async move {
        let _gate = _gate;
        let run = match crate::server::structured_memory_consolidate::run_manual(&state, &owner, &req.episode_ids).await
        {
            Ok(run) => run,
            Err(err) => {
                // A failed run is audited too, as the automatic worker does.
                audit(
                    &state,
                    "structured_memory_consolidation",
                    &owner,
                    json!({"episode_count": req.episode_ids.len(), "error_class": err.code}),
                );
                return Err(err);
            }
        };
        audit(
            &state,
            "structured_memory_consolidation",
            &owner,
            json!({
                "id": run.id,
                "state": run.state,
                "episode_count": run.episode_ids.len(),
                "proposal_count": run.proposal_count,
                "candidate_count": run.candidate_count,
                "rejected_count": run.rejected_count,
                "error_class": run.error_class,
                "summarizer_version": run.summarizer_version,
            }),
        );
        Ok::<_, crate::common::errors::HarnessError>(run)
    });
    let run = match task.await {
        Ok(outcome) => outcome.map_err(|e| {
            let mut api = store_err(&e);
            if e.code == "STRUCTURED_MEMORY_BUSY" {
                api = ApiError::from_err(StatusCode::CONFLICT, &e);
            }
            if e.code == crate::llm::openai_chat::LLM_ERROR_CODE {
                api = ApiError::from_err(StatusCode::BAD_GATEWAY, &e);
            }
            api
        })?,
        Err(failed) => match failed.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(cancelled) => panic!("consolidation run did not finish: {cancelled}"),
        },
    };
    Ok(Json(run.to_json()))
}

pub async fn cancel_consolidation(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<UserSummary>>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    off_worker(move || {
        let owner = owner(user);
        let store = require_store(&state)?;
        let run = store.cancel_consolidation_run(&owner, &id).map_err(|e| store_err(&e))?;
        crate::server::structured_memory_suggest::remove_cancelled_input(&state, &owner, &id);
        audit(
            &state,
            "structured_memory_consolidation_cancelled",
            &owner,
            json!({"id": run.id, "state": run.state, "error_class": run.error_class}),
        );
        Ok(Json(run.to_json()))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn state_in(dir: &std::path::Path) -> Arc<AppState> {
        let home = crate::common::home::Home::at(dir.to_path_buf());
        crate::server::build_app(crate::server::AppOptions::new(home))
            .await
            .unwrap()
            .1
    }

    /// A gate save holds the save order, not the gates lock: a reader on
    /// another thread gets the current gates while the save is in flight.
    /// `change` stands in for the fsync'd write, which runs in the same window.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_readers_do_not_wait_for_a_save_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(dir.path()).await;
        let before = current_gates(&state).retrieval;
        let (entered, in_save) = std::sync::mpsc::channel::<()>();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let save = std::thread::spawn({
            let state = state.clone();
            move || {
                commit_gates(&state, move |gates| {
                    entered.send(()).unwrap();
                    held.recv().unwrap();
                    gates.set("retrieval", !before)
                })
                .map(|gates| gates.retrieval)
                .map_err(|_| "commit failed")
            }
        });
        in_save.recv().unwrap();
        let (read_tx, read_rx) = std::sync::mpsc::channel();
        let reader = state.clone();
        std::thread::spawn(move || {
            let _ = read_tx.send(current_gates(&reader).retrieval);
        });
        let read = read_rx.recv_timeout(std::time::Duration::from_secs(2));
        release.send(()).unwrap();
        assert_eq!(save.join().unwrap(), Ok(!before));
        assert_eq!(read.ok(), Some(before), "a reader waited for the save");
        assert_eq!(current_gates(&state).retrieval, !before, "published after the save");
    }

    /// Writers are still ordered, and a refused change publishes nothing:
    /// concurrent flips of two gates all land, in memory and on disk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_gate_changes_are_not_lost_and_a_refusal_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(dir.path()).await;
        let mut writers = Vec::new();
        for _ in 0..10 {
            for gate in ["retrieval", "consolidation"] {
                let state = state.clone();
                writers.push(std::thread::spawn(move || {
                    commit_gates(&state, |gates| {
                        let on = match gate {
                            "retrieval" => gates.retrieval,
                            _ => gates.consolidation,
                        };
                        gates.set(gate, !on)
                    })
                    .is_ok()
                }));
            }
        }
        for writer in writers {
            assert!(writer.join().unwrap());
        }
        // Ten flips each from false: back to false, only if no flip was lost.
        let live = current_gates(&state);
        assert_eq!((live.retrieval, live.consolidation), (false, false));
        let home = crate::common::home::Home::at(dir.path().to_path_buf());
        let saved = crate::server::structured_memory::OperatorGates::load(&home).unwrap();
        assert_eq!(saved, live, "the saved gates match the published ones");

        assert!(commit_gates(&state, |gates| gates.set("no_such_gate", true)).is_err());
        assert_eq!(current_gates(&state), live, "a refused change is not published");
    }
}
