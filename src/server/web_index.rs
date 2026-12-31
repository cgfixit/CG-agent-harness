//! Bounded discovery and a rebuildable Tantivy passage index over authorized cache.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tantivy::collector::TopDocs;
use tantivy::query::QueryParser;
use tantivy::schema::{IndexRecordOption, Schema, TantivyDocument, TextFieldIndexing, TextOptions, Value as _, STORED};
use tantivy::{doc, Index};
use tokio::time::Instant;

use super::web_policy::{canonical_url, error, valid_group, Policy};
use super::web_search::{reserve_request, Page, RedirectBudget, WebTool, MAX_CACHE_PAGES};
use crate::common::audit::Audit;
use crate::common::errors::Result;
use crate::server::retrieval_ranking::{PreparedQuery, RankedCandidate, CANDIDATE_LIMIT};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Passage {
    pub id: String,
    pub source_id: String,
    pub url: String,
    pub title: String,
    pub heading: String,
    pub text: String,
    pub start: usize,
    pub end: usize,
    pub fetched_at: f64,
    pub content_hash: String,
    #[serde(skip)]
    pub(super) original_sha256: Option<String>,
    /// The bytes of `text` that are whole lines of the page. A passage can
    /// start or end inside a line, and `text` alone cannot show it.
    #[serde(skip)]
    pub(super) whole_lines: std::ops::Range<usize>,
    pub groups: Vec<String>,
    pub score: f32,
}

/// [`Passage::whole_lines`] for `page[start..end]`. Blanks between the passage
/// and the line's own end cut nothing off.
pub(super) fn whole_lines(page: &str, start: usize, end: usize) -> std::ops::Range<usize> {
    let text = &page[start..end];
    let blank = [' ', '\t', '\r'];
    let before = page[..start].trim_end_matches(blank);
    let after = page[end..].trim_start_matches(blank);
    let from = if before.is_empty() || before.ends_with('\n') {
        0
    } else {
        text.find('\n').map_or(text.len(), |i| i + 1)
    };
    let closed = after.is_empty() || after.starts_with('\n') || text.ends_with('\n');
    let to = if closed {
        text.len()
    } else {
        text.rfind('\n').map_or(0, |i| i + 1)
    };
    from..to.max(from)
}

pub fn passages(page: &Page, policy: &Policy) -> Vec<Passage> {
    let Ok(url) = canonical_url(&page.url) else {
        return Vec::new();
    };
    let groups: Vec<_> = policy
        .rules
        .iter()
        .filter(|r| r.permits(&url))
        .map(|r| r.group.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let source_id = crate::common::sha256_hex(&page.url)[..16].to_string();
    crate::server::retrieval_ranking::chunk_text(&page.text)
        .into_iter()
        .map(|(start, end, heading, text)| Passage {
            id: crate::common::sha256_hex(&format!("{}:{}:{start}:{end}", page.url, page.content_hash))[..20].into(),
            source_id: source_id.clone(),
            url: page.url.clone(),
            title: page.title.clone(),
            heading,
            text,
            start,
            end,
            fetched_at: page.fetched_at,
            content_hash: page.content_hash.clone(),
            original_sha256: page.source_sha256().map(str::to_owned),
            whole_lines: whole_lines(&page.text, start, end),
            groups: groups.clone(),
            score: 0.0,
        })
        .collect()
}

pub fn retrieve(
    pages: &[Page],
    policy: &Policy,
    query: &str,
    group: Option<&str>,
    limit: usize,
) -> Result<Vec<Passage>> {
    retrieve_many(pages, policy, &[query], group, limit).map(|mut results| results.pop().unwrap_or_default())
}

/// Rank each query independently against one request-local, policy-filtered index.
/// Results retain query order; no index or authorization survives this lookup.
pub fn retrieve_many(
    pages: &[Page],
    policy: &Policy,
    queries: &[&str],
    group: Option<&str>,
    limit: usize,
) -> Result<Vec<Vec<Passage>>> {
    if queries.is_empty() {
        return Ok(Vec::new());
    }
    let failed = |_| error("WEB_INDEX_FAILED", "derived passage index failed; cache can be rebuilt");
    let mut schema = Schema::builder();
    let text_options = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("en_stem")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    );
    let title = schema.add_text_field("title", text_options.clone());
    let heading = schema.add_text_field("heading", text_options.clone());
    let body = schema.add_text_field("text", text_options);
    let row = schema.add_u64_field("row", STORED);
    // ponytail: rebuild from the bounded cache each lookup. A persistent reader
    // is justified only if measured rebuild latency dominates interactive use.
    let index = Index::create_in_ram(schema.build());
    let mut writer = index
        .writer_with_num_threads::<TantivyDocument>(1, 32_000_000)
        .map_err(failed)?;
    let evidence: Vec<_> = pages
        .iter()
        .filter(|p| p.validate(policy, group).is_ok())
        .flat_map(|p| passages(p, policy))
        .collect();
    for (i, p) in evidence.iter().enumerate() {
        writer
            .add_document(
                doc!(title => p.title.clone(), heading => p.heading.clone(), body => p.text.clone(), row => i as u64),
            )
            .map_err(failed)?;
    }
    writer.commit().map_err(failed)?;
    let per_source = per_source(&evidence, limit);
    let reader = index.reader().map_err(failed)?;
    let searcher = reader.searcher();
    let mut parser = QueryParser::for_index(&index, vec![title, heading, body]);
    parser.set_field_boost(title, 1.6);
    parser.set_field_boost(heading, 1.3);
    queries
        .iter()
        .map(|&query| {
            // User input is data, never Tantivy query syntax. Split terms support BM25;
            // the quoted full query adds a phrase boost without an operator escape.
            let Some(prepared) = PreparedQuery::new(query).map_err(|_| error("WEB_BAD_QUERY", "invalid identifier"))?
            else {
                return Ok(Vec::new());
            };
            let query_expr = parser
                .parse_query(&prepared.expression)
                .map_err(|_| error("WEB_BAD_QUERY", "query cannot be indexed"))?;
            let mut candidates = Vec::new();
            for (score, address) in searcher
                .search(&query_expr, &TopDocs::with_limit(CANDIDATE_LIMIT).order_by_score())
                .map_err(failed)?
            {
                let found: TantivyDocument = searcher.doc(address).map_err(failed)?;
                let i = found
                    .get_first(row)
                    .and_then(|v| v.as_u64())
                    .ok_or_else(|| error("WEB_INDEX_FAILED", "invalid passage index row"))?
                    as usize;
                let mut p = evidence
                    .get(i)
                    .ok_or_else(|| error("WEB_INDEX_FAILED", "invalid passage index row"))?
                    .clone();
                let matched = prepared.identifier_matches([p.text.as_str(), p.title.as_str(), p.heading.as_str()]);
                p.score = score + prepared.exact_bonus(&p.text);
                let score = p.score;
                let tie_key = p.id.clone();
                let diversity_key = p.url.clone();
                candidates.push((matched, RankedCandidate::new(p, score, tie_key, diversity_key)));
            }
            Ok(crate::server::retrieval_ranking::select_diverse(
                crate::server::retrieval_ranking::prefer_identifier_matches(candidates),
                limit,
                per_source,
                |p| &p.text,
            ))
        })
        .collect()
}

/// Two passages per page spread hits across pages. With one page there is
/// nothing to spread across: it may fill the limit (an exact `web_fetch`
/// asks for three and got two).
fn per_source(evidence: &[Passage], limit: usize) -> usize {
    if evidence.iter().map(|p| p.url.as_str()).collect::<BTreeSet<_>>().len() <= 1 {
        limit
    } else {
        2
    }
}

