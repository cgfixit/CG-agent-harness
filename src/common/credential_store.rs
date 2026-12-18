//! OS credential store for managed provider keys, plus the one-time `.env` migration.
//!
//! Read order at startup is an inherited environment variable, then this store.
//! A legacy home `.env` is input to [`migrate_text`] only, unless
//! `security.allow_plaintext_key_file` is the literal boolean `true`.
//! Values are never included in errors, warnings, or `Debug` output from this module.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use subtle::ConstantTimeEq;

pub const SERVICE: &str = "CGagentHarness";
pub const PLAINTEXT_KEY_FILE: &str = "security.allow_plaintext_key_file";
/// Shown on every startup while the plaintext opt-in is literal true. It names
/// the setting and the file, never a key name or value.
pub const PLAINTEXT_STARTUP_WARNING: &str = "security.allow_plaintext_key_file is true, so managed keys are read from and saved to the private home .env file instead of the OS credential store. To move them into the store, unlock it, set the option to false and restart.";
pub const OS_STORE_LABEL: &str = "os-credential-store";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreError {
    Unavailable,
    WriteFailed,
    VerifyMismatch,
    ReadFailed,
    /// An update failed and restoration failed or could not be verified.
    CleanupFailed,
}

/// Platform credential store. Unit tests supply a mock; production uses [`OsCredentialStore`].
pub trait CredentialStore: Send + Sync {
    fn get(&self, name: &str) -> Result<Option<String>, StoreError>;
    fn set(&self, name: &str, value: &str) -> Result<(), StoreError>;
    fn delete(&self, name: &str) -> Result<(), StoreError>;
}

pub struct MigrationReport {
    pub migrated: Vec<String>,
    pub failed: Vec<(String, StoreError)>,
    pub text: String,
}

/// Write each managed assignment, read it back, and drop only the lines that verified.
/// Unknown lines stay. A failed name is left in `text` and is not reported as migrated.
pub fn migrate_text(
    text: &str,
    assignments: &BTreeMap<String, String>,
    store: &dyn CredentialStore,
) -> MigrationReport {
    let mut remove = BTreeSet::new();
    let mut migrated = Vec::new();
    let mut failed = Vec::new();
    for (name, value) in assignments {
        match update_verified(store, &[(name.as_str(), Some(value.as_str()))]) {
            Ok(()) => {
                remove.insert(name.clone());
                migrated.push(name.clone());
            }
            Err(error) => failed.push((name.clone(), error)),
        }
    }
    MigrationReport {
        migrated,
        failed,
        text: strip_assignments(text, &remove),
    }
}

/// Snapshot every affected entry before writing. On failure, restore and verify
/// every acknowledged mutation in reverse order. Callers serialize mutations.
pub(crate) fn update_verified(store: &dyn CredentialStore, changes: &[(&str, Option<&str>)]) -> Result<(), StoreError> {
    let prior = changes
        .iter()
        .map(|(name, _)| store.get(name))
        .collect::<Result<Vec<_>, _>>()?;
    for (i, &(name, value)) in changes.iter().enumerate() {
        let (error, applied) = match write_value(store, name, value) {
            Ok(()) => match verify_value(store, name, value) {
                Ok(()) => continue,
                Err(error) => (error, i + 1),
            },
            // A refused write is not permission to overwrite an unknown value.
            // Only claim no change when the prior state can still be verified.
            Err(error) if verify_value(store, name, prior[i].as_deref()).is_ok() => (error, i),
            Err(_) => (StoreError::CleanupFailed, i),
        };
        let mut restored = true;
        for index in (0..applied).rev() {
            let name = changes[index].0;
            let value = prior[index].as_deref();
            let undo = write_value(store, name, value);
            let verified = verify_value(store, name, value);
            restored &= undo.is_ok() && verified.is_ok();
        }
        return Err(if restored { error } else { StoreError::CleanupFailed });
    }
    Ok(())
}

