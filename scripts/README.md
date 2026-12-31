# scripts

Operator and CI helpers. Claude command permissions live in
[settings.json](../.claude/settings.json). All `test-*.mjs` scripts run in
`ci.yml`'s chat-browser job and `verify-local.sh`; they cover extracted console,
desktop Setup and review-workflow JavaScript with fixtures. `workflow-lint.yml`
also runs `test-review-gate.mjs`. [AGENTS.md](../AGENTS.md#quality-bar) owns the verification policy.

## Operator

New Mac: run `init.sh` ([one command](../docs/INSTALL.md#one-command-initsh)) or follow the
[Terminal walkthrough](../docs/INSTALL.md#step-by-step-in-terminal); once signed in,
[CONSOLE.md](../docs/CONSOLE.md) is the user guide.

- [`init.sh`](init.sh): Apple Silicon first-time setup (Finder: [`init.command`](../init.command)): installer, shell PATH, admin password into Keychain, allowlist, `/browse` helper, then opens app, browser or both; log in `logs/install.log`.
- [`install-macos.sh`](install-macos.sh): idempotent macOS installer: missing tools, backend build, checksummed release app; `--check`, `--dry-run`, `--replace-app`.
- [`start-macos.sh`](start-macos.sh): starts Ollama (app or `ollama serve`) and the app, then the app's own origin through `start-web.sh --desktop-url`; `--standalone`, `--trust-cert`, `--no-ollama`, `--no-browser`.
- [`start-web.sh`](start-web.sh): starts the console on loopback (default 8790) and opens a browser; bundled into the `.app`, so byte changes need a rebuild.
- [`web-allowlist-bootstrap.sh`](web-allowlist-bootstrap.sh): grants a technical-docs web allowlist through `cgagentharness web allow` (admin login needed); extra lines from `CGAH_GRANTS_FILE`.
- [`reset-macos.sh`](reset-macos.sh): dry-runs, or with `--yes` deletes, the harness home and Keychain entries.
- [`uninstall-macos.sh`](uninstall-macos.sh) ([`uninstall.command`](../uninstall.command)): undoes `init.sh` after a preview: home, Keychain, app, clone; shared tools opt-in.
- [`smoke-ollama.sh`](smoke-ollama.sh): live smoke of the release binary against local Ollama; optional `FINGERPRINT_OUT`.
- [`qwen3.8-27b-mlx-cg.Modelfile`](qwen3.8-27b-mlx-cg.Modelfile): `ollama create` recipe pinning `num_ctx` 32768 ([MODELS.md](../docs/MODELS.md)).
- [`live-ollama/`](live-ollama/): pinned Ollama, two checksummed models, baseline and fingerprint for `live-ollama.yml`.
- [`bakeoff/`](bakeoff/): operator bench; `bakeoff_harness.py --self-test` is the `ci.yml` product gate against its fake Ollama.

## Verification and CI

- [`verify-local.sh`](verify-local.sh): broad opt-in lint/test/build/live-smoke runner; skips cargo-deny or Node checks when missing; `SKIP_LIVE=1` skips smoke.
- [`lint-diff.py`](lint-diff.py): fast lint of a branch (`--staged`: the index): unannotated `http://` Rust or Python literals, stale self-manual, docs caps, dead heading links fail; short time bounds, freed ports warn. Runs in `diff-lint.yml` (with [`test-lint-diff.py`](test-lint-diff.py)) and at commit.
- [`lint-workflows.sh`](lint-workflows.sh): CI's actionlint and zizmor pins plus [`lint-actions.py`](lint-actions.py) (apt, filters; [tests](test-lint-actions.py)); zizmor's online audits stay CI-only.
- [`ci-apt-install.sh`](ci-apt-install.sh): retried package install for workflows.
- [`playwright-pin-bump.py`](playwright-pin-bump.py): flags network code a Playwright bump adds; `--apply` moves `check_otel`'s pin.
- [`check-pr-template.sh`](check-pr-template.sh): local PR-body gate mirroring `pr-template-check.yml`, footer strips included, Dependabot exemption excluded.
- [`ci-docs-only.sh`](ci-docs-only.sh): classifies changed paths so qualifying PRs skip selected compile/test jobs; other events run everything.
- [`docs-impact.py`](docs-impact.py): `docs-impact.yml`'s check that a PR updates or reviews its owning guides; [`repair-docs-impact.py`](repair-docs-impact.py) drafts missing updates in `docs-impact-repair.yml` ([tests](test-docs-impact.py)).
- [`verify-dependabot.py`](verify-dependabot.py): proves one PR range's Dependabot exception, or leaves the usual checks in force.
- [`browser-acceptance.mjs`](browser-acceptance.mjs): native Chrome acceptance against a disposable fixture (manual, after `browser-fixture.py --http`).
- [`browse-console-acceptance.mjs`](browse-console-acceptance.mjs): `/browse` takeover through the real console, server and Chrome with a scripted model (`ci.yml`, `macbook-e2e.yml`); refuses root.
- [`test-browser-route.py`](test-browser-route.py): `POST /api/browser/run` with accounts, Chrome and a stub Ollama that wants a key; `ci.yml`.
- [`browser-use-eval.sh`](browser-use-eval.sh): manual rerun of the browser checks through a `test-support` binary.
- [`chat-browser-acceptance.mjs`](chat-browser-acceptance.mjs): real-browser slash-command tests against a mock API.
- [`test-agent-job-watch.mjs`](test-agent-job-watch.mjs): the agent job watcher across the finish-then-annotate window.
- [`test-analytics.mjs`](test-analytics.mjs): analytics and spend helpers, logout clearing.
- [`test-attachment-preview.mjs`](test-attachment-preview.mjs): preview reuses uploads and never leaks across sessions.
- [`test-auth-deadlines.mjs`](test-auth-deadlines.mjs): console fetch helpers against headers-first replies.
- [`test-browse-rediscovery.mjs`](test-browse-rediscovery.mjs), [`test-browse-watch.mjs`](test-browse-watch.mjs): a tab finds its `/browse` task again and follows it through unanswered reads.
- [`test-browser-proxy.mjs`](test-browser-proxy.mjs): the sidecar's HTTP proxy with real streams, without Chrome.
- [`test-delivery-review.mjs`](test-delivery-review.mjs): delivery UI handlers across logout and late replay.
- [`test-desktop-setup.mjs`](test-desktop-setup.mjs): Setup status, action errors, stale replies and setup-code guidance.
- [`test-first-run-password.mjs`](test-first-run-password.mjs): first-run setup code and CSRF-protected password replacement across tabs, expiry, wrong codes and other accounts.
- [`test-header-buttons.mjs`](test-header-buttons.mjs): automation buttons hide until account state loads.
- [`test-loop-continuation.mjs`](test-loop-continuation.mjs): `/loop` turn prompt, `GOAL_DONE` marker, stall checks.
- [`test-nl-search-routing.mjs`](test-nl-search-routing.mjs): natural-language search predicate against server phrasings.
- [`test-review-gate.mjs`](test-review-gate.mjs): the review-gate workflows' inline scripts against GitHub API fixtures.
- [`test-review-reset.mjs`](test-review-reset.mjs): console review handlers without jobs or publishing.
- [`test-schedule-review.mjs`](test-schedule-review.mjs): stale schedule responses cannot activate.
- [`test-session-tokens.mjs`](test-session-tokens.mjs): header token refresh with out-of-order replies.
- [`test-spend-dashboard.mjs`](test-spend-dashboard.mjs): spend summary rows, escaping, unknown days.
- [`test-web-search-advice.mjs`](test-web-search-advice.mjs): search setup advice never offers a key public Google does not read, or an allow rule a block overrides.
- [`test-desktop-backend.py`](test-desktop-backend.py): disposable-home sidecar contract tests; [`e2e-live-mac.py`](e2e-live-mac.py) runs live ([offline fixtures](test-e2e-live-mac.py), `script-lint.yml`).
- [`test-githooks.py`](test-githooks.py): real commit/push hook checks in disposable Git repositories; runs in `script-lint.yml`.
- [`test-grok-acp-probe.py`](test-grok-acp-probe.py), [`test-prepare-cargo.py`](test-prepare-cargo.py), [`test-release-plan.py`](test-release-plan.py): unittest coverage of the matching scripts; the last also gates `release.yml` and `workflow-lint.yml`.
- [`test-reset-macos.py`](test-reset-macos.py), [`test-uninstall-macos.py`](test-uninstall-macos.py): refusal and recovery with command doubles; reset's `--native-home` adds real Keychain checks.

## Packaging and release

- [`package-desktop.sh`](package-desktop.sh): builds, signs, verifies and archives the `.app` on Apple Silicon; `--universal` includes Intel, `--dmg` adds an image.
- [`package-release.sh`](package-release.sh): stages, optionally codesigns, archives and checksums the CLI binary.
- [`smoke-packaged-cli.py`](smoke-packaged-cli.py): `package-release.sh`'s check of the extracted CLI; refuses a `test-support` build.
- [`verify-desktop-bundle.sh`](verify-desktop-bundle.sh): checks signatures, versions, architectures, system linkage, resources, embedded sidecar digest and worker dispatch.
- [`release-plan.py`](release-plan.py): read-only release planner via `gh api`; fails closed; run by hand, previews `main` ([RELEASING.md](../docs/RELEASING.md)).
- [`prepare-cargo.py`](prepare-cargo.py): offline-by-default Cargo source and toolchain preparation; bundled into the `.app`.
- [`build-self-manual.py`](build-self-manual.py): regenerates `assets/self/MANUAL.md` from declared source inputs; `tests/self_manual.rs` checks freshness.
- [`desktop-icon.swift`](desktop-icon.swift): regenerates the app icon set; manual only.

## Hooks, fixtures and probes

- [`ensure-githooks.sh`](ensure-githooks.sh): idempotent setup preserving existing hook managers; called by SessionStart, Copilot and `init.sh` ([GITHOOKS.md](../docs/GITHOOKS.md)).
- [`install-githooks.sh`](install-githooks.sh): older once-per-clone installer; nothing automated runs it.
- [`browser-fixture.py`](browser-fixture.py): serves a disposable arithmetic repo fixture; no real GitHub writes.
- [`mcp-fixture.py`](mcp-fixture.py): disposable stdio and SSE MCP server for the MCP and process-lifecycle tests.
- [`observe-web.py`](observe-web.py): local observe-only Yara Gate peer for `web.observe` ([limits](../docs/SECURE_RESEARCH.md#search-fetch-and-research)).
- [`grok-acp-probe.py`](grok-acp-probe.py): credential-free probe of a fake Grok ACP launch contract; Grok ACP is not shipped.
- [`probe-tool-repeat.py`](probe-tool-repeat.py): loopback relay replaying a tool-offering chat turn with and without tools; prints finish reasons and counts, never text.
- [`netconnect-syscall-proof.sh`](netconnect-syscall-proof.sh): strace under `unshare -rn` proving `status` and `devices` send no packets.
