//! #875: evidence selection and offline handoffs at an exact read's budget.
//!
//! `cargo run --locked --example evidence_selection_eval -- --synthetic`
//! `cargo run --locked --example evidence_selection_eval -- --corpus FILE [--embed-model all-minilm [--embed-url URL]]`
//! `cargo run --locked --example evidence_selection_eval -- --handoff CASE [--reply FILE]`
//! `cargo run --locked --example evidence_selection_eval -- --extract FILE --content-type TYPE --url URL [--pdf-worker BIN]`
//!
//! `--extract` (#875 phase 2) reads one downloaded source as an exact
//! `web_fetch` of URL would: the shipped size caps and type list, then
//! production `web_search::extract` for HTML or text, or `pdf_text::extract`
//! for a PDF in the `BIN pdf-text-worker` child (BIN is `cgagentharness` from
//! this checkout; a PDF needs it). It fetches nothing and prints the raw and
//! extracted SHA-256 with the text. `tests/fixtures/evidence-selection/`
//! holds the four pilot sources extracted this way.
//!
//! Three candidates pick passages from one page under the same budget
//! (three passages, 3,600 characters):
//! - `lexical`: production `retrieve(page, question, 3)`, as an exact `web_fetch`.
//! - `follow_up`: that ranking interleaved with one lexical lookup of the
//!   case's frozen `follow_up` query, repeats dropped.
//! - `minilm`: lexical rank (production's 16 returns) fused by reciprocal rank
//!   with MiniLM cosine over every passage in the pool, then production's
//!   near-duplicate rules. Needs `--embed-model`; Ollama on loopback only.
//!   Listing and embedding require a direct 2xx response. No redirects.
//!   Harness never pulls or enables the model. Inputs are sent with
//!   `truncate: false`, so a passage longer than the embedder's context fails
//!   the run instead of being scored on its first part. The candidate keeps the
//!   name `minilm` whatever `--embed-model` names, so the report records the
//!   model that ran as `embed_model` (`name` and the embedder's `digest` from
//!   `/api/tags`), at the top and in `summary.minilm`; a model the embedder
//!   does not list is refused before any scoring.
//!   Each reply must give one nonempty vector per input, with the same
//!   dimension within the batch and finite, nonzero norms in f32. An invalid
//!   row stops the run without a report. Orthogonal vectors can score zero.
//!
//! Corpus: `{version: 1, cases: [{id, text, question, follow_up, gold: [{id,
//! kind, quote}]}]}`, where `kind` is `negation`, `exception`, `number` or
//! `plain`. `text` is the page as the production worker extracted it.
//!
//! `ceiling` (per case and in `summary`) is the most gold spans any passages
//! of the production chunking can cover within the same budget, by exhaustive
//! search over the passages that overlap a gold span (no other passage can
//! cover one). It separates "the ranker misses" from "the budget cannot hold
//! the evidence": a candidate's miss below the ceiling is a ranking loss, a
//! miss above it is the budget. It depends on no model and changes no verdict.
//!
//! `noise_control` (operator decision on #875, 2026-12-16) runs the `minilm`
//! fusion with `Noise` vectors instead of a model's: 32 values per text from
//! SHA-256 of `seed:text`, one run per seed in `NOISE_SEEDS`. It needs no
//! model and always runs. Its bar is the most spans any seed covers. With a
//! model, `summary.minilm.advances` is true only when the candidate passes,
//! covers more spans than `lexical` (the zero-gain decision) and covers more
//! than that bar. `verdict` is unchanged.
//!
//! A gold span is covered when the selected passages hold every byte of it.
//! A span missing from the page text is an extraction miss, kept apart from
//! selection misses. Verdict (operator decision, 2026-12-08): a candidate
//! passes when it covers at least as many spans as `lexical` and loses none of
//! the negation, exception or number spans `lexical` covers.
use anyhow::{bail, ensure, Context};
use cgagentharness::{
    common::{config::AppConfig, pdf_text, sha256_bytes_hex, sha256_hex},
    server::{
        web_index::{passages, retrieve, select_by_score, Passage},
        web_policy::{Policy, Rule},
        web_search::{self, Limits, Page},
    },
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

#[path = "evidence_selection_eval/handoff.rs"]
mod handoff;

const PASSAGES: usize = 3;
const CHARS: usize = 3600;
/// Production lexical returns at most 16 hits.
const LEXICAL_POOL: usize = 16;
/// Reciprocal-rank-fusion constant.
const RRF_K: f32 = 60.0;
const ORIGIN: &str = "https://eval.invalid/";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Corpus {
    version: u32,
    cases: Vec<Case>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    id: String,
    text: String,
    question: String,
    follow_up: String,
    gold: Vec<Gold>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Gold {
    id: String,
    kind: Kind,
    quote: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Negation,
    Exception,
    Number,
    Plain,
}

impl Kind {
    /// The span kinds a candidate may not lose against `lexical`.
    fn guarded(self) -> bool {
        !matches!(self, Kind::Plain)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Covered,
    SelectionMiss,
    ExtractionMiss,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Covered => "covered",
            Status::SelectionMiss => "selection_miss",
            Status::ExtractionMiss => "extraction_miss",
        }
    }
}

/// Embeds texts. Ollama in a run; a fixed map in tests.
trait Embed {
    fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>>;
    /// The model that ran, as `{name, digest}`, so a swapped model is never
    /// reported as another.
    fn model(&self) -> Value;
}

struct Ollama {
    client: reqwest::blocking::Client,
    url: String,
    model: String,
    digest: String,
}

/// The digest `/api/tags` lists for `model`; a bare name means its `:latest` tag.
fn listed_digest(tags: &Value, model: &str) -> anyhow::Result<String> {
    let wanted = if model.contains(':') {
        model.to_string()
    } else {
        format!("{model}:latest")
    };
    tags["models"]
        .as_array()
        .context("the embedder's model list has no models array")?
        .iter()
        .find(|m| {
            [&m["name"], &m["model"]]
                .iter()
                .any(|n| n.as_str() == Some(wanted.as_str()))
        })
        .and_then(|m| m["digest"].as_str())
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .context("--embed-model is not in the embedder's model list with a digest")
}

/// The embedder's base URL, refused unless it is plain HTTP on loopback.
fn loopback_url(base: &str) -> anyhow::Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(base).context("--embed-url is not a URL")?;
    let host = parsed.host_str().unwrap_or_default();
    let loopback = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    ensure!(
        loopback && parsed.scheme() == "http",
        "--embed-url must be http on loopback"
    );
    Ok(parsed)
}

