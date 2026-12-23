# Coding pipeline

## 9. (Optional, advanced) Arm the coding pipeline

The pipeline plans bounded edits in a disposable clone, runs a fixed check
and keeps the candidate for review. The five write gates are `agentic.enabled`, `mode: write`, `writes_enabled`,
`deepagent_github.enabled` and `allow_git_write_tools`; the master, child
and Git write switches ship false. Each mutation also needs a reason and
confirmation ([write invariants](../INVARIANTS.md#every-write-to-a-repository-is-gated)).

### 9.1 Install and authenticate the GitHub CLI

For remote work, install `gh` and run `gh auth login`; that grants no
harness write permission.

### 9.2 Edit the configuration file

Merge the gates and explicit `agentic.repo` (`owner/name`) into the active
`config.yaml`, and choose the exact installed tag, provider and endpoint
under `agentic.deepagent_github`. Runs bind startup planner and retrieval
settings (restart after changing them); the child refuses drift and an
Ollama cloud model as the local planner. Cloud-provider flags
(`allow_cloud_providers`, `providers.<name>.enabled`) ship true; an enabled
provider without a string `model` refuses to load (exit 3); a cloud
planner needs a per-run `confirm-online`
([egress](#cloud-planner-data-egress)). `gh_timeout_sec` and `gh_retries`
must fit the run setup deadline.

### 9.3 Run it from the console

1. Prepare the lock with `python3 scripts/prepare-cargo.py <repo> <home>`
   or the desktop [offline chooser](DESKTOP.md#finder-setup-and-local-inference).
2. Stage `/agent run <branch> <instruction>`, optionally a fixed
   `/agent checks` profile and `/agent read <path>[#Lx-Ly]`.
3. Submit with `/agent confirm <reason>` (blank or NUL text refuses before
   any job); monitor `/agent job <job-id>`.
4. Review `/agent status <run-id>` and the full diff;
   `/agent approve <run-id> <reason>` commits.
5. `/agent push <run-id> <reason>` pushes; `/agent publish <run-id> <reason>`
   opens a draft whose body `/agent pr-body <run-id>` shows.

`/agent cancel` clears staging; `/agent stop` cancels submitted work (a
stopped schedule run is audited `agent_schedule_failed`, `cancelled`);
`/agent reject` rejects a candidate; `/agent discard` removes terminal work.

### 9.4 Stage a session goal as a coding task

`/goal stage <branch>` stages the saved goal; `/goal task` shows linkage
and recovers unsubmitted staging. Submission binds goal and stage and
refuses duplicates, changed goals and attachment-pinned sessions. Only
`/agent confirm` starts execution; changing the goal cancels no authorized
work. `awaiting_review` needs a decision; `completed_local` records local
verification and approval.

### 9.5 The kill switch

`CGAGENTHARNESS_AGENTIC_WRITE_DISABLE` set to `1`, `true`, `yes` or `on`
before launch refuses writes
([timing](../INVARIANTS.md#every-write-to-a-repository-is-gated)).

## Bounded edits

Operator reads bind repository-relative paths or inclusive line windows
(up to eight). Local planners may request up to six `=== READ path ===`
selectors per run for the next iteration.
The clone jail, Git-metadata exclusions and denied basenames constrain
both; reads stop at 4,000 characters per file and 12,000 overall and carry
the full-file SHA-256 and excerpt completeness. Absent, unsafe or oversized
selectors are reported. READ markers inside an unclosed edit/file block stay
in that block. Denied basenames protect known sensitive names, not secrets
in arbitrary files.

`FILE` blocks can write new or fully displayed files. `EDITS` binds an
existing file hash and one unique nonempty span of the shown excerpt to a
replacement. Malformed, ambiguous, mixed or incomplete
proposals refuse whole. Injection and size checks apply to final
content, protected-path controls to raw, canonical, landed and
equivalent-name destinations; symlinks refuse. Writes recheck originals and roll back; a failed rollback quarantines the run ([contract](../INVARIANTS.md#nothing-lands-before-it-is-judged)).
A failed check feeds bounded output to the next iteration. Never edit a
live workspace concurrently.

## Optional repository retrieval

Literal `agentic.deepagent_github.retrieval.enabled` ships true. After
explicit and model-requested reads, the local planner gets bounded Tantivy
matches under the [clone jail](../INVARIANTS.md#the-clone-jail); cloud
planners receive none. An oversized path listing disables retrieval for
that step. Run status records path, span, hash and limits.

## Cloud planner data egress

With the provider enabled and keyed, stage `/agent planner grok
confirm-online` or `claude confirm-online` (`local` reverts). The child rechecks provider authority
before sending; schedules refuse cloud; chat stays available. Each attempt can send the
instruction, staged plan and source windows, selected PR/issue text and
check feedback. The handoff scans injection and redacts known secret
shapes; ordinary source can leave. Cloud cannot request
reads. A billed completion other than Grok `stop` or Claude `end_turn` fails
without applying or retrying.

## Offline Cargo verification

`prepare-cargo.py` inventories the selected toolchain and vendors the
committed lock into `data/agentic/cargo-prepared/<lock-sha256>`, offline
unless given `--online`; snapshots are never overwritten. Keep the home outside the candidate; a changed lock, toolchain
or SDK needs fresh preparation; pin the toolchain via `PATH` and, for
rustup, `RUSTUP_TOOLCHAIN`. Preparation ignores candidate workspace
configuration and runs no build scripts or tests. Missing inputs are
setup errors; compile/test failures can guide a new proposal.

### Execution boundary

Cargo runs in owned scratch with isolated HOME/CARGO_HOME, pinned inputs, `CARGO_NET_OFFLINE=true` and `--frozen` except fmt, under macOS
Seatbelt or Linux bubblewrap. The opt-in Linux network-namespace fallback
does not confine the filesystem; see the
[Cargo boundary](../INVARIANTS.md#native-macos-cargo-boundary).

### Required native gate

On macOS with usable Seatbelt and cached dependencies, run
`cargo test --test macos_cargo --locked --offline` with cloud keys empty
and `CARGO_NET_OFFLINE=true`. CI's required `linux-bwrap` job runs every
sandbox-gated test unskipped; a skip is not confinement evidence.

## Git approval and publication

[Approval](../INVARIANTS.md#approval-is-bound-to-what-was-reviewed)
binds reviewed bytes, modes and base and refuses foreign staged
changes. Git helpers isolate environment, config, hooks, filters and
replacement objects; a candidate's includes, helpers, filters, transport
rewrites and content-transforming attributes refuse. Literal pathspecs and
raw blobs bind paths, content and mode.
After a durable commit a failure may be indeterminate: inspect the commit
and clone before discarding; approving again completes a killed approve.

Push pins the recorded origin, destination and approved object ID; publish
opens the draft against the recorded base only while the remote branch
reads back as the approved commit. Unpinned legacy runs cannot push. Each
rechecks gates. Closing the page stops no step; read `/agent status`. HTTPS
uses the gh credential helper; GitHub.com SSH the operator's
configuration. Readbacks are point-in-time.

## Isolation check

Server calls reach the pipeline only via the shim
([I6](../INVARIANTS.md#i6--process-isolation-between-the-console-and-the-agentic-pipeline)).
