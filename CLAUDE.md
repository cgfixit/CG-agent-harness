@AGENTS.md

# CLAUDE.md

The full manual is `AGENTS.md`, imported above and loaded every session; follow it
literally. Contracts: `INVARIANTS.md`. This file holds only what is specific to
Claude Code.

## Claude Code specifics
- `.claude/settings.json` pre-approves a few cargo and script commands; anything
  else prompts. Do not work around a prompt.
- Agent fan-out is capped (operator decision, 2026-10-19): settings deny the
  `Workflow` tool and gate every `Agent` spawn. Ask before using more than 2
  subagents on one task; never route around the cap.
- A `SessionStart` hook runs `.claude/hooks/session-start.sh` (git hooks; in cloud
  sessions also toolchain, libdbus, build cache). If a build fails right after
  start, read `${TMPDIR:-/tmp}/cgah-session-start.log` first.
- `.claude/skills/<slug>/SKILL.md` runs as `/<slug>`. Operator-only skills carry
  `disable-model-invocation: true` (marked in `.claude/skills/README.md`): ask
  the operator to run them; never self-load them.
- Branch prefix is `claude/`.
- Watching a PR (`subscribe_pr_activity`): when the operator comments
  `@codex review`, first refresh the PR body (head SHA, commands with exit codes,
  merge order, `Last updated` stamp) and pass `scripts/check-pr-template.sh`,
  then handle findings. The `review gate` stays neutral until the body is newer
  than that comment.
- Answer the pre-commit security gate's questions in the PR body.
- After a dependency, network-crate or `Command::new(` change, ask the operator
  to run `/cgagentharness-otel-hardening`: CI runs only its static checker
  (`telemetry-contract.yml`).

## Cloud sessions (Linux container)
- `gh api` (REST) works; GraphQL and `gh pr`/`gh issue` are refused. List PRs with
  `gh api 'repos/{owner}/{repo}/pulls?state=open&per_page=100'`.
- `cargo-deny` may be absent; say so, never count it as a pass.
- `desktop/` does not compile here (macOS-only bindings); its gate is
  `desktop-check.yml`.
- Keep extra build output outside the repository (`CARGO_TARGET_DIR`); an
  untracked directory blocks the stop hook.
