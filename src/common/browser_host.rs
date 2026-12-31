//! One browser session process. It owns the Playwright sidecar for the whole
//! session. The coding check sandbox is not involved, and this is not an MCP call.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::browser::{
    AssertionRecord, AssertionStatus, Decision, ElementDraft, ExpectationSource, InputKind, Session, VerifyReport,
};
use super::config::AppConfig;
use super::home::Home;

/// Model turns for the fixture. The board needs about four tool calls.
const MAX_TURNS: usize = 6;
/// Refused or failed actions in a row before a task stops.
const MAX_REFUSALS_IN_A_ROW: usize = 3;
/// Held requests and handoffs a task report lists for the operator.
const MAX_FOR_OPERATOR: usize = 20;
/// Longest operator task text a run accepts.
pub const MAX_TASK_CHARS: usize = 2_000;
/// Largest sidecar reply line. The sidecar caps every field (40 elements,
/// hrefs and the URL at 8,192 characters, text at 4,000), which stays far
/// under this even with JSON escaping; only a broken sidecar reaches it.
const MAX_REPLY_BYTES: u64 = 4 * 1024 * 1024;
/// Longest wait for one sidecar reply. The slowest op (navigate: 10 s load,
/// up to 14 s to settle, then an observation with 5 s steps) fits well inside,
/// and three failures in a row still end before the default 900 s task deadline.
const SIDECAR_CALL_TIMEOUT: Duration = Duration::from_secs(75);
/// One model call when no task deadline was given (a direct CLI run).
const MODEL_CALL_TIMEOUT: Duration = Duration::from_secs(180);
/// Why a task with a deadline stopped once the deadline passed.
const OUT_OF_TIME: &str = "the task's time budget ran out";
/// Prompt tokens a task needs room for, by the bytes/4 estimate: the tool list,
/// the system text, a `MAX_TASK_CHARS` task, 12 turns of calls and one live
/// observation at the sidecar's caps (older ones are retired). Opt-in text
/// from earlier pages uses only the remaining space in this estimate.
pub const TASK_PROMPT_TOKENS: u64 = 12_000;
/// Characters of a link target an observation shows the model.
const MAX_SHOWN_HREF_CHARS: usize = 300;
/// Page dialogs one observation shows the model, and the characters of each.
const MAX_SHOWN_DIALOGS: usize = 5;
const MAX_SHOWN_DIALOG_CHARS: usize = 320;
/// Pixels one model `scroll` moves the page: about two screens, inside the
/// policy kernel's 2,000.
const SCROLL_STEP_PX: i64 = 1_500;
/// Longest model `wait`, matching the policy kernel's 5,000 ms.
const MAX_WAIT_SECONDS: u64 = 5;

/// The only variables a browser child sees. Chrome renderers parse hostile
/// pages and inherit this, so provider keys and tokens never enter it.
pub fn child_environment() -> std::collections::BTreeMap<String, String> {
    [
        "PATH",
        "HOME",
        "LANG",
        "LC_ALL",
        "TMPDIR",
        "TMP",
        "TEMP",
        "SystemRoot",
        "WINDIR",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "CGAGENTHARNESS_HOME",
    ]
    .iter()
    .filter_map(|key| std::env::var(key).ok().map(|value| ((*key).to_string(), value)))
    .collect()
}

/// The shipped `browser.sidecar`: relative to the server's working directory.
pub const DEFAULT_SIDECAR: &str = "browser/sidecar.mjs";
/// Where `browser prepare` installs the app's Playwright, under the home.
const PREPARED_DIR: &str = "browser";
/// The name the app's sidecar runs under, in the bundle and in `<home>/browser`.
const SIDECAR_FILE: &str = "sidecar.mjs";
/// `package.json` and `package-lock.json` are a few KiB; refuse anything larger.
const MAX_PACKAGE_FILE_BYTES: u64 = 1024 * 1024;
/// Names the sidecar's Playwright home to a bundled sidecar (sidecar.mjs).
const PLAYWRIGHT_ROOT_ENV: &str = "CGAH_PLAYWRIGHT_ROOT";

/// `Contents/Resources/browser` of the app bundle that `exe` runs from, when
/// it runs as `<name>.app/Contents/MacOS/<binary>`.
fn bundled_browser_dir(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    (macos.file_name()? == "MacOS" && contents.file_name()? == "Contents" && app.extension()? == "app")
        .then(|| contents.join("Resources").join("browser"))
}

/// Whether `script` is an app bundle's own sidecar
/// (`<name>.app/Contents/Resources/browser/<file>`).
fn is_bundled_script(script: &Path) -> bool {
    let names = |path: Option<&Path>| path.and_then(Path::file_name).map(|name| name.to_os_string());
    let browser = script.parent();
    let resources = browser.and_then(Path::parent);
    let contents = resources.and_then(Path::parent);
    let app = contents.and_then(Path::parent);
    names(browser).is_some_and(|n| n == "browser")
        && names(resources).is_some_and(|n| n == "Resources")
        && names(contents).is_some_and(|n| n == "Contents")
        && app.and_then(Path::extension).is_some_and(|ext| ext == "app")
}

/// This build's `/browse` files. The app runs and installs from these
/// compiled-in bytes, never from what the bundle holds after a check.
const SHIPPED_SIDECAR: &[u8] = include_bytes!("../../browser/sidecar.mjs");
const SHIPPED_PACKAGE: &[u8] = include_bytes!("../../browser/package.json");
const SHIPPED_LOCK: &[u8] = include_bytes!("../../browser/package-lock.json");

/// What this build bundles in `Contents/Resources/browser`. macOS does not
/// re-check an app's Resources against its ad-hoc signature at run time, so,
/// as the desktop shell does for `prepare-cargo.py` and `start-web.sh`, the
/// backend compares these bytes before a session starts or `browser prepare`
/// stages anything, and refuses a bundle that changed.
const BUNDLED_BROWSER_FILES: [(&str, &[u8]); 3] = [
    (SIDECAR_FILE, SHIPPED_SIDECAR),
    ("package.json", SHIPPED_PACKAGE),
    ("package-lock.json", SHIPPED_LOCK),
];

/// Refuses a bundled browser directory unless each file is a regular file
/// holding exactly the bytes this build shipped. The read stops one byte past
/// the shipped length.
fn check_bundled_browser(dir: &Path) -> Result<(), String> {
    for (name, shipped) in BUNDLED_BROWSER_FILES {
        let path = dir.join(name);
        let mut bytes = Vec::with_capacity(shipped.len());
        let same = std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
            && std::fs::File::open(&path)
                .and_then(|file| file.take(shipped.len() as u64 + 1).read_to_end(&mut bytes))
                .is_ok_and(|_| bytes == shipped);
        if !same {
            return Err(format!(
                "the app's bundled browser/{name} differs from this build; reinstall the app"
            ));
        }
    }
    Ok(())
}

/// The sidecar `browser` runs. An absolute path, or a relative one that exists
/// under the working directory, is used as given. The shipped default, missing
/// there, falls back to the copy bundled with the app, whose backend runs from
/// `/` (`desktop/src/backend.rs`).
fn resolve_sidecar(configured: &Path, cwd: &Path, exe: &Path) -> PathBuf {
    if configured.is_absolute() || configured != Path::new(DEFAULT_SIDECAR) || cwd.join(configured).exists() {
        return configured.to_path_buf();
    }
    match bundled_browser_dir(exe).map(|dir| dir.join("sidecar.mjs")) {
        Some(bundled) if bundled.is_file() => bundled,
        _ => configured.to_path_buf(),
    }
}

/// A small JSON file, read with a size cap.
fn read_small_json(path: &Path) -> Option<Value> {
    let file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(MAX_PACKAGE_FILE_BYTES + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 > MAX_PACKAGE_FILE_BYTES {
        return None;
    }
    serde_json::from_str(&text).ok()
}

/// The Playwright version this build's lockfile pins.
fn shipped_playwright() -> Option<String> {
    serde_json::from_slice::<Value>(SHIPPED_LOCK).ok()?["packages"]["node_modules/playwright"]["version"]
        .as_str()
        .map(str::to_string)
}

/// The Playwright version installed under `root/node_modules`.
fn installed_playwright(root: &Path) -> Option<String> {
    read_small_json(&root.join("node_modules/playwright/package.json"))?["version"]
        .as_str()
        .map(str::to_string)
}

/// Checks that the sidecar can load Playwright before it starts. A clone's
/// sidecar loads it from `node_modules` beside the script. The app's bundled
/// copy must hold this build's bytes and loads it from `<home>/browser`, which
/// `browser prepare` fills, at the version the bundle pins; that directory is
/// returned.
fn playwright_for(script: &Path, home: &Path) -> Result<Option<PathBuf>, String> {
    if !is_bundled_script(script) {
        return if script
            .parent()
            .is_some_and(|dir| dir.join("node_modules/playwright").exists())
        {
            Ok(None)
        } else {
            Err("playwright is not prepared. From browser/, run PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm ci --ignore-scripts. A session does not install it.".into())
        };
    }
    let bundle = script.parent().unwrap_or(script);
    check_bundled_browser(bundle)?;
    let root = home.join(PREPARED_DIR);
    let exe = std::env::current_exe().map_or_else(|_| "cgagentharness".into(), |exe| exe.display().to_string());
    let prepare = format!("In Terminal, run '{exe}' browser prepare. A session does not install it.");
    let want = shipped_playwright();
    match (installed_playwright(&root), want) {
        (_, None) => {
            Err("the app's bundled browser/package-lock.json names no Playwright version; reinstall the app".into())
        }
        (Some(have), Some(want)) if have == want => Ok(Some(root)),
        (None, Some(_)) => Err(format!(
            "playwright is not prepared for the app in {}. {prepare}",
            root.display()
        )),
        (Some(have), Some(want)) => Err(format!(
            "{} has Playwright {have}, and this app needs {want}. {prepare}",
            root.display()
        )),
    }
}

/// Writes one of this build's files into `dir`. A temporary name unique to
/// this call, then a rename: concurrent writers never share a temporary, and a
/// symlink at the final name is replaced, not followed.
fn stage_file(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    let temporary = dir.join(format!(".{name}.{:016x}.tmp", rand::random::<u64>()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|err| format!("cannot write {}: {err}", temporary.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&temporary, dir.join(name)))
        .map_err(|err| {
            let _ = std::fs::remove_file(&temporary);
            format!("cannot write {}: {err}", dir.join(name).display())
        })
}

/// The script `node` runs, and where it loads Playwright from. A clone runs
/// its own sidecar. The app runs this build's compiled-in sidecar, written
/// into `<home>/browser` beside the Playwright `browser prepare` installed:
/// the bundle is checked, never run, so a change to it after the check
/// cannot reach `node`.
fn sidecar_to_run(script: &Path, home: &Path) -> Result<(PathBuf, Option<PathBuf>), String> {
    let Some(root) = playwright_for(script, home)? else {
        return Ok((script.to_path_buf(), None));
    };
    if std::fs::symlink_metadata(&root).map_or(true, |meta| !meta.is_dir()) {
        return Err(format!(
            "{} is not a directory; remove it, then rerun browser prepare",
            root.display()
        ));
    }
    stage_file(&root, SIDECAR_FILE, SHIPPED_SIDECAR)?;
    Ok((root.join(SIDECAR_FILE), Some(root)))
}

/// `cgagentharness browser prepare`: the operator installs the Playwright
/// version the app's bundle pins into `<home>/browser`, from the npm registry
/// with install scripts off and no browser download. The server never runs
/// it. Exit codes: 0 prepared, 2 npm or the result failed, 3 not an app
/// bundle, bundled files that differ from this build, no npm, or the home is
/// unusable.
fn prepare_browser(exe: &Path, home: &Path) -> u8 {
    let Some(bundle) = bundled_browser_dir(exe) else {
        eprintln!("cgagentharness: browser prepare is for the app; in a clone, run PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm ci --ignore-scripts in browser/");
        return 3;
    };
    if let Err(err) = check_bundled_browser(&bundle) {
        eprintln!("cgagentharness: {err}");
        return 3;
    }
    let Some(want) = shipped_playwright() else {
        eprintln!("cgagentharness: the app's bundled browser/package-lock.json names no Playwright version; reinstall the app");
        return 3;
    };
    let dir = home.join(PREPARED_DIR);
    if std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.file_type().is_symlink()) {
        eprintln!("cgagentharness: {} is a symlink; remove it, then rerun", dir.display());
        return 3;
    }
    if let Err(err) = std::fs::create_dir_all(&dir) {
        eprintln!("cgagentharness: cannot create {}: {err}", dir.display());
        return 3;
    }
    for (name, bytes) in [("package.json", SHIPPED_PACKAGE), ("package-lock.json", SHIPPED_LOCK)] {
        if let Err(err) = stage_file(&dir, name, bytes) {
            eprintln!("cgagentharness: {err}");
            return 3;
        }
    }
    println!(
        "installing Playwright {want} into {} (npm ci, no install scripts, no browser download)",
        dir.display()
    );
    let status = Command::new("npm")
        .args([
            "ci",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
            "--no-update-notifier",
        ])
        .current_dir(&dir)
        .env("PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD", "1")
        .stdin(Stdio::null())
        .status();
    match status {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("cgagentharness: npm was not found on PATH; install Node.js (brew install node), then rerun");
            return 3;
        }
        Err(err) => {
            eprintln!("cgagentharness: npm did not start: {err}");
            return 2;
        }
        Ok(status) if !status.success() => {
            eprintln!("cgagentharness: npm ci failed ({status}); the lines above say why");
            return 2;
        }
        Ok(_) => {}
    }
    match installed_playwright(&dir) {
        Some(have) if have == want => {
            println!(
                "prepared Playwright {want} in {}; /browse in the app can use it now",
                dir.display()
            );
            0
        }
        have => {
            eprintln!(
                "cgagentharness: npm ci finished, but {} has Playwright {}, not {want}",
                dir.display(),
                have.as_deref().unwrap_or("none")
            );
            2
        }
    }
}

/// Prefix of a task's Chrome profile in the temporary directory. The sidecar
/// names it `cgah-browser-<its pid>-<random>` (`freshProfile` in sidecar.mjs).
const PROFILE_PREFIX: &str = "cgah-browser-";

/// Removes the Chrome profiles of browser tasks whose sidecar is gone, and
/// returns how many. A task killed at its deadline cannot remove its own, and
/// it holds that task's cookies and cache. The sidecar does the same when a
/// task starts; the server calls this at start, so a profile does not wait for
/// the next task (#894).
pub fn sweep_stale_profiles() -> usize {
    sweep_profiles_in(&std::env::temp_dir(), &super::process::pid_alive)
}

/// Only a real directory named `cgah-browser-<digits>-...` whose pid is dead is
/// removed. A name without a pid is left alone, whatever it holds: nothing
/// says who owns it, and such a directory has held a harness home.
fn sweep_profiles_in(dir: &Path, alive: &dyn Fn(u32) -> bool) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(profile_owner) else {
            continue;
        };
        // file_type does not follow a symlink, so a link is never followed.
        if alive(pid) || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if std::fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The sidecar pid in a profile directory's name, or `None` for any other name.
fn profile_owner(name: &str) -> Option<u32> {
    let (pid, rest) = name.strip_prefix(PROFILE_PREFIX)?.split_once('-')?;
    (!rest.is_empty() && !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
        .then(|| pid.parse().ok())
        .flatten()
}

/// The first granted origin the shared web block list covers, or that cannot
/// be checked at all. It checks the normalized origin Chrome is actually
/// granted, not the operator's raw text, and fails closed on a parse error.
pub fn blocked_origin(policy: &crate::server::web_policy::Policy, session: &Session) -> Option<String> {
    session.grant_strings().into_iter().find(|origin| {
        crate::server::web_policy::canonical_url(&format!("{origin}/")).map_or(true, |url| policy.blocks(&url))
    })
}

/// The shared policy re-read now, because it can change during a task.
/// Fails closed when it cannot be read.
fn policy_refusal_now(session: &Session) -> Option<String> {
    let home = Home::resolve(None);
    let policy = home
        .load_config()
        .ok()
        .and_then(|cfg| crate::server::web_search::WebTool::new(&home.tools_dir(), &cfg).ok())
        .and_then(|web| web.policy().ok());
    match policy {
        Some(policy) => {
            blocked_origin(&policy, session).map(|origin| format!("{origin} is on the shared web block list"))
        }
        None => Some("the shared web policy could not be read".into()),
    }
}

/// Where a session's request verdicts come from.
enum PolicySource {
    /// A fixture session on a loopback page, which the public block list
    /// cannot name: nothing is refused.
    Open,
    /// The shared policy file and its rule cap.
    File(PathBuf, usize),
    /// The home or its config could not be read: every request is refused.
    Unreadable,
}

/// Answers the sidecar about each URL Chrome is about to request, so a
/// path-scoped block rule holds inside a granted origin (#899). The file is
/// re-read for every question and parsed again only when its bytes changed,
/// so an edit applies to the next request, not the next model turn. An
/// unreadable or invalid policy refuses every request.
struct RequestPolicy {
    source: PolicySource,
    snapshot: Option<(Vec<u8>, crate::server::web_policy::Policy)>,
    /// Fixtures only: a loopback origin and the public-looking name the block
    /// rules use for it, because a rule cannot name a private address.
    alias: Option<(String, String)>,
}

impl RequestPolicy {
    fn open() -> Self {
        Self::from(PolicySource::Open)
    }

    /// The operator's saved policy; unreadable when the home or config is.
    fn shared() -> Self {
        let home = Home::resolve(None);
        let file = home
            .load_config()
            .ok()
            .and_then(|cfg| crate::server::web_search::WebTool::new(&home.tools_dir(), &cfg).ok())
            .map(|web| web.policy_file());
        Self::from(file.map_or(PolicySource::Unreadable, |(path, max_rules)| {
            PolicySource::File(path, max_rules)
        }))
    }

    fn from(source: PolicySource) -> Self {
        Self {
            source,
            snapshot: None,
            alias: None,
        }
    }

    fn refuses(&mut self, raw: &str) -> bool {
        let (path, max_rules) = match &self.source {
            PolicySource::Open => return false,
            PolicySource::Unreadable => return true,
            PolicySource::File(path, max_rules) => (path, *max_rules),
        };
        let Ok(bytes) = crate::server::web_policy::Policy::read(path, max_rules) else {
            self.snapshot = None;
            return true;
        };
        if self.snapshot.as_ref().is_none_or(|(seen, _)| *seen != bytes) {
            self.snapshot = crate::server::web_policy::Policy::parse(&bytes, max_rules)
                .ok()
                .map(|policy| (bytes, policy));
        }
        let renamed = self
            .alias
            .as_ref()
            .and_then(|(from, to)| raw.strip_prefix(from.as_str()).map(|rest| format!("{to}{rest}")));
        self.snapshot
            .as_ref()
            .is_none_or(|(_, policy)| policy.blocks_request(renamed.as_deref().unwrap_or(raw)))
    }
}

/// Decides one request the sidecar has paused for the operator (#995). It is
/// given the sidecar's question: method, whole URL, content type, size, the
/// body's SHA-256 and a text preview. All of it but the hash is page-written.
/// It may block for as long as the session's wait; `true` sends the request.
pub type Approver = std::sync::Arc<dyn Fn(&Value) -> bool + Send + Sync>;

/// Told the number of a question the sidecar answered no by itself while its
/// [`Approver`] was still deciding: the wait ran out, or the request is gone.
pub type Withdrawn = std::sync::Arc<dyn Fn(u64) + Send + Sync>;

/// Takeover for one session: how long a paused request waits, and who decides.
#[derive(Clone)]
pub struct Takeover {
    pub wait: Duration,
    pub approver: Approver,
    /// Lets a blocked `approver` stop waiting; `None` when it cannot.
    pub withdrawn: Option<Withdrawn>,
}

/// What a session does with a write the model's own action caused. None is
/// ever sent unless the operator approves it under `Ask`.
#[derive(Clone)]
enum Holds {
    /// Held for the operator: it ends the task.
    EndTask,
    /// Paused for the operator's verdict first (takeover, #995).
    Ask(Takeover),
    /// A read-only task: held and refused like a page's own request, listed
    /// for the operator, and the task goes on. Nothing is asked.
    Background { include_page_evidence: bool },
}

/// The longest wait a session may ask the sidecar for; it clamps to the same.
pub const MAX_TAKEOVER_WAIT: Duration = Duration::from_secs(600);

/// One observe/act surface the model loop drives. It takes the wire ops that
/// `sidecar_op` builds. The browser sidecar is the only driver today;
/// `computer::kimi_cu_call` maps the same ops for the native one later.
pub trait Driver {
    fn call(&mut self, op: Value) -> Result<Value, String>;
    /// True when no write the model causes is put to the operator: it is held
    /// as background and the task goes on (`Holds::Background`).
    fn read_only(&self) -> bool {
        false
    }
    fn include_page_evidence(&self) -> bool {
        false
    }
}

/// Fixture controls a sidecar session can start with. Only test-support
/// fixtures set any; `Sidecar::start_with` drops them in any other build.
#[derive(Clone, Copy, Default)]
struct FixtureSeams {
    /// Release an approved request with a body other than the one the
    /// operator was shown, to prove the network gate refuses it (#1123).
    rewrite_approved_body: bool,
    /// How long each write's Fetch pause waits before it is decided, after
    /// Network has reported the write: lands that decision after the
    /// late-submit window, or after the action that caused it returned (#1247).
    write_gate_delay: Duration,
}

/// The Node sidecar for one session. Dropping it closes stdin, so the sidecar
/// closes Chrome and exits. A sidecar that lingers is killed.
struct Sidecar {
    child: Child,
    /// Shared with the reader thread, which writes request verdicts.
    stdin: std::sync::Arc<std::sync::Mutex<Option<ChildStdin>>>,
    /// Reply lines from a reader thread, so a call can stop waiting.
    replies: Receiver<Result<String, String>>,
    next_id: u64,
    call_timeout: Duration,
    /// The task deadline: no call waits past it, held or not.
    deadline: Option<Instant>,
    /// The sidecar proxy's loopback port, from its `start` reply. Only the
    /// guard fixture uses it, to probe the proxy without the credential.
    proxy_port: Option<u16>,
    /// Started with `Holds::Background`.
    read_only: bool,
    include_page_evidence: bool,
}

impl Sidecar {
    /// Takes the child's stdin and stdout. A thread reads one bounded line at
    /// a time and stops at end of file, an error or an oversized line. It
    /// answers the sidecar's `check` lines itself, from `policy`, so a page's
    /// requests get a verdict while the task waits on the model too. An
    /// `approve` line is answered on its own thread by the operator's approver,
    /// so block-list questions keep being answered while the operator decides.
    /// Without an approver, or while one decision is already open, the answer
    /// is no. A `withdrawn` line closes the open decision it names: the
    /// sidecar already answered that question no, so the next one can be asked.
    fn attach(
        mut child: Child,
        call_timeout: Duration,
        mut policy: RequestPolicy,
        operator: Option<(Approver, Option<Withdrawn>)>,
    ) -> Result<Self, String> {
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("sidecar pipes missing".into());
        };
        let stdin = std::sync::Arc::new(std::sync::Mutex::new(Some(stdin)));
        let verdicts = stdin.clone();
        // The number of the question being decided; zero when none is.
        let deciding = std::sync::Arc::new(AtomicU64::new(0));
        let (approver, withdrawn) = operator.map_or((None, None), |(approver, withdrawn)| (Some(approver), withdrawn));
        let (send, replies) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                // A page cannot make this process buffer without limit.
                let reply = match (&mut reader).take(MAX_REPLY_BYTES + 1).read_line(&mut line) {
                    Ok(0) => break,
                    Ok(read) if read as u64 > MAX_REPLY_BYTES => {
                        Err(format!("sidecar reply exceeded {MAX_REPLY_BYTES} bytes"))
                    }
                    Ok(_) => {
                        if let Some(verdict) = request_verdict(&line, &mut policy) {
                            // A lost verdict is a refusal: the sidecar stops waiting.
                            if let Some(stdin) = verdicts.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
                                let _ = writeln!(stdin, "{verdict}").and_then(|()| stdin.flush());
                            }
                            continue;
                        }
                        if let Some(question) = approval_question(&line) {
                            answer_approval(question, approver.clone(), deciding.clone(), verdicts.clone());
                            continue;
                        }
                        if let Some(id) = withdrawn_question(&line) {
                            // Only the open decision closes; its approver is told to stop waiting.
                            if deciding
                                .compare_exchange(id, 0, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok()
                            {
                                if let Some(withdrawn) = &withdrawn {
                                    withdrawn(id);
                                }
                            }
                            continue;
                        }
                        Ok(line)
                    }
                    Err(err) => Err(err.to_string()),
                };
                let last = reply.is_err();
                if send.send(reply).is_err() || last {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            replies,
            next_id: 0,
            call_timeout,
            deadline: None,
            proxy_port: None,
            read_only: false,
            include_page_evidence: false,
        })
    }

    /// The sidecar is mid-line or unresponsive: stop it so every later call
    /// fails at once instead of waiting.
    fn stop(&mut self, why: String) -> String {
        *self.stdin.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let _ = self.child.kill();
        format!("{why}; the session was stopped")
    }

    /// `allow_private` lets IP-literal grants reach loopback and private
    /// addresses; only test-support fixtures pass true.
    fn start(
        script: &Path,
        session: &Session,
        headless: bool,
        allow_private: bool,
        policy: RequestPolicy,
    ) -> Result<Self, String> {
        Self::start_with(
            script,
            session,
            headless,
            allow_private,
            policy,
            Holds::EndTask,
            FixtureSeams::default(),
        )
    }

    /// `start`, with what `holds` says about a write the model's action
    /// caused: under `Ask` it stays paused for the operator's verdict instead
    /// of failing at once; under `Background` it never ends the task.
    /// `seams` reach the sidecar only in a test-support build; everything else
    /// passes the default, which turns them all off.
    fn start_with(
        script: &Path,
        session: &Session,
        headless: bool,
        allow_private: bool,
        policy: RequestPolicy,
        holds: Holds,
        seams: FixtureSeams,
    ) -> Result<Self, String> {
        let (read_only, include_page_evidence, takeover) = match holds {
            Holds::Ask(takeover) => (false, false, Some(takeover)),
            Holds::EndTask => (false, false, None),
            Holds::Background { include_page_evidence } => (true, include_page_evidence, None),
        };
        let (script, playwright_root) = sidecar_to_run(script, &Home::resolve(None).root)?;
        let child = Command::new("node")
            .arg(&script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .env_clear()
            .envs(child_environment())
            .env("PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD", "1")
            // Only a bundled sidecar gets it: where `browser prepare` put Playwright.
            .envs(playwright_root.iter().map(|root| (PLAYWRIGHT_ROOT_ENV, root)))
            .spawn()
            .map_err(|err| format!("node sidecar failed to start: {err}"))?;
        let wait = takeover
            .as_ref()
            .map_or(Duration::ZERO, |takeover| takeover.wait.min(MAX_TAKEOVER_WAIT));
        // An op whose request is paused answers only after the verdict or the wait.
        let call_timeout = SIDECAR_CALL_TIMEOUT + wait;
        let operator = takeover.map(|takeover| (takeover.approver, takeover.withdrawn));
        let mut sidecar = Self::attach(child, call_timeout, policy, operator)?;
        let started = sidecar.call(json!({
            "op": "start",
            "grants": session.grant_strings(),
            "headless": headless,
            "allow_private": allow_private,
            "rewrite_approved_body": seams.rewrite_approved_body && cfg!(feature = "test-support"),
            "write_gate_delay_ms": if cfg!(feature = "test-support") {
                seams.write_gate_delay.as_millis() as u64
            } else {
                0
            },
            "takeover_wait_ms": wait.as_millis() as u64,
            // A sidecar that does not know it holds as before: the task ends.
            "read_only": read_only,
            "include_page_evidence": include_page_evidence,
            // This host reads `withdrawn` lines; one that does not never asks for them.
            "report_withdrawn": true,
        }))?;
        if started.get("ok") != Some(&Value::Bool(true)) {
            return Err(format!("sidecar refused start: {started}"));
        }
        sidecar.proxy_port = started["result"]["proxy_port"]
            .as_u64()
            .and_then(|port| u16::try_from(port).ok());
        sidecar.read_only = read_only;
        sidecar.include_page_evidence = include_page_evidence;
        Ok(sidecar)
    }
}

