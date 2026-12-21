//! #772 capture and replay (#1208 W1): record each corpus question's web inputs
//! once, then run a baseline and its candidates on identical listings and pages.
//!
//! `cargo run --locked --example research_replay -- capture OUTPUT_DIR [--question ID]... [--git-sha SHA]`
//! runs each question as a live chat turn in a disposable home (Tavily only,
//! the configured local model; `TAVILY_API_KEY` must be in the environment),
//! records each delivered listing, reads every listed URL through the harness's
//! own fetch (exact allow rules for those URLs only), and writes
//! `OUTPUT_DIR/<id>.json` in the replay format. Review a capture before copying
//! it into `tests/fixtures/research-baseline/replay/`. Questions whose corpus
//! entry needs a hand-made fixture are skipped.
//!
//! `cargo run --locked --example research_replay -- convert CAPTURE_DIR OUTPUT_DIR --question ID [--session SESSION_ID]`
//! turns one chat session of a console web capture (#1323,
//! `web.capture.enabled`; CAPTURE_DIR is the home's `data/web-capture`) into
//! the same replay form; see `research_replay/convert.rs`.
//!
//! `cargo run --locked --example research_replay -- replay OUTPUT_DIR [--profile baseline|A|B]
//!  [--entry loop|chat] [--loop-turns N] [--repetitions N] [--question ID]... [--captures DIR] [--live]
//!  [--corpus FILE] [--git-sha SHA] [--include-synthetic]`
//! serves each question only its own capture on loopback (one at a time, so
//! two questions sharing a query or URL never see each other's evidence;
//! distinct origins that would become the same replay URL are refused; a
//! `body_file` whose bytes do not match its declared sha256 is refused before
//! any turn): its listings as the Tavily provider, its
//! documents as their own hosts (pinned to loopback, so `https://` captures are
//! served as `http://`). Every other search hop is off and the URL policy holds
//! one exact rule naming a pinned loopback URL, so a turn reads only what a
//! replayed listing granted and nothing leaves loopback. A query or page the
//! capture lacks is answered empty or 404 and reported as a miss; a read the
//! capture recorded as failed is a 404 and not a miss. Each repetition is a
//! server-run `/loop` of `--loop-turns` turns (default 3) in a fresh home on a disposable
//! in-process server, so `web.run_limits` spans its turns as #772 D4 compares;
//! `--entry chat` sends one `/api/chat` turn instead (turn-local limits: a
//! smoke test, not the scored comparison). `--live` uses the configured local
//! model. The default script searches the first captured query. A page
//! alone grants no read, so scripted replay rejects a missing first query
//! before starting the cohort. A served listing can have zero results.
//! Check replay_complete and incomplete_runs even when chat returns 200.
//! With no question filter, replay expects every ID from the chosen corpus.
//! `--question` selects a diagnostic subset; `--include-synthetic` permits test fixtures.
//! Each trial writes `<profile>/<question>-r<n>.json` and its own `.manifest.json`.
//! Live trial manifests sample the selected model's loopback Ollama identity after each
//! turn, without generating or loading a model. Missing, mismatched or changed identity
//! marks the trial incomplete. For a full live comparison, build from a clean
//! checkout with `CGAH_BUILD_COMMIT="$(git rev-parse HEAD)"` and pass the same
//! full commit as `--git-sha`. A mismatch fails before any trials start.
//! The profile summary remains in `<profile>/manifest.json`.
//! Use a fresh profile output directory for each invocation.
#[path = "research_replay/convert.rs"]
mod convert;
#[path = "research_replay/identity.rs"]
mod identity;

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
    server::{
        build_app, live_state::BUILD_COMMIT, schemas::MAX_WEB_QUERY_LEN, state::AppState, transport::Transport,
        AppOptions,
    },
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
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
fn profile_yaml(profile: &str) -> anyhow::Result<&'static str> {
    match profile {
        "baseline" => Ok("{}"),
        "A" => Ok(include_str!("../tests/fixtures/research-baseline/candidates/A.yaml")),
        "B" => Ok(include_str!("../tests/fixtures/research-baseline/candidates/B.yaml")),
        other => anyhow::bail!("unknown profile {other}: use baseline, A or B"),
    }
}

/// Convert a nested candidate overlay to the dotted overrides used by the replay home.
fn profile_overlay(profile: &str) -> anyhow::Result<Vec<(String, Value)>> {
    fn leaves(prefix: &str, mapping: serde_json::Map<String, Value>, out: &mut Vec<(String, Value)>) {
        for (key, value) in mapping {
            let setting = if prefix.is_empty() {
                key
            } else {
                format!("{prefix}.{key}")
            };
            match value {
                Value::Object(child) => leaves(&setting, child, out),
                leaf => out.push((setting, leaf)),
            }
        }
    }
    let mut settings = Vec::new();
    leaves("", serde_yaml_ng::from_str(profile_yaml(profile)?)?, &mut settings);
    Ok(settings)
}

/// A capture's documents and listings, keyed the way replayed requests arrive.
/// A replay run serves one capture at a time (the active question's), so two
/// questions that share a query or URL never see each other's evidence.
#[derive(Default, Clone)]
struct Replay {
    /// Normalized query -> Tavily rows, with each URL already rewritten to `http`.
    listings: BTreeMap<String, Vec<Value>>,
    /// (host, path and query) -> (status, content type, body).
    documents: BTreeMap<ReplayKey, (u16, String, Vec<u8>)>,
    /// Reads the capture recorded as failed: replayed as 404, not as misses.
    failures: BTreeSet<ReplayKey>,
    hosts: Vec<String>,
}

#[derive(Default, Clone)]
struct Served {
    searches: usize,
    pages: usize,
    captured_failures: usize,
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

type ReplayKey = (String, String);

struct ReplayAddress {
    url: url::Url,
    key: ReplayKey,
    origin: url::Origin,
}

/// The replayed form of a captured URL and the source origin it came from.
fn replayed(raw: &str) -> Option<ReplayAddress> {
    let mut url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let origin = url.origin();
    url.set_scheme("http").ok()?;
    url.set_port(None).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    Some(ReplayAddress {
        url,
        key: (host, path),
        origin,
    })
}

#[derive(Default)]
struct ReplayOrigins(BTreeMap<ReplayKey, (url::Origin, String)>);

impl ReplayOrigins {
    fn check(&mut self, address: &ReplayAddress, position: impl std::fmt::Display) -> anyhow::Result<()> {
        match self.0.entry(address.key.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((address.origin.clone(), position.to_string()));
            }
            std::collections::btree_map::Entry::Occupied(entry) => {
                let (origin, first_position) = entry.get();
                anyhow::ensure!(
                    origin == &address.origin,
                    "replay URL collision: {first_position} and {position} have different source origins"
                );
            }
        }
        Ok(())
    }
}

impl Replay {
    /// One capture's world. A `body_file` must carry the sha256 of its exact
    /// bytes and match it, so a changed body is refused before any replay
    /// (the capture file's own hash does not cover an external body).
    fn load(capture: &Value, dir: &Path) -> anyhow::Result<Self> {
        let mut replay = Replay::default();
        replay.absorb(capture, dir, &mut ReplayOrigins::default())?;
        replay.hosts.sort();
        replay.hosts.dedup();
        Ok(replay)
    }

    /// Every capture in one world: only a capture's stand-in for the live web,
    /// where one query or URL has one answer. Never used to replay.
    fn merged(captures: &[Value], dir: &Path) -> anyhow::Result<Self> {
        let mut replay = Replay::default();
        let mut origins = ReplayOrigins::default();
        for capture in captures {
            replay.absorb(capture, dir, &mut origins)?;
        }
        replay.hosts.sort();
        replay.hosts.dedup();
        Ok(replay)
    }

