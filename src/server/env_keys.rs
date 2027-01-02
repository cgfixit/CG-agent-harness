//! Allowlisted managed secrets behind the console's `/api` panel.
//! Port of `harness/env_keys.py`: presence and a masked tail only.
//! The default store is the OS credential store. The home `.env` is the
//! one-time migration source, or the live store when
//! `security.allow_plaintext_key_file` is literal true.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

use serde_json::{json, Value};

use crate::common::credential_store::write_private_text_atomic;
use crate::common::errors::{HarnessError, Result};

// ponytail: one small credential file per owned server; split locks only if contention is measured.
static KEY_MUTATION: Mutex<()> = Mutex::new(());
// Only a Firecrawl edit needs to exclude dispatch. Unrelated credential
// operations can block on the OS without holding up a fallback.
static FIRECRAWL_WRITES: RwLock<u64> = RwLock::new(0);

pub const ENV_KEY_ERROR: &str = "ENV_KEY_REJECTED";
const FORBIDDEN_CHARS: [char; 3] = ['\n', '\r', '\0'];
const MAX_VALUE_LEN: usize = 4096;
const MIN_LEN_FOR_TAIL: usize = 12;
const TAIL_LEN: usize = 4;
const MASK: &str = "••••••••";
const QUOTE_ESCAPE: &str = r"'\''";
const HEADER_LINES: [&str; 3] = [
    "# CGagentHarness secrets - chmod 600. Used only when security.allow_plaintext_key_file is literal true.",
    "# Do not commit. Do not copy into config.yaml. Do not paste into chat logs.",
    "# Inherited environment values win. The default store is the OS credential store, not this file.",
];

#[derive(Debug, Clone, Copy)]
pub struct KeySpec {
    pub name: &'static str,
    pub label: &'static str,
    pub detail: &'static str,
    pub self_auth: bool,
}

/// Every entry is an env var this binary actually reads.
pub const MANAGED_KEYS: [KeySpec; 9] = [
    KeySpec {
        name: "CGAGENTHARNESS_WEBHOOK_TOKEN",
        label: "Completion webhook bearer token",
        detail: "Optional bearer for the configured completion webhook. Restart after saving. Never sent to a model.",
        self_auth: false,
    },
    KeySpec {
        name: "SERPAPI_API_KEY",
        label: "Google results (SerpAPI)",
        detail: "SerpAPI key (not a Google Cloud key). Save to use Google keyword search immediately; no Google URL permission is needed. Linked pages still need URL permission.",
        self_auth: false,
    },
    KeySpec {
        name: "TAVILY_API_KEY",
        label: "Tavily search",
        detail: "Searched first when web.search.provider is auto (the shipped value) or tavily (restart-only); queries then go to api.tavily.com. Saved changes apply on the next search. Listings carry snippets, never page bodies; linked pages still need URL permission.",
        self_auth: false,
    },
    KeySpec {
        name: "FIRECRAWL_API_KEY",
        label: "Firecrawl page reader",
        detail: "Saving this key turns the Firecrawl reader on (web.firecrawl.enabled ships true; literal false, restart-only, keeps it off): it re-reads a permitted page the built-in fetch could not, and sends that URL to Firecrawl. Saved changes apply on the next read.",
        self_auth: false,
    },
    KeySpec {
        name: "GH_TOKEN",
        label: "GitHub personal access token",
        detail: "Used by GitHub CLI and its Git credential helper after restart. Leave unset to use existing gh login. Token permissions and repository write approvals still apply.",
        self_auth: false,
    },
    KeySpec {
        name: crate::common::apikey::API_KEY_ENV,
        label: "CGagentHarness API key",
        detail: "Optional compatibility metadata. Never grants account access or provider permissions.",
        self_auth: true,
    },
    KeySpec {
        name: "GROK_API_KEY",
        label: "Grok (xAI)",
        detail: "Optional explicit Grok chat and cloud planner key. Chat sends a message only after selecting Grok; the coding loop retains its six gates.",
        self_auth: false,
    },
    KeySpec {
        name: "ANTHROPIC_API_KEY",
        label: "Claude (Anthropic)",
        detail: "Optional explicit Claude chat and cloud planner key. Chat sends a message only after selecting Claude; the coding loop retains its six gates.",
        self_auth: false,
    },
    KeySpec {
        name: "DEEPAGENT_API_KEY",
        label: "OpenAI-compatible planner key",
        detail: "Bearer for a non-Ollama OpenAI-compatible local planner endpoint.",
        self_auth: false,
    },
];

/// Web provider keys read on demand by each search or read: saving one needs no restart.
const HOT_RELOAD_KEYS: [&str; 3] = ["SERPAPI_API_KEY", "TAVILY_API_KEY", "FIRECRAWL_API_KEY"];

fn err(message: impl Into<String>) -> HarnessError {
    HarnessError::new(ENV_KEY_ERROR, message)
}

pub fn spec_for(name: &str) -> Result<KeySpec> {
    MANAGED_KEYS
        .iter()
        .copied()
        .find(|s| s.name == name)
        .ok_or_else(|| err(format!("'{name}' is not a settable CGagentHarness key")))
}