fn write_value(store: &dyn CredentialStore, name: &str, value: Option<&str>) -> Result<(), StoreError> {
    match value {
        Some(value) => store.set(name, value),
        None => store.delete(name),
    }
}

fn verify_value(store: &dyn CredentialStore, name: &str, value: Option<&str>) -> Result<(), StoreError> {
    match (store.get(name)?, value) {
        (Some(got), Some(expected)) if secret_eq(&got, expected) => Ok(()),
        (None, None) => Ok(()),
        _ => Err(StoreError::VerifyMismatch),
    }
}

pub fn secret_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    left.len() == right.len() && bool::from(left.ct_eq(right))
}

pub fn migration_warning(name: &str, error: StoreError) -> String {
    let why = match error {
        StoreError::Unavailable => "the OS credential store is unavailable",
        StoreError::WriteFailed => "the OS credential store refused the write",
        StoreError::VerifyMismatch => "the OS credential store read-back did not match",
        StoreError::ReadFailed => "the OS credential store could not be read",
        StoreError::CleanupFailed => {
            "the update failed and cleanup also failed or could not be verified. A copy may still be in the OS credential store"
        }
    };
    format!(
        "At startup, {name} stayed in the private .env file because {why}. It was not loaded. Unlock the OS credential store (macOS Keychain or Linux Secret Service), or set {PLAINTEXT_KEY_FILE}: true and restart."
    )
}

pub fn save_refusal(error: StoreError) -> &'static str {
    match error {
        StoreError::Unavailable => {
            "OS credential store is unavailable, so the key was not saved. On Linux, start a Secret Service provider in a session that sets DBUS_SESSION_BUS_ADDRESS. On macOS, unlock Keychain. To keep the legacy 0600 .env file, set security.allow_plaintext_key_file: true and restart."
        }
        StoreError::VerifyMismatch => {
            "OS credential store read-back did not match, so the key was not saved."
        }
        StoreError::WriteFailed | StoreError::ReadFailed => {
            "OS credential store refused the update, so the key was not saved."
        }
        StoreError::CleanupFailed => {
            "The update failed and cleanup also failed or could not be verified. Restoration is uncertain. The new key may still be in the OS credential store or a prior key may be missing. Check API Keys before retrying."
        }
    }
}

/// macOS Keychain or Linux Secret Service.
/// Entries are scoped by the canonical home path so two homes do not share keys.
pub struct OsCredentialStore {
    home: String,
    unavailable: AtomicBool,
}

/// Service string that isolates one harness home.
///
/// `Entry::new` uses each platform's default store, and the canonical home
/// lives in the service string. Backslashes become slashes: entries stored by
/// earlier builds carry that form, so changing it would orphan them.
pub(crate) fn service_name(home: &str) -> String {
    format!("{SERVICE} ({})", home.replace('\\', "/"))
}

impl OsCredentialStore {
    pub fn for_home(home: &Path) -> Self {
        let home = std::fs::canonicalize(home)
            .unwrap_or_else(|_| home.to_path_buf())
            .display()
            .to_string();
        Self {
            home,
            unavailable: AtomicBool::new(platform_store_missing() || !platform_store_ready()),
        }
    }

    fn entry(&self, name: &str) -> Result<keyring_core::Entry, StoreError> {
        if self.unavailable.load(Ordering::Acquire) {
            return Err(StoreError::Unavailable);
        }
        keyring_core::Entry::new(&service_name(&self.home), name).map_err(|error| self.classify(error))
    }

    fn classify(&self, error: keyring_core::Error) -> StoreError {
        match error {
            keyring_core::Error::NoStorageAccess(_) => {
                self.unavailable.store(true, Ordering::Release);
                StoreError::Unavailable
            }
            keyring_core::Error::NoEntry => StoreError::ReadFailed,
            _ => StoreError::WriteFailed,
        }
    }
}

