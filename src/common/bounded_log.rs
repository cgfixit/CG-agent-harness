//! Two-generation JSONL retention, serialized between cooperating writers.
use super::{config::AppConfig, file_lease::FileLease};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A busy lease is retried until `deadline` before the record is refused.
/// The agentic child and the server append to one audit file, so a momentary
/// overlap must not drop either writer's evidence. The deadline is fixed by the
/// caller at submission time, so a record that already queued behind other
/// writers does not earn a fresh window of its own, and an unavailable sink
/// never holds a request past the configured bound.
fn acquire_lease(path: &Path, deadline: Instant, retry: Duration) -> std::io::Result<FileLease> {
    loop {
        match FileLease::acquire(path, true) {
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                // Never sleep past the deadline: the configured wait is the bound
                // even when the retry interval is coarser than what remains.
                std::thread::sleep(retry.min(deadline.saturating_duration_since(Instant::now())));
            }
            other => return other,
        }
    }
}

pub fn limit(cfg: &AppConfig) -> u64 {
    cfg.limit("logging.max_file_bytes")
}

/// Retention bound plus the lease-wait policy for one JSONL sink, from the
/// shipped `logging.*` keys.
#[derive(Debug, Clone, Copy)]
pub struct Retention {
    pub max_bytes: u64,
    /// How long a submitted record may wait for a busy lease, measured from
    /// submission (before any in-process queueing), before it is refused.
    pub lease_wait: Duration,
    pub lease_retry: Duration,
}

pub fn retention(cfg: &AppConfig) -> Retention {
    Retention {
        max_bytes: limit(cfg),
        lease_wait: Duration::from_millis(cfg.limit("logging.audit_lease_wait_ms")),
        lease_retry: Duration::from_millis(cfg.limit("logging.audit_lease_retry_ms")),
    }
}
fn adjacent(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}
/// Nonblocking append: a busy lease is refused immediately.
pub fn append(path: &Path, line: &str, max_bytes: u64) -> std::io::Result<()> {
    append_until(path, line, max_bytes, Instant::now(), Duration::from_millis(1))
}

/// Append, waiting for a busy lease until `deadline` (polling every `retry`).
pub fn append_until(
    path: &Path,
    line: &str,
    max_bytes: u64,
    deadline: Instant,
    retry: Duration,
) -> std::io::Result<()> {
    if line.len() as u64 + 1 > max_bytes {
        return Err(std::io::Error::other("log record exceeds retention bound"));
    }
    // The audit and spend paths are operator-configured, not HTTP fields;
    // refuse traversal anyway, before creating any directory, so a tainted
    // config/home value cannot create directories elsewhere.
    let Some(path) = super::refuse_parent_components(path) else {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "log path must not contain parent-directory components",
        ));
    };
    let path = path.as_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _lease = acquire_lease(&adjacent(path, ".lock"), deadline, retry)?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true).read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("log is not a regular file"));
    }
    // A record cut short (ENOSPC, a kill mid-write) leaves no newline; the next
    // record starts on its own line instead of merging into that one.
    let mut torn = unterminated(&mut file)?;
    if file
        .metadata()?
        .len()
        .saturating_add(line.len() as u64 + 1 + u64::from(torn))
        > max_bytes
    {
        drop(file);
        let previous = adjacent(path, ".1");
        // Only this documented retention file is removed; the current log
        // remains intact if the rename fails.
        match std::fs::remove_file(&previous) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        std::fs::rename(path, &previous)?;
        file = options.open(path)?;
        torn = false;
    }
    // One write per record, so the newline cannot be lost apart from it.
    let mut record = Vec::with_capacity(line.len() + 2);
    if torn {
        record.push(b'\n');
    }
    record.extend_from_slice(line.as_bytes());
    record.push(b'\n');
    file.write_all(&record)
}

