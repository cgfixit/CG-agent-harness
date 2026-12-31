//! Subcommand bodies for the agentic CLI, port of `agentic/cli.py`'s `cmd_*`.
//! Exit codes: 0 ok, 2 failed, 3 env/config, 4 write refused.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::common::config::AppConfig;
use crate::common::errors::{HarnessError, Result};
use crate::llm::backend::resolve_reasoning_effort;

use super::cli::{
    deepagent_disabled_noop, disabled_noop, exit_code_for, heading, message_with_cause, Opts, EXIT_ENV, EXIT_FAIL,
    EXIT_OK, EXIT_REFUSED,
};
use super::cloud_proposer::{cloud_key_available, settings_for, CloudProposerClient};
use super::context::{self, blocking_context_findings, describe_findings};
use super::ctx::AgenticCtx;
use super::executor::{manifest, Check};
use super::gh_client::check_gh_version;
use super::governance::inspect_candidate_text;
use super::proposer::{LocalProposerClient, ProposerClient};
use super::real_repo_loop::{
    cap_reject_detail, exhausted_reject_code, finalize_real_repo_change, run_real_repo_loop, FinalizeParams,
    LoopParams, RealRepoLoopResult,
};
use super::registry::{SkillRegistry, SkillSpec};
use super::run_store::{
    load_run, new_run_id, require_approved_for_push, require_pending_decision, require_pushed_for_publish, save_run,
    RealRepoRunRecord, PENDING_DECISION,
};
use super::unslop::UnslopProbe;
use super::workspace::RepoWorkspace;
use super::writer::{execute_write, plan_write, DEFAULT_WRITE_TIMEOUT_SEC};

const MAX_LOOP_CONTEXT_CHARS: usize = 8_000;
const MAX_STATUS_DIFF_CHARS: usize = 20_000;
/// Mirrors the server's ceiling for a speed-derived planner timeout.
pub const MAX_PLANNER_TIMEOUT_SEC: u64 = 3_600;
/// Iterations a run takes without `--max-iterations`. The shim budgets the
/// same run with `REAL_REPO_RUN_DEFAULT_ITERATIONS`; the invariant guard pins both.
pub const DEFAULT_MAX_ITERATIONS: u64 = 3;

fn err(msg: &str) {
    eprintln!("  [error] {msg}");
}

fn kv(k: &str, v: impl std::fmt::Display) {
    println!("  {k:<18} {v}");
}

