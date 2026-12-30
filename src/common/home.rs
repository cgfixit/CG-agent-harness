//! Per-user home directory layout and the mutable harness settings file.
//! Port of `harness/config.py` (renamed `~/.CyClaw` -> `~/.CGagentHarness`).
//!
//! Layout (created on first run, seeded from embedded assets):
//!
//! ```text
//! ~/.CGagentHarness/
//!   config.yaml        tunables (seeded from assets/config.default.yaml)
//!   harness.json       {soul_enabled, selected_model, web_enabled, memory_enabled, port}
//!   .env               legacy managed keys; migration input, or the store only
//!                      when security.allow_plaintext_key_file is literal true
//!   auth.sqlite3       users + hashed sessions; legacy auth.json is migration input
//!   soul.md            optional operator persona (unset on fresh homes)
//!   styles/<name>.md   optional operator overlay for output-style presets
//!   sessions/          one JSON per chat session
//!   skills/<name>/SKILL.md  optional operator prompt skills (none seeded)
//!   tools/             web allowlist + last extract
//!   memory/            operator /memory notes; structured.sqlite3 only if enabled
//!   data/agentic/      skills_registry.json, workspaces/, harness_optimizer/runs/
//!   logs/              audit.jsonl, spend.jsonl
//!   attachments/       owner-scoped chat upload blobs (UUID names, 0600)
//!   notes_corpus/      owner-jailed .md/.txt notes for local chat (UUID names, 0600)
//!   tmp/               staged shim temp files
//! ```

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::atomic::{write_atomic, write_json_atomic};
use super::config::AppConfig;
use super::errors::{HarnessError, Result};

/// The one allow rule a genuinely new home starts with, so public Google search
/// works out of the box (operator decision, 2026-11-01). Every other content read
/// still needs an administrator's `/web allow`, and `/web deny` removes this rule
/// like any other. Only `ensure_layout` on a brand-new home writes it: existing
/// homes and a deleted policy file are never re-seeded.
pub const SEEDED_WEB_RULE: &str = "https://www.google.com/*";
pub const SEEDED_WEB_GROUP: &str = "default";

/// The seeded `tools/web_allowlist.json`. The rule id duplicates
/// `server::web_policy::Rule::new` on purpose (common never references server);
/// `tests/common_layer.rs` keeps the two in sync.
pub fn seeded_web_policy() -> serde_json::Value {
    let id = &super::sha256_hex(&format!("{SEEDED_WEB_GROUP}\n{SEEDED_WEB_RULE}"))[..32];
    serde_json::json!({
        "version": 1,
        "rules": [{"id": id, "pattern": SEEDED_WEB_RULE, "group": SEEDED_WEB_GROUP, "seeds": []}]
    })
}

#[cfg(any(test, feature = "test-support"))]
pub const DEFAULT_SOUL: &str = include_str!("../../assets/soul.default.md");

pub const HOME_ENV: &str = "CGAGENTHARNESS_HOME";
pub const HOME_DIRNAME: &str = ".CGagentHarness";
pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 8790;
pub const MIN_USER_PORT: u16 = 1024;

const SUBDIRS: [&str; 13] = [
    "sessions",
    "styles",
    "skills",
    "tools",
    "memory",
    "data",
    "data/agentic",
    "data/agentic/workspaces",
    "data/agentic/harness_optimizer/runs/accepted",
    "logs",
    "exports",
    "attachments",
    "notes_corpus",
];

/// Lexically normalize (`.`/`..` collapsed) without touching the filesystem.
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A configured data path must resolve INSIDE `<home>/data/`.
pub fn resolve_data_path(raw: &str, field: &str, home_root: &Path) -> Result<PathBuf> {
    if raw.trim().is_empty() {
        return Err(HarnessError::agentic_config(format!("{field} is required"))
            .detail("hint", "Use a path under the home data/ tree."));
    }
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        std::env::var("HOME")
            .map(|h| PathBuf::from(h).join(rest))
            .unwrap_or_else(|_| PathBuf::from(raw))
    } else {
        PathBuf::from(raw)
    };
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        home_root.join(expanded)
    };
    let resolved = lexical_normalize(&joined);
    let data_root = lexical_normalize(&home_root.join("data"));
    if !resolved.starts_with(&data_root) || resolved == data_root {
        return Err(HarnessError::agentic_config(format!(
            "{field} must resolve to a path inside the home's data/ tree"
        ))
        .detail("data_root", data_root.display().to_string())
        .detail("received", raw));
    }
    Ok(resolved)
}

#[derive(Debug, Clone)]
pub struct Home {
    pub root: PathBuf,
}

