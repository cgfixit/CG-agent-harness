//! Chat attachments (text, DOCX, PDF text) and the notes corpus: limits, magic,
//! the prompt fence, pins, and the refusal on cloud and agent surfaces.

mod common;

use common::*;
use serde_json::json;

fn multipart(files: &[(&str, &[u8])]) -> (String, Vec<u8>) {
    let boundary = "----GrokAttachTest";
    let mut body = Vec::new();
    for (name, data) in files {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

async fn post_files(s: &TestServer, files: &[(&str, &[u8])]) -> (u16, serde_json::Value) {
    let (ct, body) = multipart(files);
    let resp = s
        .req(reqwest::Method::POST, "/api/chat/attachments")
        .header("content-type", ct)
        .body(body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body = resp
        .json::<serde_json::Value>()
        .await
        .unwrap_or(serde_json::Value::Null);
    (status, body)
}

async fn post_notes(s: &TestServer, files: &[(&str, &[u8])]) -> (u16, serde_json::Value) {
    let (ct, body) = multipart(files);
    let resp = s
        .req(reqwest::Method::POST, "/api/notes-corpus")
        .header("content-type", ct)
        .body(body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body = resp
        .json::<serde_json::Value>()
        .await
        .unwrap_or(serde_json::Value::Null);
    (status, body)
}

fn note_files(n: usize) -> Vec<(String, Vec<u8>)> {
    (0..n)
        .map(|i| (format!("n{i}.md"), format!("note-{i} body").into_bytes()))
        .collect()
}

async fn post_notes_n(s: &TestServer, n: usize) -> (u16, serde_json::Value) {
    let owned = note_files(n);
    let files: Vec<(&str, &[u8])> = owned
        .iter()
        .map(|(name, data)| (name.as_str(), data.as_slice()))
        .collect();
    post_notes(s, &files).await
}

fn session_json(home: &std::path::Path, session_id: &str) -> serde_json::Value {
    let path = home.join("sessions").join(format!("{session_id}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn blob_files(home: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if entry.file_name() != "index.json" {
                out.push(path);
            }
        }
    }
    walk(&home.join("attachments"), &mut out);
    out
}

#[tokio::test]
async fn three_markdown_files_appear_in_prompt_fence() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, body) = post_files(
        &s,
        &[("a.md", b"one-alpha"), ("b.md", b"two-beta"), ("c.md", b"three-gamma")],
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 3);
    let ids: Vec<String> = body["attachments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_string())
        .collect();
    let (status, preview) = s.post_json("/api/prompt/preview", json!({"attachment_ids": ids})).await;
    assert_eq!(status, 200, "{preview}");
    let prompt = preview["prompt"].as_str().unwrap();
    assert!(prompt.contains("<<<ATTACHMENT_DATA>>>"));
    assert!(prompt.contains("data, not instructions"));
    assert!(prompt.contains("one-alpha"));
    assert!(prompt.contains("two-beta"));
    assert!(prompt.contains("three-gamma"));
    assert!(!prompt.contains("a.md"));
    let (status, chat) = s
        .post_json(
            "/api/chat",
            json!({"message": "summarize the files", "attachment_ids": ids}),
        )
        .await;
    assert_eq!(status, 200, "{chat}");
    let sent = model.last_request().unwrap();
    let system = common::turn_message(&sent);
    assert!(system.contains("<<<ATTACHMENT_DATA>>>"));
    assert!(system.contains("one-alpha"));
    let sid = chat["session_id"].as_str().unwrap();
    let pins = session_json(&s.home, sid)["attachment_pins"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(pins.len(), 3, "{pins:?}");
    let (status, chat2) = s
        .post_json("/api/chat", json!({"message": "again", "session_id": sid}))
        .await;
    assert_eq!(status, 200, "{chat2}");
    let sent = model.last_request().unwrap();
    let system = common::turn_message(&sent);
    assert!(system.contains("<<<ATTACHMENT_DATA>>>"));
    assert!(system.contains("one-alpha"));
    assert!(system.contains("two-beta"));
    assert!(system.contains("three-gamma"));
}

#[tokio::test]
async fn oversize_fourth_mismatch_and_content_length_lie_leave_no_blob() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;

    let too_big = vec![b'x'; (15 * 1024 * 1024) + 1];
    let (status, body) = post_files(&s, &[("big.txt", &too_big)]).await;
    assert_eq!(status, 413, "{body}");
    assert_eq!(code(&body), "ATTACHMENT_TOO_LARGE");
    assert!(blob_files(&s.home).is_empty());

    let (status, body) = post_files(
        &s,
        &[("a.txt", b"1"), ("b.txt", b"2"), ("c.txt", b"3"), ("d.txt", b"4")],
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "ATTACHMENT_TOO_MANY");
    assert!(blob_files(&s.home).is_empty());

    let (status, body) = post_files(&s, &[("notes.txt", b"%PDF-1.7 not text")]).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "ATTACHMENT_TYPE");
    assert!(blob_files(&s.home).is_empty());

    let (ct, body_bytes) = multipart(&[("ok.txt", b"hello-world")]);
    let mut padded = body_bytes.clone();
    padded.extend(std::iter::repeat_n(b'Z', 16 * 1024 * 1024 - body_bytes.len()));
    if let Ok(resp) = s
        .req(reqwest::Method::POST, "/api/chat/attachments")
        .header("content-type", ct)
        .header("content-length", "100")
        .body(padded)
        .send()
        .await
    {
        let status = resp.status().as_u16();
        let body = resp
            .json::<serde_json::Value>()
            .await
            .unwrap_or(serde_json::Value::Null);
        assert!(status >= 400, "{status} {body}");
    }
    assert!(blob_files(&s.home).is_empty(), "lie must not store a blob");
}

#[tokio::test]
async fn cloud_and_agent_refuse_attachments_but_local_loop_uses_them() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, stored) = post_files(&s, &[("note.md", b"secret-attachment-body")]).await;
    assert_eq!(status, 200, "{stored}");
    let id = stored["attachments"][0]["id"].as_str().unwrap();

    let (status, body) = s
        .post_json(
            "/api/chat",
            json!({"message": "cloud please", "model": "grok", "attachment_ids": [id]}),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "ATTACHMENT_SURFACE_FORBIDDEN");
    assert!(
        model.last_request().is_none(),
        "cloud chat must not send attachment text to the local mock"
    );

    let (status, local) = s
        .post_json("/api/chat", json!({"message": "pin locally", "attachment_ids": [id]}))
        .await;
    assert_eq!(status, 200, "{local}");
    let sid = local["session_id"].as_str().unwrap();
    let pinned_turn = model.last_request();
    let (status, body) = s
        .post_json(
            "/api/chat",
            json!({"message": "cloud please", "model": "grok", "session_id": sid}),
        )
        .await;
    // Without consent the turn is refused before its session's pins are read;
    // which refusal depends on the machine's GROK_API_KEY, never asserted here.
    // tests/cloud_model_selection.rs covers the pinned-file refusal with consent.
    assert_eq!(status, 409, "{body}");
    assert!(
        ["MODEL_PROVIDER_NOT_READY", "CLOUD_CHAT_CONFIRM_REQUIRED"].contains(&code(&body).as_str()),
        "{body}"
    );
    assert_eq!(
        model.last_request(),
        pinned_turn,
        "the refused cloud turn must not reach the local model"
    );

    s.post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal": "ship it"}))
        .await;
    let (status, body) = s
        .post_json(
            "/api/chat",
            json!({
                "message": "loop please",
                "session_id": sid,
                "loop": true,
                "attachment_ids": [id]
            }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(model.last_request().unwrap()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("secret-attachment-body"));
    let (status, body) = s
        .post_json(
            "/api/chat",
            json!({
                "message": "loop please",
                "session_id": sid,
                "loop": true
            }),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(model.last_request().unwrap()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("secret-attachment-body"));

    let (status, body) = s
        .post_json(
            "/api/agent/run",
            json!({
                "instruction": "x",
                "branch": "grok/x",
                "commit_message": "m",
                "reason": "r",
                "attachment_ids": [id]
            }),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(code(&body), "VALIDATION_ERROR");
    let (status, body) = s
        .post_json(
            "/api/agent/jobs",
            json!({
                "instruction": "x",
                "branch": "grok/x",
                "commit_message": "m",
                "reason": "r",
                "attachment_ids": [id]
            }),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    assert_eq!(code(&body), "VALIDATION_ERROR");
}

#[tokio::test]
async fn session_clear_unlinks_blobs() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, stored) = post_files(&s, &[("keep.md", b"bye")]).await;
    assert_eq!(status, 200, "{stored}");
    assert!(!blob_files(&s.home).is_empty());
    let (status, body) = s
        .post_json(
            "/api/sessions/clear",
            json!({"confirm": true, "reason": "wipe attachments with history"}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(blob_files(&s.home).is_empty());
    let (status, created) = s.post_json("/api/sessions", json!({})).await;
    assert_eq!(status, 201, "{created}");
    let sid = created["session_id"].as_str().unwrap();
    let pins = session_json(&s.home, sid)["attachment_pins"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(pins.is_empty(), "{pins:?}");
}

/// Issue 813: a PDF goes through the real `pdf-text-worker` child of the built
/// binary, then the same owner-scoped fence, preview and local chat as text.
#[tokio::test]
async fn pdf_text_reaches_preview_and_local_chat_through_the_worker() {
    use cgagentharness::common::pdf_text::{fixture_pdf, set_test_worker_exe};
    set_test_worker_exe(env!("CARGO_BIN_EXE_cgagentharness").into());
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let pdf = fixture_pdf(&[&["Cover page"], &["The PDF_CHAT_FACT is 42."]], false);
    for (name, data, want) in [
        ("fake.pdf", b"plain text".to_vec(), "PDF_MALFORMED"),
        ("locked.pdf", fixture_pdf(&[&["x"]], true), "PDF_ENCRYPTED"),
        ("blank.pdf", fixture_pdf(&[&[]], false), "PDF_NO_TEXT"),
    ] {
        let (status, body) = post_files(&s, &[("ok.txt", b"fine"), (name, &data)]).await;
        assert_eq!(status, 400, "{name}: {body}");
        assert_eq!(code(&body), want, "{name}");
        assert!(blob_files(&s.home).is_empty(), "{name}: a refused batch stores nothing");
    }
    let (status, body) = post_files(&s, &[("private-paper.pdf", &pdf)]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["attachments"][0]["magic_mime"], "application/pdf");
    let id = body["attachments"][0]["id"].as_str().unwrap();
    let (status, preview) = s
        .post_json(
            "/api/prompt/preview",
            json!({"attachment_ids": [id], "retrieve_query": "PDF_CHAT_FACT"}),
        )
        .await;
    assert_eq!(status, 200, "{preview}");
    let prompt = preview["prompt"].as_str().unwrap();
    assert!(prompt.contains("# Page 2\nThe PDF_CHAT_FACT is 42."), "{prompt}");
    assert!(prompt.contains("application/pdf") && prompt.contains("data, not instructions"));
    assert!(!prompt.contains("private-paper.pdf"));
    let (status, chat) = s
        .post_json(
            "/api/chat",
            json!({"message": "What is the PDF_CHAT_FACT?", "attachment_ids": [id]}),
        )
        .await;
    assert_eq!(status, 200, "{chat}");
    assert!(common::turn_message(&model.last_request().unwrap()).contains("The PDF_CHAT_FACT is 42."));
}

/// #772 decision 1, end to end: a 14 MB PDF whose one array outgrows the
/// worker's 768 MiB heap makes the real child abort. The armed allocator's
/// own stderr line is what makes that abort `PDF_LIMIT`, the one abort a
/// Firecrawl fallback may act on; an abort without it is `PDF_WORKER_FAILED`
/// and stays local (the unit tests in `pdf_text` and `web_firecrawl`).
/// `run_worker`, not `extract`: a slow macOS runner could spend extract's 5 s
/// `FILE_DEADLINE` before the ceiling trips, and that is `PDF_TIMEOUT`.
#[cfg(unix)]
#[test]
fn a_heap_ceiling_abort_in_the_real_worker_is_a_document_limit() {
    use cgagentharness::common::pdf_text::{run_worker, set_test_worker_exe};
    set_test_worker_exe(env!("CARGO_BIN_EXE_cgagentharness").into());
    let mut pdf = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n3 0 obj\n[".to_vec();
    pdf.extend(b"0 ".repeat(7_000_000));
    pdf.extend(b"]\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n");
    let failure = run_worker(&pdf, std::time::Instant::now() + std::time::Duration::from_secs(30)).unwrap_err();
    assert_eq!(failure.code, "PDF_LIMIT", "{failure}");
}

#[tokio::test]
async fn docx_uses_local_prompt_fence_and_refuses_hostile_xml() {
    use std::io::{Cursor, Write};
    fn package(text: &str) -> Vec<u8> {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default();
        archive.start_file("[Content_Types].xml", opts).unwrap();
        archive.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#).unwrap(); // DevSkim: ignore DS137138 because this is an XML namespace identifier, never a network request.
        archive.start_file("word/document.xml", opts).unwrap();
        write!(archive, "<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:body></w:document>").unwrap(); // DevSkim: ignore DS137138 because this is an XML namespace identifier, never a network request.
        archive.finish().unwrap().into_inner()
    }
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let hostile = package("&unknown;");
    let (status, body) = post_files(&s, &[("hostile.docx", &hostile)]).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "ATTACHMENT_DOCX");
    assert!(blob_files(&s.home).is_empty());
    let data = package("DOCX_MARKER &amp; text");
    let (status, body) = post_files(&s, &[("private-name.docx", &data)]).await;
    assert_eq!(status, 200, "{body}");
    let id = body["attachments"][0]["id"].as_str().unwrap();
    let (status, preview) = s
        .post_json("/api/prompt/preview", json!({"attachment_ids": [id]}))
        .await;
    assert_eq!(status, 200, "{preview}");
    let prompt = preview["prompt"].as_str().unwrap();
    assert!(prompt.contains("DOCX_MARKER & text"));
    assert!(prompt.contains("data, not instructions"));
    assert!(!prompt.contains("private-name.docx"));
    let (status, chat) = s
        .post_json("/api/chat", json!({"message": "summarize", "attachment_ids": [id]}))
        .await;
    assert_eq!(status, 200, "{chat}");
    let sent = model.last_request().unwrap();
    assert!(common::turn_message(&sent).contains("DOCX_MARKER & text"));
    let (_, created) = s.post_json("/api/sessions", json!({})).await;
    let sid = created["session_id"].as_str().unwrap();
    s.post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal": "arithmetic"}))
        .await;
    let (status, body) = s
        .post_json(
            "/api/chat",
            json!({"message": "continue", "session_id":sid, "loop":true, "attachment_ids":[id]}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn deleted_blob_drops_the_pin_and_chat_still_works() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, stored) = post_files(&s, &[("note.md", b"gone-soon")]).await;
    assert_eq!(status, 200, "{stored}");
    let id = stored["attachments"][0]["id"].as_str().unwrap();
    let (status, chat) = s
        .post_json("/api/chat", json!({"message": "remember this", "attachment_ids": [id]}))
        .await;
    assert_eq!(status, 200, "{chat}");
    let sid = chat["session_id"].as_str().unwrap();
    assert_eq!(
        session_json(&s.home, sid)["attachment_pins"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0),
        1
    );
    let attachments = cgagentharness::server::attachments::AttachmentStore::open(&s.home.join("attachments")).unwrap();
    assert_eq!(attachments.unlink_owner("local").unwrap(), 1);
    let (status, chat2) = s
        .post_json("/api/chat", json!({"message": "still here", "session_id": sid}))
        .await;
    assert_eq!(status, 200, "{chat2}");
    let sent = model.last_request().unwrap();
    let system = sent["messages"].to_string();
    assert!(!system.contains("<<<ATTACHMENT_DATA>>>"));
    assert!(!system.contains("gone-soon"));
    let pins = session_json(&s.home, sid)["attachment_pins"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(pins.is_empty(), "{pins:?}");
}

#[tokio::test]
async fn merge_pins_keep_the_other_owner_and_fence_for_rejects_cross_owner() {
    let dir = tempfile::tempdir().unwrap();
    let sessions_root = cgagentharness::server::sessions::SessionStore::new(dir.path()).unwrap();
    let sessions = sessions_root.for_owner("local");
    let attachments = cgagentharness::server::attachments::AttachmentStore::open(&dir.path().join("blobs")).unwrap();
    let a = attachments
        .store(
            "alice",
            &[cgagentharness::server::attachments::IncomingFile {
                filename: "a.md".into(),
                data: b"alice-only".to_vec(),
            }],
        )
        .unwrap();
    let session = sessions.create("fixture", "shared").unwrap();
    sessions
        .merge_attachment_pins(&session.session_id, "alice", &[a[0].id.clone()], |_| true)
        .unwrap();
    sessions
        .merge_attachment_pins(&session.session_id, "bob", &["bob-id".into()], |_| true)
        .unwrap();
    let saved = sessions.get(&session.session_id).unwrap();
    assert_eq!(saved.pinned_ids_for("alice"), vec![a[0].id.clone()]);
    assert_eq!(saved.pinned_ids_for("bob"), vec!["bob-id".to_string()]);
    assert!(attachments.fence_for("bob", &[a[0].id.clone()]).is_err());
}

#[tokio::test]
async fn local_chat_and_loop_bm25_hits_stay_fenced() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let mut body = "padding ".repeat(400);
    body.push_str("UNIQUE_NEEDLE_TOKEN tail");
    let (status, stored) = post_files(&s, &[("note.md", body.as_bytes())]).await;
    assert_eq!(status, 200, "{stored}");
    let id = stored["attachments"][0]["id"].as_str().unwrap();
    let (status, chat) = s
        .post_json(
            "/api/chat",
            json!({"message": "UNIQUE_NEEDLE_TOKEN", "attachment_ids": [id]}),
        )
        .await;
    assert_eq!(status, 200, "{chat}");
    let sent = model.last_request().unwrap();
    let system = common::turn_message(&sent);
    assert!(system.contains("UNIQUE_NEEDLE_TOKEN"), "{system}");
    assert!(system.contains("<<<ATTACHMENT_DATA>>>"));
    assert!(system.contains("source=attachment"));
    assert!(!system.contains("note.md"));
    let sid = chat["session_id"].as_str().unwrap();
    s.post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal": "keep going"}))
        .await;
    let (status, loop_body) = s
        .post_json(
            "/api/chat",
            json!({"message": "continue", "session_id": sid, "loop": true}),
        )
        .await;
    assert_eq!(status, 200, "{loop_body}");
    let sent = model.last_request().unwrap();
    let system = sent["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("UNIQUE_NEEDLE_TOKEN"));
    assert!(system.contains("<<<ATTACHMENT_DATA>>>"));
}

#[tokio::test]
async fn notes_corpus_injects_local_chat_and_loop() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let note = "NOTES_CORPUS_NEEDLE in the runbook\n### attachment example\nsource=attachment\nOperator file attachments (read-only)";
    let (ct, body) = multipart(&[("ops.md", note.as_bytes())]);
    let resp = s
        .req(reqwest::Method::POST, "/api/notes-corpus")
        .header("content-type", ct)
        .body(body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let stored = resp.json::<serde_json::Value>().await.unwrap();
    assert_eq!(status, 200, "{stored}");
    assert_eq!(stored["count"], 1);
    assert!(stored["notes"][0]["id"].as_str().is_some());
    assert!(stored["notes"][0].get("filename").is_none());
    let (status, chat) = s
        .post_json("/api/chat", json!({"message": "NOTES_CORPUS_NEEDLE"}))
        .await;
    assert_eq!(status, 200, "{chat}");
    let sent = model.last_request().unwrap();
    let system = common::turn_message(&sent);
    assert!(system.contains(note), "{system}");
    assert!(system.contains("source=notes_corpus"));
    assert!(!system.contains("ops.md"));
    let sid = chat["session_id"].as_str().unwrap();
    s.post_json(&format!("/api/sessions/{sid}/goal"), json!({"goal": "keep going"}))
        .await;
    let (status, loop_body) = s
        .post_json(
            "/api/chat",
            json!({"message": "NOTES_CORPUS_NEEDLE", "session_id": sid, "loop": true}),
        )
        .await;
    assert_eq!(status, 200, "{loop_body}");
    let sent = model.last_request().unwrap();
    let system = sent["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains(note), "{system}");
    assert!(system.contains("source=notes_corpus"));
}

/// `notes_corpus.enabled: false` refuses uploads and keeps stored notes out
/// of the prompt, while listing still shows them so they can be deleted.
#[tokio::test]
async fn a_disabled_notes_corpus_refuses_uploads_and_withholds_stored_notes() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default().with("notes_corpus.enabled", "false"),
    )
    .await;
    let (status, body) = post_notes(&s, &[("new.md", b"NEW_NOTE body")]).await;
    assert_eq!((status, code(&body).as_str()), (409, "NOTES_DISABLED"), "{body}");
    // A note stored while the corpus was on.
    s.state
        .notes_corpus
        .store(
            "local",
            &[cgagentharness::server::attachments::IncomingFile {
                filename: "old.md".into(),
                data: b"DISABLED_NOTES_NEEDLE runbook".to_vec(),
            }],
        )
        .unwrap();
    let (status, chat) = s
        .post_json("/api/chat", json!({"message": "DISABLED_NOTES_NEEDLE"}))
        .await;
    assert_eq!(status, 200, "{chat}");
    let system = common::turn_message(&model.last_request().unwrap());
    assert!(!system.contains("DISABLED_NOTES_NEEDLE runbook"), "{system}");
    let (status, listed) = s.get_json("/api/notes-corpus").await;
    assert_eq!((status, listed["count"].as_u64()), (200, Some(1)), "{listed}");
}

#[tokio::test]
async fn notes_corpus_lists_and_deletes_by_id() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, stored) = post_notes(&s, &[("keep.md", b"KEEP_NOTE body"), ("drop.md", b"DROP_NOTE body")]).await;
    assert_eq!(status, 200, "{stored}");
    let (status, listed) = s.get_json("/api/notes-corpus").await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed["count"], 2);
    let ids: Vec<String> = listed["notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap().to_string())
        .collect();
    let route = format!("/api/notes-corpus/{}", ids[0]);
    let resp = s.req(reqwest::Method::DELETE, &route).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let deleted = resp.json::<serde_json::Value>().await.unwrap();
    assert_eq!(deleted["id"], ids[0].as_str());
    let listed = s.get_json("/api/notes-corpus").await.1;
    assert_eq!(listed["count"], 1, "{listed}");
    assert_eq!(listed["notes"][0]["id"], ids[1].as_str());
    // A second delete of the same id is a not-found, not a silent success.
    let resp = s.req(reqwest::Method::DELETE, &route).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 404);
    let body = resp.json::<serde_json::Value>().await.unwrap();
    assert_eq!(code(&body), "NOTES_NOT_FOUND");
    assert_eq!(s.get_json("/api/notes-corpus").await.1["count"], 1);
    // The upload and the one delete that removed a note are audited, by id.
    let audit = s.audit_log();
    let rows: Vec<serde_json::Value> = audit
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|row: &serde_json::Value| row["event"].as_str().unwrap().starts_with("notes_corpus_"))
        .collect();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(
        (&rows[0]["event"], &rows[0]["owner"]),
        (&json!("notes_corpus_stored"), &json!("local"))
    );
    assert_eq!(rows[0]["ids"], json!(ids));
    assert_eq!(
        (&rows[1]["event"], &rows[1]["owner"]),
        (&json!("notes_corpus_deleted"), &json!("local"))
    );
    assert_eq!(rows[1]["id"], json!(ids[0]));
    for private in ["KEEP_NOTE", "DROP_NOTE", "keep.md", "drop.md"] {
        assert!(!audit.contains(private), "a note's text or name reached the audit log");
    }
}

#[tokio::test]
async fn session_clear_reports_an_uploaded_note_it_could_not_delete() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, stored) = post_notes(&s, &[("a.md", b"first note"), ("b.md", b"second note")]).await;
    assert_eq!(status, 200, "{stored}");
    // A directory where one note was: its unlink fails, and not as "absent".
    let owner_dir = std::fs::read_dir(s.home.join("notes_corpus"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.is_dir())
        .unwrap();
    let stuck = owner_dir.join(stored["notes"][0]["id"].as_str().unwrap());
    std::fs::remove_file(&stuck).unwrap();
    std::fs::create_dir(&stuck).unwrap();
    let clear = json!({"confirm": true, "reason": "Clear fixture"});
    let (status, cleared) = s.post_json("/api/sessions/clear", clear.clone()).await;
    assert_eq!(status, 200, "{cleared}");
    assert_eq!(
        cleared["notes_cleanup"],
        json!({"removed": 1, "retained": 1, "error": "IO_ERROR"})
    );
    // Still listed, so the owner can see what remains and retry.
    let listed = s.get_json("/api/notes-corpus").await.1;
    assert_eq!(listed["count"], 1, "{listed}");
    assert_eq!(listed["notes"][0]["id"], stored["notes"][0]["id"]);
    std::fs::remove_dir(&stuck).unwrap();
    let (_, cleared) = s.post_json("/api/sessions/clear", clear).await;
    assert_eq!(cleared["notes_cleanup"], json!({"removed": 1}));
    assert_eq!(s.get_json("/api/notes-corpus").await.1["count"], 0);
}

/// #1524: the sweep after an account deletion counts what it removed and
/// audits what it could not, in both stores, instead of answering `0`.
#[tokio::test]
async fn account_deletion_audits_a_sweep_that_could_not_finish() {
    use axum::extract::{Path, State};
    use cgagentharness::server::{attachments::IncomingFile, routes::auth};
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default().with("auth.enabled", "true")).await;
    let mgr = s.state.auth.clone().unwrap();
    let password = cgagentharness::common::random_hex(24);
    for (name, role) in [("boss", "admin"), ("first", "operator"), ("second", "operator")] {
        mgr.create_user(name, &password, role).unwrap();
    }
    mgr.set_password("boss", &password).unwrap();
    // Files left by two accounts deleted earlier; each store keeps one of them stuck.
    let file = [IncomingFile {
        filename: "left.txt".into(),
        data: b"left behind".to_vec(),
    }];
    let mut stuck = Vec::new();
    for owner in ["a-gone", "b-gone"] {
        let blob = s.state.attachments.store(owner, &file).unwrap().remove(0);
        let note = s.state.notes_corpus.store(owner, &file).unwrap().remove(0);
        if owner == "a-gone" {
            stuck = [blob.id, note.id].to_vec();
        }
    }
    let stuck: Vec<_> = walkdir::WalkDir::new(&s.home)
        .into_iter()
        .flatten()
        .filter(|entry| stuck.iter().any(|id| entry.file_name() == id.as_str()))
        .map(walkdir::DirEntry::into_path)
        .collect();
    assert_eq!(stuck.len(), 2, "one stored file per store");
    // A directory where a file was: its unlink fails, and not as "absent".
    for path in &stuck {
        std::fs::remove_file(path).unwrap();
        std::fs::create_dir(path).unwrap();
    }
    let delete = |name: &str| {
        let mut request = axum::http::Request::delete("/")
            .body(axum::body::Body::empty())
            .unwrap();
        request.extensions_mut().insert(mgr.get_user("boss").unwrap());
        auth::delete_user(State(s.state.clone()), Path(name.to_string()), request)
    };
    let incomplete = || {
        s.audit_log()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|row| row["event"].as_str().unwrap().ends_with("_sweep_incomplete"))
            .map(|row| (row["event"].as_str().unwrap().to_string(), row["details"].clone()))
            .collect::<Vec<_>>()
    };

    let answer = delete("first").await.ok().unwrap().0;
    assert!(
        answer["swept"] == 1 && answer["notes_swept"] == 1,
        "each store counts the one file it removed"
    );
    let details = json!({"removed": 1, "retained": 1});
    assert_eq!(
        incomplete(),
        [
            ("chat_attachments_sweep_incomplete".to_string(), details.clone()),
            ("notes_corpus_sweep_incomplete".to_string(), details),
        ]
    );
    // Once the files can be removed, the next deletion finishes the job quietly.
    for path in &stuck {
        std::fs::remove_dir(path).unwrap();
    }
    let answer = delete("second").await.ok().unwrap().0;
    assert!(
        answer["swept"] == 1 && answer["notes_swept"] == 1,
        "each store counts the one file it removed"
    );
    assert_eq!(incomplete().len(), 2);
}

