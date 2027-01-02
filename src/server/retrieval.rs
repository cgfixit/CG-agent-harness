//! Local chat, loop and prompt preview may inline attachment bytes. Cloud,
//! and agent refuse both request ids and leftover session pins so sticky
//! pins cannot ride along on those surfaces.

use crate::common::errors::{HarnessError, Result};
use crate::server::attachments::{AttachmentStore, FENCE_CLOSE, FENCE_OPEN};
use crate::server::notes_corpus::NotesCorpus;
use crate::server::prompts::MAX_WEB_CHARS;
use crate::server::sessions::MAX_PINNED_ATTACHMENTS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetrievalSurface {
    LocalChat,
    PromptPreview,
    CloudChat,
    Loop,
    Agent,
}

impl RetrievalSurface {
    pub fn as_str(self) -> &'static str {
        match self {
            RetrievalSurface::LocalChat => "local_chat",
            RetrievalSurface::PromptPreview => "prompt_preview",
            RetrievalSurface::CloudChat => "cloud_chat",
            RetrievalSurface::Loop => "loop",
            RetrievalSurface::Agent => "agent",
        }
    }
}

pub fn allows_attachment_bytes(surface: RetrievalSurface) -> bool {
    matches!(
        surface,
        RetrievalSurface::LocalChat | RetrievalSurface::Loop | RetrievalSurface::PromptPreview
    )
}

pub fn refuse_forbidden_attachments(
    surface: RetrievalSurface,
    request_ids: &[String],
    pinned_ids_for_owner: &[String],
) -> Result<()> {
    if allows_attachment_bytes(surface) {
        return Ok(());
    }
    if request_ids.is_empty() && pinned_ids_for_owner.is_empty() {
        return Ok(());
    }
    let message = if pinned_ids_for_owner.is_empty() {
        "this surface does not receive attachment bytes (cloud / agent)"
    } else {
        "this surface does not receive attachment bytes (cloud / agent); this session keeps files from earlier local chat, so use /session unpin or /session new for cloud chat or /agent"
    };
    Err(HarnessError::new("ATTACHMENT_SURFACE_FORBIDDEN", message)
        .detail("surface", surface.as_str())
        .detail("live_pins", pinned_ids_for_owner.len()))
}

pub fn assemble_local_untrusted(
    surface: RetrievalSurface,
    attachments: &AttachmentStore,
    notes: &NotesCorpus,
    owner: &str,
    ids: &[String],
    query: Option<&str>,
) -> Result<String> {
    if !allows_attachment_bytes(surface) {
        return Ok(String::new());
    }
    let q = query.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
    let att = crate::server::attachment_index::fence_for_query(attachments, owner, ids, q)?;
    let remaining = MAX_WEB_CHARS.saturating_sub(untrusted_body_chars(&att));
    let notes_fence = notes.fence_for_query(owner, q, remaining)?;
    Ok(concat_fences(&att, &notes_fence))
}

fn untrusted_body_chars(fence: &str) -> usize {
    match (fence.find(FENCE_OPEN), fence.rfind(FENCE_CLOSE)) {
        (Some(start), Some(end)) if end > start => fence[start..end].chars().count(),
        _ => 0,
    }
}

fn concat_fences(att: &str, notes: &str) -> String {
    match (att.trim().is_empty(), notes.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => att.to_string(),
        (true, false) => notes.to_string(),
        (false, false) => format!("{}\n{}", att.trim_end(), notes.trim_start()),
    }
}

