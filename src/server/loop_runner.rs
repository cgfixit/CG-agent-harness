//! Server-side `/loop` runner: turns keep running after the browser disconnects.
//!
//! I6: this module lives entirely in `src/server` and reaches the model only
//! through the same [`crate::server::routes::core::chat_inner`] path the
//! console's loop turns use (`loop_turn: true`), with the same guards
//! (`claim_loop_inflight`, `loop_rate_limiter`, `loop_tool_allowlist`).
//! Every lookup, stream and stop is bound to the starting owner, and each turn
//! re-reads that account first, so a detached run never keeps authority its
//! owner has lost.
//! Stop conditions mirror the console's `runLoopTurns`: the configured turn
//! budget, the aggregate completion-token budget, consecutive failures,
//! `GOAL_DONE`, a repeated reply, and web codes that refuse the same way on
//! every later turn. A changed session goal stops the run before its next turn.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::common::auth_store::OwnerLapse;
use crate::common::authz::Capability;
use crate::common::errors::{HarnessError, Result};
use crate::server::config_reload::LoopLimits;
use crate::server::routes::core::{chat_inner, turn_completion, ChatTurn, LoopTurn};
use crate::server::schemas::ChatRequest;

/// Mirror of the console `LOOP_GOAL_REMINDER_CHARS`: the goal restated next to
/// every turn's reply, so a small model cannot lose it behind long history.
const LOOP_GOAL_REMINDER_CHARS: usize = 2000;
/// Mirror of `LOOP_STALL_SIMILARITY`.
const LOOP_STALL_SIMILARITY: f64 = 0.9;
/// Mirror of `LOOP_STALL_MAX_WORDS`.
const LOOP_STALL_MAX_WORDS: usize = 2000;

/// Longest a turn waits for another generation to release the single local
/// model: twice the longest deadline one local call may have, which is the most
/// a web turn can take. `/loop stop` ends the wait at once.
const MODEL_BUSY_WAIT: std::time::Duration =
    std::time::Duration::from_secs(2 * crate::server::model_limits::MAX_TIMEOUT_SEC);
const MODEL_BUSY_POLL: std::time::Duration = std::time::Duration::from_millis(250);
/// Turns in a row that may lose the model between that wait and their own
/// claim before a busy model counts as a failed turn after all.
const MAX_BUSY_RETRIES: u32 = 3;

/// Longest one `LOOP_RATE_LIMIT` refusal is waited out. The shipped window
/// (`api.harness_loop_rate_limit`, 500 s) fits, so a shipped run is always
/// paced; a window configured past this ends the run with the code instead of
/// holding it idle for up to a day.
const RATE_LIMIT_WAIT_CAP: std::time::Duration = std::time::Duration::from_secs(600);
/// Longest pause between two attempts of a failed turn.
const FAILURE_BACKOFF_CAP: std::time::Duration = std::time::Duration::from_secs(300);

/// The pause before a failed turn is attempted again: the cooldown doubled per
/// consecutive failure, at most [`FAILURE_BACKOFF_CAP`]. Two attempts one
/// cooldown apart used to end a run on any model-server restart. A zero
/// cooldown stays zero: the operator asked for no pause.
fn failure_backoff(cooldown_ms: u64, consecutive_failures: u64) -> std::time::Duration {
    let doubled = cooldown_ms.saturating_mul(1u64 << consecutive_failures.min(20));
    std::time::Duration::from_millis(doubled).min(FAILURE_BACKOFF_CAP)
}

/// How long a model-server outage may keep a run's failure streak alive past
/// `loop.max_failures` (#1225): long enough for a model server restart or
/// update and a model reload. At the shipped 2 s cooldown and
/// `max_failures: 5`, the count alone ends the run about a minute into an
/// outage; the doubling backoff fits a sixth attempt in the grace.
const OUTAGE_GRACE: std::time::Duration = std::time::Duration::from_secs(120);

/// The model server could not take the request: it refused or reset the
/// connection, or answered 502–504 while it restarts. That shows on the chat
/// request itself, or first on the Ollama `/api/show` read that precedes every
/// local request (`ollama::refuse_remote_model`), whose refusal then names the
/// same cause. Codes and details only. A timeout, a truncated or malformed
/// reply, every other status and every other model-selection refusal (a remote
/// host, a missing tag) are the turn's own failure and count as before.
fn model_server_outage(error: &crate::server::errors::ApiError) -> bool {
    let unavailable = matches!(error.details["error"].as_str(), Some("ConnectError" | "TransportError"))
        || matches!(error.details["status"].as_u64(), Some(502..=504));
    let show_unreadable = error.code == crate::llm::ollama::MODEL_SELECTION_REJECTED
        && error.details["reason"].as_str() == Some("show_unreadable");
    unavailable && (error.code == crate::llm::openai_chat::LLM_ERROR_CODE || show_unreadable)
}

/// Whether a failed turn ends the run: at `max_failures` consecutive failures,
/// unless the last one is a model-server outage whose streak is younger than
/// [`OUTAGE_GRACE`]. A zero cooldown keeps the plain count: its retries would
/// not pause, so a refused connection would spin for the whole grace.
fn failure_streak_ends_run(
    failures: u64,
    max_failures: u64,
    outage: bool,
    cooldown_ms: u64,
    streak: std::time::Duration,
) -> bool {
    failures >= max_failures && !(outage && cooldown_ms > 0 && streak < OUTAGE_GRACE)
}

/// Why [`wait_for_model`] gave up.
enum BusyWait {
    Stopped,
    TimedOut,
}

/// Waits while another generation holds the model: the operator's own chat
/// turn, a memory consolidation, the tuning sample. A loop turn that found the
/// model busy used to fail with `CHAT_BUSY`, and `loop.max_failures` of those in
/// a row aborted an unattended run.
async fn wait_for_model(
    state: &crate::server::state::AppState,
    cancel: &CancellationToken,
    limit: std::time::Duration,
    run_id: &str,
) -> std::result::Result<(), BusyWait> {
    let started = tokio::time::Instant::now();
    let mut previous = "";
    loop {
        let holder = state.generation_gate.busy_owner();
        // Only the reason category is visible to the run owner. A holder can
        // identify another session and must never appear in the status or SSE.
        let reason = match holder.as_deref() {
            None => "",
            Some(super::model_limits::TUNE_OWNER) => {
                "Waiting for model speed measurement. This run will continue automatically."
            }
            _ => "Waiting for the local model to become available. This run will continue automatically.",
        };
        if reason != previous {
            let mut runs = state.loops.runs.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(entry) = runs.get_mut(run_id) {
                entry.run.reason = reason.to_owned();
                let _ = entry.events.send(json!({"type":"state","run": entry.run}));
            }
            previous = reason;
        }
        if holder.is_none() {
            return Ok(());
        }
        if started.elapsed() >= limit {
            return Err(BusyWait::TimedOut);
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(BusyWait::Stopped),
            _ = tokio::time::sleep(MODEL_BUSY_POLL) => {}
        }
    }
}

/// Web tool codes that refuse the same way on every later turn (console
/// `LOOP_BLOCKING_WEB_CODES`). Only these stop an unattended run.
pub const LOOP_BLOCKING_WEB_CODES: [&str; 5] = [
    "WEB_ALLOWLIST_EMPTY",
    "WEB_GOOGLE_PERMISSION",
    "WEB_TOOL_DENIED",
    "WEB_POLICY_UNAVAILABLE",
    "WEB_DISABLED",
];

/// The console `loopBlockingWebCode` port: blocking codes stop a run; one
/// read's failure does not. Returns the blocking code, or `WEB_TOKEN_BUDGET`
/// when a whole round was refused and nothing succeeded.
pub fn loop_blocking_web_code(events: &[Value]) -> Option<String> {
    let failed: Vec<&Value> = events
        .iter()
        .filter(|e| e.get("ok") == Some(&Value::Bool(false)))
        .collect();
    if failed.is_empty() {
        return None;
    }
    for event in &failed {
        if let Some(code) = event.get("code").and_then(|c| c.as_str()) {
            if LOOP_BLOCKING_WEB_CODES.contains(&code) {
                return Some(code.to_string());
            }
        }
    }
    if !events.iter().any(|e| e.get("ok") == Some(&Value::Bool(true)))
        && failed.iter().all(|e| {
            e.get("code").and_then(|c| c.as_str()) == Some("WEB_TOKEN_BUDGET")
                && e.get("tool").and_then(|t| t.as_str()) == Some("web")
        })
    {
        return Some("WEB_TOKEN_BUDGET".to_string());
    }
    None
}

