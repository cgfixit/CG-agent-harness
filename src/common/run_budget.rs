//! Pure timing inputs shared by console admission and the separate coding
//! process. No repository access, command execution or planner calls here.

use super::config::AppConfig;

pub(crate) const DEFAULT_GH_TIMEOUT_SEC: u64 = 30;
pub(crate) const DEFAULT_GH_RETRIES: u32 = 2;
pub const DEFAULT_CLONE_TIMEOUT_SEC: u64 = 120;
// One version check per child. A cold gh on a contended runner can take >10 s (#700).
pub const VERSION_CHECK_ATTEMPTS: u32 = 2;
pub const VERSION_CHECK_TIMEOUT_SEC: u64 = 30;
pub const VERSION_CHECK_RETRY_DELAY_SEC: u64 = 1;
pub const GIT_VALIDATE_TIMEOUT_SEC: u64 = 30;
pub const GIT_OP_TIMEOUT_SEC: u64 = 30;
pub const OLLAMA_SHOW_TIMEOUT_SEC: u64 = 5;
pub const TOOLCHAIN_PROBE_SEC: u64 = 30;

/// Sleep before retry `attempt + 1` of a read: 2 s, 4 s, 8 s ... capped.
pub fn retry_backoff_sec(attempt: u32) -> f64 {
    (2.0f64 * 2f64.powi(attempt as i32 - 1)).min(30.0)
}

/// The version check, context reads, clone and two validated git calls
/// (origin and manifest HEAD). Stop before summing an extreme retry count
/// when the clone attempts alone reach the cap.
pub(crate) fn git_bounds_sec(gh_timeout_sec: u64, gh_retries: u32, reads: u64, cap: u64) -> u64 {
    let attempts = u64::from(gh_retries) + 1;
    let clone_floor = attempts.saturating_mul(DEFAULT_CLONE_TIMEOUT_SEC);
    if clone_floor >= cap {
        return clone_floor;
    }
    let backoff = (1..=gh_retries).map(retry_backoff_sec).sum::<f64>().ceil() as u64;
    let gh_read = attempts.saturating_mul(gh_timeout_sec).saturating_add(backoff);
    let version_check = u64::from(VERSION_CHECK_ATTEMPTS) * VERSION_CHECK_TIMEOUT_SEC
        + u64::from(VERSION_CHECK_ATTEMPTS - 1) * VERSION_CHECK_RETRY_DELAY_SEC;
    version_check
        .saturating_add(gh_read.saturating_mul(reads))
        .saturating_add(clone_floor.saturating_add(backoff))
        .saturating_add(2 * (GIT_VALIDATE_TIMEOUT_SEC + GIT_OP_TIMEOUT_SEC))
}

/// Time outside the per-iteration planner, verification and retrieval timers.
/// A PR reads its description and diff. An issue needs only one read.
pub(crate) struct RunSetup {
    pub pr: bool,
    pub issue: bool,
    pub cloud: bool,
    pub compiles: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("run setup reserves {required}s and must stay below {cap}s. Lower agentic.gh_timeout_sec or agentic.gh_retries and restart the console")]
pub(crate) struct SetupOverflow {
    pub required: u64,
    pub cap: u64,
}

impl RunSetup {
    pub fn check(&self, cfg: &AppConfig, iterations: u64, cap: u64) -> Result<(), SetupOverflow> {
        let reads = if self.pr { 2 } else { u64::from(self.issue) };
        let timeout = cfg.u64_or("agentic.gh_timeout_sec", DEFAULT_GH_TIMEOUT_SEC);
        let retries = u32::try_from(cfg.u64_or("agentic.gh_retries", DEFAULT_GH_RETRIES.into())).unwrap_or(u32::MAX);
        let mut seconds = git_bounds_sec(timeout, retries, reads, cap);
        if !self.cloud && cfg.str_or("agentic.deepagent_github.provider", "ollama") == "ollama" {
            seconds = seconds.saturating_add(iterations.saturating_add(1).saturating_mul(OLLAMA_SHOW_TIMEOUT_SEC));
        }
        if self.compiles {
            seconds = seconds.saturating_add(TOOLCHAIN_PROBE_SEC);
        }
        if seconds >= cap {
            return Err(SetupOverflow { required: seconds, cap });
        }
        Ok(())
    }
}