    fn absorb(&mut self, capture: &Value, dir: &Path, origins: &mut ReplayOrigins) -> anyhow::Result<()> {
        let replay = self;
        let id = capture["question"].as_str().unwrap_or("capture");
        {
            for (listing_index, listing) in capture["listings"].as_array().into_iter().flatten().enumerate() {
                let mut rows = Vec::new();
                for (row_index, row) in listing["results"].as_array().into_iter().flatten().enumerate() {
                    if let Some(address) = row["url"].as_str().and_then(replayed) {
                        origins.check(
                            &address,
                            format_args!("{id} listings[{listing_index}].results[{row_index}]"),
                        )?;
                        replay.hosts.push(address.key.0);
                        rows.push(
                            json!({"title":row["title"],"url":address.url.as_str(),"content":row["snippet"],
                            "published_date":row.get("published_date").cloned().unwrap_or(Value::Null),
                            "score":row.get("score").cloned().unwrap_or(Value::Null)}),
                        );
                    }
                }
                replay
                    .listings
                    .insert(normalized(listing["query"].as_str().unwrap_or("")), rows);
            }
            for (index, document) in capture["documents"].as_array().into_iter().flatten().enumerate() {
                let raw = document["url"].as_str().unwrap_or("");
                let address =
                    replayed(raw).ok_or_else(|| anyhow::anyhow!("{id} documents[{index}] URL requires http(s)"))?;
                origins.check(&address, format_args!("{id} documents[{index}]"))?;
                let body = match (document["body"].as_str(), document["body_file"].as_str()) {
                    (Some(body), None) => body.as_bytes().to_vec(),
                    (None, Some(name))
                        if !name.contains(['/', '\\'])
                            && matches!(
                                Path::new(name).components().next(),
                                Some(std::path::Component::Normal(_))
                            ) =>
                    {
                        let bytes = std::fs::read(dir.join(name))?;
                        let declared = document["sha256"].as_str().unwrap_or("");
                        anyhow::ensure!(
                            declared == sha256_bytes(&bytes),
                            "{raw}: body_file {name} does not match its declared sha256; refusing to replay it"
                        );
                        bytes
                    }
                    _ => anyhow::bail!("{raw}: exactly one of body or a plain body_file name"),
                };
                let status = document["status"].as_u64().unwrap_or(200) as u16;
                let content_type = document["content_type"].as_str().unwrap_or("text/plain").to_string();
                replay.hosts.push(address.key.0.clone());
                replay.documents.insert(address.key, (status, content_type, body));
            }
            for (index, failed) in capture["failed_reads"].as_array().into_iter().flatten().enumerate() {
                if let Some(address) = failed["url"].as_str().and_then(replayed) {
                    origins.check(&address, format_args!("{id} failed_reads[{index}]"))?;
                    replay.hosts.push(address.key.0.clone());
                    replay.failures.insert(address.key);
                }
            }
        }
        Ok(())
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
    let key = (host.clone(), path.clone());
    let (document, failed) = {
        let replay = state.replay.lock().unwrap();
        (replay.documents.get(&key).cloned(), replay.failures.contains(&key))
    };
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
        None if failed => {
            served.captured_failures += 1;
            axum::http::StatusCode::NOT_FOUND.into_response()
        }
        None => {
            served.misses.push(format!("page: {host}{path}"));
            axum::http::StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// Serve `replay` on loopback: Tavily at `TAVILY_HOST`, every other host's pages.
async fn serve_world(replay: Replay) -> anyhow::Result<(ReplayState, SocketAddr, tokio::task::JoinSet<()>)> {
    let state = ReplayState {
        replay: Arc::new(Mutex::new(replay)),
        served: Arc::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let app = Router::new()
        .route("/search", post(tavily))
        .fallback(page)
        .with_state(state.clone());
    let mut task = tokio::task::JoinSet::new();
    task.spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((state, address, task))
}

/// The scripted model used without `--live`: search the given query, read the
/// first listed URL, then answer citing it. It exercises the path, not
/// research quality.
#[derive(Clone)]
pub struct Script {
    query: String,
    /// Read this URL instead of the first listed one (tests only).
    fetch: Option<String>,
}

impl Script {
    fn new(query: &str, fetch: Option<String>) -> Self {
        Self {
            query: query.to_owned(),
            fetch,
        }
    }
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
    // Only this turn's tool results: a loop turn's history holds earlier turns.
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    let turn_start = messages.iter().rposition(|m| m["role"] == "user").unwrap_or(0);
    let tools: Vec<Value> = messages[turn_start..]
        .iter()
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
            // The history length varies the reply, so a loop's turns are not a stall.
            reply(
                json!({"role":"assistant","content":format!("Answered from {cited} after {} messages.", messages.len())}),
            )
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

fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// A disposable in-process server, its listener and what built it.
struct Booted {
    server: Arc<AppState>,
    base: String,
    client: reqwest::Client,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    config: serde_yaml_ng::Value,
    config_text: String,
    home: Home,
    _dir: tempfile::TempDir,
}

impl Drop for Booted {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Boot a disposable server: Tavily as the only search hop, Firecrawl off,
/// accounts and TLS off. `world` pins the Tavily host and `hosts` to a loopback
/// listener (replay, or a test standing in for the live web); without it the
/// real endpoints and DNS are used. `script` replaces the configured model.
async fn boot(
    overlay: Vec<(String, Value)>,
    world: Option<(SocketAddr, Vec<String>)>,
    script: Option<Script>,
) -> anyhow::Result<Booted> {
    let dir = tempfile::tempdir()?;
    let home = Home::at(dir.path().join("home"));
    home.ensure_layout()?;
    let mut config: serde_yaml_ng::Value = serde_yaml_ng::from_str(AppConfig::embedded_default())?;
    let mut overrides: Vec<(&str, Value)> = vec![
        ("auth.enabled", json!(false)),
        ("tls.enabled", json!(false)),
        ("models.local_llm.auto_tune", json!(false)),
        ("web.search.provider", json!("tavily")),
        ("web.search.fallback_to_serpapi", json!(false)),
        ("web.search.fallback_to_public_google", json!(false)),
        ("web.firecrawl.enabled", json!(false)),
    ];
    if world.is_some() {
        overrides.push(("security.allow_plaintext_key_file", json!(true)));
    }
    let mut tasks = Vec::new();
    if let Some(script) = script {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}/v1", listener.local_addr()?); // DevSkim: ignore DS137138 because the scripted model binds only to loopback.
        let app = Router::new()
            .route("/v1/chat/completions", post(scripted))
            .route(
                "/api/show",
                post(|| async { Json(json!({"details":{"family":"replay"},"capabilities":["completion"]})) }),
            )
            .with_state(script);
        tasks.push(tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        }));
        overrides.push(("models.local_llm.base_url", json!(base)));
    }
    for (key, value) in overrides {
        set_path(&mut config, key, &value)?;
    }
    for (key, value) in overlay {
        set_path(&mut config, &key, &value)?;
    }
    let config_text = serde_yaml_ng::to_string(&config)?;
    AppConfig::write_private(&home.config_path(), &config_text)?;
    let mut app = AppOptions::new(home.clone());
    app.config = Some(AppConfig::from_str(&config_text, &home.config_path())?);
    app.credential_store = Some(Arc::new(Memory::default()));
    if let Some((address, hosts)) = &world {
        // A stand-in key: the endpoint is a loopback listener, never Tavily.
        cgagentharness::server::env_keys::write_keys(
            &home.root.join(".env"),
            &BTreeMap::from([("TAVILY_API_KEY".to_string(), "replay-fixture-key".to_string())]),
        )?;
        app.web_test_resolve = Some((TAVILY_HOST.into(), *address));
        app.web_test_resolve_extra = hosts.iter().map(|host| (host.clone(), *address)).collect();
        let endpoint = format!("http://{TAVILY_HOST}/search"); // DevSkim: ignore DS137138 because this host is pinned to the loopback replay listener.
        app.web_test_tavily_search = Some(url::Url::parse(&endpoint)?);
    }
    let (router, server) = build_app(app).await?;
    server.settings.lock().unwrap().web_enabled = true;
    // The only rule names one URL on the pinned (or, live, unresolvable)
    // replay host: an empty allowlist refuses every read, granted or not, and
    // the seeded Google rule would permit real pages. Reads therefore go only
    // to URLs a listing granted, and to exact rules a capture adds.
    let anchor = format!("http://{TAVILY_HOST}/policy-anchor"); // DevSkim: ignore DS137138 because this host is pinned to the loopback replay listener or does not resolve.
    std::fs::write(
        server.home.tools_dir().join("web_allowlist.json"),
        serde_json::to_vec(&json!({"version":1,"rules":[]}))?,
    )?;
    server.web.allow_rule(&anchor, "replay", &[], true)?;
    let transport = Transport::load(&server.home, &server.cfg, "127.0.0.1")?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("{}://{}", transport.scheme(), listener.local_addr()?);
    tasks.push(tokio::spawn(async move {
        let _ = transport.serve(listener, router).await;
    }));
    Ok(Booted {
        server,
        base,
        client: reqwest::Client::builder().no_proxy().build()?,
        tasks,
        config,
        config_text,
        home,
        _dir: dir,
    })
}

impl Booted {
    async fn post(&self, path: &str, body: Value) -> anyhow::Result<reqwest::Response> {
        Ok(self
            .client
            .post(format!("{}{path}", self.base))
            .header("x-cyclaw-csrf", &self.server.csrf_token)
            .json(&body)
            .send()
            .await?)
    }

    /// One JSON chat turn in a new session: (status, reply, latency in ms).
    async fn chat(&self, title: &str, question: &str) -> anyhow::Result<(u16, Value, u64)> {
        let session: Value = self
            .post("/api/sessions", json!({"title": title}))
            .await?
            .json()
            .await?;
        let started = Instant::now();
        let response = self
            .post(
                "/api/chat",
                json!({"message": question, "session_id": session["session_id"]}),
            )
            .await?;
        let status = response.status().as_u16();
        let reply: Value = response.json().await.unwrap_or(Value::Null);
        Ok((status, reply, started.elapsed().as_millis() as u64))
    }
}

impl Booted {
    async fn get(&self, path: &str) -> anyhow::Result<Value> {
        Ok(self
            .client
            .get(format!("{}{path}", self.base))
            .header("x-cyclaw-csrf", &self.server.csrf_token)
            .send()
            .await?
            .json()
            .await?)
    }

    /// One server-run `/loop` on the question in a new session, polled to its
    /// end: (start status, `{reply, run, replies}`, latency in ms). Its web
    /// calls are charged to the run, so `web.run_limits` spans its turns.
    async fn run_loop(&self, title: &str, question: &str, turns: u64, live: bool) -> anyhow::Result<(u16, Value, u64)> {
        let session: Value = self
            .post("/api/sessions", json!({"title": title}))
            .await?
            .json()
            .await?;
        let session_id = session["session_id"].as_str().unwrap_or("").to_string();
        let started = Instant::now();
        let response = self
            .post(
                "/api/loop/start",
                json!({"session_id": session_id, "goal": question, "web_mode": "all",
                    "max_turns": turns, "cooldown_ms": 0}),
            )
            .await?;
        let status = response.status().as_u16();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if status != 200 {
            return Ok((status, body, started.elapsed().as_millis() as u64));
        }
        let run_id = body["run"]["run_id"].as_str().unwrap_or("").to_string();
        let deadline = std::time::Duration::from_secs(if live { 3600 } else { 120 });
        let run = loop {
            let polled = self.get(&format!("/api/loop/status?run_id={run_id}")).await?;
            anyhow::ensure!(polled["ok"] == true, "{title}: loop status refused: {polled}");
            if polled["run"]["state"] != "running" {
                break polled["run"].clone();
            }
            anyhow::ensure!(
                started.elapsed() < deadline,
                "{title}: loop run {run_id} did not finish in {deadline:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        let latency = started.elapsed().as_millis() as u64;
        let transcript = self.get(&format!("/api/sessions/{session_id}")).await?;
        let replies: Vec<Value> = transcript["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["role"] == "assistant")
            .map(|m| m["content"].clone())
            .collect();
        let reply = replies.last().cloned().unwrap_or(Value::Null);
        Ok((
            status,
            json!({"reply": reply, "run": run, "replies": replies, "web_sources":transcript["web_sources"]}),
            latency,
        ))
    }
}

/// Corpus questions by id, with whether each needs a hand-made fixture.
fn corpus_questions(corpus: &Value) -> BTreeMap<String, (String, bool)> {
    corpus["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|q| {
            Some((
                q["id"].as_str()?.to_string(),
                (
                    q["question"].as_str()?.to_string(),
                    q["fixture_needed"].as_bool().unwrap_or(false),
                ),
            ))
        })
        .collect()
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// A captured page as the HTML a replay serves: its extracted title and text.
fn page_html(title: &str, text: &str) -> String {
    format!(
        "<!doctype html><html><head><title>{}</title></head><body><pre>{}</pre></body></html>",
        escaped(title),
        escaped(text)
    )
}

// ------------------------------------------------------------------ capture

pub struct CaptureOptions {
    pub output: PathBuf,
    /// (id, question text) to capture.
    pub questions: Vec<(String, String)>,
    pub git_sha: String,
    /// Tests only: a loopback stand-in for the live web (a capture directory
    /// to serve) and a scripted model. Live, both are `None`.
    pub world: Option<PathBuf>,
    pub script: Option<Script>,
    /// Tests only: mark the written captures synthetic.
    pub synthetic: bool,
}

/// Capture each question's listings and pages into `OUTPUT_DIR/<id>.json`.
pub async fn capture(options: &CaptureOptions) -> anyhow::Result<Value> {
    let mut world_task = None;
    let world = match &options.world {
        Some(dir) => {
            if let Some(key) = PROVIDER_KEYS.iter().find(|key| std::env::var_os(key).is_some()) {
                anyhow::bail!("{key} is set in this environment and would be sent to the stand-in endpoint; unset it");
            }
            let captures = read_captures(dir, true)?
                .into_values()
                .map(|(v, _)| v)
                .collect::<Vec<_>>();
            let replay = Replay::merged(&captures, dir)?;
            let hosts = replay.hosts.clone();
            let (_, address, task) = serve_world(replay).await?;
            world_task = Some(task);
            Some((address, hosts))
        }
        None => {
            anyhow::ensure!(
                std::env::var_os("TAVILY_API_KEY").is_some(),
                "a live capture searches Tavily: set TAVILY_API_KEY in the environment"
            );
            None
        }
    };
    let booted = boot(vec![], world, options.script.clone()).await?;
    std::fs::create_dir_all(&options.output)?;
    let mut written = Vec::new();
    for (id, question) in &options.questions {
        let captured_at = cgagentharness::common::iso_now();
        let (status, reply, _) = booted.chat(&format!("capture {id}"), question).await?;
        anyhow::ensure!(status == 200, "{id}: the capture turn returned {status}: {reply}");
        let tools = reply["web_tools"].as_array().cloned().unwrap_or_default();
        let mut listings = Vec::new();
        let mut urls = Vec::new();
        for tool in tools.iter().filter(|t| t["tool"] == "web_search" && t["ok"] == true) {
            let result = &tool["result"];
            let rows: Vec<Value> = result["results"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| {
                    let url = row["url"].as_str()?;
                    urls.push(url.to_string());
                    Some(json!({"url":url,"title":row["title"],"snippet":row["snippet"],
                        "published_date":row.get("source_date").cloned().unwrap_or(Value::Null),
                        "score":row.get("provider_score").cloned().unwrap_or(Value::Null)}))
                })
                .collect();
            listings.push(json!({"provider":result["provider"],"query":result["query"],
                "captured_at":captured_at,"results":rows}));
        }
        urls.sort();
        urls.dedup();
        // Every listed URL, read through the harness's own fetch under an exact
        // rule for that URL alone, so a candidate that reads a different listed
        // page still finds it.
        for chunk in urls.chunks(32) {
            booted.server.web.allow_rules(chunk, "capture", &[], true)?;
        }
        let mut documents = Vec::new();
        let mut failed = Vec::new();
        for url in &urls {
            match booted.server.web.fetch(url, true, &booted.server.audit, "local").await {
                Ok(page) => documents.push(json!({"url":url,"captured_at":cgagentharness::common::iso_now(),
                    "status":page["status"],"content_type":"text/html",
                    "source_content_type":page["content_type"],
                    "body":page_html(page["title"].as_str().unwrap_or(""), page["text"].as_str().unwrap_or(""))})),
                Err(error) => failed.push(json!({"url":url,"code":error.code})),
            }
        }
        let mut record = json!({"issue":772,"question":id,"captured_at":captured_at,
            "note":"Listings are the rows the capture turn was handed after sizing. Each document is the page text the harness extracted, served back as HTML; a PDF's text is replayed as HTML too.",
            "capture_run":{"git_sha":options.git_sha,"model":get_path(&booted.config, "models.local_llm.model").and_then(|v| v.as_str()),
                "queries":listings.iter().map(|l| l["query"].clone()).collect::<Vec<_>>()},
            "listings":listings,"documents":documents,"failed_reads":failed});
        if options.synthetic {
            record["synthetic"] = json!(true);
        }
        let path = options.output.join(format!("{id}.json"));
        std::fs::write(&path, serde_json::to_vec_pretty(&record)?)?;
        written.push(
            json!({"question":id,"listings":record["listings"].as_array().map_or(0, Vec::len),
            "documents":record["documents"].as_array().map_or(0, Vec::len),
            "failed_reads":record["failed_reads"].as_array().map_or(0, Vec::len)}),
        );
    }
    drop(booted);
    drop(world_task);
    Ok(json!({"captured":written}))
}

// ------------------------------------------------------------------- replay

/// How each repetition reaches the model.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Entry {
    /// A server-run `/loop` (`/api/loop/start`): `web.run_limits` spans its
    /// turns, as #772 D4 compares. The scored entry.
    Loop,
    /// One `/api/chat` turn: the limits count per turn. A smoke test of the
    /// replay path, not the D4 comparison.
    Chat,
}

impl Entry {
    fn label(self) -> &'static str {
        match self {
            Self::Loop => "loop",
            Self::Chat => "chat",
        }
    }
}

pub struct Options {
    pub output: PathBuf,
    pub entry: Entry,
    /// `max_turns` of each server-run loop.
    pub loop_turns: u64,
    pub captures: PathBuf,
    pub corpus: PathBuf,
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

/// Capture and sha256 of its file for each eligible, unique question ID.
fn read_captures(dir: &Path, include_synthetic: bool) -> anyhow::Result<BTreeMap<String, (Value, String)>> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    let mut captures = BTreeMap::new();
    for entry in entries {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let text = std::fs::read(&path)?;
        let capture: Value = serde_json::from_slice(&text)?;
        if capture["synthetic"] == true && !include_synthetic {
            continue;
        }
        let id = capture["question"].as_str().unwrap_or("").to_string();
        anyhow::ensure!(
            valid_question_id(&id),
            "invalid replay question ID in {}",
            path.display()
        );
        anyhow::ensure!(
            captures.insert(id.clone(), (capture, sha256_bytes(&text))).is_none(),
            "duplicate replay capture for {id}"
        );
    }
    Ok(captures)
}

/// A replay question ID: 1-64 of `A-Z`, `0-9`, `-` or `_`, so it is also a
/// safe file name.
fn valid_question_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn verify_build_commit(built: Option<&str>, requested: &str) -> anyhow::Result<()> {
    let full_id = |sha: &str| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit());
    let built = built.filter(|sha| full_id(sha)).ok_or_else(|| {
        anyhow::anyhow!("full live replay requires a build with CGAH_BUILD_COMMIT set to its full Git commit ID")
    })?;
    anyhow::ensure!(
        requested.eq_ignore_ascii_case(built),
        "full live replay requires --git-sha matching the executable's full build commit ID"
    );
    Ok(())
}

/// Run one profile over every selected capture and write its records.
pub async fn run(options: &Options, fixtures: &Path) -> anyhow::Result<Value> {
    if let Some(key) = PROVIDER_KEYS.iter().find(|key| std::env::var_os(key).is_some()) {
        anyhow::bail!("{key} is set in this environment and would be sent to the replay endpoint; unset it");
    }
    let full_corpus = options.questions.is_empty() && !options.include_synthetic;
    if full_corpus && options.live && options.entry == Entry::Loop {
        verify_build_commit(BUILD_COMMIT, &options.git_sha)?;
    }
    let corpus_text = std::fs::read_to_string(&options.corpus)?;
    let corpus: Value = serde_json::from_str(&corpus_text)?;
    let questions = corpus_questions(&corpus);
    let mut captures = read_captures(&options.captures, options.include_synthetic)?;
    anyhow::ensure!(!captures.is_empty(), "no replay capture matches the selection");
    let ids: Vec<_> = if full_corpus {
        anyhow::ensure!(
            !questions.is_empty()
                && corpus["questions"]
                    .as_array()
                    .is_some_and(|rows| rows.len() == questions.len()),
            "corpus must contain unique, valid questions"
        );
        anyhow::ensure!(
            captures.keys().all(|id| questions.contains_key(id)),
            "unexpected replay captures outside the corpus"
        );
        questions.keys().cloned().collect()
    } else if options.questions.is_empty() {
        captures.keys().cloned().collect()
    } else {
        options.questions.clone()
    };
    let mut selected = Vec::new();
    for id in ids {
        anyhow::ensure!(
            options.include_synthetic || questions.contains_key(&id),
            "question {id} is outside the corpus"
        );
        let (capture, hash) = captures
            .remove(&id)
            .ok_or_else(|| anyhow::anyhow!("missing or repeated replay question {id}"))?;
        selected.push((id, capture, hash));
    }
    let capture_hashes: BTreeMap<_, _> = selected
        .iter()
        .map(|(id, _, hash)| (id.clone(), hash.clone()))
        .collect();
    // Every capture is loaded (and its body files verified) before any turn
    // runs; each question is then served only its own capture.
    let mut worlds = Vec::new();
    for (id, capture, _) in &selected {
        let replay = Replay::load(capture, &options.captures).map_err(|e| anyhow::anyhow!("{id}: {e}"))?;
        let script = if options.live {
            None
        } else {
            let query = options
                .script_query
                .as_deref()
                .or_else(|| capture["listings"][0]["query"].as_str())
                .filter(|q| !q.trim().is_empty() && q.chars().count() <= MAX_WEB_QUERY_LEN)
                .ok_or_else(|| anyhow::anyhow!(
                    "{id} needs a nonblank listings[0].query of at most {MAX_WEB_QUERY_LEN} characters for scripted replay"
                ))?;
            Some(Script::new(query, options.script_fetch.clone()))
        };
        worlds.push((replay, script));
    }
    let mut hosts: Vec<String> = worlds.iter().flat_map(|(w, _)| w.hosts.clone()).collect();
    hosts.sort();
    hosts.dedup();
    let (state, address, _world_task) = serve_world(Replay::default()).await?;
    let mut overlay = profile_overlay(&options.profile)?;
    // This replay-only allowance exceeds even 20 turns with 30 web calls each.
    // Each trial still exercises D4 and uses a separate cache, ledger and home.
    overlay.push(("web.search.tavily_units_per_day".into(), json!(1000)));
    let out = options.output.join(&options.profile);
    std::fs::create_dir_all(&options.output)?;
    std::fs::create_dir(&out)
        .map_err(|err| anyhow::anyhow!("creating fresh replay output {}: {err}", out.display()))?;
    let mut runs = Vec::new();
    let mut manifest = None;
    let mut first_identity = None;
    for ((id, _, _), (world, script)) in selected.iter().zip(worlds) {
        *state.replay.lock().unwrap() = world;
        let question = questions
            .get(id)
            .map(|(text, _)| text.clone())
            .unwrap_or_else(|| format!("What does the {id} replay capture say?"));
        for repetition in 1..=options.repetitions {
            let booted = boot(overlay.clone(), Some((address, hosts.clone())), script.clone()).await?;
            let mut record = run_one(&booted, &state, options, id, &question, repetition).await?;
            let sample = if options.live {
                let value = |key| get_path(&booted.config, key).and_then(|v| v.as_str()).unwrap_or("");
                identity::sample(value("models.local_llm.base_url"), value("models.local_llm.model"))
                    .await
                    .ok()
            } else {
                None
            };
            let cohort = match &mut manifest {
                Some(cohort) => cohort,
                None => manifest.insert(filled_manifest(
                    fixtures,
                    options,
                    &booted,
                    &corpus_text,
                    &capture_hashes,
                )?),
            };
            // Record each post-turn observation and keep the first successful sample
            // as the cohort reference. Missing metadata leaves the affected trial incomplete.
            let identity_status = if options.live {
                identity::status(sample.as_ref(), first_identity.as_ref(), &corpus["model"])
            } else {
                "scripted"
            };
            if options.live {
                if identity_status != "verified_post_turn" {
                    record["replay_complete"] = json!(false);
                } else if let Some(observed) = sample.as_ref().filter(|_| first_identity.is_none()) {
                    identity::fill(&mut cohort["filled"], observed);
                    first_identity = Some(observed.clone());
                }
            }
            // A separate home can select an ephemeral port. Its effective config and
            // policy hashes therefore belong to this trial, even on the same profile.
            let mut trial = cohort.clone();
            let filled = &mut trial["filled"];
            if options.live {
                identity::fill(filled, sample.as_ref().unwrap_or(&Value::Null));
            }
            filled["model_identity_status"] = json!(identity_status);
            record["model_identity_status"] = json!(identity_status);
            filled["question"] = json!(id);
            filled["repetition"] = json!(repetition);
            filled["replay_complete"] = record["replay_complete"].clone();
            filled["identity"]["config_sha256"] = json!(sha256_bytes(booted.config_text.as_bytes()));
            let policy = std::fs::read(booted.home.tools_dir().join("web_allowlist.json"))?;
            filled["identity"]["web_policy_sha256"] = json!(sha256_bytes(&policy));
            filled["identity"]["replay_sha256"] = json!({id: capture_hashes[id]});
            let stem = format!("{id}-r{repetition}");
            std::fs::write(
                out.join(format!("{stem}.manifest.json")),
                serde_json::to_vec_pretty(&trial)?,
            )?;
            std::fs::write(out.join(format!("{stem}.json")), serde_json::to_vec_pretty(&record)?)?;
            runs.push(record);
        }
    }
    let mut manifest = manifest.ok_or_else(|| anyhow::anyhow!("no replay trials ran"))?;
    let misses = runs
        .iter()
        .map(|r| r["replay"]["misses"].as_array().map_or(0, Vec::len))
        .sum::<usize>();
    let incomplete = runs.iter().filter(|r| r["replay_complete"] != true).count();
    manifest["filled"]["runs"] = json!(runs.len());
    manifest["filled"]["replay_misses"] = json!(misses);
    manifest["filled"]["incomplete_runs"] = json!(incomplete);
    manifest["filled"]["full_corpus"] = json!(full_corpus);
    std::fs::write(out.join("manifest.json"), serde_json::to_vec_pretty(&manifest)?)?;
    anyhow::ensure!(
        !full_corpus || !options.live || options.entry != Entry::Loop || incomplete == 0,
        "{incomplete} replay trials had incomplete evidence or failed; inspect {} before scoring",
        out.display()
    );
    Ok(json!({"profile":options.profile,"runs":runs.len(),"misses":misses,"incomplete_runs":incomplete}))
}

/// The audit events a run's manifest metrics read.
const RUN_EVENTS: [&str; 10] = [
    "chat_model_call",
    "chat_web_turn",
    "web_decision",
    "web_fetch_provenance",
    "web_units_refused",
    "web_run_budget",
    "web_select",
    "loop_run_finished",
    "chat_session_compacted",
    "chat_compaction_skipped",
];

async fn run_one(
    booted: &Booted,
    state: &ReplayState,
    options: &Options,
    id: &str,
    question: &str,
    repetition: usize,
) -> anyhow::Result<Value> {
    *state.served.lock().unwrap() = Served::default();
    let server = &booted.server;
    server.audit.flush();
    let audit_before = std::fs::read_to_string(server.audit.path()).unwrap_or_default().len();
    let title = format!("{id} r{repetition}");
    let (status, reply, latency_ms) = match options.entry {
        Entry::Chat => booted.chat(&title, question).await?,
        Entry::Loop => {
            booted
                .run_loop(&title, question, options.loop_turns, options.live)
                .await?
        }
    };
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
    let web_turns: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "chat_web_turn")
        .collect();
    let quota_refusals = events
        .iter()
        .filter(|event| event["event"] == "web_units_refused")
        .count();
    let completed = if options.entry == Entry::Loop {
        reply["run"]["state"] == "done"
    } else {
        reply["reply"].is_string()
    };
    // Chat can return 200 after refusing the script's search before dispatch.
    // A live model can choose not to search. The script always needs a listing.
    let replay_complete = status == 200
        && completed
        && quota_refusals == 0
        && served.misses.is_empty()
        && (options.live || served.searches > 0);
    Ok(
        json!({"question":id,"repetition":repetition,"entry":options.entry.label(),"status":status,
        "latency_ms":latency_ms,"reply":reply["reply"],"replies":reply["replies"],"web_tools":tools,
        "web_turns":web_turns,"web_sources":reply["web_sources"],"loop":reply.get("run"),"audit":events,
        "replay_complete":replay_complete,
        "replay":{"searches_served":served.searches,"pages_served":served.pages,
            "captured_failures":served.captured_failures,"quota_refusals":quota_refusals,"misses":served.misses}}),
    )
}

fn filled_manifest(
    fixtures: &Path,
    options: &Options,
    booted: &Booted,
    corpus_text: &str,
    capture_hashes: &BTreeMap<String, String>,
) -> anyhow::Result<Value> {
    let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(fixtures.join("manifest.json"))?)?;
    let file_hash = |name: &str| std::fs::read(fixtures.join(name)).map(|b| sha256_bytes(&b)).ok();
    let exe = std::env::current_exe().ok().and_then(|p| std::fs::read(p).ok());
    let model = get_path(&booted.config, "models.local_llm.model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let fixture_model = "scripted replay model (not --live): no Ollama identity";
    let model_metadata = if options.live {
        Value::Null
    } else {
        json!(fixture_model)
    };
    let identity = json!({
        "model_tag": if options.live { json!(model) } else { json!("replay-fixture") },
        "model_digest": model_metadata,
        "modelfile_sha256": model_metadata,
        "loaded_context": model_metadata,
        "ollama_version": model_metadata,
        "harness_git_sha": options.git_sha,
        "binary_sha256": exe.map(|b| sha256_bytes(&b)),
        "config_sha256": sha256_bytes(booted.config_text.as_bytes()),
        "web_policy_sha256": std::fs::read(booted.home.tools_dir().join("web_allowlist.json")).ok().map(|b| sha256_bytes(&b)),
        "corpus_sha256": sha256_bytes(corpus_text.as_bytes()),
        "provenance_sha256": file_hash("provenance.json"),
        "replay_sha256": capture_hashes,
        "home": "separate disposable tempdir for each trial",
        "cache_state": "empty at the start of each trial",
    });
    let settings: serde_json::Map<String, Value> = manifest["settings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|key| key.as_str())
        .map(|key| {
            let value = get_path(&booted.config, key)
                .and_then(|v| serde_json::to_value(v).ok())
                .unwrap_or(Value::Null);
            (key.to_string(), value)
        })
        .collect();
    manifest["filled"] = json!({
        "profile": options.profile,
        "profile_overlay_sha256": sha256_bytes(profile_yaml(&options.profile)?.as_bytes()),
        "repetitions": options.repetitions,
        "identity": identity,
        "settings": settings,
        "permissions": {"account_role":"local (accounts off in the disposable home)","web_enabled":true,
            "goal_web_mode":match options.entry {Entry::Loop => "all (a server-run /loop per repetition)", Entry::Chat => "none (a plain chat turn per repetition)"}},
        "entry": options.entry.label(),
        "budget_scope": match options.entry {
            Entry::Loop => "run-wide: web.run_limits spans the server-run loop's turns (#772 D4)",
            Entry::Chat => "turn-local: each /api/chat turn counts on its own; a smoke test, not the D4 comparison",
        },
        "loop_turns": (options.entry == Entry::Loop).then_some(options.loop_turns),
        "provider_usage": "loopback fixture allowance only; no external provider units",
    });
    Ok(manifest)
}

// ---------------------------------------------------------------------- CLI

fn usage() -> anyhow::Error {
    anyhow::anyhow!(
        "usage: research_replay capture OUTPUT_DIR [options] | research_replay replay OUTPUT_DIR [options] \
         | research_replay convert CAPTURE_DIR OUTPUT_DIR --question ID [--session SESSION_ID]"
    )
}

/// Flags after the output directory, as (name, value) pairs; switches get "".
fn flags(rest: &[String], switches: &[&str]) -> anyhow::Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        if switches.contains(&arg.as_str()) {
            out.push((arg.clone(), String::new()));
        } else {
            let value = iter.next().ok_or_else(|| anyhow::anyhow!("{arg} needs a value"))?;
            out.push((arg.clone(), value.clone()));
        }
    }
    Ok(out)
}

fn parse_replay(args: &[String], fixtures: &Path) -> anyhow::Result<Options> {
    let mut options = Options {
        output: PathBuf::from(args.first().ok_or_else(usage)?),
        entry: Entry::Loop,
        loop_turns: 3,
        captures: fixtures.join("replay"),
        corpus: fixtures.join("corpus.json"),
        profile: "baseline".into(),
        repetitions: 3,
        questions: vec![],
        live: false,
        git_sha: "unrecorded".into(),
        include_synthetic: false,
        script_query: None,
        script_fetch: None,
    };
    for (flag, value) in flags(&args[1..], &["--live", "--include-synthetic"])? {
        match flag.as_str() {
            "--profile" => options.profile = value,
            "--entry" => {
                options.entry = match value.as_str() {
                    "loop" => Entry::Loop,
                    "chat" => Entry::Chat,
                    other => anyhow::bail!("unknown entry {other}: use loop or chat"),
                }
            }
            "--loop-turns" => options.loop_turns = value.parse()?,
            "--repetitions" => options.repetitions = value.parse()?,
            "--question" => options.questions.push(value),
            "--captures" => options.captures = PathBuf::from(value),
            "--corpus" => options.corpus = PathBuf::from(value),
            "--git-sha" => options.git_sha = value,
            "--live" => options.live = true,
            "--include-synthetic" => options.include_synthetic = true,
            other => anyhow::bail!("unknown replay argument {other}"),
        }
    }
    anyhow::ensure!((1..=10).contains(&options.repetitions), "--repetitions must be 1 to 10");
    anyhow::ensure!((1..=20).contains(&options.loop_turns), "--loop-turns must be 1 to 20");
    Ok(options)
}

fn parse_capture(args: &[String], fixtures: &Path) -> anyhow::Result<CaptureOptions> {
    let output = PathBuf::from(args.first().ok_or_else(usage)?);
    let mut wanted = Vec::new();
    let mut git_sha = "unrecorded".to_string();
    for (flag, value) in flags(&args[1..], &[])? {
        match flag.as_str() {
            "--question" => wanted.push(value),
            "--git-sha" => git_sha = value,
            other => anyhow::bail!("unknown capture argument {other}"),
        }
    }
    let corpus: Value = serde_json::from_str(&std::fs::read_to_string(fixtures.join("corpus.json"))?)?;
    let mut questions = Vec::new();
    for (id, (text, fixture_needed)) in corpus_questions(&corpus) {
        if !wanted.is_empty() && !wanted.contains(&id) {
            continue;
        }
        if fixture_needed {
            eprintln!("skip {id}: its corpus entry needs a hand-made fixture, not a live capture");
            continue;
        }
        questions.push((id, text));
    }
    anyhow::ensure!(!questions.is_empty(), "no corpus question matches the selection");
    Ok(CaptureOptions {
        output,
        questions,
        git_sha,
        world: None,
        script: None,
        synthetic: false,
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURES);
    let summary = match args.first().map(String::as_str) {
        Some("capture") => capture(&parse_capture(&args[1..], &fixtures)?).await?,
        Some("replay") => run(&parse_replay(&args[1..], &fixtures)?, &fixtures).await?,
        Some("convert") => {
            let (capture_dir, output) = match &args[1..] {
                [capture_dir, output, ..] => (PathBuf::from(capture_dir), PathBuf::from(output)),
                _ => return Err(usage()),
            };
            let (mut question, mut session) = (None, None);
            for (flag, value) in flags(&args[3..], &[])? {
                match flag.as_str() {
                    "--question" => question = Some(value),
                    "--session" => session = Some(value),
                    other => anyhow::bail!("unknown convert argument {other}"),
                }
            }
            let question = question.ok_or_else(|| anyhow::anyhow!("convert needs --question ID"))?;
            convert::convert(&capture_dir, &output, &question, session.as_deref())?
        }
        _ => return Err(usage()),
    };
    eprintln!("{summary}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURES)
    }

    fn keys_set() -> bool {
        let set = PROVIDER_KEYS.iter().any(|key| std::env::var_os(key).is_some());
        if set {
            eprintln!("SKIP: a provider key is set in this environment");
        }
        set
    }

    fn replay_options(output: &Path, profile: &str) -> Options {
        Options {
            output: output.into(),
            entry: Entry::Chat,
            loop_turns: 3,
            captures: fixtures().join("replay"),
            corpus: fixtures().join("corpus.json"),
            profile: profile.into(),
            repetitions: 1,
            questions: vec!["SYNTHETIC".into()],
            live: false,
            git_sha: "test".into(),
            include_synthetic: true,
            script_query: None,
            script_fetch: None,
        }
    }

    fn run_record(output: &Path, profile: &str) -> Value {
        serde_json::from_slice(&std::fs::read(output.join(profile).join("SYNTHETIC-r1.json")).unwrap()).unwrap()
    }

    #[test]
    fn a_captured_url_is_replayed_over_http_on_its_own_host() {
        let address = replayed("HTTPS://Example.ORG:8443/a/b?q=1").unwrap();
        assert_eq!(address.url.as_str(), "http://example.org/a/b?q=1"); // DevSkim: ignore DS137138 because this asserts the replay rewrite of a synthetic URL.
        assert_eq!(
            (address.key.0.as_str(), address.key.1.as_str()),
            ("example.org", "/a/b?q=1")
        );
        assert!(replayed("ftp://example.org/").is_none());
    }

    #[tokio::test]
    async fn a_replay_url_collision_stops_before_any_trial_output() {
        if keys_set() {
            return;
        }
        let captures = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let mut options = replay_options(output.path(), "baseline");
        options.captures = captures.path().into();
        let https = "https://collision.invalid/doc";
        let http = "http://collision.invalid/doc"; // DevSkim: ignore DS137138 because the synthetic collision is refused before dispatch.
        let alternate = "https://collision.invalid:8443/doc";
        let page = |url| json!({"url":url,"body":"synthetic body"});
        let listing = |urls: &[&str]| json!([{"query":"fixture", "results":urls.iter().map(|url| json!({"url":url})).collect::<Vec<_>>()}]);
        for (listings, documents, failures, positions) in [
            (
                listing(&[https, http]),
                json!([]),
                json!([]),
                ["results[0]", "results[1]"],
            ),
            (
                listing(&[https]),
                json!([page(alternate)]),
                json!([]),
                ["results[0]", "documents[0]"],
            ),
            (
                json!([]),
                json!([page(https), page(alternate)]),
                json!([]),
                ["documents[0]", "documents[1]"],
            ),
            (
                json!([]),
                json!([page(https)]),
                json!([{"url":http}]),
                ["documents[0]", "failed_reads[0]"],
            ),
            (
                listing(&[https]),
                json!([]),
                json!([{"url":http}]),
                ["results[0]", "failed_reads[0]"],
            ),
        ] {
            let capture = json!({"question":"SYNTHETIC","synthetic":true,"listings":listings,
                "documents":documents,"failed_reads":failures});
            std::fs::write(
                captures.path().join("SYNTHETIC.json"),
                serde_json::to_vec(&capture).unwrap(),
            )
            .unwrap();
            let error = run(&options, &fixtures()).await.unwrap_err().to_string();
            assert!(
                error.contains("replay URL collision") && positions.iter().all(|position| error.contains(position)),
                "{error}"
            );
            assert!(!output.path().join("baseline").exists());
        }
    }

    #[test]
    fn origin_identity_is_per_world_and_keeps_distinct_request_keys() {
        let dir = tempfile::tempdir().unwrap();
        let first = json!({"question":"Q1","listings":[{"query":"example","results":[
            {"url":"https://collision.invalid:443/doc#section"},
            {"url":"https://collision.invalid:8443/doc?different"}
        ]}],"documents":[{"url":"https://collision.invalid/doc","body":"first"}]});
        let second =
            json!({"question":"Q2","documents":[{"url":"https://collision.invalid:8443/doc","body":"second"}]});
        assert!(Replay::load(&first, dir.path()).is_ok());
        assert!(Replay::load(&second, dir.path()).is_ok());
        let refused = Replay::merged(&[first, second], dir.path()).err().unwrap().to_string();
        assert!(
            refused.contains("Q1 listings[0].results[0]") && refused.contains("Q2 documents[0]"),
            "{refused}"
        );
    }

    #[test]
    fn profiles_are_the_decided_candidates_and_nothing_else() {
        assert!(profile_overlay("baseline").unwrap().is_empty());
        let a: BTreeMap<_, _> = profile_overlay("A").unwrap().into_iter().collect();
        assert_eq!(a.len(), 2);
        assert_eq!(a["web.run_limits.searches"], 3);
        assert_eq!(a["web.run_limits.reads"], 3);
        let b: BTreeMap<_, _> = profile_overlay("B").unwrap().into_iter().collect();
        assert_eq!(b.len(), 4);
        for (key, value) in a {
            assert_eq!(b[&key], value);
        }
        assert_eq!(b["web.typed_selection"], true);
        assert_eq!(b["web.tool_offer"], "when_asked");
        assert!(profile_overlay("C").is_err());
        // Every overlay key is a shipped setting.
        let shipped: serde_yaml_ng::Value = serde_yaml_ng::from_str(AppConfig::embedded_default()).unwrap();
        for key in b.keys() {
            assert!(get_path(&shipped, key).is_some(), "{key}");
        }
    }

    #[test]
    fn a_captured_page_is_served_as_escaped_html() {
        assert_eq!(
            page_html("A <b> & c", "x < y\n> z"),
            "<!doctype html><html><head><title>A &lt;b&gt; &amp; c</title></head><body><pre>x &lt; y\n&gt; z</pre></body></html>"
        );
    }

    /// End to end on the synthetic capture: the replayed listing and page are
    /// served from loopback, the turn reads the page under its listing's grant,
    /// nothing misses, and the run record and filled manifest are written.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_synthetic_capture_replays_through_a_real_chat_turn() {
        if keys_set() {
            return;
        }
        let output = tempfile::tempdir().unwrap();
        for profile in ["baseline", "B"] {
            let summary = run(&replay_options(output.path(), profile), &fixtures()).await.unwrap();
            assert_eq!(
                (summary["runs"].as_u64(), summary["misses"].as_u64()),
                (Some(1), Some(0)),
                "{summary}"
            );
            let record = run_record(output.path(), profile);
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
            let trial: Value = serde_json::from_slice(
                &std::fs::read(output.path().join(profile).join("SYNTHETIC-r1.manifest.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(trial["filled"]["question"], "SYNTHETIC");
            assert_eq!(trial["filled"]["repetition"], 1);
            assert_eq!(trial["filled"]["replay_complete"], record["replay_complete"]);
            assert_eq!(
                trial["filled"]["identity"]["replay_sha256"],
                manifest["filled"]["identity"]["replay_sha256"]
            );
            let settings = manifest["filled"]["settings"].as_object().unwrap();
            assert_eq!(settings.len(), manifest["settings"].as_array().unwrap().len());
            assert!(settings.values().all(|v| !v.is_null()), "{settings:?}");
            let expected = if profile == "B" { json!(true) } else { json!(false) };
            assert_eq!(settings["web.typed_selection"], expected);
            assert_eq!(
                manifest["filled"]["profile_overlay_sha256"],
                sha256_bytes(profile_yaml(profile).unwrap().as_bytes())
            );
            assert_eq!(
                manifest["filled"]["identity"]["replay_sha256"]["SYNTHETIC"]
                    .as_str()
                    .map(str::len),
                Some(64)
            );
        }
    }

    #[tokio::test]
    async fn scripted_replay_needs_a_first_query_before_starting_any_trial() {
        if keys_set() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut options = replay_options(&dir.path().join("output"), "A");
        let valid = std::fs::read(options.captures.join("synthetic-example.json")).unwrap();
        options.captures = dir.path().join("inputs");
        std::fs::create_dir(&options.captures).unwrap();
        std::fs::write(options.captures.join("first.json"), &valid).unwrap();
        options.questions.push("SECOND".into());
        let mut capture: Value = serde_json::from_slice(&valid).unwrap();
        capture["question"] = json!("SECOND");
        for listings in [
            json!([]),
            json!([{"results":[]}]),
            json!([{"query":"  ","results":[]}]),
            json!([{"query":"q".repeat(MAX_WEB_QUERY_LEN + 1),"results":[]}]),
        ] {
            capture["listings"] = listings;
            std::fs::write(options.captures.join("second.json"), capture.to_string()).unwrap();
            let error = run(&options, &fixtures()).await.unwrap_err().to_string();
            assert!(
                error.contains("SECOND") && error.contains("listings[0].query"),
                "{error}"
            );
            assert!(!options.output.exists());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scripted_replay_distinguishes_a_served_empty_listing_from_a_refused_search() {
        if keys_set() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut options = replay_options(&dir.path().join("output"), "A");
        options.captures = dir.path().join("inputs");
        std::fs::create_dir(&options.captures).unwrap();
        let capture = json!({"question":"SYNTHETIC", "synthetic":true,
            "listings":[{"query":"no matching documents","results":[]}],"documents":[]});
        std::fs::write(options.captures.join("empty.json"), capture.to_string()).unwrap();
        let summary = run(&options, &fixtures()).await.unwrap();
        let record = run_record(&options.output, "A");
        assert_eq!(record["replay"]["searches_served"], 1);
        assert_eq!(record["replay"]["pages_served"], 0);
        assert_eq!(record["replay_complete"], true);
        assert_eq!(summary["incomplete_runs"], 0);

        options.output = dir.path().join("refused");
        options.script_query = Some(r#"/web search "unfinished"#.into());
        let summary = run(&options, &fixtures()).await.unwrap();
        let record = run_record(&options.output, "A");
        assert_eq!(record["web_tools"][0]["code"], "WEB_BAD_QUERY");
        assert_eq!(record["replay"]["searches_served"], 0);
        assert_eq!(record["replay_complete"], false);
        assert_eq!(summary["incomplete_runs"], 1);
    }

    /// A query the capture lacks gets an empty listing and is reported as a
    /// miss; a URL no replayed listing gave is refused before any request, so
    /// a replay never reaches a host it does not pin.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_missing_query_is_reported_and_an_unlisted_url_is_never_read() {
        if keys_set() {
            return;
        }
        let output = tempfile::tempdir().unwrap();
        let mut options = replay_options(output.path(), "baseline");
        options.script_query = Some("a query nobody captured".into());
        let summary = run(&options, &fixtures()).await.unwrap();
        assert_eq!(summary["misses"], 1, "{summary}");
        let record = run_record(output.path(), "baseline");
        assert_eq!(
            record["replay"]["misses"],
            json!(["search: a query nobody captured"]),
            "{record}"
        );
        assert_eq!(record["replay"]["pages_served"], 0, "{record}");
        options.script_query = None;
        options.output = output.path().join("unlisted-url");
        options.script_fetch = Some("https://example.com/not-listed".into());
        let summary = run(&options, &fixtures()).await.unwrap();
        assert_eq!(summary["misses"], 0, "refused before any request: {summary}");
        let record = run_record(&options.output, "baseline");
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
        let mut options = replay_options(output.path(), "baseline");
        options.questions.clear();
        options.include_synthetic = false;
        let refused = run(&options, &fixtures()).await.unwrap_err().to_string();
        assert!(refused.contains("no replay capture"), "{refused}");
    }

    #[tokio::test]
    async fn a_partial_or_duplicate_cohort_is_refused_before_creating_output() {
        if keys_set() {
            return;
        }
        let captures = tempfile::tempdir().unwrap();
        let mut fixture: Value =
            serde_json::from_slice(&std::fs::read(fixtures().join("replay/synthetic-example.json")).unwrap()).unwrap();
        fixture["question"] = json!("I1");
        fixture["synthetic"] = json!(false);
        let fixture = serde_json::to_vec(&fixture).unwrap();
        std::fs::write(captures.path().join("I1.json"), &fixture).unwrap();
        let output = tempfile::tempdir().unwrap();
        let mut options = replay_options(output.path(), "baseline");
        options.captures = captures.path().into();
        options.include_synthetic = false;
        for selected in [vec![], vec!["I1".into(), "I2".into()]] {
            options.questions = selected;
            let refusal = run(&options, &fixtures()).await.unwrap_err().to_string();
            assert!(refusal.contains("missing or repeated replay question"), "{refusal}");
            assert!(!output.path().join("baseline").exists());
        }
        std::fs::write(captures.path().join("duplicate.json"), fixture).unwrap();
        let refusal = run(&options, &fixtures()).await.unwrap_err().to_string();
        assert!(refusal.contains("duplicate replay capture for I1"), "{refusal}");
        assert!(!output.path().join("baseline").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repeated_loops_do_not_inherit_a_fixture_quota_and_keep_turn_receipts() {
        if keys_set() {
            return;
        }
        let captures = tempfile::tempdir().unwrap();
        let mut fixture: Value =
            serde_json::from_slice(&std::fs::read(fixtures().join("replay/synthetic-example.json")).unwrap()).unwrap();
        let ids = ["I1", "I2", "I3", "I4"].map(str::to_string);
        for id in &ids {
            fixture["question"] = json!(id);
            std::fs::write(
                captures.path().join(format!("{id}.json")),
                serde_json::to_vec(&fixture).unwrap(),
            )
            .unwrap();
        }
        let output = tempfile::tempdir().unwrap();
        let mut options = replay_options(output.path(), "baseline");
        options.captures = captures.path().into();
        options.entry = Entry::Loop;
        options.loop_turns = 1;
        options.repetitions = 8;
        for (label, order) in [
            ("forward", ids.to_vec()),
            ("reverse", ids.iter().rev().cloned().collect()),
        ] {
            options.output = output.path().join(label);
            options.questions = order;
            let summary = run(&options, &fixtures()).await.unwrap();
            assert_eq!(
                (summary["runs"].as_u64(), summary["incomplete_runs"].as_u64()),
                (Some(32), Some(0))
            );
            for id in &ids {
                for repetition in 1..=options.repetitions {
                    let path = options.output.join("baseline").join(format!("{id}-r{repetition}.json"));
                    let record: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                    assert_eq!(record["replay"]["searches_served"], 1, "{record}");
                    assert_eq!(record["replay"]["pages_served"], 1, "{record}");
                    assert_eq!(record["web_turns"][0]["calls"], 2, "{record}");
                    assert_eq!(record["web_sources"].as_array().unwrap().len(), 2, "{record}");
                }
            }
        }
    }

    /// Capture, then replay what was captured: the synthetic capture stands in
    /// for the live web. The capture records the turn's listing and reads every
    /// listed URL through the harness's fetch; replaying the result serves the
    /// same listing and page with no miss, and the page text survives.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_capture_replays_with_no_miss_and_the_same_page_text() {
        if keys_set() {
            return;
        }
        let captured = tempfile::tempdir().unwrap();
        let world = tempfile::tempdir().unwrap();
        std::fs::copy(
            fixtures().join("replay/synthetic-example.json"),
            world.path().join("synthetic-example.json"),
        )
        .unwrap();
        let summary = capture(&CaptureOptions {
            output: captured.path().into(),
            questions: vec![("SYNTHETIC".into(), "What does the SYNTHETIC replay capture say?".into())],
            git_sha: "test".into(),
            world: Some(world.path().into()),
            script: Some(Script::new("synthetic capture format", None)),
            synthetic: true,
        })
        .await
        .unwrap();
        assert_eq!(
            summary["captured"],
            json!([{"question":"SYNTHETIC","listings":1,"documents":1,"failed_reads":0}]),
            "{summary}"
        );
        let written: Value =
            serde_json::from_slice(&std::fs::read(captured.path().join("SYNTHETIC.json")).unwrap()).unwrap();
        assert_eq!(written["listings"][0]["query"], "synthetic capture format");
        assert!(
            written["documents"][0].get("sha256").is_none(),
            "an inline body has no sha256"
        );
        assert!(written["documents"][0]["body"]
            .as_str()
            .unwrap()
            .contains("SYNTHETIC_DOCUMENT: shows the capture format only"));
        let output = tempfile::tempdir().unwrap();
        let mut options = replay_options(output.path(), "baseline");
        options.captures = captured.path().into();
        let summary = run(&options, &fixtures()).await.unwrap();
        assert_eq!(summary["misses"], 0, "{summary}");
        let record = run_record(output.path(), "baseline");
        assert_eq!(record["replay"]["pages_served"], 1, "{record}");
        assert_eq!(record["web_tools"][1]["ok"], true, "{record}");
    }

    /// #1323: a console chat turn recorded with `web.capture.enabled`, then
    /// converted, matches what `capture` writes for the same world (listing
    /// rows and page body) and replays with no miss under `baseline` and `A`.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_console_web_capture_converts_to_a_capture_that_replays() {
        if keys_set() {
            return;
        }
        let world = tempfile::tempdir().unwrap();
        std::fs::copy(
            fixtures().join("replay/synthetic-example.json"),
            world.path().join("synthetic-example.json"),
        )
        .unwrap();
        let captures: Vec<Value> = read_captures(world.path(), true)
            .unwrap()
            .into_values()
            .map(|(v, _)| v)
            .collect();
        let replay = Replay::merged(&captures, world.path()).unwrap();
        let hosts = replay.hosts.clone();
        let (_, address, world_task) = serve_world(replay).await.unwrap();
        let booted = boot(
            vec![("web.capture.enabled".into(), json!(true))],
            Some((address, hosts)),
            Some(Script::new("synthetic capture format", None)),
        )
        .await
        .unwrap();
        let mut sessions = Vec::new();
        for title in ["console", "other"] {
            let session: Value = booted
                .post("/api/sessions", json!({"title": title}))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let id = session["session_id"].as_str().unwrap().to_string();
            let response = booted
                .post(
                    "/api/chat",
                    json!({"message": "What does the SYNTHETIC replay capture say?", "session_id": id}),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            sessions.push(id);
        }
        let capture_dir = booted.home.root.join("data/web-capture");
        let converted = tempfile::tempdir().unwrap();
        let summary = convert::convert(&capture_dir, converted.path(), "SYNTHETIC", Some(&sessions[0])).unwrap();
        drop(booted);
        drop(world_task);
        assert_eq!(
            summary,
            json!({"question":"SYNTHETIC","listings":1,"documents":1,"turns":1,
                "skipped":{"other_sessions":2,"restored_passages":0,"unstamped":0}})
        );
        let captured = tempfile::tempdir().unwrap();
        capture(&CaptureOptions {
            output: captured.path().into(),
            questions: vec![("SYNTHETIC".into(), "What does the SYNTHETIC replay capture say?".into())],
            git_sha: "test".into(),
            world: Some(world.path().into()),
            script: Some(Script::new("synthetic capture format", None)),
            synthetic: true,
        })
        .await
        .unwrap();
        let read = |dir: &Path| -> Value {
            serde_json::from_slice(&std::fs::read(dir.join("SYNTHETIC.json")).unwrap()).unwrap()
        };
        let (by_convert, by_capture) = (read(converted.path()), read(captured.path()));
        assert_eq!(by_convert["listings"][0]["query"], by_capture["listings"][0]["query"]);
        assert_eq!(
            by_convert["listings"][0]["results"],
            by_capture["listings"][0]["results"]
        );
        for field in ["url", "status", "content_type", "source_content_type", "body"] {
            assert_eq!(
                by_convert["documents"][0][field], by_capture["documents"][0][field],
                "{field}"
            );
        }
        // #1323 step 4 replays under the reference candidate A.
        for profile in ["baseline", "A"] {
            let output = tempfile::tempdir().unwrap();
            let mut options = replay_options(output.path(), profile);
            options.captures = converted.path().into();
            let summary = run(&options, &fixtures()).await.unwrap();
            assert_eq!(summary["misses"], 0, "{profile}: {summary}");
            let record = run_record(output.path(), profile);
            assert_eq!(record["replay"]["pages_served"], 1, "{profile}: {record}");
            assert_eq!(record["web_tools"][1]["ok"], true, "{profile}: {record}");
        }
    }

    /// A listed URL the capture could not read is kept as a failed read; its
    /// replay is a 404 counted as a captured failure, not a miss.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_capture_read_replays_as_a_captured_failure() {
        if keys_set() {
            return;
        }
        let world = tempfile::tempdir().unwrap();
        let listing = json!({"provider":"tavily","query":"two rows","captured_at":"2026-11-28T00:00:00Z",
            "results":[{"url":"https://gone.invalid/missing","title":"Gone","snippet":"no page"},
                {"url":"https://synthetic.invalid/doc","title":"Here","snippet":"a page"}]});
        let synthetic: Value =
            serde_json::from_slice(&std::fs::read(fixtures().join("replay/synthetic-example.json")).unwrap()).unwrap();
        let mut stand_in = synthetic.clone();
        stand_in["listings"] = json!([listing]);
        std::fs::write(world.path().join("world.json"), serde_json::to_vec(&stand_in).unwrap()).unwrap();
        let captured = tempfile::tempdir().unwrap();
        let summary = capture(&CaptureOptions {
            output: captured.path().into(),
            questions: vec![("SYNTHETIC".into(), "What does the SYNTHETIC replay capture say?".into())],
            git_sha: "test".into(),
            world: Some(world.path().into()),
            script: Some(Script::new("two rows", None)),
            synthetic: true,
        })
        .await
        .unwrap();
        assert_eq!(summary["captured"][0]["failed_reads"], 1, "{summary}");
        assert_eq!(summary["captured"][0]["documents"], 1, "{summary}");
        let output = tempfile::tempdir().unwrap();
        let mut options = replay_options(output.path(), "baseline");
        options.captures = captured.path().into();
        let summary = run(&options, &fixtures()).await.unwrap();
        assert_eq!(summary["misses"], 0, "{summary}");
        let record = run_record(output.path(), "baseline");
        assert_eq!(record["replay"]["captured_failures"], 1, "{record}");
        assert_eq!(
            record["web_tools"][1]["ok"], false,
            "the first listed page is the gone one: {record}"
        );
    }

    /// A capture refuses to run live without a Tavily key in the environment,
    /// rather than booting and failing every search.
    #[tokio::test]
    async fn a_live_capture_needs_a_tavily_key() {
        if std::env::var_os("TAVILY_API_KEY").is_some() {
            return;
        }
        let refused = capture(&CaptureOptions {
            output: tempfile::tempdir().unwrap().path().into(),
            questions: vec![("I1".into(), "q?".into())],
            git_sha: "test".into(),
            world: None,
            script: None,
            synthetic: false,
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(refused.contains("TAVILY_API_KEY"), "{refused}");
    }

    #[test]
    fn capture_skips_questions_that_need_a_hand_made_fixture() {
        let options = parse_capture(&["out".into()], &fixtures()).unwrap();
        let ids: Vec<_> = options.questions.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids.len(), 9, "{ids:?}");
        for fixture in ["I6", "F4", "F6"] {
            assert!(!ids.contains(&fixture), "{fixture}");
        }
    }

    /// Two questions whose captures share a query and a URL but disagree:
    /// each question is served only its own listing and page, so neither
    /// question's evidence (or captured failure) reaches the other.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_questions_sharing_a_url_each_replay_only_their_own_capture() {
        if keys_set() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let listing = json!([{"provider":"tavily","query":"shared query","captured_at":"2026-11-28T00:00:00Z",
            "results":[{"url":"https://shared.invalid/doc","title":"Shared","snippet":"one URL"}]}]);
        let first = json!({"question":"Q1","synthetic":true,"listings":listing,"documents":[{"url":"https://shared.invalid/doc",
            "captured_at":"2026-11-28T00:00:00Z","status":200,"content_type":"text/plain","body":"FIRST_QUESTION_BODY"}]});
        let second = json!({"question":"Q2","synthetic":true,"listings":listing,"documents":[],
            "failed_reads":[{"url":"https://shared.invalid/doc"}]});
        std::fs::write(dir.path().join("q1.json"), serde_json::to_vec(&first).unwrap()).unwrap();
        std::fs::write(dir.path().join("q2.json"), serde_json::to_vec(&second).unwrap()).unwrap();
        let output = tempfile::tempdir().unwrap();
        let mut options = replay_options(output.path(), "baseline");
        options.captures = dir.path().into();
        options.questions = vec!["Q1".into(), "Q2".into()];
        let summary = run(&options, &fixtures()).await.unwrap();
        assert_eq!(summary["misses"], 0, "{summary}");
        let read = |id: &str| -> Value {
            serde_json::from_slice(
                &std::fs::read(output.path().join("baseline").join(format!("{id}-r1.json"))).unwrap(),
            )
            .unwrap()
        };
        let (q1, q2) = (read("Q1"), read("Q2"));
        assert_eq!(q1["replay"]["pages_served"], 1, "{q1}");
        assert_eq!(q1["web_tools"][1]["ok"], true, "{q1}");
        assert_eq!(q2["replay"]["pages_served"], 0, "Q1's page never reaches Q2: {q2}");
        assert_eq!(q2["replay"]["captured_failures"], 1, "{q2}");
        assert_eq!(q2["web_tools"][1]["ok"], false, "{q2}");
    }

    /// A body_file whose bytes changed after capture (or that declares no
    /// sha256) is refused before any turn runs, naming the file.
    #[tokio::test]
    async fn a_changed_body_file_is_refused_before_replay() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("body.txt"), b"captured bytes").unwrap();
        let declared = sha256_bytes(b"captured bytes");
        let capture = |sha: Value| {
            json!({"question":"SYNTHETIC","synthetic":true,"listings":[],"documents":[{"url":"https://synthetic.invalid/doc",
                "captured_at":"2026-11-28T00:00:00Z","status":200,"content_type":"text/plain","body_file":"body.txt","sha256":sha}]})
        };
        assert!(Replay::load(&capture(json!(declared)), dir.path()).is_ok());
        let mut nested = capture(json!(declared));
        nested["documents"][0]["body_file"] = json!("nested/body.txt");
        assert!(Replay::load(&nested, dir.path())
            .err()
            .unwrap()
            .to_string()
            .contains("plain body_file name"));
        std::fs::write(dir.path().join("body.txt"), b"changed bytes").unwrap();
        for sha in [json!(declared), Value::Null] {
            let refused = Replay::load(&capture(sha), dir.path()).err().unwrap().to_string();
            assert!(refused.contains("body.txt") && refused.contains("sha256"), "{refused}");
        }
        std::fs::write(
            dir.path().join("c.json"),
            serde_json::to_vec(&capture(json!(declared))).unwrap(),
        )
        .unwrap();
        let output = tempfile::tempdir().unwrap();
        let mut options = replay_options(output.path(), "baseline");
        options.captures = dir.path().into();
        let refused = run(&options, &fixtures()).await.unwrap_err().to_string();
        assert!(refused.contains("does not match its declared sha256"), "{refused}");
        assert!(!output.path().join("baseline").exists(), "nothing ran: {refused}");
    }

    /// Profile A spends three searches across three turns. The fourth turn
    /// keeps the authorized evidence and offers no tools, even with time left.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_loop_entry_spends_profile_a_across_its_turns() {
        if keys_set() {
            return;
        }
        let output = tempfile::tempdir().unwrap();
        let mut options = replay_options(output.path(), "A");
        options.entry = Entry::Loop;
        options.loop_turns = 6;
        run(&options, &fixtures()).await.unwrap();
        let record = run_record(output.path(), "A");
        assert_eq!(record["entry"], "loop", "{record}");
        assert_eq!(record["status"], 200, "{record}");
        assert_eq!(record["loop"]["stats"]["turns_completed"], 4, "{record}");
        assert_eq!(record["loop"]["reason"], "web budget spent (web.run_limits.searches)");
        assert_eq!(record["replay"]["searches_served"], 3, "{record}");
        let events = record["audit"].as_array().unwrap();
        let model_calls: Vec<_> = events.iter().filter(|e| e["event"] == "chat_model_call").collect();
        assert_eq!(model_calls.last().unwrap()["tools_offered"], 0, "{record}");
        assert!(
            events
                .iter()
                .rev()
                .find(|e| e["event"] == "web_decision")
                .is_some_and(|e| e["action"] == "answer_evidence" && e["reads"].as_u64().unwrap_or(0) > 0),
            "{record}"
        );
        let manifest: Value =
            serde_json::from_slice(&std::fs::read(output.path().join("A").join("manifest.json")).unwrap()).unwrap();
        assert!(
            manifest["filled"]["budget_scope"]
                .as_str()
                .unwrap()
                .starts_with("run-wide"),
            "{manifest}"
        );
        options.entry = Entry::Chat;
        options.output = output.path().join("chat");
        run(&options, &fixtures()).await.unwrap();
        let record = run_record(&options.output, "A");
        assert!(
            !record["audit"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["event"] == "web_run_budget"),
            "one turn never meets the run limit: {record}"
        );
    }

    #[test]
    fn full_live_replay_requires_the_executables_commit() {
        let built = "a".repeat(40);
        assert!(verify_build_commit(Some(&built), &built).is_ok());
        assert!(verify_build_commit(Some(&built), &built.to_ascii_uppercase()).is_ok());
        assert!(verify_build_commit(Some(&built), &"b".repeat(40)).is_err());
        assert!(verify_build_commit(Some(&built), &built[..8]).is_err());
        assert!(verify_build_commit(Some("unrecorded"), &built).is_err());
        assert!(verify_build_commit(None, &built).is_err());
    }

    #[test]
    fn replay_defaults_to_the_loop_entry() {
        let options = parse_replay(&["out".into()], &fixtures()).unwrap();
        assert_eq!((options.entry, options.loop_turns), (Entry::Loop, 3));
        let options = parse_replay(&["out".into(), "--entry".into(), "chat".into()], &fixtures()).unwrap();
        assert_eq!(options.entry, Entry::Chat);
        assert!(parse_replay(&["out".into(), "--entry".into(), "turn".into()], &fixtures()).is_err());
        assert!(parse_replay(&["out".into(), "--loop-turns".into(), "0".into()], &fixtures()).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spending_the_read_limit_synthesizes_within_the_outer_turn_cap() {
        if keys_set() {
            return;
        }
        let fixtures = fixtures().join("replay");
        let capture: Value =
            serde_json::from_slice(&std::fs::read(fixtures.join("synthetic-example.json")).unwrap()).unwrap();
        let replay = Replay::load(&capture, &fixtures).unwrap();
        let hosts = replay.hosts.clone();
        let (state, address, _world_task) = serve_world(replay).await.unwrap();
        let script = Script::new(capture["listings"][0]["query"].as_str().unwrap(), None);
        for (cap, expected_reason) in [
            (
                1,
                "web budget spent (web.run_limits.reads); loop turn limit reached before synthesis",
            ),
            (4, "web budget spent (web.run_limits.reads)"),
        ] {
            *state.served.lock().unwrap() = Served::default();
            let booted = boot(
                vec![("web.run_limits.reads".into(), json!(1))],
                Some((address, hosts.clone())),
                Some(script.clone()),
            )
            .await
            .unwrap();
            let (status, reply, _) = booted
                .run_loop("read cap", "Read the fixture and answer", cap, false)
                .await
                .unwrap();
            assert_eq!(status, 200, "{reply}");
            assert_eq!(reply["run"]["reason"], expected_reason, "{reply}");
            assert_eq!(reply["run"]["stats"]["turns_completed"], cap.min(2), "{reply}");
            assert_eq!(reply["run"]["stats"]["tool_failures"], 0, "{reply}");
            let served = state.served.lock().unwrap();
            assert_eq!((served.searches, served.pages), (1, 1), "{reply}");
        }
    }
}