/// Turns on which every web read failed or the model gave no answer after its
/// web calls, after this turn (console mirror).
/// `WEB_SEARCH_COOLDOWN` and `WEB_SEARCH_PACED` are deliberate pauses the model
/// was told not to retry: a turn whose only failures are those pauses neither
/// counts nor resets the streak.
pub fn next_tool_failures(previous: u64, events: &[Value]) -> u64 {
    let failed: Vec<&Value> = events
        .iter()
        .filter(|e| e.get("ok") == Some(&Value::Bool(false)))
        .collect();
    // WEB_FINAL_EMPTY: the model wrote no answer and the harness wrote the reply.
    // That turn counts even though a read succeeded on it.
    if failed
        .iter()
        .any(|e| e.get("code").and_then(Value::as_str) == Some("WEB_FINAL_EMPTY"))
    {
        previous + 1
    } else if failed.is_empty() || events.iter().any(|e| e.get("ok") == Some(&Value::Bool(true))) {
        0
    } else if failed.iter().all(|e| {
        matches!(
            e.get("code").and_then(Value::as_str),
            Some("WEB_SEARCH_COOLDOWN" | "WEB_SEARCH_PACED" | "WEB_RUN_BUDGET")
        )
    }) {
        previous
    } else {
        previous + 1
    }
}

/// Console `loopWords` port: lowercase words with punctuation dropped.
fn loop_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in text.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() || ch == '_' {
            current.push(ch);
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// Console `repliesNearlyRepeat` port: 2·LCS/(|a|+|b|) over words, at least
/// [`LOOP_STALL_SIMILARITY`], bounded to the first [`LOOP_STALL_MAX_WORDS`]
/// words of each reply.
pub fn replies_nearly_repeat(previous: &str, next: &str) -> bool {
    let a: Vec<String> = loop_words(previous).into_iter().take(LOOP_STALL_MAX_WORDS).collect();
    let b: Vec<String> = loop_words(next).into_iter().take(LOOP_STALL_MAX_WORDS).collect();
    if a.is_empty() || b.is_empty() {
        return previous.trim() == next.trim();
    }
    if a == b {
        return true;
    }
    if a.len() < 12 || b.len() < 12 {
        return false;
    }
    let mut row = vec![0usize; b.len() + 1];
    let mut prev = vec![0usize; b.len() + 1];
    for aw in &a {
        std::mem::swap(&mut row, &mut prev);
        row[0] = 0;
        for (j, bw) in b.iter().enumerate() {
            row[j + 1] = if aw == bw { prev[j] + 1 } else { prev[j + 1].max(row[j]) };
        }
    }
    2.0 * row[b.len()] as f64 / (a.len() + b.len()) as f64 >= LOOP_STALL_SIMILARITY
}

/// The step a loop turn asks for; the run's last budgeted turn asks for the
/// best answer so far instead, so a counted `/loop` ends on an answer rather
/// than on an intermediate step. Console `loopTurnPrompt` sends the same text.
pub const LOOP_NEXT_STEP: &str =
    "Do the next concrete step toward this goal; do not repeat or re-summarize earlier replies.";
pub const LOOP_FINAL_STEP: &str = "This is the run's last turn: give your best complete answer to the goal from what earlier turns found, and name anything still unverified.";

/// One loop turn's instruction (console `loopTurnPrompt`). `total` is `None`
/// for an unlimited run. The goal reminder is code-point bounded so a cut
/// surrogate pair can never reach JSON.
pub fn loop_turn_prompt(turn: u64, total: Option<u64>, goal: &str) -> String {
    let collapsed: String = goal.split_whitespace().collect::<Vec<_>>().join(" ");
    let reminder: String = collapsed.chars().take(LOOP_GOAL_REMINDER_CHARS).collect();
    let total_label = total.map(|n| n.to_string()).unwrap_or_else(|| "unlimited".to_string());
    let step = if total == Some(turn) {
        LOOP_FINAL_STEP
    } else {
        LOOP_NEXT_STEP
    };
    format!(
        "Loop turn {turn} of {total_label}. Session goal: {reminder}\n\
         Follow every constraint in the full stored goal in system context. {step} \
         Complete only harness turn {turn}; tool calls and evidence digests do not advance the turn. Do not simulate later turns. \
         Be concise. If the goal is fully satisfied, give a short summary and end with GOAL_DONE on its own line. \
         Stay in this chat; do not request a real-repo write."
    )
}

/// What the session stores for one server-run loop turn. The model receives
/// [`loop_turn_prompt`]; storing that too put the goal reminder (up to 2000
/// characters, already in the system prompt) into the history once per turn,
/// where it was sent again on every later turn and took half of what the
/// compaction summarizer read.
pub fn loop_turn_stored(turn: u64, total: Option<u64>) -> String {
    let total_label = total.map(|n| n.to_string()).unwrap_or_else(|| "unlimited".to_string());
    format!("Loop turn {turn} of {total_label}.")
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LoopRunState {
    Running,
    Stopped,
    Failed,
    Done,
}

impl LoopRunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
            Self::Done => "done",
        }
    }

    pub fn terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct LoopStats {
    pub turns_completed: u64,
    pub total_completion_tokens: u64,
    pub consecutive_failures: u64,
    pub tool_failures: u64,
    pub last_reply_preview: String,
}

/// The reason a record left `running` by an earlier process gets at startup.
pub const LOOP_RESTART_REASON: &str = "server restarted; loops do not resume";

/// One server-side `/loop` run. Persisted to `$CGAGENTHARNESS_HOME/loops/<run_id>.json`
/// after every turn so a run's progress survives a restart (a running run does
/// not resume; the file is the operator's record, and startup marks one an
/// earlier process left `running` as `failed`).
#[derive(Debug, Clone, Serialize)]
pub struct LoopRun {
    pub run_id: String,
    pub session_id: String,
    pub goal: String,
    pub web_mode: String,
    pub config: LoopLimits,
    pub state: LoopRunState,
    pub reason: String,
    pub stats: LoopStats,
}

struct LoopEntry {
    run: LoopRun,
    cancel: CancellationToken,
    /// Per-turn progress; every SSE subscriber gets its own receiver.
    events: tokio::sync::broadcast::Sender<Value>,
    /// The session owner that started the run (`local` without accounts).
    /// Every lookup, stream and stop is bound to it; a foreign run reads as
    /// not found.
    owner: String,
    /// The account that started the run; its turns carry its owner context
    /// after [`current_authority`] re-reads it before each turn.
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    web_evidence: super::chat_web::evidence::RunEvidence,
    /// Web tool calls this run has made against `web.run_limits` (#772 D4),
    /// charged before each call runs, so a turn that errors keeps them.
    web_spend: super::web_run_budget::RunSpend,
    /// Reason for the single tools-off final turn, if requested.
    web_synthesis: Option<WebSynthesis>,
    revision_budget: Option<Arc<super::chat_web::revision_budget::Budget>>,
}

#[derive(Clone, Copy)]
enum WebSynthesis {
    Budget(super::web_run_budget::Attempt),
    ReportedDone,
    CompletionReserve,
}

impl std::fmt::Display for WebSynthesis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Budget(limit) => write!(f, "web budget spent (web.run_limits.{})", limit.label()),
            Self::CompletionReserve => f.write_str("remaining completion tokens reserved for final revision synthesis"),
            Self::ReportedDone => f.write_str("model reported GOAL_DONE (unverified)"),
        }
    }
}

/// The most browser loops whose receipts are kept; the oldest goes first.
const MAX_BROWSER_LOOPS: usize = 32;

/// What a browser `/loop` carries between its turns (#1548). The browser owns
/// the turns; this holds only the receipts, one entry per session.
struct BrowserLoop {
    /// Server-made, so a late save after this entry ended finds nothing.
    slot: String,
    loop_id: String,
    owner: String,
    sign_ins: Option<u64>,
    session_id: String,
    goal: String,
    web_evidence: super::chat_web::evidence::RunEvidence,
}