fn print_json(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

/// Persist closed exhausted-run diagnostics. `redacted_detail` is already redacted; this only caps it.
pub fn apply_exhausted_diagnostics(record: &mut RealRepoRunRecord, result: &RealRepoLoopResult, redacted_detail: &str) {
    record.status = "exhausted".into();
    record.iterations = result.iterations.len() as u64;
    record.reject_code = Some(exhausted_reject_code(result).to_string());
    record.reject_detail = Some(cap_reject_detail(redacted_detail));
}

pub fn dispatch(action: &str, cfg: &AppConfig, config_path: &Path, opts: &Opts) -> Result<u8> {
    let ctx = AgenticCtx::new(cfg.clone(), config_path)?;
    match action {
        "status" => cmd_status(&ctx),
        "test" => cmd_test(&ctx),
        "context" => cmd_context(&ctx, opts),
        "propose-skill" => cmd_propose_skill(&ctx, opts),
        "apply-skill" => cmd_apply_skill(&ctx, opts),
        "real-repo-run" => cmd_real_repo_run(&ctx, opts),
        "real-repo-runs" => cmd_real_repo_runs(&ctx),
        "real-repo-run-status" => cmd_real_repo_run_status(&ctx, opts),
        "real-repo-run-decide" => cmd_real_repo_run_decide(&ctx, opts),
        "real-repo-run-push" => cmd_real_repo_run_push(&ctx, opts),
        "real-repo-run-publish" => cmd_real_repo_run_publish(&ctx, opts),
        "real-repo-run-discard" => cmd_real_repo_run_discard(&ctx, opts),
        other => Err(HarnessError::agentic(format!("unknown subcommand: {other}"))),
    }
}

fn cmd_status(ctx: &AgenticCtx) -> Result<u8> {
    heading("CGagentHarness Agentic Status");
    kv("enabled", ctx.acfg.enabled);
    kv("repo", &ctx.acfg.repo);
    kv("mode", &ctx.acfg.mode);
    kv("writes_enabled", ctx.acfg.writes_enabled);
    kv(
        "gh_min_version",
        format!(
            "{}.{}.{}",
            ctx.acfg.gh_min_version.0, ctx.acfg.gh_min_version.1, ctx.acfg.gh_min_version.2
        ),
    );
    kv("registry_path", ctx.acfg.registry_path.display());
    kv("allowed_read_ops", ctx.acfg.allowed_read_ops.join(", "));
    kv("allow_linux_netns_fallback", ctx.acfg.allow_linux_netns_fallback);
    if !ctx.acfg.enabled {
        return Ok(disabled_noop());
    }
    match check_gh_version(ctx.acfg.gh_min_version) {
        Ok(v) => println!("  [ok] gh {}.{}.{}", v.0, v.1, v.2),
        Err(e) => err(&e.message),
    }
    match SkillRegistry::open(ctx) {
        Ok(reg) => {
            kv("registry_version", reg.version());
            let skills = reg.list_skills();
            kv(
                "skills",
                if skills.is_empty() {
                    "(none)".to_string()
                } else {
                    skills.join(", ")
                },
            );
        }
        Err(e) => err(&format!("Registry: {}", e.message)),
    }
    Ok(EXIT_OK)
}

fn cmd_test(ctx: &AgenticCtx) -> Result<u8> {
    if !ctx.acfg.enabled {
        return Ok(disabled_noop());
    }
    let mut passed = 0;
    let mut total = 0;
    let mut lines = Vec::new();
    let mut check = |name: &str, ok: bool, detail: &str| {
        total += 1;
        if ok {
            passed += 1;
        }
        lines.push(format!(
            "  [{}] {name}{}",
            if ok { "ok" } else { "FAIL" },
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        ));
    };
    check("config parsed", true, &ctx.config_path.display().to_string());
    check(
        "workspace_root under data/",
        ctx.acfg
            .deepagent
            .workspace_root
            .starts_with(ctx.home_root.join("data")),
        "",
    );
    match check_gh_version(ctx.acfg.gh_min_version) {
        Ok(v) => check("gh version", true, &format!("{}.{}.{}", v.0, v.1, v.2)),
        Err(e) => check("gh version", false, &e.message),
    }
    check("git on PATH", crate::common::process::which("git").is_some(), "");
    match super::executor::production_sandbox(ctx.acfg.allow_linux_netns_fallback) {
        Ok(s) => check("hard sandbox", true, s.name()),
        Err(e) => check("hard sandbox", false, &e.message),
    }
    check(
        "injection scanner",
        !ctx.scanner.is_empty(),
        &format!("{} patterns", ctx.scanner.len()),
    );
    heading(&format!("Self-test: {passed}/{total} passed"));
    for l in lines {
        println!("{l}");
    }
    Ok(if passed == total { EXIT_OK } else { EXIT_FAIL })
}

fn fetch_bundle(ctx: &AgenticCtx, opts: &Opts, include_diff: bool) -> Result<Value> {
    if let Some(pr) = opts.get("pr") {
        let n: i64 = pr
            .parse()
            .map_err(|_| HarnessError::agentic("--pr must be an integer"))?;
        context::fetch_pr_context(ctx, n, include_diff)
    } else if let Some(issue) = opts.get("issue") {
        let n: i64 = issue
            .parse()
            .map_err(|_| HarnessError::agentic("--issue must be an integer"))?;
        context::fetch_issue_context(ctx, n)
    } else {
        context::fetch_repo_context(ctx)
    }
}

fn cmd_context(ctx: &AgenticCtx, opts: &Opts) -> Result<u8> {
    if !ctx.acfg.enabled {
        return Ok(disabled_noop());
    }
    let bundle = fetch_bundle(ctx, opts, !opts.flag("no-diff"))?;
    print_json(&bundle);
    Ok(EXIT_OK)
}

fn read_body(opts: &Opts) -> Result<String> {
    if let Some(p) = opts.get("body-file") {
        return std::fs::read_to_string(p).map_err(|e| HarnessError::agentic(format!("cannot read --body-file: {e}")));
    }
    Ok(opts.get("body").unwrap_or("").to_string())
}

fn cmd_propose_skill(ctx: &AgenticCtx, opts: &Opts) -> Result<u8> {
    if !ctx.acfg.enabled {
        return Ok(disabled_noop());
    }
    let spec = SkillSpec {
        name: opts.require("name")?,
        description: opts.require("desc")?,
        body: read_body(opts)?,
    };
    let reg = SkillRegistry::open(ctx)?;
    let proposal = reg.propose_skill(&spec, opts.get("reason").unwrap_or(""))?;
    print_json(&proposal);
    Ok(EXIT_OK)
}

fn cmd_apply_skill(ctx: &AgenticCtx, opts: &Opts) -> Result<u8> {
    if !ctx.acfg.enabled {
        return Ok(disabled_noop());
    }
    if !opts.flag("confirm") {
        err("apply-skill requires --confirm");
        return Ok(EXIT_REFUSED);
    }
    let spec = SkillSpec {
        name: opts.require("name")?,
        description: opts.require("desc")?,
        body: read_body(opts)?,
    };
    let mut reg = SkillRegistry::open(ctx)?;
    match reg.apply_skill(&spec, opts.get("reason").unwrap_or(""), opts.flag("confirm")) {
        Ok(result) => {
            print_json(&result);
            Ok(EXIT_OK)
        }
        Err(e) if e.code == "PROMPT_INJECTION_BLOCKED" => {
            err(&format!("Injection blocked: {}", e.message));
            Ok(EXIT_REFUSED)
        }
        Err(e) => Err(e),
    }
}

/// The finding fields whose text `bundle_context_text` sends to the planner.
/// Issue comments are scanned (and audited) but never fed, so they never refuse.
const PLANNER_FED_FIELDS: [&str; 5] = ["pr.title", "pr.body", "issue.title", "issue.body", "diff"];

/// Blocking findings on fed text, plus any without a field (a missing scanner).
fn planner_blocking_findings(bundle: &Value) -> Vec<Value> {
    blocking_context_findings(bundle)
        .into_iter()
        .filter(|f| {
            f["field"]
                .as_str()
                .is_none_or(|field| PLANNER_FED_FIELDS.contains(&field))
        })
        .collect()
}

fn bundle_context_text(bundle: &Value) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(pr) = bundle.get("pr").filter(|p| p.is_object()) {
        if let Some(t) = pr.get("title").and_then(|t| t.as_str()).filter(|t| !t.is_empty()) {
            parts.push(format!("PR title: {t}"));
        }
        if let Some(b) = pr.get("body").and_then(|t| t.as_str()).filter(|t| !t.is_empty()) {
            parts.push(format!("PR body:\n{b}"));
        }
    }
    if let Some(issue) = bundle.get("issue").filter(|p| p.is_object()) {
        if let Some(t) = issue.get("title").and_then(|t| t.as_str()).filter(|t| !t.is_empty()) {
            parts.push(format!("Issue title: {t}"));
        }
        if let Some(b) = issue.get("body").and_then(|t| t.as_str()).filter(|t| !t.is_empty()) {
            parts.push(format!("Issue body:\n{b}"));
        }
    }
    let prose = parts.join("\n\n");
    let diff = match bundle.get("diff").and_then(|d| d.as_str()) {
        Some(d) if !d.is_empty() => format!("Diff:\n{d}"),
        _ => String::new(),
    };
    let fed: Vec<String> = [clip_beside(&prose, &diff), clip_beside(&diff, &prose)]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect();
    (!fed.is_empty()).then(|| fed.join("\n\n"))
}

