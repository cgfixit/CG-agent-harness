//! Linux bubblewrap acceptance. Set CGAH_REQUIRE_LINUX_BWRAP (any value) to
//! require execution: unavailable confinement or a non-Linux host then fails.
//! Ordinary Linux CI still diagnoses runner limitations without claiming proof.
//! A timed-out run must also take down a live grandchild (no orphans).

#[cfg(target_os = "linux")]
mod common;

#[cfg(target_os = "linux")]
use std::{collections::BTreeMap, path::Path};

#[cfg(target_os = "linux")]
use cgagentharness::agentic::executor::{
    sandbox::{ArgvListSandbox, LinuxBubblewrapSandbox},
    HardSandbox,
};

fn required() -> bool {
    std::env::var_os("CGAH_REQUIRE_LINUX_BWRAP").is_some()
}

#[cfg(target_os = "linux")]
fn env() -> BTreeMap<String, String> {
    BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())])
}

#[cfg(target_os = "linux")]
fn ci_linux() -> bool {
    std::env::var_os("CI").as_deref() == Some(std::ffi::OsStr::new("true"))
}

#[cfg(target_os = "linux")]
fn try_bwrap() -> Option<LinuxBubblewrapSandbox> {
    match LinuxBubblewrapSandbox::new() {
        Ok(sb) => Some(sb),
        Err(e) => {
            let kind = cgagentharness::common::sandbox_wrap::classify_probe_err(&e.message);
            if required() || (ci_linux() && kind == "missing_binary") {
                panic!("linux-bwrap required; cannot skip ({kind}): {}", e.message);
            }
            eprintln!("SKIP linux-bwrap ({kind}): {}", e.message);
            None
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_ci_installs_the_bwrap_binary() {
    if !ci_linux() && !required() {
        return;
    }
    assert!(
        std::process::Command::new("bwrap")
            .arg("--version")
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false),
        "Linux CI must install bubblewrap; a missing binary must not look like a skip"
    );
}

#[cfg(target_os = "linux")]
fn assert_read_denied(sb: &LinuxBubblewrapSandbox, candidate: &Path, scratch: &Path, secret: &Path) {
    let visible = candidate.join("visible");
    std::fs::write(&visible, "candidate-readable").unwrap();
    let out = sb.run_prepared(
        &[
            "/usr/bin/python3".into(),
            "-c".into(),
            r#"import errno, pathlib, sys
assert pathlib.Path(sys.argv[1]).read_text() == 'candidate-readable'
try:
    pathlib.Path(sys.argv[2]).read_text()
except OSError as exc:
    assert exc.errno in (errno.ENOENT, errno.EACCES, errno.EPERM), exc
    print('read-denied')
else:
    raise AssertionError('host secret was readable')
"#
            .into(),
            visible.display().to_string(),
            secret.display().to_string(),
        ],
        candidate,
        &env(),
        10,
        scratch,
        &[],
    );
    assert_eq!(out.exit_code, 0, "child must execute both assertions: {out:?}");
    assert_eq!(out.stdout.trim(), "read-denied", "{out:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn linux_bwrap_name_and_secret_read_denied() {
    let Some(sb) = try_bwrap() else {
        return;
    };
    assert_eq!(sb.name(), "linux-bwrap");
    let tmp = tempfile::tempdir().unwrap();
    let candidate = tmp.path().join("candidate");
    let scratch = tmp.path().join("scratch");
    let secret = tmp.path().join("secret");
    std::fs::create_dir(&candidate).unwrap();
    std::fs::create_dir(&scratch).unwrap();
    std::fs::write(&secret, "host-secret").unwrap();
    assert_read_denied(&sb, &candidate, &scratch, &secret);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_bwrap_scratch_write_ok_candidate_write_denied() {
    let Some(sb) = try_bwrap() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let candidate = tmp.path().join("candidate");
    let scratch = tmp.path().join("scratch");
    std::fs::create_dir(&candidate).unwrap();
    std::fs::create_dir(&scratch).unwrap();
    let out = sb.run_prepared(
        &[
            "/usr/bin/python3".into(),
            "-c".into(),
            r#"import errno, pathlib, sys
try:
    pathlib.Path(sys.argv[1]).write_text('x')
except OSError as exc:
    assert exc.errno in (errno.EROFS, errno.EACCES, errno.EPERM), exc
else:
    raise AssertionError('candidate was writable')
pathlib.Path(sys.argv[2]).write_text('x')
print('candidate-denied scratch-written')
"#
            .into(),
            candidate.join("nope.txt").display().to_string(),
            scratch.join("ok.txt").display().to_string(),
        ],
        &candidate,
        &env(),
        10,
        &scratch,
        &[],
    );
    assert_eq!(out.exit_code, 0, "{out:?}");
    assert_eq!(out.stdout.trim(), "candidate-denied scratch-written", "{out:?}");
    assert!(!candidate.join("nope.txt").exists());
    assert_eq!(std::fs::read_to_string(scratch.join("ok.txt")).unwrap(), "x");
}

#[cfg(target_os = "linux")]
#[test]
fn linux_bwrap_symlink_escape_denied() {
    let Some(sb) = try_bwrap() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let candidate = tmp.path().join("candidate");
    let scratch = tmp.path().join("scratch");
    let secret = tmp.path().join("secret");
    std::fs::create_dir(&candidate).unwrap();
    std::fs::create_dir(&scratch).unwrap();
    std::fs::write(&secret, "host-secret").unwrap();
    let escape = scratch.join("escape");
    std::os::unix::fs::symlink(&secret, &escape).unwrap();
    assert_eq!(std::fs::read_to_string(&escape).unwrap(), "host-secret");
    assert_read_denied(&sb, &candidate, &scratch, &escape);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_bwrap_network_isolated() {
    let Some(sb) = try_bwrap() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let candidate = tmp.path().join("candidate");
    let scratch = tmp.path().join("scratch");
    std::fs::create_dir(&candidate).unwrap();
    std::fs::create_dir(&scratch).unwrap();
    // Keep an owned, reachable endpoint alive throughout both probes. Internet
    // outages, absent Python, or a failed sandbox launch must not prove isolation.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let argv = vec![
        "/usr/bin/python3".into(),
        "-c".into(),
        r#"import errno, os, socket, sys
print(os.readlink('/proc/self/ns/net'))
with socket.socket() as client:
    client.settimeout(1)
    try:
        client.connect(('127.0.0.1', int(sys.argv[1])))
    except OSError as exc:
        assert exc.errno in (errno.ECONNREFUSED, errno.ENETUNREACH, errno.EHOSTUNREACH, errno.EPERM, errno.EACCES), exc
        print('connection-denied')
    else:
        print('connected')
"#
        .into(),
        listener.local_addr().unwrap().port().to_string(),
    ];
    let control = ArgvListSandbox.run_prepared(&argv, &candidate, &env(), 10, &scratch, &[]);
    assert_eq!(control.exit_code, 0, "unsandboxed control must execute: {control:?}");
    let parent_netns = std::fs::read_link("/proc/self/ns/net").unwrap();
    assert_eq!(control.stdout.trim(), format!("{}\nconnected", parent_netns.display()));
    let out = sb.run_prepared(&argv, &candidate, &env(), 10, &scratch, &[]);
    assert_eq!(out.exit_code, 0, "sandboxed network probe must execute: {out:?}");
    let (netns, result) = out.stdout.trim().split_once('\n').expect("namespace and result");
    assert_ne!(
        netns,
        parent_netns.to_str().unwrap(),
        "must use a separate network namespace"
    );
    assert_eq!(
        result, "connection-denied",
        "egress to the reachable host listener must fail: {out:?}"
    );
}

// #304 E1 contract, revised on #349: the harness runs the outer bwrap under
// `setsid`, so the sandboxed tree already has no controlling terminal (TIOCSTI
// is closed). bwrap's own `--new-session` would move the command out of the
// process group the timeout and cancel paths kill (bubblewrap #726), so it must
// not be requested.

#[cfg(target_os = "linux")]
fn assert_no_new_session_before_command(argv: &[String]) {
    let split = argv
        .iter()
        .position(|a| a == "--")
        .expect("bwrap argv has a `--` separator");
    assert!(
        !argv[..split].iter().any(|a| a == "--new-session"),
        "bwrap options must not include --new-session (it splits the killed process group): {argv:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn bwrap_argv_does_not_request_a_new_session() {
    let tmp = tempfile::tempdir().unwrap();
    let candidate = tmp.path().join("candidate");
    let scratch = tmp.path().join("scratch");
    std::fs::create_dir(&candidate).unwrap();
    std::fs::create_dir(&scratch).unwrap();
    // Pure argv construction: no bwrap binary is executed here.
    let argv = cgagentharness::common::sandbox_wrap::bwrap_argv(
        Path::new("/usr/bin/bwrap"),
        &["/bin/true".into()],
        &candidate,
        &scratch,
        &[],
    )
    .expect("argv");
    assert_no_new_session_before_command(&argv);
    assert_eq!(argv.last().map(String::as_str), Some("/bin/true"));
}

#[cfg(target_os = "linux")]
#[test]
fn mcp_stdio_bwrap_wrap_does_not_request_a_new_session_for_both_network_policies() {
    use cgagentharness::common::mcp_policy::{Containment, NetworkPolicy, StdioCapabilities};
    for network in [NetworkPolicy::Deny, NetworkPolicy::Unrestricted] {
        let capabilities = StdioCapabilities {
            version: 1,
            filesystem: Default::default(),
            read_roots: vec![],
            write_roots: vec![],
            network,
            containment: Containment::ProcessGroup,
            limits: None,
        };
        match cgagentharness::common::sandbox_wrap::wrap_mcp_stdio(&["/bin/true".into()], None, None, &capabilities) {
            Ok(wrapped) => {
                assert!(wrapped.backend.starts_with("linux-bwrap"), "{}", wrapped.backend);
                assert_no_new_session_before_command(&wrapped.argv);
            }
            Err(e) => {
                assert_eq!(e.code, "HARD_SANDBOX_UNAVAILABLE", "{network:?}: {}", e.message);
                if required() {
                    panic!(
                        "linux-bwrap required; MCP wrap unavailable for {network:?}: {}",
                        e.message
                    );
                }
                eprintln!("SKIP mcp bwrap wrap ({network:?}): {}", e.message);
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_bwrap_child_has_no_controlling_terminal() {
    let Some(sb) = try_bwrap() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let candidate = tmp.path().join("candidate");
    let scratch = tmp.path().join("scratch");
    std::fs::create_dir(&candidate).unwrap();
    std::fs::create_dir(&scratch).unwrap();
    // tty_nr (field 7 of /proc/self/stat) is a device number, not a namespaced
    // id, so 0 means no controlling terminal inside the sandbox.
    let out = sb.run_prepared(
        &[
            "/usr/bin/python3".into(),
            "-c".into(),
            "print(open('/proc/self/stat').read().rsplit(')', 1)[1].split()[4])".into(),
        ],
        &candidate,
        &env(),
        10,
        &scratch,
        &[],
    );
    assert_eq!(out.exit_code, 0, "tty probe must execute: {out:?}");
    assert_eq!(
        out.stdout.trim(),
        "0",
        "sandboxed command still has a controlling terminal: {out:?}"
    );
}

#[cfg(target_os = "linux")]
fn grandchild_pids(token: &str) -> Vec<i32> {
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
        let cmdline = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
        if comm.trim() == "sleep" && cmdline.split(|b| *b == 0).any(|arg| arg == token.as_bytes()) {
            pids.push(pid);
        }
    }
    pids
}

#[cfg(target_os = "linux")]
fn pid_gone_or_zombie(pid: i32) -> bool {
    // SAFETY: signal 0 only probes for existence; no signal is delivered.
    if unsafe { libc::kill(pid, 0) } == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        return true;
    }
    // A killed grandchild may sit briefly as a zombie until its new parent reaps it.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|stat| stat.rsplit(')').next().unwrap_or("").split_whitespace().next() == Some("Z"))
        .unwrap_or(true)
}

#[cfg(target_os = "linux")]
#[test]
fn linux_bwrap_timeout_kills_a_live_grandchild() {
    let Some(sb) = try_bwrap() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let candidate = tmp.path().join("candidate");
    let scratch = tmp.path().join("scratch");
    std::fs::create_dir(&candidate).unwrap();
    std::fs::create_dir(&scratch).unwrap();
    // A unique sleep duration tags the grandchild's argv so the host-side /proc
    // scan cannot match any other process (pids inside the sandbox are namespaced).
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let token = format!("300.{nanos:09}");
    let argv: Vec<String> = vec!["/bin/sh".into(), "-c".into(), format!("sleep {token} & echo $! ; wait")];
    let runner = {
        let (candidate, scratch) = (candidate.clone(), scratch.clone());
        std::thread::spawn(move || sb.run_prepared(&argv, &candidate, &env(), 1, &scratch, &[]))
    };
    let mut seen = Vec::new();
    while seen.is_empty() && !runner.is_finished() {
        seen = grandchild_pids(&token);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let out = runner.join().expect("runner thread");
    assert!(out.timed_out, "the 1s timeout must fire while sleep 300 runs: {out:?}");
    assert!(
        !seen.is_empty(),
        "grandchild never observed alive; the test would prove nothing: {out:?}"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut alive: Vec<i32> = seen.clone();
    while !alive.is_empty() && std::time::Instant::now() < deadline {
        alive.retain(|pid| !pid_gone_or_zombie(*pid));
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    for pid in &alive {
        // SAFETY: best-effort cleanup of a pid this test observed; avoids leaking it.
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    assert!(
        alive.is_empty(),
        "grandchild {alive:?} outlived the timeout by 2s (orphaned)"
    );
}

/// `/usr/bin/cc` is a Debian/Ubuntu link through `/etc/alternatives`. The wrap
/// must bind that directory or Cargo's default linker is a dangling symlink.
#[cfg(target_os = "linux")]
#[test]
fn linux_bwrap_cc_follows_alternatives() {
    let Some(sb) = try_bwrap() else {
        return;
    };
    if !Path::new("/usr/bin/cc").exists() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let candidate = tmp.path().join("candidate");
    let scratch = tmp.path().join("scratch");
    std::fs::create_dir(&candidate).unwrap();
    std::fs::create_dir(&scratch).unwrap();
    let out = sb.run_prepared(
        &["/usr/bin/cc".into(), "--version".into()],
        &candidate,
        &env(),
        10,
        &scratch,
        &[],
    );
    assert_eq!(out.exit_code, 0, "sandbox cc must follow /etc/alternatives: {out:?}");
}

/// A crate whose build script calls a C compiler and whose unit test and
/// doctest both link, prepared as an operator prepares a real one. Returns the
/// owned directory, the crate and the harness home.
#[cfg(target_os = "linux")]
fn prepared_crate() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let (repo, home) = (dir.path().join("candidate"), dir.path().join("home"));
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir(&home).unwrap();
    let write = |name: &str, text: &str| std::fs::write(repo.join(name), text).unwrap();
    write(
        "Cargo.toml",
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
    );
    write(
        "Cargo.lock",
        "version = 3\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
    );
    write(
        "build.rs",
        r#"fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("a.c"), "int a(void) { return 1; }").unwrap();
    let cc = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
    let status = std::process::Command::new(cc).current_dir(&out).args(["-c", "a.c"]).status();
    assert!(status.expect("no C compiler").success());
}
"#,
    );
    write(
        "src/lib.rs",
        "//! ```\n//! assert_eq!(fixture::one(), 1);\n//! ```\npub fn one() -> u8 { 1 }\n\
         #[test]\nfn unit() { assert_eq!(one(), 1); }\n",
    );
    let prepared = std::process::Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/prepare-cargo.py"))
        .args([&repo, &home])
        .output()
        .unwrap();
    assert!(
        prepared.status.success(),
        "{}",
        String::from_utf8_lossy(&prepared.stderr)
    );
    (dir, repo, home)
}

/// A Cargo check must still link its build script, unit test and doctest, and a
/// build script must find a C compiler the way the `cc` crate does (`CC`, else
/// `cc`). This does not override `CC` or the linker: the wrap has to supply them.
#[cfg(target_os = "linux")]
#[test]
fn linux_bwrap_cargo_check_links_and_finds_a_c_compiler() {
    use cgagentharness::agentic::executor::{run_verification, Check};
    if try_bwrap().is_none() {
        return;
    }
    let (_dir, repo, home) = prepared_crate();
    let audit = cgagentharness::common::audit::Audit::new(home.join("audit.jsonl"), &common::config_with(&home, &[]));
    let check = Check::with_timeout("cargo-test", vec!["cargo".into(), "test".into()], 120).unwrap();
    let snapshots = home.join("data/agentic/cargo-prepared");
    let report = run_verification(&repo, &[check], &audit, None, Some(&snapshots), false).unwrap();
    assert!(report.ok, "{report:?}");
    // The unit test and the doctest both linked and ran.
    assert_eq!(report.results[0].stdout.matches("1 passed").count(), 2, "{report:?}");
}

/// The probe decides inside the real sandbox: it passes where Cargo can link
/// and refuses the run, as for a missing sandbox, where the linker is absent.
#[cfg(target_os = "linux")]
#[test]
fn linux_bwrap_toolchain_probe_refuses_a_missing_linker() {
    use cgagentharness::agentic::executor::{probe_toolchain, Check};
    let Some(sb) = try_bwrap() else {
        return;
    };
    let (_dir, repo, home) = prepared_crate();
    let audit = cgagentharness::common::audit::Audit::new(home.join("audit.jsonl"), &common::config_with(&home, &[]));
    let snapshots = home.join("data/agentic/cargo-prepared");
    let probe_with = |argv: &[&str]| {
        let check = Check::new("probe", argv.iter().map(|arg| arg.to_string()).collect()).unwrap();
        probe_toolchain(&repo, &[check], &audit, &sb, Some(&snapshots))
    };
    let probe = |sub: &str| probe_with(&["cargo", sub]);
    let configure = |text: &str| std::fs::write(repo.join(".cargo/config.toml"), text).unwrap();
    std::fs::create_dir(repo.join(".cargo")).unwrap();
    // A patch for a crate the probe does not use must not make it fail.
    for healthy in ["", "[patch.crates-io]\nfixture = { path = \".\" }\n"] {
        configure(healthy);
        for sub in ["test", "clippy"] {
            probe(sub).unwrap();
        }
    }
    configure("[target.'cfg(target_os = \"linux\")']\nlinker = \"/nonexistent/cc\"\n");
    for sub in ["test", "clippy"] {
        let refused = probe(sub).unwrap_err();
        assert_eq!(refused.code, "HARD_SANDBOX_UNAVAILABLE", "{sub}");
        assert!(refused.message.contains("/nonexistent/cc"), "{}", refused.message);
    }
    probe("fmt").unwrap();

    // A check's own `--target` or `--config` wins over the clone's default.
    configure("[build]\ntarget = \"cgah-no-such-target\"\n");
    let host = format!("{}-unknown-linux-gnu", std::env::consts::ARCH);
    for option in [format!("--target={host}"), format!("--config=build.target=\"{host}\"")] {
        probe_with(&["cargo", "test", &option]).unwrap();
    }
    probe_with(&["cargo", "test", "--target", &host]).unwrap();
    probe_with(&["cargo", "test", "--", "--target", &host]).unwrap_err();

    // The host's linker works and the target's does not: only a build that
    // links for the target needs it. The crate is a library until then.
    configure("");
    let broken = format!("target.{host}.rustflags=['-Clinker=/nonexistent/target-linker']");
    let build = ["cargo", "build", "--target", &host, "--config", &broken];
    probe_with(&build).unwrap();
    std::fs::write(repo.join("src/main.rs"), "fn main() {}\n").unwrap();
    let refused = probe_with(&build).unwrap_err();
    assert_eq!(refused.code, "HARD_SANDBOX_UNAVAILABLE");
    assert!(refused.message.contains("target-linker"), "{}", refused.message);
    probe_with(&["cargo", "build", "--target", &host]).unwrap();
}

#[cfg(not(target_os = "linux"))]
#[test]
fn linux_bwrap_suite_is_linux_only() {
    assert!(!required(), "required linux-bwrap acceptance must run on Linux");
}
