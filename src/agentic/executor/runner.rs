//! Run a fixed set of verification commands over a worktree inside a hard
//! sandbox. Port of `agentic/executor/runner.py`.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::common::audit::Audit;
use crate::common::child_env::{self, Child};
use crate::common::errors::{HarnessError, Result};

use super::prepared::{read_untrusted, CargoInputs};
use super::sandbox::{production_sandbox, HardSandbox, SandboxOutcome};

pub const DEFAULT_CHECK_TIMEOUT_SEC: u64 = 120;
const ALLOWED_ENV_VARS: [&str; 6] = [
    "PATH",
    "LANG",
    "LC_ALL",
    "PYTHONPATH",
    "VIRTUAL_ENV",
    "PYTHONIOENCODING",
];

/// Allowlisted subset + telemetry opt-outs + explicit proxy hostility.
pub fn scrubbed_env() -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = ALLOWED_ENV_VARS
        .iter()
        .filter_map(|n| std::env::var(n).ok().map(|v| (n.to_string(), v)))
        .collect();
    for (k, v) in [
        ("NO_PROXY", "*"),
        ("no_proxy", "*"),
        ("PIP_NO_INDEX", "1"),
        ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
        ("CARGO_NET_OFFLINE", "true"),
    ] {
        env.insert(k.into(), v.into());
    }
    child_env::apply(&mut env, Child::VerificationCheck);
    env
}

#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    pub name: String,
    pub argv: Vec<String>,
    pub timeout_sec: u64,
}

impl Check {
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(name: &str, argv: Vec<String>) -> Result<Self> {
        Self::with_timeout(name, argv, DEFAULT_CHECK_TIMEOUT_SEC)
    }

    pub fn with_timeout(name: &str, argv: Vec<String>, timeout_sec: u64) -> Result<Self> {
        if name.is_empty() {
            return Err(HarnessError::agentic("Check.name must be non-empty"));
        }
        if argv.is_empty() {
            return Err(HarnessError::agentic(format!("Check '{name}': argv must be non-empty")));
        }
        if timeout_sec == 0 {
            return Err(HarnessError::agentic(format!(
                "Check '{name}': timeout_sec must be a positive integer"
            )));
        }
        Ok(Self {
            name: name.to_string(),
            argv,
            timeout_sec,
        })
    }

    /// `test`, `clippy`, … of a Cargo check; `None` for any other program.
    pub fn cargo_subcommand(&self) -> Option<&str> {
        (self.argv.first()? == "cargo").then(|| self.argv.get(1).map_or("", String::as_str))
    }

    pub(crate) fn compiles(&self) -> bool {
        self.cargo_subcommand().is_some_and(|sub| sub != "fmt")
    }

    /// The `--target` and `--config` options of a Cargo check: they decide which
    /// linker and target it compiles with, over the clone's own configuration.
    fn target_options(&self) -> Vec<&str> {
        let mut options = Vec::new();
        let mut args = self.argv.iter().map(String::as_str).take_while(|arg| *arg != "--");
        while let Some(arg) = args.next() {
            if ["--target", "--config"].contains(&arg) {
                options.push(arg);
                options.extend(args.next());
            } else if let Some((flag @ ("--target" | "--config"), value)) = arg.split_once('=') {
                options.extend([flag, value]);
            }
        }
        options
    }
}

#[derive(Debug, Clone)]
pub struct CheckResult {
    pub name: String,
    pub exit_code: i32,
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

#[derive(Debug, Clone, Default)]
pub struct VerificationReport {
    pub ok: bool,
    pub results: Vec<CheckResult>,
}

/// The scratch home, environment and prepared Cargo inputs a check runs with.
struct CheckHome {
    home: tempfile::TempDir,
    env: BTreeMap<String, String>,
    cargo: Option<CargoInputs>,
}

impl CheckHome {
    fn new(worktree: &Path, checks: &[Check], prepared_root: Option<&Path>) -> Result<Self> {
        let cargo = if checks.iter().any(|c| c.cargo_subcommand().is_some()) {
            Some(CargoInputs::load(worktree, prepared_root)?)
        } else {
            None
        };
        let mut env = scrubbed_env();
        let home = tempfile::Builder::new().prefix("cgah-exec-home-").tempdir()?;
        env.insert("HOME".into(), home.path().display().to_string());
        env.insert("USERPROFILE".into(), home.path().display().to_string());
        for (key, sub) in [
            ("CARGO_HOME", "cargo-home"),
            ("CARGO_TARGET_DIR", "target"),
            ("CARGO_BUILD_BUILD_DIR", "build"),
            ("TMPDIR", "tmp"),
            ("TMP", "tmp"),
            ("TEMP", "tmp"),
        ] {
            let path = home.path().join(sub);
            std::fs::create_dir_all(&path)?;
            env.insert(key.into(), path.display().to_string());
        }
        if let Some(cargo) = &cargo {
            cargo.configure(&mut env);
        }
        Ok(Self { home, env, cargo })
    }
}

/// One wall-clock allowance shared by all compiling configurations in a run.
pub use crate::common::run_budget::TOOLCHAIN_PROBE_SEC;

/// The compiling checks that share one ordered set of target options.
#[derive(Default)]
struct ProbeGroup<'a> {
    test: bool,
    builds: Vec<&'a Check>,
}