fn unterminated(file: &mut std::fs::File) -> std::io::Result<bool> {
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    let mut last = [0u8; 1];
    file.seek(SeekFrom::End(-1))?;
    file.read_exact(&mut last)?;
    Ok(last[0] != b'\n')
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotation_retains_recent_generation_and_rejects_oversized_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        for n in 0..20 {
            append(&path, &format!("{{\"n\":{n}}}"), 32).unwrap();
        }
        assert!(std::fs::metadata(&path).unwrap().len() <= 32);
        assert!(std::fs::metadata(adjacent(&path, ".1")).unwrap().len() <= 32);
        assert!(std::fs::read_to_string(&path).unwrap().contains("19"));
        assert!(append(&path, &"x".repeat(33), 32).is_err());
    }

    #[test]
    fn a_torn_tail_never_merges_the_next_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        std::fs::write(&path, "{\"n\":1}").unwrap();
        append(&path, "{\"n\":2}", 1024).unwrap();
        append(&path, "{\"n\":3}", 1024).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n");
    }

    #[test]
    fn traversal_components_are_refused_before_directories_are_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("..").join("audit.jsonl");
        let err = append(&path, "{\"n\":1}", 1024).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(!dir.path().join("nested").exists());
        assert!(!dir.path().join("audit.jsonl").exists());
    }

    #[test]
    fn a_briefly_busy_lease_is_awaited_and_a_stuck_one_is_refused_in_bounded_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let lock = adjacent(&path, ".lock");
        // Another writer holds the lease from before this append starts and
        // releases it inside the retry window: the record must land, after
        // waiting, instead of being dropped on the first EWOULDBLOCK.
        let held = FileLease::acquire(&lock, true).unwrap();
        // `start` is taken before the holder thread exists, so its 20 ms hold
        // always begins after `start` and the lower bound below cannot race.
        let start = Instant::now();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(held);
        });
        let retry = Duration::from_millis(2);
        // Generous deadline: this case proves the wait happens, not its bound,
        // and a loaded runner can delay the holder thread well past 20 ms.
        append_until(&path, "{\"n\":1}", 1024, start + Duration::from_secs(10), retry).unwrap();
        assert!(
            start.elapsed() >= Duration::from_millis(15),
            "append did not wait for the lease"
        );
        holder.join().unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("\"n\":1"));
        // A lease held past the bound is refused, and the caller is not hung.
        let _stuck = FileLease::acquire(&lock, true).unwrap();
        let start = Instant::now();
        let err = append_until(&path, "{\"n\":2}", 1024, start + Duration::from_millis(50), retry).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        assert!(start.elapsed() < Duration::from_secs(1));
        // A retry interval coarser than the remaining wait is clipped to it.
        let start = Instant::now();
        let err = append_until(
            &path,
            "{\"n\":5}",
            1024,
            start + Duration::from_millis(5),
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "sleep overshot the deadline"
        );
        // A record whose submission deadline already passed while it queued
        // behind other writers gets one attempt, not a fresh window; the plain
        // `append` is the same nonblocking path. The 30 s retry makes any sleep
        // or fresh window take at least that, so the 5 s bound is far from
        // both the expected time and a loaded runner's noise.
        let start = Instant::now();
        assert_eq!(
            append_until(&path, "{\"n\":3}", 1024, start, Duration::from_secs(30))
                .unwrap_err()
                .kind(),
            ErrorKind::WouldBlock
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "expired deadline must not sleep"
        );
        // A real wait slows every try; scheduler noise rarely hits all three.
        let fastest = (0..3)
            .map(|_| {
                let start = Instant::now();
                assert_eq!(
                    append(&path, "{\"n\":4}", 1024).unwrap_err().kind(),
                    ErrorKind::WouldBlock
                );
                start.elapsed()
            })
            .min()
            .unwrap();
        assert!(
            fastest < Duration::from_millis(20),
            "nonblocking append must not wait: {fastest:?}"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("\"n\":2") && !text.contains("\"n\":3") && !text.contains("\"n\":4"));
    }
}