pub fn validate_value(name: &str, secret: &str) -> Result<String> {
    spec_for(name)?;
    let cleaned = secret.trim();
    if cleaned.is_empty() {
        return Err(err(format!("{name} value is empty")));
    }
    if cleaned.chars().any(|c| FORBIDDEN_CHARS.contains(&c)) {
        return Err(err(format!("{name} value contains a forbidden control character")));
    }
    if cleaned.chars().count() > MAX_VALUE_LEN {
        return Err(err(format!("{name} value exceeds {MAX_VALUE_LEN} characters")));
    }
    Ok(cleaned.to_string())
}

/// Fixed-width mask plus, when safe, the last 4 chars. Never the value.
pub fn mask(secret: &str) -> String {
    let n = secret.chars().count();
    if n < MIN_LEN_FOR_TAIL {
        return MASK.to_string();
    }
    let tail: String = secret.chars().skip(n - TAIL_LEN).collect();
    format!("{MASK}{tail}")
}

fn shell_single_quote(secret: &str) -> String {
    format!("'{}'", secret.replace('\'', QUOTE_ESCAPE))
}

fn is_managed(name: &str) -> bool {
    MANAGED_KEYS.iter().any(|spec| spec.name == name)
}

fn parse_env_text(text: &str) -> BTreeMap<String, String> {
    crate::common::credential_store::parse_managed(text, is_managed)
}

pub fn read_startup_keys(path: &Path) -> anyhow::Result<BTreeMap<String, String>> {
    checked_assignments(&crate::common::credential_store::read_private_text(path)?)
}

fn checked_assignments(text: &str) -> anyhow::Result<BTreeMap<String, String>> {
    let keys = parse_env_text(text);
    for (name, value) in &keys {
        validate_value(name, value)
            .map_err(|_| anyhow::anyhow!("credential file contains an invalid managed value"))?;
    }
    Ok(keys)
}

/// Names still present in a legacy file. Values are dropped before the caller sees them.
pub fn legacy_managed_names(path: &Path) -> anyhow::Result<Vec<String>> {
    let text = crate::common::credential_store::read_private_text(path)?;
    Ok(parse_env_text(&text).into_keys().collect())
}

/// Presence + masked tail for every managed key. Never returns a value.
pub fn read_status(path: &Path, loaded_from_file: &BTreeSet<String>) -> Result<Vec<Value>> {
    let _guard = KEY_MUTATION.lock().map_err(|_| err("credential lock unavailable"))?;
    let stored = read_startup_keys(path).map_err(|e| err(e.to_string()))?;
    Ok(status_rows(&stored, loaded_from_file, false))
}

/// The active `/api/keys` presence fields, without reading saved credentials or returning masks.
pub fn active_presence(name: &str, loaded_from_saved: &BTreeSet<String>, from_store: bool) -> Value {
    let present = std::env::var(name).is_ok_and(|value| !value.trim().is_empty());
    json!({"configured":present,"source":if present {"env"} else {"unset"},
        "active_configured":present,"active_source":if loaded_from_saved.contains(name) {
            if from_store {"startup_store"} else {"startup_file"}
        } else if std::env::var_os(name).is_some() {"environment"} else {"unset"}})
}

pub fn status_rows(
    stored: &BTreeMap<String, String>,
    loaded_from_saved: &BTreeSet<String>,
    from_store: bool,
) -> Vec<Value> {
    key_rows(stored, loaded_from_saved, from_store, &BTreeSet::new(), &[])
}

fn key_rows(
    stored: &BTreeMap<String, String>,
    loaded_from_saved: &BTreeSet<String>,
    from_store: bool,
    unknown: &BTreeSet<&str>,
    pending_imports: &[String],
) -> Vec<Value> {
    let saved_label = if from_store { "os_store" } else { "file" };
    let hot_saved = if from_store { "saved_store" } else { "saved_file" };
    MANAGED_KEYS
        .iter()
        .map(|spec| {
            let saved_unknown = unknown.contains(spec.name);
            let hot_reload = HOT_RELOAD_KEYS.contains(&spec.name);
            let from_saved = loaded_from_saved.contains(spec.name) || std::env::var_os(spec.name).is_none();
            let migration_pending = pending_imports.iter().any(|name| name == spec.name);
            let withheld = migration_pending && hot_reload && from_saved;
            let active_unknown = saved_unknown && hot_reload && from_saved && !withheld;
            let live = if withheld {
                String::new()
            } else if hot_reload && from_saved {
                stored.get(spec.name).cloned().unwrap_or_default()
            } else {
                std::env::var(spec.name).unwrap_or_default().trim().to_string()
            };
            let saved = stored.get(spec.name).cloned().unwrap_or_default();
            let value_for_mask = if live.is_empty() { saved.clone() } else { live.clone() };
            let source = if !live.is_empty() {
                "env"
            } else if !saved.is_empty() {
                saved_label
            } else if saved_unknown {
                "unknown"
            } else {
                "unset"
            };
            let active = active_presence(spec.name, loaded_from_saved, from_store);
            json!({
                "name": spec.name,
                "label": spec.label,
                "detail": spec.detail,
                "self_auth": spec.self_auth,
                "configured": !value_for_mask.is_empty(),
                "masked": if value_for_mask.is_empty() { String::new() } else { mask(&value_for_mask) },
                "source": source,
                "saved_unknown": saved_unknown,
                "migration_pending": migration_pending,
                "active_unknown": active_unknown,
                "saved_configured": !saved.is_empty(),
                "saved_masked": if saved.is_empty() { String::new() } else { mask(&saved) },
                "active_configured": if hot_reload && from_saved { !live.is_empty() } else { active["active_configured"].as_bool().unwrap_or(false) },
                "active_masked": if live.is_empty() { String::new() } else { mask(&live) },
                "active_source": if withheld { "migration_pending" } else if hot_reload && from_saved { hot_saved } else { active["active_source"].as_str().unwrap_or("unset") },
                "environment_override": !from_saved,
                "pending_restart": from_saved && !saved_unknown && !migration_pending && !hot_reload && saved != live,
            })
        })
        .collect()
}