pub fn attachment_ids_for_prompt(pinned_live: &[String], request_ids: &[String]) -> Vec<String> {
    let mut ids = Vec::with_capacity(MAX_PINNED_ATTACHMENTS.min(pinned_live.len() + request_ids.len()));
    for id in pinned_live.iter().chain(request_ids) {
        if ids.iter().any(|seen| seen == id) {
            continue;
        }
        ids.push(id.clone());
        if ids.len() == MAX_PINNED_ATTACHMENTS {
            break;
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_and_preview_allow_bytes_other_surfaces_refuse_ids_or_pins() {
        assert!(allows_attachment_bytes(RetrievalSurface::LocalChat));
        assert!(allows_attachment_bytes(RetrievalSurface::PromptPreview));
        assert!(!allows_attachment_bytes(RetrievalSurface::CloudChat));
        assert!(allows_attachment_bytes(RetrievalSurface::Loop));
        assert!(!allows_attachment_bytes(RetrievalSurface::Agent));

        let ids = vec!["aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into()];
        assert!(refuse_forbidden_attachments(RetrievalSurface::LocalChat, &ids, &[]).is_ok());
        assert!(refuse_forbidden_attachments(RetrievalSurface::PromptPreview, &[], &ids).is_ok());
        assert!(refuse_forbidden_attachments(RetrievalSurface::CloudChat, &[], &[]).is_ok());
        assert!(refuse_forbidden_attachments(RetrievalSurface::Loop, &[], &[]).is_ok());
        assert!(refuse_forbidden_attachments(RetrievalSurface::Agent, &[], &[]).is_ok());

        for surface in [RetrievalSurface::CloudChat, RetrievalSurface::Agent] {
            let err = refuse_forbidden_attachments(surface, &ids, &[]).unwrap_err();
            assert_eq!(err.code, "ATTACHMENT_SURFACE_FORBIDDEN");
            assert!(err.message.contains("does not receive attachment bytes"));
            assert_eq!(err.details["surface"], surface.as_str());
            assert_eq!(err.details["live_pins"], 0);
            assert!(!err.message.contains("/session new"));
            let err = refuse_forbidden_attachments(surface, &[], &ids).unwrap_err();
            assert_eq!(err.code, "ATTACHMENT_SURFACE_FORBIDDEN");
            assert_eq!(err.details["surface"], surface.as_str());
            assert_eq!(err.details["live_pins"], 1);
            assert!(err.message.contains("does not receive attachment bytes"));
            assert!(err.message.contains("/session new"));
        }
    }

    #[test]
    fn notes_an_attachment_leaves_no_room_for_are_stated_not_dropped() {
        use crate::server::attachments::IncomingFile;
        use crate::server::notes_corpus::{NotesCorpus, NotesLimits};
        let dir = tempfile::tempdir().unwrap();
        let attachments = AttachmentStore::open(&dir.path().join("blobs")).unwrap();
        let limits = NotesLimits {
            enabled: true,
            max_files_per_owner: 8,
            max_file_bytes: 65_536,
            max_pdf_bytes: 65_536,
            max_home_bytes: 1_048_576,
            max_files_per_request: 8,
            max_concurrent_ingests: 2,
        };
        let notes = NotesCorpus::open(&dir.path().join("notes"), limits).unwrap();
        let file = |name: &str, body: String| IncomingFile {
            filename: name.into(),
            data: body.into_bytes(),
        };
        notes.store("alice", &[file("cedar.md", "cedar: 5".into())]).unwrap();
        let assemble = |body: String| {
            let ids: Vec<String> = attachments
                .store("alice", &[file("big.md", body)])
                .unwrap()
                .into_iter()
                .map(|b| b.id)
                .collect();
            assemble_local_untrusted(
                RetrievalSurface::LocalChat,
                &attachments,
                &notes,
                "alice",
                &ids,
                Some("cedar"),
            )
            .unwrap()
        };
        let roomy = assemble("word ".repeat(20));
        assert!(roomy.contains("cedar: 5"), "{roomy}");
        let full = assemble("word ".repeat(1_200));
        assert!(!full.contains("cedar: 5"));
        assert!(
            full.contains("### notes omitted (count=1, source=notes_corpus, omitted=true)"),
            "{full}"
        );
        assert!(!crate::server::attachments::holds_read_note(&full));
    }

    #[test]
    fn prompt_ids_keep_live_pins_then_request_deduped_and_capped() {
        let pinned: Vec<String> = (0..10).map(|i| format!("pin-{i}")).collect();
        let request = vec!["pin-1".into(), "new-a".into(), "new-b".into(), "new-c".into()];
        let ids = attachment_ids_for_prompt(&pinned, &request);
        assert_eq!(ids.len(), 12);
        assert_eq!(ids[0], "pin-0");
        assert_eq!(ids[9], "pin-9");
        assert_eq!(&ids[10..], &["new-a".to_string(), "new-b".to_string()]);
        assert!(!ids.contains(&"new-c".to_string()));
    }
}