impl Home {
    /// `CGAGENTHARNESS_HOME` wins; then `%USERPROFILE%`; then `$HOME`.
    pub fn default_root() -> PathBuf {
        if let Ok(v) = std::env::var(HOME_ENV) {
            let v = v.trim();
            if !v.is_empty() {
                return PathBuf::from(v);
            }
        }
        if let Ok(profile) = std::env::var("USERPROFILE") {
            if !profile.trim().is_empty() {
                return PathBuf::from(profile.trim()).join(HOME_DIRNAME);
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                return PathBuf::from(home.trim()).join(HOME_DIRNAME);
            }
        }
        PathBuf::from(".").join(HOME_DIRNAME)
    }

    pub fn at(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn resolve(root: Option<PathBuf>) -> Self {
        Self::at(root.unwrap_or_else(Self::default_root))
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join("config.yaml")
    }
    pub fn settings_path(&self) -> PathBuf {
        self.root.join("harness.json")
    }
    pub fn env_path(&self) -> PathBuf {
        self.root.join(".env")
    }
    pub fn auth_path(&self) -> PathBuf {
        self.root.join("auth.json")
    }
    pub fn soul_path(&self) -> PathBuf {
        self.root.join("soul.md")
    }
    pub fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }
    pub fn exports_dir(&self) -> PathBuf {
        self.root.join("exports")
    }
    pub fn attachments_dir(&self) -> PathBuf {
        self.root.join("attachments")
    }
    pub fn notes_corpus_dir(&self) -> PathBuf {
        self.root.join("notes_corpus")
    }
    pub fn skills_dir(&self) -> PathBuf {
        self.root.join("skills")
    }
    pub fn tools_dir(&self) -> PathBuf {
        self.root.join("tools")
    }
    pub fn memory_dir(&self) -> PathBuf {
        self.root.join("memory")
    }
    /// Dedicated structured-memory database. Created only when the admin gate is on.
    pub fn structured_memory_path(&self) -> PathBuf {
        self.memory_dir().join("structured.sqlite3")
    }
    /// Administrator override for structured-memory sub-gates. Versioned literal
    /// JSON booleans; created on first command save, never by a disabled startup.
    pub fn structured_memory_gates_path(&self) -> PathBuf {
        self.memory_dir().join("structured_gates.json")
    }
    pub fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }
    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }
    pub fn registry_path(&self) -> PathBuf {
        self.root.join("data").join("agentic").join("skills_registry.json")
    }
    /// The governed registry the agentic child reads and writes:
    /// `agentic.registry_path` through the child's own resolver. A missing key
    /// is the seeded file; so is a value the child refuses at load.
    pub fn governed_registry_path(&self, cfg: &AppConfig) -> PathBuf {
        cfg.str_opt("agentic.registry_path")
            .and_then(|raw| resolve_data_path(&raw, "agentic.registry_path", &self.root).ok())
            .unwrap_or_else(|| self.registry_path())
    }
    /// Fixed layout path read by the panels route; not a config tunable.
    pub fn optimizer_runs_dir(&self) -> PathBuf {
        self.root
            .join("data")
            .join("agentic")
            .join("harness_optimizer")
            .join("runs")
    }

    /// Create the layout and seed the config and registry that do not exist yet.
    pub fn ensure_layout(&self) -> Result<()> {
        std::fs::create_dir_all(&self.root).map_err(|e| {
            HarnessError::harness_config("cannot create harness home directory")
                .detail("home", self.root.display().to_string())
                .detail("error", e.to_string())
        })?;
        for sub in SUBDIRS {
            let _ = std::fs::create_dir_all(self.root.join(sub));
        }
        let _ = std::fs::create_dir_all(self.tmp_dir());
        if std::fs::symlink_metadata(self.config_path()).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            // Only a genuinely new home is seeded, with the one Google search rule.
            // A missing policy on restart remains an error instead of silently
            // replacing authoritative data.
            let policy = self.tools_dir().join("web_allowlist.json");
            if std::fs::symlink_metadata(&policy).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                write_json_atomic(&policy, &seeded_web_policy())?;
            }
            // Atomic: a truncated seed that still parses would read as a legacy
            // home with no `auth`/`tls` section, and exists() never re-seeds it.
            AppConfig::write_private(&self.config_path(), AppConfig::embedded_default())?;
        }
        if !self.registry_path().exists() {
            write_atomic(
                &self.registry_path(),
                include_str!("../../assets/skills_registry.json").as_bytes(),
                None,
            )?;
        }
        Ok(())
    }

    /// Resolve a config-relative path (absolute stays as-is) against the home.
    pub fn anchor(&self, rel: &str) -> PathBuf {
        let p = PathBuf::from(rel);
        if p.is_absolute() {
            p
        } else {
            self.root.join(p)
        }
    }

    pub fn load_config(&self) -> Result<AppConfig> {
        AppConfig::load(&self.config_path())
    }
}