/// Active and recently finished runs, plus the persistence directory.
pub struct LoopManager {
    runs: Mutex<HashMap<String, LoopEntry>>,
    /// Least recently used first.
    browser_loops: Mutex<Vec<BrowserLoop>>,
    /// Sessions whose start is between its refusals and `start`: a goal is
    /// saved in that window, so a second start must be refused before it saves
    /// its own (which would end the first run with `LOOP_GOAL_CHANGED`).
    starting: Mutex<std::collections::HashSet<String>>,
    dir: PathBuf,
}

/// A session's claim on its next start, from `LoopManager::reserve`. Dropped
/// on any refusal, or once `start` has registered the run.
pub struct StartReservation<'a> {
    manager: &'a LoopManager,
    session_id: String,
}

impl Drop for StartReservation<'_> {
    fn drop(&mut self) {
        self.manager
            .starting
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.session_id);
    }
}

impl LoopEntry {
    fn synthesis(&self) -> Option<WebSynthesis> {
        self.web_synthesis.or_else(|| {
            self.revision_budget
                .as_ref()
                .filter(|b| b.collection_spent())
                .map(|_| WebSynthesis::CompletionReserve)
        })
    }
}

impl LoopManager {
    pub(crate) fn revision_budget(
        &self,
        owner: &str,
        run_id: &str,
        goal: &str,
        reply_cap: u64,
    ) -> Result<Option<Arc<super::chat_web::revision_budget::Budget>>> {
        let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        let entry = runs
            .get_mut(run_id)
            .filter(|e| e.owner == owner && e.run.goal == goal && !e.run.state.terminal() && !e.cancel.is_cancelled())
            .ok_or_else(|| HarnessError::new("WEB_CANCELLED", "this revision run has ended"))?;
        let total = entry.run.config.max_total_completion_tokens;
        if total == 0 {
            return Ok(None);
        }
        let remaining = total.saturating_sub(entry.run.stats.total_completion_tokens);
        Ok(Some(
            entry
                .revision_budget
                .get_or_insert_with(|| Arc::new(super::chat_web::revision_budget::Budget::new(remaining, reply_cap)))
                .clone(),
        ))
    }

    /// The slot for a browser loop's next turn. Another loop, sign-in, owner
    /// or goal on the session replaces it with an empty one.
    pub(crate) fn browser_loop(
        &self,
        owner: &str,
        sign_ins: Option<u64>,
        session_id: &str,
        loop_id: &str,
        goal: &str,
    ) -> String {
        let mut loops = self.browser_loops.lock().unwrap_or_else(|p| p.into_inner());
        let entry = loops
            .iter()
            .position(|e| e.session_id == session_id)
            .map(|index| loops.remove(index))
            .filter(|e| e.owner == owner && e.sign_ins == sign_ins && e.loop_id == loop_id && e.goal == goal)
            .unwrap_or_else(|| BrowserLoop {
                slot: crate::common::random_hex(16),
                loop_id: loop_id.to_owned(),
                owner: owner.to_owned(),
                sign_ins,
                session_id: session_id.to_owned(),
                goal: goal.to_owned(),
                web_evidence: Default::default(),
            });
        if loops.len() >= MAX_BROWSER_LOOPS {
            loops.remove(0);
        }
        let slot = entry.slot.clone();
        loops.push(entry);
        slot
    }

    /// `/loop stop`, STOP and sign-out end the owner's browser loops here, so
    /// a request that still names one starts empty.
    pub(crate) fn forget_browser_loops(&self, owner: &str) {
        self.browser_loops
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|e| e.owner != owner);
    }

    /// `id` is a server run's id or a browser loop's slot.
    pub(crate) fn web_evidence(&self, owner: &str, id: &str, goal: &str) -> super::chat_web::evidence::RunEvidence {
        if let Some(entry) = self
            .browser_loops
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|e| e.slot == id)
        {
            return entry.web_evidence.clone();
        }
        self.runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .filter(|e| e.owner == owner && e.run.goal == goal && !e.run.state.terminal() && !e.cancel.is_cancelled())
            .map(|e| e.web_evidence.clone())
            .unwrap_or_default()
    }

    /// Charge one web tool call to a live run's `web.run_limits` (#772 D4).
    /// A run that is not live (another owner's, ended, cancelled or on another
    /// goal) dispatches nothing.
    pub(crate) fn charge_web_attempt(
        &self,
        owner: &str,
        run_id: &str,
        goal: &str,
        attempt: super::web_run_budget::Attempt,
        limits: super::web_run_budget::RunLimits,
    ) -> Result<super::web_run_budget::RunSpend> {
        let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        let entry = runs
            .get_mut(run_id)
            .filter(|e| e.owner == owner && e.run.goal == goal && !e.run.state.terminal() && !e.cancel.is_cancelled())
            .ok_or_else(|| HarnessError::new("WEB_CANCELLED", "this loop run has ended; nothing more is read"))?;
        let charged = entry.web_spend.charge(attempt, limits);
        if entry.web_spend.is_spent(attempt, limits) {
            entry.web_synthesis.get_or_insert(WebSynthesis::Budget(attempt));
        }
        charged.map(|()| entry.web_spend)
    }

    fn pending_web_synthesis(&self, run_id: &str) -> Option<WebSynthesis> {
        self.runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(run_id)?
            .synthesis()
    }

    fn request_revision_synthesis(&self, run_id: &str) -> bool {
        let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = runs.get_mut(run_id) else {
            return false;
        };
        if entry.web_evidence.has_revision_passages(&entry.run.goal) {
            entry.web_synthesis = Some(WebSynthesis::ReportedDone);
            return true;
        }
        false
    }

    pub(crate) fn save_web_evidence(
        &self,
        owner: &str,
        id: &str,
        goal: &str,
        evidence: super::chat_web::evidence::RunEvidence,
    ) {
        if let Some(entry) = self
            .browser_loops
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter_mut()
            .find(|e| e.slot == id)
        {
            entry.web_evidence = evidence.receipts_only();
            return;
        }
        if let Some(entry) = self
            .runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_mut(id)
            .filter(|e| e.owner == owner && e.run.goal == goal && !e.run.state.terminal() && !e.cancel.is_cancelled())
        {
            entry.web_evidence = evidence;
        }
    }
    pub fn new(home: &std::path::Path) -> Self {
        let dir = home.join("loops");
        let tightened = make_records_owner_only(&dir);
        if tightened > 0 {
            tracing::info!(
                tightened,
                "loop run records written before they were owner-only are now 0600"
            );
        }
        let ended = fail_records_left_running(&dir);
        if ended > 0 {
            tracing::info!(
                ended,
                "loop run records an earlier process left running now read failed"
            );
        }
        Self {
            runs: Mutex::new(HashMap::new()),
            browser_loops: Mutex::new(Vec::new()),
            starting: Mutex::new(Default::default()),
            dir,
        }
    }

    /// Claim `session_id`'s next start before anything is saved for it.
    /// Refused with `LOOP_IN_FLIGHT` while the session has a live run or
    /// another start holds its claim. `starting` is taken before `runs`, and
    /// nothing takes them in the other order.
    pub fn reserve(&self, session_id: &str) -> Result<StartReservation<'_>> {
        let mut starting = self.starting.lock().unwrap_or_else(|p| p.into_inner());
        let live = self
            .runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .any(|e| e.run.session_id == session_id && !e.run.state.terminal());
        if live || !starting.insert(session_id.to_string()) {
            return Err(HarnessError::new(
                "LOOP_IN_FLIGHT",
                "a loop run is already active for this session",
            ));
        }
        Ok(StartReservation {
            manager: self,
            session_id: session_id.to_string(),
        })
    }

    /// The owner's live (non-terminal) run for `session_id`, when one exists.
    /// A console that reopens the session uses it to reattach.
    pub fn active_for_session(&self, owner: &str, session_id: &str) -> Option<LoopRun> {
        let runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        runs.values()
            .find(|entry| entry.owner == owner && entry.run.session_id == session_id && !entry.run.state.terminal())
            .map(|entry| entry.run.clone())
    }

    pub fn get(&self, owner: &str, run_id: &str) -> Option<LoopRun> {
        self.runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(run_id)
            .filter(|entry| entry.owner == owner)
            .map(|entry| entry.run.clone())
    }

    /// Record `run` as live and spawn its turn task. Fails when a live run for
    /// the same session already exists (`LOOP_IN_FLIGHT` semantics).
    pub fn start(
        &self,
        state: Arc<crate::server::state::AppState>,
        run: LoopRun,
        owner: String,
        user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
    ) -> Result<LoopRun> {
        let (events, _) = tokio::sync::broadcast::channel(64);
        let entry = LoopEntry {
            run: run.clone(),
            cancel: CancellationToken::new(),
            events,
            owner,
            user,
            web_evidence: Default::default(),
            web_spend: Default::default(),
            web_synthesis: None,
            revision_budget: None,
        };
        let cancel = entry.cancel.clone();
        let sender = entry.events.clone();
        let run_id = run.run_id.clone();
        {
            let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
            // Checked under the write lock so two racing starts cannot both win.
            if runs
                .values()
                .any(|e| e.run.session_id == run.session_id && !e.run.state.terminal())
            {
                return Err(HarnessError::new(
                    "LOOP_IN_FLIGHT",
                    "a loop run is already active for this session",
                ));
            }
            // A session keeps only its newest run in memory, so the map is
            // bounded by sessions rather than growing with every run; a
            // finished run's record stays in loops/<run_id>.json.
            runs.retain(|_, e| e.run.session_id != run.session_id);
            runs.insert(run_id.clone(), entry);
        }
        let dir = self.dir.clone();
        tokio::spawn(async move {
            run_turns(state, run_id, cancel, sender, dir).await;
        });
        Ok(run)
    }

    /// Ask the turn task to stop; it records `Stopped` and emits the terminal event.
    pub fn stop(&self, owner: &str, run_id: &str) -> Option<LoopRun> {
        let runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        let entry = runs.get(run_id).filter(|entry| entry.owner == owner)?;
        entry.cancel.cancel();
        Some(entry.run.clone())
    }

    /// The owner's run snapshot and a receiver for its later events, taken
    /// under one lock so no event falls between them.
    pub fn subscribe(&self, owner: &str, run_id: &str) -> Option<(LoopRun, tokio::sync::broadcast::Receiver<Value>)> {
        self.runs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(run_id)
            .filter(|entry| entry.owner == owner)
            .map(|entry| (entry.run.clone(), entry.events.subscribe()))
    }
}

