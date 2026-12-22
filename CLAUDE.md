@AGENTS.md

# CLAUDE.md

`AGENTS.md`, imported above, is the full manual; follow it literally.
Contracts: `INVARIANTS.md`. Below is only what is specific to Claude Code.

## Claude Code specifics
- `.claude/settings.json` pre-approves a few cargo and script commands;
  never work around a prompt.
- Agent fan-out is capped (operator, 2026-10-19): settings deny `Workflow`
  and gate every `Agent` spawn. Ask before using more than 2 subagents on
  one task; never route around the cap.
- The `SessionStart` hook (`.claude/hooks/session-start.sh`) sets git hooks,
  and in cloud sessions the toolchain, libdbus and build cache. A build
  failing right after start: read `${TMPDIR:-/tmp}/cgah-session-start.log`.
- `.claude/skills/<slug>/SKILL.md` runs as `/<slug>`. Operator-only skills
  carry `disable-model-invocation: true` (marked in `.claude/skills/README.md`):
  the operator runs them; never self-load one.
- Branch prefix is `claude/`.
- Watching a PR (`subscribe_pr_activity`): when the operator comments
  `@codex review`, first refresh the PR body (head SHA, commands with exit
  codes, merge order, `Last updated` stamp) and pass
  `scripts/check-pr-template.sh`, then handle findings (the `review gate`
  stays neutral until the body is newer than that comment).
- Answer the pre-commit security gate's questions in the PR body.
- After a dependency, network-crate or `Command::new(` change, ask the
  operator to run `/cgagentharness-otel-hardening`; CI runs only its static
  checker (`telemetry-contract.yml`).

## Cloud sessions (Linux container)
- Only `gh api` (REST) works; list PRs with
  `gh api 'repos/{owner}/{repo}/pulls?state=open&per_page=100'`.
- `desktop/` (macOS-only bindings) does not compile here; `desktop-check.yml`
  gates it.
- Build outside the repository (`CARGO_TARGET_DIR`): an untracked directory
  blocks the stop hook.