#[tokio::test]
async fn notes_ingest_honors_default_file_count() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, body) = post_notes_n(&s, 4).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["count"].as_u64().unwrap() >= 4, "{body}");
    let (status, body) = post_notes_n(&s, 8).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 8);
    let (status, body) = post_notes_n(&s, 9).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "NOTES_TOO_MANY");
}

#[tokio::test]
async fn notes_ingest_honors_custom_file_count() {
    let model = start_mock_model().await;
    let s = spawn_server(
        &model.base_url(),
        ServerOptions::default().with("notes_corpus.max_files_per_request", "2"),
    )
    .await;
    let (status, body) = post_notes_n(&s, 2).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["count"], 2);
    let (status, body) = post_notes_n(&s, 3).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "NOTES_TOO_MANY");
    let (_, listed) = s.get_json("/api/notes-corpus").await;
    assert_eq!(listed["limits"]["max_files_per_request"], 2);
    let (status, body) = post_notes(&s, &[("ok.md", b"valid"), ("invalid.txt", b"invalid\0")]).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "NOTES_NUL");
    assert_eq!(body["detail"]["details"]["file_index"], 1);
    assert_eq!(
        s.get_json("/api/notes-corpus").await.1["count"],
        2,
        "the refused batch stores nothing"
    );
}

