//! Hard sandbox backends, port of `agentic/executor/hard_sandbox.py`.
//! A missing binary or failed capability probe raises `HARD_SANDBOX_UNAVAILABLE`
//! (exit 3): fail closed, no software fallback. `ArgvListSandbox` is the
//! unconstrained path and is never selected by `production_sandbox`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::common::errors::{HarnessError, Result};
use crate::common::process::{self, RunSpec};
use crate::common::sandbox_wrap::seatbelt_profile_with_inputs;

pub use crate::common::sandbox_wrap::{argv_binds_host_root, bwrap_argv, exclusive_scratch_probe, seatbelt_profile};

pub const MAX_OUTPUT_CHARS: usize = 20_000;

#[derive(Debug, Clone)]
pub struct SandboxOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

pub trait HardSandbox {
    fn run(&self, argv: &[String], cwd: &Path, env: &BTreeMap<String, String>, timeout_sec: u64) -> SandboxOutcome;
    fn run_prepared(
        &self,
        argv: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
        timeout_sec: u64,
        _scratch: &Path,
        _read_roots: &[PathBuf],
    ) -> SandboxOutcome {
        self.run(argv, cwd, env, timeout_sec)
    }
    fn name(&self) -> &'static str;
}

/// `truncate_output` for stdout, where test runners print failures last: half
/// the budget from each end. Stderr keeps its head only, because
/// `cargo_preparation_failure` would misread a tail that starts mid-diagnostic.
fn truncate_stdout(text: &str) -> String {
    if text.chars().count() <= MAX_OUTPUT_CHARS {
        return text.to_string();
    }
    format!(
        "{}\n... [output truncated at {MAX_OUTPUT_CHARS} chars] ...\n{}",
        crate::common::clip_chars(text, MAX_OUTPUT_CHARS / 2),
        crate::common::tail_chars(text, MAX_OUTPUT_CHARS / 2)
    )
}

pub fn truncate_output(text: &str) -> String {
    if text.chars().count() <= MAX_OUTPUT_CHARS {
        return text.to_string();
    }
    format!(
        "{}\n... [output truncated at {MAX_OUTPUT_CHARS} chars]",
        crate::common::clip_chars(text, MAX_OUTPUT_CHARS)
    )
}

/// Unconstrained argv-list runner (tests only; process-group kill on timeout).
pub struct ArgvListSandbox;

impl HardSandbox for ArgvListSandbox {
    fn run(&self, argv: &[String], cwd: &Path, env: &BTreeMap<String, String>, timeout_sec: u64) -> SandboxOutcome {
        match process::run(RunSpec {
            argv,
            cwd: Some(cwd),
            env: Some(env),
            timeout: Duration::from_secs(timeout_sec),
            stdin: None,
        }) {
            Ok(out) => SandboxOutcome {
                exit_code: out.status.unwrap_or(-1),
                stdout: truncate_stdout(&out.stdout),
                stderr: truncate_output(&out.stderr),
                timed_out: false,
            },
            Err(process::ProcessError::Timeout { .. }) => SandboxOutcome {
                exit_code: -1,
                stdout: String::new(),
                stderr: format!("timed out after {timeout_sec}s"),
                timed_out: true,
            },
            Err(process::ProcessError::Capture(e)) => SandboxOutcome {
                exit_code: -3,
                stdout: String::new(),
                stderr: e,
                timed_out: false,
            },
            Err(process::ProcessError::Spawn(e)) => SandboxOutcome {
                exit_code: -2,
                stdout: String::new(),
                stderr: format!("could not execute '{}': {e}", argv[0]),
                timed_out: false,
            },
        }
    }

    fn name(&self) -> &'static str {
        "argv-list"
    }
}

pub struct DarwinSeatbeltSandbox {
    sandbox_exec: PathBuf,
}

impl DarwinSeatbeltSandbox {
    pub fn new() -> Result<Self> {
        let path = process::which("sandbox-exec")
            .ok_or_else(|| HarnessError::sandbox_unavailable("sandbox-exec not found; Darwin Seatbelt fails closed"))?;
        Ok(Self { sandbox_exec: path })
    }
}

impl HardSandbox for DarwinSeatbeltSandbox {
    fn run(&self, argv: &[String], cwd: &Path, env: &BTreeMap<String, String>, timeout_sec: u64) -> SandboxOutcome {
        let tmp = match tempfile::Builder::new().prefix("cgah-seatbelt-").tempdir() {
            Ok(t) => t,
            Err(e) => {
                return SandboxOutcome {
                    exit_code: -2,
                    stdout: String::new(),
                    stderr: format!("could not create sandbox temp dir: {e}"),
                    timed_out: false,
                }
            }
        };
        let mut env_with_tmp = env.clone();
        for k in ["HOME", "USERPROFILE", "TMPDIR", "TMP", "TEMP"] {
            env_with_tmp.insert(k.into(), tmp.path().display().to_string());
        }
        self.run_prepared(argv, cwd, &env_with_tmp, timeout_sec, tmp.path(), &[])
    }