/// `text` clipped to what `other` leaves of the context budget, and never below
/// half of it: neither a long description nor a long diff crowds the other out.
fn clip_beside(text: &str, other: &str) -> String {
    let room = MAX_LOOP_CONTEXT_CHARS
        .saturating_sub(other.chars().count())
        .max(MAX_LOOP_CONTEXT_CHARS / 2);
    if text.chars().count() <= room {
        return text.to_string();
    }
    let kept = crate::common::clip_chars(text, room);
    format!("{kept}\n... [context truncated at {room} chars]")
}

fn refuse_if_injected(ctx: &AgenticCtx, text: &str, field: &str, verb: &str) -> Option<u8> {
    let findings = inspect_candidate_text(&ctx.scanner, text);
    if let Some(f) = findings.first() {
        ctx.audit.log(json!({"event": "agentic_real_repo_operator_text_injection_blocked", "field": field, "code": f.code, "repo": ctx.acfg.repo, "command": verb}));
        err(&format!(
            "refusing to {verb}: --{} matches a governed injection pattern ({})",
            field.replace('_', "-"),
            f.code
        ));
        return Some(EXIT_FAIL);
    }
    None
}

fn load_checks_file(path: &str) -> Result<Vec<Check>> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| HarnessError::agentic_config(format!("cannot read checks file: {e}")).detail("path", path))?;
    let data: Value = serde_json::from_str(&text)
        .map_err(|e| HarnessError::agentic_config(format!("cannot read checks file: {e}")).detail("path", path))?;
    let list = data
        .get("checks")
        .and_then(|c| c.as_array())
        .cloned()
        .or_else(|| data.as_array().cloned())
        .unwrap_or_default();
    if list.is_empty() {
        return Err(
            HarnessError::agentic_config("checks file must contain a non-empty JSON list").detail("path", path),
        );
    }
    let mut checks = Vec::new();
    for entry in list {
        let name = entry
            .get("name")
            .and_then(|n| n.as_str())
            .ok_or_else(|| HarnessError::agentic_config("each check entry needs 'name' and 'argv'"))?;
        let argv: Vec<String> = entry
            .get("argv")
            .and_then(|a| a.as_array())
            .map(|a| a.iter().filter_map(|s| s.as_str().map(|x| x.to_string())).collect())
            .unwrap_or_default();
        if argv.is_empty() || entry["argv"].as_array().map(|a| a.len()).unwrap_or(0) != argv.len() {
            return Err(
                HarnessError::agentic_config("check 'argv' must be a non-empty list of strings").detail("path", path),
            );
        }
        let timeout = match entry.get("timeout_sec") {
            None => super::executor::DEFAULT_CHECK_TIMEOUT_SEC,
            Some(t) => t
                .as_u64()
                .ok_or_else(|| HarnessError::agentic_config("invalid check entry: timeout_sec must be an integer"))?,
        };
        checks.push(Check::with_timeout(name, argv, timeout).map_err(|e| HarnessError::agentic_config(e.message))?);
    }
    Ok(checks)
}

fn local_reasoning_effort(ctx: &AgenticCtx) -> Option<String> {
    if ctx.acfg.deepagent.provider != "ollama" {
        return None;
    }
    resolve_reasoning_effort(&ctx.cfg).ok().flatten()
}

/// Gates 3-6 for a provider-driven command. `None` => allowed.
fn cloud_gates(ctx: &AgenticCtx, provider: &str, confirm_online: bool) -> Option<u8> {
    if ctx.acfg.deepagent.cloud_provider(provider).is_none() {
        err(&format!("cloud provider '{provider}' is not enabled (gates 3/4)"));
        return Some(EXIT_ENV);
    }
    if !cloud_key_available(provider) {
        err(&format!("cloud provider '{provider}' has no API key set (gate 5)"));
        return Some(EXIT_ENV);
    }
    if !confirm_online {
        err(&format!(
            "--confirm-online is required to drive the loop with '{provider}' (gate 6)"
        ));
        return Some(EXIT_REFUSED);
    }
    ctx.audit
        .log(json!({"event": "agentic_deepagent_cloud_confirmed", "provider": provider}));
    None
}