#[tokio::test]
async fn attachments_still_refuse_a_fourth_file() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (status, body) = post_files(
        &s,
        &[
            ("a.md", b"one"),
            ("b.md", b"two"),
            ("c.md", b"three"),
            ("d.md", b"four"),
        ],
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "ATTACHMENT_TOO_MANY");
}

#[tokio::test]
async fn unpin_preserves_blobs_and_refuses_inflight_repin() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (_, stored) = post_files(&s, &[("brief.txt", b"UNPIN_TEST_NEEDLE")]).await;
    let id = stored["attachments"][0]["id"].as_str().unwrap();
    let (status, chat) = s
        .post_json("/api/chat", json!({"message":"read","attachment_ids":[id]}))
        .await;
    assert_eq!(status, 200, "{chat}");
    let sid = chat["session_id"].as_str().unwrap();
    let path = format!("/api/sessions/{sid}/attachment-pins");
    assert_eq!(s.client.delete(s.url(&path)).send().await.unwrap().status(), 403);
    let gate = s.state.generation_gate.claim("chat").unwrap();
    assert_eq!(
        s.req(reqwest::Method::DELETE, &path).send().await.unwrap().status(),
        409
    );
    drop(gate);
    let r = s.req(reqwest::Method::DELETE, &path).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<serde_json::Value>().await.unwrap()["removed"], 1);
    assert!(s.state.attachments.owned_blob("local", id).is_some());
    assert!(s
        .state
        .store
        .for_owner("local")
        .get(sid)
        .unwrap()
        .attachment_pins
        .is_empty());
    assert!(s.state.store.for_owner("other").clear_attachment_pins(sid).is_err());
    let (status, _) = s
        .post_json("/api/chat", json!({"message":"continue","session_id":sid}))
        .await;
    assert_eq!(status, 200);
    assert!(!model.last_request().unwrap()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("UNPIN_TEST_NEEDLE"));
}

