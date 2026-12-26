---
name: cgagentharness-gotchas
description: Session-tested traps for working on CG-agent-harness. Load before install/verify, desktop packaging, Chrome acceptance CI, clippy/toolchain fights, or when something hangs or looks green for the wrong reason.
---

# CG-agent-harness gotchas

Traps that `AGENTS.md`, `CLAUDE.md` and `INVARIANTS.md` do not already cover:
results that look green, or red, for the wrong reason.

## 1. Clippy is the wrong binary on some Macs

- **Symptom:** `scripts/verify-local.sh` fails clippy with toolchain/proxy skew;
  rustup's `cargo-clippy` older than Homebrew's.
- **Wrong fix:** `#allow` the warnings or drop `-D warnings`.
- **Right fix:** `CLIPPY="/opt/homebrew/bin/cargo-clippy clippy" scripts/verify-local.sh`;
  bare `cargo-clippy` skips `--all-targets`.
- **Evidence:** `scripts/verify-local.sh`.

## 2. Chrome chat-browser acceptance flakes

- **Symptom:** CI red on chat-browser acceptance; intermittent "Chrome didn't
  start" / session attach failures.
- **Wrong fix:** Delete the acceptance job or weaken assertions until green.
- **Right fix:** The starter already retries one failed launch (#43), so a
  `Chrome must start` failure prints both attempts: read them, then fix the
  starter or quarantine with tracking; never hollow the test. A password field
  that keeps its value after a refresh points at autofill flags, not the console.

## 3. Desktop packaging: lipo / sign / embed-SHA256 order

- **Symptom:** Checksums never match after local resign; Gatekeeper weirdness;
  sidecar digest verification fails.
- **Wrong fix:** Re-sign the sidecar **after** digest embed; mix ad-hoc and
  Developer ID steps without documenting which artifact is which.
- **Right fix:** Order is **lipo → sign → embed-SHA256**. Ad-hoc (`--sign -`) ≠
  Developer ID / notarized. WKWebView shell ≠ HTTP console: fetch/CSRF behavior can differ in the native wrapper.
- **Evidence:** `scripts/package-desktop.sh`; `docs/RELEASING.md`.

## 4. Seatbelt permission errors ≠ app regression

- **Symptom:** Sandbox verify fails with permission denied; patch softens the
  Seatbelt profile or skips sandbox tests.
- **Wrong fix:** Weaken assertions or broaden the profile to silence noise.
- **Right fix:** Reproduce with owned temp `CGAGENTHARNESS_HOME` + unique port.
  Distinguish environment/Seatbelt noise from product bugs. No backend ⇒ exit 3
  remains correct fail-closed behavior.
- **Evidence:** `INVARIANTS.md` judged-before-land; `agentic_foundations` sandbox_* tests.

## 5. Shared listener ≠ this bundle

- **Symptom:** Smoke "passes" against a leftover `serve` on `:8790` from another
  checkout or build.
- **Right fix:** Owned temp `CGAGENTHARNESS_HOME`, unique port, kill/own the
  process you started.
- **Evidence:** `scripts/smoke-ollama.sh`.

## 6. `github.paginate` result consumed as `{data}`

- **Symptom:** A workflow step dies with
  `TypeError: Cannot read properties of undefined (reading 'find')`, on
  *every* PR, not intermittently.
- **Right fix:** `github.rest.issues.listComments(...)` resolves to `{data: [...]}`;
  `github.paginate(github.rest.issues.listComments, ...)` resolves to the **array
  itself**. Change the consumer too: `comments.find(...)`, not
  `comments.data.find(...)`. Audit every
  `await github.paginate` call site in `.github/workflows/` at once
  (`pr-template-check.yml`, `review-gate*.yml`); all must read the array directly.
- **Check before pushing:** run the extracted `github-script` block under
  stubs with `listComments` paging by 30 and a marker on page 2.

## 7. Ephemeral port handed to a child, and `serve` exits **0** when it is taken

- **Symptom:** Intermittent red in `scripts/test-desktop-backend.py` with
  `AssertionError: 0 is not None : headless startup exited`, or
  `AssertionError: 0 == 0`; neither mentions ports.
- **Right fix:** A port bound on `:0`, read back and closed is only advisory:
  it must be released before the child binds, so anything can take it in
  between. Retry on a fresh port. Two traps:
  - **`serve` exits 0 on port-in-use**, printing "CGagentHarness may already be
    running on 127.0.0.1:PORT" to **stdout** (stderr empty), because
    `port_in_use` is checked *before* `.env` is read. A test asserting a
    non-zero refusal then fails without exercising its path.
  - **Do not truncate captured output between attempts** if a later assertion
    reads that file. That suite's credential-disclosure `assertNotIn` checks
    read the child's captured output; truncating erases a leak from a failed
    attempt, and a clean retry passes.
- **Evidence:** `scripts/test-desktop-backend.py` (`free_port`,
  `await_headless`, `serve_expecting_refusal`); `ModelFixture` and
  `test_unrelated_listener_is_never_adopted` show the keep-the-listener-open
  variant where that is possible.

## 8. A push does **not** re-trigger the Codex review

- **Symptom:** You push review fixes, the PR goes green, and the fixes merge
  unreviewed.
- **Right fix:** Codex reviews trigger on *open for review*, *mark draft ready*,
  and an explicit `@codex review` comment, **not** on a push. After pushing a
  fix, tell the operator the fixes are unreviewed and let them decide: never
  comment `@codex review` without their approval. If they approve, check that
  the **Reviewed commit** SHA matches your head. A superseded run reads
  `cancelled` (`cancel-in-progress`): not a failure, and not a verdict.

## 9. The docs audit agent can cite lines that do not exist

- **Symptom:** A drift report quotes a line the file does not have; the edit
  fails, or inserts prose at a guessed location.
- **Right fix:** Every audited claim is a *hypothesis*. `grep` the quoted anchor
  before editing; skip it if it does not match. Quote
  code values from `rg`, never from the report.

## 10. Memory gate slash aliases are not the config key names

- **Symptom:** Docs (or a doc fix) write `/memory auto-retrieval on` or
  `/memory auto-consolidation on`; the console rejects them.
- **Right fix:** The console alias map is `gateMap` in
  `assets/static/harness.html` and the help line in `src/server/views.rs`:
  `capture|recall|retrieval|auto-retrieve|consolidation|auto-consolidate|
  auto-suggest-chat|auto-suggest-coding`. The HTTP body for
  `POST /api/structured-memory/gates` takes the *config* name
  (`episode_capture`, `explicit_recall`, `auto_retrieval`, ...) instead.

## 11. Do not cut a release the maintainer already cut

- **Symptom:** Asked to "cut a release after the PR", you dispatch
  `release.yml` with `publish=true`; it fails with
  "Candidate tag already exists" or "Release already exists (including drafts)".
- **Right fix:** Never retry, delete the draft or push a tag by hand. Before any
  dispatch, list `release.yml` runs and releases. A
  tag push (`push` event, `head_branch: vX.Y.Z`) or a pending
  `workflow_dispatch` on the same SHA means the release is already in flight;
  watch that run instead. A green `Bundle` run on the exact main
  SHA is a hard precondition for `workflow_run`/`workflow_dispatch` releases.

## 12. PR CI is not main CI

- **Symptom:** A green PR is mistaken for desktop or packaged-app evidence.
- **Right fix:** Every PR, docs-only included, runs the Linux and macOS
  test legs; a docs-only one (`scripts/ci-docs-only.sh`) skips clippy, the
  sidecar, bubblewrap and MCP lifecycle jobs. Windows is
  unsupported (#1222) and the crate refuses to compile
  there. `desktop/` compiles only on macOS, and only when `desktop-check.yml`'s classify regex
  matches: a new `include_bytes!` or `#[path]` input must join it.
- **Evidence:** PR #985 (`tests/real_repo_loop.rs`); PR #968 (`prepare-cargo.py`).

## 13. A fixture that is kinder than the real peer

- **Symptom:** MCP SSE tests pass; a real Python-SDK server times out.
- **Right fix:** The fixture answered JSON-RPC in the POST body; the SDK answers
  `202 Accepted` and replies on the open GET stream. Run a protocol client once
  against the reference server, then teach the fixture that shape
  (`PostReply::OverStream`, `tests/mcp_client.rs`).
- **Evidence:** PR #976.

## 14. A fixture home's short `config.yaml` turns shipped features off

- **Symptom:** a smoke home with only `auth`/`tls` keys refuses `/browse`.
- **Right fix:** a missing key is not the shipped value. `serve` WARNs with
  every omitted ship-true key; set those, or start from the shipped default.
- **Second trap:** a hand-written `config.yaml` must be mode 0600, or `serve`
  exits with `CONFIG_ERROR: config file must be a bounded private regular file`.
- **Evidence:** 2026-12-25 smoke: 34 named, `browser.enabled` among them.

## 15. One `CARGO_TARGET_DIR` shared by worktrees links a stale binary

- **Symptom:** a fix "does nothing"; `cargo build` takes a second.
- **Right fix:** worktrees write the same artifact names and freshness is by
  mtime, so another worktree's newer build reads as yours. Use one target
  directory per worktree, or `touch` sources first; `grep -c <new string>
  <binary>` before trusting a run. A stale `invariant_guard` reads the other
  tree's files (`CARGO_MANIFEST_DIR`).
- **Evidence:** 2026-11-27, PR #1205.

## 16. The backend suite reads the public web

- **Symptom:** `scripts/test-desktop-backend.py` fails only
  `test_goal_loop_and_web_allowlist_on_a_local_model`, `502 != 200`,
  `WEB_FETCH_FAILED`.
- **Right fix:** that test fetches `https://example.com/` and web fetch never
  uses a proxy, so a cloud session behind one cannot pass it. Report it as not
  run here; never stub the fetch. CI has direct egress.
- **Evidence:** 2026-12-25 cloud run: 16 passed, 1 skipped, this one failed.

## 17. Re-running an old CI run cancels the current one

- **Symptom:** the head commit's `ci.yml` run turns `cancelled` after someone
  re-runs an older run.
- **Right fix:** both share the concurrency group (workflow + ref) with
  `cancel-in-progress` on pull requests. Re-run only the newest run; a
  `cancelled` required check is not a failure to debug.

## 18. A red Mac E2E `gate` job is not a product failure

- **Symptom:** `macbook-e2e.yml` fails before any test runs.
- **Right fix:** `gate` refuses an offline `Mac` runner or a rejected
  `MAC_RUNNER_STATUS_TOKEN` by design. Read its `::error` title; only
  `verify`/`live` are app evidence.

Skill routing: `cgagentharness-project-guidance`.
