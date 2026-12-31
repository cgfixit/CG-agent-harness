# Coding pipeline

## 9. (Optional, advanced) Arm the coding pipeline

The
[separate process](../INVARIANTS.md#i6--process-isolation-between-the-console-and-the-agentic-pipeline)
plans bounded edits in a disposable clone, runs fixed checks and retains
candidates for review. Writes require `agentic.enabled`,
`mode: write`, `writes_enabled`, `deepagent_github.enabled` and
`allow_git_write_tools`. The master, child and Git write switches ship
false. Mutations require reasons and confirmation
([write invariants](../INVARIANTS.md#every-write-to-a-repository-is-gated)).

### 9.1 Install and authenticate the GitHub CLI

Install `gh` and run `gh auth login`. Harness writes remain gated.

### 9.2 Edit the configuration file

In `config.yaml`, set the gates, `agentic.repo` (`owner/name`) and
`agentic.deepagent_github` (exact installed tag, provider, endpoint).
Restart after planner or retrieval changes. The child refuses drift
and local use of Ollama cloud models. Cloud flags
(`allow_cloud_providers`, `providers.<name>.enabled`) ship true.
Enabled providers require a string `model` (otherwise exit 3).
Cloud runs require [`confirm-online`](#cloud-planner-data-egress).

Setup must stay below 900 s including GitHub retries, compiler probes
and local Ollama model checks (5 s before cloning and per iteration).
On `AGENTIC_BUDGET_EXCEEDED` during setup, lower `gh_timeout_sec` or
`gh_retries` and restart.

### 9.3 Run it from the console

1. Prepare the lock with `python3 scripts/prepare-cargo.py <repo> <home>`
   or the desktop [offline chooser](DESKTOP.md#finder-setup-and-local-inference).
2. Stage `/agent run <branch> <instruction>`. Optionally add a fixed
   `/agent checks` profile, `/agent read <path>[#Lx-Ly]`, a reviewed `.md`
   or `.txt` file with `/agent plan`, `/agent iterations <n>` (1–10), and
   `/agent pr <n>` or `/agent issue <n>` context (each replaces the other).
3. Submit with `/agent confirm <reason>` (blank or NUL text refuses before
   any job); monitor `/agent job <job-id>`.
4. Review `/agent status <run-id>` and the full diff;
   `/agent approve <run-id> <reason>` commits.
5. `/agent push <run-id> <reason>` pushes; `/agent publish <run-id> <reason>`
   opens a draft whose body `/agent pr-body <run-id>` shows.

`/agent cancel` clears staging; `/agent stop` cancels submitted work;
`/agent reject` rejects a candidate; `/agent discard` removes terminal
work.

### 9.4 Stage a session goal as a coding task

`/goal stage <branch>` stages the saved goal; `/goal task` shows linkage
and recovers unsubmitted staging. Submission binds goal and stage and
refuses duplicates, changed goals and attachment-pinned sessions. Only
`/agent confirm` or a schedule starts execution; changing the goal cancels no authorized
work. `awaiting_review` needs a decision; `completed_local` records local
verification and approval. The header's **Schedules** button (needs
`agentic.enabled`) previews five occurrences, then
activates the staged goal's interval (60 seconds to 7 days) or cron schedule with a
reason and confirmation; each run rechecks every gate
([contract](../INVARIANTS.md#scheduled-agentic-runs-cannot-skip-reviewed-goal-or-write-gates)).

### 9.5 The kill switch

`CGAGENTHARNESS_AGENTIC_WRITE_DISABLE` set to `1`, `true`, `yes` or `on`
before launch refuses writes
([timing](../INVARIANTS.md#every-write-to-a-repository-is-gated)).

## Bounded edits

Operator reads bind repository-relative paths or line windows
(up to eight). Local planners may request up to six `=== READ path ===`
selectors per run. The clone jail, Git-metadata exclusions and denied
basenames constrain both; reads stop at 4,000 characters per file and
12,000 overall. Absent, unsafe or oversized selectors are reported. Denied
basenames protect known sensitive names, not secrets in arbitrary files.

`FILE` blocks can write new or fully displayed files. `EDITS` binds an
existing file hash and one unique nonempty span of the shown excerpt to a
replacement. Malformed, ambiguous, mixed or incomplete proposals refuse
whole. Injection, code-shape and size checks cover final content, protected-path
controls every equivalent destination; symlinks refuse. Writes recheck
originals and roll back; a failed rollback quarantines the run
([contract](../INVARIANTS.md#nothing-lands-before-it-is-judged)). A failed
check feeds bounded output to the next iteration, which sees files the
run created (cloud planners included, redacted). Never edit a live
workspace concurrently.

## Optional repository retrieval

Literal `agentic.deepagent_github.retrieval.enabled` ships true. After
those reads, the local planner gets bounded Tantivy matches under the
[clone jail](../INVARIANTS.md#the-clone-jail); cloud planners receive none. An oversized path listing disables retrieval for
that step.

## Cloud planner data egress

With the provider enabled and keyed, stage `/agent planner grok
confirm-online` or `claude confirm-online` (`local` reverts). The child
rechecks provider authority before sending; schedules refuse cloud. Each
attempt can send the instruction, staged plan and source windows, selected
PR/issue text and check feedback. The handoff scans injection and redacts
known secret shapes; ordinary source can leave. A billed completion other
than Grok `stop` or Claude `end_turn` fails without applying or retrying.

## Offline Cargo verification

`prepare-cargo.py` inventories the selected toolchain and vendors the
committed lock into `data/agentic/cargo-prepared/<lock-sha256>`, offline
unless given `--online`; snapshots are never overwritten. Keep the home
outside the candidate; a changed lock, toolchain or SDK needs fresh
preparation; pin the toolchain via `PATH` (rustup:
`RUSTUP_TOOLCHAIN`). Preparation ignores candidate workspace configuration
and runs no build scripts or tests.

### Execution boundary

Cargo checks run offline under Seatbelt or bubblewrap with isolated
HOME/CARGO_HOME, pinned inputs and `--frozen` except fmt. Before planning,
compiling checks share 30 s to build an empty crate per distinct
`--target`/`--config` combination, linked where `cargo build` links.
Every iteration rechecks permissions. On `HARD_SANDBOX_UNAVAILABLE` (exit 3),
check the compiler, linker and `.cargo/config.toml`.
The opt-in Linux network-namespace fallback does not
confine the filesystem ([boundary](../INVARIANTS.md#native-macos-cargo-boundary)).

### Required native gate

On macOS (cached dependencies), run `cargo test --test macos_cargo
--locked --offline` with cloud keys empty. Skips prove nothing.

## Git approval and publication

[Approval](../INVARIANTS.md#approval-is-bound-to-what-was-reviewed) binds
the reviewed bytes, modes and base and refuses foreign staged changes. A
candidate's includes, helpers, filters, transport rewrites and
content-transforming attributes refuse. A failure after a durable commit
may be indeterminate: inspect commit and clone before discarding;
approving again completes a killed approve.

Push pins the recorded origin, destination and approved object ID; publish
opens the draft against the recorded base only if the remote branch still
reads back as the approved commit. Unpinned legacy runs cannot push. Each
rechecks gates. Closing the page stops no step. HTTPS uses the gh
credential helper, GitHub.com SSH your own configuration. Readbacks are
point-in-time.