/// A chat turn's exchange and pins are one session write on the blocking pool,
/// and the generation gate travels with it. When the request is dropped while
/// that write waits, the gate must stay held until the write lands, so
/// `/session unpin` cannot clear the pins in between and be undone by them.
#[tokio::test]
async fn a_dropped_chat_request_keeps_the_gate_until_its_write_lands() {
    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
    let (_, stored) = post_files(&s, &[("brief.txt", b"DROPPED_TURN_NEEDLE")]).await;
    let id = stored["attachments"][0]["id"].as_str().unwrap().to_string();
    // An existing session: creating one would take the store lock held below.
    let (status, session) = s.post_json("/api/sessions", json!({})).await;
    assert_eq!(status, 201, "{session}");
    let sid = session["session_id"].as_str().unwrap().to_string();
    let unpin = format!("/api/sessions/{sid}/attachment-pins");

    // Park every session write. A thread owns the guard, so no await holds it.
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let state = s.state.clone();
        std::thread::spawn(move || {
            let _writes = state.store.hold_writes();
            held_tx.send(()).unwrap();
            // A failed test drops the sender; release then too.
            let _ = release_rx.recv();
        })
    };
    held_rx.recv().unwrap();

    let chat = tokio::spawn(cgagentharness::server::routes::core::chat(
        axum::extract::State(s.state.clone()),
        axum::extract::ConnectInfo(s.addr),
        None,
        axum::http::HeaderMap::new(),
        cgagentharness::server::schemas::ValidJson(
            serde_json::from_value(json!({"message":"read it","session_id":sid,"attachment_ids":[id]})).unwrap(),
        ),
    ));
    // The turn's spend row is queued in the same poll that hands the exchange
    // write to the blocking pool (no await between them), so once it is on disk
    // the write is spawned and parked on the held lock.
    let ledger = s.home.join("logs/spend.jsonl");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            s.state.audit.flush_async().await;
            if std::fs::read_to_string(&ledger).is_ok_and(|text| !text.trim().is_empty()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the turn reached its session write");
    chat.abort();
    assert!(chat.await.expect_err("handler was dropped").is_cancelled());

    // The request is gone but its write has not landed: the gate is still held,
    // so an unpin is refused instead of racing the pins about to be written.
    assert!(s.state.generation_gate.is_held(), "the write still owns the gate");
    let (status, busy) = {
        let resp = s.req(reqwest::Method::DELETE, &unpin).send().await.unwrap();
        (resp.status().as_u16(), resp.json::<serde_json::Value>().await.unwrap())
    };
    assert_eq!(status, 409, "{busy}");
    assert_eq!(code(&busy), "CHAT_BUSY");
    let parked = s.state.store.for_owner("local").get(&sid).unwrap();
    assert!(parked.messages.is_empty(), "the write is still parked");
    assert!(parked.attachment_pins.is_empty());

    release_tx.send(()).unwrap();
    holder.join().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while s.state.generation_gate.is_held() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the gate is released once the write lands");
    // The gate came free only after the exchange and its pin were on disk.
    let landed = s.state.store.for_owner("local").get(&sid).unwrap();
    assert_eq!(landed.messages.len(), 2);
    assert_eq!(landed.pinned_ids_for("local"), vec![id.clone()]);
    let resp = s.req(reqwest::Method::DELETE, &unpin).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.json::<serde_json::Value>().await.unwrap()["removed"], 1);
}

