# .github/workflows

Lint workflow edits with actionlint and zizmor. See [CI expectations](../../docs/INSTALL.md#tests-and-cicd).

## Checks and reviews

| File | Purpose and trigger |
|---|---|
| [`ci.yml`](ci.yml) | Every PR and release tests Linux and macOS through `required gate`; docs-only PRs skip narrower code jobs. Windows is unsupported ([#1222](https://github.com/cgfixit/CG-agent-harness/issues/1222)). |
| [`pr-template-check.yml`](pr-template-check.yml) | Checks body and base on open/edit/sync/reopen/ready. |
| [`docs-impact.yml`](docs-impact.yml) | Checks guides per PR and queued commit. |
| [`docs-impact-repair.yml`](docs-impact-repair.yml) | Repair missing guide updates on same-repository maintainer PRs (`pull_request`, base-commit scripts). |
| [`review-gate-request.yml`](review-gate-request.yml) | Unprivileged trigger for PRs (including forks and body edits), reviews and review comments. |
| [`review-gate.yml`](review-gate.yml) | Trusted dispatcher; validates request-run identity or handles Codex summary comments, then calls the evaluator. |
| [`review-gate-evaluate.yml`](review-gate-evaluate.yml) | Advisory check: unresolved threads, running or failed reviews on this head, and a PR body not edited since an operator's `@codex review` comment are neutral; evaluation errors fail. A PR closed or pushed to meanwhile leaves no red run. Re-run the dispatcher after resolving threads. |

Signed, reproducible main merges preserve [Dependabot’s template exemption](../../scripts/verify-dependabot.py).
Missing guide review warns only for bot-only Cargo lockfile updates preserving
constraints and reviewed pins. Queues stay strict.

The [importable ruleset](../rulesets/main-protection.json) requires current squash PRs,
`docs impact`, `required gate` and `check_otel`. Admin bypass requires a PR.
After merge, update `protect-main`, compare `gh api repos/{owner}/{repo}/rules/branches/main`
and verify only green, current PRs merge without bypass.

[Docs repair](docs-impact-repair.yml) uses `DOCS_SYNC_OPENAI_API_KEY`, `DOCS_SYNC_MODEL`
and `DOCS_SYNC_GITHUB_TOKEN` (Contents write). It reviews bounded diffs and guides
and can commit to that head. Forks use [author checks](../../scripts/docs-impact.py). Trailers bind to diffs.

## Packages and releases

| File | Purpose and trigger |
|---|---|
| [`bundle.yml`](bundle.yml) | CLI archives and universal macOS app artifacts on main pushes; does not publish releases. |
| [`macbook-e2e.yml`](macbook-e2e.yml) | Manual: main/open PRs, `Mac` online; `mac_only` skips hosted machines. Live, fixtures (frame re-navigation, late-write results, #1247) optional. |
| [`desktop.yml`](desktop.yml) | Universal macOS build, policy and bundle verification; Bundle, release or manual. |
| [`desktop-check.yml`](desktop-check.yml) | Advisory desktop fmt, Clippy, tests and policy; desktop, TLS, handshake, launcher, packaging or workflow changes; manual. |
| [`release.yml`](release.yml) | Plan, probe release permission, verify, package and publish; stable tags, each green Bundle on main, or manual preview/publish. Only `publish` uses the `release` environment (wait timer). |

## Lint, security and targeted checks

| File | Purpose and trigger |
|---|---|
| [`workflow-lint.yml`](workflow-lint.yml) | actionlint, zizmor and release/review fixtures; pushes/PRs touching workflow or lint config, or manual. |
| [`diff-lint.yml`](diff-lint.yml) | [`lint-diff.py`](../../scripts/lint-diff.py) is advisory. Checks DevSkim annotations, self-manual drift, docs caps, config prose, headings, ports and assertions; [`lint-actions.py`](../../scripts/lint-actions.py) checks apt use and path filters; PR or manual. |
| [`telemetry-contract.yml`](telemetry-contract.yml) | [`check_otel.py`](../../.claude/skills/cgagentharness-otel-hardening/check_otel.py) and its mutation self-test: child-environment opt-outs, telemetry-free lock graphs, classified dependencies and spawn files; every PR, merge queue, main push, weekly (dated inventory review) or manual; a required check in the importable ruleset. |
| [`script-lint.yml`](script-lint.yml) | ShellCheck, Python compilation, Node syntax, and disposable-repository Git-hook and `doc-sync` trim-report checks; filtered pushes/PRs or manual. |
| [`clippy-sarif.yml`](clippy-sarif.yml) | Clippy findings in Security; separate from CI's Clippy gate; main push, PR, weekly or manual. |
| [`codeql.yml`](codeql.yml) | Rust and Actions code scanning; main push, PR, weekly or manual. |
| [`devskim.yml`](devskim.yml) | Source security patterns; main push, PR targeting main, weekly or manual. |
| [`gitleaks.yml`](gitleaks.yml) | Full-history secret scan; main push, PR, weekly or manual. |
| [`dependency-advisories.yml`](dependency-advisories.yml) | RustSec (three Cargo lockfiles) and npm (browser sidecar) advisories; daily or manual. |
| [`netconnect.yml`](netconnect.yml) | Scope/flag tests and Linux no-packet proof; filtered pushes/PRs or manual. |
| [`live-ollama.yml`](live-ollama.yml) | Real-model fingerprints on Linux/macOS; filtered PRs, daily or manual; downloads models. |
| [`install-macos.yml`](install-macos.yml) | Installer and launcher acceptance; filtered PRs or manual. |
| [`verify-skill.yml`](verify-skill.yml) | Loopback console skill on Linux and macOS; skill, CLI and auth paths, weekly or manual. No model calls. |
| [`copilot-setup-steps.yml`](copilot-setup-steps.yml) | Copilot's reserved setup file/job installs tracked hooks; self-edits or manual. |
