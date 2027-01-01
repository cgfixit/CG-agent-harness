//! Guarded operator persona editing. No model output is applied automatically.
use cap_std::fs::{Dir, OpenOptions};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::common::authz::{self, Capability, Role};
use crate::common::sha256_hex;
use crate::server::errors::{session_status, ApiError, ApiResult};
use crate::server::prompts::PromptInputs;
use crate::server::schemas::{StructuredFactSelection, ValidJson, Validate, MAX_SELECTED_FACTS};
use crate::server::state::AppState;

static EDIT_LOCK: Mutex<()> = Mutex::new(());
const MAX_BYTES: usize = 256 * 1024;
/// A proposal record wraps its text in JSON, which writes one character in up
/// to six bytes.
const MAX_RECORD_BYTES: usize = 6 * crate::server::prompts::SOUL_CHARS_HARD_CAP as usize + 4096;
const MAX_RECORDS: usize = 32;
/// Proposals within `MAX_RECORDS`. Every role that may propose shares them, so
/// they never take the room an administrator's save needs for its backup.
const MAX_PROPOSALS: usize = 16;
const APPLY_MARKER: &str = "soul-pending-apply.json";
fn error(code: &str, message: &str) -> ApiError {
    ApiError::bad_request(code, message)
}
fn io_error() -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "SOUL_IO",
        "Persona storage failed; inspect the current document and proposal status before retrying",
    )
}
fn valid_id(id: &str) -> bool {
    crate::common::is_lower_hex(id, 64)
}
fn read(dir: &Dir, name: &str) -> ApiResult<Option<String>> {
    read_bounded(dir, name, MAX_BYTES)
}
fn read_record(dir: &Dir, id: &str) -> ApiResult<Option<String>> {
    read_bounded(dir, &format!("{id}.json"), MAX_RECORD_BYTES)
}
fn read_bounded(dir: &Dir, name: &str, max: usize) -> ApiResult<Option<String>> {
    match dir.symlink_metadata(name) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Ok(m) if m.is_file() && !m.file_type().is_symlink() => (),
        _ => {
            return Err(error(
                "SOUL_PATH",
                "Persona files must be regular files, not links or directories",
            ))
        }
    }
    let mut text = String::new();
    dir.open(name)
        .map_err(|_| io_error())?
        .take(max as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| io_error())?;
    if text.len() > max {
        return Err(error("SOUL_TOO_LARGE", "Existing persona exceeds the editing bound"));
    }
    Ok(Some(text))
}
fn home_dir(state: &AppState) -> ApiResult<Dir> {
    Dir::open_ambient_dir(&state.home.root, cap_std::ambient_authority()).map_err(|_| io_error())
}
fn records(state: &AppState) -> ApiResult<Dir> {
    let home = home_dir(state)?;
    match home.create_dir("soul-history") {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(_) => return Err(io_error()),
    }
    if !home
        .symlink_metadata("soul-history")
        .map_err(|_| io_error())?
        .file_type()
        .is_dir()
    {
        return Err(error("SOUL_PATH", "History must be a real directory"));
    }
    home.open_dir("soul-history").map_err(|_| io_error())
}
/// The ids of the history files named `<id><suffix>`.
fn record_ids(dir: &Dir, suffix: &str) -> ApiResult<Vec<String>> {
    Ok(dir
        .entries()
        .map_err(|_| io_error())?
        .flatten()
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(suffix))
                .filter(|n| valid_id(n))
                .map(str::to_string)
        })
        .collect())
}
fn status_of(dir: &Dir, id: &str) -> Option<String> {
    let record: Value = serde_json::from_str(&read_record(dir, id).ok()??).ok()?;
    record["status"].as_str().map(str::to_string)
}
/// Whether the history has room for one more record. At a limit the oldest
/// decided proposals go first: the audit log keeps each decision. A pending
/// proposal, an interrupted one and a backup are never removed here.
fn room_for_record(dir: &Dir, is_proposal: bool) -> ApiResult<bool> {
    let mut total = dir.entries().map_err(|_| io_error())?.count();
    let proposals = record_ids(dir, ".json")?;
    let mut held = proposals.len();
    let full = |total: usize, held: usize| total >= MAX_RECORDS || (is_proposal && held >= MAX_PROPOSALS);
    if !full(total, held) {
        return Ok(true);
    }
    let mut decided: Vec<_> = proposals
        .into_iter()
        .filter(|id| matches!(status_of(dir, id).as_deref(), Some("applied" | "rejected")))
        .map(|id| format!("{id}.json"))
        .filter_map(|name| Some((dir.symlink_metadata(&name).ok()?.modified().ok()?, name)))
        .collect();
    decided.sort();
    for (_, name) in decided {
        if !full(total, held) {
            break;
        }
        dir.remove_file(&name).map_err(|_| io_error())?;
        total -= 1;
        held -= 1;
    }
    Ok(!full(total, held))
}
fn write(dir: &Dir, name: &str, content: &[u8]) -> ApiResult<()> {
    let temporary = format!(".soul-staged-{}", crate::common::random_hex(16));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| {
        let mut file = dir.open_with(&temporary, &options)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        dir.rename(&temporary, dir, name)
    })();
    if result.is_err() {
        let _ = dir.remove_file(&temporary);
    }
    result.map_err(|_| io_error())
}
fn max_chars(state: &AppState) -> usize {
    crate::server::prompts::effective_soul_max_chars(&state.cfg)
}
fn validate_content(state: &AppState, text: &str) -> ApiResult<()> {
    if text.trim().is_empty() || text.chars().count() > max_chars(state) || text.contains('\0') {
        return Err(error(
            "SOUL_CONTENT",
            "Persona must be nonempty and within the configured character bound",
        ));
    }
    if crate::common::injection::Scanner::core().count_matches(text) > 0 {
        return Err(error(
            "SOUL_INJECTION",
            "Persona matches a critical instruction-override pattern",
        ));
    }
    Ok(())
}
fn current(state: &AppState) -> ApiResult<(String, String)> {
    let content = read(&home_dir(state)?, "soul.md")?;
    let rev = content.as_deref().map(sha256_hex).unwrap_or_else(|| "missing".into());
    Ok((content.unwrap_or_default(), rev))
}