impl Ollama {
    fn send(request: reqwest::blocking::RequestBuilder) -> anyhow::Result<reqwest::blocking::Response> {
        let response = request.send()?;
        // error_for_status accepts redirects, including ones with usable JSON.
        ensure!(
            response.status().is_success(),
            "embedder returned HTTP {} instead of a direct success",
            response.status().as_u16()
        );
        Ok(response)
    }

    fn new(base: &str, model: &str) -> anyhow::Result<Self> {
        let parsed = loopback_url(base)?;
        ensure!(!model.trim().is_empty(), "--embed-model is empty");
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(120))
            .build()?;
        let tags: Value = Self::send(client.get(parsed.join("/api/tags")?))?
            .json()
            .context("the embedder's model list is not JSON")?;
        Ok(Self {
            digest: listed_digest(&tags, model)?,
            client,
            url: parsed.join("/api/embed")?.to_string(),
            model: model.into(),
        })
    }
}

impl Embed for Ollama {
    fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
        #[derive(Deserialize)]
        struct Reply {
            embeddings: Vec<Vec<f32>>,
        }
        let request = self
            .client
            .post(&self.url)
            .json(&json!({"model": self.model, "input": texts, "truncate": false}));
        let reply: Reply = Self::send(request)?.json().context("embed reply has no embeddings")?;
        ensure!(
            reply.embeddings.len() == texts.len(),
            "embed reply count differs from input count"
        );
        Ok(reply.embeddings)
    }

    fn model(&self) -> Value {
        json!({"name": self.model, "digest": self.digest})
    }
}

/// The random-vector control: deterministic per (seed, text), no model.
struct Noise(u64);

impl Embed for Noise {
    fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
        texts
            .iter()
            .map(|t| {
                let hex = sha256_hex(&format!("{}:{t}", self.0));
                (0..32)
                    .map(|i| {
                        let byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)?;
                        Ok(f32::from(byte) / 255.0 - 0.5)
                    })
                    .collect()
            })
            .collect()
    }

    fn model(&self) -> Value {
        json!({"name": format!("noise-{}", self.0), "digest": null})
    }
}

/// Fixed before any real-model run; the control's bar is the max over these.
const NOISE_SEEDS: [u64; 10] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];

/// Row zero is the question. A malformed reply must not become a tied
/// ranking, since passage order would then decide which evidence wins.
fn cosine_scores(query: &[f32], passages: &[Vec<f32>]) -> anyhow::Result<Vec<(usize, f32)>> {
    let norm = |row: usize, v: &[f32]| -> anyhow::Result<f32> {
        ensure!(!v.is_empty(), "embeddings[{row}] is empty");
        ensure!(
            v.len() == query.len(),
            "embeddings[{row}] differs in length from embeddings[0]"
        );
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        ensure!(
            n.is_finite() && n > 0.0,
            "embeddings[{row}] needs a finite, nonzero norm"
        );
        Ok(n)
    };
    let query_norm = norm(0, query)?;
    let mut scores = Vec::with_capacity(passages.len());
    for (i, passage) in passages.iter().enumerate() {
        let denominator = query_norm * norm(i + 1, passage)?;
        let dot: f32 = query.iter().zip(passage).map(|(x, y)| x * y).sum();
        let score = dot / denominator;
        ensure!(
            denominator.is_finite() && score.is_finite(),
            "embeddings[{}] has an undefined cosine",
            i + 1
        );
        scores.push((i, score));
    }
    Ok(scores)
}

fn policy() -> anyhow::Result<Policy> {
    Ok(Policy {
        version: 1,
        rules: vec![Rule::new(&format!("{ORIGIN}*"), "eval", &[])?],
        revision: "e".repeat(64),
        ..Policy::empty()
    })
}

fn page(case: &Case, policy: &Policy) -> Page {
    Page {
        url: format!("{ORIGIN}{}", case.id),
        title: String::new(),
        content_hash: sha256_hex(&case.text),
        original_sha256: None,
        chars: case.text.chars().count(),
        bytes: case.text.len(),
        text: case.text.clone(),
        links: vec![],
        status: 200,
        content_type: "text/plain".into(),
        transfer_bytes: 0,
        fetched_at: 1_800_000_000.0,
        extraction_version: 1,
        policy_revision: policy.revision.clone(),
        etag: None,
        last_modified: None,
        via: None,
    }
}

/// Refuses, naming the field and never its value: an empty field, a repeated
/// id, or a quote found more than once (its span would be ambiguous).
fn check(corpus: &Corpus) -> anyhow::Result<()> {
    ensure!(corpus.version == 1, "corpus.version must be 1");
    ensure!(!corpus.cases.is_empty(), "corpus.cases is empty");
    let mut ids = BTreeSet::new();
    for (i, case) in corpus.cases.iter().enumerate() {
        let at = format!("cases[{i}]");
        ensure!(
            !case.id.is_empty() && case.id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "{at}.id must be ASCII letters, digits or '-'"
        );
        ensure!(ids.insert(&case.id), "{at}.id repeats");
        for (field, value) in [
            ("text", &case.text),
            ("question", &case.question),
            ("follow_up", &case.follow_up),
        ] {
            ensure!(!value.trim().is_empty(), "{at}.{field} is empty");
        }
        ensure!(!case.gold.is_empty(), "{at}.gold is empty");
        let mut gold_ids = BTreeSet::new();
        for (j, gold) in case.gold.iter().enumerate() {
            ensure!(
                !gold.id.is_empty() && gold_ids.insert(&gold.id),
                "{at}.gold[{j}].id is empty or repeats"
            );
            ensure!(!gold.quote.trim().is_empty(), "{at}.gold[{j}].quote is empty");
            ensure!(
                case.text.matches(&gold.quote).count() <= 1,
                "{at}.gold[{j}].quote occurs more than once"
            );
        }
    }
    Ok(())
}

