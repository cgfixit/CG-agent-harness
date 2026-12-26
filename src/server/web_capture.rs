//! Opt-in evaluation capture. Raw tool text stays outside the content-free audit.
//!
//! `capture.jsonl` is yara-gate's replay input (`yara-gate replay
//! capture.jsonl`), so it keeps that schema 1 and only its keys: yara-gate
//! refuses an unknown key or version. Each record also gets one line in
//! `pages.jsonl` with the same `source_id` (#1323): the chat session and web
//! turn that produced it, and for a read the whole extracted page its passages
//! came from, so `examples/research_replay.rs convert` can rebuild one
//! question's replay input without the web cache. Both lines are appended
//! under one lease, or neither is.
use super::{state::AppState, web_search::Page};
use crate::common::{random_hex, sha256_hex};
use serde_json::json;
use std::{path::Path, sync::Arc};

const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// yara-gate's capture schema; `capture.jsonl` never carries another.
const SCHEMA_VERSION: u64 = 1;
/// `pages.jsonl`, read only by this repository's converter.
const PAGES_SCHEMA_VERSION: u64 = 1;
/// A fetched page keeps its extracted text up to this size. A longer one keeps
/// its metadata and says `text_omitted`, so the record still fits a line.
const MAX_PAGE_TEXT_BYTES: usize = 4 * 1024 * 1024;
/// Both files together.
#[cfg(unix)]
const MAX_CAPTURE_BYTES: u64 = 128 * 1024 * 1024;

pub(super) struct Pending {
    pub channel: &'static str,
    pub text: String,
    pub original_sha256: Option<String>,
    /// The whole page a fetch selected `text` from; `None` for other channels.
    pub page: Option<Page>,
}

/// Which chat session and web turn a record came from. One turn's records
/// share `turn_id`; it means nothing outside this file.
#[derive(Clone)]
pub(super) struct Run {
    pub session_id: String,
    pub turn_id: String,
}

impl Run {
    pub fn new(session_id: &str) -> Self {
        Self {
            session_id: session_id.to_string(),
            turn_id: random_hex(16),
        }
    }
}

fn page_record(page: &Page) -> serde_json::Value {
    let mut record = json!({
        "url": page.url, "title": page.title, "status": page.status,
        "content_type": page.content_type, "fetched_at": page.fetched_at,
        "content_hash": page.content_hash,
    });
    if page.text.len() <= MAX_PAGE_TEXT_BYTES {
        record["text"] = json!(page.text);
    } else {
        record["text_omitted"] = json!("over_cap");
    }
    record
}

/// Called only after the model call succeeds, with the exact tool strings it received.
/// A capture failure changes no admission or model response; its audit row names no text
/// and is written with the capture: Stop or a closed tab drops the turn, not the files.
pub(super) async fn delivered(state: &Arc<AppState>, run: &Run, pending: Vec<Pending>) {
    if pending.is_empty() {
        return;
    }
    let (run, recorder) = (run.clone(), state.clone());
    let directory = state.home.data_dir().join("web-capture");
    let captured = tokio::task::spawn_blocking(move || {
        for item in pending {
            let source_id = random_hex(16);
            let digest = sha256_hex(&item.text);
            let (policy, name, extractor) = match item.channel {
                "search-listing" => ("agent-ingest", "tool-result.json", "harness-tool-json"),
                "restored-passages" => ("agent-document", "passage.json", "harness-restored-passage"),
                _ => ("agent-document", "tool-result.json", "harness-tool-json"),
            };
            let mut record = json!({
                "schema_version": SCHEMA_VERSION, "source_id": source_id, "channel": item.channel,
                "name": name, "policy": policy, "text": item.text,
                "text_sha256": digest, "extractor": extractor,
                "extractor_version": env!("CARGO_PKG_VERSION"), "actual_decision": "admitted"
            });
            if let Some(original) = item.original_sha256 {
                record["original_sha256"] = json!(original);
            }
            let mut sidecar = json!({
                "schema_version": PAGES_SCHEMA_VERSION, "source_id": source_id,
                "run": {"session_id": run.session_id, "turn_id": run.turn_id},
            });
            if let Some(page) = &item.page {
                sidecar["page"] = page_record(page);
            }
            let line = |value: &serde_json::Value| {
                serde_json::to_vec(value)
                    .ok()
                    .filter(|line| line.len() < MAX_LINE_BYTES)
            };
            let written = line(&record)
                .zip(line(&sidecar))
                .is_some_and(|(line, sidecar)| append(&directory, &line, &sidecar).is_ok());
            recorder.audit.log(
                json!({"event":"web_capture", "source_id":source_id, "channel":item.channel,
                    "text_sha256":digest, "written":written}),
            );
        }
    })
    .await;
    if captured.is_err() {
        state.audit.log(json!({"event":"web_capture", "written":false}));
    }
}