// Caller holds EDIT_LOCK. Recovery updates bookkeeping only, never soul.md.
fn recover_apply(state: &AppState) -> ApiResult<()> {
    let home = home_dir(state)?;
    let Some(text) = read(&home, APPLY_MARKER)? else {
        return Ok(());
    };
    let marker: Value = serde_json::from_str(&text).map_err(|_| io_error())?;
    let id = marker["id"].as_str().filter(|id| valid_id(id)).ok_or_else(io_error)?;
    let base = marker["base_revision"].as_str().ok_or_else(io_error)?;
    let target = marker["revision"]
        .as_str()
        .filter(|rev| valid_id(rev))
        .ok_or_else(io_error)?;
    let mut record = proposal(state, id)?;
    if !(base == "missing" || valid_id(base))
        || record["id"] != id
        || record["base_revision"] != base
        || record["revision"] != target
        || sha256_hex(record["content"].as_str().ok_or_else(io_error)?) != target
        || !matches!(record["status"].as_str(), Some("pending" | "applied" | "interrupted"))
    {
        return Err(io_error());
    }
    let actual = current(state)?.1;
    record["status"] = json!(if actual == target {
        "applied"
    } else if actual == base {
        "pending"
    } else {
        "interrupted"
    });
    persist_proposal(state, id, &record)?;
    // Keep the marker on any failure so startup or the next persona operation retries.
    home.remove_file(APPLY_MARKER).map_err(|_| io_error())?;
    state
        .audit
        .log(json!({"event":"soul_apply_recovered","id":id,"status":record["status"]}));
    Ok(())
}

pub(crate) fn recover_on_startup(state: &AppState) -> ApiResult<()> {
    let _guard = EDIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    recover_apply(state)
}