/// Re-read the starting account before a turn: a detached run never keeps
/// more authority than its owner holds now. The account must still exist with
/// the same id, be enabled, need no password change, and hold a role that may
/// start a loop (`operator` or `admin`). Without accounts there is nothing to
/// revoke.
fn current_authority(
    state: &crate::server::state::AppState,
    user: Option<axum::Extension<crate::common::auth_store::UserSummary>>,
) -> std::result::Result<Option<axum::Extension<crate::common::auth_store::UserSummary>>, String> {
    let (Some(auth), Some(started)) = (state.auth.as_ref(), user.as_ref()) else {
        return Ok(user);
    };
    let Some(current) = auth.get_user(&started.username) else {
        return Err("the account that started this loop no longer exists".into());
    };
    if current.user_id != started.user_id {
        return Err("the account that started this loop no longer exists".into());
    }
    // Loop turns continue the full local surface; the auditor role holds no
    // own-data grant, so the capability check is the role check (#965).
    match current.lapse(Capability::OwnData) {
        None => Ok(Some(axum::Extension(current))),
        Some(OwnerLapse::Disabled) => Err("the account that started this loop was disabled".into()),
        Some(OwnerLapse::MustChangePassword) => {
            Err("the account that started this loop must change its password".into())
        }
        Some(OwnerLapse::Role(role)) => Err(format!(
            "the account that started this loop now has role {role} and cannot run loop turns"
        )),
        Some(OwnerLapse::Missing) => Err("the account that started this loop no longer exists".into()),
    }
}

/// Write the run record on the blocking pool and wait for it: the turn task
/// awaits each write, so records land in order and never share the temp file.
async fn persist(dir: &std::path::Path, run: &LoopRun) {
    let (dir, run) = (dir.to_path_buf(), run.clone());
    crate::server::routes::structured_memory::off_worker(move || persist_blocking(&dir, &run)).await
}

/// Records written before loop records were owner-only (0644 in a 0755
/// `loops/` under the usual umask) are tightened once at startup: `loops/` to
/// 0700 and each regular file in it to 0600. A `loops/` that is a symlink is
/// left alone, as is every entry that is not a regular file (no link is
/// followed). Returns how many files changed. Unix only, as the modes are.
fn make_records_owner_only(dir: &std::path::Path) -> usize {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return 0;
        };
        if !meta.is_dir() {
            return 0;
        }
        if meta.permissions().mode() & 0o077 != 0 {
            if let Err(e) = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)) {
                tracing::warn!(error = %e, "loop run persistence directory could not be made owner-only");
            }
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        let mut tightened = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_file() || meta.permissions().mode() & 0o077 == 0 {
                continue;
            }
            match std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
                Ok(()) => tightened += 1,
                Err(e) => tracing::warn!(error = %e, "a loop run record could not be made owner-only"),
            }
        }
        tightened
    }
}

/// Runs live in this process's memory, and the server holds the home lock
/// before it builds a `LoopManager`, so a record that still reads `running`
/// here belongs to a process that has exited. It is rewritten `failed` with
/// [`LOOP_RESTART_REASON`], keeping any reason it had as `last:`. Returns how
/// many records changed.
fn fail_records_left_running(dir: &std::path::Path) -> usize {
    // A record is a few KiB (goals stop at 2,000 characters); a larger file is
    // not one a loop run wrote.
    const RECORD_MAX_BYTES: u64 = 1 << 20;
    if !std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut ended = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() <= RECORD_MAX_BYTES) {
            continue;
        }
        let Some(mut record) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            continue;
        };
        if record["state"] != LoopRunState::Running.as_str() {
            continue;
        }
        let reason = match record["reason"].as_str().unwrap_or_default() {
            "" => LOOP_RESTART_REASON.to_string(),
            last => format!("{LOOP_RESTART_REASON} (last: {last})"),
        };
        record["state"] = json!(LoopRunState::Failed.as_str());
        record["reason"] = json!(reason);
        let Ok(text) = serde_json::to_string_pretty(&record) else {
            continue;
        };
        match crate::common::atomic::write_atomic(&path, text.as_bytes(), Some(0o600)) {
            Ok(()) => ended += 1,
            Err(e) => tracing::warn!(error = %e.message, "a loop run record left running could not be marked failed"),
        }
    }
    ended
}

fn persist_blocking(dir: &std::path::Path, run: &LoopRun) {
    if let Err(e) = std::fs::create_dir_all(dir) {
        tracing::warn!(error = %e, "loop run persistence directory could not be created");
        return;
    }
    // The record carries the goal and a reply preview, which can hold pasted
    // secrets: owner-only, as session files are (`sessions.rs` pins 0600).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)) {
            tracing::warn!(error = %e, "loop run persistence directory could not be made owner-only");
        }
    }
    let path = dir.join(format!("{}.json", run.run_id));
    let Ok(text) = serde_json::to_string_pretty(run) else {
        return;
    };
    // A torn write must never leave a run file the operator cannot read.
    if let Err(e) = crate::common::atomic::write_atomic(&path, text.as_bytes(), Some(0o600)) {
        tracing::warn!(error = %e.message, "loop run record could not be written");
    }
}

/// A stop requested while a turn ran is recorded once that turn ends, even when
/// its reply would otherwise end the run as `Done` (`GOAL_DONE`, a stall): the
/// operator stopped it, the model did not finish it (#772). Failures keep their reason.
fn stop_over_done(terminal: Option<(LoopRunState, String)>, cancelled: bool) -> Option<(LoopRunState, String)> {
    match terminal {
        Some((LoopRunState::Done, _)) if cancelled => Some((LoopRunState::Stopped, "stopped by operator".into())),
        other => other,
    }
}