    fn run_prepared(
        &self,
        argv: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
        timeout_sec: u64,
        scratch: &Path,
        read_roots: &[PathBuf],
    ) -> SandboxOutcome {
        let mut wrapped = vec![
            self.sandbox_exec.display().to_string(),
            "-p".into(),
            seatbelt_profile_with_inputs(cwd, Some(scratch), read_roots),
            "--".into(),
        ];
        wrapped.extend(argv.iter().cloned());
        ArgvListSandbox.run(&wrapped, cwd, env, timeout_sec)
    }

    fn name(&self) -> &'static str {
        "darwin-seatbelt"
    }
}

pub struct LinuxNetnsSandbox {
    unshare: PathBuf,
    user_ns: bool,
}

impl LinuxNetnsSandbox {
    pub fn new() -> Result<Self> {
        let path = process::which("unshare")
            .ok_or_else(|| HarnessError::sandbox_unavailable("unshare not found; Linux netns fails closed"))?;
        let probe = |extra: &[&str]| -> bool {
            let mut argv = vec![path.display().to_string()];
            argv.extend(extra.iter().map(|s| s.to_string()));
            argv.push("/bin/true".into());
            matches!(
                process::run(RunSpec { argv: &argv, cwd: None, env: None, timeout: Duration::from_secs(5), stdin: None }),
                Ok(out) if out.status == Some(0)
            )
        };
        if probe(&["--net"]) {
            return Ok(Self {
                unshare: path,
                user_ns: false,
            });
        }
        if probe(&["--user", "--map-root-user", "--net"]) {
            return Ok(Self {
                unshare: path,
                user_ns: true,
            });
        }
        Err(HarnessError::sandbox_unavailable(
            "unshare --net probe failed (EPERM or unsupported); Linux netns fails closed",
        ))
    }
}

impl HardSandbox for LinuxNetnsSandbox {
    fn run(&self, argv: &[String], cwd: &Path, env: &BTreeMap<String, String>, timeout_sec: u64) -> SandboxOutcome {
        let mut wrapped = vec![self.unshare.display().to_string()];
        if self.user_ns {
            wrapped.push("--user".into());
            wrapped.push("--map-root-user".into());
        }
        wrapped.push("--net".into());
        wrapped.push("--".into());
        wrapped.extend(argv.iter().cloned());
        ArgvListSandbox.run(&wrapped, cwd, env, timeout_sec)
    }

    fn run_prepared(
        &self,
        argv: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
        timeout_sec: u64,
        scratch: &Path,
        read_roots: &[PathBuf],
    ) -> SandboxOutcome {
        // netns cannot honor FS mounts; the gap is the linux-netns name.
        let _ = (scratch, read_roots);
        self.run(argv, cwd, env, timeout_sec)
    }

    fn name(&self) -> &'static str {
        "linux-netns"
    }
}

pub struct LinuxBubblewrapSandbox {
    bwrap: PathBuf,
}

impl LinuxBubblewrapSandbox {
    pub fn new() -> Result<Self> {
        let path = crate::common::sandbox_wrap::probe_linux_bwrap().map_err(HarnessError::sandbox_unavailable)?;
        Ok(Self { bwrap: path })
    }
}

impl HardSandbox for LinuxBubblewrapSandbox {
    fn run(&self, argv: &[String], cwd: &Path, env: &BTreeMap<String, String>, timeout_sec: u64) -> SandboxOutcome {
        let tmp = match tempfile::Builder::new().prefix("cgah-bwrap-").tempdir() {
            Ok(t) => t,
            Err(e) => {
                return SandboxOutcome {
                    exit_code: -2,
                    stdout: String::new(),
                    stderr: format!("could not create sandbox temp dir: {e}"),
                    timed_out: false,
                }
            }
        };
        let mut env_with_tmp = env.clone();
        for k in ["HOME", "USERPROFILE", "TMPDIR", "TMP", "TEMP"] {
            env_with_tmp.insert(k.into(), tmp.path().display().to_string());
        }
        self.run_prepared(argv, cwd, &env_with_tmp, timeout_sec, tmp.path(), &[])
    }