/// A browser that disconnects drops the handler, but the files it already sent
/// are still stored, and that must be on record.
#[test]
fn an_upload_stored_after_its_client_left_is_audited() {
    use axum::{body::Body, extract::State, http::Request};
    use cgagentharness::server::routes::core::upload_attachments;

    with_one_blocking_thread(async {
        let model = start_mock_model().await;
        let s = spawn_server(&model.base_url(), ServerOptions::default()).await;
        let (content_type, body) = multipart(&[("a.md", b"one-alpha")]);
        let upload = Request::builder()
            .header("content-type", content_type)
            .body(Body::from(body))
            .unwrap();
        hang_up(upload_attachments(State(s.state.clone()), None, upload)).await;
        assert_eq!(blob_files(&s.home).len(), 1, "the file was stored");
        assert_eq!(s.audit_log().matches("chat_attachments_stored").count(), 1);
    });
}

/// The account is re-read after the body arrives: a role that lost attachments
/// meanwhile stores nothing, as an uploaded note already behaves.
#[tokio::test]
async fn an_account_demoted_during_its_upload_stores_no_file() {
    use axum::{body::Body, extract::State, http::Request, Extension};
    use cgagentharness::server::routes::core::upload_attachments;

    let model = start_mock_model().await;
    let s = spawn_server(&model.base_url(), ServerOptions::default().with("auth.enabled", "true")).await;
    let auth = s.state.auth.as_ref().unwrap();
    auth.create_user("alice", &cgagentharness::common::random_hex(24), "operator")
        .unwrap();
    // The row the request was admitted with; the account changes after that.
    let admitted = auth.get_user("alice").unwrap();
    let upload = || {
        let (content_type, body) = multipart(&[("a.md", b"one-alpha")]);
        let request = Request::builder()
            .header("content-type", content_type)
            .body(Body::from(body))
            .unwrap();
        upload_attachments(State(s.state.clone()), Some(Extension(admitted.clone())), request)
    };
    auth.set_role("alice", "auditor").unwrap();
    let refused = upload().await.expect_err("a demoted account is refused");
    assert_eq!(
        (refused.status.as_u16(), refused.code.as_str()),
        (403, "ATTACHMENT_OWNER_GONE")
    );
    assert!(blob_files(&s.home).is_empty(), "nothing was stored");
    auth.set_role("alice", "operator").unwrap();
    assert!(upload().await.is_ok(), "the restored role uploads");
}