impl CredentialStore for OsCredentialStore {
    fn get(&self, name: &str) -> Result<Option<String>, StoreError> {
        let entry = self.entry(name)?;
        // Provider tokens are UTF-8 strings. Read the secret bytes instead of
        // `get_password`, and drop an undecodable blob without formatting it.
        let bytes = match entry.get_secret() {
            Ok(bytes) => bytes,
            Err(keyring_core::Error::NoEntry) => return Ok(None),
            Err(error) => return Err(self.classify(error)),
        };
        decode_stored_secret(bytes).map(Some)
    }

    fn set(&self, name: &str, value: &str) -> Result<(), StoreError> {
        let entry = self.entry(name)?;
        // Store UTF-8 bytes, the format `get` reads back.
        entry.set_secret(value.as_bytes()).map_err(|error| self.classify(error))
    }

    fn delete(&self, name: &str) -> Result<(), StoreError> {
        let entry = self.entry(name)?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(error) => Err(self.classify(error)),
        }
    }
}

/// Decode a stored secret: UTF-8. A UTF-8 value holding NUL is returned as
/// stored, as earlier builds did; undecodable bytes are refused unformatted.
fn decode_stored_secret(bytes: Vec<u8>) -> Result<String, StoreError> {
    String::from_utf8(bytes).map_err(|_| StoreError::ReadFailed)
}

/// Headless Linux without a session bus cannot reach Secret Service. Fail closed
/// before the client blocks. macOS always attempts the native store.
fn platform_store_missing() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|value| value.is_empty())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Cache only a successful initialization so a store that was briefly
/// unavailable (for example Secret Service still starting) is retried later.
fn platform_store_ready() -> bool {
    static READY: OnceLock<()> = OnceLock::new();
    if READY.get().is_some() {
        return true;
    }
    #[cfg(target_os = "macos")]
    let store = apple_native_keyring_store::keychain::Store::new();
    #[cfg(all(unix, not(any(target_os = "macos", target_os = "ios", target_os = "android"))))]
    let store = dbus_secret_service_keyring_store::Store::new();
    match store {
        Ok(store) => {
            READY.get_or_init(|| keyring_core::set_default_store(store));
            true
        }
        Err(_) => false,
    }
}

const QUOTE_ESCAPE: &str = r"'\''";

pub(crate) fn split_assignment(line: &str) -> Option<(String, String)> {
    let mut stripped = line.trim();
    if stripped.is_empty() || stripped.starts_with('#') {
        return None;
    }
    if let Some(rest) = stripped.strip_prefix("export ") {
        stripped = rest.trim_start();
    }
    let (name, raw) = stripped.split_once('=')?;
    Some((name.trim().to_string(), raw.to_string()))
}

pub(crate) fn unquote(raw: &str) -> String {
    let token = raw.trim();
    if token.len() >= 2 {
        let first = token.chars().next().unwrap();
        let last = token.chars().last().unwrap();
        if first == last && (first == '\'' || first == '"') {
            let inner = &token[1..token.len() - 1];
            return if first == '\'' {
                inner.replace(QUOTE_ESCAPE, "'")
            } else {
                inner.to_string()
            };
        }
    }
    token.to_string()
}

pub(crate) fn parse_managed(text: &str, is_managed: impl Fn(&str) -> bool) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for line in text.lines() {
        if let Some((name, raw)) = split_assignment(line) {
            if is_managed(&name) {
                found.insert(name, unquote(&raw));
            }
        }
    }
    found
}