impl Driver for Sidecar {
    fn call(&mut self, mut message: Value) -> Result<Value, String> {
        self.next_id += 1;
        message["id"] = json!(self.next_id);
        {
            let mut stdin = self.stdin.lock().unwrap_or_else(|p| p.into_inner());
            let stdin = stdin.as_mut().ok_or("sidecar stdin closed")?;
            writeln!(stdin, "{message}").map_err(|err| err.to_string())?;
            stdin.flush().map_err(|err| err.to_string())?;
        }
        // A stuck renderer fails this call; the task's report still comes back.
        let timeout = self.deadline.map_or(self.call_timeout, |deadline| {
            self.call_timeout
                .min(deadline.saturating_duration_since(Instant::now()))
        });
        let line = match self.replies.recv_timeout(timeout) {
            Ok(Ok(line)) => line,
            Ok(Err(why)) => return Err(self.stop(why)),
            Err(RecvTimeoutError::Timeout) if out_of_time(self.deadline).is_some() => {
                return Err(self.stop(OUT_OF_TIME.to_string()));
            }
            Err(RecvTimeoutError::Timeout) => {
                let secs = self.call_timeout.as_secs();
                return Err(self.stop(format!("sidecar did not answer within {secs} s")));
            }
            Err(RecvTimeoutError::Disconnected) => return Err("sidecar closed the pipe".into()),
        };
        serde_json::from_str(&line)
            .map_err(|err| format!("sidecar reply was not json: {err}: {}", truncate(&line, 300)))
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn include_page_evidence(&self) -> bool {
        self.include_page_evidence
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        drop(self.stdin.lock().unwrap_or_else(|p| p.into_inner()).take());
        for _ in 0..50 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The answer to one sidecar `check` line, or `None` when `line` is an
/// ordinary reply. The sidecar writes `check` first on those lines and `id`
/// first on replies, so page text inside a reply cannot pass for a question.
/// A question without a URL is refused.
fn request_verdict(line: &str, policy: &mut RequestPolicy) -> Option<Value> {
    if !line.starts_with("{\"check\":") {
        return None;
    }
    let question: Value = serde_json::from_str(line).ok()?;
    let allow = question["url"].as_str().is_some_and(|url| !policy.refuses(url));
    Some(json!({"verdict": question["check"], "allow": allow}))
}

/// The sidecar's question about one paused request, or `None` when `line` is
/// anything else. As with `check`, the sidecar writes `approve` first on these
/// lines and `id` first on replies, so page text inside a reply cannot pass
/// for a question.
fn approval_question(line: &str) -> Option<Value> {
    if !line.starts_with("{\"approve\":") {
        return None;
    }
    serde_json::from_str(line).ok()
}

/// The number of a question the sidecar answered no by itself, or `None` when
/// `line` is anything else. The sidecar writes `withdrawn` first on these
/// lines, as it does `approve` on a question.
fn withdrawn_question(line: &str) -> Option<u64> {
    if !line.starts_with("{\"withdrawn\":") {
        return None;
    }
    serde_json::from_str::<Value>(line).ok()?["withdrawn"].as_u64()
}

/// Answer one approval question off the reader thread. One decision is open
/// at a time, under its question's number; a second question, one with no
/// number, or any question with no approver, is refused at once. A lost answer
/// is a refusal: the sidecar stops waiting by itself. A decision the sidecar
/// withdrew is already closed when its approver returns, and stays closed.
fn answer_approval(
    question: Value,
    approver: Option<Approver>,
    deciding: std::sync::Arc<AtomicU64>,
    stdin: std::sync::Arc<std::sync::Mutex<Option<ChildStdin>>>,
) {
    let write = |allow: bool, id: &Value, stdin: &std::sync::Mutex<Option<ChildStdin>>| {
        let verdict = json!({"verdict": id, "allow": allow});
        if let Some(stdin) = stdin.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            let _ = writeln!(stdin, "{verdict}").and_then(|()| stdin.flush());
        }
    };
    let id = question["approve"].as_u64().filter(|id| *id != 0);
    let open = |id: u64| {
        deciding
            .compare_exchange(0, id, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    };
    let (Some(approver), Some(id)) = (approver, id.filter(|id| open(*id))) else {
        write(false, &question["approve"], &stdin);
        return;
    };
    thread::spawn(move || {
        let allow = approver(&question);
        let _ = deciding.compare_exchange(id, 0, Ordering::AcqRel, Ordering::Acquire);
        write(allow, &question["approve"], &stdin);
    });
}

/// Copies the requests one action left for the operator from the sidecar's
/// answer (`from`: an observation, or a failed reply) into its `outcome`.
/// Empty lists are left out.
fn note_operator_requests(from: &Value, outcome: &mut Value) {
    for (reported, named) in [
        // Held as the operator's step: never sent, and it ends the task.
        ("held", "held_for_operator"),
        // Requests a page sent on its own: never sent, listed, and the task goes on.
        ("held_background", "held_in_background"),
        // Requests the operator approved and the gate then sent.
        ("approved", "approved_by_operator"),
    ] {
        if let Some(rows) = from
            .get(reported)
            .filter(|rows| rows.as_array().is_some_and(|rows| !rows.is_empty()))
        {
            outcome[named] = rows.clone();
        }
    }
}

/// What the last action left for the operator, once the model has finished:
/// the sidecar's `drain` op, sent by the host only (fixed name, no args; the
/// model has no tool for it). Its rows are named as an action's outcome names
/// them. A failed reply still carries what it queued, beside its `error`.
fn drain_for_operator(sidecar: &mut dyn Driver) -> Value {
    let reply = match sidecar.call(json!({"op": "drain"})) {
        Ok(reply) => reply,
        Err(err) => return json!({"error": err}),
    };
    let mut outcome = json!({});
    if reply.get("ok") == Some(&Value::Bool(true)) {
        let result = &reply["result"];
        note_operator_requests(result, &mut outcome);
        if !["held", "held_background", "approved"].into_iter().all(|key| {
            result[key]
                .as_array()
                .is_some_and(|rows| rows.iter().all(Value::is_string))
        }) {
            outcome["error"] = json!("invalid browser drain reply");
        }
    } else {
        note_operator_requests(&reply, &mut outcome);
        outcome["error"] = reply.get("error").cloned().unwrap_or(reply);
    }
    outcome
}

/// Decide, execute and re-mint one action. A refusal or handoff comes back as
/// `decision` and a sidecar failure as `error`. Neither ends the session.
fn step(session: &mut Session, sidecar: &mut dyn Driver, wire: &Value) -> Value {
    let decision = session.decide(wire);
    if !decision.is_allow() {
        return json!({"decision": format!("{decision:?}")});
    }
    let reply = match sidecar_op(session, wire).and_then(|op| sidecar.call(op)) {
        Ok(reply) => reply,
        Err(err) => return json!({"error": err}),
    };
    if reply.get("ok") != Some(&Value::Bool(true)) {
        let mut outcome = match reply["redirect_origin"].as_str() {
            Some(origin) => {
                json!({"error": "Page redirect requires a separate browser grant", "redirect_origin": origin})
            }
            None => json!({"error": reply.get("error").cloned().unwrap_or_else(|| reply.clone())}),
        };
        // A click can send a request and then fail to load its page: the
        // request it left held, or that the operator approved, happened.
        note_operator_requests(&reply, &mut outcome);
        return outcome;
    }
    let result = reply.get("result").cloned().unwrap_or(json!({}));
    // What the page showed is what a model-driven task may later navigate to
    // or type (#901): its URL, text, element names and option labels.
    let raw_elements = result["elements"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let shown: Vec<&str> = result["text"]
        .as_str()
        .into_iter()
        .chain(raw_elements.iter().filter_map(|el| el["name"].as_str()))
        .chain(
            raw_elements
                .iter()
                .flat_map(|el| el["options"].as_array().into_iter().flatten())
                .filter_map(Value::as_str),
        )
        .collect();
    session.saw_page(result["url"].as_str(), &shown);
    let mut outcome = json!({"url": result.get("url"), "text": result.get("text")});
    note_operator_requests(&result, &mut outcome);
    if let Some(origins) = result
        .get("not_granted")
        .filter(|origins| origins.as_array().is_some_and(|rows| !rows.is_empty()))
    {
        outcome["not_granted"] = origins.clone();
    }
    if result["blocked"].as_u64().is_some_and(|count| count > 0) {
        outcome["blocked_by_policy"] = result["blocked"].clone();
    }
    // Page-written, like the text: shown to the model, never obeyed by the host.
    if let Some(dialogs) = result
        .get("dialogs")
        .and_then(Value::as_array)
        .filter(|rows| !rows.is_empty())
    {
        let shown: Vec<String> = dialogs
            .iter()
            .filter_map(Value::as_str)
            .take(MAX_SHOWN_DIALOGS)
            .map(|text| truncate(text, MAX_SHOWN_DIALOG_CHARS))
            .collect();
        outcome["dialogs"] = json!(shown);
    }
    if let Some(note) = page_note(wire, &result) {
        outcome["more"] = json!(note);
    }
    if let Some(elements) = result.get("elements").and_then(Value::as_array) {
        let drafts = drafts_from(elements);
        let tabs = drafts
            .iter()
            .filter(|draft| draft.role.eq_ignore_ascii_case("tab"))
            .map(|draft| draft.name.clone())
            .collect();
        match session.mint(tabs, drafts) {
            Ok(obs) => {
                let rows: Vec<Value> = obs
                    .elements
                    .iter()
                    .map(|el| {
                        let mut row = json!({"ref_id": el.ref_id, "role": el.role, "name": el.name});
                        let fact = session.fact(&el.ref_id);
                        // The full target stays in the fact that follow_link uses.
                        if let Some(href) = fact.and_then(|fact| fact.href.as_deref()) {
                            row["href"] = json!(shown_href(href));
                        }
                        // A select box's option labels are page text for `select`, not refs.
                        if let Some(options) = fact
                            .and_then(|fact| fact.snapshot_ref.as_deref())
                            .and_then(|snapshot| elements.iter().find(|raw| raw["ref"] == snapshot))
                            .and_then(|raw| raw.get("options"))
                        {
                            row["options"] = options.clone();
                        }
                        row
                    })
                    .collect();
                outcome["elements"] = json!(rows);
            }
            Err(err) => outcome["observation_error"] = json!(format!("{err:?}")),
        }
    }
    outcome
}

/// What the model should know about an observation that is one page of a
/// longer one, or that came back empty.
fn page_note(wire: &Value, result: &Value) -> Option<String> {
    let (page, pages) = (result["page"].as_u64()?, result["pages"].as_u64()?);
    let empty =
        result["text"].as_str().is_none_or(str::is_empty) && result["elements"].as_array().is_none_or(Vec::is_empty);
    if page < pages {
        Some(format!(
            "page {page} of {pages}: observe with page {} continues, and observe with find lists only what contains a word",
            page + 1
        ))
    } else if page > pages {
        Some(format!("there is no page {page}; the last one is {pages}"))
    } else if empty && wire.get("find").is_some_and(Value::is_string) {
        Some("nothing on this page contains that text".into())
    } else {
        None
    }
}

/// Serve `page`, navigate to it, run `steps`, then require `done` on the last
/// page text. A step may name its ref as `@Name` from the latest observation.
fn run_fixture(
    page: &str,
    steps: &[Value],
    done: impl Fn(&str) -> bool,
    sidecar: &Path,
    headless: bool,
) -> Result<String, String> {
    let (origin, port) = serve_html(page)?;
    let session = Session::general([&origin]).map_err(|err| format!("{err:?}"))?;
    let mut all = vec![json!({"action":"navigate","url": format!("http://127.0.0.1:{port}/")})];
    all.extend_from_slice(steps);
    let log = drive(session, sidecar, &all, headless)?;
    if !done(log.lines().next_back().unwrap_or("")) {
        return Err(format!("fixture text was not visible:\n{log}"));
    }
    Ok(log)
}

pub fn run_browse_demo(sidecar: &Path, headless: bool) -> Result<String, String> {
    let steps = [
        json!({"action":"select_tab","tab":"Open"}),
        json!({"action":"type","ref_id":"@Filter","text":"open"}),
    ];
    run_fixture(FIXTURE_PAGE, &steps, board_complete, sidecar, headless)
}

pub fn run_verify_demo(sidecar: &Path, headless: bool) -> Result<String, String> {
    let expectation = ExpectationSource::TrustedTest {
        id: "fixture-marker".into(),
    };
    let (_, base_port) = serve_html("<p>base has no marker</p>")?;
    let (_, head_port) = serve_html("<p>MARKER-OK</p>")?;
    let base = read_page(sidecar, base_port, headless)?;
    let head = read_page(sidecar, head_port, headless)?;
    let base_pass = base.contains("MARKER-OK");
    let head_pass = head.contains("MARKER-OK");
    let report = VerifyReport {
        scenario: "marker is present after the fix".into(),
        expectation,
        revision: "demo-fixture".into(),
        assertions: vec![
            AssertionRecord {
                name: "base lacks MARKER-OK".into(),
                status: if base_pass {
                    AssertionStatus::Failed
                } else {
                    AssertionStatus::Passed
                },
            },
            AssertionRecord {
                name: "head shows MARKER-OK".into(),
                status: if head_pass {
                    AssertionStatus::Passed
                } else {
                    AssertionStatus::Failed
                },
            },
        ],
        containment: "chromium proxy plus route abort; the sidecar closes Chrome on stdin EOF and is killed if it lingers, not whole-tree containment",
    };
    let body = serde_json::to_string_pretty(&report_json(&report, &base, &head)).map_err(|err| err.to_string())?;
    if !report.passed() {
        return Err(body);
    }
    Ok(body)
}

fn read_page(sidecar: &Path, port: u16, headless: bool) -> Result<String, String> {
    let url = format!("http://127.0.0.1:{port}/");
    let session = Session::pr_verify(&url, &[]).map_err(|err| format!("{err:?}"))?;
    drive(session, sidecar, &[json!({"action":"navigate","url": url})], headless)
}

/// Run fixed steps. A step may carry `expect`: `handoff` (the policy must hand
/// it to the operator), `held` (the sidecar must hold a request as the
/// operator's step), `background` (it must hold one as the page's own, and
/// none as the operator's) or `shows <text>` (the step's outcome must contain
/// it). Any other refusal or sidecar error fails the run.
fn drive(mut session: Session, script: &Path, steps: &[Value], headless: bool) -> Result<String, String> {
    // Fixtures serve on 127.0.0.1: a private grant needs a test-support build.
    let mut sidecar = Sidecar::start(
        script,
        &session,
        headless,
        cfg!(feature = "test-support"),
        RequestPolicy::open(),
    )?;
    let mut last_text = String::new();
    let mut rows: Vec<Value> = Vec::new();
    let mut lines = Vec::new();
    for spec in steps {
        let mut wire = spec.clone();
        let expect = wire.as_object_mut().and_then(|fields| fields.remove("expect"));
        if let Some(name) = wire
            .get("ref_id")
            .and_then(Value::as_str)
            .and_then(|r| r.strip_prefix('@'))
        {
            let id = rows
                .iter()
                .find(|row| row["name"] == name)
                .and_then(|row| row["ref_id"].as_str())
                .ok_or_else(|| format!("{name} was not in the last observation"))?
                .to_string();
            wire["ref_id"] = json!(id);
        }
        let outcome = step(&mut session, &mut sidecar, &wire);
        lines.push(format!("{} -> {}", wire["action"], truncate(&outcome.to_string(), 300)));
        match expect.as_ref().and_then(Value::as_str) {
            Some("handoff") if handed_off(&outcome) => continue,
            Some("held") if outcome.get("held_for_operator").is_some() => {}
            Some("background")
                if outcome.get("held_in_background").is_some() && outcome.get("held_for_operator").is_none() => {}
            Some(shows)
                if shows
                    .strip_prefix("shows ")
                    .is_some_and(|want| outcome.to_string().contains(want)) => {}
            Some(other) => return Err(format!("expected {other} on {wire}:\n{}", lines.join("\n"))),
            None if outcome.get("error").is_some() || outcome.get("decision").is_some() => {
                return Err(format!("refused or failed on {wire}:\n{}", lines.join("\n")))
            }
            None => {}
        }
        if let Some(text) = outcome.get("text").and_then(Value::as_str) {
            last_text = text.to_string();
        }
        if let Some(seen) = outcome.get("elements").and_then(Value::as_array) {
            rows = seen.clone();
        }
    }
    lines.push(last_text);
    Ok(lines.join("\n"))
}

fn sidecar_op(session: &Session, wire: &Value) -> Result<Value, String> {
    let action = wire.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "navigate" => Ok(json!({"op":"navigate","url": wire["url"]})),
        "observe" => Ok(json!({"op":"observe","page": wire.get("page"),"find": wire.get("find")})),
        "select_tab" => Ok(json!({"op":"select_tab","tab": wire["tab"]})),
        "wait" => Ok(json!({"op":"wait","timeout_ms": wire["timeout_ms"]})),
        "scroll" => Ok(json!({"op":"scroll","dy": wire["dy"]})),
        "click" | "follow_link" | "type" | "press_enter" | "select" => {
            let id = wire.get("ref_id").and_then(Value::as_str).unwrap_or("");
            let target = session
                .fact(id)
                .and_then(|fact| fact.snapshot_ref.clone())
                .ok_or_else(|| format!("stale or unknown ref {id}"))?;
            Ok(json!({"op": action, "target": {"ref": target}, "text": wire.get("text"), "value": wire.get("value")}))
        }
        _ => Err("malformed browser action".into()),
    }
}

fn drafts_from(elements: &[Value]) -> Vec<ElementDraft> {
    elements
        .iter()
        .filter_map(|el| {
            let name = el.get("name")?.as_str()?.to_string();
            let role = el.get("role")?.as_str()?.to_string();
            let input = match el.get("input").and_then(|v| v.as_str()) {
                Some("secret") => InputKind::Secret,
                Some("text") => InputKind::Text,
                _ => InputKind::None,
            };
            Some(ElementDraft {
                role,
                name,
                href: el.get("href").and_then(|v| v.as_str()).map(str::to_string),
                input,
                snapshot_ref: el.get("ref").and_then(|v| v.as_str()).map(str::to_string),
            })
        })
        .collect()
}

fn serve_html(body: &str) -> Result<(String, u16), String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|err| err.to_string())?;
    let port = listener.local_addr().map_err(|err| err.to_string())?.port();
    let page = format!("<!doctype html><html><body>{body}</body></html>");
    thread::spawn(move || {
        for _ in 0..32 {
            let Ok((mut socket, _)) = listener.accept() else { break };
            let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut socket, &mut buf);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}",
                page.len()
            );
            let _ = std::io::Write::write_all(&mut socket, response.as_bytes());
        }
    });
    Ok((format!("http://127.0.0.1:{port}"), port))
}

fn report_json(report: &VerifyReport, base: &str, head: &str) -> Value {
    json!({
        "scenario": report.scenario,
        "expectation_source": format!("{:?}", report.expectation),
        "passed": report.passed(),
        "revision": report.revision,
        "containment": report.containment,
        "assertions": report.assertions.iter().map(|row| {
            json!({"name": row.name, "status": format!("{:?}", row.status)})
        }).collect::<Vec<_>>(),
        "base_excerpt": base.chars().take(400).collect::<String>(),
        "head_excerpt": head.chars().take(400).collect::<String>(),
    })
}

/// How one `browser run` task may act, beyond its grants.
#[derive(Clone, Copy, Default)]
pub struct TaskMode {
    /// Loopback origins: fixture runs in a test-support build only.
    pub allow_private: bool,
    /// `--read-only`: a write the model's action causes is held as
    /// background, never asked about, and does not end the task.
    pub read_only: bool,
    pub include_page_evidence: bool,
}

/// Run one operator task with the local model. Grants come only from
/// `origins`. The report is `finished` once the model calls `finish` or replies
/// without a tool call; a spent turn budget is not success. With a `deadline`,
/// a model call gets the time left, not a fixed limit, and no turn starts
/// after it, so the report is printed before the server stops the process.
fn run_task(
    script: &Path,
    headless: bool,
    (model, server, deadline): (&str, &ModelServer, Option<Instant>),
    task: &str,
    origins: &[String],
    max_turns: usize,
    TaskMode {
        allow_private,
        read_only,
        include_page_evidence,
    }: TaskMode,
) -> Result<Value, String> {
    let mut session = Session::general(origins).map_err(|err| format!("{err:?}"))?;
    // Origins only: a requested URL's path or query (a token, say) never reaches
    // the prompt or the report.
    let grants = session.grant_strings();
    // A fixture session reaches only the loopback page this binary serves,
    // which the public-URL block list cannot check and would always refuse.
    let policy = if allow_private {
        RequestPolicy::open()
    } else {
        RequestPolicy::shared()
    };
    // Only a job started with a wait has someone to ask (#995); a read-only
    // task asks no one.
    let holds = match JOB_TAKEOVER.get().cloned() {
        _ if read_only => Holds::Background { include_page_evidence },
        Some(takeover) => Holds::Ask(takeover),
        None => Holds::EndTask,
    };
    let mut sidecar = Sidecar::start_with(
        script,
        &session,
        headless,
        allow_private,
        policy,
        holds,
        FixtureSeams::default(),
    )?;
    sidecar.deadline = deadline;
    let tools = browser_tools();
    let mut chat = |messages: &[Value]| {
        ollama_chat(server, model, messages, &tools, call_timeout(deadline))
            .map_err(|err| out_of_time(deadline).unwrap_or(err))
    };
    let report = model_loop(
        &mut session,
        &mut sidecar,
        &mut chat,
        &|session: &Session| {
            job_turn()
                .or_else(|| out_of_time(deadline))
                .or_else(|| (!allow_private).then(|| policy_refusal_now(session)).flatten())
        },
        task,
        &grants,
        max_turns,
    );
    drop(sidecar);
    let mut report = report?;
    report["model"] = json!(model);
    Ok(report)
}

/// Why a job's task stopped once its server asked it to, or went away.
pub const JOB_CANCELLED_REASON: &str = "cancelled by the operator";

/// True in a `browser run --job` child: a server holds its stdin and reads
/// its stdout line by line.
static JOB_MODE: AtomicBool = AtomicBool::new(false);
/// Set once that server sent `cancel` or closed the pipe.
static JOB_CANCELLED: AtomicBool = AtomicBool::new(false);
static JOB_TURNS: AtomicUsize = AtomicUsize::new(0);

/// Set by `browser run --job --takeover-wait-sec=N`: the job's server decides
/// held requests, through this process's stdout and stdin.
static JOB_TAKEOVER: std::sync::OnceLock<Takeover> = std::sync::OnceLock::new();

/// One line of a job's stdin: stop, or the operator's answer to the request
/// with this id. Anything else is ignored.
#[derive(Debug, PartialEq)]
enum JobInput {
    Cancel,
    Verdict { id: u64, allow: bool },
}

fn job_input(line: &str) -> Option<JobInput> {
    let line = line.trim();
    if line == "cancel" {
        return Some(JobInput::Cancel);
    }
    let message: Value = serde_json::from_str(line).ok()?;
    let allow = match message["verdict"].as_str()? {
        "approve" => true,
        "deny" => false,
        _ => return None,
    };
    Some(JobInput::Verdict {
        id: message["id"].as_u64()?,
        allow,
    })
}

/// When a held request stops waiting: after `wait`, or at the task deadline.
fn hold_until(now: Instant, wait: Duration, deadline: Option<Instant>) -> Instant {
    deadline.map_or(now + wait, |deadline| deadline.min(now + wait))
}

/// What reaches a job's waiting approver.
enum JobAnswer {
    /// The owner's verdict on the question with this number.
    Verdict(u64, bool),
    /// The sidecar withdrew a question: its number is in the withdrawn set.
    Withdrawn,
    /// The job's input ended or asked for a cancel.
    Closed,
}

/// Numbers of questions the sidecar withdrew while a job approver had not yet
/// finished with them. Kept apart from the answer channel: approvers run one
/// at a time but not in question order, so a withdrawal read off the channel
/// by another question's approver would be lost to its own.
type WithdrawnSet = std::sync::Mutex<std::collections::BTreeSet<u64>>;

/// True, once, when question `id` was withdrawn.
fn take_withdrawn(withdrawn: &WithdrawnSet, id: u64) -> bool {
    withdrawn.lock().unwrap_or_else(|p| p.into_inner()).remove(&id)
}

/// How question `id` ends: the owner's verdict, the sidecar's withdrawal, the
/// wait running out at `until`, or the job's input closing (`cancelled` is
/// set before `Closed` is sent, so a later question reads it). An answer to
/// another question is not this one's. A withdrawal is read from `withdrawn`,
/// whichever approver its wake-up message reached.
fn await_verdict(
    answers: &Receiver<JobAnswer>,
    cancelled: &AtomicBool,
    withdrawn: &WithdrawnSet,
    id: u64,
    until: Instant,
) -> &'static str {
    loop {
        if cancelled.load(Ordering::Acquire) {
            return "cancelled";
        }
        if take_withdrawn(withdrawn, id) {
            return "withdrawn";
        }
        match answers.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(JobAnswer::Verdict(answered, true)) if answered == id => return "approved",
            Ok(JobAnswer::Verdict(answered, false)) if answered == id => return "denied",
            Ok(JobAnswer::Verdict(..) | JobAnswer::Withdrawn) => continue,
            Ok(JobAnswer::Closed) | Err(RecvTimeoutError::Disconnected) => return "cancelled",
            Err(RecvTimeoutError::Timeout) => return "expired",
        }
    }
}

/// Job mode for this process: read stdin on a thread until a `cancel` line
/// or end of input. Either ends the task before its next model turn, so a
/// task whose server is gone does not keep driving Chrome. With `wait`, a
/// request held as the operator's step is announced on stdout and waits that
/// long for a verdict line, or until the task `deadline`; cancel, end of input
/// and silence all mean no.
fn watch_job_input(wait: Option<Duration>, deadline: Option<Instant>) {
    JOB_MODE.store(true, Ordering::Release);
    let (verdicts, answers) = mpsc::channel::<JobAnswer>();
    if let Some(wait) = wait {
        let answers = std::sync::Mutex::new(answers);
        let gone = std::sync::Arc::new(WithdrawnSet::default());
        let withdrawn_ids = gone.clone();
        let approver: Approver = std::sync::Arc::new(move |question: &Value| {
            let Some(id) = question["approve"].as_u64() else {
                return false;
            };
            // Taken before the question is announced: a question asked right
            // after a withdrawn one is announced only once that one's
            // `resumed` line is out, so the server never clears the new one.
            let answers = answers.lock().unwrap_or_else(|p| p.into_inner());
            // Withdrawn while an earlier question's approver held the
            // channel: it was never announced, and is not announced now.
            if take_withdrawn(&gone, id) {
                return false;
            }
            let now = Instant::now();
            // The sidecar says how long this question waits: an action's
            // later question has only the time its earlier ones left.
            let wait = question["wait_ms"]
                .as_u64()
                .map_or(wait, |ms| wait.min(Duration::from_millis(ms)));
            let until = hold_until(now, wait, deadline);
            let wait_sec = until.saturating_duration_since(now).as_secs();
            job_event(json!({"event": "waiting", "wait_sec": wait_sec, "question": question}));
            let decision = await_verdict(&answers, &JOB_CANCELLED, &gone, id, until);
            job_event(json!({"event": "resumed", "id": id, "decision": decision}));
            decision == "approved"
        });
        let withdrawals = std::sync::Mutex::new(verdicts.clone());
        let withdrawn: Withdrawn = std::sync::Arc::new(move |id: u64| {
            // Recorded first, then whichever approver is waiting is woken.
            withdrawn_ids.lock().unwrap_or_else(|p| p.into_inner()).insert(id);
            let _ = withdrawals
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .send(JobAnswer::Withdrawn);
        });
        let _ = JOB_TAKEOVER.set(Takeover {
            wait,
            approver,
            withdrawn: Some(withdrawn),
        });
    }
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            match job_input(&line) {
                Some(JobInput::Cancel) => break,
                Some(JobInput::Verdict { id, allow }) => {
                    let _ = verdicts.send(JobAnswer::Verdict(id, allow));
                }
                None => {}
            }
        }
        JOB_CANCELLED.store(true, Ordering::Release);
        // Tells a waiting approver the answer is no; a later one reads the flag.
        let _ = verdicts.send(JobAnswer::Closed);
    });
}

/// One line for the job's server. A server that went away closes this pipe;
/// the cancel flag then ends the task.
fn job_event(event: Value) {
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{event}");
    let _ = out.flush();
}

/// Before each model turn of a job: stop if cancelled, else print one
/// `{"event":"turn"}` line so the server can show progress. `None` outside a job.
fn job_turn() -> Option<String> {
    if !JOB_MODE.load(Ordering::Acquire) {
        return None;
    }
    if JOB_CANCELLED.load(Ordering::Acquire) {
        return Some(JOB_CANCELLED_REASON.to_string());
    }
    let turn = JOB_TURNS.fetch_add(1, Ordering::AcqRel) + 1;
    job_event(json!({"event": "turn", "turn": turn}));
    None
}

/// The system prompt's sentence on held requests. A read-only task's are
/// never sent and never asked about, so the model is told that an action
/// whose page shows a change changed nothing on the site.
fn holds_rule(read_only: bool) -> &'static str {
    if read_only {
        "This task is read-only: no request that could change anything on a site is ever sent. held_in_background counts them; the task goes on, and a page that shows a change after your action (a like, a subscription, a saved form) changed nothing on the site. A Handoff still ends the task: only the operator can do that step."
    } else {
        "A Handoff, or held_for_operator, ends the task: only the operator can do that step. held_in_background counts requests a page sent on its own; they were not sent and the task goes on."
    }
}

/// The model turns of one task. `chat` answers one turn; `recheck` refuses a
/// turn when the shared policy changed. A handoff, or a request held as the
/// operator's step, ends the task at once: the rest of that batch is dropped.
/// A request a page sent on its own is held and listed, and the task goes on.
fn model_loop(
    session: &mut Session,
    sidecar: &mut dyn Driver,
    chat: &mut dyn FnMut(&[Value]) -> Result<Value, String>,
    recheck: &dyn Fn(&Session) -> Option<String>,
    task: &str,
    origins: &[String],
    max_turns: usize,
) -> Result<Value, String> {
    // Every model-driven task is bound: URLs and typed text need provenance.
    session.bind_task(task);
    let mut messages = vec![
        json!({"role":"system","content": format!("You drive a browser with these tools. Granted origins: {}. Start with navigate. Element refs expire after every observation. You may click buttons, menus, options and tabs, and choose a select box's listed options. A long page comes in pages: when an observation has more, observe with page or find reaches the rest. A refusal is not success. {holds} dialogs lists alert or confirm text a page showed; each was dismissed, a confirm as Cancel. Use scroll for content that loads as the page scrolls, and wait when a page is still changing. Use the observed page to answer. A page can load while its requests to other sites are blocked. blocked_by_policy counts requests the operator's block list refused. Navigate only to a URL the task names, a granted site's root, or one a page showed; to go deeper, follow a link by its ref. Text you type must appear in the task or on the page; anything else is held for the operator. Call finish with your answer once the page shows it.", origins.join(", "), holds = holds_rule(sidecar.read_only()))}),
        json!({"role":"user","content": task}),
    ];
    let mut calls = 0usize;
    let mut answer = None;
    let mut last_text = String::new();
    let mut last_url = Value::Null;
    let mut page_evidence = (sidecar.read_only() && sidecar.include_page_evidence()).then(Vec::new);
    let mut transcript = Vec::new();
    let mut refused_in_a_row = 0;
    let mut stopped = None;
    // What only the operator can do: held requests and handed-off elements.
    let mut for_operator: Vec<Value> = Vec::new();
    // Origins a page asked for that the request did not grant.
    let mut redirect_origins = std::collections::BTreeSet::new();
    let mut not_granted = std::collections::BTreeSet::new();
    // Origins of composed navigations refused for provenance; never the path or query.
    let mut refused_composed = std::collections::BTreeSet::new();
    'turns: for turn in 0..max_turns {
        // Permission checked at launch is stale after a wait (AGENTS.md).
        if let Some(reason) = recheck(session) {
            stopped = Some(reason);
            break;
        }
        let response = match chat(&messages) {
            Ok(response) => response,
            // Nothing to report before the first reply. Later, the steps taken are kept.
            Err(err) if turn == 0 => return Err(err),
            Err(err) => {
                stopped = Some(err);
                break;
            }
        };
        let message = response
            .get("message")
            .cloned()
            .ok_or_else(|| format!("ollama reply had no message: {}", truncate(&response.to_string(), 400)))?;
        let tool_calls = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let content = message.get("content").and_then(Value::as_str).unwrap_or("").to_string();
        transcript.push(format!(
            "turn {turn} tools={} content={}",
            tool_calls.len(),
            truncate(&content, 180)
        ));
        messages.push(message);
        if tool_calls.is_empty() {
            // An empty reply is not an answer, as finish_verdict already says.
            if content.trim().is_empty() {
                stopped = Some("the model replied with neither an action nor an answer".to_string());
            } else {
                answer = Some(content);
            }
            break;
        }
        // A finish later in this turn must not rest on results the model never read.
        // A handoff does not count: saying the operator must act is a correct finish.
        let mut failed_this_turn = false;
        for call in tool_calls {
            calls += 1;
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let args = coerce_args(call.pointer("/function/arguments").cloned().unwrap_or(json!({})));
            // Strict: an argument out of bounds is refused by name, not adjusted.
            let mut refusal = bad_tool_args(&name, &args);
            if name == "finish" {
                transcript.push(format!("finish {}", truncate(&args.to_string(), 160)));
                match finish_verdict(&args, failed_this_turn) {
                    Ok(text) => {
                        answer = Some(text);
                        break 'turns;
                    }
                    Err(reason) => refusal = Some(reason),
                }
            }
            let wire = model_wire(&name, &args);
            // Decided before the step, which re-mints refs: a handoff names its element.
            let handoff = wire.as_ref().and_then(|wire| match session.decide(wire) {
                Decision::Handoff { reason } => Some(json!({
                    "handoff": name,
                    "element": wire["ref_id"].as_str().and_then(|id| session.fact(id)).map(|fact| fact.name.clone()),
                    "reason": reason,
                })),
                _ => None,
            });
            let mut outcome = match (&wire, refusal) {
                (_, Some(reason)) => json!({ "refused": reason }),
                (Some(wire), None) => step(session, sidecar, wire),
                (None, None) => json!({"refused":"malformed browser action"}),
            };
            if outcome["decision"]
                .as_str()
                .is_some_and(|decision| decision.contains(crate::common::browser::COMPOSED_URL_REFUSAL))
            {
                if let Some(origin) = wire
                    .as_ref()
                    .and_then(|wire| wire["url"].as_str())
                    .and_then(|url| url::Url::parse(url).ok())
                    .map(|url| url.origin().ascii_serialization())
                {
                    if refused_composed.len() < MAX_FOR_OPERATOR {
                        refused_composed.insert(origin);
                    }
                }
            }
            let needs_operator = handoff.is_some() || outcome.get("held_for_operator").is_some();
            note_for_operator(&mut for_operator, handoff, &outcome);
            // The operator's rows keep each request. The model gets the count:
            // a page writes those URLs, and nothing it must act on is in them.
            if let Some(count) = outcome["held_in_background"].as_array().map(Vec::len) {
                outcome["held_in_background"] = json!(count);
            }
            if let Some(count) = outcome["approved_by_operator"].as_array().map(Vec::len) {
                outcome["approved_by_operator"] = json!(count);
            }
            if let Some(origin) = outcome["redirect_origin"].as_str() {
                if redirect_origins.len() < MAX_FOR_OPERATOR {
                    redirect_origins.insert(origin.to_owned());
                }
            }
            // Page-requested origins belong in the report. The model has no action to take on them.
            if let Some(Value::Array(origins)) = outcome.as_object_mut().and_then(|obj| obj.remove("not_granted")) {
                for origin in origins {
                    if let (Some(origin), true) = (origin.as_str(), not_granted.len() < MAX_FOR_OPERATOR) {
                        not_granted.insert(origin.to_owned());
                    }
                }
            }
            if let Some(text) = outcome.get("text").and_then(Value::as_str) {
                if let (Some(pages), Some(op)) = (&mut page_evidence, &wire) {
                    if last_url != outcome["url"] || name == "navigate" {
                        pages.clear();
                    }
                    retain_observed_page(pages, op, text);
                }
                last_text = text.to_string();
                last_url = outcome["url"].clone();
            }
            transcript.push(format!("{name} {}", truncate(&outcome.to_string(), 240)));
            // The prompt asks the model to stop; the host makes sure it does.
            if needs_operator {
                stopped = Some("needs the operator: a step was handed off or a request was held".to_string());
                break 'turns;
            }
            let mut earlier = &[][..];
            if outcome.get("elements").is_some() {
                retire_observations(&mut messages);
                if let (Some(pages), Some(op)) = (&page_evidence, &wire) {
                    let page = op["page"].as_u64().unwrap_or(1);
                    if page > 1 && op["find"].is_null() && !pages.is_empty() {
                        let count = pages.len().min((page - 1) as usize);
                        earlier = &pages[..count];
                    }
                }
            }
            let failed = action_failed(&outcome);
            failed_this_turn |= blocks_finish(&outcome);
            refused_in_a_row = if failed { refused_in_a_row + 1 } else { 0 };
            messages.push(tool_result(&messages, &name, outcome, earlier));
            // A model that keeps retrying refused actions only spends the deadline.
            if refused_in_a_row >= MAX_REFUSALS_IN_A_ROW {
                stopped = Some("three refused or failed actions in a row".to_string());
                break 'turns;
            }
        }
    }
    // A finish can come before what the last action left for the operator
    // reached an observation: a click's question still open, or its late form
    // still to come. Held, that ends the task as it would have mid-turn.
    if answer.is_some() {
        let outcome = drain_for_operator(sidecar);
        transcript.push(format!("drain {}", truncate(&outcome.to_string(), 240)));
        note_for_operator(&mut for_operator, None, &outcome);
        // Approved and background rows are listed and the finish stands.
        if outcome.get("held_for_operator").is_some() {
            answer = None;
            stopped = Some("needs the operator: a step was handed off or a request was held".to_string());
        } else if let Some(err) = outcome.get("error") {
            // Unknown is not nothing: a finish that cannot be checked is not one.
            answer = None;
            stopped = Some(format!(
                "could not check what the last action left for the operator: {err}"
            ));
        }
    } else if stopped.is_none() {
        stopped = Some(format!("browser turn limit reached ({max_turns})"));
    }
    let mut report = json!({
        "finished": answer.is_some(),
        "answer": answer,
        "stopped": stopped,
        "origins": origins,
        "read_only": sidecar.read_only(),
        "model_calls_with_tools": calls,
        "for_operator": for_operator,
        "not_granted": not_granted,
        "redirect_origins": redirect_origins,
        "refused_composed": refused_composed,
        "final_url": last_url,
        "page_text": last_text,
        "transcript": transcript,
    });
    if let Some(pages) = page_evidence {
        report["page_evidence"] = json!(pages);
    }
    Ok(report)
}