fn cmd_real_repo_run(ctx: &AgenticCtx, opts: &Opts) -> Result<u8> {
    if !ctx.acfg.enabled {
        return Ok(disabled_noop());
    }
    if !ctx.acfg.deepagent.enabled {
        return Ok(deepagent_disabled_noop());
    }
    if let Some(expected) = opts.get("planner-identity") {
        if expected != ctx.cfg.planner_identity()? {
            err("planner settings changed after the server started; restart required before a coding run");
            return Ok(EXIT_ENV);
        }
    }
    let instruction = opts.require("instruction").map_err(HarnessError::agentic)?;
    let checks_file = opts.require("checks-file").map_err(HarnessError::agentic)?;
    let branch = opts.require("branch").map_err(HarnessError::agentic)?;
    let commit_message = opts.require("commit-message").map_err(HarnessError::agentic)?;
    let reason = opts.get("reason").unwrap_or("").to_string();
    let max_iterations: u64 = match opts.get("max-iterations") {
        None => DEFAULT_MAX_ITERATIONS,
        Some(v) => v
            .parse()
            .map_err(|_| HarnessError::agentic("--max-iterations must be an integer"))?,
    };
    // The server passes a timeout derived from the planner model's measured
    // speed and budgets this child with the same value.
    let planner_timeout_sec = match opts.get("planner-timeout-sec") {
        None => ctx.acfg.deepagent.planner_timeout_sec,
        Some(v) => v
            .parse::<u64>()
            .ok()
            .filter(|n| (1..=MAX_PLANNER_TIMEOUT_SEC).contains(n))
            .ok_or_else(|| {
                HarnessError::agentic(format!("--planner-timeout-sec must be 1-{MAX_PLANNER_TIMEOUT_SEC}"))
            })?,
    };
    let provider = opts.get("provider").map(|s| s.to_string());
    if let Some(p) = &provider {
        if let Some(code) = cloud_gates(ctx, p, opts.flag("confirm-online")) {
            return Ok(code);
        }
    } else if ctx.acfg.deepagent.model.trim().is_empty() {
        err("agentic.deepagent_github.model must be configured before real-repo-run");
        return Ok(EXIT_ENV);
    } else if crate::llm::ollama::cloud_tag(&ctx.acfg.deepagent.model) {
        err(
            "agentic.deepagent_github.model is an Ollama cloud model (a :cloud or -cloud tag), which sends the \
             planner's prompt to ollama.com; the local planner keeps prompts on this machine",
        );
        return Ok(EXIT_ENV);
    }
    super::writer::current_repository_policy(ctx, "run", &reason, opts.flag("confirm"))?;
    if let Some(code) = refuse_if_injected(ctx, &instruction, "instruction", "run") {
        return Ok(code);
    }
    // A denied `--read-file` is decided by the selector alone: refuse it here,
    // before the context fetch, the clone and the run record, not in the loop.
    let read_paths = opts.all("read-file");
    if let Err(e) = super::real_repo_loop::refuse_sensitive_read_paths(ctx, &read_paths) {
        err(&e.message);
        return Ok(exit_code_for(&e));
    }
    // Only PR/issue text feeds the planner (`bundle_context_text`); a repo
    // bundle would cost gh reads and refuse on titles the model never sees.
    let context_text = if opts.get("pr").is_some() || opts.get("issue").is_some() {
        let bundle = match fetch_bundle(ctx, opts, true) {
            Ok(b) => b,
            Err(e) => {
                err(&message_with_cause(&e));
                return Ok(exit_code_for(&e));
            }
        };
        let blocking = planner_blocking_findings(&bundle);
        if !blocking.is_empty() {
            err(&format!(
                "refusing to run: {} injection finding(s) in the fetched context ({})",
                blocking.len(),
                describe_findings(&blocking)
            ));
            return Ok(EXIT_FAIL);
        }
        bundle_context_text(&bundle)
    } else {
        None
    };
    let checks = match load_checks_file(&checks_file) {
        Ok(c) => c,
        Err(e) => {
            err(&e.message);
            return Ok(EXIT_ENV);
        }
    };
    // The console checks before dispatch. The child also admits direct CLI
    // requests with custom checks and reads its own current configuration.
    let setup = crate::common::run_budget::RunSetup {
        pr: opts.get("pr").is_some(),
        issue: opts.get("issue").is_some(),
        cloud: provider.is_some(),
        compiles: checks.iter().any(Check::compiles),
    };
    if let Err(e) = setup.check(&ctx.cfg, max_iterations, super::config::REAL_REPO_RUN_SETUP_BUDGET_SEC) {
        err(&e.to_string());
        return Ok(EXIT_ENV);
    }
    let mut plan = String::new();
    if let Some(pf) = opts.get("plan-file") {
        plan = match std::fs::read_to_string(pf) {
            Ok(t) => t.trim().to_string(),
            Err(e) => {
                err(&format!("could not read --plan-file: {e}"));
                return Ok(EXIT_ENV);
            }
        };
        if plan.is_empty() {
            err("--plan-file is empty; omit the flag to run without a plan");
            return Ok(EXIT_ENV);
        }
        if let Some(code) = refuse_if_injected(ctx, &plan, "plan_file", "run") {
            return Ok(code);
        }
    }
    let plan_sha = if plan.is_empty() {
        None
    } else {
        Some(crate::common::sha256_hex(&plan))
    };
    // An Ollama planner whose endpoint is not plain loopback Ollama, or whose
    // `/api/show` names a remote host (a Modelfile alias of a cloud model), is
    // refused as config before the clone and the run record, as a cloud tag is
    // above. The loop's own per-request check stays for a model changed mid-run.
    if provider.is_none() && ctx.acfg.deepagent.provider == "ollama" {
        let preflight = LocalProposerClient::new(
            &ctx.audit,
            &ctx.acfg.deepagent.base_url,
            &ctx.acfg.deepagent.model,
            planner_timeout_sec,
            &std::env::var("DEEPAGENT_API_KEY").unwrap_or_default(),
            None,
        )
        .and_then(|mut client| client.refuse_unless_local_ollama_model());
        if let Err(e) = preflight {
            err(&e.message);
            return Ok(EXIT_ENV);
        }
    }
    let runs_dir = ctx.runs_dir();
    let run_id = new_run_id();
    let _run_lease = super::run_store::acquire_run_lease(&runs_dir, &run_id, true)?;
    let dest = RepoWorkspace::reserve(ctx)?;
    // Persisted BEFORE the clone, which can take minutes: a process killed
    // during it, or during the loop, still leaves a run id that
    // `real-repo-run-discard` can use to remove the directory.
    let mut record = RealRepoRunRecord::new(&run_id, &ctx.acfg.repo, &dest.display().to_string(), "running");
    record.provider = provider.clone();
    record.plan_sha256 = plan_sha.clone();
    if let Err(e) = save_run(&runs_dir, &mut record) {
        RepoWorkspace::remove(ctx, &dest)?;
        return Err(e);
    }

    // The record now says "running". A failure from here on must settle it,
    // or reconcile later reports a clean failure as an interrupted worker.
    let tools = match RepoWorkspace::clone_into(ctx, &dest) {
        Ok(t) => t,
        Err(e) => {
            settle_failed(&runs_dir, &mut record, &e);
            err(&message_with_cause(&e));
            return Ok(exit_code_for(&e));
        }
    };
    let origin = tools.origin_url().and_then(|url| {
        record.origin_url = Some(url);
        save_run(&runs_dir, &mut record)
    });
    if let Err(e) = origin {
        settle_failed(&runs_dir, &mut record, &e);
        tools.close();
        return Err(e);
    }
    let mut local_client;
    let cloud_client;
    let client: &dyn ProposerClient = match &provider {
        Some(p) => {
            let built = settings_for(&ctx.acfg.deepagent, p).and_then(|settings| {
                CloudProposerClient::new(settings, &ctx.audit, &ctx.scanner, ctx.redactors(), ctx.spend_file())
            });
            match built {
                Ok(built) => {
                    cloud_client = built;
                    &cloud_client
                }
                Err(e) => {
                    // No planner ran, so the clone holds nothing to inspect.
                    settle_failed(&runs_dir, &mut record, &e);
                    tools.close();
                    return Err(e);
                }
            }
        }
        None => {
            let built = LocalProposerClient::new(
                &ctx.audit,
                &ctx.acfg.deepagent.base_url,
                &ctx.acfg.deepagent.model,
                planner_timeout_sec,
                &std::env::var("DEEPAGENT_API_KEY").unwrap_or_default(),
                local_reasoning_effort(ctx),
            );
            match built {
                Ok(built) => {
                    local_client = built;
                    local_client.timeout_measured = opts.get("planner-timeout-sec").is_some();
                    if ctx.acfg.deepagent.provider == "ollama" {
                        if let Err(e) = local_client.refuse_remote_ollama_models() {
                            settle_failed(&runs_dir, &mut record, &e);
                            tools.close();
                            return Err(e);
                        }
                    }
                    &local_client
                }
                Err(e) => {
                    settle_failed(&runs_dir, &mut record, &e);
                    tools.close();
                    return Err(e);
                }
            }
        }
    };
    let unslop = if provider.is_none() {
        UnslopProbe::from_config(&ctx.cfg, &ctx.home_root)
    } else {
        None
    };
    let outcome = run_real_repo_loop(
        ctx,
        &tools,
        client,
        &LoopParams {
            instruction: &instruction,
            checks: &checks,
            branch_name: &branch,
            commit_message: &commit_message,
            max_iterations,
            reason: &reason,
            confirm: true,
            max_tokens: ctx.acfg.deepagent.planner_max_tokens,
            context: context_text.as_deref(),
            read_paths: &read_paths,
            protected_write_paths: &ctx.acfg.deepagent.protected_write_paths,
            max_write_budget_bytes: Some(ctx.acfg.deepagent.max_write_budget_bytes),
            scan_code_shape: ctx.acfg.deepagent.scan_code_shape,
            plan: &plan,
            unslop: unslop.as_ref(),
            sandbox: None,
        },
    );
    let result = match outcome {
        Ok(r) => r,
        Err(e) => {
            record.status = "failed".into();
            record.error = Some(e.message.clone());
            save_run(&runs_dir, &mut record)?;
            tools.close_after_loop(Some(&e));
            err(&message_with_cause(&e));
            return Ok(exit_code_for(&e));
        }
    };
    record.retrieval = result
        .iterations
        .iter()
        .filter_map(|iteration| iteration.retrieval.clone())
        .collect();
    if result.accepted {
        let changed = result.changed_files();
        let built = manifest::git_head(tools.worktree()).and_then(|base_head| {
            manifest::build_manifest(tools.worktree(), &changed, &run_id, &base_head)
                .map(|(_, digest)| (base_head, digest))
        });
        let (base_head, digest) = match built {
            Ok(built) => built,
            Err(e) => {
                // An accepted candidate that cannot be bound is evidence: the
                // clone stays for inspection and `real-repo-run-discard`.
                settle_failed(&runs_dir, &mut record, &e);
                return Err(e);
            }
        };
        ctx.audit.log(json!({"event": "agentic_real_repo_manifest_built", "run_id": run_id, "acceptance_digest": digest, "files": changed.len()}));
        record.status = PENDING_DECISION.into();
        record.branch_name = result.branch_name.clone();
        record.commit_message = result.commit_message.clone();
        record.changed_files = changed;
        record.iterations = result.iterations.len() as u64;
        record.acceptance_digest = Some(digest);
        record.acceptance_base_head = Some(base_head);
    } else {
        let raw = result
            .iterations
            .last()
            .map(|i| i.decision.reason.as_str())
            .unwrap_or("exhausted");
        apply_exhausted_diagnostics(&mut record, &result, &ctx.audit.redact(raw));
        tools.close();
    }
    save_run(&runs_dir, &mut record)?;
    print_json(&record.to_json());
    Ok(EXIT_OK)
}