fn render_file(existing: &[String], updates: &BTreeMap<String, String>) -> String {
    let mut kept: Vec<String> = Vec::new();
    for line in existing {
        if let Some((name, _)) = crate::common::credential_store::split_assignment(line) {
            if updates.contains_key(&name) {
                continue;
            }
        }
        kept.push(line.clone());
    }
    if kept.is_empty() {
        kept = HEADER_LINES.iter().map(|s| s.to_string()).collect();
    }
    for (name, secret) in updates {
        if !secret.is_empty() {
            kept.push(format!("export {name}={}", shell_single_quote(secret)));
        }
    }
    format!("{}\n", kept.join("\n"))
}

/// Validate every value BEFORE writing; returns names only.
pub fn write_keys(path: &Path, updates: &BTreeMap<String, String>) -> Result<Value> {
    update_keys(path, updates, &[])
}

pub(crate) fn clean_updates(updates: &BTreeMap<String, String>, clear: &[String]) -> Result<BTreeMap<String, String>> {
    if updates.is_empty() && clear.is_empty() {
        return Err(err("no keys supplied"));
    }
    let mut cleaned = BTreeMap::new();
    for (name, secret) in updates {
        cleaned.insert(name.clone(), validate_value(name, secret)?);
    }
    for name in clear {
        spec_for(name)?;
        if cleaned.insert(name.clone(), String::new()).is_some() {
            return Err(err("a key cannot be saved and cleared together or cleared twice"));
        }
    }
    Ok(cleaned)
}

fn result_json(cleaned: &BTreeMap<String, String>, clear: &[String], path: &str) -> Value {
    let written: Vec<&String> = cleaned.keys().collect();
    let self_auth: Vec<&String> = cleaned
        .keys()
        .filter(|name| {
            MANAGED_KEYS
                .iter()
                .any(|spec| spec.name == name.as_str() && spec.self_auth)
        })
        .collect();
    json!({
        "written": written,
        "cleared": clear,
        "path": path,
        "restart_required": cleaned.keys().any(|name| !HOT_RELOAD_KEYS.contains(&name.as_str())),
        "self_auth_written": self_auth,
    })
}

fn firecrawl_write(cleaned: &BTreeMap<String, String>) -> Result<Option<RwLockWriteGuard<'static, u64>>> {
    if !cleaned.contains_key("FIRECRAWL_API_KEY") {
        return Ok(None);
    }
    // Invalidate before touching either store. Even a failed save or
    // rollback can leave a different credential behind.
    let mut revision = FIRECRAWL_WRITES
        .write()
        .map_err(|_| err("credential lock unavailable"))?;
    *revision = revision.wrapping_add(1);
    Ok(Some(revision))
}

pub(super) struct FirecrawlKeyRead(u64);
pub(super) type FirecrawlDispatch = RwLockReadGuard<'static, u64>;

impl FirecrawlKeyRead {
    /// On the blocking worker, wait out earlier writes. Release the lock
    /// before credential I/O so an edit can still overtake the read.
    pub(super) fn begin() -> Result<Self> {
        let revision = FIRECRAWL_WRITES
            .read()
            .map_err(|_| err("credential lock unavailable"))?;
        Ok(Self(*revision))
    }

    /// Never wait on the request thread. A concurrent writer or a stale
    /// revision means the worker must check the effective key again.
    pub(super) fn confirm(self) -> Option<FirecrawlDispatch> {
        FIRECRAWL_WRITES.try_read().ok().filter(|revision| **revision == self.0)
    }
}

pub fn update_keys(path: &Path, updates: &BTreeMap<String, String>, clear: &[String]) -> Result<Value> {
    let cleaned = clean_updates(updates, clear)?;
    let _guard = KEY_MUTATION.lock().map_err(|_| err("credential lock unavailable"))?;
    let _firecrawl = firecrawl_write(&cleaned)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let existing: Vec<String> = crate::common::credential_store::read_private_text(path)
        .map_err(|e| err(e.to_string()))?
        .lines()
        .map(str::to_string)
        .collect();
    let rendered = render_file(&existing, &cleaned);
    if rendered.len() > 65536 {
        return Err(err("credential file exceeds 64 KiB"));
    }
    // Refuse an unusable file before committing it, while allowing a repair of the bad name.
    checked_assignments(&rendered).map_err(|e| err(e.to_string()))?;
    write_private_text_atomic(path, rendered.as_bytes())?;
    Ok(result_json(&cleaned, clear, &path.display().to_string()))
}

pub struct StartupKeys {
    pub values: BTreeMap<String, String>,
    pub warnings: Vec<String>,
}

/// Inherited names are omitted so the caller does not overwrite an explicit environment value.
pub fn without_inherited(saved: BTreeMap<String, String>, inherited: &BTreeSet<String>) -> BTreeMap<String, String> {
    saved
        .into_iter()
        .filter(|(name, _)| !inherited.contains(name))
        .collect()
}