fn tool_result(messages: &[Value], name: &str, mut outcome: Value, earlier: &[String]) -> Value {
    let message = |body: &Value| json!({"role":"tool","tool_name":name,"content":body.to_string()});
    if earlier.is_empty() {
        return message(&outcome);
    }
    // Count encoded bytes, including JSON escapes, after retiring old observations.
    // Keep the live page intact and the full evidence in the operator's report.
    let used = browser_tools().to_string().len() + 2 + messages.iter().map(|m| m.to_string().len() + 1).sum::<usize>();
    let room = (TASK_PROMPT_TOKENS as usize * 4).saturating_sub(used);
    let plain = message(&outcome);
    for end in (1..=earlier.len()).rev() {
        outcome["earlier_pages"] = json!(&earlier[..end]);
        let candidate = message(&outcome);
        if candidate.to_string().len() <= room {
            return candidate;
        }
    }
    plain
}

fn retain_observed_page(pages: &mut Vec<String>, op: &Value, text: &str) {
    let page = op["page"].as_u64().unwrap_or(1);
    if !(1..=3).contains(&page) || !op["find"].is_null() || text.trim().is_empty() {
        return;
    }
    let index = page as usize - 1;
    if index <= pages.len() && pages.get(index).is_none_or(|old| old != text) {
        pages.truncate(index);
        pages.push(text.chars().take(4_000).collect());
    }
}

fn run_qwen_fixture(script: &Path, headless: bool, model: &str, server: &ModelServer) -> Result<String, String> {
    let (origin, port) = serve_html(FIXTURE_PAGE)?;
    let task = format!("A board is at http://127.0.0.1:{port}/. Select the Open tab and set the Filter box to the word open. The result paragraph has to show both the open tab and that filter. Finish with the paragraph you verified.");
    let mut report = run_task(
        script,
        headless,
        (model, server, None),
        &task,
        &[origin],
        MAX_TURNS,
        TaskMode {
            allow_private: cfg!(feature = "test-support"),
            read_only: false,
            include_page_evidence: false,
        },
    )?;
    let ps = ollama_get(server, "/api/ps").unwrap_or_else(|err| json!({"error": err}));
    report["context_length"] = ps["models"]
        .as_array()
        .and_then(|rows| {
            rows.iter().find_map(|row| {
                (row["name"].as_str() == Some(model) || row["model"].as_str() == Some(model))
                    .then(|| row["context_length"].clone())
            })
        })
        .unwrap_or(Value::Null);
    report["ollama"] = ollama_get(server, "/api/version").unwrap_or(json!(null));
    let passed = board_complete(report["page_text"].as_str().unwrap_or(""));
    report["passed"] = json!(passed);
    let body = serde_json::to_string_pretty(&report).map_err(|err| err.to_string())?;
    if !passed {
        return Err(body);
    }
    Ok(body)
}

/// Whether a tool outcome was refused or failed: a policy decision, an error
/// or a refusal. A handoff is a decision too.
fn action_failed(outcome: &Value) -> bool {
    ["decision", "error", "refused"]
        .iter()
        .any(|key| outcome.get(*key).is_some())
}

/// Whether a tool outcome is a handoff: only the operator can do that step.
/// It still counts as failed toward `MAX_REFUSALS_IN_A_ROW`.
fn handed_off(outcome: &Value) -> bool {
    outcome["decision"]
        .as_str()
        .is_some_and(|decision| decision.starts_with("Handoff"))
}

/// Whether an outcome makes a later `finish` in the same turn premature: a
/// refusal or failure the model has not read yet. A handoff does not, because
/// the system prompt tells the model to say so and stop.
fn blocks_finish(outcome: &Value) -> bool {
    action_failed(outcome) && !handed_off(outcome)
}

/// The answer a `finish` call ends the task with, or why it is refused. A
/// finish sent after a refused or failed call in the same turn is refused: the
/// model sent it before it could read that result, so its answer cannot rest
/// on the page. `blocks_finish` sets that flag and exempts handoffs. A finish
/// first in its turn, or after only successful calls or handoffs, ends the task
/// when it carries a non-blank answer.
fn finish_verdict(args: &Value, failed_earlier_this_turn: bool) -> Result<String, &'static str> {
    if failed_earlier_this_turn {
        return Err("an action in this turn was refused: read the results, then finish");
    }
    args["answer"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_string)
        .ok_or("finish takes answer: your final answer as text")
}

/// Requests held and elements handed off during a task, at most
/// `MAX_FOR_OPERATOR` rows. The console lists them; nothing here sends them.
/// `held_background` rows are requests a page sent on its own; `approved` rows
/// are requests the operator let through, which were sent. At the cap, a hold,
/// handoff or approval replaces the newest background row.
fn note_for_operator(rows: &mut Vec<Value>, handoff: Option<Value>, outcome: &Value) {
    let held = outcome["held_for_operator"].as_array().into_iter().flatten();
    // Each approval sent a request, so each is listed, repeats included.
    let approved = outcome["approved_by_operator"].as_array().into_iter().flatten();
    for row in held
        .map(|request| json!({"held": request}))
        .chain(handoff)
        .chain(approved.map(|request| json!({"approved": request})))
    {
        if row.get("approved").is_none() && rows.contains(&row) {
            continue;
        }
        if rows.len() >= MAX_FOR_OPERATOR {
            let Some(newest) = rows.iter().rposition(|shown| shown.get("held_background").is_some()) else {
                continue;
            };
            rows.remove(newest);
        }
        rows.push(row);
    }
    let background = outcome["held_in_background"].as_array().into_iter().flatten();
    for row in background.map(|request| json!({"held_background": request})) {
        if rows.len() < MAX_FOR_OPERATOR && !rows.contains(&row) {
            rows.push(row);
        }
    }
}

fn model_wire(name: &str, args: &Value) -> Option<Value> {
    Some(match name {
        "navigate" => json!({"action":"navigate","url": args["url"]}),
        "observe" => {
            // Models send "" or null for an option they leave out, and numbers as text.
            let mut wire = json!({"action":"observe"});
            if let Some(find) = args["find"].as_str().filter(|text| !text.trim().is_empty()) {
                wire["find"] = json!(find);
            }
            match &args["page"] {
                Value::Null => {}
                Value::String(text) => {
                    wire["page"] = text.trim().parse::<u32>().map_or(json!(text), |page| json!(page))
                }
                other => wire["page"] = other.clone(),
            }
            wire
        }
        "select_tab" => json!({"action":"select_tab","tab": args["tab"]}),
        "scroll" => {
            json!({"action":"scroll","dy": if args["direction"] == "up" { -SCROLL_STEP_PX } else { SCROLL_STEP_PX }})
        }
        // Built before `bad_tool_args` is acted on, so a huge `seconds` must not overflow.
        "wait" => json!({"action":"wait","timeout_ms": wait_seconds(args).unwrap_or(0).saturating_mul(1_000)}),
        "type" => json!({"action":"type","ref_id": args["ref_id"],"text": args["text"]}),
        "select" => json!({"action":"select","ref_id": args["ref_id"],"value": args["option"]}),
        "press_enter" | "click" | "follow_link" => json!({"action": name,"ref_id": args["ref_id"]}),
        _ => return None,
    })
}

/// The whole seconds a `wait` call asks for. Models send numbers as text.
fn wait_seconds(args: &Value) -> Option<u64> {
    match &args["seconds"] {
        Value::String(text) => text.trim().parse().ok(),
        other => other.as_u64(),
    }
}

/// Why a `scroll` or `wait` call is refused before it reaches the page, naming
/// the argument. Other tools are judged by the policy kernel.
fn bad_tool_args(name: &str, args: &Value) -> Option<&'static str> {
    match name {
        "scroll" if !matches!(args["direction"].as_str(), Some("down" | "up")) => {
            Some("scroll takes direction: down or up")
        }
        "wait" if !wait_seconds(args).is_some_and(|secs| (1..=MAX_WAIT_SECONDS).contains(&secs)) => {
            Some("wait takes seconds: a whole number from 1 to 5")
        }
        _ => None,
    }
}

/// Refs expire with every observation, so older page dumps only spend the 32k window.
fn retire_observations(messages: &mut [Value]) {
    for message in messages.iter_mut().filter(|message| message["role"] == "tool") {
        if message["content"]
            .as_str()
            .is_some_and(|text| text.contains("\"elements\""))
        {
            message["content"] = json!("{\"retired\":\"older observation; its refs expired\"}");
        }
    }
}

fn browser_tools() -> Value {
    json!([
        {"type":"function","function":{"name":"navigate","description":"Open an http(s) URL in this session.","parameters":{"type":"object","properties":{"url":{"type":"string"}},"required":["url"]}}},
        {"type":"function","function":{"name":"observe","description":"Read the current page and mint fresh element refs. One observation holds 40 elements and 4000 characters. On a longer page, pass page (2, 3, ...) for the next part, or find to list only the elements and text that contain a word.","parameters":{"type":"object","properties":{"page":{"type":"integer"},"find":{"type":"string"}}}}},
        {"type":"function","function":{"name":"select_tab","description":"Select a tab by its visible name.","parameters":{"type":"object","properties":{"tab":{"type":"string"}},"required":["tab"]}}},
        {"type":"function","function":{"name":"click","description":"Click a button, menu item, option, tab or link by its ref from the latest observation. A link that opens a new tab replaces this page. Requests that would send data are held for the operator.","parameters":{"type":"object","properties":{"ref_id":{"type":"string"}},"required":["ref_id"]}}},
        {"type":"function","function":{"name":"select","description":"Choose one of the options a select box ref lists in the latest observation, by its label.","parameters":{"type":"object","properties":{"ref_id":{"type":"string"},"option":{"type":"string"}},"required":["ref_id","option"]}}},
        {"type":"function","function":{"name":"type","description":"Type into a text box ref from the latest observation.","parameters":{"type":"object","properties":{"ref_id":{"type":"string"},"text":{"type":"string"}},"required":["ref_id","text"]}}},
        {"type":"function","function":{"name":"press_enter","description":"Press Enter on a text box ref from the latest observation. The key is always Enter.","parameters":{"type":"object","properties":{"ref_id":{"type":"string"}},"required":["ref_id"]}}},
        {"type":"function","function":{"name":"scroll","description":"Scroll the page down or up, for content that loads as the page scrolls. Returns a fresh observation.","parameters":{"type":"object","properties":{"direction":{"type":"string","enum":["down","up"]}},"required":["direction"]}}},
        {"type":"function","function":{"name":"wait","description":"Wait 1 to 5 seconds while the page is still changing, then read it again.","parameters":{"type":"object","properties":{"seconds":{"type":"integer"}},"required":["seconds"]}}},
        {"type":"function","function":{"name":"follow_link","description":"Follow a link ref from the latest observation.","parameters":{"type":"object","properties":{"ref_id":{"type":"string"}},"required":["ref_id"]}}},
        {"type":"function","function":{"name":"finish","description":"Stop after the visible paragraph is correct.","parameters":{"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"]}}}
    ])
}

/// The time one model call gets: what is left of the task, or the fixed limit.
fn call_timeout(deadline: Option<Instant>) -> Duration {
    deadline.map_or(MODEL_CALL_TIMEOUT, |deadline| {
        deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_secs(1))
    })
}

fn out_of_time(deadline: Option<Instant>) -> Option<String> {
    deadline
        .is_some_and(|deadline| Instant::now() >= deadline)
        .then(|| OUT_OF_TIME.to_string())
}

/// The operator's loopback model server, as chat reaches it. Every model call
/// of a browser task starts at `request`, so none goes out without the key.
/// The key stays in this process: nothing hands it to the sidecar or Chrome.
struct ModelServer {
    api: String,
    /// `models.local_llm.api_key`, or why no key is sent.
    key: Result<String, &'static str>,
}

impl ModelServer {
    fn from_config(cfg: &AppConfig) -> Result<Self, String> {
        let api = crate::llm::ollama::native_base_url(&cfg.str_or("models.local_llm.base_url", ""))
            .ok_or("models.local_llm.base_url is not a loopback Ollama endpoint")?;
        let key = match cfg.secret("models.local_llm.api_key").map(|key| key.trim().to_string()) {
            Ok(key) if key.is_empty() => Err("models.local_llm.api_key is empty, so no key was sent"),
            Ok(key) => Ok(key),
            // `child_environment` leaves out the variable an `env:` reference
            // names. The task still starts: most local servers want no key.
            Err(_) if cfg.str_or("models.local_llm.api_key", "").starts_with("env:") => Err(
                "no key was sent, because browser tasks start without the variable that \
                 models.local_llm.api_key names. Put the key itself there",
            ),
            Err(err) => return Err(format!("models.local_llm.api_key: {err}")),
        };
        Ok(Self { api, key })
    }

    fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        timeout: Duration,
    ) -> Result<reqwest::blocking::RequestBuilder, String> {
        let request = ollama_client(timeout)?.request(method, format!("{}{path}", self.api));
        Ok(match &self.key {
            Ok(key) => request.bearer_auth(key),
            Err(_) => request,
        })
    }
}

fn ollama_chat(
    server: &ModelServer,
    model: &str,
    messages: &[Value],
    tools: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    // No options block: context length is server-side, so num_ctx is never sent.
    // think stays off whatever reasoning_effort says: a reasoning pass on each
    // of up to 40 turns does not fit a task deadline on a local model.
    let payload = json!({
        "model": model,
        "messages": messages,
        "tools": tools,
        "stream": false,
        "think": false,
    });
    let response = server
        .request(reqwest::Method::POST, "/api/chat", timeout)?
        .json(&payload)
        .send()
        .map_err(|err| format!("ollama chat failed: {err}"))?;
    if !response.status().is_success() {
        return Err(format!("ollama chat status {}", response.status()));
    }
    bounded_json(response)
}

fn ollama_get(server: &ModelServer, path: &str) -> Result<Value, String> {
    let response = server
        .request(reqwest::Method::GET, path, Duration::from_secs(5))?
        .send()
        .map_err(|err| err.to_string())?;
    bounded_json(response)
}

/// The same posture as the async local-model clients (`llm::ollama`): no proxy,
/// no redirect, and a resolver that refuses any non-loopback answer. A page's
/// text rides in `messages`, so a redirect must not re-post it elsewhere.
fn ollama_client(timeout: Duration) -> Result<reqwest::blocking::Client, String> {
    // tls-verifier: loopback
    reqwest::blocking::Client::builder()
        .no_proxy()
        .dns_resolver(std::sync::Arc::new(crate::llm::backend::LoopbackOnlyDns))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|err| err.to_string())
}

/// JSON from at most `MAX_RESPONSE_BYTES` of body.
fn bounded_json(response: reqwest::blocking::Response) -> Result<Value, String> {
    use std::io::Read;
    let max = crate::llm::MAX_RESPONSE_BYTES;
    let mut body = Vec::new();
    response
        .take(max as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|err| format!("ollama response failed: {err}"))?;
    if body.len() > max {
        return Err("ollama response is too large".into());
    }
    serde_json::from_slice(&body).map_err(|err| format!("ollama response was not json: {err}"))
}

/// The operator's chat model and loopback model server, from the home config.
fn local_model(model: Option<String>) -> Result<(String, ModelServer), String> {
    let cfg = Home::resolve(None)
        .load_config()
        .map_err(|err| format!("home config did not load: {err}"))?;
    let server = ModelServer::from_config(&cfg)?;
    let model = model.unwrap_or_else(|| cfg.str_or("models.local_llm.model", "").trim().to_string());
    if model.is_empty() {
        return Err("models.local_llm.model is empty".into());
    }
    // A signed-in Ollama forwards a cloud tag's chat, the task and every page
    // observation, to ollama.com. Every model call here uses this model.
    if crate::llm::ollama::cloud_tag(&model) {
        return Err(format!(
            "{model} is an Ollama cloud model (a :cloud or -cloud tag); browser tasks keep prompts on this machine"
        ));
    }
    // So does an alias of one (`FROM glm-4.6:cloud`), whose name looks local.
    shown_local(&server, &model)?;
    Ok((model, server))
}

/// Refuses `model` unless its `/api/show` was read and names no remote host
/// (`ollama::refuse_unless_shown_local`).
fn shown_local(server: &ModelServer, model: &str) -> Result<(), String> {
    use crate::llm::ollama::{refuse_unless_shown_local, show_payload, ShowRead};
    let response = server
        .request(reqwest::Method::POST, "/api/show", Duration::from_secs(5))
        .and_then(|request| request.json(&show_payload(model)).send().map_err(|err| err.to_string()));
    let body;
    let read = match response {
        Ok(response) if response.status().is_success() => match bounded_json(response) {
            Ok(value) => {
                body = value;
                ShowRead::Body(&body)
            }
            Err(_) => ShowRead::Failed,
        },
        // Not a stopped Ollama. The reason names the setting, never its value.
        Ok(response) if matches!(response.status().as_u16(), 401 | 403) => {
            let reason = match &server.key {
                Ok(_) => "it refused the key in models.local_llm.api_key",
                Err(reason) => reason,
            };
            let status = response.status().as_u16();
            return Err(format!(
                "{model}: the local model server answered HTTP {status}: {reason}"
            ));
        }
        Ok(response) => ShowRead::Status(response.status().as_u16()),
        Err(_) => ShowRead::Failed,
    };
    refuse_unless_shown_local(read)
        .map_err(|err| format!("{model}: {}; browser tasks keep prompts on this machine", err.message))
}

fn coerce_args(value: Value) -> Value {
    match value {
        Value::String(text) => serde_json::from_str(&text).unwrap_or(json!({})),
        other => other,
    }
}

fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// A link target as the model sees it. Tracking links run to kilobytes, and
/// forty of them would fill the 32K window; a cut one ends in `…`.
fn shown_href(href: &str) -> String {
    if href.chars().count() <= MAX_SHOWN_HREF_CHARS {
        href.to_string()
    } else {
        format!("{}…", truncate(href, MAX_SHOWN_HREF_CHARS))
    }
}

/// A POST the page sends as it loads is held as the page's own; a
/// target=_blank link replaces the page; Enter submits a GET search; a select
/// box takes a listed option; a password field hands off; Enter in a POST
/// form and a button whose script POSTs are both held as the operator's
/// step; and the page's WebRTC sends nothing to a UDP port the session never
/// granted.
pub fn run_enter_demo(sidecar: &Path, headless: bool) -> Result<String, String> {
    let stun = std::net::UdpSocket::bind("127.0.0.1:0").map_err(|err| err.to_string())?;
    stun.set_nonblocking(true).map_err(|err| err.to_string())?;
    let stun_port = stun.local_addr().map_err(|err| err.to_string())?.port();
    let page = SEARCH_PAGE
        .replace("STUN_PORT", &stun_port.to_string())
        .replace("LONG_OPTION", LONG_OPTION);
    let (origin, port) = serve_html(&page)?;
    let session = Session::general([&origin]).map_err(|err| format!("{err:?}"))?;
    let steps = [
        // The page POSTs as it loads. That is the page's own request, whether
        // the model navigated, followed a link or opened a tab: held, listed
        // and not the operator's step.
        json!({"action":"navigate","url": format!("http://127.0.0.1:{port}/"),"expect":"background"}),
        json!({"action":"follow_link","ref_id":"@Load again","expect":"background"}),
        json!({"action":"follow_link","ref_id":"@Open in a new tab","expect":"background"}),
        json!({"action":"type","ref_id":"@Query","text":"github cgfixit"}),
        json!({"action":"press_enter","ref_id":"@Query"}),
        json!({"action":"select","ref_id":"@Size","value":"Large"}),
        // Observations cut labels to 80 characters; the listed text must still select.
        json!({"action":"select","ref_id":"@Shipping","value": LONG_OPTION.chars().take(80).collect::<String>()}),
        json!({"action":"type","ref_id":"@Password","text":"hunter2","expect":"handoff"}),
        json!({"action":"type","ref_id":"@Amount","text":"500"}),
        json!({"action":"press_enter","ref_id":"@Amount","expect":"held"}),
        json!({"action":"click","ref_id":"@Save","expect":"held"}),
    ];
    let log = drive(session, sidecar, &steps, headless)?;
    let last = log.lines().next_back().unwrap_or("");
    if !["second tab", "submitted github cgfixit", "picked l", "shipped f"]
        .iter()
        .all(|want| last.contains(want))
    {
        return Err(format!("fixture text was not visible:\n{log}"));
    }
    // Both tabs ran the probe during the steps; one datagram means UDP got past the proxy.
    if stun.recv_from(&mut [0u8; 512]).is_ok() {
        return Err(format!("the page's WebRTC sent UDP around the proxy:\n{log}"));
    }
    Ok(log)
}

/// A page that renders after a fetch is read once it has; a tab the page opens
/// on a site the task was not granted is closed, the page stays and the site
/// is named; `scroll` brings content that loads on scroll, `wait` content that
/// arrives late, and an alert's text is reported; `observe` with `page` or
/// `find` reaches past the first 40 elements and 4,000 characters; and a link
/// whose label has inline markup is listed.
pub fn run_reach_demo(sidecar: &Path, headless: bool) -> Result<String, String> {
    let entries: String = (1..=60)
        .map(|n| {
            format!(
                "<a href=\"/?entry={n}\">Entry {n}</a><p>{}</p>",
                "filler words here ".repeat(8)
            )
        })
        .collect();
    // "İ" (U+0130) lowercases to two UTF-16 units, so 200 of them put a
    // lowercased index 200 units past the same place in the page text.
    let page = REACH_PAGE
        .replace("ENTRIES", &entries)
        .replace("DOTTED_CAPITALS", &"&#304;".repeat(200));
    let (origin, port) = serve_html(&page)?;
    let session = Session::general([&origin]).map_err(|err| format!("{err:?}"))?;
    let steps = [
        json!({"action":"navigate","url": format!("http://127.0.0.1:{port}/"),"expect":"shows late content"}),
        json!({"action":"click","ref_id":"@Share","expect":"shows http://127.0.0.1:1"}),
        // Content that appears on scroll, content that appears after a delay,
        // and an alert's text: each shows in the step's own observation.
        json!({"action":"scroll","dy": SCROLL_STEP_PX,"expect":"shows LAZY-LOADED"}),
        json!({"action":"click","ref_id":"@Start timer","expect":"shows timer idle"}),
        json!({"action":"wait","timeout_ms": 2_500,"expect":"shows TIMER-DONE"}),
        json!({"action":"click","ref_id":"@Notify","expect":"shows alert: Saved draft 7"}),
        json!({"action":"observe","page":3,"expect":"shows RELEASE-MARKER"}),
        // The excerpt around a match is cut from the page text as written.
        json!({"action":"observe","find":"dotted-capital","expect":"shows DOTTED-CAPITAL marker"}),
        // Inline markup in a label: the link is named by its text.
        json!({"action":"observe","find":"changelog","expect":"shows Changelog of releases"}),
        json!({"action":"follow_link","ref_id":"@Changelog of releases"}),
    ];
    let log = drive(session, sidecar, &steps, headless)?;
    let last = log.lines().next_back().unwrap_or("");
    if !(last.contains("changelog open") && last.contains("late content")) {
        return Err(format!("fixture text was not visible:\n{log}"));
    }
    Ok(log)
}

/// One raw sidecar op for the guard fixture: its result and the reply's size.
fn guard_call(sidecar: &mut Sidecar, lines: &mut Vec<String>, op: Value) -> Result<(Value, usize), String> {
    let reply = sidecar.call(op.clone())?;
    let size = reply.to_string().len();
    if reply["ok"] != true {
        return Err(format!("sidecar refused {op}: {}", truncate(&reply.to_string(), 300)));
    }
    lines.push(format!("{} -> {} bytes", op["op"], size));
    Ok((reply["result"].clone(), size))
}

/// Request lines the guard fixture's server has received, as `METHOD /path`.
type Received = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// What the guard fixture's loopback server answers for one path.
enum Reply {
    Html(String),
    /// HTML sent without `content-length` (the connection's close ends it),
    /// so the sidecar learns the size only by reading.
    Unsized(String),
    Script(&'static str),
    Redirect(String),
    RedirectPreservingMethod(&'static str),
    /// These bytes exactly, then the connection's close.
    Raw(&'static str),
}

/// A loopback server that answers fixed routes and records `METHOD /path` for
/// every request it receives, so a guard is checked by what reached the
/// server, not by an error the browser shows.
fn serve_recording(routes: Vec<(&'static str, Reply)>) -> Result<(String, u16, Received), String> {
    serve_recording_on("127.0.0.1", routes)
}

/// `serve_recording` on another loopback address, which Chrome counts as
/// another site.
fn serve_recording_on(host: &str, routes: Vec<(&'static str, Reply)>) -> Result<(String, u16, Received), String> {
    let listener = TcpListener::bind((host, 0)).map_err(|err| err.to_string())?;
    let addr = listener.local_addr().map_err(|err| err.to_string())?;
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    thread::spawn(move || {
        for _ in 0..256 {
            let Ok((mut socket, _)) = listener.accept() else { break };
            let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
            // One connection at a time: a body the browser stops reading (the
            // refused `/huge`) must not stall the routes after it.
            let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));
            let mut head = Vec::new();
            let mut buf = [0u8; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 16 * 1024 {
                match socket.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&buf[..n]),
                }
            }
            let line = String::from_utf8_lossy(&head).lines().next().unwrap_or("").to_string();
            let mut parts = line.split(' ');
            let method = parts.next().unwrap_or("").to_string();
            let target = parts.next().unwrap_or("");
            let path = target.split('?').next().unwrap_or("").to_string();
            log.lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(format!("{method} {path}"));
            let (status, kind, body, extra) = match routes.iter().find(|(route, _)| *route == path).map(|(_, r)| r) {
                Some(Reply::Html(body)) => (
                    "200 OK",
                    "text/html",
                    format!("<!doctype html><html><body>{body}</body></html>"),
                    String::new(),
                ),
                Some(Reply::Unsized(body)) => {
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\nconnection: close\r\n\r\n";
                    let _ =
                        socket.write_all(format!("{head}<!doctype html><html><body>{body}</body></html>").as_bytes());
                    continue;
                }
                Some(Reply::Raw(reply)) => {
                    let _ = socket.write_all(reply.as_bytes());
                    continue;
                }
                Some(Reply::Script(body)) => ("200 OK", "text/javascript", (*body).to_string(), String::new()),
                Some(Reply::Redirect(to)) => (
                    "301 Moved Permanently",
                    "text/plain",
                    String::new(),
                    format!("location: {to}\r\n"),
                ),
                Some(Reply::RedirectPreservingMethod(to)) => (
                    "307 Temporary Redirect",
                    "text/plain",
                    String::new(),
                    format!("location: {to}\r\n"),
                ),
                None => ("404 Not Found", "text/plain", String::new(), String::new()),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes());
        }
    });
    Ok((format!("http://{addr}"), addr.port(), seen)) // DevSkim: ignore DS137138 because a loopback test fixture
}

/// The status line the sidecar proxy gives a request sent without this
/// session's credential.
fn unauthenticated_proxy_status(proxy_port: u16, request: &str) -> Result<String, String> {
    let mut socket = std::net::TcpStream::connect(("127.0.0.1", proxy_port)).map_err(|err| err.to_string())?;
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|err| err.to_string())?;
    socket.write_all(request.as_bytes()).map_err(|err| err.to_string())?;
    let mut reply = Vec::new();
    let mut buf = [0u8; 512];
    while !reply.contains(&b'\n') && reply.len() < 4096 {
        match socket.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => reply.extend_from_slice(&buf[..n]),
        }
    }
    Ok(String::from_utf8_lossy(&reply).lines().next().unwrap_or("").to_string())
}

/// Characters of filler text on the caps page; a reply that carried it all
/// would be over a megabyte.
const BIG_TEXT_CHARS: usize = 1_140_000;
/// Length of the caps page's long link target, over the sidecar's 8,192.
const LONG_HREF_CHARS: usize = 20_000;
/// A capped observation (40 elements, 8,192-character hrefs, 4,000 characters
/// of text) stays well under this; the uncapped caps page is over a megabyte.
const MAX_GUARDED_REPLY_BYTES: usize = 400_000;

