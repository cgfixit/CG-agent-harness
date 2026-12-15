//! #1323: one chat session's console web capture as replay input.
//!
//! `research_replay convert CAPTURE_JSONL OUTPUT_DIR --question ID [--session SESSION_ID]`
//! reads `data/web-capture/capture.jsonl` (schema 2, `web.capture.enabled`)
//! and writes `OUTPUT_DIR/<ID>.json` in the form `capture` writes: each search
//! listing the session's turns received, and each page they read as the text
//! the harness extracted, served back as HTML. It reads only the file and
//! dispatches nothing.
//!
//! Limits: only pages the live turns read are documents, so a replay that
//! reads another listed URL records a miss. Failed reads are not captured, so
//! one that failed live is a miss too, not a captured failure.
use super::{page_html, valid_question_id};
use cgagentharness::common::sha256_hex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const SCHEMA: u64 = 2;

/// Records of `session` in `capture`, as replay input for `question`.
/// Refuses, naming the line and field, any record it cannot vouch for.
pub fn convert(capture: &Path, output: &Path, question: &str, session: Option<&str>) -> anyhow::Result<Value> {
    anyhow::ensure!(
        valid_question_id(question),
        "--question must be 1-64 of A-Z, 0-9, '-' or '_'"
    );
    let target = output.join(format!("{question}.json"));
    anyhow::ensure!(!target.exists(), "OUTPUT_DIR already holds a capture for --question");
    let bytes = std::fs::read(capture).map_err(|e| anyhow::anyhow!("CAPTURE_JSONL is unreadable: {e}"))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| anyhow::anyhow!("CAPTURE_JSONL is not UTF-8"))?;
    let mut records = Vec::new();
    let mut schema_1 = 0;
    for (index, line) in text.lines().enumerate() {
        let at = index + 1;
        let record: Value =
            serde_json::from_str(line).map_err(|_| anyhow::anyhow!("line {at} is not a JSON record"))?;
        match record["schema_version"].as_u64() {
            Some(1) => schema_1 += 1,
            Some(SCHEMA) => {
                anyhow::ensure!(
                    record["run"]["session_id"].as_str().is_some_and(|s| !s.is_empty())
                        && record["run"]["turn_id"].as_str().is_some_and(|s| !s.is_empty()),
                    "line {at}: run.session_id or run.turn_id is missing"
                );
                records.push((at, record));
            }
            _ => anyhow::bail!("line {at}: schema_version is not 1 or 2"),
        }
    }
    let sessions: BTreeSet<&str> = records
        .iter()
        .filter_map(|(_, r)| r["run"]["session_id"].as_str())
        .collect();
    let session = match session {
        Some(wanted) => wanted.to_string(),
        None if sessions.is_empty() => anyhow::bail!("the capture holds no schema 2 record"),
        None if sessions.len() == 1 => sessions.first().copied().unwrap_or_default().to_string(),
        None => anyhow::bail!("the capture holds {} sessions; pass --session", sessions.len()),
    };
    let mut listings = Vec::new();
    let mut documents = Vec::new();
    // URL → extracted sha256 of the page already kept for it.
    let mut pages: BTreeMap<String, String> = BTreeMap::new();
    let mut turns = BTreeSet::new();
    let (mut other_sessions, mut restored) = (0, 0);
    for (at, record) in &records {
        if record["run"]["session_id"] != session.as_str() {
            other_sessions += 1;
            continue;
        }
        let tool_text = record["text"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("line {at}: text is missing"))?;
        anyhow::ensure!(
            record["text_sha256"].as_str() == Some(sha256_hex(tool_text).as_str()),
            "line {at}: text does not match text_sha256"
        );
        turns.insert(record["run"]["turn_id"].as_str().unwrap_or_default());
        match record["channel"].as_str() {
            Some("search-listing") => listings.push(listing(*at, tool_text)?),
            Some("fetched-passages" | "cached-passages") => {
                if let Some(document) = document(*at, record, &mut pages)? {
                    documents.push(document);
                }
            }
            Some("restored-passages") => restored += 1,
            _ => anyhow::bail!("line {at}: channel is not one this converter knows"),
        }
    }
    anyhow::ensure!(
        !listings.is_empty() || !documents.is_empty(),
        "--session matched no search or fetch record"
    );
    let converted = json!({
        "issue": 1323, "question": question,
        "note": "Converted from a console web capture for one chat session. Listings are the rows its turns were handed after sizing. Each document is a page those turns read, as the text the harness extracted, served back as HTML. Pages the turns did not read, and reads that failed, are absent and replay as misses.",
        "capture_run": {"source": "console web capture", "schema_version": SCHEMA,
            "source_sha256": sha256_hex(text), "turns": turns.len()},
        "listings": listings, "documents": documents, "failed_reads": [],
    });
    std::fs::create_dir_all(output)?;
    write_private(&target, &serde_json::to_vec_pretty(&converted)?)?;
    Ok(json!({
        "question": question,
        "listings": converted["listings"].as_array().map_or(0, Vec::len),
        "documents": converted["documents"].as_array().map_or(0, Vec::len),
        "turns": turns.len(),
        "skipped": {"other_sessions": other_sessions, "restored_passages": restored, "schema_1": schema_1},
    }))
}

