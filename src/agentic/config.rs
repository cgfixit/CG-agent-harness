//! Validated `agentic:` block, port of `agentic/config.py`.
//! Data paths are forced under `<home>/data/`; the local planner URL must be
//! loopback; an enabled cloud provider with the master cloud gate off is a
//! config ERROR, not a silent no-op.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use crate::common::config::AppConfig;
use crate::common::errors::{HarnessError, Result};
use crate::llm::backend::is_loopback_url;

pub const DEFAULT_REPO: &str = "";
pub const DEFAULT_ALLOWED_READ_OPS: [&str; 6] =
    ["pr_view", "pr_list", "pr_diff", "issue_view", "issue_list", "repo_view"];
pub const DEFAULT_PROTECTED_WRITE_PATH_PREFIXES: [&str; 24] = [
    "tests/",
    "conftest.py",
    ".github/",
    ".git/",
    "pyproject.toml",
    "setup.cfg",
    "pytest.ini",
    ".ruff.toml",
    "ruff.toml",
    "tox.ini",
    "noxfile.py",
    ".claude/",
    ".codex/",
    "config.yaml",
    "AGENTS.md",
    "CLAUDE.md",
    "Cargo.toml",
    "Cargo.lock",
    "deny.toml",
    "rustfmt.toml",
    // why: Cargo merges the clone's own .cargo/config.toml with the prepared
    // `--config`, so `target.<triple>.runner` could replace every test binary.
    ".cargo/",
    ".rustfmt.toml",
    "clippy.toml",
    ".clippy.toml",
];
/// Conservative default-on READ basename deny-list. Patterns match the final
/// path segment after name-equivalence folding; `*` is the only wildcard
/// (zero or more characters). This is not a secret scanner — secrets can use
/// arbitrary names — and the clone jail is a path-escape control, not a
/// secrets control. Operators may override the list in config.yaml.
pub const DEFAULT_DENIED_READ_BASENAMES: [&str; 12] = [
    ".env",
    ".env.*",
    "*.pem",
    "id_rsa",
    "id_rsa*",
    "id_ed25519*",
    "id_ecdsa*",
    "credentials*",
    "credentials.json",
    ".npmrc",
    ".netrc",
    "*.p12",
];
pub const DEFAULT_MAX_WRITE_BUDGET_BYTES: u64 = 100_000;
pub const DEFAULT_MAX_HANDOFF_CHARS: usize = 200_000;
pub const DEFAULT_PLANNER_TIMEOUT_SEC: u64 = 720;
pub const DEFAULT_PLANNER_MAX_TOKENS: u64 = 3072;
/// The console shim gives one `real-repo-run` a fixed budget for everything
/// outside planner and check time (`shim::REAL_REPO_RUN_OVERHEAD_SEC`; the
/// two are pinned equal by `tests/invariant_guard.rs`, I6 forbids importing
/// it). The child's pre-planner bounds (`setup_bounds_sec`) must stay below
/// it, or a slow gh ends as a shim kill (504 `AGENTIC_TIMEOUT`) with no child
/// record. `gh_timeout_sec` and `gh_retries` are the only operator inputs to
/// that sum, so a pair whose bounds reach the budget is refused at load.
pub const REAL_REPO_RUN_SETUP_BUDGET_SEC: u64 = 900;
pub const VALID_DEEPAGENT_PROVIDERS: [&str; 2] = ["ollama", "openai_compatible"];
pub const CLOUD_PROVIDERS: [&str; 2] = ["grok", "claude"];
const SHELL_METACHARS: &str = ";|&$`<>(){}[]!*?\"'\\\n\r\t ";

pub fn cloud_key_env(provider: &str) -> Option<&'static str> {
    match provider {
        "grok" => Some("GROK_API_KEY"),
        "claude" => Some("ANTHROPIC_API_KEY"),
        _ => None,
    }
}

pub fn repo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9_.-]*/[A-Za-z0-9][A-Za-z0-9_.-]*\z").expect("static regex"))
}

fn cfg_err(message: impl Into<String>) -> HarnessError {
    HarnessError::agentic_config(message)
}