/// Preserve option order (later settings can override earlier ones). Only a
/// test with the same settings subsumes a compile-only probe.
fn toolchain_probes(checks: &[Check]) -> BTreeMap<Vec<&str>, ProbeGroup<'_>> {
    let mut probes: BTreeMap<_, ProbeGroup> = BTreeMap::new();
    for check in checks.iter().filter(|check| check.compiles()) {
        let group = probes.entry(check.target_options()).or_default();
        match check.cargo_subcommand() {
            Some("test") => group.test = true,
            Some("build") => group.builds.push(check),
            _ => {}
        }
    }
    probes
}

/// Prove that Cargo can compile, link and run a build script inside `sandbox`
/// before a planner is asked for anything: a host that cannot fails every check
/// the same way, and no proposal can fix it. A no-op unless a check compiles.
///
/// The probe crate is ours and correct, so a failure is the host's or the
/// clone's own Cargo configuration's, which the planner may not write. It runs
/// from the worktree so that configuration (linker, target, wrapper) applies.
/// `cargo test` also has to link for the target. `cargo build` does only where
/// it builds a binary or dynamic library, so Cargo is asked first. Other checks
/// only compile for it, so a `no_std` target passes them here as it would there.
pub fn probe_toolchain(
    worktree: &Path,
    checks: &[Check],
    audit: &Audit,
    sandbox: &dyn HardSandbox,
    prepared_root: Option<&Path>,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(TOOLCHAIN_PROBE_SEC);
    for (options, group) in toolchain_probes(checks) {
        // A prior configuration's fresh Cargo artifacts must not mask a bad compiler.
        let probe = Probe {
            worktree,
            scratch: CheckHome::new(worktree, checks, prepared_root)?,
            audit,
            sandbox,
            deadline,
        };
        let build: &[&str] = if group.test { &["test", "--no-run"] } else { &["check"] };
        let outcome = probe.empty_crate("lib", "#![no_std]\n#![allow(warnings)]\n", build, &options)?;
        if outcome.exit_code != 0 {
            return Err(probe.refusal(&outcome));
        }
        if group.test {
            continue;
        }
        for check in group.builds {
            if !probe.links_for_target(check)? {
                continue;
            }
            // A target without `std` cannot build this program although the
            // clone's own may, so only the linker's failure refuses.
            let outcome = probe.empty_crate("bin", "fn main() {}\n", &["build"], &options)?;
            if outcome.exit_code != 0 && linker_failed(&outcome.stderr) {
                return Err(probe.refusal(&outcome));
            }
            break;
        }
    }
    Ok(())
}

/// rustc's two linker errors: the program is missing, or it failed.
fn linker_failed(stderr: &str) -> bool {
    stderr
        .lines()
        .any(|line| line.starts_with("error: linker `") || line.starts_with("error: linking with `"))
}

/// True where Cargo's unit graph holds an artifact linked for an explicit
/// target. One without a platform is the host's, which the build script covers.
fn graph_links_for_target(graph: &serde_json::Value) -> bool {
    let linked = |unit: &serde_json::Value| {
        unit["mode"] == "build"
            && !unit["platform"].is_null()
            && unit["target"]["crate_types"].as_array().is_some_and(|kinds| {
                kinds
                    .iter()
                    .any(|kind| kind == "bin" || kind == "cdylib" || kind == "dylib")
            })
    };
    graph["units"].as_array().is_some_and(|units| units.iter().any(linked))
}