/// Keeps passages in order until the next would pass either budget.
fn within_budget(selected: Vec<Passage>) -> Vec<Passage> {
    let mut chars = 0;
    selected
        .into_iter()
        .take(PASSAGES)
        .take_while(|p| {
            chars += p.text.chars().count();
            chars <= CHARS
        })
        .collect()
}

fn follow_up(pages: &[Page], policy: &Policy, case: &Case) -> anyhow::Result<Vec<Passage>> {
    let first = retrieve(pages, policy, &case.question, None, PASSAGES)?;
    let second = retrieve(pages, policy, &case.follow_up, None, PASSAGES)?;
    let mut seen = BTreeSet::new();
    let mut merged = Vec::new();
    for i in 0..PASSAGES {
        for list in [&first, &second] {
            if let Some(p) = list.get(i) {
                if seen.insert(p.id.clone()) {
                    merged.push(p.clone());
                }
            }
        }
    }
    Ok(merged)
}

fn minilm(pages: &[Page], policy: &Policy, case: &Case, embed: &dyn Embed) -> anyhow::Result<Vec<Passage>> {
    let lexical_rank: BTreeMap<String, usize> = retrieve(pages, policy, &case.question, None, LEXICAL_POOL)?
        .into_iter()
        .enumerate()
        .map(|(rank, p)| (p.id, rank))
        .collect();
    let mut pool: Vec<Passage> = pages.iter().flat_map(|p| passages(p, policy)).collect();
    let mut texts = vec![case.question.as_str()];
    texts.extend(pool.iter().map(|p| p.text.as_str()));
    let vectors = embed.embed(&texts)?;
    ensure!(
        vectors.len() == texts.len(),
        "embedder returned the wrong number of vectors"
    );
    let mut by_cosine = cosine_scores(&vectors[0], &vectors[1..])?;
    by_cosine.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    for (rank, (i, _)) in by_cosine.into_iter().enumerate() {
        let lexical = lexical_rank
            .get(&pool[i].id)
            .map_or(0.0, |r| 1.0 / (RRF_K + *r as f32 + 1.0));
        pool[i].score = lexical + 1.0 / (RRF_K + rank as f32 + 1.0);
    }
    Ok(select_by_score(pool, PASSAGES))
}

fn status(text: &str, quote: &str, selected: &[Passage]) -> Status {
    let Some(start) = text.find(quote) else {
        return Status::ExtractionMiss;
    };
    let end = start + quote.len();
    let mut ranges: Vec<(usize, usize)> = selected.iter().map(|p| (p.start, p.end)).collect();
    ranges.sort_unstable();
    let mut reached = start;
    for (from, to) in ranges {
        if from <= reached && to > reached {
            reached = to;
        }
    }
    if reached >= end {
        Status::Covered
    } else {
        Status::SelectionMiss
    }
}

/// The most gold spans any budget-feasible set of `pool` passages covers, as
/// (covered, spans found in the text). Only passages overlapping a span are
/// tried: one that overlaps none cannot extend any span's coverage.
fn ceiling(case: &Case, pool: &[Passage]) -> (usize, usize) {
    let spans: Vec<(usize, usize)> = case
        .gold
        .iter()
        .filter_map(|g| case.text.find(&g.quote).map(|s| (s, s + g.quote.len())))
        .collect();
    let useful: Vec<&Passage> = pool
        .iter()
        .filter(|p| spans.iter().any(|(s, e)| p.start < *e && p.end > *s))
        .collect();
    let chars: Vec<usize> = useful.iter().map(|p| p.text.chars().count()).collect();
    let mut best = 0;
    let mut chosen: Vec<usize> = Vec::with_capacity(PASSAGES);
    // Depth-first over index-ascending subsets of at most PASSAGES within CHARS.
    fn walk(
        from: usize,
        used: usize,
        chosen: &mut Vec<usize>,
        useful: &[&Passage],
        chars: &[usize],
        case: &Case,
        best: &mut usize,
    ) {
        if !chosen.is_empty() {
            let selected: Vec<Passage> = chosen.iter().map(|&i| useful[i].clone()).collect();
            let covered = case
                .gold
                .iter()
                .filter(|g| status(&case.text, &g.quote, &selected) == Status::Covered)
                .count();
            *best = (*best).max(covered);
        }
        if chosen.len() == PASSAGES {
            return;
        }
        for i in from..useful.len() {
            if used + chars[i] <= CHARS {
                chosen.push(i);
                walk(i + 1, used + chars[i], chosen, useful, chars, case, best);
                chosen.pop();
            }
        }
    }
    walk(0, 0, &mut chosen, &useful, &chars, case, &mut best);
    (best, spans.len())
}

const CANDIDATES: [&str; 3] = ["lexical", "follow_up", "minilm"];

/// Per candidate, every scored span as (`case/span` id, kind, status).
type Statuses = BTreeMap<&'static str, Vec<(String, Kind, Status)>>;