async fn run_turns(
    state: Arc<crate::server::state::AppState>,
    run_id: String,
    cancel: CancellationToken,
    events: tokio::sync::broadcast::Sender<Value>,
    dir: PathBuf,
) {
    let peer: SocketAddr = SocketAddr::from(([127, 0, 0, 1], 0));
    let mut last_reply: Option<String> = None;
    let mut busy_retries: u32 = 0;
    // When the current run of consecutive failures began (#1225 outage grace).
    let mut failure_streak_started: Option<tokio::time::Instant> = None;
    let (run, final_state, reason) = loop {
        let (mut run, user, synthesis, revision_started) = {
            let runs = state.loops.runs.lock().unwrap_or_else(|p| p.into_inner());
            let Some(entry) = runs.get(&run_id) else { return };
            (
                entry.run.clone(),
                entry.user.clone(),
                entry.synthesis(),
                entry.revision_budget.is_some(),
            )
        };
        if cancel.is_cancelled() {
            break (run, LoopRunState::Stopped, "stopped by operator".into());
        }
        if run.config.max_turns > 0 && run.stats.turns_completed >= run.config.max_turns {
            let reason = match synthesis {
                Some(limit) => format!("{limit}; loop turn limit reached before synthesis"),
                None => format!("loop budget exhausted ({} turn(s))", run.stats.turns_completed),
            };
            break (run, LoopRunState::Done, reason);
        }
        if run.config.max_total_completion_tokens > 0
            && run.stats.total_completion_tokens >= run.config.max_total_completion_tokens
        {
            let mut reason = format!(
                "loop aggregate token budget exhausted ({} total completion tokens)",
                run.stats.total_completion_tokens
            );
            if let Some(limit) = synthesis {
                reason = format!("{limit}; {reason} before synthesis");
            }
            break (run, LoopRunState::Done, reason);
        }
        match wait_for_model(&state, &cancel, MODEL_BUSY_WAIT, &run_id).await {
            Ok(()) => {}
            Err(BusyWait::Stopped) => {
                break (run, LoopRunState::Stopped, "stopped by operator".into());
            }
            Err(BusyWait::TimedOut) => {
                let reason = format!(
                    "loop aborted — the local model stayed busy for {} minutes",
                    MODEL_BUSY_WAIT.as_secs() / 60
                );
                break (run, LoopRunState::Failed, reason);
            }
        }
        // After the wait, never before it: the wait can last as long as a
        // background model job, and an account disabled or demoted meanwhile
        // must not get the turn that was queued for it, read from the account
        // store's committed state. The revocation count is read first: a role or
        // password change landing after it is caught when the turn writes,
        // which withholds that turn's reply.
        let checked = {
            let sign_ins = match (state.auth.as_ref(), user.as_ref()) {
                (Some(auth), Some(user)) => Some(auth.sign_in_revocations(&user.username)),
                _ => None,
            };
            current_authority(&state, user).map(|user| (user, sign_ins))
        };
        let (user, sign_ins) = match checked {
            Ok(checked) => checked,
            Err(reason) => {
                break (run, LoopRunState::Failed, format!("loop aborted — {reason}"));
            }
        };
        // The turn this pass runs: a failed or busy-retried turn is attempted
        // again under the same number, as the console's loop does ("retrying
        // this turn"), so the budget's last turn is the one that gets
        // LOOP_FINAL_STEP even after an isolated failure.
        let turn = run.stats.turns_completed + 1;
        let total = (run.config.max_turns > 0).then_some(run.config.max_turns);
        let mut framed = loop_turn_prompt(turn, total, &run.goal);
        if let Some(limit) = synthesis {
            framed.push_str(&format!(
                "\n{limit}; this is the final turn. No web tools are available. Give the final answer from the authorized evidence already read, cite its sources, and state any remaining gaps.",
            ));
        }
        let req = ChatRequest {
            message: framed.clone(),
            session_id: Some(run.session_id.clone()),
            model: None,
            loop_turn: true,
            loop_id: None,
            selected_facts: None,
            retrieve: false,
            retrieve_query: None,
            attachment_ids: Vec::new(),
            stored_message: Some(loop_turn_stored(turn, total)),
        };
        let loop_turn = LoopTurn {
            goal: &run.goal,
            sign_ins,
            web_synthesis: synthesis.is_some(),
            revision_started,
            revision_completion_cap: matches!(
                synthesis,
                Some(WebSynthesis::ReportedDone | WebSynthesis::CompletionReserve)
            )
            .then(|| {
                if run.config.max_total_completion_tokens == 0 {
                    u64::MAX
                } else {
                    run.config
                        .max_total_completion_tokens
                        .saturating_sub(run.stats.total_completion_tokens)
                }
            }),
            stop: &cancel,
        };
        let result = chat_inner(state.clone(), peer, user, req, None, ChatTurn::Loop(loop_turn)).await;
        run.stats.total_completion_tokens = run
            .stats
            .total_completion_tokens
            .saturating_add(turn_completion(&result));
        let web_spent = state.loops.pending_web_synthesis(&run_id);
        let mut terminal: Option<(LoopRunState, String)> = None;
        // What a pass that does not end the run waits before the next one, and
        // what it tells a watching console.
        let mut pause = std::time::Duration::from_millis(run.config.cooldown_ms);
        let mut progress = json!({"type": "turn"});
        match result {
            Ok(axum::Json(value)) => {
                let reply = value["reply"].as_str().unwrap_or_default().to_string();
                // The turn's own prompt and reply, so a watching console renders
                // the transcript as the browser-driven loop does. Subscribers
                // are bound to the run's owner (see LoopManager::subscribe).
                let _ = events.send(json!({
                    "type": "exchange",
                    "prompt": framed,
                    "reply": reply,
                    "historical_source_note": value["historical_source_note"],
                    "model": value["model"],
                    "usage": value["usage"],
                    "tally": value["tally"],
                    "web_tools": value["web_tools"],
                    "structured_facts": value["structured_facts"],
                }));
                let web_events: Vec<Value> = value["web_tools"].as_array().cloned().unwrap_or_default();
                busy_retries = 0;
                run.stats.turns_completed += 1;
                run.stats.consecutive_failures = 0;
                failure_streak_started = None;
                // A retried turn's note (failed, paced) ends with the retry.
                run.reason.clear();
                run.stats.last_reply_preview = reply.chars().take(200).collect();
                run.stats.tool_failures = next_tool_failures(run.stats.tool_failures, &web_events);
                if let Some(limit) = synthesis {
                    let reason = match limit {
                        WebSynthesis::Budget(_) | WebSynthesis::CompletionReserve => limit.to_string(),
                        WebSynthesis::ReportedDone => format!("{limit}; final revision synthesis returned"),
                    };
                    terminal = Some((LoopRunState::Done, reason));
                } else if let Some(blocking) = loop_blocking_web_code(&web_events) {
                    terminal = Some((
                        LoopRunState::Done,
                        format!("loop stopped — {blocking}; the same refusal repeats on every later turn"),
                    ));
                } else if web_spent.is_none() && run.stats.tool_failures >= run.config.max_failures {
                    terminal = Some((
                        LoopRunState::Done,
                        format!(
                            "loop stopped — web reads failed or the model gave no answer on {} turns in a row",
                            run.config.max_failures
                        ),
                    ));
                } else if web_spent.is_none() && crate::server::routes::core::reply_has_goal_done(&reply) {
                    if !state.web.limits.typed_selection || !state.loops.request_revision_synthesis(&run_id) {
                        terminal = Some((
                            LoopRunState::Done,
                            "model reported GOAL_DONE (unverified) — loop stopped".into(),
                        ));
                    }
                } else if web_spent.is_none() && last_reply.as_deref().is_some_and(|p| replies_nearly_repeat(p, &reply))
                {
                    terminal = Some((
                        LoopRunState::Done,
                        "loop stopped — model repeated the previous reply (stall)".into(),
                    ));
                } else {
                    last_reply = Some(reply);
                }
            }
            Err(error) if error.code == "LOOP_GOAL_CHANGED" => {
                terminal = Some((LoopRunState::Stopped, error.message));
            }
            // `/loop stop` ended this turn through the run's own token (#1225).
            // The operator stopped it, so it is not a failed turn; what it had
            // generated still counts. A turn that failed some other way while
            // the stop arrived keeps its failure, below.
            Err(error) if cancel.is_cancelled() && error.code == "WEB_CANCELLED" => {
                terminal = Some((LoopRunState::Stopped, "stopped by operator".into()));
            }
            // Another generation took the model between the wait above and
            // this turn's own claim. Nothing was sent: the turn is not failed
            // and not counted, and the next pass waits again.
            Err(error) if error.code == "CHAT_BUSY" && busy_retries < MAX_BUSY_RETRIES => {
                busy_retries += 1;
            }
            // The loop limiter refused the turn before anything was claimed or
            // sent. It paces every loop turn from this machine; it is not a
            // failure. The turn is attempted again under the same number once
            // the window allows, as the console's own loop does (#1225): a run
            // of fast turns used to end here once `loop.max_failures` refusals
            // came in a row.
            Err(error) if error.code == "LOOP_RATE_LIMIT" => {
                let wait =
                    std::time::Duration::from_secs(error.details["retry_after_sec"].as_u64().unwrap_or(1).max(1));
                if wait > RATE_LIMIT_WAIT_CAP {
                    terminal = Some((
                        LoopRunState::Failed,
                        format!(
                            "loop aborted — LOOP_RATE_LIMIT asks for a {} s wait; a run waits at most {} s (api.harness_loop_rate_limit)",
                            wait.as_secs(),
                            RATE_LIMIT_WAIT_CAP.as_secs()
                        ),
                    ));
                } else {
                    run.reason = format!(
                        "turn {turn} is paced by the loop rate limit; retrying in {} s",
                        wait.as_secs()
                    );
                    pause = pause.max(wait);
                    progress = json!({"type": "paced", "wait_sec": wait.as_secs()});
                }
            }
            Err(error) => {
                busy_retries = 0;
                run.stats.consecutive_failures += 1;
                let streak = failure_streak_started
                    .get_or_insert_with(tokio::time::Instant::now)
                    .elapsed();
                run.reason = format!("turn {turn} failed: {} ({})", error.code, error.message);
                if error.code == "WEB_REVISION_USAGE" {
                    terminal = Some((LoopRunState::Failed, run.reason.clone()));
                } else if let Some(limit) = synthesis {
                    terminal = Some((
                        LoopRunState::Failed,
                        format!("{limit}; final synthesis failed ({})", error.code),
                    ));
                } else if web_spent.is_none()
                    && failure_streak_ends_run(
                        run.stats.consecutive_failures,
                        run.config.max_failures,
                        model_server_outage(&error),
                        run.config.cooldown_ms,
                        streak,
                    )
                {
                    // The code the last attempt ended with: the record and the
                    // `loop_run_finished` audit line say why, not only how often.
                    terminal = Some((
                        LoopRunState::Failed,
                        format!(
                            "loop aborted — {} consecutive chat failures (last: {} on turn {turn})",
                            run.stats.consecutive_failures, error.code
                        ),
                    ));
                } else if web_spent.is_none() {
                    pause = failure_backoff(run.config.cooldown_ms, run.stats.consecutive_failures);
                }
            }
        }
        let terminal = stop_over_done(terminal, cancel.is_cancelled());
        let Some((final_state, reason)) = terminal else {
            // Pause between passes so the model server breathes; a stop lands
            // immediately.
            persist(&dir, &run).await;
            {
                let mut runs = state.loops.runs.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(entry) = runs.get_mut(&run_id) {
                    entry.run = run.clone();
                }
            }
            progress["run"] = json!(run);
            let _ = events.send(progress);
            if !pause.is_zero() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        break (run, LoopRunState::Stopped, "stopped by operator".into());
                    }
                    _ = tokio::time::sleep(pause) => {}
                }
            }
            continue;
        };
        break (run, final_state, reason);
    };
    finish(&state, &run_id, run, final_state, reason, &events, &dir).await;
}

