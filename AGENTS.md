# AGENTS.md — CGagentHarness operating manual

A "never" bends only with explicit operator approval. Read [INVARIANTS.md](INVARIANTS.md) before core paths:
`src/shim/`, `src/server/{guards,headers,routes/mod}.rs`,
`src/common/authz.rs`, `src/agentic/{writer,workspace}.rs`,
`src/agentic/executor/sandbox.rs`, `assets/config.default.yaml`.
Open `docs/learning/*` only when asked.

## Where truth lives

1. Code. 2. `assets/config.default.yaml` (tunables: read, never copy).
3. `INVARIANTS.md`. 4. This file. 5. `README.md`.
Fix prose that contradicts code in the same PR.

## The map

- `cgagentharness serve` is the loopback console (`src/server`); `account`,
  `web`, `tls`, `mcp-key` are its CLI. `agentic` (`src/agentic`) runs only as
  the shim's child. In netconnect only `diag` dials (budgeted `Dialer`).
- State: `~/.CGagentHarness` (`CGAGENTHARNESS_HOME`); coding writes stay in
  its `data/agentic/workspaces` clones. Defaults seed new homes only; an
  existing `config.yaml` is never rewritten.

Guide and `INVARIANTS.md` section first:

| Changing | Read first / trap |
|----------|-------------------|
| Accounts, TLS | [Portal](docs/SECURE_RESEARCH.md#accounts-and-roles), [trust](docs/DESKTOP.md#ownership-ports-and-security-boundaries) |
| Web | [Search](docs/SECURE_RESEARCH.md#google-search), [router](docs/WEB_DECISION_ROUTER.md): listings grant admins exact-URL reads (`web.search.result_reads`); composed wildcard URLs need Approve (`web.fetch_provenance`); redirects need `web.follow_permitted_redirects` (ships on). |
| PDF text | [PDF](docs/CONSOLE.md#pdf-text): only `pdf-text-worker` parses; Firecrawl gets what it cannot read. |
| `/browse` | [Browser](docs/Browser-Use.md), [I6 edges](INVARIANTS.md#i6--process-isolation-between-the-console-and-the-agentic-pipeline): request-only origins; non-GET/HEAD held; takeover sends one (id, hash, `confirm`, `reason`); sidecar and lockfile must match the build. |
| Firecrawl, research | [Research](docs/SECURE_RESEARCH.md#fetch-discovery-and-research), [jobs](INVARIANTS.md#a-detached-run-cannot-outlive-its-gates): key-gated, same-URL. |
| Provider keys | [Storage](docs/INSTALL.md#supported-managed-keys): the environment wins, even empty. |
| Memory | [Contract](docs/STRUCTURED_MEMORY.md#two-memory-systems): notes, corpus and facts are distinct. |
| Pipeline, `/loop` | [Pipeline](docs/CODING_PIPELINE.md), [jobs](docs/INSTALL.md#retained-jobs-and-runs), [loops](docs/CONSOLE.md#71-sessions-and-bounded-chat-continuation): retrieval and publication gate separately. |
| MCP, subprocesses | [MCP](docs/MCP.md), [lifetimes](docs/PROCESS_LIFECYCLE.md): process groups are not containment; inbound is read-only, owner-bound. |
| Models | [Models](docs/MODELS.md): never send `num_ctx`. |
| Spend, webhooks | [Spend](docs/SPEND_AND_NOTIFICATIONS.md): estimates are not charges. |
| Config reload | [Reload](docs/INSTALL.md#reload-limits-without-a-restart): `config_reload.rs::RELOADABLE`; authority needs a restart. |
| netconnect, `/diag`, exit codes | [netconnect](docs/netconnect.md), [diag](docs/TROUBLESHOOTING.md): untrusted context, no authority. |

## Traps

- **Never** make `src/{server,shim,llm,common,netconnect}` reference
  `crate::agentic`, or `src/agentic` server or shim (I6). Cross only via
  `src/shim` and the CLI whitelist.
- Keep callerless shim actions `test`, `context`, `propose-skill`, `apply-skill`.
- Only literal YAML `true` is on (`flag_is_true`); quoted `"true"` and missing
  keys are off (except `config::MISSING_MEANS_ON`). `AppConfig::load` refuses
  malformed numbers (`FLOAT_KEYS` may be floats); read keys by literal name.
- Refuse other malformed input when parsing, naming the field, never its
  value; missing means default; leniency needs approval.
- Write gates `agentic.enabled`, `deepagent_github.enabled`,
  `allow_git_write_tools` ship false; read-only `retrieval.enabled` there
  ships true. Never default `confirm` or make `reason` optional.
- The browser never supplies a command: fixed argv; free text is one
  `--opt=value` or a temp file.
- Console: keep `__CYCLAW_CSRF_TOKEN__`, `__CYCLAW_CSP_NONCE__` and
  `X-CyClaw-CSRF` verbatim; replies check `sessionRevision`
  before rendering.
- Operators set `GROK_API_KEY` and
  `CGAGENTHARNESS_AGENTIC_WRITE_DISABLE`: tests never assert on provider keys
  (CI blanks them) and isolate the kill switch. Never flip `EXECUTION_ENABLED` or OR the switch to go green.
- Save a live setting before publishing it (`panels::commit_setting`); refuse
  before changing state.
- Keep `[profile.dev.package."*"] opt-level=3` (scrypt).
- Weak-hash label lines end `DevSkim: ignore DS126858 because …` (CG006).
- Pinned egress reuses `common::dns::lookup_bounded` and
  `web_search::pinned_client_builder`; callers authorize destinations;
  fixture bypasses need `test-support`. Only cloud clients use the OS store.
- Sidecar fixtures (`browser guards`, …) need Chrome's sandbox: never root.

## Quality bar

- Per clone: `bash scripts/ensure-githooks.sh`.
- CI gate: `cargo fmt --all -- --check`, `cargo clippy --all-targets
  --all-features -- -D warnings`, `cargo test --all-targets`,
  `cargo deny --all-features check`. Rust 1.89 (desktop 1.90).
  A skipped cargo-deny is not evidence.
- Locally: lint (fmt, clippy, `python3 scripts/lint-diff.py`), then run the
  changed code and focused tests; full suites are CI's. Docs:
  `cargo test --test invariant_guard markdown_stays`;
  workflows: `scripts/lint-workflows.sh`.
- Windows is unsupported (#1222). Green is not desktop evidence:
  `desktop-check.yml` runs only on a path-regex match.
- Changed a shipped default, refusal order or exit code? Run every test `rg`
  finds. Refusal tests compare the code, not only the status.
- Never merge a bump with red `check_otel`; move its reviewed pin in that PR.
  Re-running an old CI run cancels a newer one.
- New routes: `routes/mod.rs::REGISTERED_PATHS`, `ROUTE_CAPS` (and
  `views.rs`). New shim actions: `ACTIONS`, `JSON_ACTIONS`,
  `commands.rs::dispatch`, the guard's whitelist.
- Agent runs, jobs and schedules share `prepare_run`; `/loop` gets no MCP tools.
- PRs: draft, one concern, driver-prefixed branch **based on `main`**, title
  `[prefix] - Sentence`, template body (`scripts/check-pr-template.sh`);
  core-path changes need an invariant statement. Before publishing, refresh
  `origin/main` and open PRs; trial-merge overlaps, manual and doc caps too.
- Read the `review gate` before merging. `@codex review` comments
  need operator approval.

## Rule enforcers

| Rule | Enforcer |
|------|-------------|
| Duplicated constants (never deduplicate), `/loop` limits | `duplicated_constants_still_agree` |
| Async fns: no SQLite, file or hash work (`off_worker`) | `async_fns_leave_blocking_…` |
| Secret-free assertion messages, held test ports, live doc headings | `lint-diff.py` CG011–CG014 |
| Workflows: retried apt, complete path filters | `lint-actions.py` |
| Verify credential writes/rollback | `update_verified` |
| Recheck authority after waits | `owner_permits` (copies fail) |
| Sandbox-gated tests run unskipped in `linux-bwrap` | `every_sandbox_gated_test_…` |

## Docs policy

Before pushing feature or core changes, run `python3 scripts/docs-impact.py`;
update the owning guides or add a source-backed `Docs-Impact` trailer. Edit in
place; only folder README indexes may be new (150 words unless budgeted).
Evidence goes in PRs, screenshots in `docs/screenshots/`. `DOCS_BUDGET` caps every `.md` (1
MiB/file): lower trimmed caps; new rows or raises need approval and
`// why:`. Unlist deleted docs (CG008). Broad
syncs: `doc-sync`, `dep-sync`; `cgfixit` reviews Markdown diffs and
[dependency watches](docs/DEPENDENCIES.md#retained-constraints) weekly.
Edited a `scripts/build-self-manual.py::INPUTS` source (or this)?
Regenerate and commit `assets/self/MANUAL.md`.

## Project skills

Start with `cgagentharness-project-guidance`, then the
[Codex](.codex/skills/README.md), [Claude](.claude/skills/README.md) or
[Copilot](.github/skills/README.md) index. Skill edits keep
operator-only marks and authority limits. Releases: [controls](docs/RELEASING.md).
