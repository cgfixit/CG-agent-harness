//! Background real-repo runs.
//!
//! `POST /api/agent/run` remains a synchronous API. The console submits through
//! `POST /api/agent/jobs`, which runs the same validated request in a detached
//! tokio task so a closed tab, a proxy timeout, or a slow planner cannot orphan
//! the result: the child still crosses the shim, the run and chat gates are
//! held by the task (not the request), and the outcome is kept here until it
//! is read or evicted.
//!
//! A job id is the SERVER's handle; the agentic run id (minted by the child)
//! appears inside the result once the child finishes. Cancelling aborts the
//! task, which drops the child with `kill_on_drop`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::server::errors::ApiError;

pub const RUNNING: &str = "running";
pub const FINISHED: &str = "finished";
pub const FAILED: &str = "failed";
pub const CANCELLED: &str = "cancelled";
pub const INTERRUPTED: &str = "interrupted";

/// Terminal jobs retained per process (oldest evicted first).
pub const MAX_RETAINED_JOBS: usize = 32;

pub struct Job {
    pub job_id: String,
    pub owner: Option<String>,
    pub action: String,
    pub created_at: f64,
    pub finished_at: Option<f64>,
    pub status: &'static str,
    /// The body the synchronous route would have returned (200).
    pub result: Option<Value>,
    /// The error envelope the synchronous route would have returned, plus its HTTP status.
    pub error: Option<(u16, Value)>,
    handle: Option<JoinHandle<()>>,
}

impl Job {
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "job_id": self.job_id,
            "schema_version": if self.owner.is_some() { 1 } else { 0 },
            "owner": self.owner,
            "action": self.action,
            "status": self.status,
            "created_at": self.created_at,
            "finished_at": self.finished_at,
        });
        if let Some(r) = &self.result {
            v["result"] = r.clone();
        }
        if let Some((code, body)) = &self.error {
            v["error"] = json!({"http_status": code, "detail": body["detail"].clone()});
        }
        v
    }
}

#[cfg_attr(any(test, feature = "test-support"), derive(Default))]
pub struct JobStore {
    inner: Mutex<BTreeMap<String, Job>>,
    path: Option<PathBuf>,
    notifications: Option<super::notifications::Notifier>,
}

