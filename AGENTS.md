# AGENTS.md — CGagentHarness operating manual

A "never" bends only with explicit operator approval. Read
[INVARIANTS.md](INVARIANTS.md) before changing a core path: `src/shim/`,
`src/server/{guards,headers,routes/mod}.rs`, `src/common/authz.rs`,
`src/agentic/{writer,workspace}.rs`, `src/agentic/executor/sandbox.rs`,
`assets/config.default.yaml`. Ignore `docs/learning/`; other `docs/` OK.

Truth order: code, `assets/config.default.yaml` (read tunables, never copy
them), `INVARIANTS.md`, this file, `README.md`. Fix prose that contradicts
code in the same PR.

## The map

- `cgagentharness serve` is the loopback console (`src/server`); `account`,
  `web`, `tls`, `mcp-key` are its CLI. `src/agentic` runs only as the shim's
  child. In netconnect only `diag` dials.
- State: `~/.CGagentHarness` (`CGAGENTHARNESS_HOME`); coding writes stay in
  its `data/agentic/workspaces` clones. Defaults seed new homes only; an
  existing `config.yaml` is never rewritten.

## Read before changing

The guide, then its `INVARIANTS.md` section:

- Accounts, TLS: [portal](docs/SECURE_RESEARCH.md#accounts-and-roles),
  [desktop trust](docs/DESKTOP.md#ownership-ports-and-security-boundaries).
- Web: [permissions](docs/SECURE_RESEARCH.md#web-permissions),
  [router](docs/WEB_DECISION_ROUTER.md). Only `pdf-text-worker` parses PDFs.
- `/browse`: [browser](docs/Browser-Use.md). Sidecar and lockfile must match
  the build.
- Keys, reload: [install](docs/INSTALL.md#supported-managed-keys). The
  environment wins, even empty; authority changes need a restart.
- Memory: [contract](docs/STRUCTURED_MEMORY.md#two-memory-systems). Notes,
  corpus and facts are distinct.
- Coding, `/loop`: [pipeline](docs/CODING_PIPELINE.md),
  [loops](docs/CONSOLE.md#71-sessions-and-bounded-chat-continuation), which
  get no MCP tools.
- MCP, subprocesses: [MCP](docs/MCP.md),
  [lifetimes](docs/PROCESS_LIFECYCLE.md). Process groups are not containment.
- Models, spend: [models](docs/MODELS.md), [spend](docs/SPEND_AND_NOTIFICATIONS.md).
  Never send `num_ctx`.
- `/diag`, exit codes, LAN: [diag](docs/TROUBLESHOOTING.md),
  [netconnect](docs/netconnect.md).

## Traps

- **Never** make `src/{server,shim,llm,common,netconnect}` reference
  `crate::agentic`, or `src/agentic` server or shim (I6). Keep the callerless
  shim actions `test`, `context`, `propose-skill`, `apply-skill`.
- Only literal YAML `true` is on (`flag_is_true`); quoted `"true"` and missing
  keys are off (except `config::MISSING_MEANS_ON`). Read keys by literal name.
- Refuse malformed input when parsing, naming the field, never its value;
  leniency needs approval.
- Write gates `agentic.enabled`, `deepagent_github.enabled`,
  `allow_git_write_tools` ship false. Never default `confirm` or make `reason`
  optional.
- The browser never supplies a command: fixed argv; free text is one
  `--opt=value` or a temp file.
- Keep `__CYCLAW_CSRF_TOKEN__`, `__CYCLAW_CSP_NONCE__` and `X-CyClaw-CSRF`
  verbatim. Console replies check `sessionRevision` before rendering.
- Operators set `GROK_API_KEY` and `CGAGENTHARNESS_AGENTIC_WRITE_DISABLE`:
  tests never assert on provider keys and isolate the kill switch. Never flip
  `EXECUTION_ENABLED` to go green.
- Refuse before changing state; save a live setting before publishing it
  (`panels::commit_setting`).
- Keep `[profile.dev.package."*"] opt-level=3` (scrypt).
- Pinned egress reuses `common::dns::lookup_bounded` and
  `web_search::pinned_client_builder`; fixture bypasses need `test-support`.
- Sidecar fixtures need Chrome's sandbox: never root.

## Quality bar

- Per clone: `bash scripts/ensure-githooks.sh`.
- CI gate: `cargo fmt --all -- --check`, `cargo clippy --all-targets
  --all-features -- -D warnings`, `cargo test --all-targets`,
  `cargo deny --all-features check`. Rust 1.89, desktop 1.90; Windows is
  unsupported (#1222).
- Locally: fmt, clippy, `python3 scripts/lint-diff.py`, then run the changed
  code and focused tests; full suites are CI's. A skip is not evidence: set
  `CGAH_REQUIRE_CHECK_SANDBOX=1` for sandbox tests. Workflows:
  `scripts/lint-workflows.sh`. Only `desktop-check.yml` compiles `desktop/`.
- Changed a shipped default, refusal order or exit code? Run every test `rg`
  finds. Refusal tests compare the code, not only the status.
- Never merge a bump with red `check_otel`; move its reviewed pin in that PR.
- New routes: `REGISTERED_PATHS`, `ROUTE_CAPS`, `views.rs`. New shim actions:
  `ACTIONS`, `JSON_ACTIONS`, `commands.rs::dispatch`, the guard's whitelist.
  Runs, jobs and schedules share `prepare_run`.
- PRs: draft, one concern, driver-prefixed branch **based on `main`**, title
  `[prefix] - Sentence`, template body (`scripts/check-pr-template.sh`), an
  invariant statement for core paths. First refresh `origin/main` and
  trial-merge overlapping open PRs.
- Read the `review gate` before merging. `@codex review` comments need
  operator approval.

## Rule enforcers

- Duplicated constants, never deduplicate: `duplicated_constants_still_agree`.
- No SQLite, file or hash work in async fns (`off_worker`):
  `async_fns_leave_blocking_…`.
- Secret-free assertions, held test ports, live headings, weak-hash labels:
  `lint-diff.py`. Workflows: `lint-actions.py`.
- Verified credential writes: `update_verified`. Authority after waits:
  `owner_permits`.
- Sandbox tests unskipped in `linux-bwrap`: `every_sandbox_gated_test_…`.

## Docs policy

Before pushing feature or core changes run `python3 scripts/docs-impact.py`:
update the owning guide or add a source-backed `Docs-Impact` trailer. Edit in
place; only folder README indexes may be new. Evidence goes in PRs, screenshots
in `docs/screenshots/`. `DOCS_BUDGET` caps every `.md`: lower trimmed caps;
raises and new rows need approval and `// why:`. After editing a
`scripts/build-self-manual.py::INPUTS` source (this file is one), commit the
regenerated `assets/self/MANUAL.md`.

## Project skills

Start with `cgagentharness-project-guidance`, then the
[Codex](.codex/skills/README.md), [Claude](.claude/skills/README.md) or
[Copilot](.github/skills/README.md) index. Skill edits keep operator-only marks
and limits. Releases: [controls](docs/RELEASING.md).
