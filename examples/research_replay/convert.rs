//! #1323: one chat session's console web capture as replay input.
//!
//! `research_replay convert CAPTURE_DIR OUTPUT_DIR --question ID [--session SESSION_ID]`
//! reads the console's `data/web-capture/` (`web.capture.enabled`):
//! `capture.jsonl`, yara-gate's schema 1 replay input, and `pages.jsonl`, which
//! names each record's chat session and turn and keeps the page a read
//! extracted, joined on `source_id`. It writes `OUTPUT_DIR/<ID>.json` in the
//! form `capture` writes: each search listing the session's turns received,
//! and each page they read as the text the harness extracted, served back as
//! HTML. It reads only those two files and dispatches nothing.
//!
//! Limits: only pages the live turns read are documents, so a replay that
//! reads another listed URL records a miss. Failed reads are not captured, so
//! one that failed live is a miss too, not a captured failure. Records with no
//! `pages.jsonl` line (written before #1323) cannot be placed in a session and
//! are skipped. Replay serves one listing per normalized query and one page
//! per URL, so a repeat is kept once and a repeat that differs is refused.
use super::{normalized, page_html, valid_question_id};
use cgagentharness::common::sha256_hex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// yara-gate's capture schema, which `capture.jsonl` keeps.
const CAPTURE_SCHEMA: u64 = 1;
/// `pages.jsonl`'s own schema.
const PAGES_SCHEMA: u64 = 1;

/// One file's JSON lines, numbered from 1.
fn lines(directory: &Path, name: &str) -> anyhow::Result<(String, Vec<(usize, Value)>)> {
    let bytes = std::fs::read(directory.join(name)).map_err(|e| anyhow::anyhow!("{name} is unreadable: {e}"))?;
    let text = String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("{name} is not UTF-8"))?;
    let mut records = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let at = index + 1;
        let record: Value =
            serde_json::from_str(line).map_err(|_| anyhow::anyhow!("{name} line {at} is not a JSON record"))?;
        records.push((at, record));
    }
    Ok((text, records))
}