async fn finish(
    state: &Arc<crate::server::state::AppState>,
    run_id: &str,
    mut run: LoopRun,
    final_state: LoopRunState,
    reason: String,
    events: &tokio::sync::broadcast::Sender<Value>,
    dir: &std::path::Path,
) {
    run.state = final_state;
    run.reason = reason.clone();
    // Recorded before it is visible: a reader that sees the run end finds
    // the same stats in loops/<run_id>.json.
    persist(dir, &run).await;
    {
        let mut runs = state.loops.runs.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = runs.get_mut(run_id) {
            entry.run = run.clone();
            entry.web_evidence = Default::default();
        }
    }
    state.audit.log(json!({
        "event": "loop_run_finished",
        "run_id": run.run_id,
        "session_id": run.session_id,
        "state": run.state.as_str(),
        "reason": reason,
        "turns_completed": run.stats.turns_completed,
        "total_completion_tokens": run.stats.total_completion_tokens,
    }));
    let _ = events.send(json!({"type": "state", "run": run}));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records written before they were owner-only are tightened at startup;
    /// a symlinked entry and an already-private file are left as they are.
    #[cfg(unix)]
    #[test]
    fn startup_makes_old_loop_records_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("loops");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mode = |path: &std::path::Path| std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        let old = dir.join("old.json");
        std::fs::write(&old, "{}").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
        let private = dir.join("private.json");
        std::fs::write(&private, "{}").unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o600)).unwrap();
        let outside = home.path().join("outside.txt");
        std::fs::write(&outside, "x").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("link.json")).unwrap();
        assert_eq!(
            make_records_owner_only(&dir),
            1,
            "only the world-readable record changes"
        );
        let _ = LoopManager::new(home.path());
        assert_eq!((mode(&dir), mode(&old), mode(&private)), (0o700, 0o600, 0o600));
        assert_eq!(mode(&outside), 0o644, "a link's target is never changed");
        assert_eq!(make_records_owner_only(&home.path().join("missing")), 0);
    }

    /// #1548: a browser loop's slot continues for the same account, sign-in,
    /// session, loop and goal only; it keeps no search grant, and a save that
    /// lands after the loop ended is dropped.
    #[test]
    fn a_browser_loop_slot_is_bound_and_bounded() {
        let home = tempfile::tempdir().unwrap();
        let loops = LoopManager::new(home.path());
        let slot = |owner, sign_ins, session: &str, id, goal| loops.browser_loop(owner, sign_ins, session, id, goal);
        let read = || {
            let mut evidence = super::super::chat_web::evidence::RunEvidence::default();
            evidence.queries.push("q".into());
            evidence.granted.push("https://docs.example/a".into());
            evidence.listed.push("https://docs.example/a".into());
            evidence
        };
        let queries = |slot: &str| loops.web_evidence("a", slot, "g").queries.len();

        let first = slot("a", Some(0), "s", "one", "g");
        loops.save_web_evidence("a", &first, "g", read());
        assert_eq!(slot("a", Some(0), "s", "one", "g"), first);
        let kept = loops.web_evidence("a", &first, "g");
        assert_eq!((kept.queries.len(), kept.granted.len(), kept.listed.len()), (1, 0, 0));

        for (owner, sign_ins, id, goal) in [
            ("a", Some(1), "one", "g"),
            ("b", Some(0), "one", "g"),
            ("a", Some(0), "two", "g"),
            ("a", Some(0), "one", "other"),
        ] {
            let before = slot("a", Some(0), "s", "one", "g");
            loops.save_web_evidence("a", &before, "g", read());
            let after = slot(owner, sign_ins, "s", id, goal);
            assert_ne!(after, before);
            assert_eq!(
                (queries(&before), queries(&after)),
                (0, 0),
                "{owner} {sign_ins:?} {id} {goal}"
            );
        }

        let ended = slot("a", Some(0), "s", "one", "g");
        let others = slot("b", Some(0), "t", "one", "g");
        loops.forget_browser_loops("a");
        loops.save_web_evidence("a", &ended, "g", read());
        assert_eq!(queries(&ended), 0, "a late save finds no slot");
        assert_eq!(
            slot("b", Some(0), "t", "one", "g"),
            others,
            "another account's loop stays"
        );

        for n in 0..2 * MAX_BROWSER_LOOPS {
            slot("a", None, &n.to_string(), "one", "g");
        }
        assert_eq!(loops.browser_loops.lock().unwrap().len(), MAX_BROWSER_LOOPS);
    }

    /// A restart ends every run, so a record an earlier process left `running`
    /// reads `failed` once the next server starts (#1225), keeping its other
    /// fields and its last reason. Finished, torn, non-record and linked files
    /// are left as they are.
    #[test]
    fn startup_fails_records_an_earlier_process_left_running() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("loops");
        std::fs::create_dir(&dir).unwrap();
        let record = |state: &str, reason: &str| {
            json!({"run_id": "r1", "session_id": "s1", "goal": "ship it", "state": state,
                   "reason": reason, "stats": {"turns_completed": 3}})
        };
        let write = |name: &str, value: &Value| std::fs::write(dir.join(name), value.to_string()).unwrap();
        write("quiet.json", &record("running", ""));
        write("retrying.json", &record("running", "turn 4 failed: WEB_TIMEOUT (slow)"));
        write("done.json", &record("done", "model reported GOAL_DONE (unverified)"));
        write("not-a-record.txt", &record("running", ""));
        std::fs::write(dir.join("torn.json"), r#"{"state": "running""#).unwrap();
        let outside = home.path().join("outside.json");
        std::fs::write(&outside, record("running", "").to_string()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, dir.join("link.json")).unwrap();

        let _ = LoopManager::new(home.path());

        let read =
            |path: &std::path::Path| serde_json::from_str::<Value>(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut ended = record("failed", LOOP_RESTART_REASON);
        assert_eq!(read(&dir.join("quiet.json")), ended);
        ended["reason"] = json!(format!(
            "{LOOP_RESTART_REASON} (last: turn 4 failed: WEB_TIMEOUT (slow))"
        ));
        assert_eq!(read(&dir.join("retrying.json")), ended);
        assert_eq!(
            read(&dir.join("done.json")),
            record("done", "model reported GOAL_DONE (unverified)")
        );
        assert_eq!(read(&dir.join("not-a-record.txt")), record("running", ""));
        assert_eq!(
            std::fs::read_to_string(dir.join("torn.json")).unwrap(),
            r#"{"state": "running""#
        );
        assert_eq!(
            read(&outside),
            record("running", ""),
            "a link's target is never changed"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("quiet.json")).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "a rewritten record stays owner-only");
        }
        assert_eq!(
            fail_records_left_running(&dir),
            0,
            "a second start finds nothing left running"
        );
        assert_eq!(fail_records_left_running(&home.path().join("missing")), 0);
    }

    /// A failed turn's retry waits the cooldown doubled per consecutive
    /// failure, never past the cap, and not at all when the cooldown is zero.
    #[test]
    fn a_failed_turn_retries_after_a_doubling_bounded_pause() {
        let ms = |cooldown, failures| failure_backoff(cooldown, failures).as_millis();
        assert_eq!((ms(2000, 1), ms(2000, 2), ms(2000, 3)), (4000, 8000, 16000));
        assert_eq!(ms(0, 7), 0, "a zero cooldown asks for no pause");
        assert_eq!(failure_backoff(2000, 8), FAILURE_BACKOFF_CAP);
        assert_eq!(failure_backoff(300_000, 100), FAILURE_BACKOFF_CAP);
        assert_eq!(failure_backoff(u64::MAX, u64::MAX), FAILURE_BACKOFF_CAP);
    }

    /// #1225: `max_failures: 2` with a 2 s cooldown gave a restarting model
    /// server one 4 s retry. An outage now keeps the streak
    /// alive for [`OUTAGE_GRACE`]; nothing else does, and a zero cooldown never.
    #[test]
    fn only_a_young_model_server_outage_outlasts_max_failures() {
        let secs = std::time::Duration::from_secs;
        assert!(!failure_streak_ends_run(1, 2, false, 2000, secs(0)), "below the count");
        assert!(
            failure_streak_ends_run(2, 2, false, 2000, secs(4)),
            "a turn's own failure counts"
        );
        assert!(
            !failure_streak_ends_run(2, 2, true, 2000, secs(4)),
            "an outage gets its grace"
        );
        assert!(!failure_streak_ends_run(5, 2, true, 2000, secs(119)));
        assert!(
            failure_streak_ends_run(6, 2, true, 2000, OUTAGE_GRACE),
            "the grace is bounded"
        );
        assert!(failure_streak_ends_run(2, 2, true, 0, secs(0)), "no pause, no grace");

        let failed = |details: Value| {
            crate::server::errors::ApiError::new(
                axum::http::StatusCode::BAD_GATEWAY,
                crate::llm::openai_chat::LLM_ERROR_CODE,
                "x",
            )
            .details(details)
        };
        for details in [
            json!({"error": "ConnectError"}),
            json!({"error": "TransportError"}),
            json!({"status": 502}),
            json!({"status": 503}),
            json!({"status": 504}),
        ] {
            assert!(model_server_outage(&failed(details.clone())), "{details}");
        }
        for details in [
            json!({"error": "ReadTimeout"}),
            json!({"status": 500}),
            json!({"status": 400}),
            json!({"status": 429}),
            json!({}),
        ] {
            assert!(!model_server_outage(&failed(details.clone())), "{details}");
        }
        let other = crate::server::errors::ApiError::new(axum::http::StatusCode::BAD_GATEWAY, "WEB_TIMEOUT", "x")
            .details(json!({"error": "ConnectError"}));
        assert!(!model_server_outage(&other), "only a model call's own failure");

        // Ollama's /api/show read fails first when Ollama is down: an unreadable
        // show with a server cause is the same outage; a model refusal is not.
        let show = |details: Value| {
            crate::server::errors::ApiError::new(
                axum::http::StatusCode::BAD_GATEWAY,
                crate::llm::ollama::MODEL_SELECTION_REJECTED,
                "x",
            )
            .details(details)
        };
        for details in [
            json!({"reason": "show_unreadable", "error": "ConnectError"}),
            json!({"reason": "show_unreadable", "error": "TransportError"}),
            json!({"reason": "show_unreadable", "status": 503}),
        ] {
            assert!(model_server_outage(&show(details.clone())), "{details}");
        }
        for details in [
            json!({"reason": "show_unreadable"}),
            json!({"reason": "show_unreadable", "status": 500}),
            json!({"reason": "remote_host", "error": "ConnectError"}),
            json!({"reason": "tag_missing", "status": 503}),
            json!({"error": "ConnectError"}),
        ] {
            assert!(!model_server_outage(&show(details.clone())), "{details}");
        }
    }

    /// A second start for a session is refused while the first holds its
    /// claim (before either saves a goal), and again once its run is live.
    #[test]
    fn a_racing_start_is_refused_before_it_can_save_a_goal() {
        let dir = tempfile::tempdir().unwrap();
        let manager = LoopManager::new(dir.path());
        let first = manager.reserve("session").expect("first claim");
        let refused = manager.reserve("session").err().expect("second claim refused");
        assert_eq!(refused.code, "LOOP_IN_FLIGHT");
        assert!(manager.reserve("other").is_ok(), "another session is unaffected");
        drop(first);
        let again = manager
            .reserve("session")
            .expect("a refused or finished start releases its claim");
        let (events, _) = tokio::sync::broadcast::channel(1);
        let mut run = LoopRun {
            run_id: "run".into(),
            session_id: "session".into(),
            goal: "goal".into(),
            web_mode: "all".into(),
            config: LoopLimits {
                max_turns: 2,
                max_total_completion_tokens: 4096,
                max_failures: 2,
                cooldown_ms: 0,
            },
            state: LoopRunState::Running,
            reason: String::new(),
            stats: Default::default(),
        };
        let entry = |run: LoopRun, events: tokio::sync::broadcast::Sender<Value>| LoopEntry {
            run,
            cancel: CancellationToken::new(),
            events,
            owner: "alice".into(),
            user: None,
            web_evidence: Default::default(),
            web_spend: Default::default(),
            web_synthesis: None,
            revision_budget: None,
        };
        manager
            .runs
            .lock()
            .unwrap()
            .insert("run".into(), entry(run.clone(), events.clone()));
        drop(again);
        assert_eq!(
            manager.reserve("session").err().expect("live run").code,
            "LOOP_IN_FLIGHT"
        );
        run.state = LoopRunState::Stopped;
        manager.runs.lock().unwrap().insert("run".into(), entry(run, events));
        assert!(
            manager.reserve("session").is_ok(),
            "a finished run does not block a new start"
        );
    }

    #[test]
    fn web_references_belong_only_to_the_active_owner_run_and_goal() {
        let dir = tempfile::tempdir().unwrap();
        let manager = LoopManager::new(dir.path());
        let (events, _) = tokio::sync::broadcast::channel(1);
        let run = LoopRun {
            run_id: "run".into(),
            session_id: "session".into(),
            goal: "goal".into(),
            web_mode: "all".into(),
            config: LoopLimits {
                max_turns: 2,
                max_total_completion_tokens: 4096,
                max_failures: 2,
                cooldown_ms: 0,
            },
            state: LoopRunState::Running,
            reason: String::new(),
            stats: Default::default(),
        };
        manager.runs.lock().unwrap().insert(
            "run".into(),
            LoopEntry {
                run,
                cancel: CancellationToken::new(),
                events,
                owner: "alice".into(),
                user: None,
                web_evidence: Default::default(),
                web_spend: Default::default(),
                web_synthesis: None,
                revision_budget: None,
            },
        );
        let mut evidence = super::super::chat_web::evidence::RunEvidence::default();
        evidence.searched("question");
        let mut listing = serde_json::json!({"results":[{"url":"https://listed.example/page"}]});
        evidence.candidates.label(&mut listing, true);
        evidence.candidates.remember(&listing);
        let candidate = listing["results"][0]["candidate"].as_str().unwrap();
        // Search-result read grants ride with the run and end with it.
        evidence.granted = vec!["https://listed.example/page".into()];
        manager.save_web_evidence("alice", "run", "goal", evidence.clone());
        assert_eq!(manager.web_evidence("alice", "run", "goal").queries, vec!["question"]);
        assert_eq!(manager.web_evidence("alice", "run", "goal").granted.len(), 1);
        for (owner, run, goal) in [
            ("bob", "run", "goal"),
            ("alice", "different", "goal"),
            ("alice", "run", "changed"),
        ] {
            let restored = manager.web_evidence(owner, run, goal);
            assert!(restored.queries.is_empty());
            assert!(restored.candidates.resolve(candidate).is_err());
            manager.save_web_evidence(owner, run, goal, Default::default());
        }
        assert_eq!(manager.web_evidence("alice", "run", "goal").queries.len(), 1);
        manager.runs.lock().unwrap().get_mut("run").unwrap().cancel.cancel();
        assert!(manager.web_evidence("alice", "run", "goal").queries.is_empty());
        let cancelled = manager.web_evidence("alice", "run", "goal");
        assert!(cancelled.granted.is_empty());
        assert!(cancelled.candidates.resolve(candidate).is_err());
        manager.save_web_evidence("alice", "run", "goal", evidence);
    }

    #[test]
    fn a_stop_during_a_turn_outranks_a_done_reply_but_not_a_failure() {
        let done = Some((
            LoopRunState::Done,
            "model reported GOAL_DONE (unverified) — loop stopped".to_string(),
        ));
        assert_eq!(
            stop_over_done(done.clone(), true),
            Some((LoopRunState::Stopped, "stopped by operator".to_string()))
        );
        assert_eq!(stop_over_done(done.clone(), false), done);
        let failed = Some((
            LoopRunState::Failed,
            "loop aborted — 2 consecutive chat failures".to_string(),
        ));
        assert_eq!(stop_over_done(failed.clone(), true), failed);
        // A non-terminal turn is left to the cooldown or the next pass, which see the stop.
        assert_eq!(stop_over_done(None, true), None);
    }

    #[test]
    fn search_cooldown_turns_do_not_count_toward_max_failures() {
        let fail = |code: &str| json!({"tool":"web_search","ok":false,"code":code});
        let ok = json!({"tool":"web_fetch","ok":true});
        assert_eq!(next_tool_failures(1, &[fail("WEB_SEARCH_COOLDOWN")]), 1);
        assert_eq!(next_tool_failures(0, &[fail("WEB_SEARCH_COOLDOWN")]), 0);
        assert_eq!(next_tool_failures(1, &[fail("WEB_FETCH_FAILED")]), 2);
        assert_eq!(
            next_tool_failures(1, &[fail("WEB_SEARCH_COOLDOWN"), fail("WEB_TIMEOUT")]),
            2
        );
        assert_eq!(next_tool_failures(3, &[fail("WEB_SEARCH_COOLDOWN"), ok.clone()]), 0);
        assert_eq!(next_tool_failures(3, &[]), 0);
        // A turn the harness had to answer counts, even with a read that worked.
        assert_eq!(next_tool_failures(1, &[ok.clone(), fail("WEB_FINAL_EMPTY")]), 2);
        assert_eq!(loop_blocking_web_code(&[ok.clone(), fail("WEB_FINAL_EMPTY")]), None);
        assert_eq!(loop_blocking_web_code(&[fail("WEB_SEARCH_COOLDOWN")]), None);
    }

    #[test]
    fn search_paced_turns_do_not_count_toward_max_failures() {
        let fail = |code: &str| json!({"tool":"web_search","ok":false,"code":code});
        let ok = json!({"tool":"web_fetch","ok":true});
        assert_eq!(next_tool_failures(1, &[fail("WEB_SEARCH_PACED")]), 1);
        assert_eq!(next_tool_failures(0, &[fail("WEB_SEARCH_PACED")]), 0);
        assert_eq!(
            next_tool_failures(1, &[fail("WEB_SEARCH_PACED"), fail("WEB_SEARCH_COOLDOWN")]),
            1
        );
        assert_eq!(
            next_tool_failures(1, &[fail("WEB_SEARCH_PACED"), fail("WEB_TIMEOUT")]),
            2
        );
        assert_eq!(next_tool_failures(3, &[fail("WEB_SEARCH_PACED"), ok]), 0);
        assert_eq!(loop_blocking_web_code(&[fail("WEB_SEARCH_PACED")]), None);
    }

    #[test]
    fn the_stored_turn_is_a_short_label_without_the_goal() {
        let goal = "g ".repeat(900);
        let sent = loop_turn_prompt(3, Some(50), &goal);
        let stored = loop_turn_stored(3, Some(50));
        assert_eq!(stored, "Loop turn 3 of 50.");
        assert!(
            sent.starts_with(&stored),
            "the stored label opens the prompt that was sent"
        );
        assert!(sent.len() > 1_800 && stored.len() < 32);
        assert_eq!(loop_turn_stored(1, None), "Loop turn 1 of unlimited.");
    }

    #[test]
    fn turn_prompt_mirrors_console_framing() {
        let prompt = loop_turn_prompt(2, Some(3), "Write   a\nparser");
        assert!(
            prompt.starts_with("Loop turn 2 of 3. Session goal: Write a parser\n"),
            "{prompt}"
        );
        assert!(prompt.contains("GOAL_DONE"));
        assert!(
            prompt.contains("Complete only harness turn 2; tool calls and evidence digests do not advance the turn.")
        );
        let unlimited = loop_turn_prompt(1, None, "g");
        assert!(
            unlimited.starts_with("Loop turn 1 of unlimited. Session goal: g\n"),
            "{unlimited}"
        );
        let long = loop_turn_prompt(1, Some(1), &"x".repeat(2001));
        assert!(
            long.contains(&"x".repeat(2000)),
            "the goal reminder is code-point bounded"
        );
        assert!(!long.contains(&"x".repeat(2001)));
    }

    #[test]
    fn the_last_budgeted_turn_asks_for_the_best_answer_and_the_console_sends_the_same() {
        let middle = loop_turn_prompt(2, Some(3), "g");
        assert!(middle.contains(LOOP_NEXT_STEP) && !middle.contains(LOOP_FINAL_STEP));
        let last = loop_turn_prompt(3, Some(3), "g");
        assert!(last.contains(LOOP_FINAL_STEP) && !last.contains(LOOP_NEXT_STEP));
        // An unlimited run has no last turn to announce.
        assert!(loop_turn_prompt(9, None, "g").contains(LOOP_NEXT_STEP));
        let console = include_str!("../../assets/static/harness.html");
        for text in [LOOP_NEXT_STEP, LOOP_FINAL_STEP] {
            assert!(console.contains(text), "console loopTurnPrompt drifted from: {text}");
        }
    }

    #[test]
    fn stall_and_blocking_ports_match_console_cases() {
        assert!(replies_nearly_repeat("same words here", "same words here"));
        assert!(!replies_nearly_repeat(
            "a completely different answer",
            "same words here"
        ));
        assert!(replies_nearly_repeat(
            &"word ".repeat(30),
            &format!("{}changed", "word ".repeat(29))
        ));
        let page = json!({"tool": "web_fetch", "ok": true});
        assert_eq!(
            loop_blocking_web_code(&[
                page.clone(),
                json!({"tool": "web_fetch", "ok": false, "code": "WEB_HOST_DENIED"})
            ]),
            None
        );
        assert_eq!(
            loop_blocking_web_code(&[json!({"tool": "web", "ok": false, "code": "WEB_TOKEN_BUDGET"})]),
            Some("WEB_TOKEN_BUDGET".into())
        );
        assert_eq!(
            loop_blocking_web_code(&[
                page,
                json!({"tool": "web_search", "ok": false, "code": "WEB_ALLOWLIST_EMPTY"})
            ]),
            Some("WEB_ALLOWLIST_EMPTY".into())
        );
        assert_eq!(loop_blocking_web_code(&[]), None);
    }
}