#[cfg(unix)]
fn refused() -> std::io::Error {
    std::io::Error::other("private capture storage unavailable")
}

/// Appends `line` to `capture.jsonl` and `sidecar` to `pages.jsonl`: both, or
/// neither when a check or a write fails.
#[cfg(unix)]
fn append(directory: &Path, line: &[u8], sidecar: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    let created = match builder.create(directory) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(error) => return Err(error),
    };
    // The operator controls the home. Do not repair an unsafe pre-existing capture sink.
    let meta = std::fs::symlink_metadata(directory)?;
    // SAFETY: geteuid has no arguments.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(refused());
    }
    #[cfg(target_os = "macos")]
    {
        use crate::common::credential_store::macos_acl;
        use std::os::fd::AsRawFd;
        let handle = std::fs::File::open(directory)?;
        if created {
            macos_acl::clear_inherited_acl(handle.as_raw_fd())?;
        }
        if macos_acl::fd_has_acl_entries(handle.as_raw_fd()) != Some(false) {
            return Err(refused());
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = created;
    let _lease = crate::common::file_lease::FileLease::acquire(&directory.join("capture.lock"), true)?;
    // Both files pass every check before either is written.
    let (mut capture, capture_len) = open_private(&directory.join("capture.jsonl"), uid)?;
    let (mut pages, pages_len) = open_private(&directory.join("pages.jsonl"), uid)?;
    let added = (line.len() + sidecar.len() + 2) as u64;
    if capture_len.saturating_add(pages_len).saturating_add(added) > MAX_CAPTURE_BYTES {
        return Err(refused());
    }
    if let Err(error) = write_line(&mut capture, line).and_then(|()| write_line(&mut pages, sidecar)) {
        // A short append must not turn the next receipt into a malformed JSONL
        // row, nor leave one file ahead of the other. The lease covers both.
        capture.set_len(capture_len).and(pages.set_len(pages_len))?;
        return Err(error);
    }
    Ok(())
}

#[cfg(unix)]
fn write_line(file: &mut std::fs::File, line: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    file.write_all(line).and_then(|()| file.write_all(b"\n"))
}

/// Opens one capture file for append, refusing anything but a private regular
/// file this user owns; returns it with its length.
#[cfg(unix)]
fn open_private(path: &Path, uid: u32) -> std::io::Result<(std::fs::File, u64)> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
        return Err(refused());
    }
    #[cfg(target_os = "macos")]
    {
        use crate::common::credential_store::macos_acl;
        use std::os::fd::AsRawFd;
        if meta.len() == 0 {
            macos_acl::clear_inherited_acl(file.as_raw_fd())?;
        }
        if macos_acl::fd_has_acl_entries(file.as_raw_fd()) != Some(false) {
            return Err(refused());
        }
    }
    Ok((file, meta.len()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn capture_and_pages_append_together_or_not_at_all() {
        use std::os::unix::fs::OpenOptionsExt;
        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join("capture");
        let line = br#"{"text":"quoted \\" example"}"#;
        let sidecar = br#"{"source_id":"a"}"#;
        append(&directory, line, sidecar).unwrap();
        let capture = directory.join("capture.jsonl");
        let pages = directory.join("pages.jsonl");
        let both = || (std::fs::read(&capture).unwrap(), std::fs::read(&pages).unwrap());
        let once = ([line.as_slice(), b"\n"].concat(), [sidecar.as_slice(), b"\n"].concat());
        assert_eq!(both(), once);
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let restore = |path: &Path, bytes: &[u8]| {
            let _ = std::fs::remove_file(path);
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .unwrap()
                .write_all(bytes)
                .unwrap();
        };
        use std::io::Write;
        for (path, kept) in [(&capture, &once.0), (&pages, &once.1)] {
            assert_eq!(mode(path), 0o600);
            // Every refusal of either file leaves both as they were.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(append(&directory, line, sidecar).is_err());
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(both(), once);
            let linked = home.path().join("linked");
            std::fs::hard_link(path, &linked).unwrap();
            assert!(append(&directory, line, sidecar).is_err());
            std::fs::remove_file(linked).unwrap();
            assert_eq!(both(), once);
            let target = home.path().join("target");
            std::fs::write(&target, b"unchanged").unwrap();
            std::fs::remove_file(path).unwrap();
            symlink(&target, path).unwrap();
            assert!(append(&directory, line, sidecar).is_err());
            assert_eq!(std::fs::read(&target).unwrap(), b"unchanged");
            restore(path, kept);
            assert_eq!(both(), once);
        }
        // The cap counts both files together.
        let room = MAX_CAPTURE_BYTES - (once.0.len() + once.1.len()) as u64;
        let pages_file = std::fs::OpenOptions::new().write(true).open(&pages).unwrap();
        pages_file.set_len(once.1.len() as u64 + room - 1).unwrap();
        assert!(append(&directory, line, sidecar).is_err());
        pages_file.set_len(once.1.len() as u64).unwrap();
        assert_eq!(both(), once);
        append(&directory, line, sidecar).unwrap();
        assert_eq!(
            std::fs::read(&pages).unwrap(),
            [once.1.clone(), once.1.clone()].concat()
        );
        let linked_directory = home.path().join("linked-directory");
        symlink(&directory, &linked_directory).unwrap();
        assert!(append(&linked_directory, line, sidecar).is_err());
    }

    /// Stop, a deadline or a closed tab drops the turn, but not a capture it
    /// already handed to the blocking pool. Page text kept on disk is on record.
    #[test]
    fn a_capture_stored_after_its_turn_was_dropped_is_audited() {
        use std::future::Future;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let home = crate::common::home::Home::at(tmp.path().to_path_buf());
            let (_, state) = crate::server::build_app(crate::server::AppOptions::new(home))
                .await
                .unwrap();
            let run = Run::new("session");
            let pending = vec![Pending {
                channel: "tool-result",
                text: "captured".into(),
                original_sha256: None,
                page: None,
            }];
            // The pool's one thread is busy, so the turn is dropped while its capture waits.
            let (held, released) = std::sync::mpsc::channel::<()>();
            tokio::task::spawn_blocking(move || released.recv());
            let mut turn = Box::pin(delivered(&state, &run, pending));
            let waiting = std::future::poll_fn(|cx| std::task::Poll::Ready(turn.as_mut().poll(cx).is_pending()));
            assert!(waiting.await);
            drop(turn);
            drop(held);
            tokio::task::spawn_blocking(|| ()).await.unwrap();

            let stored = std::fs::read_to_string(state.home.data_dir().join("web-capture/capture.jsonl")).unwrap();
            assert_eq!(stored.lines().count(), 1);
            state.audit.flush_async().await;
            let audit = std::fs::read_to_string(state.audit.path()).unwrap();
            assert_eq!(audit.matches("\"web_capture\"").count(), 1);
            assert!(!audit.contains("captured"), "the audit names no text");
        });
    }

    #[test]
    fn a_page_keeps_its_text_up_to_the_cap_and_never_its_links() {
        let page = |text: String| Page {
            url: "https://docs.invalid/a".into(),
            title: "A".into(),
            content_hash: sha256_hex(&text),
            original_sha256: Some("b".repeat(64)),
            chars: text.len(),
            text,
            links: vec!["https://docs.invalid/private-link".into()],
            status: 200,
            content_type: "text/plain".into(),
            bytes: 0,
            transfer_bytes: 0,
            fetched_at: 1.0,
            extraction_version: 1,
            policy_revision: "a".repeat(64),
            etag: Some("etag".into()),
            last_modified: None,
            via: None,
        };
        let at_cap = "x".repeat(MAX_PAGE_TEXT_BYTES);
        assert_eq!(
            page_record(&page(at_cap.clone())),
            json!({"url":"https://docs.invalid/a","title":"A","status":200,"content_type":"text/plain",
                "fetched_at":1.0,"content_hash":sha256_hex(&at_cap),"text":at_cap})
        );
        let over = "x".repeat(MAX_PAGE_TEXT_BYTES + 1);
        let record = page_record(&page(over.clone()));
        assert!(record.get("text").is_none());
        assert_eq!(record["text_omitted"], "over_cap");
        assert_eq!(record["content_hash"], sha256_hex(&over));
    }
}
