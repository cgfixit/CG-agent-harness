//! Exercise the actual seed, without the protocol fixture's budget overrides.
use std::collections::BTreeSet;
use std::path::Path;

use cgagentharness::common::config::AppConfig;

fn shipped() -> AppConfig {
    AppConfig::from_str(AppConfig::embedded_default(), Path::new("config.yaml")).unwrap()
}

#[tokio::test]
async fn shipped_local_model_settings_are_nested_and_effective() {
    let cfg = shipped();
    assert!(cfg.get("local_llm").is_none());
    assert!(cfg.get("models.local_llm").is_some());
    let backend = cgagentharness::llm::backend::resolve_local_backend(&cfg).await.unwrap();
    assert_eq!(backend.reasoning_effort.as_deref(), Some("none"));
    assert!(cfg.flag_is_true("models.local_llm.auto_tune"));
    assert!(cfg.flag_is_true("models.local_llm.warmup.enabled"));
    assert_eq!(cfg.f64_or("models.local_llm.timeout_sec", 720.0), 1800.0);
    assert_eq!(
        cgagentharness::server::compaction::reply_reservation(&backend, 4096),
        4096
    );
}

#[test]
fn shipped_web_and_workspace_settings_validate_for_a_fresh_home() {
    let cfg = shipped();
    let web = cgagentharness::server::web_search::Limits::load(&cfg).unwrap();
    assert_eq!(web.chat_tool_calls, 30);
    let root = tempfile::tempdir().unwrap();
    let home = cgagentharness::common::home::Home::at(root.path().join("home"));
    home.ensure_layout().unwrap();
    let agentic = cgagentharness::agentic::config::load_agentic_config(&cfg, &home.root).unwrap();
    assert_eq!(
        agentic.deepagent.workspace_root,
        home.root.join("data/agentic/workspaces")
    );
    assert!(agentic.deepagent.workspace_root.is_dir());
    assert!(!agentic.enabled);
    assert!(!agentic.deepagent.enabled);
    assert!(!agentic.deepagent.allow_git_write_tools);
}

/// #675: an unattended `/loop` stops on a finite turn and token budget out of
/// the box. `0` stays an explicit opt-in to unlimited. #1225: a home whose file
/// lacks the key gets the same finite budget, not an unlimited run.
#[test]
fn shipped_loop_budgets_are_finite_and_a_missing_key_gets_them() {
    use cgagentharness::server::config_reload::LoopLimits;
    let shipped = LoopLimits::load(&shipped()).unwrap();
    assert_eq!(
        shipped,
        LoopLimits {
            max_turns: 200,
            max_total_completion_tokens: 200_000,
            max_failures: 5,
            cooldown_ms: 2000,
        }
    );
    let absent = LoopLimits::load(&AppConfig::from_str("{}", Path::new("config.yaml")).unwrap()).unwrap();
    assert_eq!(absent, shipped, "a missing key gets the shipped budget");
    assert!(!absent.is_unbounded());
}

#[test]
fn shipped_tuning_values_are_preserved() {
    let cfg = shipped();
    assert_eq!(cgagentharness::server::compaction::summary_max_tokens(&cfg), 1500);
    let limits = cgagentharness::server::structured_memory::Limits::from_config(&cfg);
    assert_eq!(limits.max_proposals_per_owner, 50);
    assert_eq!(
        cfg.get("structured_memory.suggestion_mode").unwrap().as_str(),
        Some("both")
    );
    assert_eq!(cfg.bool_opt("chat.compact_follow_window"), Some(false));
    assert_eq!(cfg.u64_or("chat.compact_keep_messages", 8), 10);
    assert_eq!(cfg.u64_or("models.local_llm.max_tokens", 4096), 4096);
}