/// One configuration's isolated scratch, under the deadline all of them share.
struct Probe<'a> {
    worktree: &'a Path,
    scratch: CheckHome,
    audit: &'a Audit,
    sandbox: &'a dyn HardSandbox,
    deadline: Instant,
}

impl Probe<'_> {
    fn cargo(&self) -> &CargoInputs {
        self.scratch
            .cargo
            .as_ref()
            .expect("a Cargo check loads prepared inputs")
    }

    /// Build a crate of ours that holds a build script and one `kind` target.
    fn empty_crate(&self, kind: &str, source: &str, build: &[&str], options: &[&str]) -> Result<SandboxOutcome> {
        let krate = self.scratch.home.path().join(format!("probe-{kind}"));
        std::fs::create_dir(&krate)?;
        let header = if kind == "bin" {
            "[[bin]]\nname = \"cgah-probe\""
        } else {
            "[lib]"
        };
        let manifest = format!(
            "[package]\nname = \"cgah-probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n{header}\npath = \"{kind}.rs\"\n[workspace]\n"
        );
        std::fs::write(krate.join("Cargo.toml"), manifest)?;
        std::fs::write(krate.join("build.rs"), "#![allow(warnings)]\nfn main() {}\n")?;
        std::fs::write(krate.join(format!("{kind}.rs")), source)?;
        let manifest = krate.join("Cargo.toml").display().to_string();
        // Not `CargoInputs::argv`: its `--frozen` would refuse this crate wherever
        // the clone's configuration holds a `[patch]`, which Cargo writes to the lock.
        let program = self.cargo().cargo.display().to_string();
        let config = self.cargo().config.display().to_string();
        let argv: Vec<String> = [program.as_str(), "--config", &config]
            .iter()
            .chain(build)
            .chain(&["--offline", "--quiet", "--manifest-path", &manifest])
            .chain(options)
            .map(|arg| arg.to_string())
            .collect();
        self.run(kind, &argv, &self.scratch.env)
    }

    /// Whether this `cargo build` links anything for its target, from Cargo's
    /// own plan: package and target selection are its rules, not ours. The plan
    /// is an unstable option of the pinned toolchain. Where Cargo gives none,
    /// the check is left to fail or pass by itself.
    fn links_for_target(&self, check: &Check) -> Result<bool> {
        let mut plan: Vec<String> = check.argv.iter().take_while(|arg| *arg != "--").cloned().collect();
        plan.extend(["--unit-graph", "-Z", "unstable-options"].map(String::from));
        // A real plan exceeds the sandbox's captured output, so it goes to a file.
        let file = self.scratch.home.path().join("unit-graph.json");
        let mut argv: Vec<String> = ["/bin/sh", "-c", "out=$1; shift; exec \"$@\" >\"$out\"", "sh"]
            .map(String::from)
            .to_vec();
        argv.push(file.display().to_string());
        argv.extend(self.cargo().argv(&plan)?);
        let mut env = self.scratch.env.clone();
        env.insert("RUSTC_BOOTSTRAP".into(), "1".into());
        if self.run("plan", &argv, &env)?.exit_code != 0 {
            return Ok(false);
        }
        let graph = read_untrusted(&file, "the build plan")
            .ok()
            .and_then(|text| serde_json::from_slice(&text).ok());
        Ok(graph.is_some_and(|graph| graph_links_for_target(&graph)))
    }

    /// Run one step in the sandbox. Running out of the shared time refuses.
    fn run(&self, step: &str, argv: &[String], env: &BTreeMap<String, String>) -> Result<SandboxOutcome> {
        // The sandbox accepts whole seconds. Never round up or start a new
        // compiler when less than one second remains.
        let remaining = self.deadline.saturating_duration_since(Instant::now()).as_secs();
        let outcome = if remaining == 0 {
            SandboxOutcome {
                exit_code: -1,
                timed_out: true,
                stdout: String::new(),
                stderr: String::new(),
            }
        } else {
            let (home, reads) = (self.scratch.home.path(), &self.cargo().read_roots);
            self.sandbox
                .run_prepared(argv, self.worktree, env, remaining, home, reads)
        };
        let timed_out = outcome.timed_out || Instant::now() >= self.deadline;
        self.audit.log(json!({
            "event": "agentic_executor_toolchain_probe", "step": step, "exit_code": outcome.exit_code,
            "ok": outcome.exit_code == 0 && !timed_out, "timed_out": timed_out, "sandbox": self.sandbox.name(),
        }));
        if timed_out {
            return Err(HarnessError::sandbox_unavailable(format!(
                "Cargo toolchain checks timed out within the shared {TOOLCHAIN_PROBE_SEC}s budget; no planner was called"
            )));
        }
        Ok(outcome)
    }

    fn refusal(&self, outcome: &SandboxOutcome) -> HarnessError {
        HarnessError::sandbox_unavailable(format!(
            "Cargo cannot build an empty crate inside the {} sandbox, so no planner was called; \
             fix the host's compiler and linker or the repository's Cargo configuration: {}",
            self.sandbox.name(),
            crate::common::clip_chars(outcome.stderr.trim(), 600)
        ))
    }
}