/// `source_id` of a line, refusing a missing, repeated or wrong-schema one.
fn keyed<'a>(
    name: &str,
    schema: u64,
    records: &'a [(usize, Value)],
) -> anyhow::Result<BTreeMap<&'a str, (usize, &'a Value)>> {
    let mut by_id = BTreeMap::new();
    for (at, record) in records {
        anyhow::ensure!(
            record["schema_version"].as_u64() == Some(schema),
            "{name} line {at}: schema_version is not {schema}"
        );
        let id = record["source_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow::anyhow!("{name} line {at}: source_id is missing"))?;
        anyhow::ensure!(
            by_id.insert(id, (*at, record)).is_none(),
            "{name} line {at}: source_id repeats"
        );
    }
    Ok(by_id)
}

/// Records of `session` in `capture_dir`, as replay input for `question`.
/// Refuses, naming the file, line and field, any record it cannot vouch for.
pub fn convert(capture_dir: &Path, output: &Path, question: &str, session: Option<&str>) -> anyhow::Result<Value> {
    anyhow::ensure!(
        valid_question_id(question),
        "--question must be 1-64 of A-Z, 0-9, '-' or '_'"
    );
    let target = output.join(format!("{question}.json"));
    anyhow::ensure!(!target.exists(), "OUTPUT_DIR already holds a capture for --question");
    let (capture_text, capture_lines) = lines(capture_dir, "capture.jsonl")?;
    let (pages_text, pages_lines) = lines(capture_dir, "pages.jsonl")?;
    let captured = keyed("capture.jsonl", CAPTURE_SCHEMA, &capture_lines)?;
    let stamped = keyed("pages.jsonl", PAGES_SCHEMA, &pages_lines)?;
    for (at, sidecar) in stamped.values() {
        anyhow::ensure!(
            sidecar["run"]["session_id"].as_str().is_some_and(|s| !s.is_empty())
                && sidecar["run"]["turn_id"].as_str().is_some_and(|s| !s.is_empty()),
            "pages.jsonl line {at}: run.session_id or run.turn_id is missing"
        );
    }
    let sessions: BTreeSet<&str> = stamped
        .values()
        .filter_map(|(_, s)| s["run"]["session_id"].as_str())
        .collect();
    let session = match session {
        Some(wanted) => wanted.to_string(),
        None if sessions.is_empty() => anyhow::bail!("pages.jsonl holds no record"),
        None if sessions.len() == 1 => sessions.first().copied().unwrap_or_default().to_string(),
        None => anyhow::bail!("the capture holds {} sessions; pass --session", sessions.len()),
    };
    let mut listings = Vec::new();
    let mut documents = Vec::new();
    // Normalized query → rows already kept for it, as replay keys listings.
    let mut queries: BTreeMap<String, Value> = BTreeMap::new();
    // URL → extracted sha256 of the page already kept for it.
    let mut pages: BTreeMap<String, String> = BTreeMap::new();
    let mut turns = BTreeSet::new();
    let (mut other_sessions, mut restored) = (0, 0);
    // In append order: both files take one line per record, in step.
    for (at, sidecar) in &pages_lines {
        if sidecar["run"]["session_id"] != session.as_str() {
            other_sessions += 1;
            continue;
        }
        let id = sidecar["source_id"].as_str().unwrap_or_default();
        let (line, record) = captured
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("pages.jsonl line {at}: source_id has no capture.jsonl record"))?;
        let tool_text = record["text"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("capture.jsonl line {line}: text is missing"))?;
        anyhow::ensure!(
            record["text_sha256"].as_str() == Some(sha256_hex(tool_text).as_str()),
            "capture.jsonl line {line}: text does not match text_sha256"
        );
        turns.insert(sidecar["run"]["turn_id"].as_str().unwrap_or_default());
        match record["channel"].as_str() {
            Some("search-listing") => {
                if let Some(listing) = kept_listing(*line, listing(*line, tool_text)?, &mut queries)? {
                    listings.push(listing);
                }
            }
            Some("fetched-passages" | "cached-passages") => {
                if let Some(document) = document(*at, sidecar, record, &mut pages)? {
                    documents.push(document);
                }
            }
            Some("restored-passages") => restored += 1,
            _ => anyhow::bail!("capture.jsonl line {line}: channel is not one this converter knows"),
        }
    }
    anyhow::ensure!(
        !listings.is_empty() || !documents.is_empty(),
        "--session matched no search or fetch record"
    );
    let unstamped = captured.keys().filter(|id| !stamped.contains_key(*id)).count();
    let converted = json!({
        "issue": 1323, "question": question,
        "note": "Converted from a console web capture for one chat session. Listings are the rows its turns were handed after sizing. Each document is a page those turns read, as the text the harness extracted, served back as HTML. Pages the turns did not read, and reads that failed, are absent and replay as misses.",
        "capture_run": {"source": "console web capture", "capture_sha256": sha256_hex(&capture_text),
            "pages_sha256": sha256_hex(&pages_text), "turns": turns.len()},
        "listings": listings, "documents": documents, "failed_reads": [],
    });
    std::fs::create_dir_all(output)?;
    write_private(&target, &serde_json::to_vec_pretty(&converted)?)?;
    Ok(json!({
        "question": question,
        "listings": converted["listings"].as_array().map_or(0, Vec::len),
        "documents": converted["documents"].as_array().map_or(0, Vec::len),
        "turns": turns.len(),
        "skipped": {"other_sessions": other_sessions, "restored_passages": restored, "unstamped": unstamped},
    }))
}

/// The converted pages came from a private capture: the output is staged
/// owner-only (0600 on Unix; on macOS an inherited ACL is cleared before any
/// byte is written, failing closed) and is never written over an earlier one.
fn write_private(target: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    // why: `write_atomic` publishes by rename, which would replace a file;
    // refuse one that is there, link or not, first. A file planted between
    // this check and the rename is replaced, never written through or read.
    anyhow::ensure!(
        std::fs::symlink_metadata(target).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "OUTPUT_DIR already holds a capture for --question"
    );
    cgagentharness::common::atomic::write_atomic(target, bytes, Some(0o600))
        .map_err(|e| anyhow::anyhow!("OUTPUT_DIR is unwritable: {e}"))
}