fn no_shell_metachars(value: &str, field: &str) -> Result<()> {
    let bad: Vec<char> = value.chars().filter(|c| SHELL_METACHARS.contains(*c)).collect();
    if !bad.is_empty() {
        return Err(cfg_err(format!("{field} contains forbidden characters")).detail("field", field));
    }
    Ok(())
}

// One resolver for the child and the console that lists its registry.
pub use crate::common::home::{lexical_normalize, resolve_data_path};

#[derive(Debug, Clone, PartialEq)]
pub struct CloudProviderConfig {
    pub enabled: bool,
    pub model: String,
}

#[derive(Debug, Clone)]
pub struct DeepAgentConfig {
    pub enabled: bool,
    pub provider: String,
    pub base_url: String,
    pub model: String,
    pub workspace_root: PathBuf,
    pub allow_cloud_providers: bool,
    pub providers: BTreeMap<String, CloudProviderConfig>,
    pub allow_git_write_tools: bool,
    pub protected_write_paths: Vec<String>,
    pub denied_read_basenames: Vec<String>,
    pub max_write_budget_bytes: u64,
    pub max_handoff_chars: usize,
    pub planner_timeout_sec: u64,
    pub planner_max_tokens: u64,
    pub scan_code_shape: bool,
    pub retrieval: RetrievalConfig,
}

#[derive(Debug, Clone)]
pub struct RetrievalConfig {
    pub enabled: bool,
    pub max_files: usize,
    pub max_index_bytes: usize,
    pub top_k: usize,
    pub excerpt_lines: usize,
    pub token_budget: usize,
}

impl RetrievalConfig {
    fn load(cfg: &AppConfig) -> Result<Self> {
        let bound = |name: &str, default, min, max| -> Result<usize> {
            let key = format!("agentic.deepagent_github.retrieval.{name}");
            let value = match cfg.get(&key) {
                None => default,
                Some(v) => v.as_u64().ok_or_else(|| cfg_err(format!("{key} must be an integer")))?,
            };
            if !(min..=max).contains(&value) {
                return Err(cfg_err(format!("{key} must be {min}..={max}")));
            }
            Ok(value as usize)
        };
        Ok(Self {
            enabled: cfg.flag_is_true("agentic.deepagent_github.retrieval.enabled"),
            max_files: bound("max_files", 256, 1, 1024)?,
            max_index_bytes: bound("max_index_bytes", 2_000_000, 1, 16_000_000)?,
            top_k: bound("top_k", 3, 1, 8)?,
            excerpt_lines: bound("excerpt_lines", 40, 1, 200)?,
            token_budget: bound("token_budget", 2048, 256, 8192)?,
        })
    }
}

#[cfg(test)]
mod retrieval_tests {
    use super::*;

    #[test]
    fn retrieval_defaults_are_off_and_limits_are_strict() {
        let parse = |yaml: &str| {
            let cfg = AppConfig::from_str(yaml, Path::new("config.yaml")).unwrap();
            RetrievalConfig::load(&cfg)
        };
        assert!(!parse("{}").unwrap().enabled);
        assert!(
            !parse("agentic: {deepagent_github: {retrieval: {enabled: 'true'}}}")
                .unwrap()
                .enabled
        );
        for (field, values) in [
            ("max_files", ["0", "1025", "'4'", "null"]),
            ("max_index_bytes", ["0", "16000001", "true", "null"]),
            ("top_k", ["0", "9", "1.5", "null"]),
            ("excerpt_lines", ["0", "201", "false", "null"]),
            ("token_budget", ["255", "8193", "'2048'", "null"]),
        ] {
            for value in values {
                assert!(
                    parse(&format!(
                        "agentic: {{deepagent_github: {{retrieval: {{{field}: {value}}}}}}}"
                    ))
                    .is_err(),
                    "{field}={value}"
                );
            }
        }
    }
}

#[cfg(test)]
mod provider_tests {
    use super::*;

    fn load(providers: &str) -> Result<AgenticConfig> {
        let yaml = format!("agentic: {{deepagent_github: {{allow_cloud_providers: true, providers: {providers}}}}}");
        let cfg = AppConfig::from_str(&yaml, Path::new("config.yaml")).unwrap();
        load_agentic_config(&cfg, tempfile::tempdir().unwrap().path())
    }

