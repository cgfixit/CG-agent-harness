//! #772 replay driver (#1208 W1). Runs corpus questions against captured web
//! inputs so a baseline and its candidates see identical listings and pages.
//!
//! `cargo run --locked --example research_replay -- OUTPUT_DIR [--profile baseline|A|B]
//!  [--repetitions N] [--question ID]... [--live] [--git-sha SHA] [--include-synthetic]`
//!
//! Each `tests/fixtures/research-baseline/replay/<id>.json` capture is served on
//! loopback: its listings as the Tavily provider, its documents as their own
//! hosts (pinned to loopback, so `https://` captures are served as `http://`).
//! Every other search hop is off and the URL policy starts empty, so a turn can
//! read only what a replayed listing granted, and nothing leaves loopback. A
//! query or page the capture lacks is answered empty or 404 and reported as a
//! miss. Turns go through the real chat route of a disposable in-process server;
//! `--live` uses the home's configured local model, otherwise a scripted model.
//! Output: one `<profile>/<question>-r<n>.json` per run and `<profile>/manifest.json`.
use axum::{
    extract::{Request, State},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use cgagentharness::{
    common::{
        config::AppConfig,
        credential_store::{CredentialStore, StoreError},
        home::Home,
    },
    server::{build_app, state::AppState, transport::Transport, AppOptions},
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

const FIXTURES: &str = "tests/fixtures/research-baseline";
/// The pinned host the replayed Tavily endpoint answers on.
const TAVILY_HOST: &str = "tavily.replay.invalid";
/// Environment keys that would win over the disposable home's saved key and be
/// sent to the replay endpoint (`AGENTS.md`: an inherited value wins).
const PROVIDER_KEYS: [&str; 3] = ["TAVILY_API_KEY", "SERPAPI_API_KEY", "FIRECRAWL_API_KEY"];

/// The candidate profiles of the 2026-11-28 #772 decisions (decision 4).
fn profile_overlay(profile: &str) -> anyhow::Result<Vec<(&'static str, Value)>> {
    let a = vec![
        ("web.run_limits.searches", json!(3)),
        ("web.run_limits.reads", json!(3)),
    ];
    Ok(match profile {
        "baseline" => vec![],
        "A" => a,
        "B" => {
            let mut b = a;
            b.push(("web.typed_selection", json!(true)));
            b.push(("web.tool_offer", json!("when_asked")));
            b
        }
        other => anyhow::bail!("unknown profile {other}: use baseline, A or B"),
    })
}

/// A capture's documents and listings, keyed the way replayed requests arrive.
#[derive(Default)]
struct Replay {
    /// Normalized query -> Tavily rows, with each URL already rewritten to `http`.
    listings: BTreeMap<String, Vec<Value>>,
    /// (host, path and query) -> (status, content type, body).
    documents: BTreeMap<(String, String), (u16, String, Vec<u8>)>,
    hosts: Vec<String>,
}

#[derive(Default, Clone)]
struct Served {
    searches: usize,
    pages: usize,
    misses: Vec<String>,
}

#[derive(Clone)]
struct ReplayState {
    replay: Arc<Mutex<Replay>>,
    served: Arc<Mutex<Served>>,
}

fn normalized(query: &str) -> String {
    query.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// The replayed form of a captured URL: the same host, path and query over
/// plain `http`, since the host is pinned to a loopback listener.
fn replayed(raw: &str) -> Option<(url::Url, String, String)> {
    let mut url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.set_scheme("http").ok()?;
    url.set_port(None).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    Some((url, host, path))
}

impl Replay {
    fn load(captures: &[Value], fixtures: &Path) -> anyhow::Result<Self> {
        let mut replay = Replay::default();
        for capture in captures {
            for listing in capture["listings"].as_array().into_iter().flatten() {
                let rows = listing["results"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|row| {
                        let (url, host, _) = replayed(row["url"].as_str()?)?;
                        replay.hosts.push(host);
                        Some(json!({"title":row["title"],"url":url.as_str(),"content":row["snippet"],
                            "published_date":row.get("published_date").cloned().unwrap_or(Value::Null),
                            "score":row.get("score").cloned().unwrap_or(Value::Null)}))
                    })
                    .collect();
                replay
                    .listings
                    .insert(normalized(listing["query"].as_str().unwrap_or("")), rows);
            }
            for document in capture["documents"].as_array().into_iter().flatten() {
                let raw = document["url"].as_str().unwrap_or("");
                let (_, host, path) =
                    replayed(raw).ok_or_else(|| anyhow::anyhow!("capture document URL {raw} is not http(s)"))?;
                let body = match (document["body"].as_str(), document["body_file"].as_str()) {
                    (Some(body), None) => body.as_bytes().to_vec(),
                    (None, Some(name)) if !name.contains("..") && !name.contains('/') => {
                        std::fs::read(fixtures.join("replay").join(name))?
                    }
                    _ => anyhow::bail!("{raw}: exactly one of body or a plain body_file name"),
                };
                let status = document["status"].as_u64().unwrap_or(200) as u16;
                let content_type = document["content_type"].as_str().unwrap_or("text/plain").to_string();
                replay.hosts.push(host.clone());
                replay.documents.insert((host, path), (status, content_type, body));
            }
        }
        replay.hosts.sort();
        replay.hosts.dedup();
        Ok(replay)
    }
}

async fn tavily(State(state): State<ReplayState>, Json(request): Json<Value>) -> Json<Value> {
    let query = normalized(request["query"].as_str().unwrap_or(""));
    let rows = state.replay.lock().unwrap().listings.get(&query).cloned();
    let mut served = state.served.lock().unwrap();
    match rows {
        Some(rows) => {
            served.searches += 1;
            Json(json!({"results":rows}))
        }
        None => {
            served.misses.push(format!("search: {query}"));
            Json(json!({"results":[]}))
        }
    }
}

async fn page(State(state): State<ReplayState>, request: Request) -> Response {
    let host = request
        .headers()
        .get("host")
        .and_then(|h| h.to_str().ok())
        .map(|h| h.split(':').next().unwrap_or("").to_ascii_lowercase())
        .unwrap_or_default();
    let path = request
        .uri()
        .path_and_query()
        .map_or("/".to_string(), |p| p.as_str().to_string());
    let document = state
        .replay
        .lock()
        .unwrap()
        .documents
        .get(&(host.clone(), path.clone()))
        .cloned();
    let mut served = state.served.lock().unwrap();
    match document {
        Some((status, content_type, body)) => {
            served.pages += 1;
            (
                axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::OK),
                [("content-type", content_type)],
                body,
            )
                .into_response()
        }
        None => {
            served.misses.push(format!("page: {host}{path}"));
            axum::http::StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// The scripted model used without `--live`: search the capture's first query,
/// read the first listed URL, then answer citing it. It exercises the replay
/// path, not research quality.
#[derive(Clone)]
struct Script {
    query: String,
    /// Read this URL instead of the first listed one (tests only).
    fetch: Option<String>,
}

async fn scripted(State(script): State<Script>, Json(request): Json<Value>) -> Json<Value> {
    let reply = |message: Value| {
        Json(json!({"model":"replay-fixture","choices":[{"finish_reason":
            if message.get("tool_calls").is_some() {"tool_calls"} else {"stop"},"message":message}],
            "usage":{"prompt_tokens":20,"completion_tokens":5}}))
    };
    if request.get("response_format").is_some() {
        return reply(json!({"role":"assistant","content":"{}"}));
    }
    let tools: Vec<Value> = request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| serde_json::from_str(m["content"].as_str()?).ok())
        .collect();
    let call = |name: &str, args: Value| {
        json!({"role":"assistant","content":null,"tool_calls":[{"id":format!("replay_{}", tools.len()),
            "type":"function","function":{"name":name,"arguments":args.to_string()}}]})
    };
    match tools.len() {
        0 if request.get("tools").is_some() => reply(call("web_search", json!({"query":script.query}))),
        1 => match script.fetch.as_deref().or(tools[0]["results"][0]["url"].as_str()) {
            Some(url) => reply(call("web_fetch", json!({"url":url}))),
            None => reply(json!({"role":"assistant","content":"The replayed listing was empty."})),
        },
        _ => {
            let cited = tools.iter().find_map(|t| t["url"].as_str()).unwrap_or("no page");
            reply(json!({"role":"assistant","content":format!("Answered from {cited}.")}))
        }
    }
}

#[derive(Default)]
struct Memory(Mutex<BTreeMap<String, String>>);

impl CredentialStore for Memory {
    fn get(&self, name: &str) -> Result<Option<String>, StoreError> {
        Ok(self.0.lock().unwrap().get(name).cloned())
    }
    fn set(&self, name: &str, value: &str) -> Result<(), StoreError> {
        self.0.lock().unwrap().insert(name.into(), value.into());
        Ok(())
    }
    fn delete(&self, name: &str) -> Result<(), StoreError> {
        self.0.lock().unwrap().remove(name);
        Ok(())
    }
}

fn set_path(config: &mut serde_yaml_ng::Value, dotted: &str, value: &Value) -> anyhow::Result<()> {
    let mut node = config;
    let parts: Vec<_> = dotted.split('.').collect();
    for part in &parts[..parts.len() - 1] {
        node = node
            .get_mut(*part)
            .ok_or_else(|| anyhow::anyhow!("{dotted}: no {part} in the shipped config"))?;
    }
    let last = parts[parts.len() - 1];
    node.as_mapping_mut()
        .ok_or_else(|| anyhow::anyhow!("{dotted}: parent is not a mapping"))?
        .insert(last.into(), serde_yaml_ng::to_value(value)?);
    Ok(())
}

fn get_path<'a>(config: &'a serde_yaml_ng::Value, dotted: &str) -> Option<&'a serde_yaml_ng::Value> {
    dotted.split('.').try_fold(config, |node, part| node.get(part))
}

pub struct Options {
    pub output: PathBuf,
    pub profile: String,
    pub repetitions: usize,
    pub questions: Vec<String>,
    pub live: bool,
    pub git_sha: String,
    pub include_synthetic: bool,
    /// The scripted model's search query and read, replacing the capture's
    /// (tests only; ignored with `--live`).
    pub script_query: Option<String>,
    pub script_fetch: Option<String>,
}

fn parse(args: &[String]) -> anyhow::Result<Options> {
    let mut options = Options {
        output: PathBuf::from(
            args.get(1)
                .ok_or_else(|| anyhow::anyhow!("provide an output directory"))?,
        ),
        profile: "baseline".into(),
        repetitions: 3,
        questions: vec![],
        live: false,
        git_sha: "unrecorded".into(),
        include_synthetic: false,
        script_query: None,
        script_fetch: None,
    };
    let mut rest = args[2..].iter();
    while let Some(arg) = rest.next() {
        let mut value = || {
            rest.next()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("{arg} needs a value"))
        };
        match arg.as_str() {
            "--profile" => options.profile = value()?,
            "--repetitions" => options.repetitions = value()?.parse()?,
            "--question" => options.questions.push(value()?),
            "--git-sha" => options.git_sha = value()?,
            "--live" => options.live = true,
            "--include-synthetic" => options.include_synthetic = true,
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    anyhow::ensure!((1..=10).contains(&options.repetitions), "--repetitions must be 1 to 10");
    Ok(options)
}

fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Run one profile over every selected capture and write its records.
pub async fn run(options: &Options, fixtures: &Path) -> anyhow::Result<Value> {
    if let Some(key) = PROVIDER_KEYS.iter().find(|key| std::env::var_os(key).is_some()) {
        anyhow::bail!("{key} is set in this environment and would be sent to the replay endpoint; unset it");
    }
    let corpus_text = std::fs::read_to_string(fixtures.join("corpus.json"))?;
    let corpus: Value = serde_json::from_str(&corpus_text)?;
    let mut captures = Vec::new();
    let mut capture_hashes = BTreeMap::new();
    let mut entries: Vec<_> = std::fs::read_dir(fixtures.join("replay"))?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let text = std::fs::read(&path)?;
        let capture: Value = serde_json::from_slice(&text)?;
        let id = capture["question"].as_str().unwrap_or("").to_string();
        let wanted = options.questions.is_empty() || options.questions.contains(&id);
        if !wanted || (capture["synthetic"] == true && !options.include_synthetic) {
            continue;
        }
        capture_hashes.insert(id, sha256_bytes(&text));
        captures.push(capture);
    }
    anyhow::ensure!(!captures.is_empty(), "no replay capture matches the selection");
    let replay = Replay::load(&captures, fixtures)?;
    let state = ReplayState {
        replay: Arc::new(Mutex::new(replay)),
        served: Arc::default(),
    };
    let hosts = state.replay.lock().unwrap().hosts.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let replay_address = listener.local_addr()?;
    let replay_app = Router::new()
        .route("/search", post(tavily))
        .fallback(page)
        .with_state(state.clone());
    let replay_task = tokio::spawn(async move { axum::serve(listener, replay_app).await });

    let dir = tempfile::tempdir()?;
    let home = Home::at(dir.path().join("home"));
    home.ensure_layout()?;
    let mut config: serde_yaml_ng::Value = serde_yaml_ng::from_str(AppConfig::embedded_default())?;
    let mut overrides: Vec<(&str, Value)> = vec![
        ("auth.enabled", json!(false)),
        ("tls.enabled", json!(false)),
        ("models.local_llm.auto_tune", json!(false)),
        ("security.allow_plaintext_key_file", json!(true)),
        ("web.search.provider", json!("tavily")),
        ("web.search.fallback_to_serpapi", json!(false)),
        ("web.search.fallback_to_public_google", json!(false)),
        ("web.firecrawl.enabled", json!(false)),
    ];
    let mut model_task = None;
    if !options.live {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}/v1", listener.local_addr()?); // DevSkim: ignore DS137138 because the scripted model binds only to loopback.
        let query = options
            .script_query
            .clone()
            .unwrap_or_else(|| captures[0]["listings"][0]["query"].as_str().unwrap_or("").to_string());
        let app = Router::new()
            .route("/v1/chat/completions", post(scripted))
            .route(
                "/api/show",
                post(|| async { Json(json!({"details":{"family":"replay"},"capabilities":["completion"]})) }),
            )
            .with_state(Script {
                query,
                fetch: options.script_fetch.clone(),
            });
        model_task = Some(tokio::spawn(async move { axum::serve(listener, app).await }));
        overrides.push(("models.local_llm.base_url", json!(base)));
    }
    overrides.extend(profile_overlay(&options.profile)?);
    for (key, value) in &overrides {
        set_path(&mut config, key, value)?;
    }
    let text = serde_yaml_ng::to_string(&config)?;
    AppConfig::write_private(&home.config_path(), &text)?;
    cgagentharness::server::env_keys::write_keys(
        &home.root.join(".env"),
        &BTreeMap::from([("TAVILY_API_KEY".to_string(), "replay-fixture-key".to_string())]),
    )?;
    let mut app = AppOptions::new(home.clone());
    app.config = Some(AppConfig::from_str(&text, &home.config_path())?);
    app.credential_store = Some(Arc::new(Memory::default()));
    app.web_test_resolve = Some((TAVILY_HOST.into(), replay_address));
    app.web_test_resolve_extra = hosts.iter().map(|host| (host.clone(), replay_address)).collect();
    app.web_test_tavily_search = Some(url::Url::parse(&format!("http://{TAVILY_HOST}/search"))?); // DevSkim: ignore DS137138 because this host is pinned to the loopback replay listener.
    let (router, server) = build_app(app).await?;
    server.settings.lock().unwrap().web_enabled = true;
    // The only rule names one pinned loopback URL: an empty allowlist refuses
    // every read, granted or not, and the seeded Google rule would permit real
    // pages. Reads therefore go only to URLs a replayed listing granted.
    let anchor = format!("http://{TAVILY_HOST}/policy-anchor"); // DevSkim: ignore DS137138 because this host is pinned to the loopback replay listener.
    let rules = json!({"version":1,"rules":[]});
    std::fs::write(
        server.home.tools_dir().join("web_allowlist.json"),
        serde_json::to_vec(&rules)?,
    )?;
    server.web.allow_rule(&anchor, "replay", &[], true)?;
    let transport = Transport::load(&server.home, &server.cfg, "127.0.0.1")?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("{}://{}", transport.scheme(), listener.local_addr()?);
    let serve_task = tokio::spawn(async move { transport.serve(listener, router).await });
    let client = reqwest::Client::builder().no_proxy().build()?;

    let out = options.output.join(&options.profile);
    std::fs::create_dir_all(&out)?;
    let mut runs = Vec::new();
    for capture in &captures {
        let id = capture["question"].as_str().unwrap_or("");
        let question = corpus["questions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|q| q["id"] == id)
            .and_then(|q| q["question"].as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("What does the {id} replay capture say?"));
        for repetition in 1..=options.repetitions {
            let record = run_one(&server, &client, &base, &state, id, &question, repetition).await?;
            std::fs::write(
                out.join(format!("{id}-r{repetition}.json")),
                serde_json::to_vec_pretty(&record)?,
            )?;
            runs.push(record);
        }
    }
    let manifest = filled_manifest(
        fixtures,
        options,
        &config,
        &text,
        &home,
        &corpus_text,
        &capture_hashes,
        &runs,
    )?;
    std::fs::write(out.join("manifest.json"), serde_json::to_vec_pretty(&manifest)?)?;
    serve_task.abort();
    replay_task.abort();
    if let Some(task) = model_task {
        task.abort();
    }
    Ok(json!({"profile":options.profile,"runs":runs.len(),
        "misses":runs.iter().map(|r| r["replay"]["misses"].as_array().map_or(0, Vec::len)).sum::<usize>()}))
}

/// The audit events a run's manifest metrics read.
const RUN_EVENTS: [&str; 8] = [
    "chat_model_call",
    "chat_web_turn",
    "web_decision",
    "web_fetch_provenance",
    "web_units_refused",
    "web_run_budget",
    "web_select",
    "loop_run_finished",
];

async fn run_one(
    server: &AppState,
    client: &reqwest::Client,
    base: &str,
    state: &ReplayState,
    id: &str,
    question: &str,
    repetition: usize,
) -> anyhow::Result<Value> {
    *state.served.lock().unwrap() = Served::default();
    server.audit.flush();
    let audit_before = std::fs::read_to_string(server.audit.path()).unwrap_or_default().len();
    let call = |path: &str, body: Value| {
        client
            .post(format!("{base}{path}"))
            .header("x-cyclaw-csrf", &server.csrf_token)
            .json(&body)
            .send()
    };
    let session: Value = call("/api/sessions", json!({"title": format!("{id} r{repetition}")}))
        .await?
        .json()
        .await?;
    let started = Instant::now();
    let response = call(
        "/api/chat",
        json!({"message": question, "session_id": session["session_id"]}),
    )
    .await?;
    let status = response.status().as_u16();
    let reply: Value = response.json().await.unwrap_or(Value::Null);
    let latency_ms = started.elapsed().as_millis() as u64;
    server.audit.flush();
    let audit = std::fs::read_to_string(server.audit.path()).unwrap_or_default();
    let events: Vec<Value> = audit
        .get(audit_before..)
        .unwrap_or("")
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| RUN_EVENTS.contains(&line["event"].as_str().unwrap_or("")))
        .collect();
    let tools: Vec<Value> = reply["web_tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| json!({"tool":t["tool"],"ok":t["ok"],"code":t["code"],"target":t["target"]}))
        .collect();
    let served = state.served.lock().unwrap().clone();
    Ok(
        json!({"question":id,"repetition":repetition,"status":status,"turn_latency_ms":latency_ms,
        "reply":reply["reply"],"web_tools":tools,"audit":events,
        "replay":{"searches_served":served.searches,"pages_served":served.pages,"misses":served.misses}}),
    )
}

#[allow(clippy::too_many_arguments)]
fn filled_manifest(
    fixtures: &Path,
    options: &Options,
    config: &serde_yaml_ng::Value,
    config_text: &str,
    home: &Home,
    corpus_text: &str,
    capture_hashes: &BTreeMap<String, String>,
    runs: &[Value],
) -> anyhow::Result<Value> {
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(fixtures.join("manifest.json"))?)?;
    let file_hash = |name: &str| std::fs::read(fixtures.join(name)).map(|b| sha256_bytes(&b)).ok();
    let exe = std::env::current_exe().ok().and_then(|p| std::fs::read(p).ok());
    let model = get_path(config, "models.local_llm.model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let fixture_model = "scripted replay model (not --live): no Ollama identity";
    let identity = json!({
        "model_tag": if options.live { json!(model) } else { json!("replay-fixture") },
        "model_digest": if options.live { json!("record from Ollama /api/tags") } else { json!(fixture_model) },
        "modelfile_sha256": if options.live { json!("record from ollama show --modelfile") } else { json!(fixture_model) },
        "loaded_context": if options.live { json!("record from /api/ps") } else { json!(fixture_model) },
        "ollama_version": if options.live { json!("record from /api/version") } else { json!(fixture_model) },
        "harness_git_sha": options.git_sha,
        "binary_sha256": exe.map(|b| sha256_bytes(&b)),
        "config_sha256": sha256_bytes(config_text.as_bytes()),
        "web_policy_sha256": std::fs::read(home.tools_dir().join("web_allowlist.json")).ok().map(|b| sha256_bytes(&b)),
        "corpus_sha256": sha256_bytes(corpus_text.as_bytes()),
        "provenance_sha256": file_hash("provenance.json"),
        "replay_sha256": capture_hashes,
        "home": "disposable tempdir, removed after the run",
        "cache_state": "empty at start",
    });
    let settings: serde_json::Map<String, Value> = manifest["settings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|key| key.as_str())
        .map(|key| {
            let value = get_path(config, key)
                .and_then(|v| serde_json::to_value(v).ok())
                .unwrap_or(Value::Null);
            (key.to_string(), value)
        })
        .collect();
    manifest["filled"] = json!({
        "profile": options.profile,
        "repetitions": options.repetitions,
        "identity": identity,
        "settings": settings,
        "permissions": {"account_role":"local (accounts off in the disposable home)","web_enabled":true,"goal_web_mode":"none (a plain chat turn per question)"},
        "provider_usage": "not applicable: replay spends no provider units",
        "runs": runs.len(),
        "replay_misses": runs.iter().map(|r| r["replay"]["misses"].as_array().map_or(0, Vec::len)).sum::<usize>(),
    });
    Ok(manifest)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let options = parse(&args)?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURES);
    let summary = run(&options, &fixtures).await?;
    eprintln!("{summary}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURES)
    }

    #[test]
    fn a_captured_url_is_replayed_over_http_on_its_own_host() {
        let (url, host, path) = replayed("HTTPS://Example.ORG:8443/a/b?q=1").unwrap();
        assert_eq!(url.as_str(), "http://example.org/a/b?q=1"); // DevSkim: ignore DS137138 because this asserts the replay rewrite of a synthetic URL.
        assert_eq!((host.as_str(), path.as_str()), ("example.org", "/a/b?q=1"));
        assert!(replayed("ftp://example.org/").is_none());
    }

    #[test]
    fn profiles_are_the_decided_candidates_and_nothing_else() {
        assert!(profile_overlay("baseline").unwrap().is_empty());
        let a: BTreeMap<_, _> = profile_overlay("A").unwrap().into_iter().collect();
        assert_eq!(a.len(), 2);
        assert_eq!(a["web.run_limits.searches"], 3);
        let b: BTreeMap<_, _> = profile_overlay("B").unwrap().into_iter().collect();
        assert_eq!(b["web.typed_selection"], true);
        assert_eq!(b["web.tool_offer"], "when_asked");
        assert!(profile_overlay("C").is_err());
        // Every overlay key is a shipped setting.
        let shipped: serde_yaml_ng::Value = serde_yaml_ng::from_str(AppConfig::embedded_default()).unwrap();
        for key in b.keys() {
            assert!(get_path(&shipped, key).is_some(), "{key}");
        }
    }

    /// End to end on the synthetic capture: the replayed listing and page are
    /// served from loopback, the turn reads the page under its listing's grant,
    /// nothing misses, and the run record and filled manifest are written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_synthetic_capture_replays_through_a_real_chat_turn() {
        if PROVIDER_KEYS.iter().any(|key| std::env::var_os(key).is_some()) {
            eprintln!("SKIP: a provider key is set in this environment");
            return;
        }
        let output = tempfile::tempdir().unwrap();
        for profile in ["baseline", "B"] {
            let options = Options {
                output: output.path().into(),
                profile: profile.into(),
                repetitions: 1,
                questions: vec!["SYNTHETIC".into()],
                live: false,
                git_sha: "test".into(),
                include_synthetic: true,
                script_query: None,
                script_fetch: None,
            };
            let summary = run(&options, &fixtures()).await.unwrap();
            assert_eq!(
                (summary["runs"].as_u64(), summary["misses"].as_u64()),
                (Some(1), Some(0)),
                "{summary}"
            );
            let record: Value =
                serde_json::from_slice(&std::fs::read(output.path().join(profile).join("SYNTHETIC-r1.json")).unwrap())
                    .unwrap();
            assert_eq!(record["status"], 200, "{record}");
            assert_eq!(record["replay"]["searches_served"], 1, "{record}");
            assert_eq!(record["replay"]["pages_served"], 1, "{record}");
            let tools = record["web_tools"].as_array().unwrap();
            assert_eq!(tools[1]["tool"], "web_fetch", "{record}");
            assert_eq!(tools[1]["ok"], true, "{record}");
            assert!(record["audit"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["event"] == "chat_web_turn"));
            let manifest: Value =
                serde_json::from_slice(&std::fs::read(output.path().join(profile).join("manifest.json")).unwrap())
                    .unwrap();
            let settings = manifest["filled"]["settings"].as_object().unwrap();
            assert_eq!(settings.len(), manifest["settings"].as_array().unwrap().len());
            assert!(settings.values().all(|v| !v.is_null()), "{settings:?}");
            let expected = if profile == "B" { json!(true) } else { json!(false) };
            assert_eq!(settings["web.typed_selection"], expected);
            assert_eq!(
                manifest["filled"]["identity"]["replay_sha256"]["SYNTHETIC"]
                    .as_str()
                    .map(str::len),
                Some(64)
            );
        }
    }

    /// A query the capture lacks gets an empty listing and is reported as a
    /// miss; a URL no replayed listing gave is refused before any request, so
    /// a replay never reaches a host it does not pin.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_missing_query_is_reported_and_an_unlisted_url_is_never_read() {
        if PROVIDER_KEYS.iter().any(|key| std::env::var_os(key).is_some()) {
            eprintln!("SKIP: a provider key is set in this environment");
            return;
        }
        let output = tempfile::tempdir().unwrap();
        let mut options = Options {
            output: output.path().into(),
            profile: "baseline".into(),
            repetitions: 1,
            questions: vec!["SYNTHETIC".into()],
            live: false,
            git_sha: "test".into(),
            include_synthetic: true,
            script_query: Some("a query nobody captured".into()),
            script_fetch: None,
        };
        let summary = run(&options, &fixtures()).await.unwrap();
        assert_eq!(summary["misses"], 1, "{summary}");
        let record: Value =
            serde_json::from_slice(&std::fs::read(output.path().join("baseline").join("SYNTHETIC-r1.json")).unwrap())
                .unwrap();
        assert_eq!(
            record["replay"]["misses"],
            json!(["search: a query nobody captured"]),
            "{record}"
        );
        assert_eq!(record["replay"]["pages_served"], 0, "{record}");
        options.script_query = None;
        options.script_fetch = Some("https://example.com/not-listed".into());
        let summary = run(&options, &fixtures()).await.unwrap();
        assert_eq!(summary["misses"], 0, "refused before any request: {summary}");
        let record: Value =
            serde_json::from_slice(&std::fs::read(output.path().join("baseline").join("SYNTHETIC-r1.json")).unwrap())
                .unwrap();
        let fetch = &record["web_tools"][1];
        assert_eq!(fetch["ok"], false, "{record}");
        assert_eq!(fetch["code"], "WEB_HOST_DENIED", "{record}");
        assert_eq!(record["replay"]["pages_served"], 0, "{record}");
    }

    /// A synthetic capture is never replayed unless asked for, so it cannot
    /// enter a baseline by accident.
    #[tokio::test]
    async fn a_synthetic_capture_is_skipped_by_default() {
        let output = tempfile::tempdir().unwrap();
        let options = Options {
            output: output.path().into(),
            profile: "baseline".into(),
            repetitions: 1,
            questions: vec![],
            live: false,
            git_sha: "test".into(),
            include_synthetic: false,
            script_query: None,
            script_fetch: None,
        };
        let refused = run(&options, &fixtures()).await.unwrap_err().to_string();
        assert!(refused.contains("no replay capture"), "{refused}");
    }
}