/// The sidecar guards from #921, #922 and #933 (#945). Each is checked by what
/// the loopback fixture server received or by the sidecar's raw reply, so a
/// guard that stops working fails here even when nothing looks wrong:
/// - no dedicated, shared or blob worker starts, so none of their requests or
///   WebSockets reach the server (`worker-src 'none'`);
/// - a same-origin redirect lands on its target (the network gate lets
///   redirects through to be checked again);
/// - an observation of a 1.14 MB page with a 20 KB link stays small, its text
///   is cut at 4,000 characters and the long href is dropped;
/// - the sidecar proxy answers 407 to an unauthenticated CONNECT and to
///   absolute-form GETs, and the sidecar keeps answering afterwards;
/// - a link is listed with the target its own document's base gives it: see
///   `guard_link_targets`;
/// - a malformed or cut-off reply from the origin costs that request, not the
///   task: see `guard_broken_replies`;
/// - a block rule on a path holds inside the granted origin (#899): see
///   `guard_path_denials`;
/// - a held POST never reaches the server, whether the page sent it on its
///   own, the model's click caused it (#894) or a form submitted while the
///   page parsed: see `guard_holds`;
/// - a renderer busy in a script costs each op a bounded wait, not the call
///   timeout that stops the session: see `guard_busy_renderer`.
///
/// The session's verdicts come from a policy file through `RequestPolicy`, as
/// a task's do; only the loopback origin's name is swapped for the rules.
pub fn run_guards_demo(script: &Path, headless: bool) -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!("cgah-guards-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    let result = guards_with_policy(script, headless, &dir.join("web_allowlist.json"));
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// The name block rules use for the guard fixture's loopback origin.
const GUARD_RULE_HOST: &str = "guards.fixture.example";

/// Replaces the fixture's policy file in one rename with a denylist that
/// blocks `patterns`.
fn write_guard_policy(file: &Path, patterns: &[String]) -> Result<(), String> {
    use crate::server::web_policy::{Mode, Policy};
    let mut policy = Policy::empty();
    policy.mode = Mode::Denylist;
    for pattern in patterns {
        policy
            .blocked
            .push(Policy::block_rule(pattern).map_err(|err| err.message)?);
    }
    let bytes = serde_json::to_vec(&policy).map_err(|err| err.to_string())?;
    let staged = file.with_extension("staged");
    std::fs::write(&staged, bytes).map_err(|err| err.to_string())?;
    std::fs::rename(&staged, file).map_err(|err| err.to_string())
}

/// A page inside the granted origin that asks for blocked paths every way a
/// page can without the model: an image, a redirected image, a fetch, a
/// redirected fetch, and a fetch every 300 ms for the policy-edit check.
/// The links and the button are how the model reaches a blocked page, a
/// granted page with a blocked subresource or iframe, or `about:blank`.
const GUARD_DENIALS_PAGE: &str = r#"
<p>DOCS-OK</p>
<a href="/private/page">Private link</a>
<a href="/hop">Hop link</a>
<a href="/private/page" target="_blank">Private tab</a>
<a href="/granted-image">Granted image</a>
<a href="/granted-frame">Granted frame</a>
<a href="about:blank">Blank page</a>
<button onclick="location='/private/page'">Open private</button>
<button onclick="fetch('/save', {method: 'POST', body: 'order'}).catch(() => {}); location='/private/page'">Save then private</button>
<a href="/closes-itself" target="_blank">Closing tab</a>
<img src="/private/pixel"><img src="/to-private">
<script>
fetch("/private/api").catch(() => {});
fetch("/to-private").catch(() => {});
setInterval(() => fetch("/later/ping").catch(() => {}), 300);
</script>
"#;

/// Links to two refused redirects (one in a new tab), a granted page that only
/// loads an ungranted image, and an image from an ungranted origin.
const GUARD_REDIRECT_LINKS_PAGE: &str = r#"
<p>LINKS-PAGE</p>
<a href="/outside">Outside link</a>
<a href="/with-image">Image page link</a>
<a href="/elsewhere">Elsewhere link</a>
<a href="/elsewhere" target="_blank">Elsewhere in a new tab</a>
<img src="https://outside.invalid/pixel.png" alt="">
"#;

/// A refused redirect reached by activating a link (`follow_link`, `click` or
/// `press_enter`, in this tab or a new one) fails like a direct navigate, naming the origin alone, and
/// the destination receives nothing. A refused subresource on the same page
/// still leaves the action `ok`, listed only in `not_granted`, whether it comes
/// with the page the task opened or with one a link opened.
fn guard_redirect_actions(
    sidecar: &mut Sidecar,
    lines: &mut Vec<String>,
    base: &str,
    (elsewhere, elsewhere_seen): (&str, &Received),
) -> Result<(), String> {
    let open = |sidecar: &mut Sidecar, lines: &mut Vec<String>| -> Result<Value, String> {
        let (page, _) = guard_call(sidecar, lines, json!({"op":"navigate","url": format!("{base}/links")}))?;
        if !page["text"].as_str().unwrap_or("").contains("LINKS-PAGE") {
            return Err(format!("the links page did not render: {page}"));
        }
        Ok(page)
    };
    let link = |page: &Value, name: &str| -> Result<String, String> {
        page["elements"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|el| el["name"] == name)
            .and_then(|el| el["ref"].as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("{name} was not listed: {page}"))
    };
    let page = open(sidecar, lines)?;
    let not_granted = page["not_granted"].as_array().cloned().unwrap_or_default();
    if !not_granted.contains(&json!("https://outside.invalid:443")) {
        return Err(format!("a refused image was not listed in not_granted: {page}"));
    }
    // `elsewhere` is `http://127.0.0.1:<port>`, already in origin form.
    for (op, name, origin) in [
        ("follow_link", "Elsewhere link", elsewhere),
        ("click", "Outside link", "https://outside.invalid:443"),
        ("press_enter", "Elsewhere link", elsewhere),
        ("follow_link", "Elsewhere in a new tab", elsewhere),
    ] {
        let page = open(sidecar, lines)?;
        let reply = sidecar.call(json!({"op": op, "target": {"ref": link(&page, name)?}}))?;
        if reply["ok"] != false || reply["redirect_origin"] != origin {
            return Err(format!(
                "{op} on {name} did not report its refused redirect by origin: {reply}"
            ));
        }
        // The origin alone, anywhere in the reply: never the refused target's
        // path or query.
        let whole = reply.to_string();
        if ["/landing", "/private", "from="]
            .iter()
            .any(|part| whole.contains(part))
        {
            return Err(format!(
                "{op} on {name} leaked the refused target's path or query: {whole}"
            ));
        }
        lines.push(format!("{op} {name} -> redirect refused, {origin}"));
    }
    // A link to a granted page whose only refusal is a subresource: the action
    // is ok and the origin stays in Page request details.
    let page = open(sidecar, lines)?;
    let reply = sidecar.call(json!({"op": "follow_link", "target": {"ref": link(&page, "Image page link")?}}))?;
    let shown = reply["result"]["not_granted"].as_array().cloned().unwrap_or_default();
    if reply["ok"] != true
        || !reply["redirect_origin"].is_null()
        || !reply["result"]["text"].as_str().unwrap_or("").contains("IMAGE-PAGE")
        || !shown.contains(&json!("https://outside.invalid:443"))
    {
        return Err(format!(
            "a link to a page with only a refused image did not stay ok with the image in not_granted: {reply}"
        ));
    }
    lines.push("follow_link Image page link -> ok, image origin in not_granted".to_string());
    let reached = elsewhere_seen.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if !reached.is_empty() {
        return Err(format!("a refused redirect's destination was requested: {reached:?}"));
    }
    Ok(())
}

/// A block-listed main-frame load reached by `follow_link`, `click` or
/// `press_enter` fails with the message `navigate` uses and names no URL.
/// That includes a same-origin redirect chain, a script assigning
/// `location`, and a new tab. A granted page whose only blocked request is
/// a subresource or an iframe stays `ok`. The blocked path is still never
/// requested.
fn guard_blocked_load_actions(
    sidecar: &mut Sidecar,
    lines: &mut Vec<String>,
    base: &str,
    seen: &Received,
) -> Result<(), String> {
    let link_ref = |page: &Value, name: &str| -> Result<String, String> {
        page["elements"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|el| el["name"] == name)
            .and_then(|el| el["ref"].as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("{name} was not listed: {page}"))
    };
    let open_docs = |sidecar: &mut Sidecar, lines: &mut Vec<String>| -> Result<Value, String> {
        let (page, _) = guard_call(sidecar, lines, json!({"op":"navigate","url": format!("{base}/docs")}))?;
        if !page["text"].as_str().unwrap_or("").contains("DOCS-OK") {
            return Err(format!("the docs page did not render: {page}"));
        }
        Ok(page)
    };
    let blocked_action = |sidecar: &mut Sidecar, lines: &mut Vec<String>, op: &str, name: &str| -> Result<(), String> {
        let page = open_docs(sidecar, lines)?;
        let reply = sidecar.call(json!({"op": op, "target": {"ref": link_ref(&page, name)?}}))?;
        let error = reply["error"].as_str().unwrap_or("");
        if reply["ok"] != false
            || error != "the operator's web block list covers that page"
            || !reply["redirect_origin"].is_null()
        {
            return Err(format!("{op} on {name} was not a block-list refusal: {reply}"));
        }
        let whole = reply.to_string();
        if ["/private", "chrome-error", "from="]
            .iter()
            .any(|part| whole.contains(part))
        {
            return Err(format!("{op} on {name} named the blocked page: {whole}"));
        }
        lines.push(format!("{op} {name} -> {error}"));
        Ok(())
    };
    for (op, name) in [
        ("follow_link", "Private link"),
        ("click", "Private link"),
        ("press_enter", "Private link"),
        ("follow_link", "Hop link"),
        ("click", "Open private"),
        ("follow_link", "Private tab"),
    ] {
        blocked_action(sidecar, lines, op, name)?;
    }
    let private_rows: Vec<String> = seen
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .iter()
        .filter(|row| row.contains(" /private/"))
        .cloned()
        .collect();
    if !private_rows.is_empty() {
        return Err(format!(
            "a blocked path was requested by a link action: {private_rows:?}"
        ));
    }

    let page = open_docs(sidecar, lines)?;
    let image = sidecar.call(json!({"op":"follow_link","target":{"ref": link_ref(&page, "Granted image")?}}))?;
    if image["ok"] != true
        || !image["result"]["text"].as_str().unwrap_or("").contains("GRANTED-IMAGE")
        || image["result"]["blocked"].as_u64().unwrap_or(0) == 0
    {
        return Err(format!(
            "a granted page with only a blocked image did not stay ok: {image}"
        ));
    }
    lines.push("follow_link Granted image -> ok, blocked subresource counted".to_string());

    let page = open_docs(sidecar, lines)?;
    let frame = sidecar.call(json!({"op":"follow_link","target":{"ref": link_ref(&page, "Granted frame")?}}))?;
    if frame["ok"] != true || !frame["result"]["text"].as_str().unwrap_or("").contains("GRANTED-FRAME") {
        return Err(format!(
            "a granted page with only a blocked iframe did not stay ok: {frame}"
        ));
    }
    lines.push("follow_link Granted frame -> ok, blocked iframe did not fail the action".to_string());

    let page = open_docs(sidecar, lines)?;
    let blank = sidecar.call(json!({"op":"follow_link","target":{"ref": link_ref(&page, "Blank page")?}}))?;
    if blank["ok"] != true || blank["result"]["url"].as_str() != Some("about:blank") {
        return Err(format!("about:blank was not a successful navigation: {blank}"));
    }
    lines.push("follow_link Blank page -> ok, about:blank".to_string());

    // A click whose POST is held and whose page load is then refused: the
    // failed reply itself carries the held request, and it is listed once.
    let page = open_docs(sidecar, lines)?;
    let reply = sidecar.call(json!({"op":"click","target":{"ref": link_ref(&page, "Save then private")?}}))?;
    if reply["ok"] != false || reply["held"] != json!([format!("POST {base}/save")]) {
        return Err(format!(
            "a failed click did not report the request it left held: {reply}"
        ));
    }
    let (after, _) = guard_call(sidecar, lines, json!({"op":"observe"}))?;
    if after["held"].as_array().is_some_and(|rows| !rows.is_empty()) {
        return Err(format!("a held request was reported twice: {after}"));
    }
    if seen
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .iter()
        .any(|row| row.starts_with("POST "))
    {
        return Err("a held request reached the server".into());
    }
    lines.push("click Save then private -> block-list refusal that carries its held POST".to_string());

    // A new tab the task adopted closes itself: the session keeps a page.
    let page = open_docs(sidecar, lines)?;
    let opened = sidecar.call(json!({"op":"follow_link","target":{"ref": link_ref(&page, "Closing tab")?}}))?;
    if opened["ok"] != true {
        return Err(format!("the self-closing tab did not open: {opened}"));
    }
    // Past the page's own timer, with no op running on the closing tab.
    thread::sleep(Duration::from_millis(2_000));
    let back = open_docs(sidecar, lines)?;
    if back["url"].as_str() != Some(&format!("{base}/docs")) {
        return Err(format!("the session did not recover its page: {back}"));
    }
    lines.push("follow_link Closing tab -> the tab closed itself, the session still navigates".to_string());
    Ok(())
}

/// Path-level block rules inside a granted origin (#899), by what the server
/// received:
/// - no request reaches `/private/` from a page's own subresources, from a
///   redirect to it, from a navigation or from a redirect chain, while the
///   rest of the origin still loads;
/// - a rule added while a page is open stops that page's next requests with
///   no model turn in between;
/// - with the policy file gone nothing new is sent, and browsing resumes when
///   it is back.
fn guard_path_denials(
    sidecar: &mut Sidecar,
    lines: &mut Vec<String>,
    (base, rules, file): (&str, &str, &Path),
    seen: &Received,
) -> Result<(), String> {
    let received = || seen.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let count = |row: &str| received().iter().filter(|seen| *seen == row).count();
    let private = || -> Vec<String> {
        received()
            .into_iter()
            .filter(|row| row.contains(" /private/"))
            .collect()
    };
    let none_private = |after: &str| match private() {
        leaked if leaked.is_empty() => Ok(()),
        leaked => Err(format!("a blocked path was requested {after}: {leaked:?}")),
    };
    let refused = |sidecar: &mut Sidecar, path: &str| -> Result<String, String> {
        let reply = sidecar.call(json!({"op":"navigate","url": format!("{base}{path}")}))?;
        match reply["ok"] == true {
            true => Err(format!("navigating to {path} was not refused")),
            false => Ok(reply["error"].as_str().unwrap_or("").to_string()),
        }
    };
    let only_private = [format!("{rules}/private/*")];

    let (page, _) = guard_call(sidecar, lines, json!({"op":"navigate","url": format!("{base}/docs")}))?;
    if !page["text"].as_str().unwrap_or("").contains("DOCS-OK") || page["blocked"].as_u64().unwrap_or(0) == 0 {
        return Err(format!(
            "the docs page did not load, or reported no blocked request: {page}"
        ));
    }
    guard_call(sidecar, lines, json!({"op":"wait","timeout_ms": 1000}))?;
    none_private("by a page's subresources or their redirects")?;
    if count("GET /to-private") == 0 || count("GET /later/ping") == 0 {
        return Err(format!(
            "allowed paths beside a blocked one stopped loading: {:?}",
            received()
        ));
    }

    let why = refused(sidecar, "/private/page")?;
    let chain = refused(sidecar, "/hop")?;
    if !why.contains("block list") || !chain.contains("block list") {
        return Err(format!("a blocked navigation did not say why: {why} / {chain}"));
    }
    none_private("by a navigation or a redirect chain")?;
    lines.push(format!("blocked navigate -> {why}"));
    guard_blocked_load_actions(sidecar, lines, base, seen)?;
    none_private("by a link, Enter, a script, a redirect chain or a new tab")?;

    // A rule added while the page is open: no op runs during the sleep, so
    // the page's requests are judged with no model turn in between.
    guard_call(sidecar, lines, json!({"op":"navigate","url": format!("{base}/docs")}))?;
    write_guard_policy(file, &[only_private[0].clone(), format!("{rules}/later/*")])?;
    thread::sleep(Duration::from_millis(700));
    let pings = count("GET /later/ping");
    thread::sleep(Duration::from_millis(1500));
    if count("GET /later/ping") != pings {
        return Err("a path blocked while the page was open was still requested".into());
    }
    lines.push(format!("rule added mid-page -> /later/ping stayed at {pings} requests"));

    // Unreadable policy: nothing new is sent. Then it is back, and so is browsing.
    std::fs::remove_file(file).map_err(|err| err.to_string())?;
    let landed = count("GET /new");
    refused(sidecar, "/new")?;
    if count("GET /new") != landed {
        return Err("a request was sent while the policy could not be read".into());
    }
    write_guard_policy(file, &only_private)?;
    let (page, _) = guard_call(sidecar, lines, json!({"op":"navigate","url": format!("{base}/new")}))?;
    if !page["text"].as_str().unwrap_or("").contains("REDIRECT-LANDED") {
        return Err(format!("browsing did not resume with the policy back: {page}"));
    }
    none_private("after the policy edits")
}

/// A page that POSTs as it loads, with a button whose click POSTs.
const GUARD_HOLDS_PAGE: &str = r#"
<p>HOLDS-PAGE</p>
<button onclick="fetch('/save', {method: 'POST', body: 'order'}).catch(() => {})">Save</button>
<script>fetch('/autosave', {method: 'POST', body: 'draft'}).catch(() => {});</script>
"#;

/// A page whose inline script submits a POST form while the page is still
/// parsing, before `domcontentloaded`.
const GUARD_AUTOSUBMIT_PAGE: &str = r#"
<p>AUTOSUBMIT-PAGE</p>
<form method="post" action="/submitted"><input name="item" value="tea"></form>
<script>document.forms[0].submit();</script>
<p>after the script</p>
"#;

/// The two kinds of held request (#894), by what the server received: a POST
/// the page sends on its own is listed as background, a POST the model's click
/// causes is listed as the operator's step, and neither reaches the server. A
/// page load the page starts while it parses is held as the operator's step,
/// and the navigate that opened the page still returns its observation.
fn guard_holds(sidecar: &mut Sidecar, lines: &mut Vec<String>, base: &str, seen: &Received) -> Result<(), String> {
    let rows = |page: &Value, key: &str| -> Vec<String> {
        page[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row.as_str().map(str::to_string))
            .collect()
    };
    let (page, _) = guard_call(sidecar, lines, json!({"op":"navigate","url": format!("{base}/holds")}))?;
    if rows(&page, "held_background") != [format!("POST {base}/autosave")] || !rows(&page, "held").is_empty() {
        return Err(format!("a page's own POST was not held as background: {page}"));
    }
    let save = page["elements"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|el| el["name"] == "Save")
        .and_then(|el| el["ref"].as_str())
        .ok_or("the Save button was not listed")?
        .to_string();
    let (page, _) = guard_call(sidecar, lines, json!({"op":"click","target":{"ref": save}}))?;
    if rows(&page, "held") != [format!("POST {base}/save")] || !rows(&page, "held_background").is_empty() {
        return Err(format!("a click's POST was not held as the operator's step: {page}"));
    }
    let sent: Vec<String> = seen
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|row| !row.starts_with("GET "))
        .cloned()
        .collect();
    if !sent.is_empty() {
        return Err(format!("a held request reached the server: {sent:?}"));
    }
    lines.push("holds -> page's own POST listed as background, click's POST as the operator's; neither sent".into());

    let (page, _) = guard_call(
        sidecar,
        lines,
        json!({"op":"navigate","url": format!("{base}/autosubmit")}),
    )?;
    if rows(&page, "held") != [format!("POST {base}/submitted")] || !rows(&page, "held_background").is_empty() {
        return Err(format!(
            "a form submitted while the page parsed was not held as the operator's step: {page}"
        ));
    }
    if !page["text"].as_str().unwrap_or("").contains("AUTOSUBMIT-PAGE") {
        return Err(format!("the auto-submitting page was not observed: {page}"));
    }
    let posted = seen
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .any(|row| row.starts_with("POST "));
    if posted {
        return Err("a form submitted while the page parsed reached the server".into());
    }
    lines.push("holds -> a form submitted during parsing held, navigate still observed the page".into());
    Ok(())
}

/// A shop page for the takeover fixture: a button whose click POSTs, one that
/// sends the identical POST again once the first is answered, and a form.
/// Three more buttons submit that form only after their click has returned:
/// once, twice, and once after the late-submit window; a fourth submits it
/// at once and again later. A wheel event (a scroll) submits it later too,
/// and a link leads to `TAKEOVER_SLOW_PAGE`.
const TAKEOVER_PAGE: &str = r#"
<p>SHOP</p>
<button onclick="save()">Save</button>
<button onclick="saveTwice()">Save twice</button>
<button onclick="redirectSave('qty=2')">Redirect same body</button>
<button onclick="redirectSave('qty=3')">Redirect different body</button>
<form method="post" action="/api/order"><input name="item" value="tea"><button>Order</button></form>
<button onclick="later(4000)">Order later</button>
<button onclick="later(4000); later(4800)">Order twice later</button>
<button onclick="document.forms[0].submit(); later(4000)">Order and again later</button>
<button onclick="later(9000)">Order much later</button>
<a href="/slow">Slow page</a>
<button onclick="saveAndLeave()">Save and leave</button>
<button onclick="saveAndOpen()">Save and open</button>
<p id="state">idle</p>
<script>
const show = (text) => { document.getElementById('state').textContent = text; };
const post = () => fetch('/api/save', {method: 'POST', body: 'qty=2'});
function save() { post().then((r) => show('saved ' + r.status)).catch(() => show('not saved')); }
function saveTwice() { post().then(() => post()).then(() => show('saved twice')).catch(() => show('second not saved')); }
function redirectSave(body) { fetch('/api/redirect-save', {method: 'POST', body}).catch(() => {}); }
function later(ms) { setTimeout(() => document.forms[0].submit(), ms); }
function saveAndOpen() { fetch('/api/save', {method: 'POST', body: 'qty=7'}).catch(() => {}); window.open('/submitted'); }
function saveAndLeave() { fetch('/api/save', {method: 'POST', body: 'qty=9'}).catch(() => {}); location = '/away'; }
addEventListener('wheel', () => later(4000), {once: true});
</script>
"#;

/// What an approved order loads: a page that POSTs on its own as it loads.
const TAKEOVER_RESULT_PAGE: &str =
    "<p>ORDER-PLACED</p><script>fetch('/api/beacon', {method: 'POST', body: 'seen'}).catch(() => {});</script>";

/// A page that submits a POST form by itself once it has loaded: no model action.
const TAKEOVER_AUTO_PAGE: &str = r#"<p>AUTO</p>
<form id="auto" method="post" action="/api/auto"><input name="item" value="tea"></form>
<script>addEventListener('load', () => document.getElementById('auto').submit());</script>"#;

/// A page that submits a POST form by itself a while after it has loaded, so
/// after the click that opened it has returned.
const TAKEOVER_SLOW_PAGE: &str = r#"<p>SLOW</p>
<form id="auto" method="post" action="/api/auto"><input name="item" value="tea"></form>
<script>addEventListener('load', () => setTimeout(() => document.getElementById('auto').submit(), 2500));</script>"#;

/// What the takeover fixture's operator does with the next question.
enum Verdict {
    Allow,
    Deny,
    /// Answer yes, but only after this long.
    AllowAfter(Duration),
    /// Block the request's path in the policy file, then answer yes.
    BlockThenAllow,
}

/// The fixture's operator: answers each question from `plan` in order (no
/// plan left means no) and keeps every question it was asked.
struct ScriptedOperator {
    plan: std::sync::Mutex<std::collections::VecDeque<Verdict>>,
    asked: std::sync::Mutex<Vec<Value>>,
    block: Box<dyn Fn() + Send + Sync>,
}

impl ScriptedOperator {
    fn decide(&self, question: &Value) -> bool {
        self.asked
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(question.clone());
        let next = self.plan.lock().unwrap_or_else(|p| p.into_inner()).pop_front();
        match next {
            Some(Verdict::Allow) => true,
            Some(Verdict::AllowAfter(delay)) => {
                thread::sleep(delay);
                true
            }
            Some(Verdict::BlockThenAllow) => {
                (self.block)();
                true
            }
            Some(Verdict::Deny) | None => false,
        }
    }

    fn plan(&self, verdicts: impl IntoIterator<Item = Verdict>) {
        *self.plan.lock().unwrap_or_else(|p| p.into_inner()) = verdicts.into_iter().collect();
    }

