//! Operator-prepared, lock-bound Cargo sources. No dependency retrieval here.
use crate::common::errors::{HarnessError, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    lock_sha256: String,
    toolchain_root: PathBuf,
    runtime_roots: Vec<PathBuf>,
    rustc_version: String,
    #[serde(default)]
    sdk_root: Option<PathBuf>,
    #[serde(default)]
    linker: Option<PathBuf>,
}

pub struct CargoInputs {
    pub cargo: PathBuf,
    pub config: PathBuf,
    pub read_roots: Vec<PathBuf>,
    pub toolchain: PathBuf,
    sdk_root: Option<PathBuf>,
    linker: Option<PathBuf>,
}

/// Largest file `read_untrusted` reads. Real locks and build plans are well under 1 MiB.
const MAX_UNTRUSTED_BYTES: u64 = 8 * 1024 * 1024;

pub(crate) fn missing(detail: &str) -> HarnessError {
    HarnessError::config(format!("offline Cargo verification is not prepared: {detail}; run scripts/prepare-cargo.py REPOSITORY HARNESS_HOME after provisioning the required toolchain/dependencies (use --online only for authorized preparation)"))
}

fn executable(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn read_lock(worktree: &Path) -> Result<Vec<u8>> {
    let path = worktree.join("Cargo.lock");
    std::fs::symlink_metadata(&path).map_err(|_| missing("Cargo.lock is required"))?;
    read_untrusted(&path, "the clone's Cargo.lock")
}

/// Read a file the clone's code could have chosen, such as its lock. It is
/// opened as the clone jail opens a file: a link is refused rather than
/// followed (to `/dev/zero`, a FIFO or a host file), and so is anything but a
/// regular file of at most `MAX_UNTRUSTED_BYTES`.
pub(super) fn read_untrusted(path: &Path, name: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let refused = |what: &str| HarnessError::config(format!("offline Cargo verification refused: {name} is {what}"));
    let entry = std::fs::symlink_metadata(path)?;
    if !entry.file_type().is_file() {
        return Err(refused("not a regular file (a link is never followed)"));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // The entry can change after the check above: never follow or block on it.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|_| refused("not a regular file (a link is never followed)"))?;
    let opened = file.metadata()?;
    if !opened.is_file() {
        return Err(refused("not a regular file (a link is never followed)"));
    }
    let too_large = || refused(&format!("larger than {MAX_UNTRUSTED_BYTES} bytes"));
    if opened.len() > MAX_UNTRUSTED_BYTES {
        return Err(too_large());
    }
    let mut lock = Vec::new();
    // One byte past the cap catches a file that grew after the size check.
    file.take(MAX_UNTRUSTED_BYTES + 1).read_to_end(&mut lock)?;
    if lock.len() as u64 > MAX_UNTRUSTED_BYTES {
        return Err(too_large());
    }
    Ok(lock)
}

impl CargoInputs {
    pub fn load(worktree: &Path, prepared_root: Option<&Path>) -> Result<Self> {
        let lock = read_lock(worktree)?;
        let digest = crate::common::sha256_bytes_hex(&lock);
        let root = prepared_root.ok_or_else(|| missing("prepared source root is absent"))?;
        let snapshot =
            dunce::canonicalize(root.join(&digest)).map_err(|_| missing("no snapshot for this Cargo.lock"))?;
        let candidate = dunce::canonicalize(worktree)?;
        if snapshot.starts_with(&candidate) || candidate.starts_with(&snapshot) {
            return Err(missing("prepared sources must be separate from the candidate"));
        }
        let manifest: Manifest = serde_json::from_slice(
            &std::fs::read(snapshot.join("prepared.json")).map_err(|_| missing("prepared.json is missing"))?,
        )
        .map_err(|_| missing("invalid prepared.json"))?;
        if manifest.lock_sha256 != digest
            || std::fs::read(snapshot.join("Cargo.lock"))
                .map_err(|_| missing("snapshot Cargo.lock is missing or unreadable"))?
                != lock
        {
            return Err(missing("snapshot lock mismatch"));
        }
        let toolchain = dunce::canonicalize(&manifest.toolchain_root).map_err(|_| missing("toolchain disappeared"))?;
        if toolchain.parent().is_none() || manifest.rustc_version.is_empty() {
            return Err(missing("invalid toolchain root"));
        }
        for tool in ["cargo", "rustc", "rustdoc"] {
            if !toolchain.join("bin").join(executable(tool)).is_file() {
                return Err(missing(&format!("missing {tool}")));
            }
        }
        let config = snapshot.join("config.toml");
        if !config.is_file() {
            return Err(missing("source configuration is missing"));
        }
        let mut read_roots = vec![snapshot, toolchain.clone()];
        for path in manifest.runtime_roots {
            let path = dunce::canonicalize(path).map_err(|_| missing("compiler runtime disappeared"))?;
            if !path.starts_with("/opt/homebrew/Cellar") && !path.starts_with("/usr/local/Cellar") {
                return Err(missing("unsupported compiler runtime location"));
            }
            read_roots.push(path);
        }
        Ok(Self {
            cargo: toolchain.join("bin").join(executable("cargo")),
            config,
            read_roots,
            toolchain,
            sdk_root: manifest.sdk_root,
            linker: manifest.linker,
        })
    }

    pub fn configure(&self, env: &mut BTreeMap<String, String>) {
        env.insert(
            "RUSTC".into(),
            self.toolchain
                .join("bin")
                .join(executable("rustc"))
                .display()
                .to_string(),
        );
        env.insert(
            "RUSTDOC".into(),
            self.toolchain
                .join("bin")
                .join(executable("rustdoc"))
                .display()
                .to_string(),
        );
        env.insert("RUSTUP_AUTO_INSTALL".into(), "0".into());
        if let Some(sdk) = &self.sdk_root {
            env.insert("SDKROOT".into(), sdk.display().to_string());
        }
        if let Some(linker) = &self.linker {
            // Cargo's target linker setting does not reach rustdoc's doctest
            // compilation on every toolchain. Use encoded arguments so spaces
            // in an installed Xcode path remain one linker argument.
            env.insert(
                "CARGO_ENCODED_RUSTDOCFLAGS".into(),
                format!("-C\u{1f}linker={}", linker.display()),
            );
            env.insert(
                "CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER".into(),
                linker.display().to_string(),
            );
            env.insert(
                "CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER".into(),
                linker.display().to_string(),
            );
        }
        let mut paths = vec![self.toolchain.join("bin")];
        paths.extend(["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));
        env.insert(
            "PATH".into(),
            std::env::join_paths(paths)
                .expect("valid tool paths")
                .to_string_lossy()
                .into(),
        );
    }

    pub fn argv(&self, original: &[String]) -> Result<Vec<String>> {
        let sub = original.get(1).map(String::as_str).unwrap_or("");
        if !["test", "check", "build", "clippy", "fmt"].contains(&sub) {
            return Err(missing("unsupported Cargo check command"));
        }
        if !self
            .toolchain
            .join("bin")
            .join(executable(&format!("cargo-{sub}")))
            .is_file()
            && ["clippy", "fmt"].contains(&sub)
        {
            return Err(missing(&format!("missing {sub} component")));
        }
        let mut out = vec![
            self.cargo.display().to_string(),
            "--config".into(),
            self.config.display().to_string(),
        ];
        let split = original.iter().position(|a| a == "--").unwrap_or(original.len());
        out.extend_from_slice(&original[1..split]);
        if sub != "fmt" {
            out.push("--frozen".into());
        }
        out.extend_from_slice(&original[split..]);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::CargoInputs;
    use std::path::Path;

    fn refusal(worktree: &Path, prepared: &Path) -> String {
        match CargoInputs::load(worktree, Some(prepared)) {
            Ok(_) => panic!("an unprepared lock loaded"),
            Err(e) => e.message,
        }
    }

    /// The clone chose its `Cargo.lock` entry: it is read only as a bounded
    /// regular file, never through a link and never to the end of a huge one.
    #[test]
    fn the_clone_lock_is_read_only_as_a_bounded_regular_file() {
        let home = tempfile::tempdir().unwrap();
        let (worktree, prepared) = (home.path().join("clone"), home.path().join("prepared"));
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&prepared).unwrap();
        let lock = worktree.join("Cargo.lock");

        // A regular lock is read and hashed; only its snapshot is missing.
        std::fs::write(&lock, b"version = 4\n").unwrap();
        assert!(refusal(&worktree, &prepared).contains("no snapshot for this Cargo.lock"));

        // One byte over the cap is refused by size instead of read and hashed.
        std::fs::File::create(&lock)
            .unwrap()
            .set_len(super::MAX_UNTRUSTED_BYTES + 1)
            .unwrap();
        assert!(refusal(&worktree, &prepared).contains("larger than"));

        #[cfg(unix)]
        {
            // A link to a file outside the clone is refused, not followed.
            let outside = home.path().join("outside.lock");
            std::fs::write(&outside, b"version = 4\n").unwrap();
            std::fs::remove_file(&lock).unwrap();
            std::os::unix::fs::symlink(&outside, &lock).unwrap();
            assert!(refusal(&worktree, &prepared).contains("not a regular file"));
            // A link to an endless device returns at once instead of reading it.
            std::fs::remove_file(&lock).unwrap();
            std::os::unix::fs::symlink("/dev/zero", &lock).unwrap();
            assert!(refusal(&worktree, &prepared).contains("not a regular file"));
        }
    }

    /// An interrupted preparation can leave `prepared.json` without the
    /// snapshot's `Cargo.lock`: that names the remedy, like every sibling.
    #[test]
    fn a_snapshot_without_its_lock_names_the_preparation_remedy() {
        let home = tempfile::tempdir().unwrap();
        let (worktree, prepared) = (home.path().join("clone"), home.path().join("prepared"));
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join("Cargo.lock"), b"version = 4\n").unwrap();
        let digest = crate::common::sha256_bytes_hex(b"version = 4\n");
        let snapshot = prepared.join(&digest);
        std::fs::create_dir_all(&snapshot).unwrap();
        let manifest = serde_json::json!({
            "lock_sha256": digest,
            "toolchain_root": home.path(),
            "runtime_roots": [],
            "rustc_version": "1",
        });
        std::fs::write(snapshot.join("prepared.json"), manifest.to_string()).unwrap();
        let message = refusal(&worktree, &prepared);
        assert!(
            message.contains("snapshot Cargo.lock is missing or unreadable"),
            "{message}"
        );
        assert!(message.contains("prepare-cargo.py"), "{message}");
    }
}
