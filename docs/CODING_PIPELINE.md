# Coding pipeline

## 9. (Optional, advanced) Arm the coding pipeline

The pipeline owns a disposable clone, plans bounded edits, runs a
fixed check and retains the candidate for human review. The five write
gates are `agentic.enabled`, `mode: write`, `writes_enabled`,
`deepagent_github.enabled` and `allow_git_write_tools`; the master, child
and Git write switches ship false. Each mutation also needs a reason and
confirmation ([write invariants](../INVARIANTS.md#every-write-to-a-repository-is-gated)).

### 9.1 Install and authenticate the GitHub CLI

For remote work, install `gh` and run `gh auth login`.
An authenticated CLI grants no harness write permission.

### 9.2 Edit the configuration file

Merge the gates and explicit `agentic.repo` (`owner/name`) into
the active `config.yaml`. Choose the exact installed local tag, provider
and endpoint under `agentic.deepagent_github`. Console, jobs and schedules
bind to startup planner and retrieval settings; restart after changing
them. The child refuses drift before repository work, and an
Ollama cloud model (a `:cloud`/`-cloud` tag or `/api/show` `remote_host`)
as the local planner. The cloud-provider flags
(`allow_cloud_providers`, `providers.<name>.enabled`) ship true; an enabled
provider without a string `model` refuses to load (exit 3), and a cloud
planner still needs a per-run `confirm-online`
([egress](#cloud-planner-data-egress)). `gh_timeout_sec` and `gh_retries`
must fit the run setup deadline ([shipped defaults](../assets/config.default.yaml)).

### 9.3 Run it from the console

1. Prepare the lock with
   `python3 scripts/prepare-cargo.py /path/to/repo /path/to/home`
   or the desktop [offline chooser](DESKTOP.md#finder-setup-and-local-inference).
2. Stage `/agent run <branch> <instruction>`; optionally pick a fixed
   `/agent checks` profile and bounded `/agent read <path>[#Lx-Ly]`.
3. Submit with `/agent confirm <reason>` (blank or NUL-bearing text refuses
   before a job is saved); monitor `/agent job <job-id>`.
4. Review `/agent status <run-id>` and the complete diff;
   `/agent approve <run-id> <reason>` commits it.
5. `/agent push <run-id> <reason>` authorizes push. `/agent publish <run-id>
   <reason>` opens a draft with the body reviewed via `/agent pr-body <run-id>`.

`/agent cancel` clears staging. `/agent stop` cancels submitted work; a
stopped scheduled run is audited `agent_schedule_failed`, status
`cancelled`. `/agent reject` rejects a candidate; `/agent discard` removes
terminal work.

### 9.4 Stage a session goal as a coding task

`/goal stage <branch>` stages the saved goal for review; `/goal task`
shows linkage and recovers unsubmitted staging. Submission binds the
current goal and stage and refuses duplicates, changed goals and
attachment-pinned sessions. Only `/agent confirm` starts execution, and
changing the goal does not cancel authorized work. `awaiting_review`
requires a decision; `completed_local` records local verification and
approval.

### 9.5 The kill switch

Set `CGAGENTHARNESS_AGENTIC_WRITE_DISABLE` to `1`, `true`, `yes` or `on`
before launch to refuse writes. Disk policy revocation is rechecked at later
mutation and planner boundaries. Neither interrupts a Git command or check
already running.

## Bounded edits

Operator reads bind repository-relative paths or inclusive line windows
(up to eight staged selectors). Local planners may ask for up to six
`=== READ path ===` selectors per run, for the next iteration.
Canonical clone jail, Git-metadata exclusions and denied basenames constrain
both; reads stop at 4,000 characters per file and 12,000 overall.
Content carries its full-file SHA-256 and excerpt completeness.
The worker reports absent, unsafe or oversized selectors; a later
iteration re-reads the source. An unclosed edit/file block keeps nested
READ markers within that malformed block. Denied basenames protect known
sensitive names, not secrets in arbitrary source files.

`FILE` blocks can write new or fully displayed files. `EDITS` binds an
existing file hash and one nonempty unique old span within the shown
excerpt to a replacement. Malformed, ambiguous, mixed or incomplete
proposals refuse as a batch. Injection and size checks apply to final
content, and protected-path controls to raw, canonical, landed
and equivalent-name destinations. Symlinks refuse. Writes
recheck originals and roll back on failure; a failed
rollback quarantines the run ([contract](../INVARIANTS.md#nothing-lands-before-it-is-judged)).
A failed check feeds bounded output to the next eligible iteration. Never
edit a live workspace concurrently.

## Optional repository retrieval

Literal `agentic.deepagent_github.retrieval.enabled` ships true. After
explicit and model-requested reads, the local planner gets bounded Tantivy
matches from tracked and nonignored untracked files, each re-read and
hash-checked. Indexing applies the [clone jail](../INVARIANTS.md#the-clone-jail),
denied basenames and content checks and skips unsafe paths, non-UTF-8 and
scanner refusals; cloud planners receive no retrieval. An oversized path listing disables
retrieval for that step. Run status records selected path, span, hash and
limits; explicit windows cover lexical misses.

## Cloud planner data egress

With the provider enabled and its key saved, stage
`/agent planner grok confirm-online` or `claude confirm-online`
(`/agent planner local` reverts). The child rechecks provider authority
before sending; schedules refuse cloud planners. Each attempt can send the instruction, operator-staged
plan and source windows, selected PR/issue text, and check feedback.
The local handoff scans injection and redacts known secret shapes, while
ordinary repository content can leave. Cloud cannot request
reads. Grok requires `finish_reason: "stop"` and Claude `end_turn`.
Abnormal billed completions fail without applying the proposal or retrying.

## Offline Cargo verification

`prepare-cargo.py` inventories the operator-selected toolchain and vendors
the committed lock into `data/agentic/cargo-prepared/<lock-sha256>`,
offline unless the operator passes `--online`; existing snapshots are never
overwritten. Keep the home outside the candidate. A changed lock, moved
toolchain or SDK requires fresh preparation. Pin the prepared toolchain via
`PATH` and, for rustup, `RUSTUP_TOOLCHAIN`. Preparation runs outside
candidate workspace configuration and runs no build scripts or tests.
Missing offline inputs are setup errors; compile/test failures can guide a
new proposal.

### Execution boundary

Cargo runs in owned scratch with isolated HOME/CARGO_HOME, pinned compiler
inputs, `CARGO_NET_OFFLINE=true` and `--frozen` except fmt, under macOS
Seatbelt or Linux bubblewrap. Candidate, Git metadata and vendors are
read-only; tests write to scratch. A Linux network-namespace fallback
requires explicit opt-in and cannot confine the filesystem
([Cargo boundary](../INVARIANTS.md#native-macos-cargo-boundary),
[process limits](PROCESS_LIFECYCLE.md)).

### Required native gate

With cached dependencies prepared, run
`cargo test --test macos_cargo --locked --offline` with cloud keys empty
and `CARGO_NET_OFFLINE=true` on macOS with usable Seatbelt. Linux CI's
required bubblewrap job exercises real confinement. A matrix skip is not
confinement evidence.

## Git approval and publication

The [approval contract](../INVARIANTS.md#approval-is-bound-to-what-was-reviewed)
binds the exact reviewed bytes, modes and base and refuses foreign staged
changes. Git helpers isolate environment, config, hooks, filters and
replacement objects; a candidate's unsupported includes, helpers, filters,
transport rewrites and content-transforming attributes refuse. Literal
pathspecs and raw blob insertion bind paths, content and executable mode.
A failure after a durable commit may be indeterminate: inspect the recorded
commit and clone before retrying or discarding.

Push pins the recorded origin, destination and approved object ID; publish
opens the draft against the recorded base only if the remote branch still
reads back as the approved commit. Old unpinned runs cannot push. Each
operation rechecks gates and requires its own reason and confirmation.
HTTPS uses the approved GitHub CLI credential helper; GitHub.com SSH can use
the operator's SSH configuration. Each remote readback is point-in-time.

## Isolation check

Server calls cross the fixed shim CLI into a child
([I6](../INVARIANTS.md#i6--process-isolation-between-the-console-and-the-agentic-pipeline)).