#[test]
fn configured_regexes_match_normal_whitespace() {
    let cfg = shipped();
    let patterns = cfg.str_list("policy.prompt_filter.banned_patterns");
    let scanner = cgagentharness::common::injection::Scanner::from_patterns(patterns.iter().map(String::as_str));
    assert!(!scanner.scan("execute command").is_empty());
    let pattern = cfg
        .str_list("policy.privacy.redact_secrets_like")
        .into_iter()
        .find(|pattern| pattern.starts_with("Bearer"))
        .unwrap();
    assert!(regex::Regex::new(&pattern)
        .unwrap()
        .is_match("Bearer harmless_review_canary_123"));
    let redactors = cgagentharness::common::audit::Redactors::from_config(&cfg);
    assert_eq!(
        redactors.redact("Bearer harmless_review_canary_123"),
        "[REDACTED_SECRET]"
    );
}

fn model_tags(node: &serde_yaml_ng::Value, out: &mut BTreeSet<String>) {
    match node {
        serde_yaml_ng::Value::Mapping(map) => {
            for (key, value) in map {
                match (key.as_str(), value.as_str()) {
                    (Some("model"), Some(tag)) if !tag.is_empty() => {
                        out.insert(tag.to_string());
                    }
                    _ => model_tags(value, out),
                }
            }
        }
        serde_yaml_ng::Value::Sequence(items) => items.iter().for_each(|item| model_tags(item, out)),
        _ => {}
    }
}

fn source_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            // Bakeoff reports and corpora record which tags were measured.
            if !path.ends_with("scripts/bakeoff") {
                source_files(&path, out);
            }
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ["rs", "py", "sh", "mjs", "js"].contains(&ext))
        {
            out.push(path);
        }
    }
}

/// A shipped model change fails here, once, by name (#685). Tests and scripts
/// read tags from the config (`common::shipped_str`, or a key-matching edit in
/// scripts) instead of quoting them.
#[test]
fn shipped_model_tags_are_read_from_the_config_not_copied() {
    let mut tags = BTreeSet::new();
    model_tags(&shipped().raw, &mut tags);
    assert!(tags.len() >= 3, "{tags:?}");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    source_files(&root.join("tests"), &mut files);
    source_files(&root.join("scripts"), &mut files);
    let mut copies = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        for (index, line) in text.lines().enumerate() {
            for tag in &tags {
                if ['"', '\'', '`'].iter().any(|q| line.contains(&format!("{q}{tag}{q}"))) {
                    let path = file.strip_prefix(root).unwrap().display();
                    copies.push(format!("{path}:{}: {tag}", index + 1));
                }
            }
        }
    }
    assert!(
        copies.is_empty(),
        "read these shipped model tags from assets/config.default.yaml instead of copying them:\n{}",
        copies.join("\n")
    );
}

