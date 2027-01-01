# .github/workflows

Lint workflow edits with actionlint and zizmor. See [CI expectations](../../docs/INSTALL.md#tests-and-cicd).

## Checks and reviews

| File | Purpose and trigger |
|---|---|
| [`ci.yml`](ci.yml) | Tests Linux and macOS on PRs and releases. Only docs-only PRs may skip browser guards. [Windows unsupported](https://github.com/cgfixit/CG-agent-harness/issues/1222). |
| [`pr-template-check.yml`](pr-template-check.yml) | Checks body and base on open/edit/sync/reopen/ready. |
| [`docs-impact.yml`](docs-impact.yml) | Checks guides per PR and queued commit. |
| [`docs-impact-repair.yml`](docs-impact-repair.yml) | Optional same-repository maintainer repair. Recheck new heads. |
| [`review-gate-request.yml`](review-gate-request.yml) | Unprivileged PR, fork, edit, review and comment trigger. |
| [`review-gate.yml`](review-gate.yml) | Trusted dispatcher validates request identity or handles Codex summaries. |
| [`review-gate-evaluate.yml`](review-gate-evaluate.yml) | Advisory. Neutral for unresolved threads, running or failed reviews, stale bodies after `@codex review`, closed PRs or superseded heads. Evaluation errors fail. Rerun after resolving threads. |

Signed, reproducible merges preserve [Dependabot’s template exemption](../../scripts/verify-dependabot.py).
Only verified bot-only Cargo lockfile updates preserving constraints and reviewed
pins can downgrade missing guide review to a warning. Queues stay strict.

Repair uses `DOCS_SYNC_OPENAI_API_KEY`, `DOCS_SYNC_MODEL` and `DOCS_SYNC_GITHUB_TOKEN`
(Contents write) for bounded guide edits. Forks use [author checks](../../scripts/docs-impact.py).
Trailers bind to diffs.

## Main protection

[`protect-main`](../rulesets/main-protection.json) requires squash merges (up-to-date branches optional).
The base approval count is zero. Extra approval for unattributed Copilot changes is enabled.
Admin bypass requires a PR. Deletion and force pushes are blocked.
No signature or queue requirement.

Required Actions checks are `docs impact`, `required gate (ci.yml jobs per event)`
and `check_otel (oracle, mutation self-test)`. Other status checks are advisory.
CodeQL, Clippy and DevSkim must report results. Errors, warnings and medium
or higher security alerts block merges. Code quality blocks at warnings.

Compare the template with `gh api repos/{owner}/{repo}/rulesets/27505140`
and `gh api repos/{owner}/{repo}/rules/branches/main`. Verify merging without bypass.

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
| [`diff-lint.yml`](diff-lint.yml) | Advisory [diff lint](../../scripts/lint-diff.py) covers DevSkim annotations, manual drift, docs caps, config prose, headings, ports and assertions. [Actions lint](../../scripts/lint-actions.py) checks apt and path filters. PR or manual. |
| [`telemetry-contract.yml`](telemetry-contract.yml) | [`check_otel.py`](../../.claude/skills/cgagentharness-otel-hardening/check_otel.py) mutation tests cover child opt-outs, lock graphs, dependencies and spawn files. PR, queue, main push, weekly inventory review or manual. |
| [`script-lint.yml`](script-lint.yml) | ShellCheck, Python compilation, Node syntax, Git hooks and `doc-sync` trim reports. Filtered pushes/PRs or manual. |
| [`clippy-sarif.yml`](clippy-sarif.yml) | Clippy findings in Security. Main push, PR, weekly or manual. |
| [`codeql.yml`](codeql.yml) | Rust and Actions code scanning; main push, PR, weekly or manual. |
| [`devskim.yml`](devskim.yml) | Security patterns. Main push, PR targeting main, weekly or manual. |
| [`gitleaks.yml`](gitleaks.yml) | Full-history secret scan; main push, PR, weekly or manual. |
| [`dependency-advisories.yml`](dependency-advisories.yml) | RustSec (three Cargo lockfiles) and npm (browser sidecar) advisories; daily or manual. |
| [`netconnect.yml`](netconnect.yml) | Scope/flag tests and Linux no-packet proof; filtered pushes/PRs or manual. |
| [`live-ollama.yml`](live-ollama.yml) | Real-model fingerprints on Linux/macOS; filtered PRs, daily or manual; downloads models. |
| [`install-macos.yml`](install-macos.yml) | Installer and launcher acceptance; filtered PRs or manual. |
| [`verify-skill.yml`](verify-skill.yml) | Loopback console skill on Linux and macOS; skill, CLI and auth paths, weekly or manual. No model calls. |
| [`copilot-setup-steps.yml`](copilot-setup-steps.yml) | Copilot's reserved setup file/job installs tracked hooks; self-edits or manual. |