/// The converted pages came from a private capture: the output is created new,
/// owner-only on Unix, and never replaces a file.
fn write_private(target: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(target).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => anyhow::anyhow!("OUTPUT_DIR already holds a capture for --question"),
        _ => anyhow::anyhow!("OUTPUT_DIR is unwritable: {e}"),
    })?;
    file.write_all(bytes)?;
    Ok(())
}

/// A delivered `web_search` result as a replay listing, rows as `capture` keeps them.
fn listing(at: usize, tool_text: &str) -> anyhow::Result<Value> {
    let result: Value = serde_json::from_str(tool_text)
        .map_err(|_| anyhow::anyhow!("line {at}: search-listing text is not a listing"))?;
    let query = result["query"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("line {at}: search-listing has no query"))?;
    let rows: Vec<Value> = result["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some(
                json!({"url": row["url"].as_str()?, "title": row["title"], "snippet": row["snippet"],
                "published_date": row.get("source_date").cloned().unwrap_or(Value::Null),
                "score": row.get("provider_score").cloned().unwrap_or(Value::Null)}),
            )
        })
        .collect();
    Ok(json!({"provider": result["provider"], "query": query, "results": rows}))
}

/// The page a fetch record kept, as a replay document; `None` when the same
/// page was already kept for its URL.
fn document(at: usize, record: &Value, pages: &mut BTreeMap<String, String>) -> anyhow::Result<Option<Value>> {
    let page = &record["page"];
    anyhow::ensure!(page.is_object(), "line {at}: fetch record has no page");
    anyhow::ensure!(
        page.get("text_omitted").is_none(),
        "line {at}: page.text was over the capture cap, so this session cannot be replayed whole"
    );
    let (Some(url), Some(text), Some(hash)) = (
        page["url"].as_str(),
        page["text"].as_str(),
        page["content_hash"].as_str(),
    ) else {
        anyhow::bail!("line {at}: page.url, page.text or page.content_hash is missing");
    };
    anyhow::ensure!(
        sha256_hex(text) == hash,
        "line {at}: page.text does not match page.content_hash"
    );
    match pages.get(url) {
        Some(kept) if kept == hash => return Ok(None),
        Some(_) => anyhow::bail!(
            "line {at}: page.url was captured earlier with different text; replay serves one page per URL"
        ),
        None => {
            pages.insert(url.to_string(), hash.to_string());
        }
    }
    let mut document = json!({
        "url": url, "status": page["status"].as_u64().unwrap_or(200),
        "content_type": "text/html", "source_content_type": page["content_type"],
        "fetched_at": page["fetched_at"], "extracted_sha256": hash,
        "body": page_html(page["title"].as_str().unwrap_or(""), text),
    });
    if let Some(original) = record["original_sha256"].as_str() {
        document["original_sha256"] = json!(original);
    }
    Ok(Some(document))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "session-a";

    fn record(channel: &str, session: &str, turn: &str, text: &str, page: Option<Value>) -> Value {
        let mut record = json!({"schema_version": 2, "source_id": "x", "channel": channel,
            "run": {"session_id": session, "turn_id": turn},
            "text": text, "text_sha256": sha256_hex(text)});
        if let Some(page) = page {
            record["page"] = page;
        }
        record
    }

    fn page(url: &str, text: &str) -> Value {
        json!({"url": url, "title": "Doc", "status": 200, "content_type": "text/plain",
            "fetched_at": 1.0, "content_hash": sha256_hex(text), "text": text})
    }

    fn listing_text() -> String {
        json!({"provider":"tavily","query":"capture format","results":[
            {"url":"https://docs.invalid/a","title":"A","snippet":"first","source_date":"2026-01-01","provider_score":0.9},
            {"title":"no url, dropped"}]})
        .to_string()
    }

    fn write(lines: &[Value]) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(file.path(), body).unwrap();
        file
    }

    fn fetched(url: &str, text: &str) -> Value {
        record(
            "fetched-passages",
            SESSION,
            "t1",
            "{\"passages\":[]}",
            Some(page(url, text)),
        )
    }

    #[test]
    fn one_session_becomes_one_replay_capture() {
        let file = write(&[
            json!({"schema_version": 1, "channel": "search-listing", "text": "old"}),
            record("search-listing", "session-b", "t9", &listing_text(), None),
            record("search-listing", SESSION, "t1", &listing_text(), None),
            fetched("https://docs.invalid/a", "Page A <b>text</b>."),
            record(
                "cached-passages",
                SESSION,
                "t2",
                "{}",
                Some(page("https://docs.invalid/a", "Page A <b>text</b>.")),
            ),
            record("restored-passages", SESSION, "t2", "{}", None),
        ]);
        let out = tempfile::tempdir().unwrap();
        let summary = convert(file.path(), out.path(), "Q-1", Some(SESSION)).unwrap();
        assert_eq!(
            summary,
            json!({"question":"Q-1","listings":1,"documents":1,"turns":2,
                "skipped":{"other_sessions":1,"restored_passages":1,"schema_1":1}})
        );
        let written: Value = serde_json::from_slice(&std::fs::read(out.path().join("Q-1.json")).unwrap()).unwrap();
        assert_eq!(written["question"], "Q-1");
        assert_eq!(
            written["listings"][0]["results"],
            json!([{"url":"https://docs.invalid/a","title":"A","snippet":"first","published_date":"2026-01-01","score":0.9}])
        );
        let document = &written["documents"][0];
        assert_eq!(document["body"], page_html("Doc", "Page A <b>text</b>."));
        assert_eq!(document["extracted_sha256"], sha256_hex("Page A <b>text</b>."));
        assert_eq!(document["source_content_type"], "text/plain");
        assert!(
            document.get("sha256").is_none(),
            "an inline body has no body_file sha256"
        );
        assert_eq!(written["failed_reads"], json!([]));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(out.path().join("Q-1.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_lone_session_needs_no_flag_and_two_do() {
        let out = tempfile::tempdir().unwrap();
        let one = write(&[fetched("https://docs.invalid/a", "A")]);
        assert_eq!(convert(one.path(), out.path(), "ONE", None).unwrap()["documents"], 1);
        let two = write(&[
            fetched("https://docs.invalid/a", "A"),
            record("search-listing", "session-b", "t9", &listing_text(), None),
        ]);
        let error = convert(two.path(), out.path(), "TWO", None).unwrap_err().to_string();
        assert_eq!(error, "the capture holds 2 sessions; pass --session");
        let old = write(&[json!({"schema_version": 1, "channel": "search-listing", "text": "old"})]);
        let error = convert(old.path(), out.path(), "OLD", None).unwrap_err().to_string();
        assert_eq!(error, "the capture holds no schema 2 record");
    }

    #[test]
    fn records_it_cannot_vouch_for_are_refused_by_line_and_field() {
        let mut tampered = fetched("https://docs.invalid/a", "A");
        tampered["text_sha256"] = json!(sha256_hex("other"));
        let mut changed = fetched("https://docs.invalid/a", "A");
        changed["page"]["text"] = json!("B");
        let mut over = fetched("https://docs.invalid/a", "A");
        over["page"].as_object_mut().unwrap().remove("text");
        over["page"]["text_omitted"] = json!("over_cap");
        let mut no_run = fetched("https://docs.invalid/a", "A");
        no_run.as_object_mut().unwrap().remove("run");
        let cases = [
            (vec![tampered], "line 1: text does not match text_sha256"),
            (vec![changed], "line 1: page.text does not match page.content_hash"),
            (
                vec![over],
                "line 1: page.text was over the capture cap, so this session cannot be replayed whole",
            ),
            (
                vec![record("fetched-passages", SESSION, "t1", "{}", None)],
                "line 1: fetch record has no page",
            ),
            (
                vec![record("browser", SESSION, "t1", "{}", None)],
                "line 1: channel is not one this converter knows",
            ),
            (
                vec![
                    fetched("https://docs.invalid/a", "A"),
                    fetched("https://docs.invalid/a", "B"),
                ],
                "line 2: page.url was captured earlier with different text; replay serves one page per URL",
            ),
            (vec![no_run], "line 1: run.session_id or run.turn_id is missing"),
            (
                vec![json!({"schema_version": 3})],
                "line 1: schema_version is not 1 or 2",
            ),
            (
                vec![record("restored-passages", SESSION, "t1", "{}", None)],
                "--session matched no search or fetch record",
            ),
        ];
        for (lines, expected) in cases {
            let out = tempfile::tempdir().unwrap();
            let file = write(&lines);
            let error = convert(file.path(), out.path(), "Q", Some(SESSION))
                .unwrap_err()
                .to_string();
            assert_eq!(error, expected);
            assert!(!out.path().join("Q.json").exists(), "{expected}: nothing written");
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "{not json\n").unwrap();
        let out = tempfile::tempdir().unwrap();
        let error = convert(file.path(), out.path(), "Q", None).unwrap_err().to_string();
        assert_eq!(error, "line 1 is not a JSON record");
    }

    #[test]
    fn the_output_is_never_overwritten_and_the_id_is_checked() {
        let out = tempfile::tempdir().unwrap();
        let file = write(&[fetched("https://docs.invalid/a", "A")]);
        convert(file.path(), out.path(), "Q", None).unwrap();
        let error = convert(file.path(), out.path(), "Q", None).unwrap_err().to_string();
        assert_eq!(error, "OUTPUT_DIR already holds a capture for --question");
        for bad in ["q", "../Q", "", &"Q".repeat(65)] {
            assert!(convert(file.path(), out.path(), bad, None).is_err(), "{bad}");
        }
    }
}