/// Settle a record that was saved as "running" when the run fails outside the
/// loop. The caller still returns the original error, so the exit code and
/// stderr are unchanged; a record that cannot be saved only adds a line.
fn settle_failed(runs_dir: &Path, record: &mut RealRepoRunRecord, error: &HarnessError) {
    record.status = "failed".into();
    record.error = Some(error.message.clone());
    if let Err(save) = save_run(runs_dir, record) {
        err(&format!("could not record the run failure: {}", save.message));
    }
}

/// The review text for a pending candidate: the `--text` worktree diff of
/// every tracked change since the accepted `base`, then the full content of every changed path the
/// index does not know (a new file, ignored or not). Approve commits exactly
/// `changed_files`, so each one must appear here or the text must say the
/// diff is unavailable; the console withholds `/agent approve` on that prefix
/// and on the truncation marker (`isReviewableAgentDiff`), never on a diff
/// that merely looks complete.
pub fn render_pending_diff(tools: &RepoWorkspace<'_>, changed_files: &[String], base: Option<&str>) -> String {
    let mut parts = Vec::new();
    match tools.diff(base) {
        Ok(d) if !d.is_empty() => parts.push(d),
        Ok(_) => {}
        Err(e) => return format!("[diff unavailable: {}]", e.message),
    }
    let tracked = match tools.tracked_files(changed_files) {
        Ok(t) => t,
        Err(e) => return format!("[diff unavailable: {}]", e.message),
    };
    let mut new_files: Vec<&String> = changed_files.iter().filter(|p| !tracked.contains(p)).collect();
    new_files.sort();
    new_files.dedup();
    for path in new_files {
        match tools.read_file(path) {
            Ok(content) => parts.push(format!("--- new file: {path} ---\n{content}")),
            Err(e) => return format!("[diff unavailable: {}]", e.message),
        }
    }
    let text = parts.join("\n\n");
    if text.is_empty() {
        return "[no diff to show -- the candidate reported changed files, but none were tracked or new]".into();
    }
    clip_diff(text)
}

