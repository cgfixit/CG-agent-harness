---
name: cgagentharness-project-guidance
description: Read current CG-agent-harness architecture, operating rules, configuration, and verification sources before substantive repository work.
---

# CG-agent-harness Project Guidance

Read the smallest current source set below before substantive work. `AGENTS.md`
(always loaded) holds the truth order, traps and quality bar; this file maps
tasks to sources and skills and grants no push, merge or release authority.

## 1. Architecture map

| Entry | Implementation |
|---|---|
| `cgagentharness serve` | `src/server` (axum, bind `127.0.0.1` only) |
| `cgagentharness agentic <action>` | `src/agentic`, spawned only via `src/shim` |
| Hidden children | `pdf-text-worker`, `browser`/`browser-verify`, `mcp-stdio-worker`, `desktop`: spawned by the server or shell, never typed |
| Allowed writes | Home directory, or pipeline clones under `data/agentic/workspaces` |
| Console asset | `assets/static/harness.html` (CSRF placeholders contractual) |

This is **not** CyClaw: never grade it against CyClaw RAG, LangGraph I1–I5 or
triple-gate topology.

## 2. Task → sources

| Task | Read first |
|---|---|
| Shim / I6 / ACTIONS whitelist | `src/shim`, `INVARIANTS.md` I6, `tests/invariant_guard.rs` |
| HTTP guards / headers / CSRF / ownership | `src/server/guards.rs`, `headers.rs`, `tests/auth_guards.rs`, `tests/security_headers.rs`, `tests/owner_isolation.rs` |
| Write / publish path | `src/agentic/writer.rs`, write-gate sections of `INVARIANTS.md`, `tests/real_repo_loop.rs` |
| Clone jail / sandbox | `src/agentic/workspace.rs`, `src/agentic/executor/sandbox.rs`, `tests/agentic_foundations.rs` |
| Config defaults / gates | `assets/config.default.yaml`, `shipped_config_enforces_accounts_tls_and_keeps_execution_gates_closed` |
| Routes / console listing / roles | `src/server/routes/mod.rs` (`REGISTERED_PATHS`, `ROUTE_CAPS`), `src/common/authz.rs`, `views.rs` |
| Install / local verify | `scripts/verify-local.sh`, `scripts/smoke-ollama.sh`, `docs/INSTALL.md`, `docs/MODELS.md` |
| Provider keys, spend, cloud consent | `src/common/credential_store.rs` (`update_verified`), `src/server/env_keys.rs`, `src/llm/spend.rs`, `src/common/bounded_log.rs`, `src/server/routes/core.rs` |
| Packaging / release, live Mac run | `scripts/package-desktop.sh`, `scripts/package-release.sh`, `scripts/e2e-live-mac.py`, `docs/RELEASING.md`, `docs/DESKTOP.md` |
| Web search, fetch, research, capture | `src/server/web_*.rs` (`web_observe.rs`, `web_capture.rs`), `chat_web.rs`, `docs/SECURE_RESEARCH.md`, `docs/WEB_DECISION_ROUTER.md` |
| PDF text, `/browse` (read-only jobs, takeover, sidecar build check) | `src/common/pdf_text.rs`, `src/common/browser_host.rs`, `src/server/browser_jobs.rs`, `browser/sidecar.mjs`, `docs/Browser-Use.md` |
| MCP (outbound client, inbound memory gateway) | `src/server/mcp*.rs`, `src/common/mcp*.rs`, `docs/MCP.md` |
| Memory, notes, facts | `src/server/structured_memory*.rs`, `docs/STRUCTURED_MEMORY.md` |
| Dependencies, telemetry | `docs/DEPENDENCIES.md`, both `deny.toml`, `browser/package-lock.json`, `scripts/playwright-pin-bump.py` |
| Tests | `tests/README.md` (what each file proves), `tests/common/mod.rs` |

Any other feature: the "Changing / Read first" table in `AGENTS.md`.

## 3. Which skill to load

| Skill | Load when |
|---|---|
| `cgagentharness-project-guidance` | Start of substantive repository work (this file) |
| `fable-protocol` | Evidence-first discipline before costly code/security/CI/GitHub claims |
| `cgagentharness-invariant-guard` | Before merging core-path security diffs. Operator-only: ask the operator to run it |
| `cgagentharness-gotchas` | Install/verify, desktop packaging, Chrome acceptance CI, clippy fights, write-gate debugging, "hangs" / false greens |
| `cgagentharness-write-policy-redteam` | Hardening or changing writer, write gates, git approval, shim argv encoding, or clone jail |
| `cgagentharness-config-guard` | Before merging `assets/config.default.yaml` changes; when asked to check config |
| `verification-specialist` | Try to break a *supplied* change; no project mutation |
| `cgagentharness-runtime-invariant-check` | Report-only walkthrough of the runtime invariants before pushing a core-path PR |
| `verify-cg-agent-harness` | Linux/macOS proof of account sign-in, the loopback console, a web URL check and netconnect status from an empty home |
| `dep-sync` | Fix (or, report-only, list) Cargo, toolchain, deny and CI drift against `origin/main` |
| `run-cg-agent-harness`, `doc-sync`, `cgagentharness-otel-hardening` | Operator-only: ask the operator to run them |
| `cgagentharness-optimize` | Improvement scans; may open a draft PR |

`cgagentharness-verify` and `cgagentharness-release` exist only under
`.codex/skills/`.
