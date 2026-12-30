//! Persisted recurring agent jobs. At-most-once per occurrence across restart.
//!
//! A schedule stores the same validated `AgentRunRequest` body as
//! `POST /api/agent/jobs`. Fire re-runs `prepare_run` so unreviewed/unbound
//! goals fail closed and write authorization cannot widen. `confirm` is never
//! defaulted.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::common::errors::{HarnessError, Result};
use crate::server::schemas::{AgentRunRequest, Validate};

pub const ACTIVE: &str = "active";
pub const CANCELLED: &str = "cancelled";

/// Result of one schedule occurrence after the row is still the due one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// `start_job` accepted a run handle.
    Accepted,
    /// The owner can no longer run automation.
    Revoked,
    /// The stored request or the run gate refused this occurrence.
    Refused,
}
use super::schedule_time::Occurrence;
pub use super::schedule_time::ScheduleSpec;

#[derive(Debug, Clone)]
pub struct Settings {
    pub poll_interval_ms: u64,
    pub dispatch_grace_secs: u64,
    pub preview_ttl_secs: u64,
    pub max_previews: usize,
    pub max_schedules: usize,
}
impl Settings {
    pub fn from_config(cfg: &crate::common::config::AppConfig) -> Result<Self> {
        if cfg.get("scheduling").is_some_and(|v| !v.is_mapping()) {
            return Err(HarnessError::harness_config("scheduling must be a mapping"));
        }
        let defaults = crate::common::config::AppConfig::from_str(
            crate::common::config::AppConfig::embedded_default(),
            Path::new("defaults"),
        )?;
        let get = |name: &str, min: u64, max: u64| -> Result<u64> {
            let key = format!("scheduling.{name}");
            cfg.get(&key)
                .or_else(|| defaults.get(&key))
                .and_then(|v| v.as_u64())
                .filter(|v| (min..=max).contains(v))
                .ok_or_else(|| HarnessError::harness_config(format!("{key} must be an integer from {min} to {max}")))
        };
        Ok(Self {
            poll_interval_ms: get("poll_interval_ms", 250, 5000)?,
            dispatch_grace_secs: get("dispatch_grace_secs", 5, 30)?,
            preview_ttl_secs: get("preview_ttl_secs", 30, 900)?,
            max_previews: get("max_previews", 1, 128)? as usize,
            max_schedules: get("max_schedules", 1, 128)? as usize,
        })
    }
}
impl Default for Settings {
    fn default() -> Self {
        Self::from_config(
            &crate::common::config::AppConfig::from_str("{}", Path::new("defaults")).expect("empty configuration"),
        )
        .expect("valid shipped scheduling defaults")
    }
}

#[derive(Clone)]
struct Preview {
    owner: String,
    spec: ScheduleSpec,
    request: Value,
    anchor: f64,
    expires: f64,
    occurrences: Vec<Occurrence>,
}
const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Schedule {
    pub schedule_id: String,
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub schedule: Option<ScheduleSpec>,
    #[serde(default)]
    pub next_occurrence_id: String,
    #[serde(default)]
    pub last_occurrence_id: Option<String>,
    #[serde(default)]
    pub last_dispatch: Option<String>,
    #[serde(default)]
    pub interval_secs: u64,
    pub request: Value,
    pub next_fire_at: f64,
    pub last_fired_at: Option<f64>,
    pub created_at: f64,
    pub status: String,
    #[serde(default)]
    pub owner: String,
}

impl Schedule {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("finite validated schedule")
    }
}

pub struct ScheduleStore {
    inner: Mutex<BTreeMap<String, Schedule>>,
    path: Option<PathBuf>,
    pub settings: Settings,
    previews: Mutex<BTreeMap<String, Preview>>,
}

#[cfg(test)]
impl Default for ScheduleStore {
    fn default() -> Self {
        Self {
            inner: Mutex::new(BTreeMap::new()),
            path: None,
            settings: Settings::default(),
            previews: Mutex::new(BTreeMap::new()),
        }
    }
}