/// Run every check sequentially inside the sandbox. `sandbox` is for tests;
/// production callers pass `None` and get `production_sandbox(allow_linux_netns_fallback)`.
pub fn run_verification(
    worktree: &Path,
    checks: &[Check],
    audit: &Audit,
    sandbox: Option<&dyn HardSandbox>,
    prepared_root: Option<&Path>,
    allow_linux_netns_fallback: bool,
) -> Result<VerificationReport> {
    if checks.is_empty() {
        return Ok(VerificationReport {
            ok: true,
            results: Vec::new(),
        });
    }
    let owned: Option<Box<dyn HardSandbox>> = if sandbox.is_none() {
        Some(production_sandbox(allow_linux_netns_fallback)?)
    } else {
        None
    };
    let backend: &dyn HardSandbox = match sandbox {
        Some(s) => s,
        None => owned.as_deref().expect("production sandbox"),
    };
    let CheckHome { home, env, cargo } = CheckHome::new(worktree, checks, prepared_root)?;
    let reads = cargo.as_ref().map(|c| c.read_roots.as_slice()).unwrap_or(&[]);
    let mut results = Vec::new();
    for check in checks {
        let argv = if check.cargo_subcommand().is_some() {
            cargo.as_ref().expect("prepared Cargo inputs").argv(&check.argv)?
        } else {
            check.argv.clone()
        };
        let outcome: SandboxOutcome =
            backend.run_prepared(&argv, worktree, &env, check.timeout_sec, home.path(), reads);
        let ok = outcome.exit_code == 0 && !outcome.timed_out;
        // Before the refusals below, so the check that ends a run is recorded too.
        audit.log(json!({
            "event": "agentic_executor_check_result", "check": check.name, "exit_code": outcome.exit_code,
            "ok": ok, "timed_out": outcome.timed_out, "sandbox": backend.name(),
        }));
        if outcome.exit_code == -3 {
            return Err(HarnessError::config(format!(
                "verification capture failed for '{}': {}; inspect the check before retrying",
                check.name, outcome.stderr
            )));
        }
        if outcome.timed_out && check.cargo_subcommand().is_some() {
            return Err(HarnessError::config(format!("verification check '{}' timed out after {}s; inspect resource usage or adjust its budget before retrying", check.name, check.timeout_sec)));
        }
        if outcome.exit_code != 0 && check.cargo_subcommand().is_some() && cargo_preparation_failure(&outcome.stderr) {
            return Err(super::prepared::missing("check could not use locked sources, toolchain, or permitted output paths; review preparation and sandbox-compatible test paths"));
        }
        results.push(CheckResult {
            name: check.name.clone(),
            exit_code: outcome.exit_code,
            ok,
            stdout: outcome.stdout,
            stderr: super::sandbox::truncate_output(&outcome.stderr),
            timed_out: outcome.timed_out,
        });
    }
    Ok(VerificationReport {
        ok: results.iter().all(|r| r.ok),
        results,
    })
}

/// Cargo status verbs (right-aligned on stderr); their lines name crates and paths only.
const CARGO_STATUS_VERBS: [&str; 12] = [
    "Adding",
    "Blocking",
    "Building",
    "Checking",
    "Compiling",
    "Dirty",
    "Doc-tests",
    "Documenting",
    "Finished",
    "Fresh",
    "Locking",
    "Running",
];