const STARTUP_STORE_UNAVAILABLE: &str = "OS credential store is unavailable, so provider keys saved there were not loaded. On Linux, start a Secret Service provider in a session that sets DBUS_SESSION_BUS_ADDRESS. On macOS, unlock Keychain. Then restart.";

/// Plaintext opt-in reads the file, does not touch `store`, and always returns
/// [`PLAINTEXT_STARTUP_WARNING`](crate::common::credential_store::PLAINTEXT_STARTUP_WARNING).
/// Otherwise migrate, then read the store.
/// Failed migration names are not loaded. Warnings name the key and the reason, never the value.
pub fn load_startup(
    path: &Path,
    allow_plaintext: bool,
    store: &dyn crate::common::credential_store::CredentialStore,
) -> anyhow::Result<StartupKeys> {
    use crate::common::credential_store::{migration_warning, StoreError};
    let text = crate::common::credential_store::read_private_text(path)?;
    let assignments = checked_assignments(&text)?;
    if allow_plaintext {
        return Ok(StartupKeys {
            values: assignments,
            warnings: vec![crate::common::credential_store::PLAINTEXT_STARTUP_WARNING.to_string()],
        });
    }
    let report = crate::common::credential_store::migrate_text(&text, &assignments, store);
    let mut warnings: Vec<String> = report
        .failed
        .iter()
        .map(|(name, error)| migration_warning(name, *error))
        .collect();
    if report.text != text && write_private_text_atomic(path, report.text.as_bytes()).is_err() {
        warnings.push(
            "Migrated keys could not be removed from the private .env file. Fix that file's permissions and restart."
                .to_string(),
        );
    }
    let unavailable = report.failed.iter().any(|(_, error)| *error == StoreError::Unavailable);
    let failed: BTreeSet<String> = report.failed.into_iter().map(|(name, _)| name).collect();
    let mut values = BTreeMap::new();
    if !unavailable {
        for spec in MANAGED_KEYS {
            if failed.contains(spec.name) {
                continue;
            }
            match store.get(spec.name) {
                Ok(Some(value)) => match validate_value(spec.name, &value) {
                    Ok(cleaned) => {
                        values.insert(spec.name.to_string(), cleaned);
                    }
                    Err(_) => warnings.push(format!(
                        "{} in the OS credential store is not a valid managed value and was not loaded.",
                        spec.name
                    )),
                },
                Ok(None) => {}
                Err(StoreError::Unavailable) => {
                    warnings.push(STARTUP_STORE_UNAVAILABLE.to_string());
                    break;
                }
                Err(_) => warnings.push(format!(
                    "{} could not be read from the OS credential store and was not loaded.",
                    spec.name
                )),
            }
        }
    }
    Ok(StartupKeys { values, warnings })
}

#[derive(Default)]
struct StoreSnapshot {
    values: BTreeMap<String, String>,
    unknown: BTreeSet<&'static str>,
    warning: Option<String>,
}

fn store_snapshot(store: &dyn crate::common::credential_store::CredentialStore) -> StoreSnapshot {
    use crate::common::credential_store::StoreError;
    let mut snapshot = StoreSnapshot::default();
    for (index, spec) in MANAGED_KEYS.iter().enumerate() {
        let name = spec.name;
        match store.get(name) {
            Ok(Some(value)) => match validate_value(name, &value) {
                Ok(cleaned) => {
                    snapshot.values.insert(name.to_string(), cleaned);
                }
                Err(_) => {
                    snapshot.unknown.insert(name);
                    snapshot.warning.get_or_insert_with(|| {
                        format!("{name} in the OS credential store is not a valid managed value and was ignored.")
                    });
                }
            },
            Ok(None) => {}
            Err(StoreError::Unavailable) => {
                snapshot
                    .unknown
                    .extend(MANAGED_KEYS[index..].iter().map(|key| key.name));
                snapshot.warning =
                    Some("OS credential store unavailable. Unlock it and refresh to check unknown values.".into());
                break;
            }
            Err(_) => {
                snapshot.unknown.insert(name);
                snapshot
                    .warning
                    .get_or_insert_with(|| format!("{name} could not be read from the OS credential store."));
            }
        }
    }
    snapshot
}

pub(super) fn store_status(
    store: &dyn crate::common::credential_store::CredentialStore,
    loaded_from_saved: &BTreeSet<String>,
    path: &Path,
) -> Result<(Vec<Value>, Vec<String>)> {
    let _guard = KEY_MUTATION.lock().map_err(|_| err("credential lock unavailable"))?;
    let Ok(pending) = legacy_managed_names(path) else {
        return Ok((
            unknown_status(loaded_from_saved, true),
            vec!["Cannot check the private .env for pending imports. Credential status is unknown.".to_string()],
        ));
    };
    let snapshot = store_snapshot(store);
    let keys = key_rows(&snapshot.values, loaded_from_saved, true, &snapshot.unknown, &pending);
    let mut warnings: Vec<_> = snapshot.warning.into_iter().collect();
    for name in pending {
        warnings.push(format!("{name} remains in the private .env file and may return on restart. Save or clear this key to resolve its pending import."));
    }
    Ok((keys, warnings))
}

/// A later status lookup cannot turn an acknowledged mutation into a refusal.
pub(super) fn unknown_status(loaded: &BTreeSet<String>, from_store: bool) -> Vec<Value> {
    let unknown = MANAGED_KEYS.iter().map(|spec| spec.name).collect();
    key_rows(&BTreeMap::new(), loaded, from_store, &unknown, &[])
}