/// #875 evaluation only (`examples/evidence_selection_eval.rs`): `pool`
/// ranked by each passage's `score`, higher first, through the same
/// near-duplicate and per-page rules as [`retrieve`]. The caller scores the
/// whole pool first, so suppression runs after scoring. Release builds never
/// compile it.
#[cfg(feature = "test-support")]
pub fn select_by_score(pool: Vec<Passage>, limit: usize) -> Vec<Passage> {
    let per_source = per_source(&pool, limit);
    let candidates = pool
        .into_iter()
        .map(|p| {
            let (score, tie_key, diversity_key) = (p.score, p.id.clone(), p.url.clone());
            RankedCandidate::new(p, score, tie_key, diversity_key)
        })
        .collect();
    crate::server::retrieval_ranking::select_diverse(candidates, limit, per_source, |p| &p.text)
}

#[derive(Debug, Default, Serialize)]
pub struct Coverage {
    pub searched: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub redirects: Vec<Value>,
    pub skipped: Vec<Value>,
    pub refused: Vec<Value>,
    pub failed: Vec<Value>,
    pub unvisited: Vec<String>,
    pub requests: usize,
    pub transferred_bytes: usize,
    pub charged_bytes: usize,
    pub budget_exhausted: Option<String>,
    pub elapsed_ms: u128,
}

pub(super) struct ExactReadScope<'a> {
    pub urls: &'a [String],
    pub group: Option<&'a str>,
    pub deadline: Instant,
    pub audit: &'a Audit,
    pub direct_fetch: bool,
}

impl WebTool {
    fn cache_dir(&self) -> PathBuf {
        self.tools_dir.join("web_cache")
    }
    pub(super) fn cache_path(&self, url: &str) -> PathBuf {
        self.cache_dir()
            .join(format!("{}.json", crate::common::sha256_hex(url)))
    }