    fn asked(&self) -> Vec<Value> {
        self.asked.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// One-shot approval of a held request (#995), by what the loopback server
/// received:
/// - an approved POST reaches the server once, and the page gets its answer;
/// - the identical POST sent again is a new question, and refused it is held;
/// - a denied POST and one whose answer comes after the wait never arrive;
/// - a POST Chrome cancels while the operator decides (the page left for an
///   ungranted origin) is held at once, and the yes that comes later sends nothing;
///   so is one whose page closes when the click's new tab is adopted, listed once;
/// - a form the page submits while it parses is held, never sent, and the
///   navigate that opened the page still returns it;
/// - a block rule added while the operator decides stops an approved POST;
/// - an approved form POST loads its result, a denied one leaves the page;
/// - a form the page submits by itself is held without a question;
/// - the one form a click submits within five seconds after it returned is
///   asked about; a second one, one after a refusal during the click, one
///   after that window, one after a scroll and one from the page a click
///   opened are held without a question;
/// - a navigate while that late question waits withdraws it: the navigate
///   returns at once, the form is held, and the operator's later yes sends
///   nothing; the next request is asked about at once, because the sidecar
///   reported the withdrawal and the decision closed with it;
/// - one action's questions share one wait: the second of two is asked with
///   the time the first left, and held when that runs out.
/// - an approved request released with a body other than the one shown meets
///   the network gate with no matching pass: held, and neither body is sent.
///
/// The operator is asked with the method, whole URL, size, SHA-256 and text
/// of the body that would be sent.
pub fn run_takeover_demo(script: &Path, headless: bool) -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!("cgah-takeover-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    let result = takeover_with_policy(script, headless, &dir.join("web_allowlist.json"));
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn takeover_with_policy(script: &Path, headless: bool, policy_file: &Path) -> Result<String, String> {
    let (origin, port, seen) = serve_recording(vec![
        ("/shop", Reply::Html(TAKEOVER_PAGE.to_string())),
        ("/autosubmit", Reply::Html(GUARD_AUTOSUBMIT_PAGE.to_string())),
        ("/submitted", Reply::Html("<p>SUBMITTED</p>".to_string())),
        ("/api/save", Reply::Html("SAVED".to_string())),
        ("/api/redirect-save", Reply::RedirectPreservingMethod("/api/save")),
        ("/api/order", Reply::Html(TAKEOVER_RESULT_PAGE.to_string())),
        ("/api/beacon", Reply::Html(String::new())),
        ("/auto", Reply::Html(TAKEOVER_AUTO_PAGE.to_string())),
        ("/api/auto", Reply::Html("AUTO-SUBMITTED".to_string())),
        ("/slow", Reply::Html(TAKEOVER_SLOW_PAGE.to_string())),
        ("/away", Reply::Redirect("https://outside.invalid/x".to_string())),
    ])?;
    let session = Session::general([&origin]).map_err(|err| format!("{err:?}"))?;
    let base = format!("http://127.0.0.1:{port}");
    let rules = format!("http://{GUARD_RULE_HOST}:{port}"); // DevSkim: ignore DS137138 because it renames a loopback test fixture
    write_guard_policy(policy_file, &[])?;
    let policy = || {
        let mut policy = RequestPolicy::from(PolicySource::File(policy_file.to_path_buf(), 64));
        policy.alias = Some((base.clone(), rules.clone()));
        policy
    };
    let operator = std::sync::Arc::new(ScriptedOperator {
        plan: Default::default(),
        asked: Default::default(),
        block: {
            let (file, rule) = (policy_file.to_path_buf(), format!("{rules}/api/*"));
            Box::new(move || {
                let _ = write_guard_policy(&file, std::slice::from_ref(&rule));
            })
        },
    });
    let takeover = |wait: Duration| {
        let operator = operator.clone();
        Takeover {
            wait,
            approver: std::sync::Arc::new(move |question: &Value| operator.decide(question)),
            withdrawn: None,
        }
    };
    let count = |row: &str| {
        seen.lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|seen| *seen == row)
            .count()
    };
    let rows = |page: &Value, key: &str| -> Vec<String> {
        page[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row.as_str().map(str::to_string))
            .collect()
    };
    let mut lines = Vec::new();
    // Load the shop page, then click the button with this name.
    let click = |sidecar: &mut Sidecar, lines: &mut Vec<String>, name: &str| -> Result<Value, String> {
        let (page, _) = guard_call(sidecar, lines, json!({"op":"navigate","url": format!("{base}/shop")}))?;
        let target = page["elements"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|el| el["name"] == name)
            .and_then(|el| el["ref"].as_str())
            .ok_or_else(|| format!("the {name} button was not listed"))?
            .to_string();
        Ok(guard_call(sidecar, lines, json!({"op":"click","target":{"ref": target}}))?.0)
    };
    // The same click, with `verdicts` planned, repeated until the operator was
    // asked `questions` times about its requests. On a slow runner a page's
    // request can reach the sidecar after the click has answered; it is then
    // the page's own, held without a question, and the case under test did
    // not happen. The third try is returned as it is, so a request that is
    // never asked about still fails the caller's check. `verdicts` runs
    // before each try, so a caller can take its counts there.
    let click_asked = |sidecar: &mut Sidecar,
                       lines: &mut Vec<String>,
                       name: &str,
                       questions: usize,
                       verdicts: &dyn Fn() -> Vec<Verdict>|
     -> Result<Value, String> {
        for attempt in 1.. {
            operator.plan(verdicts());
            let before = operator.asked().len();
            let page = click(sidecar, lines, name)?;
            if operator.asked().len() >= before + questions || attempt == 3 {
                return Ok(page);
            }
            // Let the late request arrive and be listed before the next try.
            thread::sleep(Duration::from_secs(1));
            guard_call(sidecar, lines, json!({"op":"observe"}))?;
            lines.push(format!(
                "try {attempt}: {name}'s request left after the click answered; clicking again"
            ));
        }
        unreachable!("the loop returns on its third try")
    };
    let save = format!("POST {base}/api/save");
    let order = format!("POST {base}/api/order");
    // Fixtures serve on 127.0.0.1: a private grant needs a test-support build.
    let private = cfg!(feature = "test-support");
    let mut sidecar = Sidecar::start_with(
        script,
        &session,
        headless,
        private,
        policy(),
        Holds::Ask(takeover(Duration::from_secs(20))),
        FixtureSeams::default(),
    )?;

    // Approved once: sent once, and the page gets the server's answer.
    let page = click_asked(&mut sidecar, &mut lines, "Save", 1, &|| vec![Verdict::Allow])?;
    if rows(&page, "approved") != [save.clone()] || !rows(&page, "held").is_empty() || count("POST /api/save") != 1 {
        return Err(format!("an approved POST was not sent exactly once: {page}"));
    }
    if !page["text"].as_str().unwrap_or("").contains("saved 200") {
        return Err(format!("the page did not get the approved request's answer: {page}"));
    }
    let asked = operator.asked();
    let question = asked.last().ok_or("the operator was not asked")?;
    let expected = json!({
        "method": "POST",
        "url": format!("{base}/api/save"),
        "size": 5,
        "sha256": crate::common::sha256_hex("qty=2"),
        "preview": "qty=2",
    });
    if expected
        .as_object()
        .into_iter()
        .flatten()
        .any(|(key, value)| &question[key] != value)
    {
        return Err(format!("the operator was not shown the request as sent: {question}"));
    }
    lines.push("approved -> asked with method, URL, size, hash and body; sent once".into());

    // The identical request again is a new question; refused, it is held.
    // Counted from the try in which both were asked about: a try whose second
    // request left late has already sent the first. The second question can
    // also be decided just after the click answered, so the observation that
    // follows is read for its held row.
    let twice = std::cell::Cell::new((operator.asked().len(), count("POST /api/save")));
    let page = click_asked(&mut sidecar, &mut lines, "Save twice", 2, &|| {
        twice.set((operator.asked().len(), count("POST /api/save")));
        vec![Verdict::Allow, Verdict::Deny]
    })?;
    let (asked_before, saves_before) = twice.get();
    let (later, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    if operator.asked().len() != asked_before + 2
        || count("POST /api/save") != saves_before + 1
        || [rows(&page, "held"), rows(&later, "held")].concat() != [save.clone()]
    {
        return Err(format!(
            "an identical second POST passed on the first one's approval: {page} {later}"
        ));
    }
    lines.push("identical second POST -> asked again, refused, held".into());
    // Every save sent so far; no later step up to the shared-wait one sends another.
    let sent_saves = count("POST /api/save");

    // Denied: never sent.
    let page = click_asked(&mut sidecar, &mut lines, "Save", 1, &|| vec![Verdict::Deny])?;
    if count("POST /api/save") != sent_saves
        || rows(&page, "held") != [save.clone()]
        || !rows(&page, "approved").is_empty()
    {
        return Err(format!("a denied POST was sent, or not listed as held: {page}"));
    }
    lines.push("denied -> held, not sent".into());

    // A 307 repeats the POST at its destination with the same method. Two
    // separate redirects to the just-denied URL must both be held and listed.
    // Neither can inherit the approval for the redirect's original request.
    let redirected = format!("POST {base}/api/redirect-save");
    let asked_before = operator.asked().len();
    let mut page = page;
    for name in ["Redirect same body", "Redirect different body"] {
        operator.plan([Verdict::Allow]);
        let target = page["elements"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|el| el["name"] == name)
            .and_then(|el| el["ref"].as_str())
            .ok_or_else(|| format!("the {name} button was not listed"))?;
        let (clicked, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"click","target":{"ref": target}}))?;
        (page, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
        let recorded = |key| [rows(&clicked, key), rows(&page, key)].concat();
        if recorded("approved") != [redirected.clone()]
            || [recorded("held"), recorded("held_background")].concat() != [save.clone()]
        {
            return Err(format!(
                "a distinct redirected POST was sent or omitted from the report: {clicked} {page}"
            ));
        }
    }
    let asked = operator.asked();
    let previews: Vec<_> = asked[asked_before..]
        .iter()
        .map(|question| question["preview"].as_str())
        .collect();
    if count("POST /api/redirect-save") != 2
        || count("POST /api/save") != sent_saves
        || previews != [Some("qty=2"), Some("qty=3")]
    {
        return Err("a 307 POST was not held independently of its approved source request".into());
    }
    lines.push(
        "two 307 redirects to a just-denied POST URL -> each listed once, neither destination request sent".into(),
    );

    // A form the page submits while it parses, with takeover on: navigate
    // still returns the page, the load is held for the operator, and it is
    // never sent. Whether the operator is asked first is not checked here: a
    // page's own load may be paused and refused, or held outright.
    operator.plan([Verdict::Deny]);
    let (page, _) = guard_call(
        &mut sidecar,
        &mut lines,
        json!({"op":"navigate","url": format!("{base}/autosubmit")}),
    )?;
    if rows(&page, "held") != [format!("POST {base}/submitted")]
        || !page["text"].as_str().unwrap_or("").contains("AUTOSUBMIT-PAGE")
        || count("POST /submitted") != 0
    {
        return Err(format!(
            "a form submitted while the page parsed was sent, or navigate did not observe the page: {page}"
        ));
    }
    lines.push("page's own submit while parsing -> navigate observed the page, load held, not sent".into());

    // A form POST: approved it loads its result, denied the page stays.
    operator.plan([Verdict::Deny]);
    let page = click(&mut sidecar, &mut lines, "Order")?;
    if count("POST /api/order") != 0 || rows(&page, "held") != [order.clone()] {
        return Err(format!("a denied form POST was sent, or not listed as held: {page}"));
    }
    // The yes comes later than a click waits for a page load: the click is
    // not a failure, and the wait is the operator's.
    operator.plan([Verdict::AllowAfter(Duration::from_secs(6))]);
    let asked_before = operator.asked().len();
    let page = click(&mut sidecar, &mut lines, "Order")?;
    if count("POST /api/order") != 1 || !page["text"].as_str().unwrap_or("").contains("ORDER-PLACED") {
        return Err(format!("an approved form POST did not load its result: {page}"));
    }
    // The page that loaded POSTs on its own: held as background, never asked about.
    if operator.asked().len() != asked_before + 1
        || rows(&page, "held_background") != [format!("POST {base}/api/beacon")]
        || !rows(&page, "held").is_empty()
        || count("POST /api/beacon") != 0
    {
        return Err(format!(
            "the approved page's own POST was asked about, sent, or held as the operator's: {page}"
        ));
    }
    lines.push(
        "form POST -> denied stays on the page; approved after 6 s loads the result once, its own POST held as background"
            .into(),
    );

    // A form the page submits by itself, with no model action: the operator
    // would say yes, and is not asked. Held as on a session without takeover.
    operator.plan([Verdict::Allow]);
    let asked_before = operator.asked().len();
    let (page, _) = guard_call(
        &mut sidecar,
        &mut lines,
        json!({"op":"navigate","url": format!("{base}/auto")}),
    )?;
    // The submit follows the load, so it may land in the next observation.
    thread::sleep(Duration::from_secs(1));
    let (later, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    let held = [rows(&page, "held"), rows(&later, "held")].concat();
    if operator.asked().len() != asked_before
        || count("POST /api/auto") != 0
        || held != [format!("POST {base}/api/auto")]
        || !rows(&page, "approved").is_empty()
        || !rows(&later, "approved").is_empty()
    {
        return Err(format!(
            "a form the page submitted by itself was asked about, sent, or not held: {page} {later}"
        ));
    }
    lines.push("page's own form POST -> not asked, held, not sent".into());

    // A click whose form goes out after the click has returned (a token fetch
    // first, a "Processing…" delay) is still that click's step. Nothing waits
    // on the sidecar when it is asked: the reader thread carries the verdict.
    operator.plan([Verdict::Allow]);
    let (asked_before, orders_before) = (operator.asked().len(), count("POST /api/order"));
    let page = click(&mut sidecar, &mut lines, "Order later")?;
    if operator.asked().len() != asked_before || !rows(&page, "held").is_empty() {
        return Err(format!(
            "the late form POST did not come after its click returned: {page}"
        ));
    }
    thread::sleep(Duration::from_millis(4500));
    let (page, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    if operator.asked().len() != asked_before + 1
        || count("POST /api/order") != orders_before + 1
        || rows(&page, "approved") != [order.clone()]
        || !page["text"].as_str().unwrap_or("").contains("ORDER-PLACED")
    {
        return Err(format!(
            "a click's late form POST was not asked about and sent once: {page}"
        ));
    }
    lines.push("click's form POST 4 s later -> asked, approved, sent once".into());

    // A navigate while that late question waits: the model left the page, so
    // the question is withdrawn and the form held. The navigate does not wait
    // for the operator, and their later yes sends nothing.
    let answer_after = Duration::from_secs(10);
    operator.plan([Verdict::AllowAfter(answer_after)]);
    let (asked_before, orders_before) = (operator.asked().len(), count("POST /api/order"));
    click(&mut sidecar, &mut lines, "Order later")?;
    thread::sleep(Duration::from_millis(4500));
    if operator.asked().len() != asked_before + 1 {
        return Err("the late form POST was not asked about before the navigate".into());
    }
    let asked_at = Instant::now();
    let (page, _) = guard_call(
        &mut sidecar,
        &mut lines,
        json!({"op":"navigate","url": format!("{base}/submitted")}),
    )?;
    let took = asked_at.elapsed();
    if took >= Duration::from_secs(5)
        || !page["text"].as_str().unwrap_or("").contains("SUBMITTED")
        || rows(&page, "held") != [order.clone()]
        || count("POST /api/order") != orders_before
    {
        return Err(format!(
            "a navigate waited {took:?} on a late question, or the form was sent or not held: {page}"
        ));
    }
    // The sidecar said it withdrew the question, so the decision is closed on
    // this side at once: the next request is asked about while the first
    // question's approver has still not answered.
    let asked_now = operator.asked().len();
    let page = click_asked(&mut sidecar, &mut lines, "Save", 1, &|| vec![Verdict::Deny])?;
    if operator.asked().len() != asked_now + 1 || rows(&page, "held") != [save.clone()] {
        return Err(format!(
            "a withdrawn question kept the one decision open: the next request was refused unasked: {page}"
        ));
    }
    lines.push("request after a withdrawn question -> asked at once, not refused unasked".into());
    // Let the operator's late yes arrive: it answers a question that is gone.
    thread::sleep(answer_after.saturating_sub(asked_at.elapsed()) + Duration::from_millis(500));
    guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    if count("POST /api/order") != orders_before {
        return Err("a yes to a question withdrawn by a navigate sent the request".into());
    }
    lines.push(format!(
        "navigate while a late question waits -> returned in {} ms, form held, the later yes sent nothing",
        took.as_millis()
    ));

    // The window is one question wide: refused, the form the page submits
    // again is held, although the operator would now say yes.
    operator.plan([Verdict::Deny, Verdict::Allow]);
    let (asked_before, orders_before) = (operator.asked().len(), count("POST /api/order"));
    click(&mut sidecar, &mut lines, "Order twice later")?;
    thread::sleep(Duration::from_millis(5500));
    let (page, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    if operator.asked().len() != asked_before + 1
        || count("POST /api/order") != orders_before
        || rows(&page, "held") != [order.clone(), order.clone()]
    {
        return Err(format!(
            "a second late form POST was asked about, or one was sent: {page}"
        ));
    }
    // The same when the refusal came during the click: no window opens.
    operator.plan([Verdict::Deny, Verdict::Allow]);
    let (asked_before, orders_before) = (operator.asked().len(), count("POST /api/order"));
    let page = click(&mut sidecar, &mut lines, "Order and again later")?;
    if operator.asked().len() != asked_before + 1 || rows(&page, "held") != [order.clone()] {
        return Err(format!("a form POST refused during its click was not held: {page}"));
    }
    thread::sleep(Duration::from_millis(4500));
    let (page, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    if operator.asked().len() != asked_before + 1
        || count("POST /api/order") != orders_before
        || rows(&page, "held") != [order.clone()]
    {
        return Err(format!(
            "a form POST after a refusal was asked about, or one was sent: {page}"
        ));
    }
    lines.push("second late form POST, or one after a refusal -> not asked, held".into());

    // After the window, after a scroll, and from a page the click opened: the
    // page's own. A yes is queued each time, so asking would send it.
    operator.plan([Verdict::Allow]);
    let (asked_before, orders_before) = (operator.asked().len(), count("POST /api/order"));
    click(&mut sidecar, &mut lines, "Order much later")?;
    thread::sleep(Duration::from_millis(9500));
    let (page, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    if operator.asked().len() != asked_before
        || count("POST /api/order") != orders_before
        || rows(&page, "held") != [order.clone()]
    {
        return Err(format!(
            "a form POST 9 s after its click was asked about, sent, or not held: {page}"
        ));
    }
    guard_call(
        &mut sidecar,
        &mut lines,
        json!({"op":"navigate","url": format!("{base}/shop")}),
    )?;
    let (page, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"scroll","dy": 200}))?;
    if !rows(&page, "held").is_empty() {
        return Err(format!("the form POST did not come after its scroll returned: {page}"));
    }
    // The page submits 4 s after the wheel event. One observe at a fixed 4.5 s
    // left about half a second for that timer and its interception, and a
    // loaded runner missed it (CI run 46769119344, held empty, nothing asked or
    // sent). Observe until the POST is held, at most 10 s after the scroll
    // returned; `observe` opens no late-submit window, and every condition
    // below is still checked, so a POST that never comes still fails.
    let scrolled = Instant::now();
    let page = loop {
        thread::sleep(Duration::from_millis(500));
        let (page, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
        if !rows(&page, "held").is_empty() || scrolled.elapsed() >= Duration::from_secs(10) {
            break page;
        }
    };
    if operator.asked().len() != asked_before
        || count("POST /api/order") != orders_before
        || rows(&page, "held") != [order.clone()]
    {
        return Err(format!(
            "a form POST after a scroll was asked about, sent, or not held: {page}"
        ));
    }
    let page = click(&mut sidecar, &mut lines, "Slow page")?;
    if !page["text"].as_str().unwrap_or("").contains("SLOW") || !rows(&page, "held").is_empty() {
        return Err(format!(
            "the click did not open the slow page before its form POST: {page}"
        ));
    }
    thread::sleep(Duration::from_millis(3500));
    let (page, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    if operator.asked().len() != asked_before
        || count("POST /api/auto") != 0
        || rows(&page, "held") != [format!("POST {base}/api/auto")]
    {
        return Err(format!(
            "a form POST from the page a click opened was asked about, sent, or not held: {page}"
        ));
    }
    lines.push("form POST after the window, after a scroll, from an opened page -> not asked, held, not sent".into());

    // The page leaves for an origin the task was not granted while its POST
    // waits for the operator: Chrome's error page cancels the paused POST.
    // That question ends as a no at once, the POST is held, and the yes that
    // comes later sends nothing.
    // Repeated, like `click_asked`, when the POST left after the click answered.
    let asked_before = operator.asked().len();
    let mut attempt = 1;
    let (page, later, waited) = loop {
        operator.plan([Verdict::AllowAfter(Duration::from_secs(5))]);
        let (shop, _) = guard_call(
            &mut sidecar,
            &mut lines,
            json!({"op":"navigate","url": format!("{base}/shop")}),
        )?;
        let target = shop["elements"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|el| el["name"] == "Save and leave")
            .and_then(|el| el["ref"].as_str())
            .ok_or("the Save and leave button was not listed")?
            .to_string();
        // The click may fail on the refused redirect; its rows come with that
        // failed reply, and the observe after it must not list them again.
        let started = Instant::now();
        let reply = sidecar.call(json!({"op":"click","target":{"ref": target}}))?;
        let page = if reply["ok"] == true {
            reply["result"].clone()
        } else {
            reply.clone()
        };
        let (later, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
        let waited = started.elapsed();
        if operator.asked().len() > asked_before || attempt == 3 {
            break (page, later, waited);
        }
        lines.push(format!(
            "try {attempt}: Save and leave's request left after the click answered; clicking again"
        ));
        attempt += 1;
    };
    let held = [rows(&page, "held"), rows(&later, "held")].concat();
    if operator.asked().len() != asked_before + 1
        || held != [save.clone()]
        || !rows(&page, "approved").is_empty()
        || !rows(&later, "approved").is_empty()
        || waited >= Duration::from_secs(4)
    {
        return Err(format!(
            "a POST Chrome cancelled while the operator decided was not held at once ({waited:?}): {page} {later}"
        ));
    }
    thread::sleep(Duration::from_secs(5));
    let (page, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    if count("POST /api/save") != sent_saves || !rows(&page, "approved").is_empty() {
        return Err(format!("the late yes for a cancelled POST sent it: {page}"));
    }
    lines
        .push("POST cancelled by a refused redirect while asked -> no at once, held; the late yes sent nothing".into());

    // The click opens a granted tab, which is adopted, so the page whose POST
    // waits for the operator is closed. That question ends as a no at once,
    // the POST is listed once as the operator's step, and the yes that comes
    // later sends nothing.
    let asked_before = operator.asked().len();
    let mut attempt = 1;
    let (page, later, waited) = loop {
        operator.plan([Verdict::AllowAfter(Duration::from_secs(5))]);
        let started = Instant::now();
        let page = click(&mut sidecar, &mut lines, "Save and open")?;
        let (later, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
        let waited = started.elapsed();
        if operator.asked().len() > asked_before || attempt == 3 {
            break (page, later, waited);
        }
        lines.push(format!(
            "try {attempt}: Save and open's request left after the click answered; clicking again"
        ));
        attempt += 1;
    };
    let held = [rows(&page, "held"), rows(&later, "held")].concat();
    let background = [rows(&page, "held_background"), rows(&later, "held_background")].concat();
    if operator.asked().len() != asked_before + 1
        || held != [save.clone()]
        || background.contains(&save)
        || !rows(&page, "approved").is_empty()
        || !rows(&later, "approved").is_empty()
        || waited >= Duration::from_secs(4)
    {
        return Err(format!(
            "a POST whose page closed while the operator decided was not held once at once ({waited:?}): {page} {later}"
        ));
    }
    thread::sleep(Duration::from_secs(5));
    let (page, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    if count("POST /api/save") != sent_saves || !rows(&page, "approved").is_empty() || !rows(&page, "held").is_empty() {
        return Err(format!(
            "the late yes for a POST whose page closed sent or listed it: {page}"
        ));
    }
    lines.push(
        "POST whose page closed for an adopted tab while asked -> no at once, held once; the late yes sent nothing"
            .into(),
    );

    // A block rule added while the operator decides: approved, and still not sent.
    let page = click_asked(&mut sidecar, &mut lines, "Save", 1, &|| vec![Verdict::BlockThenAllow])?;
    if count("POST /api/save") != sent_saves || !rows(&page, "approved").is_empty() {
        return Err(format!("an approved POST was sent after its path was blocked: {page}"));
    }
    lines.push("rule added while waiting -> approved, not sent".into());
    write_guard_policy(policy_file, &[])?;
    drop(sidecar);

    // An answer after the wait is too late: held, and the late yes sends nothing.
    let mut sidecar = Sidecar::start_with(
        script,
        &session,
        headless,
        private,
        policy(),
        Holds::Ask(takeover(Duration::from_secs(1))),
        FixtureSeams::default(),
    )?;
    let page = click_asked(&mut sidecar, &mut lines, "Save", 1, &|| {
        vec![Verdict::AllowAfter(Duration::from_secs(3))]
    })?;
    thread::sleep(Duration::from_secs(3));
    // The click can answer while its question is still open; the held row is
    // then in the observation that follows.
    let (later, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    if [rows(&page, "held"), rows(&later, "held")].concat() != [save.clone()] {
        return Err(format!("a POST whose wait ran out was not held: {page} {later}"));
    }
    if count("POST /api/save") != sent_saves {
        return Err("a yes that came after the wait sent the request".into());
    }
    lines.push("expired -> held; the late yes sent nothing".into());

    // One action's questions share one wait. Two POSTs in a row, each answered
    // yes after 4 s of a 6 s wait: the first is sent, the second is asked with
    // the 2 s that are left and held when they run out. The second request
    // can leave the page just after the click answered, so the observation
    // that follows is read too: the two calls together take the one wait.
    drop(sidecar);
    let mut sidecar = Sidecar::start_with(
        script,
        &session,
        headless,
        private,
        policy(),
        Holds::Ask(takeover(Duration::from_secs(6))),
        FixtureSeams::default(),
    )?;
    let slow_yes = Duration::from_secs(4);
    // Counted and timed from the try that was asked about.
    let saves_before = count("POST /api/save");
    let begun = std::cell::Cell::new((operator.asked().len(), Instant::now()));
    let page = click_asked(&mut sidecar, &mut lines, "Save twice", 1, &|| {
        begun.set((operator.asked().len(), Instant::now()));
        vec![Verdict::AllowAfter(slow_yes), Verdict::AllowAfter(slow_yes)]
    })?;
    let (asked_before, started) = begun.get();
    let (later, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    let took = started.elapsed();
    let asked = operator.asked();
    let windows: Vec<u64> = asked[asked_before.min(asked.len())..]
        .iter()
        .filter_map(|question| question["wait_ms"].as_u64())
        .collect();
    if windows.len() != 2
        || windows[0] != 6000
        || !(1000..=2500).contains(&windows[1])
        || count("POST /api/save") != saves_before + 1
        || [rows(&page, "approved"), rows(&later, "approved")].concat() != [save.clone()]
        || [rows(&page, "held"), rows(&later, "held")].concat() != [save.clone()]
        || took >= Duration::from_secs(9)
    {
        return Err(format!(
            "one action waited on the operator past its one wait ({took:?}, windows {windows:?}): {page} {later}"
        ));
    }
    thread::sleep(slow_yes);
    guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    if count("POST /api/save") != saves_before + 1 {
        return Err("a yes that came after the action's one wait sent the request".into());
    }
    lines.push(format!(
        "two questions in one action -> one 6 s wait in all ({} ms), second asked with {} ms and held",
        took.as_millis(),
        windows[1]
    ));

    // #1123: the pass names the body the operator was shown. Approved, then
    // released with another body (this fixture's rewrite seam), the request
    // meets the network gate with no matching pass: held, and neither body
    // reaches the server.
    drop(sidecar);
    let mut sidecar = Sidecar::start_with(
        script,
        &session,
        headless,
        private,
        policy(),
        Holds::Ask(takeover(Duration::from_secs(20))),
        FixtureSeams {
            rewrite_approved_body: true,
            ..FixtureSeams::default()
        },
    )?;
    let (asked_before, saves_before) = (operator.asked().len(), count("POST /api/save"));
    let page = click_asked(&mut sidecar, &mut lines, "Save", 1, &|| vec![Verdict::Allow])?;
    let asked = operator.asked();
    if asked.len() != asked_before + 1
        || asked.last().map(|question| &question["sha256"]) != Some(&json!(crate::common::sha256_hex("qty=2")))
    {
        return Err(format!("the operator was not asked about the shown body: {asked:?}"));
    }
    if count("POST /api/save") != saves_before
        || !rows(&page, "approved").is_empty()
        || rows(&page, "held") != [save.clone()]
        || !page["text"].as_str().unwrap_or("").contains("not saved")
    {
        return Err(format!(
            "a request approved for one body was sent with another, or not held: {page}"
        ));
    }
    lines.push("approved, then released with a changed body -> the gate held it, neither body sent".into());

    // Without takeover nothing is asked and nothing waits.
    drop(sidecar);
    let (before, saves_before) = (operator.asked().len(), count("POST /api/save"));
    let mut sidecar = Sidecar::start(script, &session, headless, private, policy())?;
    let page = click(&mut sidecar, &mut lines, "Save")?;
    if operator.asked().len() != before || rows(&page, "held").len() != 1 || count("POST /api/save") != saves_before {
        return Err(format!("a session without takeover asked or sent: {page}"));
    }
    lines.push("without takeover -> held for the operator, nothing asked or sent".into());

    // Read-only: the click's own write is held as background, so it would not
    // end the task; nothing is asked or sent, and the page still answers.
    drop(sidecar);
    let (before, saves_before) = (operator.asked().len(), count("POST /api/save"));
    let mut sidecar = Sidecar::start_with(
        script,
        &session,
        headless,
        private,
        policy(),
        Holds::Background {
            include_page_evidence: false,
        },
        FixtureSeams::default(),
    )?;
    let page = click(&mut sidecar, &mut lines, "Save")?;
    if operator.asked().len() != before
        || !rows(&page, "held").is_empty()
        || rows(&page, "held_background") != [save.clone()]
        || count("POST /api/save") != saves_before
    {
        return Err(format!("a read-only session asked, ended or sent: {page}"));
    }
    lines.push("read-only -> the click's write held in the background, nothing asked or sent".into());
    lines.push(format!(
        "fixture server received: {:?}",
        seen.lock().unwrap_or_else(|p| p.into_inner()).clone()
    ));
    Ok(lines.join("\n"))
}

/// A link's target follows its own document's base, in the page and in a frame.
/// Playwright shortens a snapshot URL against that base, so resolving it against
/// the page's address named a granted origin for a link that leaves it.
fn guard_link_targets(
    sidecar: &mut Sidecar,
    lines: &mut Vec<String>,
    base: &str,
    elsewhere: &str,
) -> Result<(), String> {
    for path in ["/based", "/framing"] {
        guard_call(sidecar, lines, json!({"op":"navigate","url": format!("{base}{path}")}))?;
        // The frame may still be loading when the navigation reports.
        let (page, _) = guard_call(sidecar, lines, json!({"op":"wait","timeout_ms": 500}))?;
        for (name, want) in [
            ("Absolute", format!("{elsewhere}/landing")),
            ("Relative", format!("{elsewhere}/dir/next")),
        ] {
            let href = page["elements"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|el| el["name"] == name)
                .map(|el| el["href"].clone());
            if href != Some(json!(want)) {
                return Err(format!("{path}: link {name} was listed as {href:?}, not {want}"));
            }
        }
    }
    lines.push("links under another base, in the page and a frame -> listed with their real target".into());
    Ok(())
}

/// Replies the sidecar proxy cannot pass on as they came. A `Trailer` header
/// and a status under 100 used to end the sidecar process; the proxy never
/// finished the other two.
fn guard_broken_replies(sidecar: &mut Sidecar, lines: &mut Vec<String>, base: &str) -> Result<(), String> {
    for (path, shown) in [
        ("/cut-off", Some("CUT-OFF")),
        ("/switching", None),
        ("/trailer", Some("TRAILER")),
        ("/status-050", None),
    ] {
        let reply = sidecar
            .call(json!({"op":"navigate","url": format!("{base}{path}")}))
            .map_err(|err| format!("{path}: the sidecar stopped answering: {err}"))?;
        let as_expected = match shown {
            Some(text) => reply["result"]["text"].as_str().unwrap_or("").contains(text),
            None => reply.to_string().contains("ERR_HTTP_RESPONSE_CODE_FAILURE"),
        };
        if !as_expected {
            return Err(format!("{path}: {}", truncate(&reply.to_string(), 300)));
        }
        // Chrome's error page may still be committing.
        guard_call(sidecar, lines, json!({"op":"wait","timeout_ms": 500}))?;
    }
    lines.push("malformed and cut-off replies -> shown or refused, and the sidecar kept answering".into());
    Ok(())
}

fn guards_with_policy(script: &Path, headless: bool, policy_file: &Path) -> Result<String, String> {
    let big = format!(
        "<p>{}</p><a href=\"/?q={}\">Long link</a><a href=\"/new\">Short link</a>",
        "filler ".repeat(BIG_TEXT_CHARS / 7),
        "a".repeat(LONG_HREF_CHARS)
    );
    // Past the sidecar's MAX_DOCUMENT_BYTES (16 MiB): refused, never rendered.
    let huge = format!("<p>HUGE-DOCUMENT-RENDERED</p>{}", "x".repeat(17 * 1024 * 1024));
    // An origin the task is not granted, which counts what reaches it.
    let (elsewhere, _, elsewhere_seen) =
        serve_recording(vec![("/landing", Reply::Html("<p>ELSEWHERE</p>".to_string()))])?;
    let (origin, port, seen) = serve_recording(vec![
        ("/workers", Reply::Html(GUARD_WORKERS_PAGE.to_string())),
        ("/links", Reply::Html(GUARD_REDIRECT_LINKS_PAGE.to_string())),
        (
            "/with-image",
            Reply::Html(r#"<p>IMAGE-PAGE</p><img src="https://outside.invalid/other.png" alt="">"#.to_string()),
        ),
        ("/elsewhere", Reply::Redirect(format!("{elsewhere}/landing?from=link"))),
        (
            "/based",
            Reply::Html(format!(
                r#"<base href="{elsewhere}/dir/"><a href="{elsewhere}/landing">Absolute</a><a href="next">Relative</a>"#
            )),
        ),
        ("/framing", Reply::Html(r#"<iframe src="/based"></iframe>"#.to_string())),
        ("/status-050", Reply::Raw("HTTP/1.1 050 Odd\r\ncontent-length: 2\r\n\r\nhi")),
        (
            "/trailer",
            Reply::Raw("HTTP/1.1 200 OK\r\ntrailer: x-sum\r\ncontent-type: text/html\r\ncontent-length: 14\r\n\r\n<p>TRAILER</p>"),
        ),
        (
            "/switching",
            Reply::Raw("HTTP/1.1 101 Switching Protocols\r\nupgrade: x\r\nconnection: upgrade\r\n\r\n"),
        ),
        (
            "/cut-off",
            Reply::Raw("HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: 1000\r\n\r\n<p>CUT-OFF</p>"),
        ),
        ("/w.js", Reply::Script(GUARD_WORKER_SCRIPT)),
        ("/sw.js", Reply::Script(GUARD_WORKER_SCRIPT)),
        ("/old", Reply::Redirect("/new".to_string())),
        (
            "/outside",
            Reply::Redirect("https://outside.invalid/private?from=page".to_string()),
        ),
        ("/new", Reply::Html("<p>REDIRECT-LANDED</p>".to_string())),
        ("/big", Reply::Html(big)),
        ("/huge", Reply::Unsized(huge)),
        ("/holds", Reply::Html(GUARD_HOLDS_PAGE.to_string())),
        ("/autosubmit", Reply::Html(GUARD_AUTOSUBMIT_PAGE.to_string())),
        ("/submitted", Reply::Html("<p>SUBMITTED</p>".to_string())),
        ("/docs", Reply::Html(GUARD_DENIALS_PAGE.to_string())),
        (
            "/granted-image",
            Reply::Html("<p>GRANTED-IMAGE</p><img src=\"/private/pixel\">".to_string()),
        ),
        (
            "/granted-frame",
            Reply::Html("<p>GRANTED-FRAME</p><iframe src=\"/private/page\"></iframe>".to_string()),
        ),
        (
            "/closes-itself",
            Reply::Html("<p>CLOSING-TAB</p><script>setTimeout(() => window.close(), 1000);</script>".to_string()),
        ),
        ("/to-private", Reply::Redirect("/private/landing".to_string())),
        ("/hop", Reply::Redirect("/to-private".to_string())),
        ("/later/ping", Reply::Html(String::new())),
        ("/private/page", Reply::Html("<p>PRIVATE</p>".to_string())),
        ("/private/landing", Reply::Html("<p>PRIVATE</p>".to_string())),
        ("/private/pixel", Reply::Html(String::new())),
        ("/private/api", Reply::Html(String::new())),
    ])?;
    let session = Session::general([&origin]).map_err(|err| format!("{err:?}"))?;
    let base = format!("http://127.0.0.1:{port}");
    let rules = format!("http://{GUARD_RULE_HOST}:{port}"); // DevSkim: ignore DS137138 because it renames a loopback test fixture
    write_guard_policy(policy_file, &[format!("{rules}/private/*")])?;
    let mut policy = RequestPolicy::from(PolicySource::File(policy_file.to_path_buf(), 64));
    policy.alias = Some((base.clone(), rules.clone()));
    // Fixtures serve on 127.0.0.1: a private grant needs a test-support build.
    let mut sidecar = Sidecar::start(script, &session, headless, cfg!(feature = "test-support"), policy)?;
    let mut lines = Vec::new();
    let received = |seen: &Received| seen.lock().unwrap_or_else(|p| p.into_inner()).clone();

    // Workers: give them time to start and call out, then read the server's log.
    let (page, _) = guard_call(
        &mut sidecar,
        &mut lines,
        json!({"op":"navigate","url": format!("{base}/workers")}),
    )?;
    if !page["text"].as_str().unwrap_or("").contains("workers tried") {
        return Err(format!("the workers page did not render: {page}"));
    }
    guard_call(&mut sidecar, &mut lines, json!({"op":"wait","timeout_ms": 2000}))?;
    let leaked: Vec<String> = received(&seen)
        .into_iter()
        .filter(|row| row.contains("/w.js") || row.contains("/sw.js") || row.contains("/beacon"))
        .collect();
    if !leaked.is_empty() {
        return Err(format!(
            "a worker started or called out (worker-src 'none' missing?): {leaked:?}"
        ));
    }

    // Redirect: the 301 is followed and its target is loaded and shown.
    let (page, _) = guard_call(
        &mut sidecar,
        &mut lines,
        json!({"op":"navigate","url": format!("{base}/old")}),
    )?;
    if !page["text"].as_str().unwrap_or("").contains("REDIRECT-LANDED")
        || !received(&seen).contains(&"GET /new".to_string())
    {
        return Err(format!("a same-origin redirect did not land on its target: {page}"));
    }

    let outside = sidecar.call(json!({"op":"navigate","url":format!("{base}/outside")}))?;
    if outside["ok"] != false || outside["redirect_origin"] != "https://outside.invalid:443" {
        return Err("a refused page redirect did not report its origin alone".into());
    }
    guard_redirect_actions(&mut sidecar, &mut lines, &base, (&elsewhere, &elsewhere_seen))?;

    guard_link_targets(&mut sidecar, &mut lines, &base, &elsewhere)?;
    guard_broken_replies(&mut sidecar, &mut lines, &base)?;

    guard_holds(&mut sidecar, &mut lines, &base, &seen)?;
    guard_path_denials(&mut sidecar, &mut lines, (&base, &rules, policy_file), &seen)?;

    // Caps: the reply, the text and each href stay within the sidecar's limits.
    let (page, size) = guard_call(
        &mut sidecar,
        &mut lines,
        json!({"op":"navigate","url": format!("{base}/big")}),
    )?;
    if size > MAX_GUARDED_REPLY_BYTES {
        return Err(format!(
            "an observation reply was {size} bytes; the caps should keep it under {MAX_GUARDED_REPLY_BYTES}"
        ));
    }
    if page["text"].as_str().unwrap_or("").chars().count() > 4_000 {
        return Err("an observation's text was not cut at 4,000 characters".into());
    }
    let elements = page["elements"].as_array().cloned().unwrap_or_default();
    let named = |name: &str| elements.iter().find(|el| el["name"] == name).cloned();
    let long = named("Long link").ok_or("the long link was not listed")?;
    if long["href"].as_str().is_some_and(|href| href.len() > 8_192) {
        return Err(format!("a {LONG_HREF_CHARS}-character href was listed whole"));
    }
    if named("Short link").and_then(|el| el["href"].as_str().map(str::to_string)) != Some(format!("{base}/new")) {
        return Err("an ordinary href was not listed".into());
    }

    // A document past the read cap is refused whole, and the session goes on.
    let huge = sidecar.call(json!({"op":"navigate","url": format!("{base}/huge")}))?;
    if huge.to_string().contains("HUGE-DOCUMENT-RENDERED") {
        return Err("a document past the 16 MiB read cap was rendered".into());
    }
    if huge["ok"] == true || !huge.to_string().contains("MiB a browser task reads") {
        return Err(format!(
            "a document past the read cap was not refused by name: {}",
            truncate(&huge.to_string(), 300)
        ));
    }
    lines.push("a 17 MiB document -> refused at the read cap".into());
    // Back to the page the proxy-probe check below observes.
    guard_call(
        &mut sidecar,
        &mut lines,
        json!({"op":"navigate","url": format!("{base}/big")}),
    )?;

    // Proxy: without the session credential every form of request gets 407.
    let proxy = sidecar.proxy_port.ok_or("the sidecar did not report its proxy port")?;
    for request in [
        format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        format!("GET https://127.0.0.1:{port}/ HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        format!("GET {base}/new HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    ] {
        let status = unauthenticated_proxy_status(proxy, &request)?;
        let first = request.lines().next().unwrap_or("");
        if !status.contains(" 407") {
            return Err(format!(
                "the sidecar proxy answered {status:?} to an unauthenticated {first:?}"
            ));
        }
        lines.push(format!("unauthenticated {first} -> {status}"));
    }
    // The sidecar survived those and still observes the page.
    let (page, _) = guard_call(&mut sidecar, &mut lines, json!({"op":"observe"}))?;
    if page["elements"].as_array().is_none_or(Vec::is_empty) {
        return Err("the sidecar stopped answering after the proxy probes".into());
    }
    lines.push(format!("fixture server received: {:?}", received(&seen)));
    drop(sidecar);
    guard_busy_renderer(script, headless, policy_file, &mut lines)?;
    guard_late_write_at_finish(script, headless, policy_file, &mut lines)?;
    guard_frame_renavigation(script, headless, policy_file, &mut lines)?;
    Ok(lines.join("\n"))
}

/// A renderer busy in a script never answers the CDP attach the sidecar
/// tracks a page's writes with (#1247). The op waiting on that attach answers
/// within the sidecar's own bounds and the next op is still answered, instead
/// of the first one running out the call timeout and the session being
/// stopped. Its own session: the busy tab, once adopted, cannot be left.
/// The busy frame comes from 127.0.0.2, another site, so it gets its own
/// renderer and CDP session; only Linux answers on that address unconfigured.
fn guard_busy_renderer(
    script: &Path,
    headless: bool,
    policy_file: &Path,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    const SPIN: &str = "<script>setTimeout(() => { for (;;) {} }, 0);</script>";
    let spinning = if cfg!(target_os = "linux") {
        Some(serve_recording_on("127.0.0.2", vec![("/spin", Reply::Html(format!("<p>SPIN</p>{SPIN}")))])?.0)
    } else {
        None
    };
    let frame = spinning.as_deref().unwrap_or_default();
    let (origin, _, _) = serve_recording(vec![
        (
            "/busy-frame",
            Reply::Html(format!("<p>BUSY-FRAME</p><iframe src=\"{frame}/spin\"></iframe>")),
        ),
        (
            "/busy-links",
            Reply::Html(r#"<p>BUSY-LINKS</p><a href="/busy-tab" target="_blank">Busy tab</a>"#.to_string()),
        ),
        ("/busy-tab", Reply::Html(format!("<p>BUSY-TAB</p>{SPIN}"))),
    ])?;
    let session =
        Session::general(std::iter::once(origin.clone()).chain(spinning.clone())).map_err(|err| format!("{err:?}"))?;
    let policy = RequestPolicy::from(PolicySource::File(policy_file.to_path_buf(), 64));
    let mut sidecar = Sidecar::start(script, &session, headless, cfg!(feature = "test-support"), policy)?;
    if spinning.is_some() {
        let (page, _) = guard_call(
            &mut sidecar,
            lines,
            json!({"op":"navigate","url": format!("{origin}/busy-frame")}),
        )?;
        if !page["text"].as_str().unwrap_or("").contains("BUSY-FRAME") {
            return Err(format!(
                "the page around a busy cross-site frame did not render: {page}"
            ));
        }
        guard_call(&mut sidecar, lines, json!({"op":"observe"}))?;
        lines.push("busy cross-site frame -> navigate and observe answered".to_string());
    }
    let (page, _) = guard_call(
        &mut sidecar,
        lines,
        json!({"op":"navigate","url": format!("{origin}/busy-links")}),
    )?;
    let link = page["elements"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|el| el["name"] == "Busy tab")
        .and_then(|el| el["ref"].as_str())
        .ok_or_else(|| format!("Busy tab was not listed: {page}"))?;
    // Any reply passes: on the busy tab itself, reading the page times out.
    sidecar.call(json!({"op":"follow_link","target":{"ref": link}}))?;
    sidecar.call(json!({"op":"observe"}))?;
    lines.push("follow_link Busy tab -> answered, and the next op too".to_string());
    Ok(())
}

/// A finish right after a click whose late form reaches the network gate
/// only after the late-submit window lapsed (#1247 A4). Network reports the
/// form inside the window; the fixture seam holds its Fetch-side decision
/// until after it. The model is scripted, the sidecar real: the host's
/// `drain` waits for that tracked write, so the finish ends the task with
/// the form held exactly once, the server never sees it, and the next
/// observation does not list it again. Its own session: the seam delays
/// every write.
fn guard_late_write_at_finish(
    script: &Path,
    headless: bool,
    policy_file: &Path,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    // Submitted 4 s after the click, inside the 5 s window its return opens;
    // decided 4 s after that, once the window has lapsed.
    const PAGE: &str = r#"<p>SOON</p>
<form method="post" action="/api/order"><input name="item" value="tea"></form>
<button onclick="setTimeout(() => document.forms[0].submit(), 4000)">Order soon</button>"#;
    let (origin, port, seen) = serve_recording(vec![
        ("/soon", Reply::Html(PAGE.to_string())),
        ("/api/order", Reply::Html("<p>ORDERED</p>".to_string())),
    ])?;
    let base = format!("http://127.0.0.1:{port}");
    let order = format!("POST {base}/api/order");
    let origins = [origin];
    let mut session = Session::general(&origins).map_err(|err| format!("{err:?}"))?;
    let policy = RequestPolicy::from(PolicySource::File(policy_file.to_path_buf(), 64));
    let seams = FixtureSeams {
        write_gate_delay: Duration::from_secs(4),
        ..FixtureSeams::default()
    };
    let mut sidecar = Sidecar::start_with(
        script,
        &session,
        headless,
        cfg!(feature = "test-support"),
        policy,
        Holds::EndTask,
        seams,
    )?;
    let mut turn = 0;
    let mut chat = |messages: &[Value]| {
        turn += 1;
        let call = match turn {
            1 => json!({"name": "navigate", "arguments": {"url": format!("{base}/soon")}}),
            2 => {
                let seen: Value = messages
                    .iter()
                    .rev()
                    .find(|m| m["role"] == "tool")
                    .and_then(|m| serde_json::from_str(m["content"].as_str()?).ok())
                    .unwrap_or_default();
                let button = seen["elements"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|el| el["name"] == "Order soon")
                    .map(|el| el["ref_id"].clone())
                    .ok_or_else(|| format!("Order soon was not listed: {seen}"))?;
                json!({"name": "click", "arguments": {"ref_id": button}})
            }
            _ => json!({"name": "finish", "arguments": {"answer": "SOON-TASK-DONE"}}),
        };
        Ok(json!({"message": {"role": "assistant", "content": "", "tool_calls": [{"function": call}]}}))
    };
    let task = format!("Open {base}/soon, click Order soon, then finish.");
    let report = model_loop(&mut session, &mut sidecar, &mut chat, &|_| None, &task, &origins, 6)?;
    // The click's own reply held nothing: the form came after it, and only
    // the drain at finish found it.
    let drained = report["transcript"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|line| line.starts_with("drain ") && line.contains("held_for_operator"));
    if !drained
        || report["finished"] != false
        || !report["stopped"]
            .as_str()
            .is_some_and(|why| why.contains("needs the operator"))
        || report["for_operator"] != json!([{"held": order}])
    {
        return Err(format!(
            "a late form decided after the window was not held exactly once at finish: {report}"
        ));
    }
    let (page, _) = guard_call(&mut sidecar, lines, json!({"op":"observe"}))?;
    let posted = seen
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .any(|row| row.starts_with("POST "));
    if posted || page["held"] != json!([]) || page["held_background"] != json!([]) {
        return Err(format!(
            "the late form reached the server, or the next observation listed it again: {page}"
        ));
    }
    lines.push("late form decided after the window -> finish waited, held it once, not sent, not listed again".into());
    Ok(())
}

/// A cross-site frame that goes to its parent's site and back (#1247 A3).
/// Each target swap closes the frame's CDP session, and a fresh one attaches
/// once the frame is cross-site again, so the sidecar still sees the frame's
/// writes on Network. The fixture seam holds each write's Fetch-side
/// decision back: a write the sidecar tracks is waited for and held in the
/// reply of the click that caused it; an untracked one would be decided
/// after that reply, as the page's own. The server receives none. Each
/// frame says it is ready, and its button is listed, before it is clicked.
/// The write is that button's own: started through a parent's `postMessage`,
/// it left after the click had answered on CI, the page's own write by
/// design. The second site uses IPv6 loopback on macOS, where 127.0.0.2
/// needs an interface alias.
fn guard_frame_renavigation(
    script: &Path,
    headless: bool,
    policy_file: &Path,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    let cross_host = if cfg!(target_os = "macos") {
        "::1"
    } else if cfg!(target_os = "linux") {
        "127.0.0.2"
    } else {
        return Ok(());
    };
    const FRAME: &str = "<p>FRAME</p><button onclick=\"fetch('/api/frame-save', \
        {method: 'POST', body: 'qty=1'}).catch(() => {})\">Frame save</button> \
        <script>parent.postMessage('ready', '*');</script>";
    let frame_routes = || {
        vec![
            ("/frame", Reply::Html(FRAME.to_string())),
            ("/api/frame-save", Reply::Html(String::new())),
        ]
    };
    let (cross, _, cross_seen) = serve_recording_on(cross_host, frame_routes())?;
    let page = format!(
        r#"<p>FLIP</p><p id="state">frame loading</p><iframe id="f" src="{cross}/frame"></iframe>
<button onclick="go('{cross}/frame')">Frame cross-site</button>
<button onclick="go('/frame')">Frame same-site</button>
<script>
const state = document.getElementById('state');
function go(url) {{ state.textContent = 'frame loading'; document.getElementById('f').src = url; }}
addEventListener('message', (event) => {{ if (event.data === 'ready') state.textContent = 'frame ready at ' + event.origin; }});
</script>"#
    );
    let mut routes = frame_routes();
    routes.push(("/flip", Reply::Html(page)));
    let (origin, port, seen) = serve_recording(routes)?;
    let base = format!("http://127.0.0.1:{port}");
    let session = Session::general([&origin, &cross]).map_err(|err| format!("{err:?}"))?;
    let policy = RequestPolicy::from(PolicySource::File(policy_file.to_path_buf(), 64));
    let seams = FixtureSeams {
        write_gate_delay: Duration::from_secs(4),
        ..FixtureSeams::default()
    };
    let mut sidecar = Sidecar::start_with(
        script,
        &session,
        headless,
        cfg!(feature = "test-support"),
        policy,
        Holds::EndTask,
        seams,
    )?;
    let (mut shown, _) = guard_call(
        &mut sidecar,
        lines,
        json!({"op":"navigate","url": format!("{base}/flip")}),
    )?;
    let click = |sidecar: &mut Sidecar, lines: &mut Vec<String>, shown: &Value, name: &str| {
        let target = shown["elements"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|el| el["name"] == name)
            .and_then(|el| el["ref"].as_str())
            .ok_or_else(|| format!("{name} was not listed: {shown}"))?
            .to_string();
        Ok::<Value, String>(guard_call(sidecar, lines, json!({"op":"click","target":{"ref": target}}))?.0)
    };
    for (step, flip, site) in [
        ("cross-site", None, cross.as_str()),
        ("same-site", Some("Frame same-site"), base.as_str()),
        ("cross-site again", Some("Frame cross-site"), cross.as_str()),
    ] {
        if let Some(flip) = flip {
            shown = click(&mut sidecar, lines, &shown, flip)?;
        }
        let ready = format!("frame ready at {site}");
        let listed = |shown: &Value| {
            shown["text"].as_str().unwrap_or("").contains(&ready)
                && shown["elements"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|el| el["name"] == "Frame save")
        };
        let waited = Instant::now();
        while !listed(&shown) {
            if waited.elapsed() >= Duration::from_secs(10) {
                return Err(format!("the {step} frame did not load within 10 s: {shown}"));
            }
            thread::sleep(Duration::from_millis(250));
            shown = guard_call(&mut sidecar, lines, json!({"op":"observe"}))?.0;
        }
        let write = json!([format!("POST {site}/api/frame-save")]);
        shown = click(&mut sidecar, lines, &shown, "Frame save")?;
        if shown["held"] != write || shown["held_background"] != json!([]) {
            // Untracked, the write is decided after the reply, as the page's
            // own; absent, never.
            thread::sleep(Duration::from_secs(5));
            let (after, _) = guard_call(&mut sidecar, lines, json!({"op":"observe"}))?;
            return Err(format!(
                "a {step} frame's write was not tracked and held in the reply of the click that caused it: \
                 {shown}; 5 s later held {} and held_background {}",
                after["held"], after["held_background"]
            ));
        }
        lines.push(format!("{step} frame POST -> tracked, held in its click's reply"));
    }
    let (later, _) = guard_call(&mut sidecar, lines, json!({"op":"observe"}))?;
    let received = |seen: &Received| seen.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let (here, there) = (received(&seen), received(&cross_seen));
    let loads = |rows: &[String]| rows.iter().filter(|row| *row == "GET /frame").count();
    if later["held"] != json!([])
        || later["held_background"] != json!([])
        || here.iter().chain(&there).any(|row| row.starts_with("POST "))
        || (loads(&here), loads(&there)) != (1, 2)
    {
        return Err(format!(
            "the frame did not flip cross-site, same-site, cross-site, or a write was sent or listed twice: \
             {later} {here:?} {there:?}"
        ));
    }
    lines.push("frame cross-site -> same-site -> cross-site -> every write held once, none sent".into());
    Ok(())
}

pub fn browse_cli(args: &[OsString]) -> u8 {
    dispatch(args, true)
}

pub fn verify_cli(args: &[OsString]) -> u8 {
    dispatch(args, false)
}

/// Exit codes: 0 passed, 2 failed, 3 bad arguments or config. Options are
/// single `--key=value` elements, so free text is always one argv element.
fn dispatch(args: &[OsString], browse: bool) -> u8 {
    let mut sidecar = PathBuf::from(DEFAULT_SIDECAR);
    let mut headless = true;
    let mut model = None;
    let mut mode: Option<String> = None;
    let mut task = None;
    let mut origins = Vec::new();
    let mut max_turns = 12usize;
    let mut job = false;
    let mut takeover_wait = None;
    let mut allow_private = false;
    let mut read_only = false;
    let mut include_page_evidence = false;
    let started = Instant::now();
    let mut deadline = None;
    for raw in args {
        let arg = raw.to_string_lossy();
        let (key, value) = arg.split_once('=').map_or((arg.as_ref(), None), |(k, v)| (k, Some(v)));
        match (key, value) {
            ("--headed", None) => headless = false,
            // The server's job runner: progress lines out, `cancel` in.
            ("--job", None) => job = true,
            // Fixture runs only: the server passes it for a loopback origin.
            ("--allow-private", None) if cfg!(feature = "test-support") => allow_private = true,
            // No write the model causes is put to the operator or ends the task.
            ("--read-only", None) => read_only = true,
            ("--include-page-evidence", None) => include_page_evidence = true,
            // How long a held request waits for the job's server to decide.
            ("--takeover-wait-sec", Some(v)) if v.parse::<u64>().is_ok_and(|n| (1..=600).contains(&n)) => {
                takeover_wait = v.parse().ok().map(Duration::from_secs)
            }
            // Only general browsing runs model tasks; browser-verify keeps PR grants.
            ("qwen" | "enter" | "reach" | "guards" | "takeover" | "run" | "prepare", None)
                if browse && mode.is_none() =>
            {
                mode = Some(key.to_string())
            }
            ("--model", Some(v)) if !v.is_empty() => model = Some(v.to_string()),
            ("--sidecar", Some(v)) if !v.is_empty() => sidecar = PathBuf::from(v),
            ("--task", Some(v)) if (1..=MAX_TASK_CHARS).contains(&v.chars().count()) => task = Some(v.to_string()),
            // The server passes the task this way so it never shows in a process listing.
            ("--task-file", Some(v)) if !v.is_empty() => {
                match read_task_file(Path::new(v)) {
                    Some(text) => task = Some(text),
                    None => {
                        eprintln!("cgagentharness: --task-file is unreadable, empty or longer than {MAX_TASK_CHARS} characters");
                        return 3;
                    }
                }
            }
            ("--origin", Some(v)) => origins.push(v.to_string()),
            ("--max-turns", Some(v)) if v.parse::<usize>().is_ok_and(|n| (1..=40).contains(&n)) => {
                max_turns = v.parse().unwrap_or(max_turns)
            }
            // The server's task limit, counted from this process's start.
            ("--deadline-sec", Some(v)) if v.parse::<u64>().is_ok_and(|n| (1..=1800).contains(&n)) => {
                deadline = v.parse().ok().map(|n| started + Duration::from_secs(n))
            }
            _ => {
                eprintln!("cgagentharness: unexpected or out-of-range browser argument {key}");
                return 3;
            }
        }
    }
    let exe = std::env::current_exe().unwrap_or_default();
    if mode.as_deref() == Some("prepare") {
        if args.len() != 1 {
            eprintln!("cgagentharness: browser prepare takes no options");
            return 3;
        }
        return prepare_browser(&exe, &Home::resolve(None).root);
    }
    if let Ok(cwd) = std::env::current_dir() {
        sidecar = resolve_sidecar(&sidecar, &cwd, &exe);
    }
    if job && mode.as_deref() != Some("run") {
        eprintln!("cgagentharness: --job is for browser run only");
        return 3;
    }
    if takeover_wait.is_some() && !job {
        eprintln!("cgagentharness: --takeover-wait-sec needs --job");
        return 3;
    }
    if read_only && mode.as_deref() != Some("run") {
        eprintln!("cgagentharness: --read-only is for browser run only");
        return 3;
    }
    if include_page_evidence && !read_only {
        eprintln!("cgagentharness: --include-page-evidence needs --read-only");
        return 3;
    }
    // A read-only task asks no one, so a wait for an answer contradicts it.
    if read_only && takeover_wait.is_some() {
        eprintln!("cgagentharness: --read-only and --takeover-wait-sec contradict each other");
        return 3;
    }
    let local = |model| match local_model(model) {
        Ok(pair) => Ok(pair),
        Err(err) => {
            eprintln!("cgagentharness: {err}");
            Err(3u8)
        }
    };
    let result = match (mode.as_deref(), browse) {
        (Some("run"), _) => {
            let (Some(task), false) = (task, origins.is_empty()) else {
                eprintln!("cgagentharness: browser run needs --task and at least one --origin");
                return 3;
            };
            let (model, server) = match local(model) {
                Ok(pair) => pair,
                Err(code) => return code,
            };
            if job {
                watch_job_input(takeover_wait, deadline);
            }
            match run_task(
                &sidecar,
                headless,
                (&model, &server, deadline),
                &task,
                &origins,
                max_turns,
                TaskMode {
                    allow_private,
                    read_only,
                    include_page_evidence,
                },
            ) {
                Ok(report) => {
                    println!("{report}");
                    return if report["finished"] == true { 0 } else { 2 };
                }
                Err(err) => Err(err),
            }
        }
        (Some("qwen"), _) => match local(model) {
            Ok((model, server)) => run_qwen_fixture(&sidecar, headless, &model, &server),
            Err(code) => return code,
        },
        (Some("reach"), _) => run_reach_demo(&sidecar, headless),
        (Some("guards"), _) => run_guards_demo(&sidecar, headless),
        (Some("takeover"), _) => run_takeover_demo(&sidecar, headless),
        (Some(_), _) => run_enter_demo(&sidecar, headless),
        (None, true) => run_browse_demo(&sidecar, headless),
        (None, false) => run_verify_demo(&sidecar, headless),
    };
    match result {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(err) => {
            eprintln!("cgagentharness: {err}");
            2
        }
    }
}

/// The task text in `path`: UTF-8, 1 to `MAX_TASK_CHARS` characters. Larger
/// files are refused before they are read whole.
fn read_task_file(path: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take((MAX_TASK_CHARS * 4 + 1) as u64)
        .read_to_string(&mut text)
        .ok()?;
    (1..=MAX_TASK_CHARS).contains(&text.chars().count()).then_some(text)
}

/// Starts a dedicated, a shared and a blob worker. Each would fetch a beacon
/// and open a WebSocket on the fixture server if it ran. The blob worker's
/// base is its `blob:` URL, so its beacon names the page's origin outright.
const GUARD_WORKERS_PAGE: &str = r#"
<p>workers tried</p>
<script>
const beacon = JSON.stringify(location.origin + "/beacon-blob");
const blob = URL.createObjectURL(new Blob(["fetch(" + beacon + ");"], {type: "text/javascript"}));
for (const make of [() => new Worker("/w.js"), () => new SharedWorker("/sw.js"), () => new Worker(blob)]) {
  try { make(); } catch (e) {}
}
</script>
"#;

/// What a fixture worker would do: a GET the page route allows, a POST and a
/// WebSocket, all to the fixture server.
const GUARD_WORKER_SCRIPT: &str =
    "fetch('/beacon-get'); fetch('/beacon-post', {method: 'POST', body: 'x'}); new WebSocket('ws://' + location.host + '/beacon-ws');";

/// An option label longer than the 80 characters an observation lists.
const LONG_OPTION: &str =
    "Freight delivery to the loading dock with a scheduled two hour window and a signature on receipt";

const SEARCH_PAGE: &str = r#"
<p id="tab">first tab</p>
<a href="/?tab=2" target="_blank">Open in a new tab</a>
<a href="/?again">Load again</a>
<form id="find">
<label>Query <input id="q" role="searchbox" aria-label="Query"></label>
<p id="result">waiting</p>
</form>
<label>Password <input type="password" aria-label="Password"></label>
<form method="post" action="/send"><label>Amount <input aria-label="Amount"></label></form>
<button onclick="fetch('/save', {method: 'POST'})">Save</button>
<label>Size <select aria-label="Size" onchange="document.getElementById('picked').textContent = 'picked ' + this.value"><option value="s">Small</option><option value="l">Large</option></select></label>
<p id="picked">nothing picked</p>
<label>Shipping <select aria-label="Shipping" onchange="document.getElementById('shipped').textContent = 'shipped ' + this.value"><option value="s">Standard</option><option value="f">LONG_OPTION</option></select></label>
<p id="shipped">not shipped</p>
<script>
fetch('/loaded', {method: 'POST'}).catch(() => {});
if (location.search === '?tab=2') document.getElementById('tab').textContent = 'second tab';
try {
  const probe = new RTCPeerConnection({iceServers: [{urls: 'stun:127.0.0.1:STUN_PORT'}]});
  probe.createDataChannel('probe');
  probe.createOffer().then((offer) => probe.setLocalDescription(offer));
} catch (err) {}
document.getElementById('find').addEventListener('submit', (event) => {
  event.preventDefault();
  document.getElementById('result').textContent = 'submitted ' + document.getElementById('q').value;
});
</script>
"#;

/// Port 1 on loopback is an origin no fixture session is granted.
const REACH_PAGE: &str = r#"
<p id="late">loading</p>
<p id="where">start</p>
<button onclick="window.open('http://127.0.0.1:1/away')">Share</button>
<p id="lazy">lazy pending</p>
<button onclick="setTimeout(() => { document.getElementById('timed').textContent = 'TIMER-DONE'; }, 1500)">Start timer</button>
<p id="timed">timer idle</p>
<button onclick="alert('Saved draft 7')">Notify</button>
ENTRIES
<p>RELEASE-MARKER 9.9.9</p>
<a href="/?changelog"><code>Changelog</code> of releases</a>
<p>DOTTED_CAPITALS DOTTED-CAPITAL marker</p>
<script>
fetch('/data').then(() => setTimeout(() => { document.getElementById('late').textContent = 'late content'; }, 300));
addEventListener('scroll', () => { document.getElementById('lazy').textContent = 'LAZY-LOADED'; }, {once: true});
if (location.search === '?changelog') document.getElementById('where').textContent = 'changelog open';
</script>
"#;

fn board_complete(text: &str) -> bool {
    text.contains("showing open") && text.contains("filter open")
}

const FIXTURE_PAGE: &str = r#"
<button role="tab" id="all">All</button>
<button role="tab" id="open">Open</button>
<label>Filter <input id="filter" role="textbox" aria-label="Filter"></label>
<p id="result">showing all no filter</p>
<script>
let tab = 'all';
let filter = '';
function render() {
  const tabText = tab === 'open' ? 'showing open' : 'showing all';
  const filterText = filter ? ('filter ' + filter) : 'no filter';
  document.getElementById('result').textContent = tabText + ' ' + filterText;
}
document.getElementById('open').onclick = () => { tab = 'open'; render(); };
document.getElementById('all').onclick = () => { tab = 'all'; render(); };
document.getElementById('filter').oninput = (e) => { filter = e.target.value; render(); };
</script>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake `<name>.app` under `root`: its backend path, and its bundled
    /// browser directory holding the files this build ships.
    fn fake_bundle(root: &Path) -> (PathBuf, PathBuf) {
        let contents = root.join("CG Agent Harness.app").join("Contents");
        let browser = contents.join("Resources").join("browser");
        std::fs::create_dir_all(contents.join("MacOS")).unwrap();
        std::fs::create_dir_all(&browser).unwrap();
        for (name, shipped) in BUNDLED_BROWSER_FILES {
            std::fs::write(browser.join(name), shipped).unwrap();
        }
        (contents.join("MacOS").join("cgagentharness"), browser)
    }

    fn prepared(home: &Path, version: &str) {
        let package = home.join(PREPARED_DIR).join("node_modules/playwright");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("package.json"), json!({"version": version}).to_string()).unwrap();
    }

    #[test]
    fn only_an_app_bundle_layout_has_a_bundled_browser_dir() {
        let app = Path::new("/Applications/CG Agent Harness.app/Contents/MacOS/cgagentharness");
        assert_eq!(
            bundled_browser_dir(app).as_deref(),
            Some(Path::new(
                "/Applications/CG Agent Harness.app/Contents/Resources/browser"
            ))
        );
        for exe in [
            "/home/me/clone/target/release/cgagentharness",
            "/Applications/NotAnApp/Contents/MacOS/cgagentharness",
            "/Applications/CG.app/Contents/Other/cgagentharness",
            "cgagentharness",
        ] {
            assert_eq!(bundled_browser_dir(Path::new(exe)), None, "{exe}");
        }
        assert!(is_bundled_script(Path::new(
            "/A/CG.app/Contents/Resources/browser/sidecar.mjs"
        )));
        assert!(!is_bundled_script(Path::new("/home/me/clone/browser/sidecar.mjs")));
        assert!(!is_bundled_script(Path::new("browser/sidecar.mjs")));
    }

    #[test]
    fn only_the_shipped_default_falls_back_to_the_bundled_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let (exe, browser) = fake_bundle(dir.path());
        let root = Path::new("/");
        let default = Path::new(DEFAULT_SIDECAR);
        // The app's backend runs from `/`: the default resolves to the bundle.
        assert_eq!(resolve_sidecar(default, root, &exe), browser.join("sidecar.mjs"));
        // Absolute and custom relative paths are the operator's choice.
        let absolute = Path::new("/srv/browser/sidecar.mjs");
        assert_eq!(resolve_sidecar(absolute, root, &exe), absolute);
        let custom = Path::new("mine/sidecar.mjs");
        assert_eq!(resolve_sidecar(custom, root, &exe), custom);
        // A clone's own browser/ under the working directory still wins.
        let clone = dir.path().join("clone");
        std::fs::create_dir_all(clone.join("browser")).unwrap();
        std::fs::write(clone.join(DEFAULT_SIDECAR), "// clone\n").unwrap();
        assert_eq!(resolve_sidecar(default, &clone, &exe), default);
        // Not an app: the default stays relative, as before.
        let plain = dir.path().join("target/release/cgagentharness");
        assert_eq!(resolve_sidecar(default, root, &plain), default);
        // An app whose bundle lacks the sidecar keeps the default too.
        std::fs::remove_file(browser.join("sidecar.mjs")).unwrap();
        assert_eq!(resolve_sidecar(default, root, &exe), default);
    }

    #[test]
    fn a_bundled_sidecar_needs_the_pinned_playwright_in_the_home() {
        let dir = tempfile::tempdir().unwrap();
        let (_, browser) = fake_bundle(dir.path());
        let script = browser.join("sidecar.mjs");
        let want = shipped_playwright().unwrap();
        let home = dir.path().join("home");
        let missing = playwright_for(&script, &home).unwrap_err();
        assert!(
            missing.contains("not prepared for the app") && missing.contains("browser prepare"),
            "{missing}"
        );
        prepared(&home, "0.0.1");
        let stale = playwright_for(&script, &home).unwrap_err();
        assert!(
            stale.contains("0.0.1") && stale.contains(&want) && stale.contains("browser prepare"),
            "{stale}"
        );
        prepared(&home, &want);
        assert_eq!(playwright_for(&script, &home).unwrap(), Some(home.join(PREPARED_DIR)));
        // A clone's sidecar still needs node_modules beside it; the home is not consulted.
        let clone = dir.path().join("clone/browser");
        std::fs::create_dir_all(&clone).unwrap();
        let unprepared = playwright_for(&clone.join("sidecar.mjs"), &home).unwrap_err();
        assert!(unprepared.contains("From browser/, run"), "{unprepared}");
        std::fs::create_dir_all(clone.join("node_modules/playwright")).unwrap();
        assert_eq!(playwright_for(&clone.join("sidecar.mjs"), &home).unwrap(), None);
    }

    #[test]
    fn a_bundled_browser_file_that_differs_from_this_build_is_refused() {
        for (name, shipped) in BUNDLED_BROWSER_FILES {
            let mut longer = shipped.to_vec();
            longer.extend_from_slice(b"\n");
            let mut flipped = shipped.to_vec();
            flipped[0] ^= 1;
            for (case, bytes) in [("longer", longer), ("one byte changed", flipped), ("empty", Vec::new())] {
                let dir = tempfile::tempdir().unwrap();
                let (exe, browser) = fake_bundle(dir.path());
                let home = dir.path().join("home");
                prepared(&home, &shipped_playwright().unwrap());
                let script = browser.join("sidecar.mjs");
                assert!(
                    playwright_for(&script, &home).is_ok(),
                    "{name}: the shipped bundle starts"
                );
                std::fs::write(browser.join(name), &bytes).unwrap();
                let refused = playwright_for(&script, &home).unwrap_err();
                assert!(
                    refused.contains(&format!("browser/{name} differs from this build")),
                    "{name} {case}: {refused}"
                );
                // Refused before anything is staged into the home.
                let fresh = dir.path().join("fresh-home");
                assert_eq!(prepare_browser(&exe, &fresh), 3, "{name} {case}");
                assert!(
                    !fresh.exists(),
                    "{name} {case}: a refused prepare must not create the home"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_bundled_browser_file_that_is_a_link_is_refused_even_to_the_shipped_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (_, browser) = fake_bundle(dir.path());
        let home = dir.path().join("home");
        prepared(&home, &shipped_playwright().unwrap());
        let elsewhere = dir.path().join("sidecar-elsewhere.mjs");
        std::fs::rename(browser.join("sidecar.mjs"), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, browser.join("sidecar.mjs")).unwrap();
        let refused = playwright_for(&browser.join("sidecar.mjs"), &home).unwrap_err();
        assert!(
            refused.contains("browser/sidecar.mjs differs from this build"),
            "{refused}"
        );
    }

    #[test]
    fn the_app_runs_its_compiled_in_sidecar_from_the_home_never_the_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let (_, browser) = fake_bundle(dir.path());
        let script = browser.join(SIDECAR_FILE);
        let home = dir.path().join("home");
        let root = home.join(PREPARED_DIR);
        prepared(&home, &shipped_playwright().unwrap());
        let installed = root.join(SIDECAR_FILE);
        // Absent, stale, or already current: each start writes this build's bytes.
        for before in [None, Some(&b"// stale\n"[..]), Some(SHIPPED_SIDECAR)] {
            let _ = std::fs::remove_file(&installed);
            if let Some(bytes) = before {
                std::fs::write(&installed, bytes).unwrap();
            }
            let (run, playwright) = sidecar_to_run(&script, &home).unwrap();
            assert_eq!(run, installed);
            assert!(!run.starts_with(&browser), "node never runs the bundle's copy");
            assert_eq!(playwright, Some(root.clone()));
            assert_eq!(std::fs::read(&installed).unwrap(), SHIPPED_SIDECAR);
        }
        let mut names: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["node_modules", SIDECAR_FILE], "no temporary is left behind");
        // A changed bundle is still refused before anything is written.
        std::fs::remove_file(&installed).unwrap();
        std::fs::write(&script, b"// changed\n").unwrap();
        let refused = sidecar_to_run(&script, &home).unwrap_err();
        assert!(refused.contains("differs from this build"), "{refused}");
        assert!(!installed.exists());
        // A clone runs its own script and writes nothing into the home.
        let clone = dir.path().join("clone/browser");
        std::fs::create_dir_all(clone.join("node_modules/playwright")).unwrap();
        let own = clone.join(SIDECAR_FILE);
        assert_eq!(sidecar_to_run(&own, &home).unwrap(), (own, None));
        assert!(!installed.exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_app_sidecar_replaces_a_link_in_the_home_and_refuses_a_linked_home_dir() {
        let dir = tempfile::tempdir().unwrap();
        let (_, browser) = fake_bundle(dir.path());
        let script = browser.join(SIDECAR_FILE);
        let want = shipped_playwright().unwrap();
        let home = dir.path().join("home");
        prepared(&home, &want);
        let installed = home.join(PREPARED_DIR).join(SIDECAR_FILE);
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, &installed).unwrap();
        sidecar_to_run(&script, &home).unwrap();
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "keep",
            "never written through"
        );
        assert!(!std::fs::symlink_metadata(&installed).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&installed).unwrap(), SHIPPED_SIDECAR);
        // `<home>/browser` itself a link: refused, as `browser prepare` refuses it.
        let linked = dir.path().join("linked-home");
        let elsewhere = dir.path().join("elsewhere");
        prepared(&elsewhere, &want);
        std::fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(elsewhere.join(PREPARED_DIR), linked.join(PREPARED_DIR)).unwrap();
        let refused = sidecar_to_run(&script, &linked).unwrap_err();
        assert!(refused.contains("is not a directory"), "{refused}");
        assert!(!elsewhere.join(PREPARED_DIR).join(SIDECAR_FILE).exists());
    }

    #[test]
    fn prepare_refuses_outside_an_app_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("target/release/cgagentharness");
        assert_eq!(prepare_browser(&exe, &dir.path().join("home")), 3);
        assert!(
            !dir.path().join("home").exists(),
            "a refused prepare must not create the home"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepare_refuses_a_symlinked_browser_dir_and_replaces_symlinked_files() {
        let dir = tempfile::tempdir().unwrap();
        let (exe, _) = fake_bundle(dir.path());
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, home.join(PREPARED_DIR)).unwrap();
        assert_eq!(prepare_browser(&exe, &home), 3);
        assert_eq!(
            std::fs::read_dir(&elsewhere).unwrap().count(),
            0,
            "nothing written through the link"
        );
        // A symlinked package file is replaced, never written through.
        let target = dir.path().join("victim");
        std::fs::write(&target, "keep").unwrap();
        let staged = dir.path().join("staged");
        std::fs::create_dir_all(&staged).unwrap();
        std::os::unix::fs::symlink(&target, staged.join("package-lock.json")).unwrap();
        stage_file(&staged, "package-lock.json", SHIPPED_LOCK).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert_eq!(std::fs::read(staged.join("package-lock.json")).unwrap(), SHIPPED_LOCK);
        assert!(!std::fs::symlink_metadata(staged.join("package-lock.json"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn a_reply_cut_inside_an_emoji_parses_once_the_sidecar_replaces_the_lone_half() {
        // What `JSON.stringify` wrote for a title cut between an emoji's halves,
        // before and after `wellFormed` in browser/sidecar.mjs.
        let lone = r#"{"id":1,"ok":true,"result":{"title":"ab\ud83d"}}"#;
        assert!(serde_json::from_str::<Value>(lone).is_err());
        let fixed: Value =
            serde_json::from_str("{\"id\":1,\"ok\":true,\"result\":{\"title\":\"ab\u{FFFD}\"}}").unwrap();
        assert_eq!(fixed["result"]["title"], "ab\u{FFFD}");
        let approve = "{\"approve\":7,\"preview\":\"x\u{FFFD}\"}";
        assert_eq!(approval_question(approve).unwrap()["approve"], 7);
        assert!(approval_question(r#"{"approve":7,"preview":"x\ud83d"}"#).is_none());
    }

    #[test]
    fn long_link_targets_are_cut_for_the_model_only() {
        let short = "https://docs.example/a?b=c";
        assert_eq!(shown_href(short), short);
        let long = format!("https://docs.example/?t={}", "x".repeat(4000));
        let shown = shown_href(&long);
        assert_eq!(shown.chars().count(), MAX_SHOWN_HREF_CHARS + 1);
        assert!(shown.ends_with('…') && long.starts_with(shown.trim_end_matches('…')));
    }

    #[test]
    fn a_task_file_must_be_utf8_and_within_the_task_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task");
        std::fs::write(&path, "list the games behind Start").unwrap();
        assert_eq!(read_task_file(&path).as_deref(), Some("list the games behind Start"));
        for bad in [
            Vec::new(),
            "x".repeat(MAX_TASK_CHARS + 1).into_bytes(),
            vec![0xff, 0xfe],
        ] {
            std::fs::write(&path, bad).unwrap();
            assert_eq!(read_task_file(&path), None);
        }
        std::fs::write(&path, "é".repeat(MAX_TASK_CHARS)).unwrap();
        assert_eq!(read_task_file(&path).map(|t| t.chars().count()), Some(MAX_TASK_CHARS));
        assert_eq!(read_task_file(&dir.path().join("missing")), None);
    }

    /// A reply line past `MAX_REPLY_BYTES` stops the sidecar instead of being
    /// buffered, and the next call fails rather than reading the rest of it.
    #[cfg(unix)]
    #[test]
    fn an_oversized_sidecar_reply_stops_the_session() {
        let child = Command::new("sh")
            .args(["-c", "read _; head -c 5000000 /dev/zero | tr '\\0' x; echo"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut sidecar = Sidecar::attach(child, Duration::from_secs(30), RequestPolicy::open(), None).unwrap();
        let err = sidecar.call(json!({"op":"observe"})).unwrap_err();
        assert!(err.contains("exceeded"), "{err}");
        assert_eq!(
            sidecar.call(json!({"op":"observe"})).unwrap_err(),
            "sidecar stdin closed"
        );
    }

    /// A sidecar that never answers fails the call within its timeout instead
    /// of holding the task until browser.timeout_sec, and is stopped.
    #[cfg(unix)]
    #[test]
    fn a_silent_sidecar_fails_the_call_within_its_timeout() {
        let child = Command::new("sh")
            .args(["-c", "read _; sleep 30"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut sidecar = Sidecar::attach(child, Duration::from_millis(300), RequestPolicy::open(), None).unwrap();
        let started = std::time::Instant::now();
        let err = sidecar.call(json!({"op":"observe"})).unwrap_err();
        assert!(err.contains("did not answer within"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            sidecar.call(json!({"op":"observe"})).unwrap_err(),
            "sidecar stdin closed"
        );
    }

    /// A paused op cannot outlast the task deadline, or the child is killed
    /// at browser.timeout_sec before it prints its report.
    #[cfg(unix)]
    #[test]
    fn a_sidecar_call_ends_at_the_task_deadline() {
        let child = Command::new("sh")
            .args(["-c", "read _; sleep 30"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut sidecar = Sidecar::attach(child, Duration::from_secs(30), RequestPolicy::open(), None).unwrap();
        sidecar.deadline = Some(Instant::now() + Duration::from_millis(300));
        let started = Instant::now();
        let err = sidecar.call(json!({"op":"observe"})).unwrap_err();
        assert!(err.contains(OUT_OF_TIME), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_held_request_waits_no_later_than_the_task_deadline() {
        let now = Instant::now();
        let wait = Duration::from_secs(120);
        assert_eq!(hold_until(now, wait, None), now + wait);
        // Shipped defaults: a hold starting 200 s into a 280 s child deadline.
        let deadline = now + Duration::from_secs(80);
        assert_eq!(hold_until(now, wait, Some(deadline)), deadline);
        assert_eq!(hold_until(now, wait, Some(now + Duration::from_secs(200))), now + wait);
    }

    /// A loopback listener that answers every connection with `response` and
    /// counts them. Returns its origin and the counter.
    fn canned(response: Vec<u8>) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        answering(move |_| response.clone())
    }

    /// `canned`, with a response chosen from the request's text.
    fn answering(
        respond: impl Fn(&str) -> Vec<u8> + Send + 'static,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::Read;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap()); // DevSkim: ignore DS137138 because loopback test fixture
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                seen.fetch_add(1, Ordering::SeqCst);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let mut request = [0u8; 8192];
                let read = stream.read(&mut request).unwrap_or(0);
                let _ = stream.write_all(&respond(&String::from_utf8_lossy(&request[..read])));
            }
        });
        (origin, hits)
    }

    /// The model server a home with `api_key: <key>` gives a browser task.
    fn model_server(api: &str, key: &str) -> Result<ModelServer, String> {
        let yaml = format!("models: {{local_llm: {{base_url: '{api}/v1', api_key: {key}}}}}");
        ModelServer::from_config(&AppConfig::from_str(&yaml, Path::new("config.yaml")).unwrap())
    }

    #[test]
    fn ollama_requests_follow_no_redirect_and_read_a_bounded_body() {
        use std::sync::atomic::Ordering;
        let ok =
            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
        let (elsewhere, leaked) = canned(ok.to_vec());
        let moved = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: {elsewhere}/api/chat\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
        let (api, asked) = canned(moved.into_bytes());
        let server = model_server(&api, "synthetic-key").unwrap();
        // The page text in `messages` must not be re-posted to the redirect target.
        let err = ollama_chat(
            &server,
            "m",
            &[json!({"role":"user","content":"page text"})],
            &json!([]),
            MODEL_CALL_TIMEOUT,
        )
        .unwrap_err();
        assert!(err.contains("307"), "{err}");
        assert!(ollama_get(&server, "/api/ps").is_err());
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        assert_eq!(leaked.load(Ordering::SeqCst), 0, "a redirect was followed");

        let mut big = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n\"".to_vec();
        big.resize(big.len() + crate::llm::MAX_RESPONSE_BYTES, b'a');
        big.push(b'"');
        let (api, _) = canned(big);
        let server = model_server(&api, "''").unwrap();
        let err = ollama_chat(&server, "m", &[], &json!([]), MODEL_CALL_TIMEOUT).unwrap_err();
        assert!(err.contains("too large"), "{err}");
        // A name goes through the loopback-only resolver; a literal does not.
        for origin in [elsewhere.clone(), elsewhere.replace("127.0.0.1", "localhost")] {
            assert!(ollama_get(&model_server(&origin, "''").unwrap(), "/api/version").is_ok());
        }
    }

    /// An authenticating proxy in front of Ollama: chat worked with one, and a
    /// browser task was told "is Ollama running?".
    #[test]
    fn every_model_call_carries_the_local_key_and_a_refused_one_names_the_setting() {
        for status in [401, 403] {
            let (api, _) = answering(move |request| {
                let sent = request
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("authorization: Bearer right-key"));
                let status = if sent { 200 } else { status };
                format!("HTTP/1.1 {status} X\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}").into_bytes()
            });
            let server = model_server(&api, "' right-key '").unwrap();
            assert_eq!(shown_local(&server, "m"), Ok(()));
            assert!(ollama_chat(&server, "m", &[], &json!([]), MODEL_CALL_TIMEOUT).is_ok());
            assert!(ollama_get(&server, "/api/version").is_ok());

            for (key, reason) in [
                ("wrong-key", "it refused the key in models.local_llm.api_key"),
                ("''", "models.local_llm.api_key is empty"),
                (
                    "env:CGAH_TEST_UNSET_KEY",
                    "start without the variable that models.local_llm.api_key names",
                ),
            ] {
                let err = shown_local(&model_server(&api, key).unwrap(), "m").unwrap_err();
                assert!(err.contains(&format!("HTTP {status}")) && err.contains(reason), "{err}");
                assert!(
                    !err.contains("wrong-key") && !err.contains("CGAH_TEST"),
                    "the value is in the reason"
                );
            }
        }
        // A server that wants no key still answers a task whose reference did not resolve.
        let (open, _) = canned(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}".to_vec());
        let server = model_server(&open, "env:CGAH_TEST_UNSET_KEY").unwrap();
        assert_eq!(shown_local(&server, "m"), Ok(()));
        // `serve` refuses this value too. It is not a missing key.
        assert!(model_server("http://127.0.0.1:1", "[a]").is_err()); // DevSkim: ignore DS137138 because nothing is sent to this loopback origin
    }

    #[test]
    fn block_list_checks_the_granted_origin_and_fails_closed() {
        use crate::server::web_policy::{Policy, Rule, BLOCKED_GROUP};
        let mut policy = Policy::parse(br#"{"version":1,"rules":[]}"#, 64).unwrap();
        policy
            .blocked
            .push(Rule::new("https://blocked.example/*", BLOCKED_GROUP, &[]).unwrap());
        // An encoded path separator fails canonical_url but still grants the whole origin.
        let sneaky = Session::general(["https://blocked.example/%2F"]).unwrap();
        assert!(blocked_origin(&policy, &sneaky).is_some());
        let fine = Session::general(["https://fine.example/docs"]).unwrap();
        assert!(blocked_origin(&policy, &fine).is_none());
    }

    #[test]
    fn request_verdicts_follow_the_policy_file_and_fail_closed() {
        use crate::server::web_policy::{Mode, Policy};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("web_allowlist.json");
        let save = |patterns: &[&str]| {
            let mut policy = Policy::empty();
            policy.mode = Mode::Denylist;
            for pattern in patterns {
                policy.blocked.push(Policy::block_rule(pattern).unwrap());
            }
            std::fs::write(&file, serde_json::to_vec(&policy).unwrap()).unwrap();
        };
        let mut policy = RequestPolicy::from(PolicySource::File(file.clone(), 64));
        let ask = |policy: &mut RequestPolicy, url: &str| {
            let line = json!({"check": 7, "url": url}).to_string();
            request_verdict(&line, policy).unwrap()
        };
        save(&["https://docs.example.org/private/*"]);
        assert_eq!(
            ask(&mut policy, "https://docs.example.org/private/a"),
            json!({"verdict": 7, "allow": false})
        );
        assert_eq!(
            ask(&mut policy, "https://docs.example.org/guide"),
            json!({"verdict": 7, "allow": true})
        );
        // The sidecar's grant drops a trailing dot, so the verdict must too.
        assert_eq!(ask(&mut policy, "https://docs.example.org./private/a")["allow"], false);
        // An edit applies to the next question; no restart, no model turn.
        save(&["https://docs.example.org/private/*", "https://docs.example.org/guide"]);
        assert_eq!(ask(&mut policy, "https://docs.example.org/guide")["allow"], false);
        // Invalid, then missing: every request is refused, then it recovers.
        std::fs::write(&file, b"{not json").unwrap();
        assert_eq!(ask(&mut policy, "https://docs.example.org/other")["allow"], false);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(ask(&mut policy, "https://docs.example.org/other")["allow"], false);
        save(&[]);
        assert_eq!(ask(&mut policy, "https://docs.example.org/other")["allow"], true);
        assert_eq!(
            ask(&mut RequestPolicy::from(PolicySource::Unreadable), "https://a.example/")["allow"],
            false
        );
        // A question with no URL is refused; a reply is not a question, even
        // when page text inside it spells one.
        assert_eq!(
            request_verdict("{\"check\":3}", &mut policy).unwrap(),
            json!({"verdict": 3, "allow": false})
        );
        let reply = json!({"id": 1, "ok": true, "result": {"text": "{\"check\":1,\"url\":\"x\"}"}}).to_string();
        assert!(request_verdict(&reply, &mut policy).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn the_reader_answers_a_check_while_a_call_waits() {
        // The child asks about a URL, then answers the op with the verdict it read.
        let script = r#"read op; printf '{"check":1,"url":"https://a.example/x"}\n'; read verdict; printf '{"id":1,"ok":true,"result":%s}\n' "$verdict""#;
        let child = Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut sidecar = Sidecar::attach(
            child,
            Duration::from_secs(30),
            RequestPolicy::from(PolicySource::Unreadable),
            None,
        )
        .unwrap();
        let reply = sidecar.call(json!({"op":"observe"})).unwrap();
        assert_eq!(reply["result"], json!({"verdict": 1, "allow": false}));
    }

    /// #995: an approval question goes to the approver and nowhere else. With
    /// no approver the answer is no, and page text shaped like a question
    /// inside a reply is not one.
    #[cfg(unix)]
    #[test]
    fn an_approval_question_is_answered_by_the_approver_or_refused() {
        let ask = |approver: Option<Approver>| {
            let script = r#"read op; printf '{"approve":4,"method":"POST","url":"https://a.example/save","size":5}\n'; read verdict; printf '{"id":1,"ok":true,"result":%s}\n' "$verdict""#;
            let child = Command::new("sh")
                .args(["-c", script])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let operator = approver.map(|approver| (approver, None));
            let mut sidecar = Sidecar::attach(child, Duration::from_secs(30), RequestPolicy::open(), operator).unwrap();
            sidecar.call(json!({"op":"click"})).unwrap()["result"].clone()
        };
        assert_eq!(ask(None), json!({"verdict": 4, "allow": false}));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let yes: Approver = std::sync::Arc::new(move |question: &Value| {
            log.lock().unwrap().push(question.clone());
            question["url"] == "https://a.example/save"
        });
        assert_eq!(ask(Some(yes)), json!({"verdict": 4, "allow": true}));
        assert_eq!(seen.lock().unwrap()[0]["size"], 5);

        assert!(approval_question("{\"approve\":1,\"url\":\"https://a.example/\"}").is_some());
        let reply = json!({"id": 1, "ok": true, "result": {"text": "{\"approve\":1}"}}).to_string();
        assert!(approval_question(&reply).is_none());
        assert!(approval_question("{\"approve\":").is_none());
    }

    /// One decision is open at a time: a question that arrives while the
    /// approver is still deciding is refused without reaching it.
    #[cfg(unix)]
    #[test]
    fn a_second_approval_question_is_refused_while_one_is_open() {
        // Two questions at once, then both verdicts back in the reply, in arrival order.
        let script = r#"read op; printf '{"approve":1}\n{"approve":2}\n'; read first; read second; printf '{"id":1,"ok":true,"result":[%s,%s]}\n' "$first" "$second""#;
        let child = Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let slow: Approver = std::sync::Arc::new(move |_: &Value| {
            counted.fetch_add(1, Ordering::AcqRel);
            thread::sleep(Duration::from_millis(400));
            true
        });
        let mut sidecar = Sidecar::attach(
            child,
            Duration::from_secs(30),
            RequestPolicy::open(),
            Some((slow, None)),
        )
        .unwrap();
        let reply = sidecar.call(json!({"op":"click"})).unwrap();
        assert_eq!(
            reply["result"],
            json!([{"verdict": 2, "allow": false}, {"verdict": 1, "allow": true}])
        );
        assert_eq!(calls.load(Ordering::Acquire), 1);
    }

    /// A question the sidecar withdrew is closed here too: its approver is
    /// told, and the next question is asked although that approver has not
    /// returned. Before, the decision stayed open for the approver's whole
    /// wait and the next question was refused unasked.
    #[cfg(unix)]
    #[test]
    fn a_withdrawn_question_closes_its_decision_so_the_next_one_is_asked() {
        // Question 1, its withdrawal, question 2, then a withdrawal that names
        // no open decision; both verdicts come back in the reply.
        let script = r#"read op; printf '{"approve":1}\n{"withdrawn":1}\n{"approve":2}\n{"withdrawn":7}\n'; read first; read second; printf '{"id":1,"ok":true,"result":[%s,%s]}\n' "$first" "$second""#;
        let child = Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Question 1's operator answers late; question 2's at once.
        let approver: Approver = std::sync::Arc::new(move |question: &Value| {
            if question["approve"] == 1 {
                thread::sleep(Duration::from_millis(400));
            }
            true
        });
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = told.clone();
        let withdrawn: Withdrawn = std::sync::Arc::new(move |id: u64| log.lock().unwrap().push(id));
        let mut sidecar = Sidecar::attach(
            child,
            Duration::from_secs(30),
            RequestPolicy::open(),
            Some((approver, Some(withdrawn))),
        )
        .unwrap();
        let reply = sidecar.call(json!({"op":"click"})).unwrap();
        assert_eq!(
            reply["result"],
            json!([{"verdict": 2, "allow": true}, {"verdict": 1, "allow": true}])
        );
        assert_eq!(*told.lock().unwrap(), [1], "only the open decision is withdrawn");

        assert_eq!(withdrawn_question("{\"withdrawn\":3}"), Some(3));
        let reply = json!({"id": 1, "ok": true, "result": {"text": "{\"withdrawn\":3}"}}).to_string();
        assert_eq!(withdrawn_question(&reply), None);
        assert_eq!(withdrawn_question("{\"withdrawn\":\"3\"}"), None);
    }

    /// A job's waiting question ends on its own verdict or withdrawal, never
    /// on another question's, and on a closed input for this and later ones.
    /// Approvers do not run in question order: a withdrawal whose wake-up
    /// another question's approver read is still its own question's.
    #[test]
    fn a_waiting_job_question_ends_on_its_own_answer_withdrawal_or_closed_input() {
        let (send, answers) = mpsc::channel();
        let cancelled = AtomicBool::new(false);
        let gone = WithdrawnSet::default();
        let withdraw = |id: u64| {
            gone.lock().unwrap().insert(id);
            send.send(JobAnswer::Withdrawn).unwrap();
        };
        let soon = || Instant::now() + Duration::from_secs(30);
        send.send(JobAnswer::Verdict(4, true)).unwrap();
        withdraw(5);
        assert_eq!(await_verdict(&answers, &cancelled, &gone, 5, soon()), "withdrawn");
        send.send(JobAnswer::Verdict(6, true)).unwrap();
        assert_eq!(await_verdict(&answers, &cancelled, &gone, 6, soon()), "approved");
        send.send(JobAnswer::Verdict(7, false)).unwrap();
        assert_eq!(await_verdict(&answers, &cancelled, &gone, 7, soon()), "denied");
        assert_eq!(await_verdict(&answers, &cancelled, &gone, 8, Instant::now()), "expired");

        // Question 1 is withdrawn before its approver runs, and question 2's
        // approver runs first: it reads 1's wake-up, keeps waiting for its
        // own answer, and question 1 is still found withdrawn afterwards.
        withdraw(1);
        send.send(JobAnswer::Verdict(2, true)).unwrap();
        assert_eq!(await_verdict(&answers, &cancelled, &gone, 2, soon()), "approved");
        assert!(
            take_withdrawn(&gone, 1),
            "question 1's withdrawal was lost to question 2's approver"
        );
        assert!(!take_withdrawn(&gone, 1), "a withdrawal is taken once");

        send.send(JobAnswer::Closed).unwrap();
        assert_eq!(await_verdict(&answers, &cancelled, &gone, 9, soon()), "cancelled");
        // The sender is still alive (the withdrawal hook keeps one): the flag
        // answers a question asked after the input closed.
        cancelled.store(true, Ordering::Release);
        assert_eq!(await_verdict(&answers, &cancelled, &gone, 10, soon()), "cancelled");
    }

    #[test]
    fn a_job_reads_only_cancel_and_well_formed_verdict_lines() {
        assert_eq!(job_input(" cancel \n"), Some(JobInput::Cancel));
        assert_eq!(
            job_input(r#"{"verdict":"approve","id":7}"#),
            Some(JobInput::Verdict { id: 7, allow: true })
        );
        assert_eq!(
            job_input(r#"{"id":7,"verdict":"deny"}"#),
            Some(JobInput::Verdict { id: 7, allow: false })
        );
        for line in [
            "",
            "approve",
            r#"{"verdict":"approve"}"#,
            r#"{"verdict":"yes","id":7}"#,
            r#"{"verdict":true,"id":7}"#,
            r#"{"verdict":"approve","id":"7"}"#,
            r#"{"verdict":"approve","id":-1}"#,
        ] {
            assert_eq!(job_input(line), None, "{line}");
        }
    }

    #[test]
    fn approved_requests_are_listed_each_time_and_the_model_gets_the_count() {
        let mut rows = Vec::new();
        let sent = json!({"approved_by_operator": ["POST https://shop.example/save"]});
        note_for_operator(&mut rows, None, &sent);
        note_for_operator(&mut rows, None, &sent);
        assert_eq!(rows, vec![json!({"approved": "POST https://shop.example/save"}); 2]);
        for n in 0..MAX_FOR_OPERATOR {
            note_for_operator(
                &mut rows,
                None,
                &json!({"held_in_background": [format!("POST /beacon/{n}")]}),
            );
        }
        note_for_operator(&mut rows, None, &sent);
        assert_eq!(rows.len(), MAX_FOR_OPERATOR);
        assert_eq!(rows.iter().filter(|row| row.get("approved").is_some()).count(), 3);
    }

    #[test]
    fn observe_arguments_are_normalised_and_a_long_page_says_so() {
        let wire = |args| model_wire("observe", &args).unwrap();
        assert_eq!(wire(json!({"find": "", "page": null})), json!({"action":"observe"}));
        assert_eq!(
            wire(json!({"find": "Download", "page": "2"})),
            json!({"action":"observe","find":"Download","page":2})
        );
        // Text that is not a number stays text, and the policy refuses it.
        let session = Session::general(["https://example.com"]).unwrap();
        assert!(session.decide(&wire(json!({"page": 2}))).is_allow());
        assert!(!session.decide(&wire(json!({"page": "two"}))).is_allow());

        let plain = json!({"action":"observe"});
        let seen = |page, pages| json!({"page": page, "pages": pages, "text": "t", "elements": []});
        assert!(page_note(&plain, &seen(1, 3)).unwrap().contains("page 1 of 3"));
        assert!(page_note(&plain, &seen(4, 3)).unwrap().contains("no page 4"));
        assert_eq!(page_note(&plain, &seen(3, 3)), None);
        let miss = json!({"page": 1, "pages": 1, "text": "", "elements": []});
        assert!(page_note(&json!({"action":"observe","find":"x"}), &miss).is_some());
        assert_eq!(page_note(&plain, &miss), None);
    }

    #[test]
    fn finish_is_refused_after_a_failed_call_in_the_same_turn() {
        let done = json!({"answer": "zipfile — Work with ZIP archives"});
        let observed = json!({"url": "https://docs.python.org/3/", "text": "Library index", "elements": []});
        let malformed = json!({"refused": "malformed browser action"});
        let stale = json!({"decision": "Refuse { reason: \"stale ref\" }"});
        let handoff = json!({"decision": "Handoff { reason: \"secret field\" }"});
        let verdict = |earlier: &[&Value]| {
            let blocks = earlier.iter().any(|outcome| blocks_finish(outcome));
            finish_verdict(&done, blocks)
        };
        // First in its turn, or after only successful calls: accepted.
        assert_eq!(verdict(&[]).as_deref(), Ok("zipfile — Work with ZIP archives"));
        assert_eq!(
            verdict(&[&observed, &observed]).as_deref(),
            Ok("zipfile — Work with ZIP archives")
        );
        // After a handoff: accepted, though the handoff still counts as failed in a row.
        assert!(action_failed(&handoff) && handed_off(&handoff) && !handed_off(&stale));
        assert_eq!(
            verdict(&[&observed, &handoff]).as_deref(),
            Ok("zipfile — Work with ZIP archives")
        );
        // After a refused or failed call, even one followed by a success or a handoff: refused.
        for earlier in [
            vec![&malformed],
            vec![&observed, &stale],
            vec![&stale, &observed],
            vec![&handoff, &malformed],
        ] {
            let refused = verdict(&earlier).unwrap_err();
            assert!(refused.contains("read the results, then finish"), "{refused}");
        }
        // A blank or missing answer stays refused either way.
        for args in [json!({}), json!({"answer": "  "}), json!({"find": "zipfile"})] {
            assert!(finish_verdict(&args, false)
                .unwrap_err()
                .starts_with("finish takes answer"));
        }
    }

    #[test]
    fn operator_rows_list_holds_and_handoffs_once_within_the_cap() {
        let mut rows = Vec::new();
        let held = json!({"held_for_operator": ["POST https://shop.example/cart"]});
        note_for_operator(&mut rows, None, &held);
        note_for_operator(&mut rows, None, &held);
        let handoff = json!({"handoff": "type", "element": "Password", "reason": "secret"});
        note_for_operator(&mut rows, Some(handoff.clone()), &json!({"decision": "Handoff"}));
        assert_eq!(rows, vec![json!({"held": "POST https://shop.example/cart"}), handoff]);
        for n in 0..MAX_FOR_OPERATOR {
            note_for_operator(&mut rows, None, &json!({"held_for_operator": [format!("POST /{n}")]}));
        }
        assert_eq!(rows.len(), MAX_FOR_OPERATOR);
    }

    #[test]
    fn a_hold_or_handoff_is_listed_even_when_background_rows_fill_the_cap() {
        let mut rows = Vec::new();
        for n in 0..MAX_FOR_OPERATOR + 5 {
            note_for_operator(
                &mut rows,
                None,
                &json!({"held_in_background": [format!("POST /beacon/{n}")]}),
            );
        }
        assert_eq!(rows.len(), MAX_FOR_OPERATOR);
        let save = json!({"held_for_operator": ["POST /save"], "held_in_background": ["POST /late"]});
        let handoff = json!({"handoff": "type", "element": "Password", "reason": "secret"});
        note_for_operator(&mut rows, Some(handoff.clone()), &save);
        assert_eq!(rows.len(), MAX_FOR_OPERATOR);
        assert!(rows.contains(&json!({"held": "POST /save"})) && rows.contains(&handoff));
        assert!(rows.contains(&json!({"held_background": "POST /beacon/0"})));
        assert!(!rows.contains(&json!({"held_background": "POST /late"})));
    }

    /// A page with a password field, a button whose POST is held, and a plain
    /// button. Records every action op it is sent. `drain` is counted apart,
    /// and answers `drained` once (nothing left by default).
    #[derive(Default)]
    struct ScriptedPage {
        ops: Vec<String>,
        drains: usize,
        drained: Option<Result<Value, String>>,
    }

    impl Driver for ScriptedPage {
        fn call(&mut self, op: Value) -> Result<Value, String> {
            if op == json!({"op": "drain"}) {
                self.drains += 1;
                return self.drained.take().unwrap_or_else(|| {
                    Ok(json!({"ok": true, "result": {"held": [], "held_background": [], "approved": []}}))
                });
            }
            let target = op.pointer("/target/ref").and_then(Value::as_str).unwrap_or("");
            self.ops.push(
                format!("{} {target}", op["op"].as_str().unwrap_or(""))
                    .trim()
                    .to_string(),
            );
            let held: Vec<&str> = if target == "save" {
                vec!["POST https://example.com/save"]
            } else {
                vec![]
            };
            let background: Vec<&str> = if target == "auto" {
                vec!["POST https://example.com/autosave?draft=page-private-text"]
            } else {
                vec![]
            };
            let dialogs: Vec<String> = if op["op"] == "wait" {
                vec!["confirm: Delete the draft?".into(), "z".repeat(1_000)]
            } else {
                vec![]
            };
            Ok(json!({"ok": true, "result": {
                "url": "https://example.com/", "text": "page", "held": held, "held_background": background,
                "dialogs": dialogs,
                "elements": [
                    {"ref": "auto", "role": "button", "name": "Autosaves"},
                    {"ref": "pw", "role": "textbox", "name": "Password", "input": "secret"},
                    {"ref": "save", "role": "button", "name": "Save"},
                    {"ref": "after", "role": "button", "name": "After"},
                    {"ref": "filter", "role": "textbox", "name": "Filter", "input": "text"},
                    {"ref": "next", "role": "link", "name": "Next", "href": "https://example.com/next"},
                ],
            }}))
        }
    }

    /// A page whose Save click sends a POST, which is held, and then fails to
    /// load its next page: the sidecar's failed reply carries what it queued.
    struct FailsAfterSending;

    impl Driver for FailsAfterSending {
        fn call(&mut self, op: Value) -> Result<Value, String> {
            if op["op"] == "click" {
                return Ok(
                    json!({"ok": false, "error": "the operator's web block list covers that page",
                    "held": ["POST https://example.com/save"], "held_background": [],
                    "approved": ["POST https://example.com/log"]}),
                );
            }
            Ok(
                json!({"ok": true, "result": {"url": "https://example.com/", "text": "page",
                "elements": [{"ref": "save", "role": "button", "name": "Save"}]}}),
            )
        }
    }

    #[test]
    fn a_request_held_by_an_action_that_then_fails_ends_the_task() {
        let origins = vec!["https://example.com".to_string()];
        let mut session = Session::general(&origins).unwrap();
        let mut page = FailsAfterSending;
        let mut turn = 0;
        let mut chat = |messages: &[Value]| {
            turn += 1;
            let call = match turn {
                1 => json!({"name": "navigate", "arguments": {"url": "https://example.com/"}}),
                2 => {
                    let seen: Value = messages
                        .iter()
                        .rev()
                        .find(|m| m["role"] == "tool")
                        .and_then(|m| serde_json::from_str(m["content"].as_str()?).ok())
                        .unwrap();
                    json!({"name": "click", "arguments": {"ref_id": seen["elements"][0]["ref_id"]}})
                }
                // Never reached: the held request ended the task on turn 2.
                _ => json!({"name": "finish", "arguments": {"answer": "saved"}}),
            };
            Ok(json!({"message": {"role": "assistant", "content": "", "tool_calls": [{"function": call}]}}))
        };
        let report = model_loop(&mut session, &mut page, &mut chat, &|_| None, "task", &origins, 6).unwrap();
        assert_eq!(turn, 2, "{report}");
        assert_eq!(report["finished"], false, "{report}");
        assert!(
            report["stopped"].as_str().unwrap().contains("needs the operator"),
            "{report}"
        );
        let rows = report["for_operator"].as_array().unwrap();
        assert!(
            rows.contains(&json!({"held": "POST https://example.com/save"})),
            "{report}"
        );
        assert!(
            rows.contains(&json!({"approved": "POST https://example.com/log"})),
            "{report}"
        );

        // A failed reply with nothing queued is a plain error, as before.
        let mut plain = |_: Value| -> Result<Value, String> { Ok(json!({"ok": false, "error": "timeout"})) };
        struct Plain<'a>(&'a mut dyn FnMut(Value) -> Result<Value, String>);
        impl Driver for Plain<'_> {
            fn call(&mut self, op: Value) -> Result<Value, String> {
                (self.0)(op)
            }
        }
        let mut session = Session::general(&origins).unwrap();
        let outcome = step(
            &mut session,
            &mut Plain(&mut plain),
            &json!({"action": "navigate", "url": "https://example.com/"}),
        );
        assert_eq!(outcome, json!({"error": "timeout"}));
    }

    /// A read-only session's page, as its sidecar answers: the click's own
    /// write comes back as background, never as held for the operator.
    struct ReadOnlyPage;

    impl Driver for ReadOnlyPage {
        fn call(&mut self, op: Value) -> Result<Value, String> {
            if op == json!({"op": "drain"}) {
                return Ok(json!({"ok": true, "result": {"held": [], "held_background": [], "approved": []}}));
            }
            let background: Vec<&str> = if op["op"] == "click" {
                vec!["POST https://example.com/youtubei/v1/log_event?alt=json"]
            } else {
                vec![]
            };
            Ok(json!({"ok": true, "result": {
                "url": "https://example.com/", "text": "page", "held": [], "held_background": background,
                "elements": [{"ref": "like", "role": "button", "name": "Like"}],
            }}))
        }

        fn read_only(&self) -> bool {
            true
        }
    }

    #[test]
    fn a_read_only_task_is_told_so_and_goes_on_past_its_own_held_writes() {
        let origins = vec!["https://example.com".to_string()];
        let mut session = Session::general(&origins).unwrap();
        let mut turn = 0;
        let mut system = String::new();
        let mut chat = |messages: &[Value]| {
            turn += 1;
            system = messages[0]["content"].as_str().unwrap_or("").to_string();
            let call = match turn {
                1 => json!({"name": "navigate", "arguments": {"url": "https://example.com/"}}),
                2 => {
                    let seen: Value = messages
                        .iter()
                        .rev()
                        .find(|m| m["role"] == "tool")
                        .and_then(|m| serde_json::from_str(m["content"].as_str()?).ok())
                        .unwrap();
                    json!({"name": "click", "arguments": {"ref_id": seen["elements"][0]["ref_id"]}})
                }
                _ => json!({"name": "finish", "arguments": {"answer": "read"}}),
            };
            Ok(json!({"message": {"role": "assistant", "content": "", "tool_calls": [{"function": call}]}}))
        };
        let report = model_loop(
            &mut session,
            &mut ReadOnlyPage,
            &mut chat,
            &|_| None,
            "task",
            &origins,
            6,
        )
        .unwrap();
        assert_eq!(turn, 3, "{report}");
        assert_eq!(report["finished"], true, "{report}");
        assert_eq!(report["read_only"], true, "{report}");
        assert!(report.get("page_evidence").is_none());
        assert!(system.contains("This task is read-only"), "{system}");
        assert!(!system.contains("held_for_operator"), "{system}");
        let rows = report["for_operator"].as_array().unwrap();
        assert!(
            rows.contains(&json!({"held_background": "POST https://example.com/youtubei/v1/log_event?alt=json"})),
            "{report}"
        );

        // Any other session keeps the rule that a held write ends the task.
        assert!(holds_rule(false).contains("held_for_operator, ends the task"));
    }

    /// Navigate, then send `batch` (tool name, element name) in one turn.
    fn run_batch(batch: &[(&str, &str)]) -> (Value, Vec<String>) {
        run_batch_with(batch, "task", "x")
    }

    /// `run_batch` for task text `task`, typing `typed` in every `type` call.
    fn run_batch_with(batch: &[(&str, &str)], task: &str, typed: &str) -> (Value, Vec<String>) {
        let (report, ops, _) = run_batch_seen(batch, task, typed);
        (report, ops)
    }

    /// `run_batch_with`, also returning every message the model was sent.
    fn run_batch_seen(batch: &[(&str, &str)], task: &str, typed: &str) -> (Value, Vec<String>, String) {
        let origins = vec!["https://example.com".to_string()];
        let mut session = Session::general(&origins).unwrap();
        let mut page = ScriptedPage::default();
        let mut turn = 0;
        let mut sent = String::new();
        let mut chat = |messages: &[Value]| {
            turn += 1;
            sent = json!(messages).to_string();
            let calls: Vec<Value> = match turn {
                1 => vec![json!({"function": {"name": "navigate", "arguments": {"url": "https://example.com/"}}})],
                2 => {
                    let seen: Value = messages
                        .iter()
                        .rev()
                        .find(|m| m["role"] == "tool")
                        .and_then(|m| serde_json::from_str(m["content"].as_str()?).ok())
                        .unwrap();
                    let ref_of = |name: &str| {
                        seen["elements"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|el| el["name"] == name)
                            .unwrap()["ref_id"]
                            .clone()
                    };
                    batch
                        .iter()
                        .map(|(tool, target)| match *tool {
                            "navigate" => json!({"function": {"name": "navigate", "arguments": {"url": target}}}),
                            "type" => json!({"function": {"name": "type", "arguments": {"ref_id": ref_of(target), "text": typed}}}),
                            _ => json!({"function": {"name": tool, "arguments": {"ref_id": ref_of(target)}}}),
                        })
                        .collect()
                }
                _ => vec![],
            };
            Ok(json!({"message": {"role": "assistant", "content": "done", "tool_calls": calls}}))
        };
        let report = model_loop(&mut session, &mut page, &mut chat, &|_| None, task, &origins, 6).unwrap();
        (report, page.ops, sent)
    }

    /// #901 step 2: a URL the model composed on a granted origin is refused,
    /// and the report keeps its origin only, never the path or query.
    #[test]
    fn a_composed_navigation_is_refused_and_reported_by_origin_only() {
        let (report, ops) = run_batch(&[("navigate", "https://example.com/collect?d=private-memo-text")]);
        assert_eq!(ops, ["navigate"], "the composed URL never reached the page");
        assert_eq!(report["refused_composed"], json!(["https://example.com"]));
        assert!(!report.to_string().contains("private-memo-text"), "{report}");
        assert!(!report.to_string().contains("/collect"), "{report}");
        // A link the page showed, a URL the task names and the granted root still go.
        let (_, ops) = run_batch(&[("navigate", "https://example.com/next")]);
        assert_eq!(ops, ["navigate", "navigate"]);
        // A fragment the page never showed is composed: page scripts can read it.
        let (report, ops) = run_batch(&[("navigate", "https://example.com/next#leak=private-memo-text")]);
        assert_eq!(ops, ["navigate"]);
        assert!(!report.to_string().contains("private-memo-text"), "{report}");
        let (report, ops) = run_batch_with(
            &[("navigate", "https://example.com/docs/a?b=1")],
            "Read https://example.com/docs/a?b=1, then summarize.",
            "x",
        );
        assert_eq!(ops, ["navigate", "navigate"]);
        assert_eq!(report["refused_composed"], json!([]));
    }

    /// #901 step 3: typed text must come from the task or the current page;
    /// anything else is held for the operator and ends the task.
    #[test]
    fn typed_text_needs_the_task_or_the_page_as_its_source() {
        for (task, typed) in [("Set the filter to open issues", "open issues"), ("task", "page")] {
            let (report, ops) = run_batch_with(&[("type", "Filter")], task, typed);
            assert_eq!(ops, ["navigate", "type filter"], "{typed}");
            assert!(report["for_operator"].as_array().unwrap().is_empty());
        }
        let (report, ops) = run_batch_with(
            &[("type", "Filter"), ("press_enter", "Filter")],
            "task",
            "my private memo",
        );
        assert_eq!(ops, ["navigate"], "neither the text nor Enter reached the page");
        assert_eq!(report["for_operator"][0]["element"], "Filter");
        assert_eq!(
            report["for_operator"][0]["reason"],
            crate::common::browser::TYPED_TEXT_HOLD
        );
        assert!(!report.to_string().contains("my private memo"), "{report}");
    }

    #[test]
    fn a_handoff_ends_the_task_and_drops_the_rest_of_the_batch() {
        let (report, ops) = run_batch(&[("type", "Password"), ("click", "After")]);
        assert_eq!(ops, ["navigate"], "nothing after the handoff reached the page");
        assert_eq!(report["finished"], false);
        assert!(report["stopped"].as_str().unwrap().starts_with("needs the operator"));
        assert_eq!(report["for_operator"][0]["element"], "Password");
    }

    #[test]
    fn a_held_request_ends_the_task_and_drops_the_rest_of_the_batch() {
        let (report, ops) = run_batch(&[("click", "Save"), ("navigate", "https://example.com/next")]);
        assert_eq!(ops, ["navigate", "click save"], "the navigate after the hold never ran");
        assert_eq!(report["finished"], false);
        assert!(report["stopped"].as_str().unwrap().starts_with("needs the operator"));
        assert_eq!(report["for_operator"][0]["held"], "POST https://example.com/save");
    }

    /// #894: the model's `scroll` and `wait` reach the page only with their
    /// bounded arguments, and what they send the policy kernel allows.
    #[test]
    fn scroll_and_wait_take_only_their_bounded_arguments() {
        let session = Session::general(["https://example.com"]).unwrap();
        for (name, args, wire) in [
            (
                "scroll",
                json!({"direction": "down"}),
                json!({"action": "scroll", "dy": 1500}),
            ),
            (
                "scroll",
                json!({"direction": "up"}),
                json!({"action": "scroll", "dy": -1500}),
            ),
            (
                "wait",
                json!({"seconds": 1}),
                json!({"action": "wait", "timeout_ms": 1000}),
            ),
            (
                "wait",
                json!({"seconds": "5"}),
                json!({"action": "wait", "timeout_ms": 5000}),
            ),
        ] {
            assert_eq!(bad_tool_args(name, &args), None, "{name} {args}");
            assert_eq!(model_wire(name, &args), Some(wire.clone()), "{name} {args}");
            assert!(session.decide(&wire).is_allow(), "{wire}");
        }
        for (name, args) in [
            ("scroll", json!({})),
            ("scroll", json!({"direction": "left"})),
            ("scroll", json!({"direction": 3000})),
            ("wait", json!({})),
            ("wait", json!({"seconds": 0})),
            ("wait", json!({"seconds": 6})),
            ("wait", json!({"seconds": -1})),
            ("wait", json!({"seconds": 2.5})),
            ("wait", json!({"seconds": "soon"})),
        ] {
            assert!(
                bad_tool_args(name, &args).is_some_and(|why| why.starts_with(name)),
                "{name} {args}"
            );
        }
        assert_eq!(bad_tool_args("click", &json!({})), None);
        let names: Vec<String> = browser_tools()
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap().to_string())
            .collect();
        assert!(names
            .iter()
            .all(|name| name == "finish" || model_wire(name, &json!({})).is_some()));
        assert!(names.contains(&"scroll".to_string()) && names.contains(&"wait".to_string()));
    }

    /// A refused `wait` never reaches the page, and a page dialog's text is
    /// shown to the model within its caps.
    #[test]
    fn a_bad_wait_is_refused_and_dialog_text_is_shown() {
        let origins = vec!["https://example.com".to_string()];
        let mut session = Session::general(&origins).unwrap();
        let mut page = ScriptedPage::default();
        let mut turn = 0;
        let mut sent = String::new();
        let mut chat = |messages: &[Value]| {
            turn += 1;
            sent = json!(messages).to_string();
            let calls = match turn {
                1 => vec![json!({"function": {"name": "navigate", "arguments": {"url": "https://example.com/"}}})],
                2 => vec![
                    json!({"function": {"name": "wait", "arguments": {"seconds": 60}}}),
                    json!({"function": {"name": "wait", "arguments": {"seconds": 2}}}),
                ],
                _ => vec![],
            };
            Ok(json!({"message": {"role": "assistant", "content": "done", "tool_calls": calls}}))
        };
        let report = model_loop(&mut session, &mut page, &mut chat, &|_| None, "task", &origins, 6).unwrap();
        assert_eq!(page.ops, ["navigate", "wait"], "only the bounded wait reached the page");
        assert_eq!(report["finished"], true);
        assert!(sent.contains("wait takes seconds"), "{sent}");
        assert!(sent.contains("confirm: Delete the draft?"), "{sent}");
        assert!(
            !sent.contains(&"z".repeat(MAX_SHOWN_DIALOG_CHARS + 1)),
            "a long dialog is cut"
        );
    }

    /// #894: only a profile whose name carries a dead sidecar's pid is removed.
    #[test]
    fn the_profile_sweep_removes_only_dead_pid_profiles() {
        let tmp = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let dir = tmp.path().join(name);
            std::fs::create_dir_all(dir.join("Default")).unwrap();
            std::fs::write(dir.join("Default/Cookies"), "c").unwrap();
            dir
        };
        let dead = make("cgah-browser-4242-AbC123");
        let live = make("cgah-browser-7-xYz789");
        // No pid in the name: a hand-made test home or another tool's profile.
        let pidless = [
            make("cgah-browser-AbCdEf12"),
            make("cgah-browser-123456"),
            make("cgah-browser--x"),
            make("cgah-browser-12x-y"),
            make("cgah-browser-4242-"),
            make("cgah-chat-browser-4242-x"),
        ];
        let file = tmp.path().join("cgah-browser-4242-file");
        std::fs::write(&file, "not a directory").unwrap();
        #[cfg(unix)]
        let link = {
            let target = make("kept-target");
            let link = tmp.path().join("cgah-browser-4242-link");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            (link, target)
        };
        assert_eq!(sweep_profiles_in(tmp.path(), &|pid| pid == 7), 1);
        assert!(!dead.exists());
        assert!(live.join("Default/Cookies").exists());
        assert!(pidless.iter().all(|dir| dir.join("Default/Cookies").exists()));
        assert!(file.exists());
        #[cfg(unix)]
        assert!(link.0.exists() && link.1.join("Default/Cookies").exists());
        assert_eq!(sweep_profiles_in(tmp.path(), &|pid| pid == 7), 0);
        assert_eq!(sweep_profiles_in(&tmp.path().join("missing"), &|_| false), 0);
        for (name, pid) in [
            ("cgah-browser-4242-AbC123", Some(4242)),
            ("cgah-browser-99999999999-x", None),
        ] {
            assert_eq!(profile_owner(name), pid, "{name}");
        }
    }

    /// #894: a request the page sent on its own is listed for the operator
    /// and the task goes on; the model is told how many, never the URL.
    #[test]
    fn a_background_hold_is_listed_and_the_task_goes_on() {
        let (report, ops, sent) = run_batch_seen(&[("click", "Autosaves")], "task", "x");
        assert_eq!(ops, ["navigate", "click auto"]);
        assert_eq!(report["finished"], true);
        assert!(report["stopped"].is_null());
        assert_eq!(
            report["for_operator"],
            json!([{"held_background": "POST https://example.com/autosave?draft=page-private-text"}])
        );
        assert!(
            sent.contains("\\\"held_in_background\\\":1"),
            "the model sees the count"
        );
        assert!(!sent.contains("page-private-text"), "the model never sees the held URL");
        // The rest of a batch still runs after one.
        let (_, ops) = run_batch(&[("click", "Autosaves"), ("navigate", "https://example.com/next")]);
        assert_eq!(ops, ["navigate", "click auto", "navigate"]);
    }

    #[test]
    fn a_changed_page_discards_only_its_stale_suffix() {
        let mut pages = vec!["first".into(), "old".into(), "stale".into()];
        retain_observed_page(&mut pages, &json!({"page":1}), "first");
        assert_eq!(pages, ["first", "old", "stale"]);
        retain_observed_page(&mut pages, &json!({"page":2}), "new");
        assert_eq!(pages, ["first", "new"]);
        retain_observed_page(&mut pages, &json!({"page":1}), "reloaded");
        retain_observed_page(&mut pages, &json!({"page":3}), "gap");
        assert_eq!(pages, ["reloaded"]);
    }

    #[test]
    fn page_evidence_fits_whole_earlier_pages_in_the_remaining_prompt_budget() {
        let earlier = ["林".repeat(4000), "森".repeat(4000), "山".repeat(4000)];
        let live = json!({"text": "水".repeat(4000)});
        let read = |history: &[Value]| {
            let message = tool_result(history, "observe", live.clone(), &earlier);
            serde_json::from_str::<Value>(message["content"].as_str().unwrap()).unwrap()
        };
        let partial = read(&[]);
        assert_eq!(partial["earlier_pages"], json!(&earlier[..2]));
        assert_eq!(partial["text"], live["text"]);
        assert_eq!(read(&[json!({"content": "a".repeat(30_000)})]), live);
    }

    #[test]
    fn page_evidence_keeps_only_the_final_documents_unfiltered_prefix() {
        struct Pages {
            url: String,
        }
        impl Driver for Pages {
            fn read_only(&self) -> bool {
                true
            }
            fn include_page_evidence(&self) -> bool {
                true
            }
            fn call(&mut self, op: Value) -> Result<Value, String> {
                if let Some(url) = op["url"].as_str() {
                    self.url = url.to_string();
                }
                let text = match (op["page"].as_u64(), op["find"].as_str()) {
                    (_, Some(_)) => "filtered",
                    (Some(1), _) => "results",
                    (Some(2), _) => "second",
                    (Some(3), _) => "third",
                    (Some(4), _) => "fourth",
                    (Some(_), _) => "",
                    _ if self.url.ends_with('/') => "landing",
                    _ => "loading",
                };
                Ok(json!({"ok": true, "result": {"url": self.url, "text": text, "elements": []}}))
            }
        }
        let origins = vec!["https://example.com".to_string()];
        let mut session = Session::general(&origins).unwrap();
        let mut page = Pages { url: String::new() };
        let steps = [
            ("navigate", json!({"url":"https://example.com/"})),
            ("navigate", json!({"url":"https://example.com/results"})),
            ("observe", json!({"page":1})),
            ("observe", json!({"page":2, "find":"query"})),
            ("observe", json!({"page":"2"})),
            ("observe", json!({"page":3})),
            ("observe", json!({"page":4})),
            ("observe", json!({"page":9})),
        ];
        let mut actions = steps.iter();
        let mut views = Vec::new();
        let mut chat = |messages: &[Value]| {
            let last = messages.last().unwrap();
            if last["role"] == "tool" {
                views.push(serde_json::from_str::<Value>(last["content"].as_str().unwrap()).unwrap());
            }
            let (name, args) = actions.next().unwrap();
            Ok(json!({"message":{"tool_calls":[{"function":{"name":name, "arguments":args}}]}}))
        };
        let task = "Read https://example.com/results";
        let report = model_loop(
            &mut session,
            &mut page,
            &mut chat,
            &|_| None,
            task,
            &origins,
            steps.len(),
        )
        .unwrap();
        assert_eq!(report["page_evidence"], json!(["results", "second", "third"]));
        assert_eq!(report["page_text"], "");
        assert_eq!(report["final_url"], "https://example.com/results");
        assert_eq!(report["finished"], false);
        assert!(views[..4].iter().all(|view| view.get("earlier_pages").is_none()));
        assert_eq!(views[4]["earlier_pages"], json!(["results"]));
        assert_eq!(views[5]["earlier_pages"], json!(["results", "second"]));
        assert_eq!(views[6]["earlier_pages"], report["page_evidence"]);
        assert!(!report["transcript"].to_string().contains("earlier_pages"));
    }

    #[test]
    fn exhausting_the_turn_limit_keeps_the_last_observation_without_an_extra_call() {
        let origins = vec!["https://example.com".to_string()];
        let mut session = Session::general(&origins).unwrap();
        let mut page = ScriptedPage::default();
        let mut turns = 0;
        let mut chat = |_: &[Value]| {
            turns += 1;
            let call = if turns == 1 {
                json!({"name":"navigate","arguments":{"url":"https://example.com/"}})
            } else {
                json!({"name":"observe","arguments":{}})
            };
            Ok(json!({"message":{"role":"assistant","tool_calls":[{"function":call}]}}))
        };
        let report = model_loop(&mut session, &mut page, &mut chat, &|_| None, "task", &origins, 2).unwrap();
        assert_eq!(turns, 2);
        assert_eq!(page.ops, ["navigate", "observe"]);
        assert_eq!(page.drains, 0);
        assert_eq!(report["model_calls_with_tools"], 2);
        assert_eq!(report["finished"], false);
        assert!(report["answer"].is_null());
        assert_eq!(report["page_text"], "page");
        assert_eq!(report["transcript"].as_array().unwrap().len(), 4);
        assert_eq!(report["stopped"], "browser turn limit reached (2)");
    }

    /// A model call that fails after the first turn stops the task with the
    /// steps already taken; a failed first call is still an error.
    #[test]
    fn a_late_model_failure_keeps_the_report() {
        let origins = vec!["https://example.com".to_string()];
        let mut session = Session::general(&origins).unwrap();
        let mut page = ScriptedPage::default();
        let mut turn = 0;
        let mut chat = |_: &[Value]| {
            turn += 1;
            if turn > 1 {
                return Err(OUT_OF_TIME.to_string());
            }
            Ok(json!({"message": {"role": "assistant", "content": "", "tool_calls": [
                {"function": {"name": "navigate", "arguments": {"url": "https://example.com/"}}}
            ]}}))
        };
        let report = model_loop(&mut session, &mut page, &mut chat, &|_| None, "task", &origins, 6).unwrap();
        assert_eq!(report["finished"], false);
        assert_eq!(report["stopped"], OUT_OF_TIME);
        assert_eq!(report["model_calls_with_tools"], 1);
        let mut failing = |_: &[Value]| Err("ollama chat status 404".to_string());
        assert!(model_loop(&mut session, &mut page, &mut failing, &|_| None, "task", &origins, 6).is_err());
    }

    #[test]
    fn a_deadline_bounds_each_model_call() {
        assert_eq!(call_timeout(None), MODEL_CALL_TIMEOUT);
        let left = call_timeout(Some(Instant::now() + Duration::from_secs(90)));
        assert!(left > Duration::from_secs(80) && left <= Duration::from_secs(90));
        let past = Instant::now().checked_sub(Duration::from_secs(1));
        assert!(past.is_some());
        assert_eq!(call_timeout(past), Duration::from_secs(1));
        assert_eq!(out_of_time(past).as_deref(), Some(OUT_OF_TIME));
        assert_eq!(out_of_time(None), None);
    }

    #[test]
    fn an_empty_reply_is_not_a_finished_task() {
        let origins = vec!["https://example.com".to_string()];
        let mut session = Session::general(&origins).unwrap();
        let mut page = ScriptedPage::default();
        for content in ["", "  \n "] {
            let mut chat = |_: &[Value]| Ok(json!({"message": {"role": "assistant", "content": content}}));
            let report = model_loop(&mut session, &mut page, &mut chat, &|_| None, "task", &origins, 6).unwrap();
            assert_eq!(report["finished"], false, "{content:?}");
            assert!(report["answer"].is_null());
            assert!(report["stopped"]
                .as_str()
                .unwrap()
                .contains("neither an action nor an answer"));
        }
        let mut chat = |_: &[Value]| Ok(json!({"message": {"role": "assistant", "content": "Python 3.14"}}));
        let report = model_loop(&mut session, &mut page, &mut chat, &|_| None, "task", &origins, 6).unwrap();
        assert_eq!(
            (report["finished"].clone(), report["answer"].clone()),
            (json!(true), json!("Python 3.14"))
        );
    }

    /// Navigate, click After, then finish at once; the drain answers `drained`.
    fn finish_right_after_a_click(drained: Result<Value, String>) -> (Value, ScriptedPage) {
        let origins = vec!["https://example.com".to_string()];
        let mut session = Session::general(&origins).unwrap();
        let mut page = ScriptedPage {
            drained: Some(drained),
            ..ScriptedPage::default()
        };
        let mut turn = 0;
        let mut chat = |messages: &[Value]| {
            turn += 1;
            let call = match turn {
                1 => json!({"name": "navigate", "arguments": {"url": "https://example.com/"}}),
                2 => {
                    let seen: Value = messages
                        .iter()
                        .rev()
                        .find(|m| m["role"] == "tool")
                        .and_then(|m| serde_json::from_str(m["content"].as_str()?).ok())
                        .unwrap();
                    let after = seen["elements"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|el| el["name"] == "After")
                        .unwrap()["ref_id"]
                        .clone();
                    json!({"name": "click", "arguments": {"ref_id": after}})
                }
                _ => json!({"name": "finish", "arguments": {"answer": "LATE-TASK-DONE"}}),
            };
            Ok(json!({"message": {"role": "assistant", "content": "", "tool_calls": [{"function": call}]}}))
        };
        // Finish on the last turn. A late hold or drain error still takes precedence.
        let report = model_loop(&mut session, &mut page, &mut chat, &|_| None, "task", &origins, 3).unwrap();
        (report, page)
    }

    /// A finish right after a click: the request that click left held (its
    /// question still open, or a late form) reaches the report and ends the
    /// task; one the operator approved is listed and the finish stands.
    #[test]
    fn a_finish_right_after_an_action_reports_what_it_left_for_the_operator() {
        let order = "POST https://example.com/api/order";
        let (report, page) = finish_right_after_a_click(Ok(
            json!({"ok": true, "result": {"held": [order], "held_background": [], "approved": []}}),
        ));
        assert_eq!(page.ops, ["navigate", "click after"]);
        assert_eq!(page.drains, 1, "{report}");
        assert_eq!(report["finished"], false, "{report}");
        assert!(report["answer"].is_null(), "{report}");
        assert!(
            report["stopped"].as_str().unwrap().contains("needs the operator"),
            "{report}"
        );
        assert_eq!(report["for_operator"], json!([{"held": order}]), "{report}");

        let (report, _) = finish_right_after_a_click(Ok(
            json!({"ok": true, "result": {"held": [], "held_background": ["POST https://example.com/beacon"], "approved": [order]}}),
        ));
        assert_eq!(report["finished"], true, "{report}");
        assert_eq!(report["answer"], "LATE-TASK-DONE");
        assert!(report["stopped"].is_null(), "{report}");
        assert_eq!(
            report["for_operator"],
            json!([{"approved": order}, {"held_background": "POST https://example.com/beacon"}]),
            "{report}"
        );

        // Nothing left: the finish stands, as before.
        let (report, page) = finish_right_after_a_click(Ok(
            json!({"ok": true, "result": {"held": [], "held_background": [], "approved": []}}),
        ));
        assert_eq!((report["finished"].clone(), page.drains), (json!(true), 1), "{report}");
        assert_eq!(report["for_operator"], json!([]));

        // A drain that fails is not "nothing left"; what it carried is still listed.
        let (report, _) = finish_right_after_a_click(Err("sidecar closed the pipe".into()));
        assert_eq!(report["finished"], false, "{report}");
        assert!(
            report["stopped"].as_str().unwrap().contains("could not check"),
            "{report}"
        );
        let (report, _) = finish_right_after_a_click(Ok(
            json!({"ok": false, "error": "approved request timed out", "held": [], "approved": [order]}),
        ));
        assert_eq!(report["finished"], false, "{report}");
        assert_eq!(report["for_operator"], json!([{"approved": order}]), "{report}");

        let (report, _) =
            finish_right_after_a_click(Ok(json!({"ok": true, "result": {"held": [], "approved": [order]}})));
        assert_eq!(report["finished"], false, "{report}");
        assert_eq!(report["for_operator"], json!([{"approved": order}]), "{report}");
        assert!(report["stopped"]
            .as_str()
            .unwrap()
            .contains("invalid browser drain reply"));
    }

    /// `wait` is built before its refusal is acted on: a huge value must not
    /// overflow (debug builds panic), and is still refused.
    #[test]
    fn a_huge_wait_does_not_overflow_and_is_refused() {
        let args = json!({"seconds": 20_000_000_000_000_000u64});
        let wire = model_wire("wait", &args).unwrap();
        assert_eq!(wire["timeout_ms"], u64::MAX);
        assert!(bad_tool_args("wait", &args).is_some());
    }

    #[test]
    fn a_batch_with_nothing_for_the_operator_runs_to_the_answer() {
        let (report, ops) = run_batch(&[("click", "After"), ("navigate", "https://example.com/next")]);
        assert_eq!(ops, ["navigate", "click after", "navigate"]);
        assert_eq!(report["finished"], true);
        assert!(report["stopped"].is_null());
    }
}