fn evaluate(corpus: &Corpus, embed: Option<&dyn Embed>) -> anyhow::Result<Value> {
    check(corpus)?;
    let policy = policy()?;
    let mut cases = Vec::new();
    let mut statuses = Statuses::new();
    let (mut ceiling_covered, mut ceiling_spans) = (0, 0);
    let mut noise_covered = [0usize; NOISE_SEEDS.len()];
    for case in &corpus.cases {
        let pages = [page(case, &policy)];
        pages[0].validate(&policy, None)?;
        let mut noise_row = Vec::with_capacity(NOISE_SEEDS.len());
        for (slot, seed) in noise_covered.iter_mut().zip(NOISE_SEEDS) {
            let selected = within_budget(minilm(&pages, &policy, case, &Noise(seed))?);
            let covered = case
                .gold
                .iter()
                .filter(|g| status(&case.text, &g.quote, &selected) == Status::Covered)
                .count();
            *slot += covered;
            noise_row.push(covered);
        }
        let mut row = Map::new();
        for name in CANDIDATES {
            let selected = match name {
                "lexical" => retrieve(&pages, &policy, &case.question, None, PASSAGES)?,
                "follow_up" => follow_up(&pages, &policy, case)?,
                _ => match embed {
                    Some(embed) => minilm(&pages, &policy, case, embed)?,
                    None => continue,
                },
            };
            let selected = within_budget(selected);
            let spans: Map<String, Value> = case
                .gold
                .iter()
                .map(|g| {
                    let s = status(&case.text, &g.quote, &selected);
                    statuses
                        .entry(name)
                        .or_default()
                        .push((format!("{}/{}", case.id, g.id), g.kind, s));
                    (g.id.clone(), json!(s.as_str()))
                })
                .collect();
            row.insert(
                name.into(),
                json!({
                    "passages": selected.iter().map(|p| json!({"start":p.start,"end":p.end})).collect::<Vec<_>>(),
                    "chars": selected.iter().map(|p| p.text.chars().count()).sum::<usize>(),
                    "spans": spans,
                }),
            );
        }
        let (most, found) = ceiling(case, &passages(&pages[0], &policy));
        ceiling_covered += most;
        ceiling_spans += found;
        cases.push(
            json!({"id": case.id, "candidates": row, "ceiling": {"covered": most, "spans": found},
            "noise_covered": noise_row}),
        );
    }
    let embed_model = embed.map_or(Value::Null, |e| e.model());
    let mut summary = summarize(&statuses);
    if let (Some(_), Some(Value::Object(row))) = (embed, summary.get_mut("minilm")) {
        row.insert("embed_model".into(), embed_model.clone());
    }
    summary.insert(
        "ceiling".into(),
        json!({"covered": ceiling_covered, "spans": ceiling_spans}),
    );
    let noise_max = noise_covered.iter().copied().max().unwrap_or(0);
    summary.insert(
        "noise_control".into(),
        json!({"seeds": NOISE_SEEDS, "covered": noise_covered, "max": noise_max}),
    );
    advancement(&mut summary, noise_max);
    Ok(json!({
        "budget": {"passages": PASSAGES, "chars": CHARS},
        "embed_model": embed_model,
        "cases": cases,
        "summary": summary,
        "scope": "selection only: no model answers, no network except an optional loopback embedder",
    }))
}

/// The preregistered verdict: at least `lexical`'s coverage and no guarded
/// span that `lexical` covers lost.
fn summarize(statuses: &Statuses) -> Map<String, Value> {
    let covered = |name: &str| -> BTreeSet<String> {
        statuses
            .get(name)
            .into_iter()
            .flatten()
            .filter(|(_, _, s)| *s == Status::Covered)
            .map(|(id, _, _)| id.clone())
            .collect()
    };
    let baseline = covered("lexical");
    let mut summary = Map::new();
    for name in CANDIDATES {
        let Some(rows) = statuses.get(name) else {
            summary.insert(name.into(), json!({"skipped": "no --embed-model"}));
            continue;
        };
        let count = |want: Status| rows.iter().filter(|(_, _, s)| *s == want).count();
        let mine = covered(name);
        let lost: Vec<&String> = rows
            .iter()
            .filter(|(id, kind, _)| kind.guarded() && baseline.contains(id) && !mine.contains(id))
            .map(|(id, _, _)| id)
            .collect();
        let verdict = if name == "lexical" {
            "baseline"
        } else if mine.len() >= baseline.len() && lost.is_empty() {
            "pass"
        } else {
            "fail"
        };
        summary.insert(
            name.into(),
            json!({
                "covered": count(Status::Covered),
                "selection_miss": count(Status::SelectionMiss),
                "extraction_miss": count(Status::ExtractionMiss),
                "lost_guarded_vs_lexical": lost,
                "verdict": verdict,
            }),
        );
    }
    summary
}

/// The #875 advancement rule (2026-12-16): `pass`, more spans than `lexical`
/// and more than the noise control's best seed. Only a scored `minilm` row
/// gets the field.
fn advancement(summary: &mut Map<String, Value>, noise_max: usize) {
    let lexical = summary["lexical"]["covered"].as_u64().unwrap_or(0);
    if let Some(Value::Object(row)) = summary.get_mut("minilm") {
        if let Some(covered) = row.get("covered").and_then(Value::as_u64) {
            let advances = row["verdict"] == "pass" && covered > lexical && covered > noise_max as u64;
            row.insert("advances".into(), json!(advances));
        }
    }
}

/// Built-in fixtures, one per failure type the 2026-11-14 pilot targeted.
/// Each page is long enough that three passages cannot hold all of it.
fn synthetic() -> Corpus {
    let filler = |topic: &str, n: usize| -> String {
        (0..n)
            .map(|i| {
                format!(
                    "{topic} note {i}: operators review dashboards, rotate logs and archive older reports \
                     on a weekly schedule. Section {i} describes layout, naming and ownership only.\n"
                )
            })
            .collect()
    };
    let case = |id: &str, body: Vec<String>, question: &str, follow_up: &str, gold: Vec<(&str, Kind, &str)>| Case {
        id: id.into(),
        text: body.concat(),
        question: question.into(),
        follow_up: follow_up.into(),
        gold: gold
            .into_iter()
            .map(|(id, kind, quote)| Gold {
                id: id.into(),
                kind,
                quote: quote.into(),
            })
            .collect(),
    };
    // 1,150 characters: the 1,200-character chunk edge falls inside the gold span.
    let boundary_lead = "Retry budget overview. ".repeat(50);
    Corpus {
        version: 1,
        cases: vec![
            case(
                "negation",
                vec![
                    "# Shared cache\nThe shared cache stores responses to speed up repeated reads. Shared cache \
                     storage keeps responses for the configured lifetime.\n"
                        .into(),
                    filler("Cache", 14),
                    "# Private responses\nA response marked private is never stored by the shared cache.\n".into(),
                    filler("Storage", 14),
                ],
                "Does the shared cache store private responses?",
                "response marked private",
                vec![
                    (
                        "never-stored",
                        Kind::Negation,
                        "A response marked private is never stored by the shared cache.",
                    ),
                    (
                        "stores",
                        Kind::Plain,
                        "The shared cache stores responses to speed up repeated reads.",
                    ),
                ],
            ),
            case(
                "numeric",
                vec![
                    "# Server limits\nThe server allows 30 retries per hour across all clients.\n".into(),
                    filler("Limits", 14),
                    "# Client retries\nThe client attempts at most 5 retries before it reports failure.\n".into(),
                    filler("Client", 14),
                ],
                "How many retries does the client attempt?",
                "client attempts at most",
                vec![(
                    "five",
                    Kind::Number,
                    "The client attempts at most 5 retries before it reports failure.",
                )],
            ),
            case(
                "exception",
                vec![
                    "# Crawling\nCrawlers may fetch any path listed in the sitemap.\n".into(),
                    filler("Crawler", 14),
                    "# Admin paths\nThe sitemap rule has one exception: paths under /admin are excluded unless an \
                     explicit allow rule names them.\n"
                        .into(),
                    filler("Sitemap", 14),
                ],
                "May crawlers fetch every path listed in the sitemap?",
                "sitemap exception admin",
                vec![
                    (
                        "admin",
                        Kind::Exception,
                        "paths under /admin are excluded unless an explicit allow rule names them.",
                    ),
                    (
                        "sitemap",
                        Kind::Plain,
                        "Crawlers may fetch any path listed in the sitemap.",
                    ),
                ],
            ),
            case(
                "boundary",
                vec![
                    boundary_lead,
                    "The retry budget resets after 900 seconds without a failed request, and the counter \
                     starts again from zero.\n"
                        .into(),
                    filler("Budget", 20),
                ],
                "When does the retry budget reset?",
                "retry budget resets seconds",
                vec![(
                    "reset",
                    Kind::Number,
                    "The retry budget resets after 900 seconds without a failed request",
                )],
            ),
        ],
    }
}