/// Exclude unverified imports and do not observe a write halfway through verification.
pub(super) fn stored_provider_key(
    store: &dyn crate::common::credential_store::CredentialStore,
    path: &Path,
    name: &str,
) -> std::result::Result<String, crate::common::credential_store::StoreError> {
    use crate::common::credential_store::StoreError;
    let _guard = KEY_MUTATION.lock().map_err(|_| StoreError::ReadFailed)?;
    if legacy_managed_names(path)
        .map_err(|_| StoreError::ReadFailed)?
        .iter()
        .any(|key| key == name)
    {
        return Err(StoreError::ReadFailed);
    }
    match store.get(name)? {
        Some(value) => validate_value(name, &value).map_err(|_| StoreError::ReadFailed),
        None => Ok(String::new()),
    }
}

pub fn update_os_keys(
    store: &dyn crate::common::credential_store::CredentialStore,
    updates: &BTreeMap<String, String>,
    clear: &[String],
) -> Result<Value> {
    update_os_keys_at(None, store, updates, clear)
}

/// An explicit, verified panel update supersedes a pending legacy import of the same name.
/// Never remove unrelated lines or a source that changed while the OS operation ran.
pub(super) fn update_os_keys_at(
    path: Option<&Path>,
    store: &dyn crate::common::credential_store::CredentialStore,
    updates: &BTreeMap<String, String>,
    clear: &[String],
) -> Result<Value> {
    use crate::common::credential_store::{
        read_private_text, save_refusal, strip_assignments, update_verified, OS_STORE_LABEL,
    };
    let cleaned = clean_updates(updates, clear)?;
    let _guard = KEY_MUTATION.lock().map_err(|_| err("credential lock unavailable"))?;
    let _firecrawl = firecrawl_write(&cleaned)?;
    let legacy = path
        .map(|path| {
            let text =
                read_private_text(path).map_err(|_| err("Cannot check the private .env for pending imports."))?;
            let kept = strip_assignments(&text, &cleaned.keys().cloned().collect());
            Ok::<_, HarnessError>((path, text, kept))
        })
        .transpose()?;
    let changes: Vec<_> = cleaned
        .iter()
        .map(|(name, value)| (name.as_str(), (!value.is_empty()).then_some(value.as_str())))
        .collect();
    update_verified(store, &changes).map_err(|error| err(save_refusal(error)))?;
    if let Some((path, text, kept)) = legacy {
        if text != kept
            && (read_private_text(path).ok().as_deref() != Some(&text)
                || write_private_text_atomic(path, kept.as_bytes()).is_err())
        {
            return Err(err("OS credential update verified, but the private .env could not be reconciled. A legacy value may return on restart. Check API Keys and the file before retrying."));
        }
    }
    Ok(result_json(&cleaned, clear, OS_STORE_LABEL))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::credential_store::{CredentialStore, StoreError};
    use std::sync::Mutex;

    #[test]
    fn every_managed_key_is_a_known_secret_for_redaction() {
        for spec in MANAGED_KEYS {
            assert!(
                crate::common::mcp::SECRET_ENV.contains(&spec.name),
                "{} must be listed in common::mcp::SECRET_ENV",
                spec.name
            );
        }
    }

    struct MemoryStore {
        values: Mutex<BTreeMap<String, String>>,
    }

    impl CredentialStore for MemoryStore {
        fn get(&self, name: &str) -> std::result::Result<Option<String>, StoreError> {
            Ok(self.values.lock().unwrap().get(name).cloned())
        }
        fn set(&self, name: &str, value: &str) -> std::result::Result<(), StoreError> {
            self.values.lock().unwrap().insert(name.to_string(), value.to_string());
            Ok(())
        }
        fn delete(&self, name: &str) -> std::result::Result<(), StoreError> {
            self.values.lock().unwrap().remove(name);
            Ok(())
        }
    }

    #[test]
    fn os_firecrawl_replacement_and_clear_invalidate_pending_reads() {
        let store = MemoryStore {
            values: Mutex::new(BTreeMap::new()),
        };
        let name = "FIRECRAWL_API_KEY";
        let save = |value: &str| {
            update_os_keys(&store, &BTreeMap::from([(name.into(), value.into())]), &[]).unwrap();
        };
        save("original");
        let original = FirecrawlKeyRead::begin().unwrap();
        save("replacement");
        assert!(original.confirm().is_none());
        assert!(store.get(name).unwrap().as_deref() == Some("replacement"));
        let replacement = FirecrawlKeyRead::begin().unwrap();
        update_os_keys(&store, &BTreeMap::new(), &[name.into()]).unwrap();
        assert!(replacement.confirm().is_none());
        assert!(store.get(name).unwrap().is_none());
    }

    #[test]
    fn invalid_entry_does_not_hide_readable_neighbors() {
        let invalid = "invalid\nfixture";
        let next = "synthetic-credential-1221";
        let store = MemoryStore {
            values: Mutex::new(BTreeMap::from([
                ("SERPAPI_API_KEY".into(), invalid.into()),
                ("TAVILY_API_KEY".into(), next.into()),
            ])),
        };
        let loaded = BTreeSet::from(["SERPAPI_API_KEY".into(), "TAVILY_API_KEY".into()]);
        let home = tempfile::tempdir().unwrap();
        let (rows, warnings) = store_status(&store, &loaded, &home.path().join(".env")).unwrap();
        let warning = &warnings[0];
        assert!(warning.contains("SERPAPI_API_KEY"));
        assert!(!warning.contains(invalid) && !warning.contains(next));
        let row = |name: &str| rows.iter().find(|key| key["name"] == name).unwrap();
        assert_eq!(row("SERPAPI_API_KEY")["active_unknown"], true);
        assert_eq!(row("SERPAPI_API_KEY")["saved_unknown"], true);
        let tavily = row("TAVILY_API_KEY");
        assert_eq!(tavily["saved_unknown"], false);
        assert_eq!(tavily["pending_restart"], false);
        assert_eq!(tavily["saved_masked"], mask(next));
        assert_eq!(tavily["active_masked"], mask(next));
        assert!(!tavily.to_string().contains(next));
    }

    struct PanicStore;

    impl CredentialStore for PanicStore {
        fn get(&self, _: &str) -> std::result::Result<Option<String>, StoreError> {
            panic!("plaintext opt-in must not read the OS store");
        }
        fn set(&self, _: &str, _: &str) -> std::result::Result<(), StoreError> {
            panic!("plaintext opt-in must not write the OS store");
        }
        fn delete(&self, _: &str) -> std::result::Result<(), StoreError> {
            panic!("plaintext opt-in must not delete from the OS store");
        }
    }

    #[test]
    fn inherited_names_are_not_replaced_by_saved_values() {
        let saved = BTreeMap::from([
            ("GROK_API_KEY".into(), "saved-grok-value".into()),
            ("ANTHROPIC_API_KEY".into(), "saved-anthropic-value".into()),
        ]);
        let inherited = BTreeSet::from(["GROK_API_KEY".into()]);
        let apply = without_inherited(saved, &inherited);
        assert!(!apply.contains_key("GROK_API_KEY"));
        assert_eq!(
            apply.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("saved-anthropic-value")
        );
    }

    #[test]
    fn plaintext_opt_in_reads_the_file_and_does_not_touch_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        write_private_text_atomic(&path, b"export DEEPAGENT_API_KEY='dak-plaintext-opt-in-1234'\n").unwrap();
        let loaded = load_startup(&path, true, &PanicStore).unwrap();
        assert_eq!(
            loaded.values.get("DEEPAGENT_API_KEY").map(String::as_str),
            Some("dak-plaintext-opt-in-1234")
        );
        assert_eq!(
            loaded.warnings,
            [crate::common::credential_store::PLAINTEXT_STARTUP_WARNING]
        );
        assert!(!loaded.warnings[0].contains("dak-plaintext-opt-in-1234"));
    }

    #[test]
    fn startup_migration_loads_the_store_and_strips_the_verified_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        write_private_text_atomic(
            &path,
            b"# keep\nexport OTHER='x'\nexport DEEPAGENT_API_KEY='dak-migrate-value-1234'\n",
        )
        .unwrap();
        let store = MemoryStore {
            values: Mutex::new(BTreeMap::new()),
        };
        let loaded = load_startup(&path, false, &store).unwrap();
        assert!(loaded.warnings.is_empty());
        assert_eq!(
            loaded.values.get("DEEPAGENT_API_KEY").map(String::as_str),
            Some("dak-migrate-value-1234")
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep"));
        assert!(text.contains("export OTHER='x'"));
        assert!(!text.contains("dak-migrate-value-1234"));
    }

    struct DownStore;

    impl CredentialStore for DownStore {
        fn get(&self, _: &str) -> std::result::Result<Option<String>, StoreError> {
            Err(StoreError::Unavailable)
        }
        fn set(&self, _: &str, _: &str) -> std::result::Result<(), StoreError> {
            panic!("unavailable snapshot must prevent mutation")
        }
        fn delete(&self, _: &str) -> std::result::Result<(), StoreError> {
            panic!("unavailable snapshot must prevent mutation")
        }
    }

    #[test]
    fn startup_warns_when_the_store_is_unavailable_and_no_line_needs_migrating() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = load_startup(&dir.path().join(".env"), false, &DownStore).unwrap();
        assert!(loaded.values.is_empty());
        assert_eq!(loaded.warnings.len(), 1, "{:?}", loaded.warnings);
        assert!(loaded.warnings[0].contains("unavailable"));
    }

    #[test]
    fn os_save_refuses_when_the_store_is_unavailable_and_does_not_create_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        let secret = "dak-must-not-land-1234";
        let updates = BTreeMap::from([("DEEPAGENT_API_KEY".into(), secret.into())]);
        let error = update_os_keys(&DownStore, &updates, &[]).unwrap_err();
        assert!(error.message.contains("allow_plaintext_key_file"));
        assert!(!error.message.contains(secret));
        assert!(!path.exists());
    }

    /// Only the first post-write read returns `read_back`; undo can be verified.
    struct ReadBackStore {
        values: Mutex<BTreeMap<String, String>>,
        written: Mutex<bool>,
        read_back: std::result::Result<Option<String>, StoreError>,
        cleanup_fails: bool,
        read_failed: Mutex<bool>,
        silent_cleanup: bool,
        silent_name: &'static str,
        repeat_read_failure: bool,
    }

    impl ReadBackStore {
        fn new(prior: Option<&str>, read_back: std::result::Result<Option<String>, StoreError>) -> Self {
            let values = prior
                .map(|value| BTreeMap::from([("GROK_API_KEY".to_string(), value.to_string())]))
                .unwrap_or_default();
            Self {
                values: Mutex::new(values),
                written: Mutex::new(false),
                read_back,
                cleanup_fails: false,
                read_failed: Mutex::new(false),
                silent_cleanup: false,
                silent_name: "GROK_API_KEY",
                repeat_read_failure: false,
            }
        }

        fn grok(&self) -> Option<String> {
            self.values.lock().unwrap().get("GROK_API_KEY").cloned()
        }
    }

    impl CredentialStore for ReadBackStore {
        fn get(&self, name: &str) -> std::result::Result<Option<String>, StoreError> {
            let mut read_failed = self.read_failed.lock().unwrap();
            if name == "GROK_API_KEY" && *self.written.lock().unwrap() && (!*read_failed || self.repeat_read_failure) {
                *read_failed = true;
                return self.read_back.clone();
            }
            Ok(self.values.lock().unwrap().get(name).cloned())
        }
        fn set(&self, name: &str, value: &str) -> std::result::Result<(), StoreError> {
            let failed = *self.read_failed.lock().unwrap();
            if self.cleanup_fails && failed {
                return Err(StoreError::WriteFailed);
            }
            if self.silent_cleanup && name == self.silent_name && failed {
                return Ok(());
            }
            *self.written.lock().unwrap() = true;
            self.values.lock().unwrap().insert(name.to_string(), value.to_string());
            Ok(())
        }
        fn delete(&self, name: &str) -> std::result::Result<(), StoreError> {
            if self.cleanup_fails {
                return Err(StoreError::WriteFailed);
            }
            if self.silent_cleanup && name == self.silent_name {
                return Ok(());
            }
            self.values.lock().unwrap().remove(name);
            Ok(())
        }
    }

    const PRIOR: &str = "xai-prior-value-1111";
    const NEW: &str = "xai-new-value-2222";

    fn grok_update() -> BTreeMap<String, String> {
        BTreeMap::from([("GROK_API_KEY".to_string(), NEW.to_string())])
    }

    #[test]
    fn os_save_restores_the_prior_state_when_read_back_fails() {
        let read_backs = [
            Err(StoreError::ReadFailed),
            Err(StoreError::Unavailable),
            Ok(None),
            Ok(Some("xai-other-value-3333".to_string())),
        ];
        for (case, read_back) in read_backs.into_iter().enumerate() {
            for prior in [Some(PRIOR), None] {
                let store = ReadBackStore::new(prior, read_back.clone());
                let error = update_os_keys(&store, &grok_update(), &[]).unwrap_err();
                assert_eq!(store.grok().as_deref(), prior, "read-back case {case}");
                assert!(error.message.contains("not saved"), "{}", error.message);
                assert!(!error.message.contains(NEW) && !error.message.contains(PRIOR));
            }
        }
    }

    #[test]
    fn os_save_reports_that_the_key_may_remain_when_cleanup_fails() {
        for prior in [Some(PRIOR), None] {
            let mut store = ReadBackStore::new(prior, Err(StoreError::ReadFailed));
            store.cleanup_fails = true;
            let error = update_os_keys(&store, &grok_update(), &[]).unwrap_err();
            assert_eq!(store.grok().as_deref(), Some(NEW));
            assert_eq!(error.code, ENV_KEY_ERROR);
            assert!(error.message.contains("cleanup also failed"), "{}", error.message);
            assert!(error.message.contains("may still be in the OS credential store"));
            assert!(!error.message.contains("not saved"));
            assert!(!error.message.contains(NEW) && !error.message.contains(PRIOR));
        }
    }
    #[test]
    fn os_save_verifies_silent_undo_failures_and_restores_earlier_batch_keys() {
        for (silent, silent_name) in [
            (false, "GROK_API_KEY"),
            (true, "GROK_API_KEY"),
            (true, "ANTHROPIC_API_KEY"),
        ] {
            for prior in [Some(PRIOR), None] {
                let mut store = ReadBackStore::new(prior, Err(StoreError::ReadFailed));
                store.silent_cleanup = silent;
                store.silent_name = silent_name;
                store
                    .values
                    .lock()
                    .unwrap()
                    .insert("ANTHROPIC_API_KEY".into(), PRIOR.into());
                let mut updates = grok_update();
                updates.insert("ANTHROPIC_API_KEY".into(), NEW.into());
                let error = update_os_keys(&store, &updates, &[]).unwrap_err();
                let values = store.values.lock().unwrap();
                let expected = if silent && silent_name == "GROK_API_KEY" {
                    Some(NEW)
                } else {
                    prior
                };
                assert!(values.get("GROK_API_KEY").map(String::as_str) == expected);
                assert!(
                    values.get("ANTHROPIC_API_KEY").map(String::as_str)
                        == Some(if silent && silent_name == "ANTHROPIC_API_KEY" {
                            NEW
                        } else {
                            PRIOR
                        })
                );
                assert_eq!(error.code, ENV_KEY_ERROR);
                assert_eq!(error.message.contains("Restoration is uncertain"), silent);
                assert_eq!(error.message.contains("not saved"), !silent);
                assert!(!error.message.contains(NEW) && !error.message.contains(PRIOR));
            }
        }
    }

    #[test]
    fn pending_import_is_withheld_until_explicit_verified_replacement_or_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        let name = "TAVILY_API_KEY";
        let legacy = b"# keep\nexport TAVILY_API_KEY=first\r\nTAVILY_API_KEY=second\nOTHER=value";
        for clear in [false, true] {
            write_private_text_atomic(&path, legacy).unwrap();
            let store = MemoryStore {
                values: Mutex::new(BTreeMap::from([(name.into(), PRIOR.into())])),
            };
            let loaded = BTreeSet::from([name.into()]);
            let (rows, _) = store_status(&store, &loaded, &path).unwrap();
            let key = rows.iter().find(|row| row["name"] == name).unwrap();
            assert_eq!(key["migration_pending"], true);
            assert_eq!(key["active_configured"], false);
            assert!(stored_provider_key(&store, &path, name).is_err());
            let (mut updates, mut clears) = (BTreeMap::new(), Vec::new());
            if clear {
                clears.push(name.to_string());
            } else {
                updates.insert(name.to_string(), NEW.to_string());
            }
            assert!(update_os_keys_at(Some(&path), &DownStore, &updates, &clears).is_err());
            assert!(std::fs::read(&path).unwrap() == legacy);
            update_os_keys_at(Some(&path), &store, &updates, &clears).unwrap();
            assert!(std::fs::read(&path).unwrap() == b"# keep\nOTHER=value");
            let restarted = load_startup(&path, false, &store).unwrap();
            assert!(restarted.values.get(name).map(String::as_str) == (!clear).then_some(NEW));
            assert!(stored_provider_key(&store, &path, name).unwrap() == if clear { "" } else { NEW });
        }
    }

    #[test]
    fn invalid_untouched_plaintext_assignment_refuses_before_commit_but_can_be_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        let invalid = b"DEEPAGENT_API_KEY=''\n";
        write_private_text_atomic(&path, invalid).unwrap();
        assert!(update_keys(&path, &grok_update(), &[]).is_err());
        assert!(std::fs::read(&path).unwrap() == invalid);
        update_keys(&path, &grok_update(), &["DEEPAGENT_API_KEY".into()]).unwrap();
        assert!(read_startup_keys(&path)
            .unwrap()
            .get("GROK_API_KEY")
            .is_some_and(|v| v == NEW));
    }

    #[test]
    fn os_clear_is_verified_and_restored_when_a_later_save_fails() {
        let store = ReadBackStore::new(Some(PRIOR), Err(StoreError::ReadFailed));
        store
            .values
            .lock()
            .unwrap()
            .insert("ANTHROPIC_API_KEY".into(), PRIOR.into());
        let error = update_os_keys(&store, &grok_update(), &["ANTHROPIC_API_KEY".into()]).unwrap_err();
        assert_eq!(error.code, ENV_KEY_ERROR);
        assert!(store.values.lock().unwrap().values().all(|value| value == PRIOR));
        assert_eq!(store.values.lock().unwrap().len(), 2);

        let store = MemoryStore {
            values: Mutex::new(BTreeMap::from([("GROK_API_KEY".into(), PRIOR.into())])),
        };
        update_os_keys(&store, &BTreeMap::new(), &["GROK_API_KEY".into()]).unwrap();
        assert!(store.values.lock().unwrap().is_empty());
    }
    #[test]
    fn os_clear_refuses_an_acknowledged_delete_that_keeps_the_value() {
        struct NoDelete(MemoryStore);
        impl CredentialStore for NoDelete {
            fn get(&self, name: &str) -> std::result::Result<Option<String>, StoreError> {
                self.0.get(name)
            }
            fn set(&self, name: &str, value: &str) -> std::result::Result<(), StoreError> {
                self.0.set(name, value)
            }
            fn delete(&self, _: &str) -> std::result::Result<(), StoreError> {
                Ok(())
            }
        }
        let store = NoDelete(MemoryStore {
            values: Mutex::new(BTreeMap::from([("GROK_API_KEY".into(), PRIOR.into())])),
        });
        let error = update_os_keys(&store, &BTreeMap::new(), &["GROK_API_KEY".into()]).unwrap_err();
        assert_eq!(error.code, ENV_KEY_ERROR);
        assert!(store.get("GROK_API_KEY").unwrap().as_deref() == Some(PRIOR));
        assert!(!error.message.contains(PRIOR));
    }
    #[test]
    fn failed_startup_import_restores_prior_key_but_withholds_it_and_retains_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        let text = format!("export GROK_API_KEY='{NEW}'\n");
        write_private_text_atomic(&path, text.as_bytes()).unwrap();
        let store = ReadBackStore::new(Some(PRIOR), Err(StoreError::ReadFailed));
        let loaded = load_startup(&path, false, &store).unwrap();
        assert!(!loaded.values.contains_key("GROK_API_KEY"));
        assert!(store.grok().as_deref() == Some(PRIOR));
        assert!(std::fs::read_to_string(path).unwrap() == text);
        assert!(!loaded.warnings.is_empty());
        assert!(loaded
            .warnings
            .iter()
            .all(|warning| !warning.contains(NEW) && !warning.contains(PRIOR)));
    }
    #[test]
    fn os_save_reports_uncertainty_when_restoration_cannot_be_read_back() {
        for prior in [Some(PRIOR), None] {
            let mut store = ReadBackStore::new(prior, Err(StoreError::Unavailable));
            store.repeat_read_failure = true;
            let error = update_os_keys(&store, &grok_update(), &[]).unwrap_err();
            assert!(store.grok().as_deref() == prior);
            assert_eq!(error.code, ENV_KEY_ERROR);
            assert!(error.message.contains("Restoration is uncertain"));
            assert!(!error.message.contains("not saved"));
        }
    }
}