pub(crate) fn strip_assignments(text: &str, remove: &BTreeSet<String>) -> String {
    if remove.is_empty() {
        return text.to_string();
    }
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        let logical = line.trim_end_matches(['\n', '\r']);
        if let Some((name, _)) = split_assignment(logical) {
            if remove.contains(&name) {
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

/// Replace a bounded credential file without exposing staged secret bytes.
pub(crate) fn write_private_text_atomic(path: &Path, bytes: &[u8]) -> super::errors::Result<()> {
    write_private_file_atomic(path, bytes, 65_536)
}

pub(crate) fn write_private_file_atomic(path: &Path, bytes: &[u8], limit: usize) -> super::errors::Result<()> {
    let refusal = || super::errors::HarnessError::new("IO_ERROR", "private file write refused");
    if bytes.len() > limit
        || path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        || path.file_name().is_none()
    {
        return Err(refusal());
    }
    super::atomic::write_atomic(path, bytes, Some(0o600)).map_err(|_| refusal())
}

/// Private credential file: regular, owner-only, not a symlink, at most 64 KiB.
/// Missing is empty. The bytes are migration input or the plaintext opt-in, never a log line.
pub(crate) fn read_private_text(path: &Path) -> anyhow::Result<String> {
    Ok(read_private_file(path, 65_536)?.unwrap_or_default())
}

/// Read a bounded private UTF-8 file through its validated descriptor.
pub(crate) fn read_private_file(path: &Path, limit: u64) -> anyhow::Result<Option<String>> {
    use std::path::Component;
    // rust/path-injection's only barrier is str::contains of these literals.
    // Component::ParentDir is the real check; the string checks are what the query sees.
    let rendered = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("credential file path refused"))?;
    if rendered.contains("../") {
        anyhow::bail!("credential file path refused");
    }
    if rendered.contains("..\\") {
        anyhow::bail!("credential file path refused");
    }
    let path = Path::new(rendered);
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        anyhow::bail!("credential file path refused");
    }
    read_private_config(path, limit)
}

/// Config is an operator-selected path, including relative parent components.
/// Validate the opened object without imposing the credential-store path jail.
pub(crate) fn read_private_config(path: &Path, limit: u64) -> anyhow::Result<Option<String>> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => anyhow::bail!("credential file unreadable; check its owner, access and symlink status"),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        anyhow::bail!("credential file must be a regular file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments or memory effects.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 {
            anyhow::bail!("credential file must be private, singly linked, and owned by this user (0600)");
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;
        if macos_acl::fd_has_acl_entries(file.as_raw_fd()) != Some(false) {
            anyhow::bail!("private file ACL refused");
        }
    }
    let mut text = String::new();
    file.take(limit + 1)
        .read_to_string(&mut text)
        .map_err(|_| anyhow::anyhow!("credential file unreadable or not UTF-8"))?;
    if text.len() as u64 > limit {
        anyhow::bail!("credential file exceeds its size limit");
    }
    Ok(Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    pub(super) struct MockStore {
        pub(super) values: Mutex<BTreeMap<String, String>>,
        fail_write: Mutex<BTreeSet<String>>,
        mismatch: Mutex<BTreeSet<String>>,
        unavailable: Mutex<bool>,
        read_unavailable: Mutex<bool>,
        fail_delete: Mutex<bool>,
        pending_read: Mutex<BTreeSet<String>>,
        read_faulted: Mutex<BTreeSet<String>>,
    }

    impl MockStore {
        pub(super) fn new() -> Self {
            Self {
                values: Mutex::new(BTreeMap::new()),
                fail_write: Mutex::new(BTreeSet::new()),
                mismatch: Mutex::new(BTreeSet::new()),
                unavailable: Mutex::new(false),
                read_unavailable: Mutex::new(false),
                fail_delete: Mutex::new(false),
                pending_read: Mutex::new(BTreeSet::new()),
                read_faulted: Mutex::new(BTreeSet::new()),
            }
        }
    }

    impl CredentialStore for MockStore {
        fn get(&self, name: &str) -> Result<Option<String>, StoreError> {
            let after_write = self.pending_read.lock().unwrap().remove(name);
            if *self.unavailable.lock().unwrap()
                || (after_write
                    && *self.read_unavailable.lock().unwrap()
                    && self.read_faulted.lock().unwrap().insert(name.to_string()))
            {
                return Err(StoreError::Unavailable);
            }
            if after_write && self.mismatch.lock().unwrap().remove(name) {
                return Ok(Some(format!("mismatch-{name}")));
            }
            Ok(self.values.lock().unwrap().get(name).cloned())
        }

        fn set(&self, name: &str, value: &str) -> Result<(), StoreError> {
            if *self.unavailable.lock().unwrap() {
                return Err(StoreError::Unavailable);
            }
            if self.fail_write.lock().unwrap().contains(name) {
                return Err(StoreError::WriteFailed);
            }
            self.values.lock().unwrap().insert(name.to_string(), value.to_string());
            self.pending_read.lock().unwrap().insert(name.to_string());
            Ok(())
        }

        fn delete(&self, name: &str) -> Result<(), StoreError> {
            if *self.fail_delete.lock().unwrap() {
                return Err(StoreError::WriteFailed);
            }
            self.values.lock().unwrap().remove(name);
            Ok(())
        }
    }

    fn sample() -> (String, BTreeMap<String, String>) {
        let text = "\
# keep me\n\
export OTHER='leave'\n\
export GROK_API_KEY='grok-secret-value-1111'\n\
export ANTHROPIC_API_KEY='anthropic-secret-value-2222'\n";
        let mut assignments = BTreeMap::new();
        assignments.insert("GROK_API_KEY".into(), "grok-secret-value-1111".into());
        assignments.insert("ANTHROPIC_API_KEY".into(), "anthropic-secret-value-2222".into());
        (text.to_string(), assignments)
    }

    #[test]
    fn migration_removes_only_verified_keys_and_keeps_unknown_lines() {
        let (text, assignments) = sample();
        let store = MockStore::new();
        let report = migrate_text(&text, &assignments, &store);
        assert_eq!(report.failed, Vec::new());
        assert_eq!(
            report.migrated,
            vec!["ANTHROPIC_API_KEY".to_string(), "GROK_API_KEY".to_string()]
        );
        assert!(report.text.contains("# keep me"));
        assert!(report.text.contains("export OTHER='leave'"));
        assert!(!report.text.contains("grok-secret-value-1111"));
        assert!(!report.text.contains("anthropic-secret-value-2222"));
        assert_eq!(
            store.values.lock().unwrap().get("GROK_API_KEY").map(String::as_str),
            Some("grok-secret-value-1111")
        );
        let warning = migration_warning("GROK_API_KEY", StoreError::WriteFailed);
        assert!(!warning.contains("grok-secret-value-1111"));
    }

    #[test]
    fn migration_keeps_the_line_when_the_write_fails() {
        let (text, assignments) = sample();
        let store = MockStore::new();
        store.fail_write.lock().unwrap().insert("GROK_API_KEY".into());
        store.fail_write.lock().unwrap().insert("ANTHROPIC_API_KEY".into());
        let report = migrate_text(&text, &assignments, &store);
        assert!(report.text.contains("grok-secret-value-1111"));
        assert!(report.text.contains("anthropic-secret-value-2222"));
        assert!(store.values.lock().unwrap().is_empty());
        assert_eq!(report.failed.len(), 2);
        assert!(report.failed.iter().all(|(_, error)| *error == StoreError::WriteFailed));
    }

    #[test]
    fn migration_keeps_the_line_when_read_back_mismatches() {
        let (text, assignments) = sample();
        let store = MockStore::new();
        store.mismatch.lock().unwrap().insert("GROK_API_KEY".into());
        store.mismatch.lock().unwrap().insert("ANTHROPIC_API_KEY".into());
        let report = migrate_text(&text, &assignments, &store);
        assert!(report.text.contains("grok-secret-value-1111"));
        assert!(store.values.lock().unwrap().get("GROK_API_KEY").is_none());
        assert!(report
            .failed
            .iter()
            .all(|(_, error)| *error == StoreError::VerifyMismatch));
        let warning = migration_warning("GROK_API_KEY", StoreError::VerifyMismatch);
        assert!(!warning.contains("grok-secret-value-1111"));
        assert!(!warning.contains("mismatch-GROK_API_KEY"));
    }

    #[test]
    fn migration_is_partial_when_only_one_key_verifies() {
        let (text, assignments) = sample();
        let store = MockStore::new();
        store.fail_write.lock().unwrap().insert("ANTHROPIC_API_KEY".into());
        let report = migrate_text(&text, &assignments, &store);
        assert_eq!(report.migrated, vec!["GROK_API_KEY".to_string()]);
        assert!(!report.text.contains("grok-secret-value-1111"));
        assert!(report.text.contains("anthropic-secret-value-2222"));
        assert!(report.text.contains("export OTHER='leave'"));
        assert_eq!(
            store.values.lock().unwrap().get("GROK_API_KEY").map(String::as_str),
            Some("grok-secret-value-1111")
        );
        assert!(store.values.lock().unwrap().get("ANTHROPIC_API_KEY").is_none());
        assert_eq!(
            report.failed,
            vec![("ANTHROPIC_API_KEY".into(), StoreError::WriteFailed)]
        );
    }

    #[test]
    fn migration_leaves_every_line_when_the_store_is_unavailable() {
        let (text, assignments) = sample();
        let store = MockStore::new();
        *store.unavailable.lock().unwrap() = true;
        let report = migrate_text(&text, &assignments, &store);
        assert_eq!(report.text, text);
        assert!(report.migrated.is_empty());
        assert!(report.failed.iter().all(|(_, error)| *error == StoreError::Unavailable));
        let warning = migration_warning("SERPAPI_API_KEY", StoreError::Unavailable);
        assert!(!warning.contains("secret"));
        assert!(warning.contains(PLAINTEXT_KEY_FILE));
    }

    #[test]
    fn migration_deletes_the_written_entry_when_read_back_is_unavailable() {
        let (text, assignments) = sample();
        let store = MockStore::new();
        *store.read_unavailable.lock().unwrap() = true;
        let report = migrate_text(&text, &assignments, &store);
        assert_eq!(report.text, text);
        assert!(store.values.lock().unwrap().is_empty());
        assert!(report.failed.iter().all(|(_, error)| *error == StoreError::Unavailable));
    }

    #[test]
    fn migration_reports_a_failed_cleanup_instead_of_hiding_it() {
        let (text, assignments) = sample();
        let store = MockStore::new();
        *store.read_unavailable.lock().unwrap() = true;
        *store.fail_delete.lock().unwrap() = true;
        let report = migrate_text(&text, &assignments, &store);
        assert_eq!(report.text, text);
        assert_eq!(store.values.lock().unwrap().len(), 2);
        assert!(report
            .failed
            .iter()
            .all(|(_, error)| *error == StoreError::CleanupFailed));
        let warning = migration_warning("GROK_API_KEY", StoreError::CleanupFailed);
        assert!(warning.contains("cleanup also failed"), "{warning}");
        assert!(warning.contains("may still be in the OS credential store"), "{warning}");
        assert!(!warning.contains("grok-secret-value-1111"));
        let refusal = save_refusal(StoreError::CleanupFailed);
        assert!(refusal.contains("may still be in the OS credential store"));
        assert!(!refusal.contains("not saved"));
    }

    #[test]
    fn write_error_cannot_guarantee_absence_if_the_store_changed() {
        struct LateError(MockStore);
        impl CredentialStore for LateError {
            fn get(&self, name: &str) -> Result<Option<String>, StoreError> {
                self.0.get(name)
            }
            fn set(&self, name: &str, value: &str) -> Result<(), StoreError> {
                self.0.set(name, value)?;
                Err(StoreError::WriteFailed)
            }
            fn delete(&self, _: &str) -> Result<(), StoreError> {
                panic!("a refused write must not trigger a blind delete");
            }
        }
        let store = LateError(MockStore::new());
        let result = update_verified(&store, &[("GROK_API_KEY", Some("synthetic-update"))]);
        assert_eq!(result, Err(StoreError::CleanupFailed));
        assert!(!save_refusal(result.unwrap_err()).contains("not saved"));
    }

    #[test]
    fn migration_restores_existing_entries_after_failed_verification() {
        for unavailable in [false, true] {
            let (text, assignments) = sample();
            let store = MockStore::new();
            let prior = "prior-synthetic-value";
            for name in assignments.keys() {
                store.values.lock().unwrap().insert(name.clone(), prior.into());
                store.mismatch.lock().unwrap().insert(name.clone());
            }
            *store.read_unavailable.lock().unwrap() = unavailable;
            // Only one failure is injected per entry.
            if unavailable {
                store.mismatch.lock().unwrap().clear();
            }
            let report = migrate_text(&text, &assignments, &store);
            assert!(report.text == text);
            assert!(report.migrated.is_empty());
            assert_eq!(report.failed.len(), assignments.len());
            assert!(store
                .values
                .lock()
                .unwrap()
                .values()
                .all(|value| secret_eq(value, prior)));
            assert!(report
                .failed
                .iter()
                .all(|(_, error)| *error != StoreError::CleanupFailed));
        }
    }

    #[test]
    fn credential_file_parent_components_are_refused_without_echoing_the_path() {
        let err = read_private_text(Path::new("/tmp/not-a-home/../.env")).unwrap_err();
        let message = err.to_string();
        assert_eq!(message, "credential file path refused");
        assert!(!message.contains(".env"));
    }

    #[cfg(unix)]
    #[test]
    fn private_unix_file_preserves_mode_symlink_and_hardlink_checks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("private.env");
        std::fs::write(&path, "private-value").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_private_text(&path).unwrap(), "private-value");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_private_text(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("symlink.env");
        symlink(&path, &link).unwrap();
        assert!(read_private_text(&link).is_err());
        std::fs::hard_link(&path, dir.path().join("hardlink.env")).unwrap();
        assert!(read_private_text(&path).is_err());
    }

    #[test]
    fn dotted_filename_is_not_a_parent_segment() {
        let path = std::env::temp_dir().join(format!("cgagentharness-foo..bar-{}.env", std::process::id()));
        assert_eq!(read_private_text(&path).unwrap(), "");
    }

    #[test]
    fn backslash_parent_segment_is_refused_without_echoing_the_path() {
        let err = read_private_text(Path::new(r"safe\..\secret")).unwrap_err();
        let message = err.to_string();
        assert_eq!(message, "credential file path refused");
        assert!(!message.contains("secret"));
    }

    #[test]
    fn service_name_isolates_homes_without_using_a_platform_target() {
        let home = r"C:\Users\operator\.CGagentHarness";
        let name = service_name(home);
        assert!(name.starts_with(SERVICE));
        assert!(name.contains("C:/Users/operator/.CGagentHarness"));
        assert!(!name.contains('\\'));
        assert_ne!(name, service_name("/tmp/other-home"));
    }

    #[test]
    fn stored_secrets_decode_as_utf8() {
        for value in ["xai-0123456789abcdef", "pässwörd-é", ""] {
            assert_eq!(decode_stored_secret(value.as_bytes().to_vec()).unwrap(), value);
        }
        // A UTF-8 value holding NUL is returned as stored, never reinterpreted.
        assert_eq!(decode_stored_secret(b"a\0b\0c\0".to_vec()).unwrap(), "a\0b\0c\0");
    }

    #[test]
    fn undecodable_secrets_are_refused_without_their_bytes() {
        for bytes in [vec![0xff, 0xfe, 0xfd], vec![0x00, 0xd8, 0xff, 0xff]] {
            assert_eq!(decode_stored_secret(bytes), Err(StoreError::ReadFailed));
        }
    }

    #[test]
    fn os_store_round_trip_runs_only_when_requested() {
        if std::env::var("CGAGENTHARNESS_KEYRING_TEST").ok().as_deref() != Some("1") {
            return;
        }
        // Removes the real OS entry on every exit, a failed assert included.
        struct Cleanup(OsCredentialStore, &'static str);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = self.0.delete(self.1);
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let name = "CGAGENTHARNESS_KEYRING_TEST_KEY";
        let cleanup = Cleanup(OsCredentialStore::for_home(dir.path()), name);
        let store = &cleanup.0;
        for value in ["os-store-round-trip-value", "pässwörd-é"] {
            store.delete(name).unwrap();
            store.set(name, value).unwrap();
            let got = store.get(name).unwrap().unwrap();
            assert!(secret_eq(&got, value));
            assert_eq!(store.entry(name).unwrap().get_secret().unwrap(), value.as_bytes());
        }
        store.delete(name).unwrap();
        assert!(store.get(name).unwrap().is_none());
    }
}

/// Minimal libSystem ACL bindings (no crate): shared private-file
/// checks. Declarations follow `<sys/acl.h>` on Darwin.
#[cfg(target_os = "macos")]
pub(crate) mod macos_acl {
    use std::os::raw::{c_int, c_void};

    type AclT = *mut c_void;
    type AclEntryT = *mut c_void;
    /// `ACL_TYPE_EXTENDED` in `<sys/acl.h>`.
    const ACL_TYPE_EXTENDED: u32 = 0x0000_0100;
    /// `ACL_FIRST_ENTRY` in `<sys/acl.h>`.
    const ACL_FIRST_ENTRY: c_int = 0;

    extern "C" {
        fn acl_get_fd_np(fd: c_int, kind: u32) -> AclT;
        fn acl_get_entry(acl: AclT, entry_id: c_int, entry: *mut AclEntryT) -> c_int;
        fn acl_free(obj: *mut c_void) -> c_int;
        fn acl_init(count: c_int) -> AclT;
        fn acl_set_fd_np(fd: c_int, acl: AclT, kind: u32) -> c_int;
    }

    /// Frees the ACL on every return path.
    struct Acl(AclT);

    impl Drop for Acl {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a non-null ACL from `acl_get_fd_np`, freed once.
            unsafe {
                acl_free(self.0);
            }
        }
    }

    /// Remove inherited grants while the staged file is still empty.
    pub(crate) fn clear_inherited_acl(fd: c_int) -> std::io::Result<()> {
        if fd_has_acl_entries(fd) == Some(false) {
            return Ok(());
        }
        // SAFETY: acl_init returns a new owned ACL or null on failure.
        let raw = unsafe { acl_init(0) };
        if raw.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let acl = Acl(raw);
        // SAFETY: the caller owns the live fd; acl is valid for this call.
        if unsafe { acl_set_fd_np(fd, acl.0, ACL_TYPE_EXTENDED) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if fd_has_acl_entries(fd) != Some(false) {
            return Err(std::io::Error::other("private staged file retains an ACL"));
        }
        Ok(())
    }

    /// `Some(true)` when the open file has at least one extended ACL entry,
    /// `Some(false)` when it has none (or the filesystem has no ACLs), and
    /// `None` when the ACL could not be read; callers refuse on `None`.
    pub(crate) fn fd_has_acl_entries(fd: c_int) -> Option<bool> {
        // SAFETY: `fd` is a live descriptor owned by the caller for this call.
        let raw = unsafe { acl_get_fd_np(fd, ACL_TYPE_EXTENDED) };
        if raw.is_null() {
            return match std::io::Error::last_os_error().raw_os_error() {
                // No extended ACL on this file, or none possible on this filesystem.
                Some(libc::ENOENT) | Some(libc::ENOTSUP) => Some(false),
                _ => None,
            };
        }
        let acl = Acl(raw);
        let mut entry: AclEntryT = std::ptr::null_mut();
        // SAFETY: `acl.0` is a valid ACL and `entry` is a valid out-pointer.
        let found = unsafe { acl_get_entry(acl.0, ACL_FIRST_ENTRY, &mut entry) } == 0;
        Some(found)
    }
}