/// `listing` unless its query, normalized as replay keys it, was kept earlier:
/// `None` for the same rows again, refused for different ones, because replay
/// serves one listing per query and the last would silently win.
fn kept_listing(at: usize, listing: Value, queries: &mut BTreeMap<String, Value>) -> anyhow::Result<Option<Value>> {
    let key = normalized(listing["query"].as_str().unwrap_or_default());
    match queries.get(&key) {
        Some(rows) if *rows == listing["results"] => Ok(None),
        Some(_) => anyhow::bail!(
            "capture.jsonl line {at}: search-listing query was listed earlier with different rows; replay serves one listing per query"
        ),
        None => {
            queries.insert(key, listing["results"].clone());
            Ok(Some(listing))
        }
    }
}

/// A delivered `web_search` result as a replay listing, rows as `capture` keeps them.
fn listing(at: usize, tool_text: &str) -> anyhow::Result<Value> {
    let result: Value = serde_json::from_str(tool_text)
        .map_err(|_| anyhow::anyhow!("capture.jsonl line {at}: search-listing text is not a listing"))?;
    let query = result["query"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("capture.jsonl line {at}: search-listing has no query"))?;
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

/// The page a read's `pages.jsonl` line kept, as a replay document; `None`
/// when the same page was already kept for its URL.
fn document(
    at: usize,
    sidecar: &Value,
    record: &Value,
    pages: &mut BTreeMap<String, String>,
) -> anyhow::Result<Option<Value>> {
    let page = &sidecar["page"];
    anyhow::ensure!(page.is_object(), "pages.jsonl line {at}: a fetch record has no page");
    anyhow::ensure!(
        page.get("text_omitted").is_none(),
        "pages.jsonl line {at}: page.text was over the capture cap, so this session cannot be replayed whole"
    );
    let (Some(url), Some(text), Some(hash)) = (
        page["url"].as_str(),
        page["text"].as_str(),
        page["content_hash"].as_str(),
    ) else {
        anyhow::bail!("pages.jsonl line {at}: page.url, page.text or page.content_hash is missing");
    };
    anyhow::ensure!(
        sha256_hex(text) == hash,
        "pages.jsonl line {at}: page.text does not match page.content_hash"
    );
    match pages.get(url) {
        Some(kept) if kept == hash => return Ok(None),
        Some(_) => anyhow::bail!(
            "pages.jsonl line {at}: page.url was captured earlier with different text; replay serves one page per URL"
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

    /// One captured item: its `capture.jsonl` record and, unless `None`, its
    /// `pages.jsonl` line.
    struct Item {
        capture: Value,
        sidecar: Option<Value>,
    }

    fn item(id: &str, channel: &str, session: &str, turn: &str, text: &str, page: Option<Value>) -> Item {
        let capture = json!({"schema_version": 1, "source_id": id, "channel": channel,
            "text": text, "text_sha256": sha256_hex(text)});
        let mut sidecar = json!({"schema_version": 1, "source_id": id,
            "run": {"session_id": session, "turn_id": turn}});
        if let Some(page) = page {
            sidecar["page"] = page;
        }
        Item {
            capture,
            sidecar: Some(sidecar),
        }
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

    fn search(id: &str, session: &str) -> Item {
        item(id, "search-listing", session, "t1", &listing_text(), None)
    }

    /// A listing for `query` whose one row has `snippet`.
    fn search_for(id: &str, query: &str, snippet: &str) -> Item {
        let text = json!({"provider":"tavily","query":query,"results":[
            {"url":"https://docs.invalid/a","title":"A","snippet":snippet}]});
        item(id, "search-listing", SESSION, "t1", &text.to_string(), None)
    }

    fn fetched(id: &str, url: &str, text: &str) -> Item {
        item(
            id,
            "fetched-passages",
            SESSION,
            "t1",
            "{\"passages\":[]}",
            Some(page(url, text)),
        )
    }

    fn write(items: &[Item]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let capture: String = items.iter().map(|i| format!("{}\n", i.capture)).collect();
        let pages: String = items
            .iter()
            .filter_map(|i| i.sidecar.as_ref())
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(dir.path().join("capture.jsonl"), capture).unwrap();
        std::fs::write(dir.path().join("pages.jsonl"), pages).unwrap();
        dir
    }

    #[test]
    fn one_session_becomes_one_replay_capture() {
        let mut unstamped = search("old", SESSION);
        unstamped.sidecar = None;
        let dir = write(&[
            unstamped,
            search("b1", "session-b"),
            search("a1", SESSION),
            fetched("a2", "https://docs.invalid/a", "Page A <b>text</b>."),
            item(
                "a3",
                "cached-passages",
                SESSION,
                "t2",
                "{}",
                Some(page("https://docs.invalid/a", "Page A <b>text</b>.")),
            ),
            item("a4", "restored-passages", SESSION, "t2", "{}", None),
        ]);
        let out = tempfile::tempdir().unwrap();
        let summary = convert(dir.path(), out.path(), "Q-1", Some(SESSION)).unwrap();
        assert_eq!(
            summary,
            json!({"question":"Q-1","listings":1,"documents":1,"turns":2,
                "skipped":{"other_sessions":1,"restored_passages":1,"unstamped":1}})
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
        let one = write(&[fetched("a", "https://docs.invalid/a", "A")]);
        assert_eq!(convert(one.path(), out.path(), "ONE", None).unwrap()["documents"], 1);
        let two = write(&[fetched("a", "https://docs.invalid/a", "A"), search("b", "session-b")]);
        let error = convert(two.path(), out.path(), "TWO", None).unwrap_err().to_string();
        assert_eq!(error, "the capture holds 2 sessions; pass --session");
        let mut old = search("old", SESSION);
        old.sidecar = None;
        let none = write(&[old]);
        let error = convert(none.path(), out.path(), "OLD", None).unwrap_err().to_string();
        assert_eq!(error, "pages.jsonl holds no record");
    }

    fn sidecar(item: &mut Item) -> &mut Value {
        item.sidecar.as_mut().unwrap()
    }

    #[test]
    fn records_it_cannot_vouch_for_are_refused_by_file_line_and_field() {
        let a = || fetched("a", "https://docs.invalid/a", "A");
        let edit = |f: &dyn Fn(&mut Item)| {
            let mut item = a();
            f(&mut item);
            item
        };
        let cases = [
            (
                vec![edit(&|i| i.capture["text_sha256"] = json!(sha256_hex("other")))],
                "capture.jsonl line 1: text does not match text_sha256",
            ),
            (
                vec![edit(&|i| sidecar(i)["page"]["text"] = json!("B"))],
                "pages.jsonl line 1: page.text does not match page.content_hash",
            ),
            (
                vec![edit(&|i| {
                    let page = sidecar(i)["page"].as_object_mut().unwrap();
                    page.remove("text");
                    page.insert("text_omitted".into(), json!("over_cap"));
                })],
                "pages.jsonl line 1: page.text was over the capture cap, so this session cannot be replayed whole",
            ),
            (
                vec![edit(&|i| {
                    sidecar(i).as_object_mut().unwrap().remove("page");
                })],
                "pages.jsonl line 1: a fetch record has no page",
            ),
            (
                vec![edit(&|i| i.capture["channel"] = json!("browser"))],
                "capture.jsonl line 1: channel is not one this converter knows",
            ),
            (
                vec![a(), fetched("b", "https://docs.invalid/a", "B")],
                "pages.jsonl line 2: page.url was captured earlier with different text; replay serves one page per URL",
            ),
            (
                vec![edit(&|i| {
                    sidecar(i).as_object_mut().unwrap().remove("run");
                })],
                "pages.jsonl line 1: run.session_id or run.turn_id is missing",
            ),
            (
                vec![edit(&|i| i.capture["schema_version"] = json!(2))],
                "capture.jsonl line 1: schema_version is not 1",
            ),
            (
                vec![edit(&|i| sidecar(i)["schema_version"] = json!(3))],
                "pages.jsonl line 1: schema_version is not 1",
            ),
            (
                vec![edit(&|i| sidecar(i)["source_id"] = json!("elsewhere"))],
                "pages.jsonl line 1: source_id has no capture.jsonl record",
            ),
            (
                vec![a(), fetched("a", "https://docs.invalid/b", "B")],
                "capture.jsonl line 2: source_id repeats",
            ),
            (
                vec![item("r", "restored-passages", SESSION, "t1", "{}", None)],
                "--session matched no search or fetch record",
            ),
            (
                vec![
                    search_for("s1", "Capture  Format", "first"),
                    search_for("s2", "capture format", "fewer rows fitted"),
                ],
                "capture.jsonl line 2: search-listing query was listed earlier with different rows; replay serves one listing per query",
            ),
        ];
        for (items, expected) in cases {
            let out = tempfile::tempdir().unwrap();
            let dir = write(&items);
            let error = convert(dir.path(), out.path(), "Q", Some(SESSION))
                .unwrap_err()
                .to_string();
            assert_eq!(error, expected);
            assert!(!out.path().join("Q.json").exists(), "{expected}: nothing written");
        }
        let dir = write(&[a()]);
        std::fs::write(dir.path().join("capture.jsonl"), "{not json\n").unwrap();
        let out = tempfile::tempdir().unwrap();
        let error = convert(dir.path(), out.path(), "Q", None).unwrap_err().to_string();
        assert_eq!(error, "capture.jsonl line 1 is not a JSON record");
        std::fs::remove_file(dir.path().join("pages.jsonl")).unwrap();
        std::fs::write(dir.path().join("capture.jsonl"), format!("{}\n", a().capture)).unwrap();
        let error = convert(dir.path(), out.path(), "Q", None).unwrap_err().to_string();
        assert!(error.starts_with("pages.jsonl is unreadable: "), "{error}");
    }

    #[test]
    fn a_query_searched_again_with_the_same_rows_is_kept_once() {
        let dir = write(&[
            search_for("s1", "Capture  Format", "first"),
            search_for("s2", " capture format ", "first"),
            search_for("s3", "another query", "first"),
        ]);
        let out = tempfile::tempdir().unwrap();
        let summary = convert(dir.path(), out.path(), "Q", None).unwrap();
        assert_eq!(summary["listings"], 2);
        let written: Value = serde_json::from_slice(&std::fs::read(out.path().join("Q.json")).unwrap()).unwrap();
        assert_eq!(
            written["listings"][0]["query"], "Capture  Format",
            "the first listing is the one kept"
        );
        assert_eq!(written["listings"][1]["query"], "another query");
    }

    #[test]
    fn the_output_is_never_overwritten_and_the_id_is_checked() {
        let out = tempfile::tempdir().unwrap();
        let dir = write(&[fetched("a", "https://docs.invalid/a", "A")]);
        convert(dir.path(), out.path(), "Q", None).unwrap();
        let error = convert(dir.path(), out.path(), "Q", None).unwrap_err().to_string();
        assert_eq!(error, "OUTPUT_DIR already holds a capture for --question");
        let target = out.path().join("LINK.json");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(out.path().join("missing"), &target).unwrap();
            let error = write_private(&target, b"{}").unwrap_err().to_string();
            assert_eq!(error, "OUTPUT_DIR already holds a capture for --question");
            assert!(
                !out.path().join("missing").exists(),
                "a dangling link is not written through"
            );
        }
        for bad in ["q", "../Q", "", &"Q".repeat(65)] {
            assert!(convert(dir.path(), out.path(), bad, None).is_err(), "{bad}");
        }
    }
}