/// What an interrupted run left in its clone. Its record names no changed
/// files (they are saved only when a candidate is accepted), so new files come
/// from `git status`, which cannot list ignored ones: the text says so. This
/// is evidence to inspect, never a candidate to approve.
fn render_interrupted_diff(tools: &RepoWorkspace<'_>) -> String {
    let (edits, new_files) = match tools.diff(None).and_then(|d| Ok((d, tools.untracked_files()?))) {
        Ok(found) => found,
        Err(e) => return format!("[diff unavailable: {}]", e.message),
    };
    if edits.is_empty() && new_files.is_empty() {
        return "[no diff to show -- the clone has no tracked edit and no new file; Git-ignored files are not checked]"
            .into();
    }
    let mut text = String::from("[interrupted run: Git-ignored new files are not listed]");
    if !edits.is_empty() {
        text.push_str(&format!("\n\n{edits}"));
    }
    for path in &new_files {
        if text.len() > MAX_STATUS_DIFF_CHARS * 4 {
            break;
        }
        let content = tools
            .read_file(path)
            .unwrap_or_else(|e| format!("[not shown: {}]", e.message));
        text.push_str(&format!("\n\n--- new file: {path} ---\n{content}"));
    }
    clip_diff(text)
}

fn clip_diff(text: String) -> String {
    if text.chars().count() > MAX_STATUS_DIFF_CHARS {
        return format!(
            "{}\n... [diff truncated at {MAX_STATUS_DIFF_CHARS} chars]",
            crate::common::clip_chars(&text, MAX_STATUS_DIFF_CHARS)
        );
    }
    text
}

fn cmd_real_repo_runs(ctx: &AgenticCtx) -> Result<u8> {
    if !ctx.acfg.enabled {
        return Ok(disabled_noop());
    }
    let directory = ctx.runs_dir();
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            print_json(&json!({"runs":[],"truncated":false}));
            return Ok(EXIT_OK);
        }
        Err(e) => return Err(e.into()),
    };
    let mut paths = Vec::new();
    // Every entry: `read_dir` has no useful order, so a cut here can lose the newest run.
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|v| v.to_str()) != Some("json") {
            continue;
        }
        let id = path.file_stem().and_then(|v| v.to_str()).unwrap_or("");
        if super::run_store::run_id_re().is_match(id) {
            paths.push((entry.metadata()?.modified()?, id.to_string()));
        }
    }
    paths.sort_by_key(|a| std::cmp::Reverse(a.0));
    let truncated = paths.len() > 128;
    let mut records = Vec::new();
    for (_, id) in paths.into_iter().take(128) {
        match load_run(&directory, &id) {
            Ok(mut record) => {
                super::run_store::reconcile_run(&directory, &mut record)?;
                records.push(json!({"run_id":id,"status":record.status,"updated_at":record.updated_at,
                    "iterations":record.iterations,"changed_file_count":record.changed_files.len(),
                    "reject_code":record.reject_code,"error":record.error}));
            }
            Err(_) => records.push(json!({"run_id":id,"status":"unreadable","error":"Retained record is unreadable; no action was taken."})),
        }
    }
    print_json(&json!({"runs":records,"truncated":truncated}));
    Ok(EXIT_OK)
}

fn cmd_real_repo_run_status(ctx: &AgenticCtx, opts: &Opts) -> Result<u8> {
    if !ctx.acfg.enabled {
        return Ok(disabled_noop());
    }
    let run_id = opts.require("run-id").map_err(HarnessError::agentic)?;
    let mut record = load_run(&ctx.runs_dir(), &run_id)?;
    super::run_store::reconcile_run(&ctx.runs_dir(), &mut record)?;
    let mut payload = record.to_json();
    if record.status == PENDING_DECISION || record.status == "interrupted" {
        payload["diff"] = json!(match RepoWorkspace::attach(ctx, Path::new(&record.dest)) {
            Ok(tools) if record.status == PENDING_DECISION => {
                render_pending_diff(&tools, &record.changed_files, record.acceptance_base_head.as_deref())
            }
            Ok(tools) => render_interrupted_diff(&tools),
            Err(e) => format!("[diff unavailable: {}]", e.message),
        });
    }
    print_json(&payload);
    Ok(EXIT_OK)
}

fn push_record(
    tools: &RepoWorkspace<'_>,
    record: &mut RealRepoRunRecord,
    runs_dir: &Path,
    reason: &str,
    confirm: bool,
) -> Result<u8> {
    let branch = record
        .branch_name
        .clone()
        .ok_or_else(|| HarnessError::agentic("run record has no branch_name to push"))?;
    match tools.push_approved(
        &branch,
        record.approved_commit.as_deref().unwrap_or(""),
        record.origin_url.as_deref().unwrap_or(""),
        reason,
        confirm,
    ) {
        Ok(_) => {
            record.pushed = true;
            Ok(EXIT_OK)
        }
        Err(e) => {
            save_run(runs_dir, record)?;
            err(&format!(
                "push {}: {}",
                if e.code == "AGENTIC_WRITE_REFUSED" {
                    "refused"
                } else {
                    "failed"
                },
                message_with_cause(&e)
            ));
            print_json(&record.to_json());
            Ok(exit_code_for(&e))
        }
    }
}

fn publish_record(
    ctx: &AgenticCtx,
    record: &mut RealRepoRunRecord,
    runs_dir: &Path,
    reason: &str,
    confirm: bool,
    body: &str,
    base: &str,
) -> Result<u8> {
    let params = json!({
        "head": record.branch_name, "base": base, "title": record.commit_message,
        "body": body,
    });
    let current = super::writer::current_repository_policy(ctx, "pr_create", reason, confirm)?;
    let outcome = plan_write(&current, &ctx.audit, "pr_create", reason, confirm, params)
        .and_then(|plan| execute_write(ctx, &plan, confirm, DEFAULT_WRITE_TIMEOUT_SEC));
    match outcome {
        Ok(result) => {
            record.pr_url = result
                .get("stdout")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            Ok(EXIT_OK)
        }
        Err(e) => {
            if e.details
                .get("indeterminate")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                record.pr_url = Some(format!(
                    "{} gh pr create outcome unknown; verify on GitHub before retrying",
                    super::run_store::PR_OUTCOME_UNKNOWN
                ));
            }
            save_run(runs_dir, record)?;
            err(&format!(
                "publish {}: {}",
                if e.code == "AGENTIC_WRITE_REFUSED" {
                    "refused"
                } else {
                    "failed"
                },
                message_with_cause(&e)
            ));
            print_json(&record.to_json());
            Ok(exit_code_for(&e))
        }
    }
}