fn validate_save(state: &AppState, content: &str, expected: &str) -> ApiResult<(String, String)> {
    validate_content(state, content)?;
    let (old, actual) = current(state)?;
    if expected != actual {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "SOUL_CHANGED",
            "Persona changed since preview; reload and review it",
        ));
    }
    Ok((old, actual))
}
fn save(state: &AppState, content: &str, expected: &str) -> ApiResult<String> {
    let (old, actual) = validate_save(state, content, expected)?;
    if actual != "missing" {
        let dir = records(state)?;
        let backup = format!("{actual}.md");
        if let Some(existing) = read(&dir, &backup)? {
            if existing != old {
                return Err(error("SOUL_BACKUP", "Existing backup does not match its revision"));
            }
        } else {
            if !room_for_record(&dir, false)? {
                return Err(error(
                    "SOUL_HISTORY_FULL",
                    "History limit reached; decide pending proposals or archive old backups before saving",
                ));
            }
            write(&dir, &backup, old.as_bytes())?;
        }
    }
    write(&home_dir(state)?, "soul.md", content.as_bytes())?;
    Ok(sha256_hex(content))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct DocumentQuery {
    version: Option<String>,
}
pub async fn document(
    State(state): State<Arc<AppState>>,
    role: Option<axum::Extension<Role>>,
    Query(query): Query<DocumentQuery>,
) -> ApiResult<Json<Value>> {
    // The route admits every role that may propose an edit. History is the
    // shared-content manager's: a caller without that capability reads the
    // current document and its revision, which its own chat prompt already
    // carries, and no backup or version list. With accounts on, a request
    // without the gate's parsed role is refused rather than trusted.
    let manages = match (&state.auth, role) {
        (None, _) => true,
        (Some(_), Some(axum::Extension(role))) => authz::grants(role, Capability::ManageSharedContent),
        (Some(_), None) => false,
    };
    if !manages && query.version.is_some() {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "AUTH_PERMISSION_DENIED",
            "persona history needs an administrator",
        ));
    }
    // Every persona operation reads, fsyncs and renames files under
    // EDIT_LOCK: run it off the async workers, lock included.
    super::structured_memory::off_worker(move || {
        let _guard = EDIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        recover_apply(&state)?;
        let (content, rev) = if let Some(id) = query.version {
            if !valid_id(&id) {
                return Err(error("SOUL_VERSION", "Invalid version"));
            }
            let text = read(&records(&state)?, &format!("{id}.md"))?
                .ok_or_else(|| error("SOUL_VERSION", "No such version"))?;
            (text, id)
        } else {
            current(&state)?
        };
        let scope = "chat persona only; fixed contracts and coding planner are separate";
        if !manages {
            return Ok(Json(
                json!({"content":content,"revision":rev,"max_chars":max_chars(&state),"scope":scope}),
            ));
        }
        let (mut versions, mut pending) = (Vec::new(), Vec::new());
        if home_dir(&state)?.symlink_metadata("soul-history").is_ok() {
            let dir = records(&state)?;
            versions = record_ids(&dir, ".md")?;
            versions.truncate(MAX_RECORDS);
            pending = record_ids(&dir, ".json")?;
            pending.retain(|id| status_of(&dir, id).as_deref() == Some("pending"));
        }
        Ok(Json(
            json!({"content":content,"revision":rev,"max_chars":max_chars(&state),"versions":versions,
                "pending_proposals":pending,"scope":scope}),
        ))
    })
    .await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditRequest {
    content: String,
    base_revision: String,
    reason: String,
    #[serde(default)]
    confirm: bool,
}
impl Validate for EditRequest {
    fn validate(&self) -> Vec<String> {
        if self.content.len() > MAX_BYTES
            || crate::common::is_visibly_blank(&self.reason)
            || self.reason.len() > 1000
            || !(self.base_revision == "missing" || valid_id(&self.base_revision))
        {
            vec!["content, base_revision, reason".into()]
        } else {
            vec![]
        }
    }
}
pub async fn edit(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<EditRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    if !req.confirm {
        return Err(error("SOUL_CONFIRM", "Explicit confirmation is required"));
    }
    super::structured_memory::off_worker(move || {
        let _guard = EDIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        recover_apply(&state)?;
        let rev = save(&state, &req.content, &req.base_revision)?;
        // The persona is shared by every account: audited with who changed it.
        state
            .audit
            .log(json!({"event":"soul_human_edit","owner":owner,"revision":rev,"reason_chars":req.reason.trim().chars().count()}));
        Ok(Json(json!({"revision":rev,"saved":true})))
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PreviewRequest {
    session_id: Option<String>,
    soul_content: Option<String>,
    #[serde(default)]
    selected_facts: Option<Vec<StructuredFactSelection>>,
    #[serde(default)]
    retrieve: bool,
    #[serde(default)]
    retrieve_query: Option<String>,
    #[serde(default)]
    attachment_ids: Vec<String>,
}
impl Validate for PreviewRequest {
    fn validate(&self) -> Vec<String> {
        let mut bad = Vec::new();
        if self.soul_content.as_ref().is_some_and(|s| s.len() > MAX_BYTES) {
            bad.push("soul_content".into());
        }
        if self
            .selected_facts
            .as_ref()
            .is_some_and(|facts| facts.len() > MAX_SELECTED_FACTS || facts.iter().any(StructuredFactSelection::invalid))
        {
            bad.push("selected_facts".into());
        }
        if self
            .retrieve_query
            .as_ref()
            .is_some_and(|q| q.chars().count() > crate::server::schemas::MAX_STRUCTURED_FACT_CHARS)
        {
            bad.push("retrieve_query".into());
        }
        if self.attachment_ids.len() > crate::server::attachments::MAX_FILES_PER_REQUEST
            || self.attachment_ids.iter().any(|id| uuid::Uuid::parse_str(id).is_err())
        {
            bad.push("attachment_ids".into());
        }
        bad
    }
}
pub async fn preview(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<PreviewRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user.clone());
    // A restricted chat policy (`auditor`) previews the prompt its
    // chat would get: no persona, memory, attachments, skills or web context.
    let chat_policy = crate::common::authz::ChatPolicy::for_user(user.as_ref().map(|u| &u.0));
    if (!chat_policy.persona && req.soul_content.is_some())
        || (!chat_policy.attachments && !req.attachment_ids.is_empty())
        || (!chat_policy.memory && (req.retrieve || req.retrieve_query.is_some() || req.selected_facts.is_some()))
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "AUTH_PERMISSION_DENIED",
            "auditor previews only its own local chat prompt",
        ));
    }
    // The session read blocks, as in `get_session`: off the async worker.
    let session = {
        let (state, owner, id) = (Arc::clone(&state), owner.clone(), req.session_id.clone());
        super::structured_memory::off_worker(move || id.map(|id| state.store.for_owner(&owner).get(&id)).transpose())
            .await
            .map_err(|e| ApiError::from_err(session_status(&e), &e))?
    };
    if let Some(content) = &req.soul_content {
        validate_content(&state, content)?;
    }
    let settings = state.settings.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let web_enabled = session.as_ref().map_or(settings.web_enabled, |s| {
        s.chat_web_mode(settings.web_enabled).enabled()
    });
    let web = if !chat_policy.web {
        String::new()
    } else {
        // The same saved-page read the turn makes: off the async worker.
        let (web, owner) = (state.web_snapshot(), owner.clone());
        super::structured_memory::off_worker(move || web.context_text(web_enabled, &owner)).await
    };
    let selections = if !chat_policy.memory {
        Vec::new()
    } else {
        req.selected_facts
            .as_ref()
            .map(|items| super::structured_memory::selections_from_items(items))
            .unwrap_or_else(|| session.as_ref().map(|s| s.selected_facts.clone()).unwrap_or_default())
    };
    // Fact recall and retrieval read SQLite: run them off the async worker.
    let (assembled, retrieval_error) = {
        let (state, owner, selections) = (state.clone(), owner.clone(), selections.clone());
        let (force, query) = (req.retrieve, req.retrieve_query.clone());
        let memory_enabled = settings.memory_enabled && chat_policy.memory;
        super::structured_memory::off_worker(move || {
            super::structured_memory::prompt_memory(
                &state,
                &owner,
                memory_enabled,
                !chat_policy.memory,
                &selections,
                crate::server::structured_memory::RetrievalIntent {
                    force,
                    query: query.as_deref(),
                    message: None,
                },
            )
        })
        .await
    };
    let memory_budget = assembled.budget;
    let soul_path = state.home.soul_path();
    let selected = if !chat_policy.skills {
        Vec::new()
    } else {
        // Each selected skill is a file read: off the async worker.
        let state = state.clone();
        let ids = session.as_ref().map(|s| s.selected_skills.clone()).unwrap_or_default();
        super::structured_memory::off_worker(move || super::skills::resolve(&state, &ids)).await?
    };
    let pinned_ids = if !chat_policy.attachments {
        Vec::new()
    } else {
        session.as_ref().map(|s| s.pinned_ids_for(&owner)).unwrap_or_default()
    };
    crate::server::retrieval::refuse_forbidden_attachments(
        crate::server::retrieval::RetrievalSurface::PromptPreview,
        &req.attachment_ids,
        &pinned_ids,
    )
    .map_err(|e| crate::server::attachments::upload_error(&e))?;
    let live_pins = super::core::live_pins(&state, &owner, pinned_ids.clone()).await;
    let ids = crate::server::retrieval::attachment_ids_for_prompt(&live_pins, &req.attachment_ids);
    let attachment_fence = if !chat_policy.attachments {
        String::new()
    } else {
        // Blocking: verified rereads hash every blob and may run PDF extraction.
        let (st, owner, ids, query) = (state.clone(), owner.clone(), ids.clone(), req.retrieve_query.clone());
        tokio::task::spawn_blocking(move || {
            crate::server::retrieval::assemble_local_untrusted(
                crate::server::retrieval::RetrievalSurface::PromptPreview,
                &st.attachments,
                &st.notes_corpus,
                &owner,
                &ids,
                query.as_deref(),
            )
        })
        .await
        .map_err(|_| crate::server::attachments::upload_error(&crate::common::pdf_text::refusal("PDF_WORKER_FAILED")))?
        .map_err(|e| crate::server::attachments::upload_error(&e))?
    };
    // Shown, not consumed: the next local chat turn of this session takes it.
    let diag = match session.as_ref() {
        Some(session) => super::diag::excerpt_for_turn(
            &state,
            user.as_ref().map(|u| &u.0),
            &owner,
            &session.session_id,
            crate::server::diag_reader::Surface::Preview,
        )?,
        None => None,
    };
    let chat_web_mode = if !chat_policy.web {
        crate::server::sessions::GoalWebMode::Off
    } else {
        // As chat decides it: a model that takes no tools gets no web prompt.
        let web = settings.web_enabled && !state.chat_tools_unsupported(&state.current_model());
        session.as_ref().map_or(web.into(), |s| s.chat_web_mode(web))
    };
    // A restricted policy gets the manual but not live state (home path, soul
    // state).
    let live_block = if !chat_policy.live_state {
        None
    } else {
        state.live_state_block(
            &state.current_model(),
            settings.web_enabled,
            chat_web_mode,
            session.as_ref().and_then(|s| s.style.as_deref()),
            settings.soul_enabled,
            session.as_ref().map(|s| s.session_id.as_str()),
        )
    };
    // The preview has no new message: match the manual against the retrieval
    // query, else the session's last user turn.
    let manual_query = req.retrieve_query.clone().or_else(|| {
        session.as_ref().and_then(|s| {
            s.messages
                .iter()
                .rev()
                .find(|m| m.role == "user")
                .map(|m| m.text.clone())
        })
    });
    let manual = manual_query.and_then(|query| state.self_knowledge.select(&query));
    let web_reads = match session.as_ref().filter(|_| chat_web_mode.enabled()) {
        Some(s) => {
            let rows = state.runtime_limits().web.carry_forward_sources;
            crate::server::web_ledger::carried_web_reads(&state.web, s, rows).await
        }
        None => None,
    };
    let inputs = PromptInputs {
        selected_skills: &selected,
        soul_enabled: settings.soul_enabled && chat_policy.persona,
        soul_path: &soul_path,
        soul_max_chars: max_chars(&state),
        soul_override: req.soul_content.as_deref(),
        style_name: session.as_ref().and_then(|s| s.style.as_deref()),
        goal: session.as_ref().map(|s| s.goal.as_str()),
        web_context: Some(&web),
        memory: Some(&assembled),
        memory_enabled: settings.memory_enabled && chat_policy.memory,
        auto_suggest_chat: chat_policy.memory
            && crate::server::structured_memory_suggest::available(
                &state,
                crate::server::structured_memory_suggest::Source::Chat,
            ),
        auto_suggest_coding: chat_policy.memory
            && crate::server::structured_memory_suggest::available(
                &state,
                crate::server::structured_memory_suggest::Source::Coding,
            ),
        chat_web_mode,
        typed_selection: state.web.limits.typed_selection,
        web_enabled: settings.web_enabled,
        attachment_fence: Some(attachment_fence.as_str()),
        live_state: live_block.as_deref(),
        self_manual: manual.as_ref().map(|selection| selection.block.as_str()),
        diag_context: diag.as_ref().map(|staged| staged.block.as_str()),
        web_reads: web_reads.as_deref(),
    };
    // The next local chat turn: its system prompt, then the context it sends
    // fenced ahead of the new message, shown under its own preamble.
    // The persona and style files are read once, on the blocking pool. The
    // soul state reported below is that same read.
    let request = inputs.file_request();
    let files = super::structured_memory::off_worker(move || request.load()).await;
    let soul_load = json!(files.soul);
    let (composed, turn_context) = crate::server::prompts::compose_prompt_parts_with(&inputs, files);
    let turn_context = crate::server::prompts::with_turn_context(&turn_context, "");
    let prompt = if turn_context.is_empty() {
        composed.prompt
    } else {
        format!("{}\n\n{}", composed.prompt, turn_context.trim_end())
    };
    // The load result of this very composition: the overlay is read once,
    // so the reported state cannot disagree with the prompt shown.
    let style_load = composed.style;
    let sections: Vec<Value> = selected
        .iter()
        .map(|(id, body)| {
            json!({"id":id,"origin":format!("skills/{id}/SKILL.md"),
                "chars":body.chars().count(),"sha256":crate::common::sha256_hex(body)})
        })
        .collect();
    Ok(Json(
        json!({"prompt":prompt,"discipline_sections":[],"selected_skill_sections":sections,
        "soul":soul_load,
        // The effective load state, not just the persisted name: an overlay
        // that was deleted, made unreadable, oversized or now trips the
        // injection scanner is omitted from the prompt, and the preview says
        // so instead of presenting the stale name as active.
        "style": {
            "name": session.as_ref().and_then(|s| s.style.clone()),
            "origin": style_load.as_ref().and_then(|load| load.origin),
            "loaded": style_load.as_ref().is_some_and(|load| load.loaded),
            "truncated": style_load.as_ref().is_some_and(|load| load.truncated),
            "unavailable_reason": style_load.as_ref().and_then(|load| load.unavailable_reason),
        },
        "candidate":req.soul_content.is_some(),
        "self_manual": manual.as_ref().map(|selection| json!({
            "chunks": selection.ids,
            "chars": selection.chars,
            "sha256": state.self_knowledge.manual.as_ref().map(|index| index.sha256.clone()),
        })),
        "live_state": live_block.is_some(),
        "diag": diag.as_ref().map(|staged| json!({"source":"diag","file":staged.file,"chars":staged.chars,"sha256":staged.sha256})),
        "limits":{"goal":2000,"web":4000,"memory":crate::server::prompts::MAX_MEMORY_CHARS,"pinned_reserved":memory_budget.pinned_reserved,"facts_reserved":memory_budget.facts_reserved,"soul":max_chars(&state)},
        "structured_facts":{
            "explicit_recall": crate::server::structured_memory::recall_available(&state.cfg, state.structured_memory.is_some(), &crate::server::structured_memory::current_gates(&state)),
            "retrieval": crate::server::structured_memory::retrieval_available(&state.cfg, state.structured_memory.is_some(), &crate::server::structured_memory::current_gates(&state)),
            "auto_retrieval": crate::server::structured_memory::auto_retrieval_available(&state.cfg, state.structured_memory.is_some(), &crate::server::structured_memory::current_gates(&state)),
            "retrieve": req.retrieve,
            "retrieval_error": retrieval_error,
            "requested": selections.iter().map(|f| json!({"id": f.id, "expected_revision": f.expected_revision})).collect::<Vec<_>>(),
            "injected": assembled.recalled.preview_json()["injected"],
            "dropped": assembled.recalled.preview_json()["dropped"],
            "budget": {
                "total": assembled.combined.chars().count(),
                "pinned_used": assembled.pinned.chars().count(),
                "facts_used": assembled.facts.chars().count(),
                "pinned_reserved": memory_budget.pinned_reserved,
                "facts_reserved": memory_budget.facts_reserved
            }
        },
        "scope":"Local chat system prompt snapshot; cloud chat and the coding planner omit it. Persona, goal and selected facts never authorize execution."}),
    ))
}