    fn run_prepared(
        &self,
        argv: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
        timeout_sec: u64,
        scratch: &Path,
        read_roots: &[PathBuf],
    ) -> SandboxOutcome {
        let wrapped = match bwrap_argv(&self.bwrap, argv, cwd, scratch, read_roots) {
            Ok(v) => v,
            Err(e) => {
                return SandboxOutcome {
                    exit_code: -2,
                    stdout: String::new(),
                    stderr: e,
                    timed_out: false,
                }
            }
        };
        ArgvListSandbox.run(&wrapped, cwd, env, timeout_sec)
    }

    fn name(&self) -> &'static str {
        "linux-bwrap"
    }
}

fn prefer_linux_sandbox(allow_netns_fallback: bool) -> Result<Box<dyn HardSandbox>> {
    let bwrap = LinuxBubblewrapSandbox::new();
    // Probe `unshare` only when the fallback may actually be selected.
    let netns = if bwrap.is_err() && allow_netns_fallback {
        LinuxNetnsSandbox::new()
    } else {
        Err(HarnessError::sandbox_unavailable("unused"))
    };
    prefer_linux_sandbox_from(bwrap, netns, allow_netns_fallback)
}

fn prefer_linux_sandbox_from(
    bwrap: Result<LinuxBubblewrapSandbox>,
    netns: Result<LinuxNetnsSandbox>,
    allow_netns_fallback: bool,
) -> Result<Box<dyn HardSandbox>> {
    match bwrap {
        Ok(sb) => {
            tracing::info!(sandbox = "linux-bwrap", "linux hard sandbox backend selected");
            Ok(Box::new(sb))
        }
        Err(bwrap_err) if !allow_netns_fallback => Err(HarnessError::sandbox_unavailable(format!(
            "linux-bwrap unavailable: {}; the network-only linux-netns fallback is off \
             (agentic.sandbox.allow_linux_netns_fallback)",
            bwrap_err.message.trim_end()
        ))),
        Err(bwrap_err) => match netns {
            Ok(sb) => {
                // The agentic child has no tracing subscriber; the shim returns its stderr.
                eprintln!(
                    "warning: linux-bwrap unavailable ({}); agentic.sandbox.allow_linux_netns_fallback \
                     selected linux-netns: network isolation only, host filesystem visible",
                    bwrap_err.message.trim_end()
                );
                Ok(Box::new(sb))
            }
            Err(netns_err) => Err(HarnessError::sandbox_unavailable(format!(
                "linux hard sandbox unavailable: bwrap: {}; netns: {}",
                bwrap_err.message, netns_err.message
            ))),
        },
    }
}