fn cmd_real_repo_run_decide(ctx: &AgenticCtx, opts: &Opts) -> Result<u8> {
    let push = opts.flag("push");
    let publish = opts.flag("publish");
    let decision = opts.require("decision").map_err(HarnessError::agentic)?;
    if push || publish {
        return Err(HarnessError::write_refused("approve only commits locally; use separate real-repo-run-push and real-repo-run-publish actions with --reason and --confirm"));
    }
    if !ctx.acfg.enabled {
        return Ok(disabled_noop());
    }
    if decision != "approve" && decision != "reject" {
        return Err(HarnessError::agentic("--decision must be 'approve' or 'reject'"));
    }
    let runs_dir = ctx.runs_dir();
    let run_id = opts.require("run-id").map_err(HarnessError::agentic)?;
    let (_lease, mut record) = lease_settled_run(&runs_dir, &run_id)?;
    require_pending_decision(&record)?;
    let (branch, message) = match (&record.branch_name, &record.commit_message) {
        (Some(b), Some(m)) => (b.clone(), m.clone()),
        _ => {
            return Err(
                HarnessError::agentic("run record is pending decision but missing branch_name/commit_message")
                    .detail("run_id", run_id),
            )
        }
    };
    // A clone that is already gone has nothing left to clean up; rejecting
    // must still settle the run, or it stays pending and can never be discarded.
    // Only NotFound means gone: any other error falls through to attach, which refuses.
    let clone_gone = matches!(
        std::fs::symlink_metadata(&record.dest),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    if decision == "reject" && clone_gone {
        let outcome = super::real_repo_loop::record_rejection(ctx, &branch);
        record.status = outcome["status"].as_str().unwrap_or("").to_string();
        save_run(&runs_dir, &mut record)?;
        print_json(&record.to_json());
        return Ok(EXIT_OK);
    }
    let tools = RepoWorkspace::attach(ctx, Path::new(&record.dest))?;
    let outcome = finalize_real_repo_change(
        ctx,
        &tools,
        &FinalizeParams {
            reason: opts.get("reason").unwrap_or(""),
            confirm: opts.flag("confirm"),
            branch_name: &branch,
            commit_message: &message,
            changed_files: &record.changed_files,
            decision: &decision,
            protected_write_paths: &ctx.acfg.deepagent.protected_write_paths,
            run_id: &record.run_id,
            acceptance_digest: record.acceptance_digest.as_deref(),
            acceptance_base_head: record.acceptance_base_head.as_deref(),
        },
    );
    if decision == "reject" {
        // A killed approve may have committed the run's branch already; the clone
        // and that commit go with the reject, so name the commit first.
        if let Ok(Some(commit)) = tools.ref_commit(&format!("refs/heads/{branch}")) {
            ctx.audit.log(json!({"event": "agentic_real_repo_rejected_branch_discarded", "run_id": record.run_id, "branch": branch, "commit": commit}));
        }
        tools.close();
    }
    let outcome = match outcome {
        Ok(o) => o,
        Err(e) => {
            // A durable branch with an unfinished checkout must not stay pending:
            // approve cannot succeed again and reject would delete the clone and
            // the branch. Failed keeps the clone, names the commit, and allows discard.
            // Only that failure names a `commit`: a git timeout, spawn failure or
            // capture overflow before the branch exists is indeterminate too, but
            // nothing durable exists, so the run stays pending and approvable (a
            // stranded `update-ref` is adopted by the next approve).
            if decision == "approve"
                && e.details.get("indeterminate").and_then(Value::as_bool) == Some(true)
                && e.details.get("commit").is_some()
            {
                settle_failed(&runs_dir, &mut record, &e);
            }
            err(&message_with_cause(&e));
            return Ok(exit_code_for(&e));
        }
    };
    record.status = outcome["status"].as_str().unwrap_or("").to_string();
    record.approved_commit = outcome["approved_commit"].as_str().map(str::to_string);
    // Record the local decision; push and publication are separate calls.
    save_run(&runs_dir, &mut record)?;
    print_json(&record.to_json());
    Ok(EXIT_OK)
}

/// Decide, push, publish and discard each own the run's lease, then reload the
/// record under it, so one cannot save over another's result. A running
/// record keeps its worker's ownership evidence; a lease is never created for it.
fn lease_settled_run(
    runs_dir: &Path,
    run_id: &str,
) -> Result<(crate::common::file_lease::FileLease, RealRepoRunRecord)> {
    if load_run(runs_dir, run_id)?.status == "running" {
        return Err(HarnessError::agentic("run is live or ownership is unknown; refused"));
    }
    let lease = super::run_store::acquire_run_lease(runs_dir, run_id, true)?;
    Ok((lease, load_run(runs_dir, run_id)?))
}

fn attach_approved(
    ctx: &AgenticCtx,
    opts: &Opts,
    require: &str,
) -> Result<std::result::Result<(RealRepoRunRecord, PathBuf, crate::common::file_lease::FileLease), u8>> {
    if !ctx.acfg.enabled {
        return Ok(Err(disabled_noop()));
    }
    let run_id = opts.require("run-id").map_err(HarnessError::agentic)?;
    let runs_dir = ctx.runs_dir();
    let (lease, record) = lease_settled_run(&runs_dir, &run_id)?;
    if require == "push" {
        require_approved_for_push(&record)?;
    } else {
        require_pushed_for_publish(&record)?;
    }
    if record.branch_name.is_none() {
        return Err(HarnessError::agentic("run record is approved but missing branch_name").detail("run_id", run_id));
    }
    Ok(Ok((record, runs_dir, lease)))
}

fn cmd_real_repo_run_push(ctx: &AgenticCtx, opts: &Opts) -> Result<u8> {
    let (mut record, runs_dir, _lease) = match attach_approved(ctx, opts, "push")? {
        Ok(v) => v,
        Err(code) => return Ok(code),
    };
    let tools = RepoWorkspace::attach(ctx, Path::new(&record.dest))?;
    let code = push_record(
        &tools,
        &mut record,
        &runs_dir,
        opts.get("reason").unwrap_or(""),
        opts.flag("confirm"),
    )?;
    if code != EXIT_OK {
        return Ok(code);
    }
    save_run(&runs_dir, &mut record)?;
    print_json(&record.to_json());
    Ok(EXIT_OK)
}

fn cmd_real_repo_run_publish(ctx: &AgenticCtx, opts: &Opts) -> Result<u8> {
    if !opts.flag("confirm") {
        err("--confirm is required to open a pull request");
        return Ok(EXIT_REFUSED);
    }
    let (mut record, runs_dir, _lease) = match attach_approved(ctx, opts, "publish")? {
        Ok(v) => v,
        Err(code) => return Ok(code),
    };
    let tools = RepoWorkspace::attach(ctx, Path::new(&record.dest))?;
    super::writer::current_repository_policy(ctx, "pr_create", opts.get("reason").unwrap_or(""), true)?;
    use std::io::Read;
    let mut body = String::new();
    if let Some(path) = opts.get("body-file") {
        std::fs::File::open(path)?
            .take((crate::common::MAX_PR_BODY_BYTES + 1) as u64)
            .read_to_string(&mut body)?;
    } else if let Some(value) = opts.get("body") {
        body = value.to_string();
    }
    if body.trim().is_empty() || body.len() > crate::common::MAX_PR_BODY_BYTES {
        return Err(HarnessError::agentic(
            "publication requires a reviewed --body-file (or --body) of 1..65536 bytes; use the repository PR template",
        ));
    }
    tools.verify_published_source(
        record.branch_name.as_deref().unwrap_or(""),
        record.approved_commit.as_deref().unwrap_or(""),
        record.origin_url.as_deref().unwrap_or(""),
    )?;
    // The reviewed diff was taken against the branch the clone checked out;
    // the pull request must target that branch, whatever the repository calls it.
    let base = tools.cloned_default_branch()?;
    let code = publish_record(
        ctx,
        &mut record,
        &runs_dir,
        opts.get("reason").unwrap_or(""),
        true,
        &body,
        &base,
    )?;
    if code != EXIT_OK {
        return Ok(code);
    }
    save_run(&runs_dir, &mut record)?;
    print_json(&record.to_json());
    Ok(EXIT_OK)
}

fn cmd_real_repo_run_discard(ctx: &AgenticCtx, opts: &Opts) -> Result<u8> {
    if !ctx.acfg.enabled {
        return Ok(disabled_noop());
    }
    let run_id = opts.require("run-id").map_err(HarnessError::agentic)?;
    let runs_dir = ctx.runs_dir();
    let mut record = load_run(&runs_dir, &run_id)?;
    super::run_store::reconcile_run(&runs_dir, &mut record)?;
    // A running legacy record has no reliable ownership evidence. A current
    // worker holds its lease, so neither can be discarded as stale by a guess.
    if record.status == "running" {
        return Err(HarnessError::agentic(
            "run is live or ownership is unknown; discard refused",
        ));
    }
    // reconcile_run released its own lease; check the settled record under ours.
    let (_lease, mut record) = lease_settled_run(&runs_dir, &run_id)?;
    if record.status == PENDING_DECISION {
        err(&format!(
            "run {run_id} is still pending a decision -- run real-repo-run-decide first"
        ));
        return Ok(EXIT_FAIL);
    }
    RepoWorkspace::remove(ctx, Path::new(&record.dest))?;
    record.status = "discarded".into();
    save_run(&runs_dir, &mut record)?;
    print_json(&record.to_json());
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentic::context::{INJECTION_FINDING_CODE, SCANNER_UNAVAILABLE_CODE};

    #[test]
    fn the_run_gate_refuses_exactly_on_the_text_the_planner_is_fed() {
        let bundle = json!({
            "pr": {"title": "fed:pr.title", "body": "fed:pr.body"},
            "issue": {"title": "fed:issue.title", "body": "fed:issue.body",
                      "comments": [{"body": "unfed:issue.comments[0].body"}]},
            "diff": "fed:diff",
        });
        let fed = bundle_context_text(&bundle).expect("planner text");
        for field in PLANNER_FED_FIELDS {
            assert!(fed.contains(&format!("fed:{field}")), "{field} is not fed: {fed}");
        }
        assert!(!fed.contains("unfed:"), "{fed}");

        let finding = |code: &str, field: Value| json!({"code": code, "field": field});
        let mut findings: Vec<Value> = PLANNER_FED_FIELDS
            .iter()
            .map(|f| finding(INJECTION_FINDING_CODE, json!(f)))
            .collect();
        findings.push(finding(SCANNER_UNAVAILABLE_CODE, Value::Null));
        let refusing = findings.len();
        findings.push(finding(INJECTION_FINDING_CODE, json!("issue.comments[0].body")));
        let blocking = planner_blocking_findings(&json!({"governance_findings": findings}));
        assert_eq!(blocking.len(), refusing, "{blocking:?}");
        assert!(
            blocking.iter().all(|f| f["field"] != "issue.comments[0].body"),
            "{blocking:?}"
        );
    }

    #[test]
    fn a_long_description_and_a_long_diff_both_reach_the_planner() {
        let max = MAX_LOOP_CONTEXT_CHARS;
        let fed = |body: usize, diff: usize| {
            let (body, diff) = ("#".repeat(body), "+".repeat(diff));
            let text = bundle_context_text(&json!({"pr": {"title": "t", "body": body}, "diff": diff})).unwrap();
            let count = |mark: char| text.chars().filter(|c| *c == mark).count();
            (count('#'), count('+'), text.contains("[context truncated at"))
        };
        assert_eq!(fed(100, 100), (100, 100, false));
        let (_, diff, clipped) = fed(2 * max, 100);
        assert_eq!((diff, clipped), (100, true), "a long description");
        let (body, _, clipped) = fed(100, 2 * max);
        assert_eq!((body, clipped), (100, true), "a long diff");
        let (body, diff, _) = fed(2 * max, 2 * max);
        assert!(body > max / 3 && diff > max / 3, "body {body}, diff {diff}");
        assert!(body + diff <= max, "body {body}, diff {diff}");
    }
}