    /// Every cached document, oldest first, with its size.
    ///
    /// The listing is bounded by the largest `web.cache_pages` any config
    /// accepts, not the current value: a cap lowered by a reload or an edit must
    /// still see what the earlier cap stored, or nothing could evict it.
    /// `write_atomic` stages beside its target, so a staged write is one in
    /// flight or one a crash cut off; it is skipped. Any other unexpected entry
    /// still refuses the cache.
    fn cache_entries(&self) -> Result<Vec<(Option<SystemTime>, PathBuf, usize)>> {
        let dir = self.cache_dir();
        match std::fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Ok(m) if m.is_dir() => {}
            _ => return Err(error("WEB_CACHE_INVALID", "cache must be a directory")),
        }
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".staged.") && name.ends_with(".tmp") {
                continue;
            }
            if name.len() != 69
                || !name.ends_with(".json")
                || !name.as_bytes()[..64].iter().all(u8::is_ascii_hexdigit)
                || !entry.file_type()?.is_file()
            {
                return Err(error(
                    "WEB_CACHE_INVALID",
                    "unexpected cache entry; repair the derived cache",
                ));
            }
            if entries.len() == MAX_CACHE_PAGES {
                return Err(error("WEB_CACHE_LIMIT", "cache exceeds configured page limit"));
            }
            match entry.metadata() {
                Ok(meta) => entries.push((meta.modified().ok(), entry.path(), meta.len() as usize)),
                // Evicted by a write between the listing and this read.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        entries.sort();
        Ok(entries)
    }

    /// What the current caps keep: the newest documents within `web.cache_pages`
    /// and `web.cache_bytes`. Readers use this view, so a lowered cap hides the
    /// oldest documents at once and the next write evicts them.
    fn cache_files(&self) -> Result<Vec<PathBuf>> {
        let entries = self.cache_entries()?;
        let mut size: usize = entries.iter().map(|(_, _, len)| len).sum();
        let mut hidden = 0;
        while hidden < entries.len()
            && (entries.len() - hidden > self.limits.cache_pages || size > self.limits.cache_bytes)
        {
            size -= entries[hidden].2;
            hidden += 1;
        }
        Ok(entries.into_iter().skip(hidden).map(|(_, path, _)| path).collect())
    }

    pub(super) fn cache_page(&self, page: &Page, group: Option<&str>) -> Result<()> {
        let _guard = self
            .mutation
            .lock()
            .map_err(|_| error("WEB_CACHE_INVALID", "cache lock failed"))?;
        self.check_enabled()?;
        page.validate(&self.policy()?, group)?;
        let path = self.cache_path(&page.url);
        let payload = serde_json::to_vec(page)?;
        if payload.len() > self.limits.cache_bytes {
            return Err(error("WEB_CACHE_LIMIT", "document exceeds cache budget"));
        }
        let mut files = self.cache_entries()?;
        files.retain(|(_, cached, _)| *cached != path);
        let mut size = files.iter().map(|(_, _, len)| len).sum::<usize>() + payload.len();
        // The policy lock excludes rule edits, but the web switch can change
        // during validation, the cache scan or eviction.
        self.check_enabled()?;
        while !files.is_empty() && (files.len() >= self.limits.cache_pages || size > self.limits.cache_bytes) {
            let (_, old, len) = files.remove(0);
            std::fs::remove_file(old)?;
            size -= len;
        }
        std::fs::create_dir_all(self.cache_dir())?;
        self.check_enabled()?;
        crate::common::atomic::write_atomic(&path, &payload, Some(0o600))
    }

    /// `cache_page` on the blocking pool: it takes the policy lock, scans the
    /// cache directory, evicts and ends in an fsync. Returns the page.
    async fn cache_off_worker(&self, page: Page, group: Option<&str>) -> Result<Page> {
        let selected = group.map(str::to_string);
        self.off_worker(move |web, _| {
            web.cache_page(&page, selected.as_deref())?;
            Ok(page)
        })
        .await
    }

    pub(super) fn cached_pages(&self, group: Option<&str>) -> Result<(Vec<Page>, Vec<Value>)> {
        let mut pages = Vec::new();
        let mut errors = Vec::new();
        for file in self.cache_files()? {
            match self.read_page(&file, group) {
                Ok(p) if self.cache_path(&p.url) == file => pages.push(p),
                Ok(_) => errors.push(json!({"code":"WEB_EVIDENCE_INVALID"})),
                Err(e) => errors.push(json!({"code":e.code})),
            }
        }
        pages.sort_by(|a, b| a.url.cmp(&b.url));
        Ok((pages, errors))
    }

    pub(super) async fn discover(&self, group: Option<&str>) -> Result<Coverage> {
        self.discover_from(group, &[]).await
    }

    pub(super) async fn discover_from(&self, group: Option<&str>, starts: &[String]) -> Result<Coverage> {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(self.limits.run_seconds);
        self.check_enabled()?;
        let policy = self.policy_off_worker().await?;
        let mut queue = VecDeque::new();
        let mut coverage = Coverage::default();
        // Explicit starts narrow this run, never add permissions. Validate all
        // before any request, then recheck each destination at the read boundary.
        // Queue the canonical fetch identity: authorize strips fragments and
        // folds equivalent spellings, so raw-string identity would fetch twice.
        let mut queued = BTreeSet::new();
        for raw in starts {
            let url = policy.authorize(raw, group)?.to_string();
            if queued.insert(url.clone()) {
                queue.push_back((url, true));
            }
        }
        let mut cached: Option<Vec<Page>> = None;
        for rule in policy
            .rules
            .iter()
            .filter(|r| starts.is_empty() && group.is_none_or(|g| r.group == g))
        {
            let mut seeds = rule.start_urls();
            if seeds.is_empty() {
                // A host wildcard names no concrete host and none is invented.
                // Pages the operator already fetched under it are known-good
                // starts; without any, the rule still cannot seed a crawl.
                if cached.is_none() {
                    // Reading and hashing the cache blocks: off the async worker.
                    let (tool, selected) = (self.clone(), group.map(str::to_string));
                    let pages = tokio::task::spawn_blocking(move || tool.cached_pages(selected.as_deref()))
                        .await
                        .map_err(|_| error("WEB_INDEX_FAILED", "discovery failed"))??;
                    cached = Some(pages.0);
                }
                seeds = cached
                    .as_ref()
                    .map(|pages| {
                        pages
                            .iter()
                            .filter(|p| canonical_url(&p.url).is_ok_and(|u| rule.permits(&u)))
                            .take(4)
                            .map(|p| p.url.clone())
                            .collect()
                    })
                    .unwrap_or_default();
            }
            if seeds.is_empty() {
                coverage
                    .skipped
                    .push(json!({"rule_id":rule.id,"code":"WEB_SEED_REQUIRED"}));
            }
            for seed in seeds {
                let url = match policy.authorize(&seed, group) {
                    Ok(url) => url.to_string(),
                    Err(_) => seed,
                };
                if queued.insert(url.clone()) {
                    queue.push_back((url, true));
                }
            }
        }
        let mut fetched = BTreeSet::new();
        let mut site_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut site_last: BTreeMap<String, Instant> = BTreeMap::new();
        let mut robots: BTreeMap<String, Option<String>> = BTreeMap::new();
        // A full queue drops further links but spends no budget, so it is
        // reported at the end instead of ending the crawl.
        let mut queue_filled = false;
        while let Some((raw, explicit)) = queue.pop_front() {
            self.check_enabled()?;
            // Read again after the last item's waits; nothing awaits between
            // this check and the robots check below, so one read serves both.
            let current = self.policy_off_worker().await?;
            let url = match current.authorize(&raw, group) {
                Ok(u) => u,
                Err(e) => {
                    coverage.refused.push(json!({"url":raw,"code":e.code}));
                    continue;
                }
            };
            if !fetched.insert(url.to_string()) {
                continue;
            }
            let origin = url.origin().ascii_serialization();
            // Robots is an ordinary read for the politeness decision only: any
            // rule covering the origin, even path-restricted, permits it; the
            // body is never cached or returned as evidence.
            if !robots.contains_key(&origin) {
                let robot_url = format!("{origin}/robots.txt");
                let body = if current.authorize_robots(&robot_url, group).is_ok() {
                    let page = self
                        .crawl_get(
                            &robot_url,
                            group,
                            deadline,
                            &mut coverage,
                            &mut site_counts,
                            &mut site_last,
                            true,
                            None,
                        )
                        .await
                        .map(|p| p.text);
                    if page.is_none() && coverage.budget_exhausted.is_none() {
                        coverage
                            .skipped
                            .push(json!({"url":robot_url,"code":"WEB_ROBOTS_UNAVAILABLE"}));
                    }
                    page
                } else {
                    coverage
                        .skipped
                        .push(json!({"url":robot_url,"code":"WEB_ROBOTS_NOT_PERMITTED"}));
                    None
                };
                self.check_enabled()?;
                if coverage.budget_exhausted.is_some() {
                    coverage.unvisited.push(raw);
                    break;
                }
                robots.insert(origin.clone(), body);
            }
            if url.path() == "/robots.txt" && url.query().is_none() {
                continue;
            }
            match robots.get(&origin).and_then(Option::as_ref) {
                Some(body)
                    if !robotstxt::DefaultMatcher::default().one_agent_allowed_by_robots(
                        body,
                        "CGagentHarness-web",
                        url.as_str(),
                    ) =>
                {
                    coverage
                        .refused
                        .push(json!({"url":url.as_str(),"code":"WEB_ROBOTS_DENIED"}));
                    continue;
                }
                None if !explicit => {
                    coverage
                        .skipped
                        .push(json!({"url":url.as_str(),"code":"WEB_ROBOTS_UNAVAILABLE"}));
                    continue;
                }
                _ => {}
            }
            if let Some(page) = self
                .crawl_get(
                    url.as_str(),
                    group,
                    deadline,
                    &mut coverage,
                    &mut site_counts,
                    &mut site_last,
                    false,
                    None,
                )
                .await
            {
                let page = self.cache_off_worker(page, group).await?;
                coverage.searched.push(page.url.clone());
                // One read for the page's links: nothing awaits between them,
                // so a read per link was no fresher, only up to 128 more file
                // reads, parses and hashes on the async worker.
                let current = self.policy_off_worker().await?;
                for link in &page.links {
                    if queue.len() >= 256 {
                        queue_filled = true;
                        break;
                    }
                    match current.authorize(link, group) {
                        Ok(next) => {
                            let next_url = next.to_string();
                            if queued.insert(next_url.clone()) {
                                queue.push_back((next_url, false));
                            }
                        }
                        Err(e) => {
                            if coverage.refused.len() < 256 {
                                coverage.refused.push(json!({"url":link,"code":e.code}));
                            }
                        }
                    }
                }
            }
            self.check_enabled()?;
            if coverage.budget_exhausted.is_some() {
                coverage.unvisited.push(raw);
                break;
            }
        }
        self.check_enabled()?;
        if queue_filled {
            coverage.budget_exhausted.get_or_insert("candidate_limit".into());
        }
        coverage.unvisited.extend(queue.into_iter().map(|(u, _)| u).take(256));
        coverage.elapsed_ms = start.elapsed().as_millis();
        Ok(coverage)
    }

    /// Each GET spends another page and another slot at its own origin.
    /// No body is read from a redirect, so the byte reservation is unchanged.
    fn reserve_get(
        &self,
        url: &url::Url,
        deadline: Instant,
        coverage: &mut Coverage,
        counts: &mut BTreeMap<String, usize>,
        last: &mut BTreeMap<String, Instant>,
    ) -> Result<Option<Instant>> {
        let origin = url.origin().ascii_serialization();
        let budget = if coverage.requests >= self.limits.pages {
            Some("page_limit")
        } else if coverage.charged_bytes + self.limits.response_bytes > self.limits.run_bytes {
            Some("byte_limit")
        } else if Instant::now() >= deadline {
            Some("deadline")
        } else {
            None
        };
        if let Some(reason) = budget {
            coverage.budget_exhausted = Some(reason.into());
            return Err(error("WEB_RUN_BUDGET", "batch request budget exhausted"));
        }
        let count = counts.entry(origin.clone()).or_default();
        if *count >= self.limits.per_site_pages {
            return Err(error("WEB_SITE_LIMIT", "per-site page limit reached"));
        }
        let now = Instant::now();
        if let Some(previous) = last.get(&origin) {
            let ready = *previous + Duration::from_millis(self.limits.pace_ms);
            if ready >= deadline {
                coverage.budget_exhausted = Some("deadline".into());
                return Err(error("WEB_TIMEOUT", "request deadline exceeded"));
            }
            if ready > now {
                return Ok(Some(ready));
            }
        }
        *count += 1;
        coverage.requests += 1;
        last.insert(origin, now);
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    async fn crawl_get(
        &self,
        url: &str,
        group: Option<&str>,
        deadline: Instant,
        coverage: &mut Coverage,
        counts: &mut BTreeMap<String, usize>,
        last: &mut BTreeMap<String, Instant>,
        quiet: bool,
        exact: Option<&ExactReadScope<'_>>,
    ) -> Option<Page> {
        let left = self.limits.run_bytes.saturating_sub(coverage.charged_bytes);
        let mut reserve = |to: &url::Url| self.reserve_get(to, deadline, coverage, counts, last);
        if let Err(e) = reserve_request(&canonical_url(url).ok()?, &mut reserve).await {
            if e.code == "WEB_SITE_LIMIT" {
                coverage.skipped.push(json!({"url":url,"code":e.code}));
            }
            return None;
        }
        // One cache entry: a file read, a parse, a hash and a policy load, so
        // off the async worker. A failed read is no cache entry, as before.
        let cached = {
            let (tool, path, selected) = (self.clone(), self.cache_path(url), group.map(str::to_string));
            tokio::task::spawn_blocking(move || tool.read_page(&path, selected.as_deref()).ok())
                .await
                .ok()
                .flatten()
        };
        // Only exact batch reads (`fetch_many`) may use the Firecrawl fallback; discovery never does.
        // It may spend what the run has left, so a second read cannot overrun `web.run_bytes`.
        let read = async {
            match exact {
                Some(scope) => {
                    let gate = scope.direct_fetch.then_some(RedirectBudget::Batch(&mut reserve));
                    self.get_or_fallback(url, group, cached.as_ref(), scope.audit, Some(left), gate)
                        .await
                }
                None => self.get(url, group, cached.as_ref(), self.pdf_cap(Some(left))).await,
            }
        };
        match tokio::time::timeout_at(deadline, read).await {
            Ok(Ok(page)) => {
                if page.url != url {
                    coverage.redirects.push(json!({"from":url, "to":page.url}));
                }
                coverage.transferred_bytes += page.transfer_bytes;
                coverage.charged_bytes += page.transfer_bytes;
                Some(page)
            }
            failed => {
                // Failed/aborted streams may have transferred bytes. Charge the
                // full reserved response allowance rather than undercount them; a
                // sent Firecrawl fallback reports both reads as `charged_bytes`, and
                // a deadline that may have cut one off charges both allowances.
                let one = self.limits.response_bytes;
                // Only a read the deadline cut off may hide a fallback that was sent,
                // and only while one could be: the switch on and a key active.
                let cut_off_fallback = failed.is_err() && exact.is_some() && self.firecrawl_ready().await;
                coverage.charged_bytes += match &failed {
                    Ok(Err(e)) => e
                        .details
                        .get("charged_bytes")
                        .and_then(Value::as_u64)
                        .map_or(one, |charged| charged as usize),
                    // A run deadline can cut off a PDF read past `response_bytes`: charge its cap.
                    _ if cut_off_fallback => self.pdf_cap(Some(left)).max(one) + one,
                    _ => self.pdf_cap(Some(left)).max(one),
                };
                let mut row = json!({"url":url});
                match failed {
                    Ok(Err(e)) => {
                        row["code"] = json!(e.code);
                        // The site's status and a Firecrawl fallback's code, as
                        // chat and /loop show them (#1355).
                        for key in ["status", "fallback"] {
                            if let Some(value) = e.details.get(key) {
                                row[key] = value.clone();
                            }
                        }
                    }
                    _ => row["code"] = json!("WEB_TIMEOUT"),
                }
                if !quiet {
                    coverage.failed.push(row);
                }
                None
            }
        }
    }

    /// Multiple exact reads share the same limits and pacing as discovery. A
    /// partial result names failures; it never implies the whole batch succeeded.
    pub async fn fetch_many(
        &self,
        urls: &[String],
        group: Option<&str>,
        enabled: bool,
        audit: &Audit,
        owner: &str,
    ) -> Result<Value> {
        let policy = self.require_enabled_off_worker(enabled).await?;
        if urls.is_empty() || urls.len() > super::web_policy::MAX_BATCH_URLS || group.is_some_and(|g| !valid_group(g)) {
            return Err(error("WEB_BAD_URL", "invalid batch or group"));
        }
        let mut targets = Vec::new();
        for raw in urls {
            let url = policy.authorize(raw, group)?.to_string();
            if !targets.contains(&url) {
                targets.push(url);
            }
        }
        self.gate_tool("web_fetch", &targets, enabled, audit)?;
        let _guard = self
            .search_gate
            .clone()
            .try_acquire_owned()
            .map_err(|_| error("WEB_BUSY", "a web read is already running"))?;
        let start = Instant::now();
        let scope = ExactReadScope {
            urls: &targets,
            group,
            deadline: start + Duration::from_secs(self.limits.run_seconds),
            audit,
            direct_fetch: true,
        };
        let (pages, mut coverage) = self.read_exact_pages(&_guard, scope, || Ok(())).await?;
        if let Some(first) = pages.first().cloned() {
            let (selected, last_owner) = (group.map(str::to_string), owner.to_string());
            self.off_worker(move |web, wanted| web.store_last(&first, selected.as_deref(), &last_owner, wanted))
                .await?;
            // Publishing waited for the blocking pool and the policy lock, and
            // rechecked only the first page: reload before any page is delivered.
            self.check_enabled()?;
            let policy = self.policy_off_worker().await?;
            for page in &pages {
                page.validate(&policy, group)?;
            }
        }
        coverage.elapsed_ms = start.elapsed().as_millis();
        let scope = if coverage.redirects.is_empty() {
            "Exact requested URLs only."
        } else {
            "Redirects are listed in coverage. Cite the final URLs."
        };
        Ok(
            json!({"pages":pages,"coverage":coverage,"complete":pages.len()==targets.len(),
            "notice":format!("{scope} /web inject selects the first successful page; use /web research to synthesize multiple sources.")}),
        )
    }

    /// Exact reads share pacing and byte limits. Only the caller can elect to
    /// update its saved selection or make these extracts part of an answer.
    pub(super) async fn read_exact_pages(
        &self,
        permit: &tokio::sync::OwnedSemaphorePermit,
        scope: ExactReadScope<'_>,
        mut authorize_attempt: impl FnMut() -> Result<()>,
    ) -> Result<(Vec<Page>, Coverage)> {
        if !std::sync::Arc::ptr_eq(permit.semaphore(), &self.search_gate) {
            return Err(error(
                "WEB_BUSY",
                "exact reads require this home's active search permit",
            ));
        }
        let ExactReadScope {
            urls, group, deadline, ..
        } = scope;
        let mut coverage = Coverage::default();
        let mut counts = BTreeMap::new();
        let mut last = BTreeMap::new();
        let mut pages = Vec::new();
        for (index, target) in urls.iter().enumerate() {
            self.check_enabled()?;
            authorize_attempt()?;
            if let Some(page) = self
                .crawl_get(
                    target,
                    group,
                    deadline,
                    &mut coverage,
                    &mut counts,
                    &mut last,
                    false,
                    Some(&scope),
                )
                .await
            {
                let page = self.cache_off_worker(page, group).await?;
                coverage.searched.push(page.url.clone());
                pages.push(page);
            }
            self.check_enabled()?;
            if coverage.budget_exhausted.is_some() {
                coverage.unvisited.extend(urls[index..].iter().cloned());
                break;
            }
        }
        self.check_enabled()?;
        let policy = self.policy_off_worker().await?;
        for page in &pages {
            page.validate(&policy, group)?;
        }
        Ok((pages, coverage))
    }

    /// Bounded recursive fetch: the exact start URLs seed a discovery crawl that
    /// follows only links the policy permits. Same limits, pacing and gates as
    /// discovery; fetched pages land in the cache for /web pages and research.
    pub async fn crawl(&self, urls: &[String], group: Option<&str>, enabled: bool, audit: &Audit) -> Result<Value> {
        let policy = self.require_enabled_off_worker(enabled).await?;
        if urls.is_empty() || urls.len() > super::web_policy::MAX_BATCH_URLS || group.is_some_and(|g| !valid_group(g)) {
            return Err(error("WEB_BAD_URL", "invalid batch or group"));
        }
        let mut targets = Vec::new();
        for raw in urls {
            let url = policy.authorize(raw, group)?.to_string();
            if !targets.contains(&url) {
                targets.push(url);
            }
        }
        self.gate_tool("web_fetch", &targets, enabled, audit)?;
        let _guard = self
            .search_gate
            .clone()
            .try_acquire_owned()
            .map_err(|_| error("WEB_BUSY", "a web read is already running"))?;
        let coverage = self.discover_from(group, &targets).await?;
        Ok(
            json!({"coverage":coverage,"complete":coverage.budget_exhausted.is_none() && coverage.unvisited.is_empty(),
            "notice":"Recursive fetch cached every permitted page reachable from the starts. Read them with /web pages <query> or /web research <question>."}),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn search(
        &self,
        query: &str,
        group: Option<&str>,
        enabled: bool,
        audit: &Audit,
        owner: &str,
    ) -> Result<Value> {
        self.search_with_count(query, group, 12, enabled, audit, owner).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn search_with_count(
        &self,
        query: &str,
        group: Option<&str>,
        count: usize,
        enabled: bool,
        audit: &Audit,
        owner: &str,
    ) -> Result<Value> {
        if !(1..=12).contains(&count) {
            return Err(error("WEB_BAD_QUERY", "invalid result count"));
        }
        if query.trim().is_empty() || query.chars().count() > 200 || group.is_some_and(|g| !valid_group(g)) {
            return Err(error("WEB_BAD_QUERY", "invalid query or source group"));
        }
        let policy = self.require_enabled_off_worker(enabled).await?;
        if group.is_some_and(|g| !policy.rules.iter().any(|r| r.group == g)) {
            return Err(error("WEB_GROUP_UNKNOWN", "source group does not exist"));
        }
        self.gate_tool("web_search", &[query.into()], enabled, audit)?;
        let guard = self
            .search_gate
            .clone()
            .try_acquire_owned()
            .map_err(|_| error("WEB_BUSY", "a web search is already running"))?;
        let coverage = self.discover(group).await?;
        // Reading, hashing and parsing the cache (16 MiB at the default cap)
        // can block. The owner-visible selection is published separately
        // below, only while this request is still wanted, so a dropped request
        // cannot publish a selection after the search returns.
        let tool = self.clone();
        let q = query.to_string();
        let selected = group.map(str::to_string);
        let (found, cache_errors) = tokio::task::spawn_blocking(move || -> Result<_> {
            let _guard = guard;
            let group = selected.as_deref();
            let (pages, cache_errors) = tool.cached_pages(group)?;
            let policy = tool.policy()?;
            Ok((retrieve(&pages, &policy, &q, group, count)?, cache_errors))
        })
        .await
        .map_err(|_| error("WEB_INDEX_FAILED", "passage search failed"))??;
        self.check_enabled()?;
        let current = self.policy_off_worker().await?;
        let found: Vec<_> = found
            .into_iter()
            .filter(|p| current.authorize(&p.url, group).is_ok())
            .collect();
        // Publishing takes the policy lock and writes: off the async workers.
        let first = found.first().map(|p| p.url.clone());
        let (selected, last_owner) = (group.map(str::to_string), owner.to_string());
        self.off_worker(move |web, wanted| {
            let group = selected.as_deref();
            match first {
                Some(url) => web.store_last(
                    &web.read_page(&web.cache_path(&url), group)?,
                    group,
                    &last_owner,
                    wanted,
                ),
                None => web.forget_if(&last_owner, wanted),
            }
        })
        .await?;
        // Publishing waited: reload, and deliver only what is still permitted.
        self.check_enabled()?;
        let current = self.policy_off_worker().await?;
        let found: Vec<_> = found
            .into_iter()
            .filter(|p| current.authorize(&p.url, group).is_ok())
            .collect();
        let hits: Vec<_> = found
            .iter()
            .map(|p| json!({"url":p.url,"snippets":[p.text],"passage_id":p.id}))
            .collect();
        Ok(
            json!({"query":query,"group":group,"passages":found,"hits":hits,"coverage":coverage,
            "errors":coverage.failed,"cache_errors":cache_errors,"scanned":coverage.searched.len(),
            "index":"tantivy-bm25","complete":false}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::web_policy::Rule;
    use super::*;
    use crate::common::config::AppConfig;
    use axum::{http::HeaderMap, routing::get, Router};
    use std::path::Path;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    fn cache_tool(dir: &Path) -> WebTool {
        let cfg = AppConfig::from_str("web: {pace_ms: 100}", Path::new("config.yaml")).unwrap();
        crate::common::atomic::write_json_atomic(&dir.join("web_allowlist.json"), &json!({"version":1,"rules":[]}))
            .unwrap();
        let web = WebTool::new(dir, &cfg).unwrap();
        web.allow_rule("https://example.org/*", "g", &[], true).unwrap();
        web
    }

    /// Caches `name` under example.org and stamps it `age` seconds after the epoch.
    fn cache_doc(web: &WebTool, name: &str, age: u64) -> PathBuf {
        let text = format!("body of {name}");
        let page = Page {
            url: format!("https://example.org/{name}"),
            title: name.into(),
            content_hash: crate::common::sha256_hex(&text),
            original_sha256: None,
            bytes: text.len(),
            transfer_bytes: text.len(),
            chars: text.chars().count(),
            text,
            links: Vec::new(),
            status: 200,
            content_type: "text/html".into(),
            fetched_at: 1.0,
            extraction_version: 1,
            policy_revision: "0".repeat(64),
            etag: None,
            last_modified: None,
            via: None,
        };
        web.cache_page(&page, None).unwrap();
        let path = web.cache_path(&page.url);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(age))
            .unwrap();
        path
    }

    #[test]
    fn web_disable_during_store_validation_prevents_cache_selection_and_injection() {
        let dir = tempfile::tempdir().unwrap();
        let mut web = cache_tool(dir.path());
        let page = web.read_page(&cache_doc(&web, "original", 1), None).unwrap();
        web.store_last(&page, None, "owner", &|| true).unwrap();
        let settings = Arc::new(std::sync::Mutex::new(crate::common::home::HarnessSettings::default()));
        web.settings = Some(settings.clone());
        web.test_policy_read = Some(|web| {
            if web.mutation.try_lock().is_err() {
                web.settings.as_ref().unwrap().lock().unwrap().web_enabled = false;
            }
        });
        let mut new = page.clone();
        new.url = "https://example.org/new".into();
        let cache = web.cache_page(&new, None);
        settings.lock().unwrap().web_enabled = true;
        let select = web.store_last(&new, None, "second", &|| true);
        settings.lock().unwrap().web_enabled = true;
        let inject = web.inject(true, "owner");
        web.test_policy_read = None;
        settings.lock().unwrap().web_enabled = true;
        let written = (
            web.cache_path(&new.url).exists(),
            web.status(true, "second").unwrap()["has_last"] == true,
            !web.context_text(true, "owner").is_empty(),
        );
        assert_eq!(written, (false, false, false), "cache, selection and injected context");
        assert_eq!(cache.unwrap_err().code, "WEB_DISABLED");
        assert_eq!(select.unwrap_err().code, "WEB_DISABLED");
        assert_eq!(inject.unwrap_err().code, "WEB_DISABLED");
    }

    /// Work that left its request's task asks `wanted` under the policy lock:
    /// a request dropped while that work waited for the lock publishes
    /// nothing and clears nothing.
    #[test]
    fn a_request_dropped_while_waiting_for_the_policy_lock_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let web = cache_tool(dir.path());
        let kept = web.read_page(&cache_doc(&web, "kept", 1), None).unwrap();
        web.store_last(&kept, None, "owner", &|| true).unwrap();
        let late = web.read_page(&cache_doc(&web, "late", 2), None).unwrap();
        for clear in [false, true] {
            let wanted = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let guard = web.mutation.lock().unwrap();
            let (tool, flag, late) = (web.clone(), wanted.clone(), late.clone());
            let (started, has_started) = std::sync::mpsc::channel();
            let waiter = std::thread::spawn(move || {
                started.send(()).unwrap();
                let wanted = || flag.load(Ordering::SeqCst);
                if clear {
                    tool.forget_if("owner", &wanted)
                } else {
                    tool.store_last(&late, None, "owner", &wanted)
                }
            });
            has_started.recv().unwrap();
            // Let the waiter reach the lock, then drop its request and release.
            std::thread::sleep(Duration::from_millis(100));
            wanted.store(false, Ordering::SeqCst);
            drop(guard);
            assert_eq!(
                waiter.join().unwrap().unwrap_err().code,
                "WEB_CANCELLED",
                "clear={clear}"
            );
            // The last extract is still the earlier page: it injects as before.
            web.inject(true, "owner").unwrap();
            let context = web.context_text(true, "owner");
            assert!(
                context.starts_with(&format!("Source: {}", kept.url)),
                "clear={clear}: {context}"
            );
        }
    }

    fn cached_urls(web: &WebTool) -> Vec<String> {
        web.cached_pages(None).unwrap().0.into_iter().map(|p| p.url).collect()
    }

    #[test]
    fn a_lowered_cache_cap_hides_then_evicts_the_oldest_documents() {
        let dir = tempfile::tempdir().unwrap();
        let mut web = cache_tool(dir.path());
        let (old, mid, new) = (
            cache_doc(&web, "old", 10),
            cache_doc(&web, "mid", 20),
            cache_doc(&web, "new", 30),
        );
        // A reload or an edit can lower either cap below what is already cached.
        web.limits.cache_pages = 2;
        assert_eq!(
            cached_urls(&web),
            ["https://example.org/mid", "https://example.org/new"]
        );
        assert!(old.exists(), "a read hides the oldest document; it does not delete");
        // The next write evicts down to the cap, oldest first.
        let fresh = cache_doc(&web, "fresh", 40);
        assert!(!old.exists() && !mid.exists() && new.exists() && fresh.exists());
        assert_eq!(
            cached_urls(&web),
            ["https://example.org/fresh", "https://example.org/new"]
        );
        // The byte cap is held the same way.
        web.limits.cache_pages = 256;
        web.limits.cache_bytes = std::fs::metadata(&fresh).unwrap().len() as usize;
        assert_eq!(cached_urls(&web), ["https://example.org/fresh"]);
        let last = cache_doc(&web, "last", 50);
        assert!(!new.exists() && !fresh.exists() && last.exists());
    }

    #[test]
    fn a_staged_write_does_not_refuse_the_cache_but_a_stray_entry_does() {
        let dir = tempfile::tempdir().unwrap();
        let web = cache_tool(dir.path());
        cache_doc(&web, "kept", 10);
        // What `write_atomic` keeps beside its target during a write, and leaves
        // behind when the process dies before the rename.
        std::fs::write(web.cache_dir().join(".staged.Ab12Cd.tmp"), b"partial").unwrap();
        assert_eq!(cached_urls(&web), ["https://example.org/kept"]);
        cache_doc(&web, "next", 20);
        assert_eq!(cached_urls(&web).len(), 2);
        std::fs::write(web.cache_dir().join("stray.txt"), b"x").unwrap();
        assert_eq!(web.cached_pages(None).unwrap_err().code, "WEB_CACHE_INVALID");
    }

    #[test]
    fn more_documents_than_any_cap_allows_still_refuse_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let web = cache_tool(dir.path());
        std::fs::create_dir_all(web.cache_dir()).unwrap();
        for n in 0..=super::super::web_search::MAX_CACHE_PAGES {
            std::fs::write(web.cache_path(&n.to_string()), b"{}").unwrap();
        }
        assert_eq!(web.cached_pages(None).unwrap_err().code, "WEB_CACHE_LIMIT");
    }

    #[tokio::test]
    async fn discovery_obeys_robots_groups_limits_validators_and_cache_revocation() {
        let requests = Arc::new(AtomicUsize::new(0));
        let child_requests = requests.clone();
        let fixture = Router::new()
            .route("/robots.txt", get(|| async { ([("content-type","text/plain")], "User-agent: *\nDisallow: /docs/private\n") }))
            .route("/docs/", get(|| async { ([("content-type","text/html")], "<h1>Widget docs</h1><a href='nested'>Guide</a><a href='private'>Private</a><a href='/outside'>Outside</a>") }))
            .route("/docs/nested", get(move |headers: HeaderMap| { let count = child_requests.clone(); async move {
                count.fetch_add(1, Ordering::SeqCst);
                if headers.get("if-none-match").is_some_and(|h| h == "fixture-v1") {
                    (axum::http::StatusCode::NOT_MODIFIED, [("content-type","text/html"), ("etag","fixture-v1")], "")
                } else {
                    (axum::http::StatusCode::OK, [("content-type","text/html"), ("etag","fixture-v1")], "<title>Widget retries</title><h2>Retries</h2><p>Set WIDGET_RETRY_COUNT to 3 when a connection fails.</p>")
                }
            }}))
            .route("/docs/private", get(|| async { panic!("robots-disallowed page fetched"); #[allow(unreachable_code)] "" }))
            .route("/outside", get(|| async { panic!("policy-disallowed page fetched"); #[allow(unreachable_code)] "" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, fixture).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::from_str("web: {pace_ms: 100}", Path::new("config.yaml")).unwrap();
        crate::common::atomic::write_json_atomic(
            &dir.path().join("web_allowlist.json"),
            &json!({"version":1,"rules":[]}),
        )
        .unwrap();
        let mut web = WebTool::new(dir.path(), &cfg).unwrap();
        web.test_resolve = Some(("corpus.invalid".into(), address));
        let root = format!("http://corpus.invalid:{}/", address.port());
        let scope = format!("{root}docs/*");
        web.allow_rule(&scope, "manuals", &[], true).unwrap();
        web.allow_rule(&format!("{root}robots.txt"), "manuals", &[], true)
            .unwrap();
        // Another group grants outside scope, but selected group must still refuse it.
        web.allow_rule(&format!("{root}outside"), "other", &[], true).unwrap();
        let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
        let found = web
            .search("WIDGET_RETRY_COUNT", Some("manuals"), true, &audit, "local")
            .await
            .unwrap();
        assert_eq!(found["hits"].as_array().unwrap().len(), 1);
        assert_eq!(found["hits"][0]["url"], format!("{root}docs/nested"));
        assert!(found["coverage"]["refused"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "WEB_ROBOTS_DENIED"));
        assert!(found["coverage"]["refused"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "WEB_HOST_DENIED"));
        let first_bytes = found["coverage"]["transferred_bytes"].as_u64().unwrap();
        let again = web
            .search("connection retry", Some("manuals"), true, &audit, "local")
            .await
            .unwrap();
        assert!(
            again["coverage"]["transferred_bytes"].as_u64().unwrap() < first_bytes,
            "304 should avoid the unchanged body"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert_eq!(
            web.search("x", Some("absent"), true, &audit, "local")
                .await
                .unwrap_err()
                .code,
            "WEB_GROUP_UNKNOWN"
        );
        web.deny(&scope, true).unwrap();
        let (cached, _) = web.cached_pages(Some("manuals")).unwrap();
        assert!(cached.iter().all(|p| !p.text.contains("WIDGET_RETRY_COUNT")));
        assert!(web.context_text(true, "local").is_empty());
        web.allow_rule(&scope, "manuals", &[format!("{root}docs/")], true)
            .unwrap();
        web.limits.pages = 1;
        let limited = web.discover(Some("manuals")).await.unwrap();
        assert!(limited.requests <= 1);
        assert_eq!(limited.budget_exhausted.as_deref(), Some("page_limit"));
        assert!(!limited.unvisited.is_empty());
        // No cache/derived-index corruption can modify authoritative rules.
        let revision = web.policy().unwrap().revision;
        std::fs::write(web.cache_path(&format!("{root}docs/nested")), b"broken derived cache").unwrap();
        let (_, errors) = web.cached_pages(None).unwrap();
        assert!(errors.iter().any(|e| e["code"] == "WEB_EVIDENCE_INVALID"));
        assert_eq!(web.policy().unwrap().revision, revision);
        server.abort();
    }

    #[tokio::test]
    async fn equivalent_start_urls_fetch_once_and_still_visit_a_new_link() {
        let page_hits = Arc::new(AtomicUsize::new(0));
        let other_hits = Arc::new(AtomicUsize::new(0));
        let pages = page_hits.clone();
        let others = other_hits.clone();
        let fixture = Router::new()
            .route(
                "/robots.txt",
                get(|| async { ([("content-type", "text/plain")], "User-agent: *\nAllow: /\n") }),
            )
            .route(
                "/docs/page",
                get(move || {
                    let pages = pages.clone();
                    async move {
                        pages.fetch_add(1, Ordering::SeqCst);
                        (
                            [("content-type", "text/html")],
                            "<title>Once</title><a href='/docs/page#again'>Same</a><a href='/docs/other'>Other</a>",
                        )
                    }
                }),
            )
            .route(
                "/docs/other",
                get(move || {
                    let others = others.clone();
                    async move {
                        others.fetch_add(1, Ordering::SeqCst);
                        (
                            [("content-type", "text/html")],
                            "<title>Other</title><p>distinct source</p>",
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, fixture).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::from_str("web: {pace_ms: 100}", Path::new("config.yaml")).unwrap();
        crate::common::atomic::write_json_atomic(
            &dir.path().join("web_allowlist.json"),
            &json!({"version":1,"rules":[]}),
        )
        .unwrap();
        let mut web = WebTool::new(dir.path(), &cfg).unwrap();
        web.test_resolve = Some(("corpus.invalid".into(), address));
        let root = format!("http://corpus.invalid:{}/", address.port());
        web.allow_rule(&format!("{root}docs/*"), "manuals", &[], true).unwrap();
        web.allow_rule(&format!("{root}robots.txt"), "manuals", &[], true)
            .unwrap();
        let page = format!("{root}docs/page");
        let coverage = web
            .discover_from(
                Some("manuals"),
                &[
                    format!("{page}#a"),
                    format!("{page}#b"),
                    format!("http://CORPUS.invalid:{}/docs/page#c", address.port()),
                ],
            )
            .await
            .unwrap();
        assert_eq!(page_hits.load(Ordering::SeqCst), 1, "{coverage:?}");
        assert_eq!(other_hits.load(Ordering::SeqCst), 1, "{coverage:?}");
        assert_eq!(coverage.searched, vec![page, format!("{root}docs/other")]);
        server.abort();
    }

    #[tokio::test]
    async fn host_wildcard_seeds_from_cache_and_robots_follows_origin_coverage() {
        let fixture = Router::new()
            .route(
                "/robots.txt",
                get(|| async { ([("content-type", "text/plain")], "User-agent: *\nAllow: /\n") }),
            )
            .route(
                "/page",
                get(|| async {
                    (
                        [("content-type", "text/html")],
                        "<title>Seed</title><a href='/page2'>Two</a>",
                    )
                }),
            )
            .route(
                "/page2",
                get(|| async { ([("content-type", "text/html")], "<title>Two</title><p>second</p>") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, fixture).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::from_str("web: {pace_ms: 100}", Path::new("config.yaml")).unwrap();
        crate::common::atomic::write_json_atomic(
            &dir.path().join("web_allowlist.json"),
            &json!({"version":1,"rules":[]}),
        )
        .unwrap();
        let mut web = WebTool::new(dir.path(), &cfg).unwrap();
        web.test_resolve_extra = vec![("www.corpus.invalid".into(), address)];
        let root = format!("http://www.corpus.invalid:{}/", address.port());
        web.allow_rule(
            &format!("http://*.corpus.invalid:{}/*", address.port()),
            "wild",
            &[],
            true,
        )
        .unwrap();
        // No seeds and nothing cached under the wildcard: still skipped.
        let first = web.discover(Some("wild")).await.unwrap();
        assert!(first.skipped.iter().any(|s| s["code"] == "WEB_SEED_REQUIRED"));
        assert!(first.searched.is_empty());
        // A page already fetched under the wildcard is the known-good start, and
        // robots.txt is read under the wildcard's origin coverage, with no
        // explicit robots rule.
        let text = "seed page the operator read earlier";
        let page = Page {
            url: format!("{root}page"),
            title: "Seed".into(),
            content_hash: crate::common::sha256_hex(text),
            original_sha256: None,
            chars: text.chars().count(),
            text: text.into(),
            links: vec![],
            status: 200,
            content_type: "text/html".into(),
            bytes: 0,
            transfer_bytes: 0,
            fetched_at: crate::common::now_ts(),
            extraction_version: 1,
            policy_revision: "a".repeat(64),
            etag: None,
            last_modified: None,
            via: None,
        };
        web.cache_page(&page, Some("wild")).unwrap();
        let second = web.discover(Some("wild")).await.unwrap();
        assert!(
            !second.skipped.iter().any(|s| s["code"] == "WEB_SEED_REQUIRED"),
            "{:?}",
            second.skipped
        );
        assert!(
            second.searched.contains(&format!("{root}page")),
            "{:?}",
            second.searched
        );
        assert!(
            second.searched.contains(&format!("{root}page2")),
            "{:?}",
            second.searched
        );
        assert!(
            !second
                .skipped
                .iter()
                .any(|s| s["code"] == "WEB_ROBOTS_NOT_PERMITTED" || s["code"] == "WEB_ROBOTS_UNAVAILABLE"),
            "{:?}",
            second.skipped
        );
        server.abort();
    }

    #[tokio::test]
    async fn crawl_follows_only_permitted_links_from_exact_starts() {
        let fixture = Router::new()
            .route(
                "/robots.txt",
                get(|| async { ([("content-type", "text/plain")], "User-agent: *\nAllow: /\n") }),
            )
            .route(
                "/docs/page",
                get(|| async {
                    (
                        [("content-type", "text/html")],
                        "<title>One</title><a href='/docs/other'>Other</a><a href='/outside'>Out</a>",
                    )
                }),
            )
            .route(
                "/docs/other",
                get(|| async { ([("content-type", "text/html")], "<title>Other</title><p>second</p>") }),
            )
            .route(
                "/outside",
                get(|| async {
                    panic!("policy-disallowed page fetched");
                    #[allow(unreachable_code)]
                    ""
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, fixture).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::from_str("web: {pace_ms: 100}", Path::new("config.yaml")).unwrap();
        crate::common::atomic::write_json_atomic(
            &dir.path().join("web_allowlist.json"),
            &json!({"version":1,"rules":[]}),
        )
        .unwrap();
        let mut web = WebTool::new(dir.path(), &cfg).unwrap();
        web.test_resolve = Some(("corpus.invalid".into(), address));
        let root = format!("http://corpus.invalid:{}/", address.port());
        web.allow_rule(&format!("{root}docs/*"), "manuals", &[], true).unwrap();
        let audit = Audit::new(dir.path().join("audit.jsonl"), &cfg);
        let result = web
            .crawl(&[format!("{root}docs/page")], Some("manuals"), true, &audit)
            .await
            .unwrap();
        let coverage = &result["coverage"];
        assert_eq!(result["complete"], true, "{coverage}");
        let searched: Vec<_> = coverage["searched"].as_array().unwrap().iter().collect();
        assert!(
            searched.iter().any(|u| *u == &format!("{root}docs/page")),
            "{searched:?}"
        );
        assert!(
            searched.iter().any(|u| *u == &format!("{root}docs/other")),
            "{coverage:?}"
        );
        assert!(coverage["refused"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["url"] == format!("{root}outside") && r["code"] == "WEB_HOST_DENIED"));
        // Robots was read under origin coverage; no explicit robots rule exists.
        assert!(coverage["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["code"] != "WEB_ROBOTS_NOT_PERMITTED"));
        // The crawl refuses a start the policy does not permit.
        let denied = web
            .crawl(&[format!("{root}outside")], Some("manuals"), true, &audit)
            .await
            .unwrap_err();
        assert_eq!(denied.code, "WEB_HOST_DENIED");
        server.abort();
    }

    /// A page at `/docs/{name}` with one link to another site and 127 that no
    /// other page has, as a wiki article has. `limits` is the `web` config
    /// beside the shortest pace.
    async fn link_rich_site(limits: &str) -> (tempfile::TempDir, WebTool, String, tokio::task::JoinHandle<()>) {
        let fixture = Router::new()
            .route(
                "/robots.txt",
                get(|| async { ([("content-type", "text/plain")], "User-agent: *\nAllow: /\n") }),
            )
            .route(
                "/docs/{name}",
                get(|axum::extract::Path(name): axum::extract::Path<String>| async move {
                    let own = if name == "lone" { 1 } else { 128 };
                    let links: String = (1..own).map(|i| format!("<a href='/docs/{name}-{i}'>x</a>")).collect();
                    (
                        [("content-type", "text/html")],
                        format!("<title>{name}</title><a href='https://other.invalid/page'>x</a>{links}"),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, fixture).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig::from_str(&format!("web: {{pace_ms: 100{limits}}}"), Path::new("config.yaml")).unwrap();
        let mut web = WebTool::new(dir.path(), &cfg).unwrap();
        web.test_resolve = Some(("corpus.invalid".into(), address));
        let root = format!("http://corpus.invalid:{}/", address.port()); // DevSkim: ignore DS137138 because the reserved .invalid name resolves to a loopback fixture.
        web.allow_rule(&format!("{root}docs/*"), "manuals", &[], true).unwrap();
        (dir, web, root, server)
    }

    /// The queue holds 256 waiting URLs. Filling it drops further links; it
    /// spends no budget, so the pages already waiting are still read.
    #[tokio::test]
    async fn a_full_link_queue_does_not_end_the_crawl() {
        let (_dir, web, root, server) = link_rich_site("").await;
        let starts: Vec<String> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|name| format!("{root}docs/{name}"))
            .collect();
        let coverage = web.discover_from(Some("manuals"), &starts).await.unwrap();
        for start in &starts {
            assert!(coverage.searched.contains(start), "{start}: {:?}", coverage.searched);
        }
        // robots.txt is the tenth request of `per_site_pages`.
        assert_eq!(coverage.searched.len(), 9, "{:?}", coverage.searched);
        assert_eq!(coverage.budget_exhausted.as_deref(), Some("candidate_limit"));
        assert!(coverage.searched.iter().all(|read| !coverage.unvisited.contains(read)));
        server.abort();
    }

    /// A budget that runs out on a new origin's robots.txt leaves its pages
    /// unvisited; nothing was asked, so robots was not unavailable.
    #[tokio::test]
    async fn a_budget_spent_before_robots_leaves_the_page_unvisited() {
        let (_dir, web, root, server) = link_rich_site(", pages: 2").await;
        web.allow_rule("https://other.invalid/*", "manuals", &[], true).unwrap();
        let other = "https://other.invalid/page".to_string();
        let coverage = web
            .discover_from(Some("manuals"), &[format!("{root}docs/lone")])
            .await
            .unwrap();
        assert_eq!(coverage.searched, [format!("{root}docs/lone")]);
        assert_eq!(coverage.budget_exhausted.as_deref(), Some("page_limit"));
        assert!(coverage.unvisited.contains(&other), "{:?}", coverage.unvisited);
        assert!(coverage.skipped.is_empty(), "{:?}", coverage.skipped);
        server.abort();
    }

    #[test]
    fn passages_keep_original_offsets_stable_ids_and_literal_query_boundaries() {
        let policy = Policy {
            version: 1,
            rules: vec![Rule::new("https://docs.example/*", "docs", &[]).unwrap()],
            revision: "a".repeat(64),
            ..Policy::empty()
        };
        let text = format!(
            "# Heading\n{}\nIdentifier WIDGET_RETRY_COUNT restarts connections.",
            "İK text ".repeat(250)
        );
        let page = Page {
            url: "https://docs.example/nested".into(),
            title: "Widget guide".into(),
            content_hash: crate::common::sha256_hex(&text),
            original_sha256: None,
            chars: text.chars().count(),
            text,
            links: vec![],
            status: 200,
            content_type: "text/plain".into(),
            bytes: 0,
            transfer_bytes: 0,
            fetched_at: crate::common::now_ts(),
            extraction_version: 1,
            policy_revision: policy.revision.clone(),
            etag: None,
            last_modified: None,
            via: None,
        };
        let parts = passages(&page, &policy);
        for part in &parts {
            assert_eq!(part.text, page.text[part.start..part.end]);
        }
        assert_eq!(
            parts.iter().map(|p| &p.id).collect::<Vec<_>>(),
            passages(&page, &policy).iter().map(|p| &p.id).collect::<Vec<_>>()
        );
        let hit = retrieve(
            std::slice::from_ref(&page),
            &policy,
            "WIDGET_RETRY_COUNT",
            Some("docs"),
            3,
        )
        .unwrap();
        assert_eq!(hit.len(), 1);
        assert!(hit[0].text.contains("WIDGET_RETRY_COUNT"));
        // One page may fill the limit: the two-per-page cap spreads hits across
        // pages and has nothing to spread across here. With a second page in
        // the lookup, each is held to two again.
        let sections: String = (0..6)
            .map(|i| {
                format!(
                    "# Section {i}\nfailover drill number {i} covers region {} and rack {}.\n{}\n",
                    i * 7,
                    i * 13,
                    format!("filler{i} ").repeat(180)
                )
            })
            .collect();
        let long = Page {
            url: "https://docs.example/failover".into(),
            content_hash: crate::common::sha256_hex(&sections),
            original_sha256: None,
            chars: sections.chars().count(),
            text: sections,
            ..page.clone()
        };
        let one = retrieve(std::slice::from_ref(&long), &policy, "failover drill", None, 3).unwrap();
        assert_eq!(one.len(), 3, "a single page reaches the limit");
        let other = Page {
            url: "https://docs.example/other".into(),
            ..long.clone()
        };
        let two = retrieve(&[long.clone(), other], &policy, "failover drill", None, 8).unwrap();
        for url in ["https://docs.example/failover", "https://docs.example/other"] {
            assert!(two.iter().filter(|p| p.url == url).count() <= 2, "{url}");
        }
        // A mixed batch must retain independent rankings, empty result slots,
        // query order, limits, and the same complete evidence as separate calls.
        let queries = [
            "WIDGET_RETRY_COUNT",
            ".*",
            "Widget",
            "no_such_identifier",
            "İK",
            "Widget",
        ];
        let pages = std::slice::from_ref(&page);
        for group in [None, Some("docs"), Some("other")] {
            for limit in [0, 1, 3] {
                let separate: Vec<_> = queries
                    .iter()
                    .map(|query| retrieve(pages, &policy, query, group, limit).unwrap())
                    .collect();
                let batch = retrieve_many(pages, &policy, &queries, group, limit).unwrap();
                assert_eq!(
                    serde_json::to_value(batch).unwrap(),
                    serde_json::to_value(separate).unwrap()
                );
            }
        }
        assert!(retrieve_many(pages, &policy, &[], None, 3).unwrap().is_empty());
        let mut revoked = policy.clone();
        revoked.rules.clear();
        assert!(retrieve_many(pages, &revoked, &queries, None, 3)
            .unwrap()
            .iter()
            .all(Vec::is_empty));
        let mut corrupt = page.clone();
        corrupt.text.push_str(" changed after hashing");
        assert!(retrieve_many(&[corrupt], &policy, &queries, None, 3)
            .unwrap()
            .iter()
            .all(Vec::is_empty));
        assert!(retrieve(std::slice::from_ref(&page), &policy, ".*", None, 3)
            .unwrap()
            .is_empty());
        assert!(retrieve(&[page], &policy, "Widget", Some("other"), 3)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn next_chunk_inherits_the_last_heading_of_the_previous_chunk() {
        let policy = Policy {
            version: 1,
            rules: vec![Rule::new("https://docs.example/*", "docs", &[]).unwrap()],
            revision: "a".repeat(64),
            ..Policy::empty()
        };
        // Chunk one holds both headings; chunk two holds only Install text.
        let text = format!(
            "# Overview\n{}\n# Install\n{}",
            "overview words ".repeat(20),
            "install steps ".repeat(150)
        );
        let page = Page {
            url: "https://docs.example/guide".into(),
            title: "Guide".into(),
            content_hash: crate::common::sha256_hex(&text),
            original_sha256: None,
            chars: text.chars().count(),
            text,
            links: vec![],
            status: 200,
            content_type: "text/plain".into(),
            bytes: 0,
            transfer_bytes: 0,
            fetched_at: crate::common::now_ts(),
            extraction_version: 1,
            policy_revision: policy.revision.clone(),
            etag: None,
            last_modified: None,
            via: None,
        };
        let parts = passages(&page, &policy);
        assert!(parts.len() >= 2, "{}", parts.len());
        assert!(parts[0].text.contains("# Install") && !parts[1].text.contains("# "));
        assert_eq!(parts[0].heading, "Overview");
        assert!(parts[1..].iter().all(|p| p.heading == "Install"), "{parts:?}");
    }
}