/// A Cargo line that only quotes a package or target name, or relays text a
/// package's build script printed. None of them can name a preparation fault.
fn quotes_repository_text(line: &str) -> bool {
    // error: test failed, to rerun pass `-p pkg --test name` (also doctest, bench).
    if line.starts_with("error: ") && line.contains(" failed, to rerun pass `") {
        return true;
    }
    // warning: `pkg` (lib test) generated 2 warnings (run `cargo fix ...`)
    if line.starts_with("warning: `") && line.contains("` (") && line.contains(") generated ") {
        return true;
    }
    // warning: pkg@1.2.3: text / error: pkg@1.2.3: text (cargo:warning=, cargo::error=).
    line.strip_prefix("warning: ")
        .or_else(|| line.strip_prefix("error: "))
        .and_then(|rest| rest.split_once(": "))
        .and_then(|(id, _)| id.split_once('@'))
        .is_some_and(|(name, version)| {
            !name.is_empty()
                && !name.contains(char::is_whitespace)
                && version.starts_with(|c: char| c.is_ascii_digit())
                && !version.contains(char::is_whitespace)
        })
}

/// True when a failed Cargo check's stderr says preparation, not the candidate,
/// is at fault. Only Cargo's and the toolchain's own lines are matched: a rustc
/// diagnostic with a source location (header, `-->` line and snippet up to the
/// blank line), status lines, `could not compile`, the rerun hints, warning
/// counts and build-script messages quote repository code, names or text, so a
/// candidate that calls a function or names a test target `checksum` fails as
/// an ordinary check the planner can see instead of aborting the run.
fn cargo_preparation_failure(stderr: &str) -> bool {
    const PREPARATION: [&str; 7] = [
        "no matching package",
        "failed to load source",
        "failed to get",
        "checksum",
        "could not execute process",
        "operation not permitted",
        "permission denied",
        // No stale-lock phrase on purpose: shipped `protected_write_paths` keep
        // every Cargo.toml, Cargo.lock and .cargo/ out of a candidate's reach,
        // and `CargoInputs::load` already refuses a lock with no prepared
        // snapshot. A stale lock here means an operator unprotected manifests
        // and the candidate rewired local (path/workspace) dependencies: that
        // is planner feedback, not an unprepared toolchain. A new registry
        // crate still aborts above via "no matching package", because it needs
        // operator-approved `--online` preparation (see the stale-lock test).
    ];
    let mut lines = stderr.lines().peekable();
    while let Some(line) = lines.next() {
        if lines.peek().is_some_and(|next| next.trim_start().starts_with("-->")) {
            if !line.trim().is_empty() {
                for snippet in lines.by_ref() {
                    if snippet.trim().is_empty() {
                        break;
                    }
                }
            }
            continue;
        }
        // The build script owns the indented stdout and stderr, including blank lines.
        if line.starts_with("error: failed to run custom build command for `") {
            while lines
                .next_if(|l| l.is_empty() || l.starts_with(' ') || *l == "Caused by:")
                .is_some()
            {}
            continue;
        }
        if line.starts_with("error: ") && line.ends_with(" targets failed:") {
            while lines.next_if(|l| l.starts_with("    `")).is_some() {}
            continue;
        }
        let status = line
            .trim_start()
            .split_once(' ')
            .is_some_and(|(verb, _)| line.starts_with(' ') && CARGO_STATUS_VERBS.contains(&verb));
        if !status && !line.starts_with("error: could not compile `") && !quotes_repository_text(line) {
            let lower = line.to_lowercase();
            if PREPARATION.iter().any(|word| lower.contains(word)) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{cargo_preparation_failure, scrubbed_env, toolchain_probes, Check, ALLOWED_ENV_VARS};
    use crate::common::child_env::{telemetry_opt_outs, Child};

    #[test]
    fn toolchain_probes_share_only_equivalent_options_and_link_when_needed() {
        let checks = [
            "cargo check --target host --config build.jobs=1",
            "cargo test --target=host --config=build.jobs=1 -- --target ignored",
            "cargo clippy --target host --config build.jobs=1",
            "cargo check --target other --config build.jobs=1",
            "cargo check --target host --config build.jobs=2",
            "cargo fmt --check",
            "python3 -m pytest",
        ]
        .map(|cmd| Check::new("fixture", cmd.split_whitespace().map(str::to_owned).collect()).unwrap());
        let probes = toolchain_probes(&checks);
        assert_eq!(probes.len(), 3);
        for (target, jobs, link) in [
            ("host", "build.jobs=1", true),
            ("other", "build.jobs=1", false),
            ("host", "build.jobs=2", false),
        ] {
            assert_eq!(probes[&vec!["--target", target, "--config", jobs]].test, link);
        }
    }

    #[test]
    fn scrubbed_env_is_the_allowlist_plus_proxy_hostility_plus_the_verifier_opt_outs() {
        let env = scrubbed_env();
        for key in env.keys() {
            let fixed = [
                "NO_PROXY",
                "no_proxy",
                "PIP_NO_INDEX",
                "PIP_DISABLE_PIP_VERSION_CHECK",
                "CARGO_NET_OFFLINE",
            ];
            let opt_out = telemetry_opt_outs(Child::VerificationCheck)
                .iter()
                .any(|(k, _)| k == key);
            assert!(
                ALLOWED_ENV_VARS.contains(&key.as_str()) || fixed.contains(&key.as_str()) || opt_out,
                "{key} is not allowlisted, fixed or an opt-out"
            );
        }
        assert_eq!(env.get("NO_PROXY").map(String::as_str), Some("*"));
        assert_eq!(env.get("CARGO_NET_OFFLINE").map(String::as_str), Some("true"));
        for (key, value) in telemetry_opt_outs(Child::VerificationCheck) {
            assert_eq!(env.get(*key).map(String::as_str), Some(*value), "{key}");
        }
        assert!(
            !env.contains_key("GH_NO_UPDATE_NOTIFIER"),
            "the verifier set is not the gh set"
        );
        assert!(!env.contains_key("HTTPS_PROXY"));
    }

    #[test]
    fn candidate_code_naming_a_preparation_word_is_an_ordinary_check_failure() {
        // Real cargo 1.89 stderr for a crate named `checksum-tool` calling `checksum()`.
        let compile_error = "    Checking checksum-tool v0.1.0 (/w/checksum-tool)\n\
error[E0425]: cannot find function `checksum` in this scope\n \
--> src/lib.rs:1:14\n  |\n1 | pub fn f() { checksum() }\n  |              ^^^^^^^^ not found in this scope\n\n\
For more information about this error, try `rustc --explain E0425`.\n\
error: could not compile `checksum-tool` (lib) due to 1 previous error\n";
        assert!(!cargo_preparation_failure(compile_error));
        let macro_error = "error: cannot find macro `permission_denied` in this scope\n --> src/lib.rs:2:5\n  |\n2 |     permission_denied!();\n  |     ^^^^^^^^^^^^^^^^^\n\n";
        assert!(!cargo_preparation_failure(macro_error));
    }

    #[test]
    fn cargo_lines_quoting_names_or_build_script_text_are_ordinary_check_failures() {
        // Real cargo 1.89 and 1.97 stderr (paths shortened to /w). Each is a
        // failed test or build script the planner can fix, not a missing
        // preparation.
        for stderr in [
            // A test target named `checksum`.
            "     Running tests/checksum.rs (/w/target/debug/deps/checksum-8a64cdff760b36d2)\n\
error: test failed, to rerun pass `--test checksum`\n",
            // A workspace package named `checksum-tool`, then --no-fail-fast's list.
            "error: test failed, to rerun pass `-p checksum-tool --lib`\n   \
Doc-tests other\nerror: doctest failed, to rerun pass `-p other --doc`\n\
error: 2 targets failed:\n    `-p checksum-tool --lib`\n    `-p other --doc`\n",
            // Its compiler-warning summary (1.97 adds the `cargo fix` hint).
            "warning: `checksum-tool` (lib) generated 1 warning (run `cargo fix --lib -p checksum-tool` to apply 1 suggestion)\n\
warning: `checksum-tool` (lib test) generated 1 warning (1 duplicate)\n\
error: test failed, to rerun pass `--lib`\n",
            // Text a build script printed through cargo:warning= and cargo::error=.
            "warning: demo2@0.1.0: failed to get git revision; using unknown\n\
error: test failed, to rerun pass `--lib`\n",
            "   Compiling demo5 v0.1.0 (/w/e)\n\
error: demo5@0.1.0: checksum mismatch in generated table\nerror: build script logged errors\n",
            // A failing build script: the package name and the script's own stderr.
            "error: failed to run custom build command for `checksum-tool v0.1.0 (/w)`\n\nCaused by:\n  \
process didn't exit successfully: `/w/target/debug/build/checksum-tool-1a2b3c4d5e6f7a8b/build-script-build` (exit status: 101)\n  \
--- stdout\n  cargo:rerun-if-changed=build.rs\n\n  --- stderr\n  failed to get git revision\n",
        ] {
            assert!(!cargo_preparation_failure(stderr), "{stderr}");
        }
        // Cargo's own preparation error on the next line still aborts.
        for stderr in [
            "warning: demo2@0.1.0: using unknown revision\nerror: no matching package named `serde` found\n",
            "error: 2 targets failed:\n    `--lib`\nerror: could not execute process `rustc -vV` (never executed)\n",
        ] {
            assert!(cargo_preparation_failure(stderr), "{stderr}");
        }
    }

    #[test]
    fn cargo_and_toolchain_preparation_errors_still_abort() {
        for stderr in [
            "error: failed to get `serde` as a dependency of package `x v0.1.0 (/w)`\n\nCaused by:\n  failed to load source for dependency `serde`\n",
            "error: no matching package named `serde` found\n",
            "error: checksum for `itoa v1.0.0` changed between lock files\n",
            "error: could not execute process `rustc -vV` (never executed)\n\nCaused by:\n  Permission denied (os error 13)\n",
            "error: linking with `cc` failed: exit status: 1\n  |\n  = note: ld: cannot open output file: Operation not permitted\n",
            "    Compiling x v0.1.0 (/w)\nerror: couldn't create a temp dir: Permission denied (os error 13) at path \"/w/target\"\n",
        ] {
            assert!(cargo_preparation_failure(stderr), "{stderr}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn classify_cargo_before_clipping_a_source_location() {
        use super::super::sandbox::{ArgvListSandbox, HardSandbox, MAX_OUTPUT_CHARS};
        let dir = tempfile::tempdir().unwrap();
        let diagnostic = "error[E0425]: cannot find function `checksum` in this scope\n";
        let full = format!(
            "{}\n{diagnostic} --> src/lib.rs:1:14\n\n{}",
            "w".repeat(MAX_OUTPUT_CHARS / 2 - diagnostic.len() - 1),
            "warning: unused\n".repeat(1000)
        );
        std::fs::write(dir.path().join("diagnostic"), full).unwrap();
        let result = ArgvListSandbox.run_prepared(
            &["/bin/sh".into(), "-c".into(), "cat diagnostic >&2; exit 1".into()],
            dir.path(),
            &Default::default(),
            10,
            dir.path(),
            &[],
        );
        assert_eq!(result.exit_code, 1);
        assert!(result.stderr.contains("checksum"));
        assert!(!cargo_preparation_failure(&result.stderr));
    }

    #[test]
    fn long_cargo_diagnostics_preserve_preparation_and_build_script_context() {
        // A preparation error past the cut still aborts.
        let late = format!(
            "{}\nerror: could not execute process `rustc -vV` (never executed)\n\nCaused by:\n  Permission denied (os error 13)\n",
            "warning: unused\n".repeat(2_000)
        );
        assert!(cargo_preparation_failure(&late));
        // Blank lines inside a long build script failure do not end its output.
        let cut = format!(
            "{}error: failed to run custom build command for `x v0.1.0 (/w)`\n\nCaused by:\n{}\nerror: test failed, to rerun pass `--lib`\n",
            "w\n".repeat(10_000),
            "  permission denied in the script's own stderr\n\n".repeat(250)
        );
        assert!(
            !cargo_preparation_failure(&cut),
            "whole, the block is the script's text"
        );
    }

    #[test]
    fn a_candidate_made_stale_lock_is_an_ordinary_check_failure() {
        // Real stderr when a manifest edit outdates the lock under the prepared
        // `--frozen` argv: cargo 1.89 wording, then cargo 1.97 wording. Both put
        // the path mid-sentence, so no fixed phrase spans them.
        for flag in ["--frozen", "--locked"] {
            for stderr in [
                format!("error: cannot update the lock file /w/Cargo.lock because {flag} was passed to prevent this\n"),
                format!("error: the lock file /w/Cargo.lock needs to be updated but {flag} was passed to prevent this\nIf you want to try to generate the lock file without accessing the network, remove the {flag} flag and use --offline instead.\n"),
            ] {
                assert!(!cargo_preparation_failure(&stderr), "{stderr}");
            }
        }
    }
}