/// The host backend, or `HARD_SANDBOX_UNAVAILABLE`. Never `ArgvListSandbox`.
/// Linux without bubblewrap refuses unless `allow_linux_netns_fallback`
/// (`agentic.sandbox.allow_linux_netns_fallback`, ships false) opts into `linux-netns`.
pub fn production_sandbox(allow_linux_netns_fallback: bool) -> Result<Box<dyn HardSandbox>> {
    if cfg!(target_os = "macos") {
        return Ok(Box::new(DarwinSeatbeltSandbox::new()?));
    }
    if cfg!(target_os = "linux") {
        return prefer_linux_sandbox(allow_linux_netns_fallback);
    }
    Err(HarnessError::sandbox_unavailable(format!(
        "no hard-sandbox backend for platform {}; agentic verification fails closed",
        std::env::consts::OS
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A long check must still reach the planner with its failure, which test
    /// runners print last on stdout.
    #[cfg(unix)]
    #[test]
    fn long_stdout_keeps_its_end() {
        let script = "echo first; i=0; while [ $i -lt 3000 ]; do echo 'test case ok'; i=$((i+1)); done; echo last";
        let argv: Vec<String> = ["/bin/sh", "-c", script].map(String::from).to_vec();
        let out = ArgvListSandbox.run(&argv, Path::new("/"), &BTreeMap::new(), 30);
        assert!(out.stdout.starts_with("first\n"));
        assert!(out.stdout.trim_end().ends_with("last"));
        assert!(out.stdout.chars().count() < MAX_OUTPUT_CHARS + 100);
    }

    fn sample_argv(cwd: &Path, scratch: &Path, read_roots: &[PathBuf]) -> Vec<String> {
        bwrap_argv(
            Path::new("/usr/bin/bwrap"),
            &["/bin/true".into()],
            cwd,
            scratch,
            read_roots,
        )
        .expect("bwrap argv")
    }

    #[test]
    fn bwrap_argv_never_binds_host_root() {
        let candidate = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let argv = sample_argv(candidate.path(), scratch.path(), &[]);
        assert!(!argv_binds_host_root(&argv));
        assert!(argv.contains(&"--unshare-net".into()));
        assert!(argv.contains(&"--tmpfs".into()));
        assert!(argv.contains(&"--die-with-parent".into()));
        let cand = dunce::canonicalize(candidate.path()).unwrap();
        let scratch_p = dunce::canonicalize(scratch.path()).unwrap();
        let ro = argv.windows(3).any(|w| w[0] == "--ro-bind" && Path::new(&w[1]) == cand);
        let rw = argv
            .windows(3)
            .any(|w| w[0] == "--bind" && Path::new(&w[1]) == scratch_p);
        assert!(ro, "{argv:?}");
        assert!(rw, "{argv:?}");
    }

    #[cfg(unix)]
    #[test]
    fn bwrap_probe_refuses_planted_symlink() {
        let target = tempfile::NamedTempFile::new().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let planted = scratch.path().join(".cgah-bwrap-write-planted");
        std::os::unix::fs::symlink(target.path(), &planted).unwrap();
        let err = exclusive_scratch_probe(&planted).unwrap_err();
        assert!(err.contains("scratch probe"), "{err}");
        assert_eq!(std::fs::read(target.path()).unwrap(), b"");
    }

    #[test]
    fn bwrap_probe_unique_names_allow_parallel_checks_on_one_scratch() {
        let candidate = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let first = bwrap_argv(
            Path::new("/usr/bin/bwrap"),
            &["/bin/true".into()],
            candidate.path(),
            scratch.path(),
            &[],
        );
        let second = bwrap_argv(
            Path::new("/usr/bin/bwrap"),
            &["/bin/true".into()],
            candidate.path(),
            scratch.path(),
            &[],
        );
        first.expect("first probe");
        second.expect("second probe on the same scratch");
    }

    #[test]
    fn prefer_linux_sandbox_falls_back_only_when_opted_in_then_fails_closed() {
        let bwrap = || LinuxBubblewrapSandbox {
            bwrap: PathBuf::from("/bin/true"),
        };
        let netns = || LinuxNetnsSandbox {
            unshare: PathBuf::from("/bin/true"),
            user_ns: false,
        };
        for allow in [false, true] {
            match prefer_linux_sandbox_from(
                Ok(bwrap()),
                Err(HarnessError::sandbox_unavailable("netns unused")),
                allow,
            ) {
                Ok(sb) => assert_eq!(sb.name(), "linux-bwrap"),
                Err(e) => panic!("bwrap should win: {e}"),
            }
        }

        // Default: a usable netns backend is still refused without the opt-in.
        let refused = match prefer_linux_sandbox_from(
            Err(HarnessError::sandbox_unavailable("bwrap missing")),
            Ok(netns()),
            false,
        ) {
            Ok(sb) => panic!("netns must need the opt-in, got {}", sb.name()),
            Err(e) => e,
        };
        assert_eq!(refused.code, "HARD_SANDBOX_UNAVAILABLE");
        assert!(refused.message.contains("agentic.sandbox.allow_linux_netns_fallback"));
        assert_eq!(
            crate::agentic::cli::exit_code_for(&refused),
            crate::agentic::cli::EXIT_ENV
        );

        match prefer_linux_sandbox_from(
            Err(HarnessError::sandbox_unavailable("bwrap missing")),
            Ok(netns()),
            true,
        ) {
            Ok(sb) => assert_eq!(sb.name(), "linux-netns"),
            Err(e) => panic!("netns should be the opted-in fallback: {e}"),
        }

        let both = match prefer_linux_sandbox_from(
            Err(HarnessError::sandbox_unavailable("bwrap missing")),
            Err(HarnessError::sandbox_unavailable("unshare missing")),
            true,
        ) {
            Ok(_) => panic!("both missing must fail closed"),
            Err(e) => e,
        };
        assert_eq!(both.code, "HARD_SANDBOX_UNAVAILABLE");
        assert_eq!(crate::agentic::cli::exit_code_for(&both), crate::agentic::cli::EXIT_ENV);
    }

    // Bubblewrap's host root is the Unix `/`.
    #[cfg(unix)]
    #[test]
    fn bwrap_argv_refuses_host_root_read_root() {
        let candidate = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let err = bwrap_argv(
            Path::new("/usr/bin/bwrap"),
            &["/bin/true".into()],
            candidate.path(),
            scratch.path(),
            &[PathBuf::from("/")],
        )
        .unwrap_err();
        assert!(err.contains("host root"), "{err}");
    }
}