    /// An enabled provider with no string model used to load with `model: ""`,
    /// so a consented cloud run cloned and sent the repository context in a
    /// request the provider must reject. The field is named, never its value.
    #[test]
    fn a_provider_model_is_a_string_and_an_enabled_provider_names_one() {
        let ok = load("{claude: {enabled: true, model: claude-opus-5-5}, grok: {model: grok-4.6}}").unwrap();
        assert_eq!(ok.deepagent.cloud_provider("claude").unwrap().model, "claude-opus-5-5");
        assert!(ok.deepagent.cloud_provider("grok").is_none());
        assert!(load("{claude: {enabled: false}, grok: null}").is_ok());
        for (providers, field) in [
            ("{claude: {enabled: true}}", "providers.claude.model"),
            ("{claude: {enabled: true, model: ''}}", "providers.claude.model"),
            (
                "{claude: {enabled: true, modle: claude-opus-5-5}}",
                "providers.claude.model",
            ),
            ("{grok: {enabled: true, model: 4.6}}", "providers.grok.model"),
            ("{grok: {model: [grok]}}", "providers.grok.model"),
            ("{claude: true}", "providers.claude"),
        ] {
            let error = load(providers).expect_err(providers);
            assert!(error.message.contains(field), "{providers}: {}", error.message);
            assert!(
                !error.message.contains("4.6") && !error.message.contains("grok]"),
                "{}",
                error.message
            );
        }
    }
}

impl DeepAgentConfig {
    /// A provider's config only when BOTH the master cloud gate and its own flag are true.
    pub fn cloud_provider(&self, name: &str) -> Option<&CloudProviderConfig> {
        if !self.allow_cloud_providers {
            return None;
        }
        self.providers.get(name).filter(|p| p.enabled)
    }
}

#[derive(Debug, Clone)]
pub struct AgenticConfig {
    pub enabled: bool,
    pub repo: String,
    pub mode: String,
    pub writes_enabled: bool,
    pub gh_min_version: (u32, u32, u32),
    pub registry_path: PathBuf,
    pub allowed_read_ops: Vec<String>,
    pub gh_timeout_sec: u64,
    pub gh_retries: u32,
    /// `agentic.sandbox.allow_linux_netns_fallback` (literal `true` only; ships false).
    pub allow_linux_netns_fallback: bool,
    pub deepagent: DeepAgentConfig,
}

impl AgenticConfig {
    pub fn is_write_mode(&self) -> bool {
        self.mode == "write"
    }
}

fn bool_field(cfg: &AppConfig, key: &str, default: bool) -> Result<bool> {
    match cfg.get(key) {
        None | Some(serde_yaml_ng::Value::Null) => Ok(default),
        Some(serde_yaml_ng::Value::Bool(b)) => Ok(*b),
        Some(_) => Err(cfg_err(format!("{key} must be a boolean")).detail("field", key)),
    }
}

