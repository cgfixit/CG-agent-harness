---
name: cgagentharness-optimize
description: Finds evidence-backed Rust, runtime, desktop and CI improvements in CG-agent-harness by running area-sharded read-only scans, reproducing every finding by running code, and grouping survivors into focused draft PRs when the operator approves implementation. Use for an optimization or maintainability sweep of this repo, not for one already-known fix.
argument-hint: "[shard or path to scan]"
---

# CG-agent-harness Optimize

Output is **reproduced findings**, not suspicions; zero is a complete result.
The default is **report-only** (steps 1-3 and 6). Implementation (4-5), and any
push, PR or `@codex review`, need the operator's explicit approval; a request
that asks for fixes or PRs is that approval. Human merges.

## 1. Pick shards and scan (read-only)

Run `git fetch origin main && git status -sb` and report the tree state. Scan
what `ARGUMENTS` names: a shard, a path, or a feature (map it to shards).
Otherwise take the two shards that the most `[fix]` commits touched in
`git log --first-parent --since='1 month' --name-only origin/main`: defects
cluster where fixes land.

| Shard | Scan | Read first (INVARIANTS.md) | Look for |
|---|---|---|---|
| web | `src/server/{web_*,chat_web*,chat_diag,fetch_confirm,attachment*,docx,mcp*,browser_jobs}.rs`, `chat_web/`, `routes/browser.rs`; `src/common/{dns,typed_urls,browser*,mcp*,pdf_text*}.rs`; `browser/sidecar.mjs` | Public web evidence; Private MCP; I6 (browser edges) | budgets that end or skip work early, coverage that misreports what was read, permission rechecks, pinned DNS, provider order, Firecrawl same-URL only |
| chat | `src/server/{sessions,session_*,slash,prompts,notification*,loop_runner,style}.rs`, `routes/{core,panels,persona,goals,loop_runner,skills,style,session_io,diag,notifications}.rs`; `src/llm` | Session export; Completion notifications; Self-knowledge; /diag; Inference spend; Provider keys live | request limits, audit and spend on cancelled or withheld replies, local-only export, `/loop` attaches no MCP tool |
| memory | `src/server/{structured_memory*,memory_notes,notes_corpus,retrieval*,passage_index,compaction}.rs`, `compaction/`, `routes/{structured_memory,notes_corpus}.rs` | Account, transport; Local chat compaction | owner isolation, text lost or cut, bounded reads, live-setting saves |
| foundation | every other file in `src/server` and `routes/` (state, transport, schemas, config_reload, env_keys, views, `routes/{auth,ollama}.rs`, …); `src/common/{auth*,authz,home*,config,credential_store,audit}.rs` | Account, transport; Secrets never reach; Reload changes limits | sign-in and lockout, session authority, setting reload, status text that contradicts the gate |
| edge | `src/shim`; `src/server/{guards,headers,agent_*}.rs`, `routes/{mod,agent}.rs`; compare `src/agentic/commands.rs` | I6; The browser never supplies a command; A detached run; Scheduled agentic runs | guard order, `ACTIONS` vs dispatch, argv, shim budget vs child bounds, `prepare_run` lockstep |
| agentic | `src/agentic` | The clone jail; Nothing lands before it is judged; Approval is bound | writer gates, jail, sandbox, digest binding, `gh` client, dead paths |
| build | rest of `src/common`, `src/netconnect`, `desktop/src`, `scripts/` | Netconnect; Telemetry and unreviewed dependencies | timeouts, bounded capture, child env, packaging order and atomicity |
| ci-tests | `.github/workflows`, `tests/` | Signals weaker than their name | assertions that accept two outcomes, tests that pass for the wrong reason, false red or green runs, path filters that miss an input |

One read-only subagent per shard, at most 2 per task (`CLAUDE.md`); more needs
the operator's yes first. Scan further shards yourself, or name them as not
scanned. A shard too large to read whole: brief the files those fixes touched
and their callers, and report the rest as not scanned. Without a subagent tool,
scan serially from the same brief. First list what each brief must skip: open
PRs, open issues, and the shard's fixes in the last month.

Mistake classes behind most merged fixes. Give each brief those that fit:

- **Stale authority**: an account, policy or gate read before a wait and trusted
  after it.
- **Unrecorded outcome**: audit, spend or run state lost when a call is
  cancelled, withheld or fails halfway.
- **Residue**: state changed before the refusal that should have prevented it,
  or one failed item that stops a cleanup of many.
- **Drifted sibling**: two paths answer the same question differently (a list
  against the gate it describes, one child spawn against the others).
- **Wrong limit**: a cap treated as a spent budget, or text cut without saying so.

A subagent sees only its brief, so each brief carries everything:

> Read-only: no edits, no cargo or builds, no network; never open
> `docs/learning/`. Scan only `<paths>` for defects a user, operator or caller
> would notice. First read `AGENTS.md` Traps and the INVARIANTS.md sections
> `<read first>`. Skip `<already fixed or open>`. Report every defect you can
> trace from a concrete input to a wrong result by reading the whole function
> and its callers, not grep hits; ranking happens later. Per finding: title;
> `path:lines`; trigger; impact; the strongest argument against it and why that
> fails; a test or command that would show it; smallest fix; severity;
> likelihood; confidence. List weak or killed candidates in one line each, and
> what you did not read. Zero findings is a valid result. Do not report the
> tells below.

**Tells.** Each is a documented decision. Code or another doc *contradicting*
the decision, or an input that defeats its stated test, **is reportable**: quote
both sides.

- Restates a decision in the document's own terms (cite the line): Linux
  `unshare --net` is network-only; the disposable-copy proof on approve;
  ad-hoc signing (`docs/DESKTOP.md`).
- Flags what a test already pins (`AGENTS.md` Rule enforcers): duplicated
  constants, blocking work in async fns, route counts. An unpinned duplicate is
  reportable.
- Calls a signal a defect only because its name overstates it, where "Signals
  weaker than their name" lists it and the code matches.
- Style, file size, a newer dependency, a speculative speedup.
- CI hardening already done: SHA pins, permissions, concurrency, timeouts,
  zizmor/actionlint/shellcheck, `cargo deny` on both crates, daily advisories,
  `--locked`, Dependabot. A path outside the mechanism is a gap: show it with
  `git ls-files`.

Behind a gate that ships closed: report it as **latent**, naming the gate key and
the config that opens it. Drop it only if no operator setting or request can.

## 2. Reproduce

Running code is the verifier; a second model rereading the claim is not. For
each candidate, best first: open the lines yourself, look for a test or doc that
already settles it, then make it fail with a focused test or a live run from an
owned temp `CGAGENTHARNESS_HOME` (`verify-cg-agent-harness` drives accounts and
the console from an empty home). Quote the wrong result.

- Fails as claimed: keep it.
- Passes: the claim, the test or the binary is wrong. Find out which before
  dropping it; worktrees sharing a `CARGO_TARGET_DIR` overwrite each other's
  binary, so check that the one you ran holds the code you mean.
- Cannot run here (macOS, hardware, paid key): keep it only with a traced path,
  labelled **unproven**.

A documented behavior that the code matches is intentional: drop it.

## 3. Dedup and select

List open PRs (`gh api 'repos/{owner}/{repo}/pulls?state=open&per_page=100'`
or read-only GitHub MCP calls). Drop covered candidates and CyClaw-product ideas
(a sibling project). Rank by severity (correctness and security, then
auditability, CI, performance, maintainability), then likelihood, then effort.
Select 0-4 chunks, one concern each; one solid chunk beats four thin ones.

## 4. Implement (only on explicit approval)

Work in a separate worktree from `origin/main`, on the branch the session
assigns or `claude/optimize-<slug>`; never commit to `main`. A shared hotspot
file (`ci.yml`, `config.default.yaml`, `INVARIANTS.md`, `AGENTS.md`, `src/shim`,
`REGISTERED_PATHS`, `deny.toml`): consolidate into one PR, or defer the later
chunk until the first merges. Never stack bases.

Before editing, grep every caller and sibling: fix the shared cause once, and
keep the step 2 reproduction as the test. Core paths (listed in `AGENTS.md`)
need an invariant statement in the PR body, and the operator runs
`/cgagentharness-invariant-guard`. Also: `cgagentharness-config-guard`,
`cgagentharness-write-policy-redteam`, `dep-sync` (lock or toolchain drift).

Trial-merge each branch against every open PR head with
`git merge-tree --write-tree HEAD origin/<branch>` and fill
`## Suggested merge order of open PRs` from the template.

## 5. Check each chunk

`AGENTS.md` Quality bar owns the commands (fmt, clippy, `lint-diff.py`). Then
**run the changed code**: the reproduction now passes, it fails again with the
fix reverted, and a console or route change is driven through a real server, in
Chromium when the page changes.

Run single tests with the provider keys and
`CGAGENTHARNESS_AGENTIC_WRITE_DISABLE` unset (`env -u`), not empty: an empty
value still counts as set and fails key tests; full suites are CI's, so leave
that PR row unchecked and name the skip and head SHA under Risks. `desktop/` is a
separate crate that a Linux host cannot compile: say the compile is
`desktop-check.yml`'s. Workflow edits: `scripts/lint-workflows.sh`. Performance
claims need before/after numbers with conditions.

When approved to publish: draft PR from `.github/PULL_REQUEST_TEMPLATE.md`,
`scripts/check-pr-template.sh <body-file>`, then read the advisory review gate.

## 6. Report

Shards scanned and **not** scanned; candidates -> killed (with the reason) ->
kept (latent or unproven labelled); chunks with merge order; checks run and
skipped. Never weaken a test, gate or invariant for speed or tidiness; I6 and the
closed write gates are not optimization targets. Never transplant CyClaw topology
or defaults.