pub async fn propose(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ValidJson(req): ValidJson<EditRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    super::structured_memory::off_worker(move || {
        let _guard = EDIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        recover_apply(&state)?;
        validate_content(&state, &req.content)?;
        if current(&state)?.1 != req.base_revision {
            return Err(error("SOUL_CHANGED", "Reload current persona before proposing"));
        }
        let dir = records(&state)?;
        if !room_for_record(&dir, true)? {
            return Err(error(
                "SOUL_HISTORY_FULL",
                "Proposal limit reached; an administrator must apply or reject pending proposals first",
            ));
        }
        let id = crate::common::random_hex(32);
        let proposal = json!({"id":id,"content":req.content,"base_revision":req.base_revision,"revision":sha256_hex(&req.content),"status":"pending","origin":"operator-submitted proposal; may contain model-authored text"});
        write(
            &dir,
            &format!("{id}.json"),
            serde_json::to_string_pretty(&proposal).unwrap().as_bytes(),
        )
        .map_err(|_| io_error())?;
        state.audit.log(
            json!({"event":"soul_proposal_submitted","owner":owner,"id":id,"revision":proposal["revision"],
                "reason_chars":req.reason.trim().chars().count()}),
        );
        Ok(Json(proposal))
    })
    .await
}
fn proposal(state: &AppState, id: &str) -> ApiResult<Value> {
    if !valid_id(id) {
        return Err(error("SOUL_PROPOSAL", "Invalid proposal identifier"));
    }
    serde_json::from_str(&read_record(&records(state)?, id)?.ok_or_else(|| error("SOUL_PROPOSAL", "No such proposal"))?)
        .map_err(|_| io_error())
}
pub async fn review(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    super::structured_memory::off_worker(move || {
        let _guard = EDIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        recover_apply(&state)?;
        Ok(Json(proposal(&state, &id)?))
    })
    .await
}
fn persist_proposal(state: &AppState, id: &str, record: &Value) -> ApiResult<()> {
    write(
        &records(state)?,
        &format!("{id}.json"),
        serde_json::to_string_pretty(record).unwrap().as_bytes(),
    )
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionRequest {
    revision: String,
    reason: String,
    #[serde(default)]
    confirm: bool,
    apply: bool,
}
impl Validate for DecisionRequest {
    fn validate(&self) -> Vec<String> {
        if !valid_id(&self.revision) || crate::common::is_visibly_blank(&self.reason) || self.reason.len() > 1000 {
            vec!["revision, reason".into()]
        } else {
            vec![]
        }
    }
}
pub async fn decide(
    State(state): State<Arc<AppState>>,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    Path(id): Path<String>,
    ValidJson(req): ValidJson<DecisionRequest>,
) -> ApiResult<Json<Value>> {
    let owner = super::auth::context_owner(user);
    if !req.confirm {
        return Err(error("SOUL_CONFIRM", "Explicit confirmation is required"));
    }
    super::structured_memory::off_worker(move || {
        let _guard = EDIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        recover_apply(&state)?;
        let mut record = proposal(&state, &id)?;
        let content = record["content"].as_str().ok_or_else(io_error)?;
        if record["status"] != "pending"
            || record["id"] != id
            || record["revision"] != req.revision
            || sha256_hex(content) != req.revision
        {
            return Err(error(
                "SOUL_PROPOSAL_CHANGED",
                "Proposal is no longer the reviewed pending revision",
            ));
        }
        if req.apply {
            validate_save(&state, content, record["base_revision"].as_str().ok_or_else(io_error)?)?;
            // Persist intent before replacing the document. No recovery path applies text.
            let marker = json!({"id":id,"base_revision":record["base_revision"],"revision":req.revision});
            write(
                &home_dir(&state)?,
                APPLY_MARKER,
                serde_json::to_string(&marker).unwrap().as_bytes(),
            )?;
            save(&state, content, record["base_revision"].as_str().ok_or_else(io_error)?)?;
        }
        record["status"] = json!(if req.apply { "applied" } else { "rejected" });
        persist_proposal(&state, &id, &record)?;
        if req.apply {
            home_dir(&state)?.remove_file(APPLY_MARKER).map_err(|_| io_error())?;
        }
        state
            .audit
            .log(json!({"event":"soul_proposal_decision","owner":owner,"id":id,"status":record["status"],"reason_chars":req.reason.trim().chars().count()}));
        Ok(Json(record))
    })
    .await
}