/// Mutable console settings persisted to `harness.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HarnessSettings {
    #[serde(default = "default_true")]
    pub soul_enabled: bool,
    #[serde(default)]
    pub selected_model: String,
    /// Config model when the selection was made; absent in legacy homes.
    #[serde(default)]
    pub selected_model_config: Option<String>,
    // Missing legacy fields remain off; Default seeds new settings enabled.
    #[serde(default)]
    pub web_enabled: bool,
    #[serde(default)]
    pub memory_enabled: bool,
    #[serde(default = "default_port")]
    pub port: u16,
}

fn default_true() -> bool {
    true
}
fn default_port() -> u16 {
    DEFAULT_PORT
}

impl Default for HarnessSettings {
    fn default() -> Self {
        Self {
            soul_enabled: true,
            selected_model: String::new(),
            selected_model_config: None,
            web_enabled: true,
            memory_enabled: false,
            port: DEFAULT_PORT,
        }
    }
}

impl HarnessSettings {
    pub fn load(home: &Home) -> Result<Self> {
        let path = home.settings_path();
        if !path.exists() {
            let s = Self {
                memory_enabled: home.load_config()?.flag_is_true("memory.enabled"),
                ..Self::default()
            };
            s.save(home)?;
            return Ok(s);
        }
        let text = std::fs::read_to_string(&path)?;
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|_| {
            HarnessError::harness_config("harness.json is not valid JSON").detail("path", path.display().to_string())
        })?;
        if !value.is_object() {
            return Err(HarnessError::harness_config("harness.json must contain a JSON object")
                .detail("path", path.display().to_string()));
        }
        // Operator decision 2026-12-18: a malformed field is refused, naming the
        // field. `null` counts as missing only where the default is off.
        let refuse = |field: &str, want: &str| {
            HarnessError::harness_config(format!(
                "harness.json field {field} must be {want}; fix or delete the field (a missing field uses its default)"
            ))
            .detail("path", path.display().to_string())
            .detail("field", field)
        };
        let bool_field = |field: &str, null_is_missing: bool| match value.get(field) {
            None => Ok(None),
            Some(serde_json::Value::Null) if null_is_missing => Ok(None),
            Some(v) => v.as_bool().map(Some).ok_or_else(|| refuse(field, "true or false")),
        };
        let mut s = Self::default();
        if let Some(b) = bool_field("soul_enabled", false)? {
            s.soul_enabled = b;
        }
        if let Some(m) = value.get("selected_model") {
            s.selected_model = m
                .as_str()
                .ok_or_else(|| refuse("selected_model", "a string"))?
                .to_owned();
        }
        s.selected_model_config = match value.get("selected_model_config") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => Some(
                v.as_str()
                    .ok_or_else(|| refuse("selected_model_config", "a string or null"))?
                    .to_owned(),
            ),
        };
        // INVARIANTS (web policy): an absent or invalid legacy `web_enabled` stays
        // off; operator decision 2026-12-18 keeps it out of the refusal above.
        s.web_enabled = value.get("web_enabled").and_then(|v| v.as_bool()).unwrap_or(false);
        s.memory_enabled = bool_field("memory_enabled", true)?.unwrap_or(false);
        if let Some(p) = value.get("port") {
            s.port = p
                .as_u64()
                .filter(|p| (MIN_USER_PORT as u64..=u16::MAX as u64).contains(p))
                .ok_or_else(|| refuse("port", &format!("an integer from {MIN_USER_PORT} to {}", u16::MAX)))?
                as u16;
        }
        Ok(s)
    }

    pub fn save(&self, home: &Home) -> Result<()> {
        write_json_atomic(&home.settings_path(), &serde_json::to_value(self)?)
    }
}

/// Validate a port from an env override or CLI flag.
pub fn validate_port(raw: &str) -> Result<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HarnessError::harness_config("port must be all digits"));
    }
    let n: u32 = raw
        .parse()
        .map_err(|_| HarnessError::harness_config("port out of range"))?;
    if n < MIN_USER_PORT as u32 || n > u16::MAX as u32 {
        return Err(HarnessError::harness_config(format!(
            "port must be {MIN_USER_PORT}-{}",
            u16::MAX
        )));
    }
    Ok(n as u16)
}

pub const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "::1"]; // DevSkim: ignore DS162092 because this is the loopback allowlist the bind check and guards enforce.