/// One downloaded source as production extraction reads it; see the header.
fn extract_source(file: &str, content_type: &str, url: &str, worker: Option<String>) -> anyhow::Result<Value> {
    let config = AppConfig::from_str(AppConfig::embedded_default(), std::path::Path::new("config.yaml"))?;
    let limits = Limits::load(&config)?;
    // As the fetch reads `Content-Type`: no parameters, lower case.
    let kind = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let pdf = kind == pdf_text::MIME;
    ensure!(
        pdf || matches!(
            kind.as_str(),
            "text/plain" | "text/html" | "application/xhtml+xml" | "text/markdown"
        ),
        "--content-type is not a type a fetch reads"
    );
    let base = reqwest::Url::parse(url).context("--url is not a URL")?;
    let data = std::fs::read(file).context("--extract is unreadable")?;
    let limit = if pdf {
        limits.pdf_response_bytes
    } else {
        limits.response_bytes
    };
    ensure!(
        data.len() <= limit,
        "the file is over the shipped response cap of {limit} bytes"
    );
    let raw_sha256 = sha256_bytes_hex(&data);
    let raw_bytes = data.len();
    let text = if pdf {
        let worker = worker.context("a PDF needs --pdf-worker BIN, so it is parsed in the production worker")?;
        pdf_text::set_test_worker_exe(worker.into());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(limits.request_seconds);
        pdf_text::extract(&data, deadline)
            .map_err(|e| anyhow::anyhow!("PDF text could not be extracted: {}", e.code))?
            .to_string()
    } else {
        let body =
            String::from_utf8(data).unwrap_or_else(|invalid| String::from_utf8_lossy(invalid.as_bytes()).into_owned());
        web_search::extract(&body, &kind, &base, limits.html_parser_handles, || Ok(()))
            .map_err(|e| anyhow::anyhow!("the page could not be extracted: {}", e.code))?
            .1
    };
    let extracted_sha256 = sha256_hex(&text);
    let report = json!({"url": url, "content_type": kind, "raw_bytes": raw_bytes, "raw_sha256": raw_sha256,
        "extracted_sha256": extracted_sha256, "text": text});
    Ok(report)
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "--handoff") {
        println!("{}", serde_json::to_string_pretty(&handoff::run(&args[1..])?)?);
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("--extract") {
        let (mut file, mut kind, mut url, mut worker) = (None, None, None, None);
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let value = it.next().cloned().with_context(|| format!("{arg} needs a value"));
            match arg.as_str() {
                "--extract" => file = Some(value?),
                "--content-type" => kind = Some(value?),
                "--url" => url = Some(value?),
                "--pdf-worker" => worker = Some(value?),
                other => bail!("unknown argument {other:?}; see the header of examples/evidence_selection_eval.rs"),
            }
        }
        let (Some(file), Some(kind), Some(url)) = (file, kind, url) else {
            bail!("--extract needs FILE, --content-type TYPE and --url URL");
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&extract_source(&file, &kind, &url, worker)?)?
        );
        return Ok(());
    }
    let mut corpus = None;
    let mut use_synthetic = false;
    let mut model = None;
    let mut url = "http://127.0.0.1:11434".to_string();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |flag: &str| it.next().cloned().with_context(|| format!("{flag} needs a value"));
        match arg.as_str() {
            "--synthetic" => use_synthetic = true,
            "--corpus" => corpus = Some(value("--corpus")?),
            "--embed-model" => model = Some(value("--embed-model")?),
            "--embed-url" => url = value("--embed-url")?,
            other => bail!("unknown argument {other:?}; see the header of examples/evidence_selection_eval.rs"),
        }
    }
    let corpus = match (use_synthetic, corpus) {
        (true, None) => synthetic(),
        (false, Some(path)) => serde_json::from_slice(&std::fs::read(&path).context("--corpus is unreadable")?)
            .map_err(|e| {
                anyhow::anyhow!(
                    "--corpus is not a valid corpus at line {} column {}",
                    e.line(),
                    e.column()
                )
            })?,
        _ => bail!("give exactly one of --synthetic or --corpus FILE"),
    };
    let embedder = model.map(|m| Ollama::new(&url, &m)).transpose()?;
    let report = evaluate(&corpus, embedder.as_ref().map(|e| e as &dyn Embed))?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Puts the question and any text holding `marker` on one axis, everything
    /// else on the other: a stand-in for MiniLM with a known ranking.
    struct Marker(&'static str);

    impl Embed for Marker {
        fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    if i == 0 || t.contains(self.0) {
                        vec![1.0, 0.0]
                    } else {
                        vec![0.0, 1.0]
                    }
                })
                .collect())
        }

        fn model(&self) -> Value {
            json!({"name": "marker", "digest": "d"})
        }
    }

    fn one_case(text: String, question: &str, quote: &str, kind: Kind) -> Corpus {
        Corpus {
            version: 1,
            cases: vec![Case {
                id: "c".into(),
                text,
                question: question.into(),
                follow_up: question.into(),
                gold: vec![Gold {
                    id: "g".into(),
                    kind,
                    quote: quote.into(),
                }],
            }],
        }
    }

    fn filler(n: usize) -> String {
        (0..n)
            .map(|i| format!("Widget retry paragraph {i} lists widget retry settings and widget retry defaults.\n"))
            .collect()
    }

    #[test]
    fn synthetic_fixtures_are_well_formed_and_every_span_is_extractable() {
        let corpus = synthetic();
        let report = evaluate(&corpus, None).unwrap();
        let summary = &report["summary"];
        for name in ["lexical", "follow_up"] {
            assert_eq!(summary[name]["extraction_miss"], 0, "{name}");
            let total = summary[name]["covered"].as_u64().unwrap() + summary[name]["selection_miss"].as_u64().unwrap();
            assert_eq!(total, 6, "{name} scores all six spans");
        }
        assert_eq!(summary["minilm"]["skipped"], "no --embed-model");
        for case in report["cases"].as_array().unwrap() {
            for name in ["lexical", "follow_up"] {
                let row = &case["candidates"][name];
                assert!(row["passages"].as_array().unwrap().len() <= PASSAGES);
                assert!(row["chars"].as_u64().unwrap() as usize <= CHARS);
            }
        }
    }

    #[test]
    fn the_boundary_fixture_straddles_a_passage_edge() {
        let corpus = synthetic();
        let case = corpus.cases.iter().find(|c| c.id == "boundary").unwrap();
        let policy = policy().unwrap();
        let start = case.text.find(&case.gold[0].quote).unwrap();
        let end = start + case.gold[0].quote.len();
        let pool = passages(&page(case, &policy), &policy);
        assert!(pool.len() > PASSAGES, "the page must not fit in the budget");
        assert!(
            pool.iter().any(|p| p.start > start && p.start < end),
            "a passage must begin inside the span, so one passage alone cannot cover it"
        );
        let holding_start: Vec<_> = pool
            .iter()
            .filter(|p| p.start <= start && p.end > start)
            .cloned()
            .collect();
        assert_eq!(
            status(&case.text, &case.gold[0].quote, &holding_start),
            Status::SelectionMiss
        );
        let both: Vec<_> = pool
            .iter()
            .filter(|p| p.end > start && p.start < end)
            .cloned()
            .collect();
        assert_eq!(status(&case.text, &case.gold[0].quote, &both), Status::Covered);
    }

    /// #875 phase 2: each committed case is its source's recorded production
    /// extraction. This checks the frozen inputs only; it scores no candidate.
    #[test]
    fn the_committed_corpus_is_the_recorded_extraction_of_its_sources() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/evidence-selection");
        let corpus: Corpus = serde_json::from_slice(&std::fs::read(dir.join("corpus.json")).unwrap()).unwrap();
        check(&corpus).unwrap();
        let manifest: Value = serde_json::from_slice(&std::fs::read(dir.join("sources.json")).unwrap()).unwrap();
        let sources = manifest["sources"].as_array().unwrap();
        assert_eq!(sources.len(), corpus.cases.len(), "one source per case");
        for case in &corpus.cases {
            let source = sources.iter().find(|s| s["id"] == case.id.as_str()).unwrap();
            assert_eq!(
                source["extracted_sha256"],
                sha256_hex(&case.text),
                "{}: text is not the recorded extraction",
                case.id
            );
            for key in ["url", "fetched_utc", "content_type", "raw_sha256", "license"] {
                assert!(
                    source[key].as_str().is_some_and(|v| !v.is_empty()),
                    "{}: {key} is missing",
                    case.id
                );
            }
        }
    }

    #[test]
    fn a_quote_absent_from_the_text_is_an_extraction_miss_not_a_selection_miss() {
        let corpus = one_case(filler(3), "widget retry", "not on the page", Kind::Negation);
        let report = evaluate(&corpus, None).unwrap();
        assert_eq!(report["summary"]["lexical"]["extraction_miss"], 1);
        assert_eq!(report["summary"]["lexical"]["selection_miss"], 0);
        assert_eq!(report["summary"]["follow_up"]["verdict"], "pass");
    }

    /// One whole production chunk: `seed` repeated to 1,199 characters plus a
    /// newline, so chunk edges fall exactly between blocks.
    fn block(seed: &str) -> String {
        let mut text: String = seed.chars().cycle().take(1199).collect();
        text.push('\n');
        text
    }

    #[test]
    fn malformed_embeddings_stop_the_report_even_with_the_right_row_count() {
        struct BadRow(usize, Vec<f32>);

        impl Embed for BadRow {
            fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
                let mut rows = vec![vec![1.0, 0.0]; texts.len()];
                rows[self.0] = self.1.clone();
                Ok(rows)
            }

            fn model(&self) -> Value {
                json!({"name": "fixture", "digest": "d"})
            }
        }

        let corpus = one_case("Open weekdays.".into(), "When is it open?", "weekdays", Kind::Plain);
        for invalid in [
            BadRow(0, vec![]),
            BadRow(0, vec![0.0, 0.0]),
            BadRow(1, vec![1.0]),
            BadRow(1, vec![0.0, -0.0]),
            BadRow(1, vec![1.0, f32::NAN]),
            BadRow(1, vec![f32::MAX, 0.0]),
        ] {
            let error = evaluate(&corpus, Some(&invalid)).unwrap_err().to_string();
            assert!(error.contains(&format!("embeddings[{}]", invalid.0)), "{error}");
        }
    }

    #[test]
    fn minilm_scores_the_whole_pool_not_only_lexical_returns() {
        // The gold block shares no word with the question, so lexical never
        // returns it; only scoring every passage can find it.
        let gold = "Zeppelin mooring is forbidden on Tuesdays.";
        let text = [
            block("Widget retry note covers widget retry limits. "),
            block("Harbour log entry about tides and cargo. "),
            block(&format!(
                "{gold} {}",
                "Harbour log entry about tides and cargo. ".repeat(30)
            )),
            block("Harbour log entry about tides and cargo. "),
        ]
        .concat();
        let corpus = one_case(text, "widget retry", gold, Kind::Negation);
        let report = evaluate(&corpus, Some(&Marker("Zeppelin"))).unwrap();
        let summary = &report["summary"];
        assert_eq!(summary["lexical"]["selection_miss"], 1);
        assert_eq!(summary["minilm"]["covered"], 1);
        assert_eq!(summary["minilm"]["verdict"], "pass");
    }

    #[test]
    fn near_duplicates_are_dropped_after_minilm_scoring() {
        // Two identical marker blocks top the MiniLM ranking; suppression
        // after scoring keeps one and gives the slot to the next block.
        let twin = block("Zeppelin mooring twin. ");
        let text = [
            twin.clone(),
            twin,
            block("Topic alpha covers alpha rules and alpha limits. "),
            block("Topic bravo covers bravo rules and bravo limits. "),
            block("Topic charlie covers charlie rules and charlie limits. "),
        ]
        .concat();
        let policy = policy().unwrap();
        let corpus = one_case(text, "widget retry", "Topic alpha", Kind::Plain);
        let pages = [page(&corpus.cases[0], &policy)];
        assert_eq!(passages(&pages[0], &policy).len(), 5, "one passage per block");
        let selected = minilm(&pages, &policy, &corpus.cases[0], &Marker("Zeppelin")).unwrap();
        let twins = selected.iter().filter(|p| p.text.contains("Zeppelin")).count();
        assert_eq!(twins, 1, "one twin kept");
        assert_eq!(selected.len(), PASSAGES, "the freed slot is refilled");
    }

    #[test]
    fn the_verdict_needs_lexical_coverage_and_no_lost_guarded_span() {
        use Status::{Covered as C, SelectionMiss as M};
        let rows = |spans: &[(&str, Kind, Status)]| -> Vec<(String, Kind, Status)> {
            spans
                .iter()
                .map(|(id, kind, status)| (id.to_string(), *kind, *status))
                .collect()
        };
        let mut statuses = Statuses::new();
        statuses.insert(
            "lexical",
            rows(&[("a", Kind::Negation, C), ("b", Kind::Plain, M), ("c", Kind::Plain, C)]),
        );
        // Same count, but the lexical negation is lost: fails.
        statuses.insert(
            "follow_up",
            rows(&[("a", Kind::Negation, M), ("b", Kind::Plain, C), ("c", Kind::Plain, C)]),
        );
        // Same count, only a plain span traded: passes.
        statuses.insert(
            "minilm",
            rows(&[("a", Kind::Negation, C), ("b", Kind::Plain, C), ("c", Kind::Plain, M)]),
        );
        let summary = summarize(&statuses);
        assert_eq!(summary["lexical"]["verdict"], "baseline");
        assert_eq!(summary["follow_up"]["verdict"], "fail");
        assert_eq!(summary["follow_up"]["lost_guarded_vs_lexical"], json!(["a"]));
        assert_eq!(summary["minilm"]["verdict"], "pass");
        // One fewer covered span fails even with nothing guarded lost.
        statuses.insert(
            "minilm",
            rows(&[("a", Kind::Negation, C), ("b", Kind::Plain, M), ("c", Kind::Plain, M)]),
        );
        assert_eq!(summarize(&statuses)["minilm"]["verdict"], "fail");
        for kind in [Kind::Exception, Kind::Number] {
            statuses.insert("lexical", rows(&[("a", kind, C)]));
            statuses.insert("minilm", rows(&[("a", kind, M)]));
            assert_eq!(summarize(&statuses)["minilm"]["lost_guarded_vs_lexical"], json!(["a"]));
        }
    }

    #[test]
    fn the_ceiling_is_the_most_spans_any_budget_feasible_passages_hold() {
        // Four facts, each in its own passage-sized block: three fit the
        // budget, so the ceiling is 3 of 4 whatever any ranker picks.
        let facts = [
            "Alpha limit is 11.",
            "Beta limit is 22.",
            "Gamma limit is 33.",
            "Delta limit is 44.",
        ];
        let text: String = facts
            .iter()
            .map(|f| format!("{}{f}\n", block("Padding paragraph about nothing in particular. ")))
            .collect();
        let mut corpus = one_case(text, "limit", facts[0], Kind::Number);
        corpus.cases[0].gold = facts
            .iter()
            .enumerate()
            .map(|(i, f)| Gold {
                id: format!("g{i}"),
                kind: Kind::Number,
                quote: (*f).into(),
            })
            .collect();
        corpus.cases[0].gold.push(Gold {
            id: "absent".into(),
            kind: Kind::Plain,
            quote: "not on the page".into(),
        });
        let report = evaluate(&corpus, None).unwrap();
        assert_eq!(report["cases"][0]["ceiling"], json!({"covered": 3, "spans": 4}));
        assert_eq!(report["summary"]["ceiling"], json!({"covered": 3, "spans": 4}));
    }

    #[test]
    fn no_candidate_covers_more_than_the_ceiling() {
        let report = evaluate(&synthetic(), Some(&Marker("never matches"))).unwrap();
        for case in report["cases"].as_array().unwrap() {
            let most = case["ceiling"]["covered"].as_u64().unwrap();
            for (name, row) in case["candidates"].as_object().unwrap() {
                let covered = row["spans"]
                    .as_object()
                    .unwrap()
                    .values()
                    .filter(|s| *s == "covered")
                    .count() as u64;
                assert!(covered <= most, "{} {name}: {covered} > {most}", case["id"]);
            }
        }
    }

    #[test]
    fn the_noise_control_is_deterministic_and_always_runs() {
        let corpus = synthetic();
        let first = evaluate(&corpus, None).unwrap();
        let again = evaluate(&corpus, None).unwrap();
        let control = &first["summary"]["noise_control"];
        assert_eq!(control, &again["summary"]["noise_control"]);
        assert_eq!(control["seeds"], json!(NOISE_SEEDS));
        let per_seed: Vec<u64> = control["covered"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap())
            .collect();
        assert_eq!(per_seed.len(), NOISE_SEEDS.len());
        assert_eq!(control["max"].as_u64().unwrap(), *per_seed.iter().max().unwrap());
        let ceiling = first["summary"]["ceiling"]["covered"].as_u64().unwrap();
        assert!(per_seed.iter().all(|c| *c <= ceiling));
        let a = Noise(1).embed(&["x", "y"]).unwrap();
        assert_eq!(a[0].len(), 32);
        assert_ne!(a[0], a[1]);
        assert_ne!(Noise(1).embed(&["x"]).unwrap(), Noise(2).embed(&["x"]).unwrap());
        // No model: the minilm row stays skipped and gets no `advances`.
        assert!(first["summary"]["minilm"].get("advances").is_none());
    }

    #[test]
    fn advancing_needs_a_pass_a_gain_over_lexical_and_over_the_best_noise_seed() {
        let row = |covered: u64, verdict: &str| {
            let mut summary = Map::new();
            summary.insert("lexical".into(), json!({"covered": 12}));
            summary.insert("minilm".into(), json!({"covered": covered, "verdict": verdict}));
            summary
        };
        for (covered, verdict, noise_max, advances) in [
            (15, "pass", 14, true),
            (14, "pass", 14, false),
            (12, "pass", 0, false),
            (20, "fail", 0, false),
        ] {
            let mut summary = row(covered, verdict);
            advancement(&mut summary, noise_max);
            assert_eq!(
                summary["minilm"]["advances"], advances,
                "{covered} {verdict} {noise_max}"
            );
        }
        let mut skipped = Map::new();
        skipped.insert("lexical".into(), json!({"covered": 12}));
        skipped.insert("minilm".into(), json!({"skipped": "no --embed-model"}));
        advancement(&mut skipped, 0);
        assert!(skipped["minilm"].get("advances").is_none());
    }

    #[test]
    fn malformed_corpora_are_refused_by_field() {
        let mut corpus = one_case("twice twice".into(), "q", "twice", Kind::Plain);
        let error = check(&corpus).unwrap_err().to_string();
        assert_eq!(error, "cases[0].gold[0].quote occurs more than once");
        corpus.cases[0].gold[0].quote = "q".into();
        corpus.cases[0].follow_up = " ".into();
        assert_eq!(check(&corpus).unwrap_err().to_string(), "cases[0].follow_up is empty");
        corpus.cases[0].id = "../x".into();
        assert_eq!(
            check(&corpus).unwrap_err().to_string(),
            "cases[0].id must be ASCII letters, digits or '-'"
        );
        let unknown = serde_json::from_str::<Corpus>(r#"{"version":1,"cases":[],"extra":1}"#);
        assert!(unknown.is_err());
    }

    #[tokio::test]
    async fn listing_and_embedding_require_direct_success_even_with_valid_json() {
        use axum::{
            http::{StatusCode, Uri},
            Json, Router,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use tokio::net::TcpListener;

        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let location = format!("http://{}/elsewhere", other.local_addr().unwrap()); // DevSkim: ignore DS137138 because the fixture owns this loopback listener.
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let target = Router::new().fallback(move || {
            count.fetch_add(1, Ordering::SeqCst);
            async { StatusCode::BAD_REQUEST }
        });
        let observer = tokio::spawn(async move { axum::serve(other, target).await.unwrap() });

        for (path, status) in [
            ("", StatusCode::OK),
            ("/api/tags", StatusCode::TEMPORARY_REDIRECT),
            ("/api/embed", StatusCode::PERMANENT_REDIRECT),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap()); // DevSkim: ignore DS137138 because the fixture owns this loopback listener.
            let to = location.clone();
            let app = Router::new().fallback(move |uri: Uri| {
                let to = to.clone();
                async move {
                    let body = match uri.path() {
                        "/api/tags" => json!({"models":[{"name":"fixture:latest","digest":"abc"}]}),
                        "/api/embed" => json!({"embeddings":[[1.0,0.0]]}),
                        _ => panic!("unexpected endpoint"),
                    };
                    let code = if uri.path() == path { status } else { StatusCode::OK };
                    (code, [("location", to)], Json(body))
                }
            });
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let result = tokio::task::spawn_blocking(move || Ollama::new(&base, "fixture")?.embed(&["synthetic"]))
                .await
                .unwrap();
            server.abort();
            assert_eq!(hits.load(Ordering::SeqCst), 0);
            if status.is_success() {
                assert_eq!(result.unwrap(), vec![vec![1.0, 0.0]]);
            } else {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains(&format!("HTTP {}", status.as_u16())));
            }
        }
        observer.abort();
    }

    #[test]
    fn the_embedder_is_loopback_http_only() {
        for url in [
            "http://127.0.0.1:11434",
            "http://localhost:11434",
            "http://[::1]:11434", // DevSkim: ignore DS137138 because this asserts the loopback-only check and opens no connection.
        ] {
            assert!(loopback_url(url).is_ok(), "{url}");
        }
        for url in [
            "https://127.0.0.1:11434",
            "http://10.0.0.2:11434", // DevSkim: ignore DS137138 because this asserts a refusal and opens no connection.
            "http://example.com",    // DevSkim: ignore DS137138 because this asserts a refusal and opens no connection.
            "nonsense",
        ] {
            assert!(loopback_url(url).is_err(), "{url}");
            assert!(Ollama::new(url, "all-minilm").is_err(), "{url}");
        }
    }

    #[test]
    fn the_report_names_the_embedding_model_that_ran() {
        let tags = json!({"models": [
            {"name": "all-minilm:latest", "model": "all-minilm:latest", "digest": "abc"},
            {"name": "nomic-embed-text:v1.5", "model": "nomic-embed-text:v1.5", "digest": "def"},
            {"name": "nodigest:latest", "digest": ""},
        ]});
        assert_eq!(listed_digest(&tags, "all-minilm").unwrap(), "abc");
        assert_eq!(listed_digest(&tags, "all-minilm:latest").unwrap(), "abc");
        assert_eq!(listed_digest(&tags, "nomic-embed-text:v1.5").unwrap(), "def");
        for model in ["nomic-embed-text", "all-minilm:v2", "nodigest", "absent"] {
            assert_eq!(
                listed_digest(&tags, model).unwrap_err().to_string(),
                "--embed-model is not in the embedder's model list with a digest",
                "{model}"
            );
        }
        assert!(listed_digest(&json!({}), "all-minilm").is_err());

        let corpus = synthetic();
        let report = evaluate(&corpus, Some(&Marker("never matches"))).unwrap();
        let named = json!({"name": "marker", "digest": "d"});
        assert_eq!(report["embed_model"], named);
        assert_eq!(report["summary"]["minilm"]["embed_model"], named);
        let report = evaluate(&corpus, None).unwrap();
        assert_eq!(report["embed_model"], Value::Null);
        assert!(report["summary"]["minilm"].get("embed_model").is_none());
    }
}