/// Wall-clock bounds of one `real-repo-run` before the planner starts, from
/// the constants the child uses: the `gh --version` check, the PR context
/// reads (pr_view plus pr_diff, the largest fetched shape), the clone, each
/// gh read retrying with backoff, then two validated git calls (the origin
/// check and the acceptance-manifest HEAD). The sandbox toolchain probe is left
/// out: it fits the slack at the shipped values, and counting it here would
/// refuse a `gh_timeout_sec` that already loads. Saturating: an extreme operator
/// value must refuse, not wrap. Constant time in `gh_retries`: once the clone
/// attempts alone reach the setup budget, that lower bound is returned without
/// summing per-retry backoff, so a `u32::MAX` retry count cannot stall a load.
pub fn setup_bounds_sec(gh_timeout_sec: u64, gh_retries: u32) -> u64 {
    use super::gh_client::{
        retry_backoff_sec, DEFAULT_CLONE_TIMEOUT_SEC, VERSION_CHECK_ATTEMPTS, VERSION_CHECK_RETRY_DELAY_SEC,
        VERSION_CHECK_TIMEOUT_SEC,
    };
    use super::git::VALIDATE_TIMEOUT_SEC as GIT_VALIDATE_TIMEOUT_SEC;
    use super::workspace::DEFAULT_GIT_WRITE_TIMEOUT_SEC;
    let attempts = u64::from(gh_retries) + 1;
    let clone_floor = attempts.saturating_mul(DEFAULT_CLONE_TIMEOUT_SEC);
    if clone_floor >= REAL_REPO_RUN_SETUP_BUDGET_SEC {
        return clone_floor;
    }
    let backoff = (1..=gh_retries).map(retry_backoff_sec).sum::<f64>().ceil() as u64;
    let gh_read = attempts.saturating_mul(gh_timeout_sec).saturating_add(backoff);
    let clone = attempts
        .saturating_mul(DEFAULT_CLONE_TIMEOUT_SEC)
        .saturating_add(backoff);
    let version_check = u64::from(VERSION_CHECK_ATTEMPTS) * VERSION_CHECK_TIMEOUT_SEC
        + u64::from(VERSION_CHECK_ATTEMPTS - 1) * VERSION_CHECK_RETRY_DELAY_SEC;
    let git_op = GIT_VALIDATE_TIMEOUT_SEC + DEFAULT_GIT_WRITE_TIMEOUT_SEC;
    version_check
        .saturating_add(gh_read.saturating_mul(2))
        .saturating_add(clone)
        .saturating_add(git_op * 2)
}

fn positive_int(cfg: &AppConfig, key: &str, default: u64) -> Result<u64> {
    match cfg.get(key) {
        None | Some(serde_yaml_ng::Value::Null) => Ok(default),
        Some(serde_yaml_ng::Value::Number(n)) => match n.as_i64() {
            Some(v) if v > 0 => Ok(v as u64),
            _ => Err(cfg_err(format!("{key} must be a positive integer"))),
        },
        Some(_) => Err(cfg_err(format!("{key} must be a positive integer"))),
    }
}