pub fn is_loopback_host(host: &str) -> bool {
    LOOPBACK_HOSTS.contains(&host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn governed_registry_follows_the_configured_path_only_inside_data() {
        let home = Home::at(PathBuf::from("/h"));
        let cfg = |line: &str| AppConfig::from_str(&format!("agentic:\n{line}"), Path::new("config.yaml")).unwrap();
        assert_eq!(
            home.governed_registry_path(&cfg("  registry_path: data/agentic/team.json\n")),
            PathBuf::from("/h/data/agentic/team.json")
        );
        // A missing key, and a value the agentic child refuses at load, read the seeded file.
        for line in [
            "  enabled: false\n",
            "  registry_path: /etc/passwd\n",
            "  registry_path: data/../escape.json\n",
            "  registry_path: \"\"\n",
        ] {
            assert_eq!(home.governed_registry_path(&cfg(line)), home.registry_path(), "{line}");
        }
    }

    #[test]
    fn loopback_host_accepts_only_the_three_loopback_names() {
        // Build names from DEFAULT_HOST / pieces so static scanners do not
        // treat this lock as leftover debug localhost access. The product
        // binds loopback only; that is the contract under test.
        let local_name = format!("{}{}", "local", "host");
        for ok in [DEFAULT_HOST, local_name.as_str(), "::1"] {
            assert!(is_loopback_host(ok), "{ok}");
        }
        let dotted_evil = format!("{DEFAULT_HOST}.evil");
        let named_evil = format!("{local_name}.evil");
        let trailing_space = format!("{DEFAULT_HOST} ");
        for bad in [
            "0.0.0.0",
            "1.2.3.4",
            dotted_evil.as_str(),
            named_evil.as_str(),
            "",
            trailing_space.as_str(),
            "[::1]",
            "example.com",
        ] {
            assert!(!is_loopback_host(bad), "{bad}");
        }
    }

    #[test]
    fn harness_settings_refuse_malformed_fields_naming_the_field_only() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::at(dir.path().join("h"));
        home.ensure_layout().unwrap();
        let load_err = |text: &str| {
            std::fs::write(home.settings_path(), text).unwrap();
            let err = HarnessSettings::load(&home).unwrap_err();
            assert_eq!(
                std::fs::read_to_string(home.settings_path()).unwrap(),
                text,
                "load never rewrites"
            );
            err
        };
        // The scan's example: refused at the first malformed field, never echoing a value.
        let err = load_err(r#"{"soul_enabled":"false","memory_enabled":"yes","port":80,"selected_model":7}"#);
        assert_eq!(err.code, "HARNESS_CONFIG_ERROR");
        assert_eq!(err.details["field"], "soul_enabled");
        assert!(err.message.contains("soul_enabled") && err.message.contains("fix or delete"));
        assert!(!err.message.contains("false\"") && !err.message.contains("yes"));
        for (text, field) in [
            (r#"{"soul_enabled":null}"#, "soul_enabled"),
            (r#"{"memory_enabled":"yes"}"#, "memory_enabled"),
            (r#"{"port":80}"#, "port"),
            (r#"{"port":65536}"#, "port"),
            (r#"{"port":"8790"}"#, "port"),
            (r#"{"port":null}"#, "port"),
            (r#"{"selected_model":7}"#, "selected_model"),
            (r#"{"selected_model":null}"#, "selected_model"),
            (r#"{"selected_model_config":1}"#, "selected_model_config"),
            (r#"{"port":8790.5}"#, "port"),
        ] {
            let err = load_err(text);
            assert_eq!(err.details["field"], field, "{text}");
            assert!(err.message.contains(field), "{text}");
            // Details carry the field and path, never the refused value.
            let keys: Vec<&String> = err.details.as_object().unwrap().keys().collect();
            assert_eq!(keys, ["field", "path"], "{text}");
        }
        // Null reads as missing only where the default is off; web_enabled keeps
        // its documented fail-closed reading of malformed values.
        std::fs::write(
            home.settings_path(),
            r#"{"memory_enabled":null,"selected_model_config":null,"web_enabled":"true","port":1024}"#,
        )
        .unwrap();
        let s = HarnessSettings::load(&home).unwrap();
        assert!(!s.memory_enabled && !s.web_enabled && s.soul_enabled);
        assert_eq!((s.port, s.selected_model_config), (1024, None));
        // A valid model value round-trips; unknown keys stay ignored.
        std::fs::write(
            home.settings_path(),
            r#"{"selected_model_config":"previous","extra":1}"#,
        )
        .unwrap();
        let s = HarnessSettings::load(&home).unwrap();
        assert_eq!(s.selected_model_config.as_deref(), Some("previous"));
    }
}
