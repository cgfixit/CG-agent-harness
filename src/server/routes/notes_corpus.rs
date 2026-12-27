//! Ingest and list owner-jailed notes. Local chat retrieval only.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::server::attachments;
use crate::server::errors::ApiResult;
use crate::server::notes_corpus;
use crate::server::state::AppState;

pub async fn list_notes(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    let limits = state.notes_corpus.limits();
    let notes = tokio::task::spawn_blocking(move || state.notes_corpus.list_for_owner(&owner))
        .await
        .map_err(|_| {
            notes_corpus::ingest_error(&crate::common::errors::HarnessError::new(
                "IO_ERROR",
                "notes list worker failed",
            ))
        })?
        .map_err(|e| notes_corpus::ingest_error(&e))?;
    let mut response = notes_corpus::list_json(&notes, &limits);
    response["limits"] = json!({
        "max_files_per_request": limits.max_files_per_request,
        "max_file_bytes": limits.max_file_bytes,
        "max_pdf_bytes": limits.max_pdf_bytes,
        "max_files_per_owner": limits.max_files_per_owner,
    });
    Ok(Json(response))
}

pub async fn ingest_notes(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    req: axum::extract::Request,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    if !state.notes_corpus.limits().enabled {
        return Err(notes_corpus::ingest_error(&crate::common::errors::HarnessError::new(
            "NOTES_DISABLED",
            "the notes corpus is off (notes_corpus.enabled); existing notes can still be listed and deleted",
        )));
    }
    let Ok(permit) = state.notes_ingest_permits.clone().try_acquire_owned() else {
        return Err(notes_corpus::ingest_error(&crate::common::errors::HarnessError::new(
            "NOTES_BUSY",
            "too many notes ingests are in flight; retry shortly",
        )));
    };
    let content_type = req
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let limits = state.notes_corpus.limits();
    let limit = limits.max_request_bytes();
    let max_files = limits.max_files_per_request;
    let recheck = req.extensions().get::<super::auth::SessionRecheck>().cloned();
    // Bounded like the attachment upload: a client that trickles or never
    // finishes its body cannot hold the ingest permit indefinitely.
    let bytes = tokio::time::timeout(
        state.upload_body_timeout,
        axum::body::to_bytes(req.into_body(), limit.saturating_add(1)),
    )
    .await
    .map_err(|_| {
        notes_corpus::ingest_error(&crate::common::errors::HarnessError::new(
            "NOTES_TIMEOUT",
            "request body was not received within the upload deadline",
        ))
    })?
    .map_err(|_| {
        notes_corpus::ingest_error(&crate::common::errors::HarnessError::new(
            "NOTES_TOO_LARGE",
            "request body exceeds the notes request limit",
        ))
    })?;
    if let Some(recheck) = recheck {
        recheck.verify().await?;
    }
    let boundary = attachments::multipart_boundary(&content_type).map_err(|e| notes_corpus::ingest_error(&e))?;
    let st = state.clone();
    let task_owner = owner.clone();
    let stored = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let files = match attachments::parse_multipart_limited(&bytes, &boundary, max_files) {
            Ok(files) => files,
            Err(e) if e.code == "ATTACHMENT_TOO_MANY" => {
                return Err(crate::common::errors::HarnessError::new(
                    "NOTES_TOO_MANY",
                    "too many notes files in this request",
                )
                .detail("limit", max_files as u64));
            }
            Err(e) => return Err(e),
        };
        let stored = st
            .notes_corpus
            .store_guarded(&task_owner, &files, &|| match st.auth.as_ref() {
                Some(manager) => manager.owner_permits(&task_owner, crate::common::authz::Capability::OwnData),
                None => task_owner == "local",
            })?;
        // Ids only. Logged here, so a client that left still has it on record.
        st.audit.log(json!({
            "event": "notes_corpus_stored",
            "owner": task_owner,
            "ids": stored.iter().map(|note| note.id.as_str()).collect::<Vec<_>>(),
        }));
        Ok(stored)
    })
    .await
    .map_err(|_| {
        notes_corpus::ingest_error(&crate::common::errors::HarnessError::new(
            "IO_ERROR",
            "notes ingest worker failed",
        ))
    })?
    .map_err(|e| notes_corpus::ingest_error(&e))?;
    Ok(Json(notes_corpus::list_json(&stored, &limits)))
}

/// Removes `owner`'s notes for session clear and account deletion and returns
/// the reply field. An incomplete cleanup is audited and reported, never
/// hidden: its rows stay listed, so a live owner can retry, and the dead-owner
/// sweep retries them once the account is gone.
pub(super) fn cleanup_owner(state: &AppState, owner: &str) -> Value {
    match state.notes_corpus.unlink_owner(owner) {
        Ok(removed) => json!({"removed": removed}),
        Err(e) => {
            state.audit.log(json!({
                "event": "notes_corpus_cleanup_incomplete",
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
    }
}

#[derive(Deserialize)]
pub struct NoteId {
    id: String,
}

pub async fn delete_note(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    Path(NoteId { id }): Path<NoteId>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    let task_id = id.clone();
    tokio::task::spawn_blocking(move || {
        state.notes_corpus.unlink_id(&owner, &task_id)?;
        state
            .audit
            .log(json!({"event": "notes_corpus_deleted", "owner": owner, "id": task_id}));
        Ok(())
    })
    .await
    .map_err(|_| {
        notes_corpus::ingest_error(&crate::common::errors::HarnessError::new(
            "IO_ERROR",
            "notes delete worker failed",
        ))
    })?
    .map_err(|e: crate::common::errors::HarnessError| notes_corpus::ingest_error(&e))?;
    Ok(Json(json!({"ok": true, "id": id})))
}