pub fn load_agentic_config(cfg: &AppConfig, home_root: &Path) -> Result<AgenticConfig> {
    let block = cfg.get("agentic").ok_or_else(|| {
        cfg_err("agentic: block missing from config.yaml").detail("hint", "Append the agentic: block to config.yaml.")
    })?;
    if !block.is_mapping() {
        return Err(cfg_err("agentic: block must be a mapping"));
    }
    let enabled = bool_field(cfg, "agentic.enabled", false)?;
    let repo = cfg.str_or("agentic.repo", DEFAULT_REPO);
    if repo.is_empty() && enabled {
        return Err(cfg_err("Select agentic.repo as owner/name before enabling coding"));
    }
    if !repo.is_empty() && !repo_re().is_match(&repo) {
        return Err(cfg_err("agentic.repo must match 'owner/name'").detail("received", repo.clone()));
    }
    no_shell_metachars(&repo, "agentic.repo")?;
    let mode = cfg.str_or("agentic.mode", "read");
    if mode != "read" && mode != "write" {
        return Err(cfg_err("agentic.mode must be 'read' or 'write'").detail("received", mode.clone()));
    }
    let writes_enabled = bool_field(cfg, "agentic.writes_enabled", false)?;
    let (major, minor, patch) = super::gh_client::DEFAULT_MIN_GH;
    let gh_min = cfg.str_or("agentic.gh_min_version", &format!("{major}.{minor}.{patch}"));
    let parts: Vec<u32> = gh_min.split('.').filter_map(|p| p.parse().ok()).collect();
    if parts.len() != 3 || gh_min.split('.').count() != 3 {
        return Err(cfg_err("agentic.gh_min_version must be 'X.Y.Z'").detail("received", gh_min.clone()));
    }
    let registry_path = resolve_data_path(
        &cfg.str_or("agentic.registry_path", "data/agentic/skills_registry.json"),
        "agentic.registry_path",
        home_root,
    )?;
    let mut allowed_read_ops = cfg.str_list("agentic.allowed_read_ops");
    if cfg.get("agentic.allowed_read_ops").is_none() {
        allowed_read_ops = DEFAULT_ALLOWED_READ_OPS.iter().map(|s| s.to_string()).collect();
    }
    let gh_timeout_sec = positive_int(cfg, "agentic.gh_timeout_sec", 30)?;
    let gh_retries = match cfg.get("agentic.gh_retries") {
        None | Some(serde_yaml_ng::Value::Null) => 2,
        Some(serde_yaml_ng::Value::Number(n)) => match n.as_i64() {
            Some(v) if (0..=i64::from(u32::MAX)).contains(&v) => v as u32,
            _ => return Err(cfg_err("agentic.gh_retries must be an integer >= 0")),
        },
        Some(_) => return Err(cfg_err("agentic.gh_retries must be an integer >= 0")),
    };
    let setup_bounds = setup_bounds_sec(gh_timeout_sec, gh_retries);
    if setup_bounds >= REAL_REPO_RUN_SETUP_BUDGET_SEC {
        return Err(cfg_err(format!(
            "agentic.gh_timeout_sec {gh_timeout_sec} with agentic.gh_retries {gh_retries} bounds the \
             pre-planner gh and git work at {setup_bounds}s or more, not below the console's fixed \
             {REAL_REPO_RUN_SETUP_BUDGET_SEC}s setup budget; lower one of them"
        )));
    }

    // deepagent_github
    let d = "agentic.deepagent_github";
    let provider = cfg.str_or(&format!("{d}.provider"), "ollama");
    if !VALID_DEEPAGENT_PROVIDERS.contains(&provider.as_str()) {
        return Err(
            cfg_err(format!("{d}.provider must be one of {VALID_DEEPAGENT_PROVIDERS:?}"))
                .detail("received", provider.clone()),
        );
    }
    let base_url = cfg.str_or(&format!("{d}.base_url"), "http://localhost:11434/v1");
    if base_url.trim().is_empty() {
        return Err(cfg_err(format!("{d}.base_url must be a non-empty string")));
    }
    let model = cfg.str_or(&format!("{d}.model"), "");
    no_shell_metachars(&base_url, &format!("{d}.base_url"))?;
    no_shell_metachars(&model, &format!("{d}.model"))?;
    if !is_loopback_url(&base_url) {
        return Err(cfg_err(format!(
            "{d}.base_url must be a loopback URL; it addresses the local model only"
        ))
        .detail("received", base_url.clone()));
    }
    let workspace_root = resolve_data_path(
        &cfg.str_or(&format!("{d}.workspace_root"), "data/agentic/workspaces"),
        &format!("{d}.workspace_root"),
        home_root,
    )?;
    let allow_cloud_providers = bool_field(cfg, &format!("{d}.allow_cloud_providers"), false)?;
    let mut providers = BTreeMap::new();
    if let Some(serde_yaml_ng::Value::Mapping(map)) = cfg.get(&format!("{d}.providers")) {
        for (k, v) in map {
            let name = k.as_str().unwrap_or("").to_string();
            if !CLOUD_PROVIDERS.contains(&name.as_str()) {
                return Err(cfg_err(format!("unknown {d}.providers entry '{name}'")).detail("received", name));
            }
            // A null entry stays a disabled provider, like an absent one.
            if !matches!(v, serde_yaml_ng::Value::Mapping(_) | serde_yaml_ng::Value::Null) {
                return Err(cfg_err(format!("{d}.providers.{name} must be a mapping")));
            }
            let enabled = matches!(v.get("enabled"), Some(serde_yaml_ng::Value::Bool(true)));
            if !matches!(v.get("enabled"), None | Some(serde_yaml_ng::Value::Bool(_))) {
                return Err(cfg_err(format!("{d}.providers.*.enabled must be a boolean")));
            }
            let pmodel = match v.get("model") {
                None | Some(serde_yaml_ng::Value::Null) => String::new(),
                Some(serde_yaml_ng::Value::String(model)) => model.clone(),
                Some(_) => return Err(cfg_err(format!("{d}.providers.{name}.model must be a string"))),
            };
            no_shell_metachars(&pmodel, &format!("{d}.providers.*.model"))?;
            // The request would carry `"model": ""` only after the clone and the
            // consented repository handoff; refuse it here instead.
            if enabled && pmodel.trim().is_empty() {
                return Err(cfg_err(format!(
                    "{d}.providers.{name}.model must name a model while the provider is enabled"
                )));
            }
            providers.insert(name, CloudProviderConfig { enabled, model: pmodel });
        }
    } else if cfg.get(&format!("{d}.providers")).is_some_and(|v| !v.is_null()) {
        return Err(cfg_err(format!("{d}.providers must be a mapping")));
    }
    if !allow_cloud_providers {
        let live: Vec<&String> = providers.iter().filter(|(_, p)| p.enabled).map(|(n, _)| n).collect();
        if !live.is_empty() {
            return Err(
                cfg_err(format!("{d}.providers enabled while allow_cloud_providers is false"))
                    .detail("enabled", serde_json::json!(live)),
            );
        }
    }
    let protected_write_paths = match cfg.get(&format!("{d}.protected_write_paths")) {
        None => DEFAULT_PROTECTED_WRITE_PATH_PREFIXES
            .iter()
            .map(|s| s.to_string())
            .collect(),
        Some(serde_yaml_ng::Value::Sequence(items)) => {
            let mut out = Vec::new();
            for it in items {
                match it.as_str() {
                    Some(s) if !s.is_empty() => out.push(s.to_string()),
                    _ => {
                        return Err(cfg_err(format!(
                            "{d}.protected_write_paths must be a list of non-empty strings"
                        )))
                    }
                }
            }
            out
        }
        Some(_) => {
            return Err(cfg_err(format!(
                "{d}.protected_write_paths must be a list of non-empty strings"
            )))
        }
    };
    let denied_read_basenames = match cfg.get(&format!("{d}.denied_read_basenames")) {
        None => DEFAULT_DENIED_READ_BASENAMES.iter().map(|s| s.to_string()).collect(),
        Some(serde_yaml_ng::Value::Sequence(items)) => {
            let mut out = Vec::new();
            for it in items {
                match it.as_str() {
                    Some(s) if !s.is_empty() => out.push(s.to_string()),
                    _ => {
                        return Err(cfg_err(format!(
                            "{d}.denied_read_basenames must be a list of non-empty strings"
                        )))
                    }
                }
            }
            out
        }
        Some(_) => {
            return Err(cfg_err(format!(
                "{d}.denied_read_basenames must be a list of non-empty strings"
            )))
        }
    };
    let deepagent = DeepAgentConfig {
        enabled: bool_field(cfg, &format!("{d}.enabled"), false)?,
        provider,
        base_url,
        model,
        workspace_root,
        allow_cloud_providers,
        providers,
        allow_git_write_tools: bool_field(cfg, &format!("{d}.allow_git_write_tools"), false)?,
        protected_write_paths,
        denied_read_basenames,
        max_write_budget_bytes: positive_int(
            cfg,
            &format!("{d}.max_write_budget_bytes"),
            DEFAULT_MAX_WRITE_BUDGET_BYTES,
        )?,
        max_handoff_chars: positive_int(cfg, &format!("{d}.max_handoff_chars"), DEFAULT_MAX_HANDOFF_CHARS as u64)?
            as usize,
        planner_timeout_sec: positive_int(cfg, &format!("{d}.planner_timeout_sec"), DEFAULT_PLANNER_TIMEOUT_SEC)?,
        planner_max_tokens: positive_int(cfg, &format!("{d}.planner_max_tokens"), DEFAULT_PLANNER_MAX_TOKENS)?,
        scan_code_shape: bool_field(cfg, &format!("{d}.scan_code_shape"), true)?,
        retrieval: RetrievalConfig::load(cfg)?,
    };
    Ok(AgenticConfig {
        enabled,
        repo,
        mode,
        writes_enabled,
        gh_min_version: (parts[0], parts[1], parts[2]),
        registry_path,
        allowed_read_ops,
        gh_timeout_sec,
        gh_retries,
        allow_linux_netns_fallback: cfg.flag_is_true("agentic.sandbox.allow_linux_netns_fallback"),
        deepagent,
    })
}