impl ScheduleStore {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_at(path, crate::common::now_ts(), Settings::default())
    }

    pub fn open_at(path: &Path, now: f64, settings: Settings) -> Result<Self> {
        prepare_store_dir(path, "schedule")?;
        let mut rows = BTreeMap::new();
        if let Some(text) = read_store_text(path, "schedule")? {
            let mut parsed: Vec<Schedule> = serde_json::from_str(&text)
                .map_err(|_| HarnessError::harness_config("schedule file is invalid; preserve it for inspection"))?;
            // Only active schedules count against a lowered limit: `create_spec`
            // already drops cancelled and exhausted rows for room, so they must
            // not stop the server from starting. The file keeps them until the
            // next write.
            if parsed.len() > settings.max_schedules {
                parsed.retain(|row| row.status == ACTIVE);
            }
            if parsed.len() > settings.max_schedules {
                return Err(HarnessError::harness_config("schedule inventory exceeds its bound"));
            }
            for mut row in parsed {
                if !crate::common::is_lower_hex(&row.schedule_id, 32) {
                    return Err(HarnessError::harness_config("invalid recovered schedule identifier"));
                }
                if ![ACTIVE, CANCELLED, "exhausted"].contains(&row.status.as_str()) {
                    return Err(HarnessError::harness_config("invalid recovered schedule status"));
                }
                if !row.next_fire_at.is_finite()
                    || !row.created_at.is_finite()
                    || row.created_at < 0.0
                    || row.next_fire_at <= row.created_at
                    || row.last_fired_at.is_some_and(|v| !v.is_finite() || v < 0.0)
                    || (!row.owner.is_empty() && !crate::server::structured_memory::valid_owner(&row.owner))
                {
                    return Err(HarnessError::harness_config("invalid recovered schedule metadata"));
                }
                let spec = match (row.schema_version, &row.schedule) {
                    (0, None) => ScheduleSpec::Interval {
                        seconds: row.interval_secs,
                    },
                    (1, Some(spec)) => spec.clone(),
                    _ => {
                        return Err(HarnessError::harness_config(
                            "unsupported schedule schema; preserve it for inspection",
                        ))
                    }
                };
                spec.validate()?;
                if row.schema_version == 0 {
                    row.next_occurrence_id = format!(
                        "interval:{:.0}",
                        (row.next_fire_at - row.created_at) / row.interval_secs as f64
                    );
                    row.schedule = Some(spec.clone());
                    row.schema_version = 1;
                }
                if row.next_occurrence_id.is_empty() || row.next_occurrence_id.len() > 128 {
                    return Err(HarnessError::harness_config("invalid recovered occurrence identity"));
                }
                // Recovery never dispatches elapsed work, even within grace.
                if row.status == ACTIVE && row.next_fire_at <= now {
                    row.last_fired_at = Some(row.next_fire_at);
                    row.last_occurrence_id = Some(row.next_occurrence_id.clone());
                    row.last_dispatch = Some("skipped_downtime".into());
                    match spec.next(now, row.created_at) {
                        Ok(next) => {
                            row.next_fire_at = next.at;
                            row.next_occurrence_id = next.identity;
                        }
                        Err(_) => row.status = "exhausted".into(),
                    }
                }
                if rows.contains_key(&row.schedule_id) {
                    return Err(HarnessError::harness_config("duplicate recovered schedule identifier"));
                }
                rows.insert(row.schedule_id.clone(), row);
            }
        }
        let store = Self {
            inner: Mutex::new(rows),
            path: Some(path.to_path_buf()),
            settings,
            previews: Mutex::new(BTreeMap::new()),
        };
        store.persist(&store.inner.lock().unwrap_or_else(|p| p.into_inner()))?;
        Ok(store)
    }

    fn persist(&self, rows: &BTreeMap<String, Schedule>) -> Result<()> {
        if let Some(path) = &self.path {
            let list: Vec<&Schedule> = rows.values().collect();
            let bytes = serde_json::to_vec(&list)?;
            if bytes.len() > MAX_FILE_BYTES {
                return Err(HarnessError::harness_config(
                    "schedule evidence exceeds its durable bound",
                ));
            }
            crate::common::atomic::write_atomic(path, &bytes, Some(0o600))?;
        }
        Ok(())
    }

    /// Test-only interval constructor; HTTP activation always requires a preview.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create(&self, interval_secs: u64, request: Value, owner: &str, now: f64) -> Result<Schedule> {
        self.create_spec(
            ScheduleSpec::Interval { seconds: interval_secs },
            request,
            owner,
            now,
            now,
            &|| true,
        )
    }

    /// `owner_live` is asked under the lock `cancel_owner` takes: an account
    /// change either finds this row and cancels it, or is seen here.
    fn create_spec(
        &self,
        spec: ScheduleSpec,
        request: Value,
        owner: &str,
        anchor: f64,
        now: f64,
        owner_live: &dyn Fn() -> bool,
    ) -> Result<Schedule> {
        if !crate::server::structured_memory::valid_owner(owner) {
            return Err(HarnessError::harness_config("invalid schedule owner"));
        }
        let next = spec.next(now, anchor)?;
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !owner_live() {
            return Err(HarnessError::new(
                "AUTH_REQUIRED",
                "The account was disabled, deleted or lost coding access before this schedule was stored; nothing was scheduled.",
            ));
        }
        let previous = g.clone();
        if g.len() >= self.settings.max_schedules {
            g.retain(|_, s| s.status == ACTIVE);
        }
        if g.len() >= self.settings.max_schedules {
            return Err(HarnessError::new("SCHEDULE_LIMIT", "too many active schedules"));
        }
        let schedule = Schedule {
            schedule_id: crate::common::random_hex(16),
            schema_version: 1,
            interval_secs: match spec {
                ScheduleSpec::Interval { seconds } => seconds,
                _ => 0,
            },
            schedule: Some(spec),
            next_fire_at: next.at,
            next_occurrence_id: next.identity,
            last_occurrence_id: None,
            last_dispatch: None,
            request,
            last_fired_at: None,
            created_at: anchor,
            status: ACTIVE.into(),
            owner: owner.to_string(),
        };
        g.insert(schedule.schedule_id.clone(), schedule.clone());
        if let Err(e) = self.persist(&g) {
            *g = previous;
            return Err(e);
        }
        Ok(schedule)
    }

    pub fn preview(&self, spec: ScheduleSpec, request: Value, owner: &str, now: f64) -> Result<Value> {
        if !crate::server::structured_memory::valid_owner(owner) {
            return Err(HarnessError::harness_config("invalid schedule owner"));
        }
        let mut occurrences = Vec::new();
        let mut after = now;
        for _ in 0..5 {
            let occurrence = spec.next(after, now)?;
            after = occurrence.at;
            occurrences.push(occurrence);
        }
        let expires = (now + self.settings.preview_ttl_secs as f64).min(occurrences[0].at);
        let mut previews = self.previews.lock().unwrap_or_else(|p| p.into_inner());
        previews.retain(|_, p| p.expires > now);
        if previews.len() >= self.settings.max_previews {
            return Err(HarnessError::new(
                "SCHEDULE_PREVIEW_LIMIT",
                "too many unexpired schedule previews",
            ));
        }
        let token = crate::common::random_hex(16);
        let result = json!({"preview_id":token,"schema_version":1,"schedule":spec,"expires_at":expires,"occurrences":occurrences});
        previews.insert(
            token,
            Preview {
                owner: owner.into(),
                spec,
                request,
                anchor: now,
                expires,
                occurrences,
            },
        );
        Ok(result)
    }

    pub fn activate(
        &self,
        id: &str,
        spec: ScheduleSpec,
        request: Value,
        owner: &str,
        now: f64,
        owner_live: &dyn Fn() -> bool,
    ) -> Result<Schedule> {
        let mut previews = self.previews.lock().unwrap_or_else(|p| p.into_inner());
        let p = previews
            .get(id)
            .filter(|p| {
                p.owner == owner && p.expires > now && now >= p.anchor && p.spec == spec && p.request == request
            })
            .ok_or_else(|| {
                HarnessError::new(
                    "SCHEDULE_PREVIEW_REQUIRED",
                    "Preview this exact request again before activation",
                )
            })?;
        if p.occurrences[0].at <= now {
            return Err(HarnessError::new("SCHEDULE_PREVIEW_REQUIRED", "Preview expired"));
        }
        let created = self.create_spec(spec, request, owner, p.anchor, now, owner_live)?;
        previews.remove(id);
        Ok(created)
    }

    pub fn get(&self, owner: &str, id: &str) -> Option<Schedule> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .filter(|s| !owner.is_empty() && s.owner == owner)
            .cloned()
    }

    pub fn list(&self, owner: &str) -> Vec<Schedule> {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut v: Vec<Schedule> = g
            .values()
            .filter(|s| !owner.is_empty() && s.owner == owner)
            .cloned()
            .collect();
        v.sort_by(|a, b| {
            b.created_at
                .partial_cmp(&a.created_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        v
    }

    /// Cancel an active schedule. Returns the row and whether this call
    /// cancelled it: an exhausted or already-cancelled row is returned as it
    /// is, unchanged and unsaved, or None if unknown.
    pub fn cancel(&self, owner: &str, id: &str) -> Result<Option<(Schedule, bool)>> {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let (previous, out) = match g.get_mut(id).filter(|s| !owner.is_empty() && s.owner == owner) {
            Some(s) if s.status != ACTIVE => return Ok(Some((s.clone(), false))),
            Some(s) => {
                let previous = s.status.clone();
                s.status = CANCELLED.into();
                (previous, s.clone())
            }
            None => return Ok(None),
        };
        if let Err(e) = self.persist(&g) {
            if let Some(s) = g.get_mut(id) {
                s.status = previous;
            }
            return Err(e);
        }
        Ok(Some((out, true)))
    }

    /// Cancel every active row for this owner. A foreign owner is left alone.
    pub fn cancel_owner(&self, owner: &str) -> Result<usize> {
        if !crate::server::structured_memory::valid_owner(owner) {
            return Ok(0);
        }
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let previous = g.clone();
        let mut count = 0;
        for row in g.values_mut() {
            if row.owner == owner && row.status == ACTIVE {
                row.status = CANCELLED.into();
                count += 1;
            }
        }
        if count == 0 {
            return Ok(0);
        }
        if let Err(error) = self.persist(&g) {
            *g = previous;
            return Err(error);
        }
        Ok(count)
    }

    /// Active schedules whose next occurrence is due at `now`.
    pub fn due(&self, now: f64) -> Vec<Schedule> {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.values()
            .filter(|s| s.status == ACTIVE && now + f64::EPSILON >= s.next_fire_at)
            .cloned()
            .collect()
    }

    /// `gate` runs before the occurrence is consumed. `start` runs only after
    /// that consumption is durable, and only when the gate accepted a timely
    /// occurrence. `last_dispatch = attempted` is written only when `start`
    /// returns [`DispatchOutcome::Accepted`]. While `start` runs the durable
    /// row says `start_unconfirmed`: a crash there, or a failed second write,
    /// must not leave a started job recorded as refused.
    pub fn consume_and_dispatch(
        &self,
        due: &Schedule,
        now: f64,
        gate: impl FnOnce() -> DispatchOutcome,
        start: impl FnOnce() -> DispatchOutcome,
    ) -> Option<DispatchOutcome> {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let row = g.get_mut(&due.schedule_id)?;
        if row.status != ACTIVE
            || row.next_fire_at != due.next_fire_at
            || row.next_occurrence_id != due.next_occurrence_id
            || now < row.next_fire_at
            || !now.is_finite()
        {
            return None;
        }
        let outcome = gate();
        if outcome == DispatchOutcome::Revoked {
            let previous = row.clone();
            row.status = CANCELLED.into();
            row.last_dispatch = Some("skipped_revoked".into());
            row.last_fired_at = Some(row.next_fire_at);
            row.last_occurrence_id = Some(row.next_occurrence_id.clone());
            if self.persist(&g).is_err() {
                g.insert(due.schedule_id.clone(), previous);
                return None;
            }
            return Some(DispatchOutcome::Revoked);
        }
        let previous = row.clone();
        let timely = now - row.next_fire_at <= self.settings.dispatch_grace_secs as f64;
        row.last_fired_at = Some(row.next_fire_at);
        row.last_occurrence_id = Some(row.next_occurrence_id.clone());
        let reserved = if outcome == DispatchOutcome::Refused {
            "skipped_refused"
        } else if !timely {
            "skipped_late"
        } else {
            "start_unconfirmed"
        };
        row.last_dispatch = Some(reserved.into());
        match row.schedule.as_ref()?.next(now, row.created_at) {
            Ok(next) => {
                row.next_fire_at = next.at;
                row.next_occurrence_id = next.identity;
            }
            Err(_) => row.status = "exhausted".into(),
        }
        if self.persist(&g).is_err() {
            g.insert(due.schedule_id.clone(), previous);
            return None;
        }
        if outcome == DispatchOutcome::Refused || !timely {
            return (outcome == DispatchOutcome::Refused).then_some(DispatchOutcome::Refused);
        }
        let started = start();
        if let Some(row) = g.get_mut(&due.schedule_id) {
            match started {
                DispatchOutcome::Accepted => row.last_dispatch = Some("attempted".into()),
                DispatchOutcome::Revoked => {
                    row.status = CANCELLED.into();
                    row.last_dispatch = Some("skipped_revoked".into());
                }
                DispatchOutcome::Refused => row.last_dispatch = Some("skipped_refused".into()),
            }
        }
        if let Err(error) = self.persist(&g) {
            // `start` already ran and cannot be undone. Memory holds the
            // outcome; the durable row keeps the reservation written above.
            tracing::warn!(
                schedule_id = %due.schedule_id,
                code = %error.code,
                "schedule outcome was not persisted; the durable row still reads its reservation"
            );
        }
        Some(started)
    }

    #[cfg(test)]
    fn mark_attempted(&self, id: &str, now: f64) -> Option<DispatchOutcome> {
        let due = self.get("local", id)?;
        self.consume_and_dispatch(&due, now, || DispatchOutcome::Accepted, || DispatchOutcome::Accepted)
    }
}

/// Create the store's parent as a real, owner-only directory. `what` names the
/// store in refusals; the console job file shares this rule (`agent_jobs`).
pub(super) fn prepare_store_dir(path: &Path, what: &str) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Err(HarnessError::harness_config(format!(
            "{what} file must be a regular file"
        )));
    };
    std::fs::create_dir_all(parent)?;
    let metadata = std::fs::symlink_metadata(parent)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(HarnessError::harness_config(format!(
            "{what} directory must be a real directory"
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Bounded read of a regular, non-linked store file; a FIFO or device is
/// refused rather than blocking startup. `None` when the file is absent.
pub(super) fn read_store_text(path: &Path, what: &str) -> Result<Option<String>> {
    use std::io::Read;
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(HarnessError::harness_config(format!(
            "{what} file must be a regular non-linked file"
        )));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(HarnessError::harness_config(format!(
            "{what} file must be a regular non-linked file"
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    let mut text = String::new();
    file.take(MAX_FILE_BYTES as u64 + 1).read_to_string(&mut text)?;
    if text.len() > MAX_FILE_BYTES {
        return Err(HarnessError::harness_config(format!("{what} file exceeds its bound")));
    }
    Ok(Some(text))
}

/// Fire-time parse of a stored row: the same `Validate` pass `ValidJson`
/// applies on `POST /api/agent/jobs`, so a row that stopped validating after
/// it was created (a tightened `read_files` rule, a changed branch prefix) is
/// refused rather than run with the failing field dropped.
pub fn parse_request(value: &Value) -> crate::common::errors::Result<AgentRunRequest> {
    let invalid = || {
        HarnessError::new(
            "INVALID_SCHEDULE_REQUEST",
            "stored schedule request is not a valid agent job",
        )
    };
    let request: AgentRunRequest = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    // A stored row is not proof it passed `AgentScheduleCreate::validate`: a
    // recovered or older file can hold one with no goal binding, and
    // `prepare_run` treats a missing binding as nothing to check.
    if request.goal_stage.is_none() || !request.validate().is_empty() {
        return Err(invalid());
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> Value {
        json!({
            "instruction": "Review the arithmetic implementation",
            "branch": "grok/sched-fixture",
            "commit_message": "Review the arithmetic implementation",
            "reason": "scheduled",
            "confirm": true,
            "goal_stage": {"session_id": "aaaaaaaaaaaa", "stage_id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"} // DevSkim: ignore DS173237 because this is a 32-hex stage_id fixture, not a credential.
        })
    }

    #[test]
    fn fire_time_parse_refuses_a_row_without_a_goal_binding() {
        assert!(parse_request(&req()).is_ok());
        let mut unbound = req();
        unbound.as_object_mut().unwrap().remove("goal_stage");
        assert_eq!(parse_request(&unbound).unwrap_err().code, "INVALID_SCHEDULE_REQUEST");
    }

    #[test]
    fn one_minute_fixture_does_not_double_fire_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedules.json");
        let store = ScheduleStore::open(&path).unwrap();
        let t0 = 1_000_000.0;
        let created = store.create(60, req(), "local", t0).unwrap();
        assert_eq!(created.next_fire_at, t0 + 60.0);
        assert!(store.due(t0 + 30.0).is_empty(), "mid-window must not fire");
        drop(store);
        let recovered = ScheduleStore::open_at(&path, t0 + 30.0, Settings::default()).unwrap();
        assert!(recovered.due(t0 + 30.0).is_empty(), "restart mid-window must not fire");
        let due = recovered.due(t0 + 60.0);
        assert_eq!(due.len(), 1);
        recovered.mark_attempted(&created.schedule_id, t0 + 60.0);
        assert!(
            recovered.due(t0 + 60.0).is_empty(),
            "same occurrence must not fire twice"
        );
        assert!(recovered.due(t0 + 90.0).is_empty());
        let next = recovered.get("local", &created.schedule_id).unwrap();
        assert_eq!(next.last_fired_at, Some(t0 + 60.0));
        assert_eq!(next.next_fire_at, t0 + 120.0);
        recovered.cancel("local", &created.schedule_id).unwrap();
        assert!(recovered.due(t0 + 120.0).is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn missed_windows_are_skipped_not_caught_up() {
        let store = ScheduleStore::new();
        let t0 = 0.0;
        let created = store.create(60, req(), "local", t0).unwrap();
        // Process was down across three intervals.
        let now = t0 + 60.0 + 180.0;
        let due = store.due(now);
        assert_eq!(due.len(), 1);
        store.mark_attempted(&created.schedule_id, now);
        let next = store.get("local", &created.schedule_id).unwrap();
        assert!(next.next_fire_at > now);
        assert!(store.due(now).is_empty());
    }

    #[test]
    fn interval_below_one_minute_is_rejected() {
        let store = ScheduleStore::new();
        assert!(store.create(59, req(), "local", 0.0).is_err());
    }

    #[test]
    fn recovered_zero_interval_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedules.json");
        std::fs::write(
            &path,
            r#"[{"schedule_id":"0123456789abcdef0123456789abcdef","interval_secs":0,"request":{},"next_fire_at":1.0,"last_fired_at":null,"created_at":0.0,"status":"active","owner":"local"}]"#, // DevSkim: ignore DS173237 because this is a 32-hex schedule_id fixture, not a credential.
        )
        .unwrap();
        assert!(ScheduleStore::open(&path).is_err());
    }

    #[test]
    fn a_lowered_limit_counts_only_active_rows_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedules.json");
        let store = ScheduleStore::open(&path).unwrap();
        let ids: Vec<String> = (0..3)
            .map(|i| store.create(60, req(), "local", i as f64).unwrap().schedule_id)
            .collect();
        store.cancel("local", &ids[0]).unwrap();
        store.cancel("local", &ids[1]).unwrap();
        let lowered = |max_schedules| Settings {
            max_schedules,
            ..Settings::default()
        };
        // Three rows, one active: a limit of one starts and keeps that one.
        let reopened = ScheduleStore::open_at(&path, 10.0, lowered(1)).unwrap();
        let rows = reopened.list("local");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].schedule_id.as_str(), rows[0].status.as_str()),
            (ids[2].as_str(), ACTIVE)
        );
        // Two active rows over a limit of one is still refused.
        let again = ScheduleStore::open(&path).unwrap();
        again.create(60, req(), "local", 5.0).unwrap();
        assert!(ScheduleStore::open_at(&path, 10.0, lowered(1)).is_err());
    }

    /// Only an active row is cancelled: an exhausted or already-cancelled
    /// row is returned as it is, with nothing saved, and says so.
    #[test]
    fn cancel_changes_only_an_active_row() {
        let store = ScheduleStore::new();
        let id = store.create(60, req(), "local", 0.0).unwrap().schedule_id;
        let (row, changed) = store.cancel("local", &id).unwrap().unwrap();
        assert_eq!((row.status.as_str(), changed), (CANCELLED, true));
        let (row, changed) = store.cancel("local", &id).unwrap().unwrap();
        assert_eq!((row.status.as_str(), changed), (CANCELLED, false));
        let spent = store.create(60, req(), "local", 1.0).unwrap().schedule_id;
        store.inner.lock().unwrap().get_mut(&spent).unwrap().status = "exhausted".into();
        let (row, changed) = store.cancel("local", &spent).unwrap().unwrap();
        assert_eq!((row.status.as_str(), changed), ("exhausted", false));
        assert_eq!(store.get("local", &spent).unwrap().status, "exhausted");
        assert!(store.cancel("someone-else", &spent).unwrap().is_none());
    }

    #[test]
    fn cancelled_rows_do_not_grow_inventory_past_the_bound() {
        let store = ScheduleStore::new();
        let mut last = String::new();
        for i in 0..store.settings.max_schedules {
            last = store.create(60, req(), "local", i as f64).unwrap().schedule_id;
        }
        assert!(store.create(60, req(), "local", 32.0).is_err());
        store.cancel("local", &last).unwrap();
        assert!(store.create(60, req(), "local", 33.0).is_ok());
        assert!(store.list("local").len() <= store.settings.max_schedules);
        assert_eq!(
            store.list("local").iter().filter(|s| s.status == ACTIVE).count(),
            store.settings.max_schedules
        );
    }

    #[cfg(unix)]
    #[test]
    fn persist_failure_does_not_keep_a_created_or_consumed_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedules.json");
        let store = ScheduleStore::open(&path).unwrap();
        let created = store.create(60, req(), "local", 0.0).unwrap();
        // A directory at the target fails the atomic rename for every uid; a
        // read-only mode does not stop root (CAP_DAC_OVERRIDE).
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("occupied"), b"x").unwrap();
        assert!(store.create(60, req(), "local", 1.0).is_err());
        assert_eq!(store.list("local").len(), 1);
        assert!(store.mark_attempted(&created.schedule_id, 60.0).is_none());
        let still = store.get("local", &created.schedule_id).unwrap();
        assert_eq!(still.next_fire_at, 60.0);
        assert!(still.last_fired_at.is_none());
        assert!(store.cancel("local", &created.schedule_id).is_err());
        assert_eq!(store.get("local", &created.schedule_id).unwrap().status, ACTIVE);
    }
    #[test]
    fn preview_is_owner_bound_exact_expiring_and_single_use() {
        let store = ScheduleStore::new();
        let spec = ScheduleSpec::Interval { seconds: 60 };
        let p = store.preview(spec.clone(), req(), "local", 1000.0).unwrap();
        let id = p["preview_id"].as_str().unwrap();
        assert!(store
            .activate(id, spec.clone(), req(), "user_other", 1001.0, &|| true)
            .is_err());
        assert!(store
            .activate(id, spec.clone(), json!({}), "local", 1001.0, &|| true)
            .is_err());
        assert!(store
            .activate(id, spec.clone(), req(), "local", 999.0, &|| true)
            .is_err());
        assert!(store
            .activate(id, spec.clone(), req(), "local", 1060.0, &|| true)
            .is_err());
        let made = store
            .activate(id, spec.clone(), req(), "local", 1001.0, &|| true)
            .unwrap();
        assert_eq!(made.next_fire_at, 1060.0);
        assert!(store.activate(id, spec, req(), "local", 1001.0, &|| true).is_err());
    }

    #[test]
    fn stale_poll_clock_shift_cancel_and_restart_cannot_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedules.json");
        let store = ScheduleStore::open_at(&path, 0.0, Settings::default()).unwrap();
        let row = store.create(60, req(), "local", 1000.0).unwrap();
        assert_eq!(
            store.consume_and_dispatch(&row, 1060.0, || DispatchOutcome::Accepted, || DispatchOutcome::Accepted),
            Some(DispatchOutcome::Accepted)
        );
        assert_eq!(
            store.consume_and_dispatch(&row, 1120.0, || DispatchOutcome::Accepted, || DispatchOutcome::Accepted),
            None,
            "stale clone cannot consume next"
        );
        assert!(store.due(1040.0).is_empty(), "backward clock cannot replay");
        let due = store.due(1240.0).pop().unwrap();
        assert_eq!(
            store.consume_and_dispatch(&due, 1240.0, || DispatchOutcome::Accepted, || DispatchOutcome::Accepted),
            None,
            "forward jump skips missed work"
        );
        let advanced = store.get("local", &row.schedule_id).unwrap();
        assert_eq!(advanced.next_fire_at, 1300.0);
        drop(store);
        let store = ScheduleStore::open_at(&path, 1301.0, Settings::default()).unwrap();
        let recovered = store.get("local", &row.schedule_id).unwrap();
        assert_eq!(
            recovered.next_fire_at, 1360.0,
            "restart skips even a recently elapsed occurrence"
        );
        assert_eq!(recovered.last_dispatch.as_deref(), Some("skipped_downtime"));
        store.cancel("local", &row.schedule_id).unwrap();
        assert_eq!(
            store.consume_and_dispatch(
                &recovered,
                1360.0,
                || DispatchOutcome::Accepted,
                || DispatchOutcome::Accepted
            ),
            None
        );
    }

    #[test]
    fn revoked_owner_is_cancelled_and_not_attempted() {
        let store = ScheduleStore::new();
        let created = store.create(60, req(), "local", 1_000.0).unwrap();
        let due = store.due(1_060.0);
        assert_eq!(
            store.consume_and_dispatch(
                &due[0],
                1_060.0,
                || DispatchOutcome::Revoked,
                || { panic!("revoked occurrence must not start") }
            ),
            Some(DispatchOutcome::Revoked)
        );
        let row = store.get("local", &created.schedule_id).unwrap();
        assert_eq!(row.status, CANCELLED);
        assert_eq!(row.last_dispatch.as_deref(), Some("skipped_revoked"));
        assert!(store.due(1_060.0).is_empty());
        assert!(store.due(1_120.0).is_empty());
    }

    /// The row on disk while `start` runs is what a crash would leave behind.
    #[test]
    fn a_start_in_flight_is_not_durably_recorded_as_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedules.json");
        let store = ScheduleStore::open(&path).unwrap();
        let created = store.create(60, req(), "local", 1_000.0).unwrap();
        let due = store.due(1_060.0).remove(0);
        let mut in_flight = Vec::new();
        assert_eq!(
            store.consume_and_dispatch(
                &due,
                1_060.0,
                || DispatchOutcome::Accepted,
                || {
                    in_flight = std::fs::read(&path).unwrap();
                    DispatchOutcome::Accepted
                }
            ),
            Some(DispatchOutcome::Accepted)
        );
        let row = store.get("local", &created.schedule_id).unwrap();
        assert_eq!(row.last_dispatch.as_deref(), Some("attempted"));
        // Reopen what was durable mid-start, before the next occurrence is due.
        let crashed = dir.path().join("crashed.json");
        std::fs::write(&crashed, &in_flight).unwrap();
        let recovered = ScheduleStore::open_at(&crashed, 1_070.0, Settings::default()).unwrap();
        let row = recovered.get("local", &created.schedule_id).unwrap();
        assert_eq!(row.last_dispatch.as_deref(), Some("start_unconfirmed"));
        assert_eq!(row.last_fired_at, Some(1_060.0), "the occurrence stays consumed");
        assert!(recovered.due(1_070.0).is_empty(), "and is never dispatched again");
    }

    /// A failed write after `start` keeps the in-memory outcome and reports it.
    #[cfg(unix)]
    #[test]
    fn an_unpersisted_outcome_keeps_the_started_job_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedules.json");
        let store = ScheduleStore::open(&path).unwrap();
        let created = store.create(60, req(), "local", 1_000.0).unwrap();
        let due = store.due(1_060.0).remove(0);
        let outcome = store.consume_and_dispatch(
            &due,
            1_060.0,
            || DispatchOutcome::Accepted,
            || {
                // A directory at the target fails the atomic rename for every uid.
                std::fs::remove_file(&path).unwrap();
                std::fs::create_dir(&path).unwrap();
                std::fs::write(path.join("occupied"), b"x").unwrap();
                DispatchOutcome::Accepted
            },
        );
        assert_eq!(outcome, Some(DispatchOutcome::Accepted));
        let row = store.get("local", &created.schedule_id).unwrap();
        assert_eq!(row.last_dispatch.as_deref(), Some("attempted"));
        assert!(store.due(1_060.0).is_empty(), "the occurrence is not offered again");
    }

    #[test]
    fn refused_start_is_not_recorded_as_attempted() {
        let store = ScheduleStore::new();
        let created = store.create(60, req(), "user_owner", 1_000.0).unwrap();
        let other = store.create(60, req(), "user_other", 1_000.0).unwrap();
        let due = store
            .due(1_060.0)
            .into_iter()
            .find(|row| row.owner == "user_owner")
            .unwrap();
        assert_eq!(
            store.consume_and_dispatch(&due, 1_060.0, || DispatchOutcome::Accepted, || DispatchOutcome::Refused),
            Some(DispatchOutcome::Refused)
        );
        let row = store.get("user_owner", &created.schedule_id).unwrap();
        assert_ne!(row.last_dispatch.as_deref(), Some("attempted"));
        assert_eq!(row.last_dispatch.as_deref(), Some("skipped_refused"));
        assert_eq!(row.status, ACTIVE);
        assert_eq!(store.cancel_owner("user_owner").unwrap(), 1);
        assert_eq!(store.get("user_owner", &created.schedule_id).unwrap().status, CANCELLED);
        assert_eq!(store.get("user_other", &other.schedule_id).unwrap().status, ACTIVE);
        assert_eq!(store.cancel_owner("user_owner").unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn schedule_file_refuses_symlink_and_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedules.json");
        std::os::unix::fs::symlink(dir.path().join("absent"), &path).unwrap();
        assert!(ScheduleStore::open(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: `name` is a NUL-terminated path inside this temp directory.
        // mkfifo creates the FIFO and does not follow an existing node.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(ScheduleStore::open(&path).is_err());
    }

    #[test]
    fn legacy_interval_migrates_without_inventing_an_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schedules.json");
        let raw = json!([{"schedule_id":"0123456789abcdef0123456789abcdef","interval_secs":60,"request":{},"next_fire_at":1060.0,"last_fired_at":null,"created_at":1000.0,"status":"active"}]); // DevSkim: ignore DS173237 because this migration fixture is a public schedule ID, not a credential.
        std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
        let store = ScheduleStore::open_at(&path, 1030.0, Settings::default()).unwrap();
        assert!(store.list("local").is_empty());
        let persisted: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(persisted[0]["schema_version"], 1);
        assert_eq!(persisted[0]["owner"], "");
        assert_eq!(persisted[0]["next_fire_at"], 1060.0);
        assert_eq!(persisted[0]["schedule"]["seconds"], 60);
    }

    #[test]
    fn malformed_tuning_and_preview_pressure_fail_closed() {
        use crate::common::config::AppConfig;
        for yaml in [
            "scheduling: {poll_interval_ms: 0}",
            "scheduling: {max_previews: 129}",
            "scheduling: {dispatch_grace_secs: '5'}",
        ] {
            assert!(Settings::from_config(&AppConfig::from_str(yaml, Path::new("fixture")).unwrap()).is_err());
        }
        let mut store = ScheduleStore::new();
        store.settings.max_previews = 1;
        assert!(store
            .preview(ScheduleSpec::Interval { seconds: 60 }, req(), "local", 1000.0)
            .is_ok());
        assert!(store
            .preview(ScheduleSpec::Interval { seconds: 60 }, req(), "local", 1001.0)
            .is_err());
        assert!(store
            .preview(ScheduleSpec::Interval { seconds: 60 }, req(), "local", 1061.0)
            .is_ok());
    }
}