impl JobStore {
    /// Test-only in-memory store; serving opens a durable one with [`Self::open`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn new() -> Self {
        Self::default()
    }

    /// Open private durable job evidence. A previous process's running handle
    /// cannot be reattached or replayed; retain it explicitly as interrupted.
    pub fn open(path: &Path) -> crate::common::errors::Result<Self> {
        use super::agent_schedules::{prepare_store_dir, read_store_text};
        use crate::common::errors::HarnessError;
        let mut jobs = BTreeMap::new();
        // Same trust rule as the schedule file: a real 0700 parent, and a
        // regular non-linked file (no symlink follow, no FIFO block at startup).
        prepare_store_dir(path, "job recovery")?;
        if let Some(text) = read_store_text(path, "job recovery")? {
            let rows: Vec<Value> = serde_json::from_str(&text).map_err(|_| {
                HarnessError::harness_config("job recovery file is invalid; preserve it for inspection")
            })?;
            if rows.len() > MAX_RETAINED_JOBS + 1 {
                return Err(HarnessError::harness_config("job recovery inventory exceeds its bound"));
            }
            for row in rows {
                let id = row["job_id"]
                    .as_str()
                    .filter(|id| crate::common::is_lower_hex(id, 32))
                    .ok_or_else(|| HarnessError::harness_config("invalid recovered job identifier"))?;
                let status = match row["status"].as_str() {
                    Some(RUNNING | INTERRUPTED) => INTERRUPTED,
                    Some(FINISHED) => FINISHED,
                    Some(FAILED) => FAILED,
                    Some(CANCELLED) => CANCELLED,
                    _ => return Err(HarnessError::harness_config("invalid recovered job status")),
                };
                let owner = match (
                    match row.get("schema_version") {
                        None => 0,
                        Some(version) => version
                            .as_u64()
                            .ok_or_else(|| HarnessError::harness_config("invalid recovered job version"))?,
                    },
                    match row.get("owner") {
                        None | Some(Value::Null) => None,
                        Some(value) => Some(
                            value
                                .as_str()
                                .ok_or_else(|| HarnessError::harness_config("invalid recovered job owner"))?,
                        ),
                    },
                ) {
                    (0, None) => None,
                    (1, Some(owner)) if crate::server::structured_memory::valid_owner(owner) => Some(owner.to_string()),
                    _ => return Err(HarnessError::harness_config("invalid recovered job ownership")),
                };
                let error = row
                    .get("error")
                    .and_then(|e| Some((e["http_status"].as_u64()? as u16, json!({"detail": e["detail"]}))));
                jobs.insert(
                    id.to_string(),
                    Job {
                        job_id: id.to_string(),
                        owner,
                        action: row["action"].as_str().unwrap_or("real-repo-run").to_string(),
                        created_at: row["created_at"].as_f64().unwrap_or(0.0),
                        // Stamp only a job this start found running; one an earlier
                        // start already marked interrupted keeps its detection time.
                        finished_at: match (row["status"].as_str(), row["finished_at"].as_f64()) {
                            (Some(RUNNING), _) | (Some(INTERRUPTED), None) => Some(crate::common::now_ts()),
                            (_, recorded) => recorded,
                        },
                        status,
                        result: row.get("result").cloned(),
                        error,
                        handle: None,
                    },
                );
            }
        }
        let store = Self {
            inner: Mutex::new(jobs),
            path: Some(path.to_path_buf()),
            notifications: None,
        };
        store.persist(&store.inner.lock().unwrap_or_else(|p| p.into_inner()))?;
        Ok(store)
    }

    pub fn with_notifications(mut self, notifications: Option<super::notifications::Notifier>) -> Self {
        self.notifications = notifications;
        // Reconcile retained terminal evidence after a crash between job commit
        // and outbox enqueue. Stable IDs suppress already retained deliveries.
        let retained: Vec<_> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter_map(|job| self.completion(job))
            .collect();
        for completion in retained {
            self.notify(completion);
        }
        self
    }

    /// A terminal, owned job's completion event when notifications are on. It is
    /// built under the job lock and handed to `notify` after the lock is
    /// released: the outbox rereads policy and fsyncs, and polls must not wait.
    fn completion(&self, job: &Job) -> Option<super::notifications::Completion> {
        self.notifications.as_ref()?;
        let (finished_at, owner) = (job.finished_at?, job.owner.as_ref()?);
        [FINISHED, FAILED, CANCELLED]
            .contains(&job.status)
            .then(|| super::notifications::Completion {
                owner: owner.clone(),
                job_id: job.job_id.clone(),
                status: job.status.into(),
                created_at: job.created_at,
                finished_at,
            })
    }

    fn notify(&self, completion: super::notifications::Completion) {
        if let Some(notifier) = &self.notifications {
            notifier.enqueue(completion);
        }
    }

    pub fn notifier(&self) -> Option<&super::notifications::Notifier> {
        self.notifications.as_ref()
    }

    pub fn notification_status(&self, owner: &str) -> Value {
        self.notifications
            .as_ref()
            .map(|n| n.status(owner))
            .unwrap_or_else(|| json!({"enabled":false,"destinations":[],"deliveries":[]}))
    }
    pub fn replay_notification(&self, owner: &str, id: &str, reason_chars: usize) -> crate::common::errors::Result<()> {
        self.notifications
            .as_ref()
            .ok_or_else(|| {
                crate::common::errors::HarnessError::new("NOTIFICATIONS_DISABLED", "notification delivery is disabled")
            })?
            .replay(owner, id, reason_chars)
    }

    fn persist(&self, jobs: &BTreeMap<String, Job>) -> crate::common::errors::Result<()> {
        if let Some(path) = &self.path {
            let rows: Vec<_> = jobs.values().map(Job::to_json).collect();
            let bytes = serde_json::to_vec(&rows)?;
            if bytes.len() > 16 * 1024 * 1024 {
                return Err(crate::common::errors::HarnessError::harness_config(
                    "job evidence exceeds its durable bound; inspect retained runs",
                ));
            }
            crate::common::atomic::write_atomic(path, &bytes, Some(0o600))?;
        }
        Ok(())
    }

    /// Register a running job. Evicts the oldest terminal jobs beyond the cap.
    #[cfg(any(test, feature = "test-support"))]
    pub fn insert_running(&self, owner: &str, job_id: &str, action: &str, handle: JoinHandle<()>) {
        // Compatibility for in-memory fixture users; runtime routes use the
        // fallible entrypoint and never launch work before durable registration.
        self.try_insert_running(owner, job_id, action, handle)
            .expect("in-memory job registration");
    }

    pub fn try_insert_running(
        &self,
        owner: &str,
        job_id: &str,
        action: &str,
        handle: JoinHandle<()>,
    ) -> crate::common::errors::Result<()> {
        if !crate::server::structured_memory::valid_owner(owner) {
            handle.abort();
            return Err(crate::common::errors::HarnessError::harness_config("invalid job owner"));
        }
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let terminal: Vec<(f64, String)> = g
            .values()
            .filter(|j| j.status != RUNNING)
            .map(|j| (j.created_at, j.job_id.clone()))
            .collect();
        let mut evicted = Vec::new();
        if terminal.len() >= MAX_RETAINED_JOBS {
            let mut sorted = terminal;
            sorted.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            for (_, id) in sorted.iter().take(sorted.len() + 1 - MAX_RETAINED_JOBS) {
                evicted.extend(g.remove(id));
            }
        }
        g.insert(
            job_id.to_string(),
            Job {
                job_id: job_id.to_string(),
                owner: Some(owner.to_string()),
                action: action.to_string(),
                created_at: crate::common::now_ts(),
                finished_at: None,
                status: RUNNING,
                result: None,
                error: None,
                handle: Some(handle),
            },
        );
        if let Err(error) = self.persist(&g) {
            if let Some(mut job) = g.remove(job_id) {
                if let Some(handle) = job.handle.take() {
                    handle.abort();
                }
            }
            // A refused registration changes nothing: retained jobs stay listed.
            for job in evicted {
                g.insert(job.job_id.clone(), job);
            }
            return Err(error);
        }
        Ok(())
    }

    /// Drop a job registered by `try_insert_running` whose request was then
    /// refused before it started (its goal-stage claim failed): abort its task
    /// and remove it, with no completion and so no notification. The client
    /// never received its id, so it is not reported as cancelled work, and it
    /// does not take one of the `MAX_RETAINED_JOBS` slots. Blocking: persists
    /// the job file (fsync). A running job only; anything else is left alone.
    pub fn discard_unstarted(&self, owner: &str, job_id: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let unstarted = g
            .get(job_id)
            .is_some_and(|j| j.owner.as_deref() == Some(owner) && j.status == RUNNING);
        if !unstarted {
            return;
        }
        if let Some(mut job) = g.remove(job_id) {
            if let Some(handle) = job.handle.take() {
                handle.abort();
            }
        }
        if self.persist(&g).is_err() {
            tracing::error!("a refused job could not be removed durably; restart will report it as interrupted");
        }
    }

    /// Blocking: persists the job file (fsync) and may enqueue a notification.
    pub fn finish(&self, job_id: &str, outcome: Result<Value, ApiError>) {
        let completion = self.settle(job_id, outcome);
        if let Some(completion) = completion {
            self.notify(completion);
        }
    }

    fn settle(&self, job_id: &str, outcome: Result<Value, ApiError>) -> Option<super::notifications::Completion> {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(j) = g.get_mut(job_id) {
            if j.status != RUNNING {
                return None; // cancelled while the task was finishing: cancellation wins
            }
            j.finished_at = Some(crate::common::now_ts());
            j.handle = None;
            match outcome {
                Ok(v) => {
                    j.status = if v.get("ok").and_then(Value::as_bool) == Some(false) {
                        FAILED
                    } else {
                        FINISHED
                    };
                    j.result = Some(v);
                }
                Err(e) => {
                    j.status = FAILED;
                    j.error = Some((e.status.as_u16(), e.body()));
                }
            }
        }
        if self.persist(&g).is_err() {
            // An interrupted disk record remains conservative. Retain the actual
            // result in memory and make the durability failure visible.
            if let Some(job) = g.get_mut(job_id) {
                job.status = FAILED;
                job.error = Some((
                    500,
                    json!({"detail":{"code":"JOB_PERSIST_FAILED","message":"Outcome could not be saved. Inspect the persistent run record before any retry."}}),
                ));
            }
        }
        g.get(job_id).and_then(|job| self.completion(job))
    }

    /// Annotate only an outcome that finish already persisted. Cancellation or
    /// a failed completion write must not trigger completion-derived work.
    pub fn annotate_completion(&self, job_id: &str, completed: impl FnOnce(&mut Value)) {
        let mut jobs = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(job) = jobs.get_mut(job_id) else {
            return;
        };
        if !matches!(job.status, FINISHED | FAILED) || job.error.is_some() {
            return;
        }
        let Some(result) = job.result.as_mut() else {
            return;
        };
        completed(result);
        if self.persist(&jobs).is_err() {
            if let Some(job) = jobs.get_mut(job_id) {
                job.error = Some((
                    500,
                    json!({"detail":{"code":"JOB_METADATA_PERSIST_FAILED","message":"Completed result retained; memory receipt could not be saved in the job record. Inspect memory run history."}}),
                ));
            }
        }
    }

    pub fn get(&self, owner: &str, job_id: &str) -> Option<Value> {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.get(job_id)
            .filter(|j| j.owner.as_deref() == Some(owner))
            .map(Job::to_json)
    }

    pub fn list(&self, owner: &str) -> Vec<Value> {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut v: Vec<&Job> = g.values().filter(|j| j.owner.as_deref() == Some(owner)).collect();
        v.sort_by(|a, b| {
            b.created_at
                .partial_cmp(&a.created_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        v.into_iter()
            .map(|j| json!({"job_id": j.job_id, "action": j.action, "status": j.status, "created_at": j.created_at, "finished_at": j.finished_at}))
            .collect()
    }

    /// Abort a running job. Returns the job's state and whether this call
    /// cancelled it (false: it had already ended, and nothing changed), or
    /// None if unknown. Blocking: persists the job file (fsync) and may
    /// enqueue a notification, only when it changed.
    pub fn cancel(&self, owner: &str, job_id: &str) -> Option<(Value, bool)> {
        let value = {
            let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let j = g.get_mut(job_id).filter(|j| j.owner.as_deref() == Some(owner))?;
            let changed = j.status == RUNNING;
            if changed {
                if let Some(h) = j.handle.take() {
                    h.abort();
                }
                j.status = CANCELLED;
                j.finished_at = Some(crate::common::now_ts());
            }
            let value = j.to_json();
            if changed && self.persist(&g).is_err() {
                tracing::error!("job cancellation could not be persisted; restart will report interrupted work");
            }
            let completion = changed
                .then(|| g.get(job_id).and_then(|job| self.completion(job)))
                .flatten();
            (value, completion, changed)
        };
        let (value, completion, changed) = value;
        if let Some(completion) = completion {
            self.notify(completion);
        }
        Some((value, changed))
    }

    /// Abort every running job `owner` holds and return how many stopped.
    /// Account disable, deletion and a role change that drops `RunCoding`
    /// call it: a detached run never keeps acting for an account that lost
    /// that authority. Blocking, as `cancel` is.
    pub fn cancel_owner(&self, owner: &str) -> usize {
        let running: Vec<String> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|j| j.status == RUNNING && j.owner.as_deref() == Some(owner))
            .map(|j| j.job_id.clone())
            .collect();
        running
            .iter()
            .filter(|id| self.cancel(owner, id).is_some_and(|(_, changed)| changed))
            .count()
    }

    // The native sidecar and its shutdown owner exist only on Unix.
    #[cfg(unix)]
    pub(crate) fn cancel_all_for_shutdown(&self) {
        let owned: Vec<_> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter_map(|j| j.owner.clone().map(|owner| (owner, j.job_id.clone())))
            .collect();
        for (owner, id) in owned {
            self.cancel(&owner, &id);
        }
    }

    pub fn running_count(&self) -> usize {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.values().filter(|j| j.status == RUNNING).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_handle() -> JoinHandle<()> {
        tokio::spawn(async {})
    }

    #[cfg(unix)]
    #[test]
    fn job_file_refuses_symlink_and_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        let target = dir.path().join("elsewhere.json");
        std::fs::write(&target, b"[]").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(JobStore::open(&path).is_err(), "a linked job file must not be followed");
        std::fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: `name` is a NUL-terminated path inside this temp directory.
        // mkfifo creates the FIFO and does not follow an existing node.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(
            JobStore::open(&path).is_err(),
            "a FIFO must be refused, not block startup"
        );
    }

    #[test]
    fn legacy_jobs_are_quarantined_and_unknown_ownership_versions_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        let id = "d".repeat(32);
        let mut record = json!({"job_id":id,"status":"finished","result":{"private":"legacy"}});
        std::fs::write(&path, serde_json::to_vec(&vec![&record]).unwrap()).unwrap();
        let old = JobStore::open(&path).unwrap();
        assert!(old.list("local").is_empty());
        assert!(old.get("local", &id).is_none());
        for version in [json!(2), json!("1"), Value::Null] {
            record["schema_version"] = version;
            std::fs::write(&path, serde_json::to_vec(&vec![&record]).unwrap()).unwrap();
            assert!(JobStore::open(&path).is_err());
        }
    }

    /// A job refused after registration (its goal-stage claim failed) leaves
    /// nothing: not listed, not on disk after a reopen, its task aborted, so it
    /// is never reported as cancelled work. Another owner's or a finished job
    /// is not touched. `cancel` would have kept a CANCELLED row (and, with
    /// notifications on, queued a completion for work that never ran).
    #[tokio::test]
    async fn a_refused_unstarted_job_is_discarded_not_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        let store = JobStore::open(&path).unwrap();
        let (refused, done) = ("r".repeat(32), "f".repeat(32));
        let task = tokio::spawn(std::future::pending::<()>());
        let aborted = task.abort_handle();
        store
            .try_insert_running("user_alice", &refused, "deepagent-run", task)
            .unwrap();
        store
            .try_insert_running("user_alice", &done, "deepagent-run", idle_handle())
            .unwrap();
        store.finish(&done, Ok(json!({"ok": true})));

        store.discard_unstarted("user_bob", &refused);
        assert!(
            store.get("user_alice", &refused).is_some(),
            "another owner cannot discard it"
        );
        store.discard_unstarted("user_alice", &done);
        assert_eq!(
            store.get("user_alice", &done).unwrap()["status"],
            FINISHED,
            "a finished job is kept"
        );

        store.discard_unstarted("user_alice", &refused);
        assert!(store.get("user_alice", &refused).is_none());
        assert_eq!(store.list("user_alice").len(), 1);
        tokio::task::yield_now().await;
        assert!(aborted.is_finished(), "the refused job's task was aborted");
        let reopened = JobStore::open(&path).unwrap();
        assert!(
            reopened.get("user_alice", &refused).is_none(),
            "nothing durable remains"
        );
        assert_eq!(reopened.list("user_alice").len(), 1);
    }

    #[tokio::test]
    async fn restart_retains_results_but_never_reattaches_running_work() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        let store = JobStore::open(&path).unwrap();
        let running = "a".repeat(32);
        let finished = "b".repeat(32);
        store
            .try_insert_running("local", &running, "real-repo-run", idle_handle())
            .unwrap();
        store
            .try_insert_running("local", &finished, "real-repo-run", idle_handle())
            .unwrap();
        store.finish(&finished, Ok(json!({"ok":true,"run_id":"fixture"})));
        drop(store);
        let recovered = JobStore::open(&path).unwrap();
        assert_eq!(recovered.running_count(), 0);
        assert_eq!(recovered.get("local", &running).unwrap()["status"], INTERRUPTED);
        assert_eq!(
            recovered.get("local", &finished).unwrap()["result"]["run_id"],
            "fixture"
        );
        recovered.finish(&running, Ok(json!({"ok":true})));
        assert_eq!(recovered.get("local", &running).unwrap()["status"], INTERRUPTED);
        // A later restart keeps when the interruption was first recorded.
        let detected = recovered.get("local", &running).unwrap()["finished_at"].clone();
        assert!(detected.as_f64().is_some());
        drop(recovered);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let again = JobStore::open(&path).unwrap();
        assert_eq!(again.get("local", &running).unwrap()["finished_at"], detected);
        drop(again);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn failed_durable_registration_aborts_before_a_worker_can_start() {
        let dir = tempfile::tempdir().unwrap();
        let store = JobStore::open(&dir.path().join("jobs.json")).unwrap();
        std::fs::remove_file(dir.path().join("jobs.json")).unwrap();
        std::fs::create_dir(dir.path().join("jobs.json")).unwrap();
        let id = "c".repeat(32);
        let (_registered, ready) = tokio::sync::oneshot::channel::<()>();
        let marker = dir.path().join("worker-ran");
        let marker_in_task = marker.clone();
        let handle = tokio::spawn(async move {
            if ready.await.is_ok() {
                std::fs::write(marker_in_task, "unsafe").unwrap();
            }
        });
        assert!(store.try_insert_running("local", &id, "real-repo-run", handle).is_err());
        tokio::task::yield_now().await;
        assert!(!marker.exists());
        assert!(store.get("local", &id).is_none());
    }

    #[tokio::test]
    async fn a_refused_registration_keeps_every_retained_job() {
        let dir = tempfile::tempdir().unwrap();
        let store = JobStore::open(&dir.path().join("jobs.json")).unwrap();
        for i in 0..MAX_RETAINED_JOBS {
            let id = format!("{i:032}");
            store.insert_running("local", &id, "real-repo-run", idle_handle());
            store.finish(&id, Ok(json!({})));
        }
        std::fs::remove_file(dir.path().join("jobs.json")).unwrap();
        std::fs::create_dir(dir.path().join("jobs.json")).unwrap();
        let refused = "f".repeat(32);
        assert!(store
            .try_insert_running("local", &refused, "real-repo-run", idle_handle())
            .is_err());
        assert_eq!(store.list("local").len(), MAX_RETAINED_JOBS);
        assert!(store.get("local", &format!("{:032}", 0)).is_some(), "oldest kept");
    }

    #[tokio::test]
    async fn cli_failure_is_a_failed_job_with_its_result_preserved() {
        let store = JobStore::new();
        store.insert_running("local", "failed-child", "real-repo-run", idle_handle());
        store.finish(
            "failed-child",
            Ok(json!({"ok": false, "exit_code": 4, "stderr": "write refused"})),
        );
        let value = store.get("local", "failed-child").unwrap();
        assert_eq!(value["status"], FAILED);
        assert_eq!(value["result"]["exit_code"], 4);
        assert_eq!(value["result"]["stderr"], "write refused");
    }

    #[tokio::test]
    async fn lifecycle_running_finished_failed_cancelled() {
        let store = JobStore::new();
        store.insert_running("local", "a", "real-repo-run", idle_handle());
        assert_eq!(store.get("local", "a").unwrap()["status"], RUNNING);
        assert_eq!(store.running_count(), 1);
        store.finish("a", Ok(json!({"ok": true})));
        let a = store.get("local", "a").unwrap();
        assert_eq!(a["status"], FINISHED);
        assert_eq!(a["result"]["ok"], true);
        assert!(a["finished_at"].is_number());

        store.insert_running("local", "b", "real-repo-run", idle_handle());
        store.finish(
            "b",
            Err(ApiError::new(
                axum::http::StatusCode::CONFLICT,
                "AGENTIC_DISABLED",
                "off",
            )),
        );
        let b = store.get("local", "b").unwrap();
        assert_eq!(b["status"], FAILED);
        assert_eq!(b["error"]["http_status"], 409);
        assert_eq!(b["error"]["detail"]["code"], "AGENTIC_DISABLED");

        store.insert_running("local", "c", "real-repo-run", tokio::spawn(std::future::pending()));
        let (c, changed) = store.cancel("local", "c").unwrap();
        assert_eq!(c["status"], CANCELLED);
        assert!(changed, "a running job is cancelled by this call");
        // Cancelling a job that already ended changes nothing and says so.
        let (again, changed) = store.cancel("local", "c").unwrap();
        assert_eq!((again["status"].as_str(), changed), (Some(CANCELLED), false));
        let (finished, changed) = store.cancel("local", "a").unwrap();
        assert_eq!((finished["status"].as_str(), changed), (Some(FINISHED), false));
        // A late finish after cancel does not resurrect the job.
        let mut completed = false;
        store.finish("c", Ok(json!({})));
        store.annotate_completion("c", |_| completed = true);
        assert!(!completed, "a cancelled job cannot enqueue completion suggestions");
        assert_eq!(store.get("local", "c").unwrap()["status"], CANCELLED);
        assert!(store.cancel("local", "nope").is_none());
        assert_eq!(store.list("local").len(), 3);
    }

    #[tokio::test]
    async fn cancel_owner_stops_only_that_owners_running_jobs() {
        let store = JobStore::new();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let held = tokio::spawn(async move {
            let _tx = tx;
            std::future::pending::<()>().await;
        });
        store.insert_running("user_a", "a1", "real-repo-run", held);
        store.insert_running("user_a", "a2", "real-repo-run", idle_handle());
        store.finish("a2", Ok(json!({"ok": true})));
        store.insert_running("user_b", "b1", "real-repo-run", tokio::spawn(std::future::pending()));

        assert_eq!(store.cancel_owner("user_a"), 1, "only the running job stops");
        assert_eq!(store.get("user_a", "a1").unwrap()["status"], CANCELLED);
        assert_eq!(store.get("user_a", "a2").unwrap()["status"], FINISHED);
        assert_eq!(store.get("user_b", "b1").unwrap()["status"], RUNNING);
        // The task was aborted: its end of the channel was dropped.
        assert!(rx.await.is_err());
        assert_eq!(store.cancel_owner("user_a"), 0);
        assert_eq!(store.cancel_owner("nobody"), 0);
    }

    #[tokio::test]
    async fn completion_annotations_require_a_durably_finished_result() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.json");
        let store = JobStore::open(&path).unwrap();
        let id = "d".repeat(32);
        store
            .try_insert_running("local", &id, "real-repo-run", idle_handle())
            .unwrap();
        let mut completed = false;
        store.annotate_completion(&id, |_| completed = true);
        assert!(!completed, "running jobs have no completed outcome");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        store.finish(&id, Ok(json!({"ok":true})));
        let failed = store.get("local", &id).unwrap();
        assert_eq!(failed["error"]["detail"]["code"], "JOB_PERSIST_FAILED");
        store.annotate_completion(&id, |_| completed = true);
        assert!(!completed, "failed durable completion cannot enqueue memory work");
        assert!(failed["result"]["memory_suggestion"].is_null());
    }

    #[tokio::test]
    async fn terminal_jobs_are_evicted_beyond_the_cap_but_running_ones_never() {
        let store = JobStore::new();
        store.insert_running(
            "local",
            "keep-running",
            "real-repo-run",
            tokio::spawn(std::future::pending()),
        );
        for i in 0..(MAX_RETAINED_JOBS + 5) {
            let id = format!("j{i:03}");
            store.insert_running("local", &id, "real-repo-run", idle_handle());
            store.finish(&id, Ok(json!({})));
        }
        let ids: Vec<String> = store
            .list("local")
            .iter()
            .map(|j| j["job_id"].as_str().unwrap().to_string())
            .collect();
        assert!(ids.contains(&"keep-running".to_string()));
        assert!(ids.len() <= MAX_RETAINED_JOBS + 1);
        assert!(!ids.contains(&"j000".to_string()), "oldest terminal job evicted");
    }
}