/// #1225 widened: a home whose `config.yaml` predates a numeric key gets the
/// value a new home is seeded with, never an older or stricter code fallback.
/// Each loader runs once on an empty file and once on the shipped seed; only
/// numbers are compared, since a missing switch reads as off by design
/// (`flag_is_true`). Any row listed here is a fallback that disagrees.
#[tokio::test]
async fn a_home_missing_a_numeric_key_gets_the_shipped_value() {
    use cgagentharness::common::config::{FLOAT_LIMITS, NUMERIC_LIMITS};
    use cgagentharness::llm::cloud_chat::CloudChat;
    use cgagentharness::server::{config_reload::RuntimeLimits, diag_reader::DiagConfig, mcp::McpRuntime, state};
    let shipped = shipped();
    let empty = AppConfig::from_str("{}", Path::new("config.yaml")).unwrap();
    // `mcp` absent disables MCP outright; an empty mapping reaches its limits.
    let empty_mcp = AppConfig::from_str("mcp: {}", Path::new("config.yaml")).unwrap();
    let backend = cgagentharness::llm::backend::resolve_local_backend(&shipped)
        .await
        .unwrap();
    let mut drift = Vec::new();
    let mut check = |key: &str, missing: String, seeded: String| {
        if missing != seeded {
            drift.push(format!("{key}: missing key reads {missing}, shipped {seeded}"));
        }
    };
    for row in NUMERIC_LIMITS {
        check(
            row.key,
            empty.limit(row.key).to_string(),
            shipped.limit(row.key).to_string(),
        );
    }
    for row in FLOAT_LIMITS {
        check(
            row.key,
            empty.limit_f64(row.key).to_string(),
            shipped.limit_f64(row.key).to_string(),
        );
    }
    let limits = |cfg: &AppConfig| RuntimeLimits::load(cfg, &backend, None).unwrap();
    let (missing, seeded) = (limits(&empty), limits(&shipped));
    check(
        "api.rate_limit",
        format!("{:?}", missing.api),
        format!("{:?}", seeded.api),
    );
    check(
        "api.harness_loop_rate_limit",
        format!("{:?}", missing.loop_rate),
        format!("{:?}", seeded.loop_rate),
    );
    check(
        "api.harness_loop_rate_limit.max_tokens",
        missing.loop_max_tokens.to_string(),
        seeded.loop_max_tokens.to_string(),
    );
    check(
        "loop",
        format!("{:?}", missing.loop_limits),
        format!("{:?}", seeded.loop_limits),
    );
    // why: operator decision (2026-12-26): web.follow_permitted_redirects ships on, but it
    // is a literal-true switch, not a number: a home whose file lacks the key keeps it off
    // (`permitted_redirects_ship_on_and_a_missing_key_stays_off`). Every other web limit
    // must still read the shipped value when its key is missing.
    assert!(seeded.web.follow_permitted_redirects && !missing.web.follow_permitted_redirects);
    let numeric_web = |limits: &cgagentharness::server::web_search::Limits| {
        let mut limits = limits.clone();
        limits.follow_permitted_redirects = false;
        format!("{limits:?}")
    };
    check("web", numeric_web(&missing.web), numeric_web(&seeded.web));
    let auth = |cfg: &AppConfig| state::auth_operation_concurrency(cfg).unwrap().to_string();
    check("auth.max_concurrent_operations", auth(&empty), auth(&shipped));
    let uploads = |cfg: &AppConfig| state::upload_concurrency(cfg).unwrap().to_string();
    check("attachments.max_concurrent_uploads", uploads(&empty), uploads(&shipped));
    let body = |cfg: &AppConfig| format!("{:?}", state::upload_body_timeout(cfg).unwrap());
    check("attachments.body_timeout_sec", body(&empty), body(&shipped));
    let mcp = |cfg: &AppConfig| {
        let runtime = McpRuntime::from_config(cfg).unwrap();
        format!("{:?} {}", runtime.timeout, runtime.max_result_bytes)
    };
    check("mcp.timeout_sec, mcp.max_result_bytes", mcp(&empty_mcp), mcp(&shipped));
    let diag = |cfg: &AppConfig| {
        let d = DiagConfig::from_config(cfg).unwrap();
        format!("{} {} {}", d.max_lines, d.max_bytes, d.inject_max_chars)
    };
    check("diagnostics.logs_max_*", diag(&empty), diag(&shipped));
    // The effective limits of both cloud providers, as a chat would use them.
    let cloud = |cfg: &AppConfig, model: &str| {
        let status = CloudChat::from_config(cfg).unwrap().selection_status(model).unwrap();
        let limits = &status["tuning_profile"];
        ["max_output_tokens", "timeout_sec", "count_timeout_sec"].map(|key| limits[key].to_string())
    };
    for provider in ["grok", "claude"] {
        let model = shipped.str_or(&format!("models.cloud_chat.{provider}.model"), "");
        // Only the model is set, so every shared limit is a missing key.
        let absent = AppConfig::from_str(
            &format!("models: {{cloud_chat: {{{provider}: {{model: {model}}}}}}}"),
            Path::new("config.yaml"),
        )
        .unwrap();
        check(
            &format!("models.cloud_chat max_tokens, timeout_sec, count_timeout_sec ({provider})"),
            format!("{:?}", cloud(&absent, &model)),
            format!("{:?}", cloud(&shipped, &model)),
        );
    }
    assert!(
        drift.is_empty(),
        "code fallbacks disagree with the shipped seed:\n{}",
        drift.join("\n")
    );
}
