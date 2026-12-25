---
name: cgagentharness-runtime-invariant-check
description: |
  Report-only walkthrough of the runtime invariants before pushing a core-path PR (src/shim, guards.rs, headers.rs, routes/mod.rs, authz.rs, writer.rs, sandbox.rs, workspace.rs, config.default.yaml): I6 isolation, request guards and roles, browser argv, shipped gates, write policy and kill switch, web evidence, /browse takeover binding. Maps each boundary to the tests that lock it.
compatibility: |
  Requires: ripgrep, cargo test infrastructure
  Context: Rust codebase with INVARIANTS.md, tests/invariant_guard.rs, and security-critical modules
---

# Runtime invariant verification

Read `INVARIANTS.md` and source first. This authorizes no policy change.

| Boundary | Current contract | Runnable evidence |
|---|---|---|
| I6 | Server, shim, LLM, common and netconnect never reference pipeline code (`SERVER_SIDE`); only shim spawns the whitelisted child | `cargo test --locked --test invariant_guard` |
| Requests | Exact origin, direct loopback/no proxy, rate, mutation CSRF; account roles resolve through `routes::ROUTE_CAPS` and `common::authz`, an unlisted route or method is denied, and a handler role check calls `authz` or is pinned | `cargo test --locked --test auth_guards --test secure_portal --test security_headers`; `cargo test --locked --lib -- route_cap authz`; `cargo test --locked --test invariant_guard account_role_comparisons_stay_pinned_to_authz` |
| Browser arguments | Fixed check-profile names, bounded arguments, no arbitrary command; reason/confirm explicit | `cargo test --locked --test shim_and_agent_routes` |
| Default configuration | Master/deepagent/clone-write gates false; fresh auth/TLS and web settings true, URL allowlist seeded with only `https://www.google.com/*`; existing choices retained; quoted security switches invalid | `cargo test --locked --test invariant_guard --test common_layer` |
| Mutation policy | Reloaded write gates, clone jail, exact edits and reviewed-tree approval before commit/push/publication; the env kill switch only disables | `cargo test --locked --test write_policy --test real_repo_loop --test write_kill_switch` |
| `/browse` takeover | Administrator's own job; one held request sent only with id, hash, `confirm` and `reason` after both gates and the block list are rechecked; `read_only` never asks; a sidecar or lockfile unlike the build is refused | `cargo test --locked --test secure_portal --test auth_guards approving_a_held`; `cargo test --locked --lib -- browser_jobs browser_host`; fixtures in CI (non-root) |
| Web evidence | Exact/wildcard permission, checked DNS pinning, bounded retrieval, current-policy revocation; redirects refused unless `web.follow_permitted_redirects` is on, then at most three permitted HTTPS hops | `cargo test --locked --test panels --test web_research --test chat_web` |
| netconnect | Off, empty scope; only `diag` dials, through the budgeted `Dialer` | `cargo test --locked --test netconnect_flags --test netconnect_scope --test netconnect_cli` |
| Native TLS | Owned handshake, exact certificate/origin and platform trust validation | Desktop tests plus native acceptance in the PR body |

The harness API key grants no authority.
`writes_enabled: true` and mode `write` do not arm the combined coding policy.
Web selection, chat sessions, detached jobs and schedules are private to the
account (unassigned legacy records stay quarantined until adopted); persona, pinned
notes, model selection, spend and agentic run records are shared.

Use isolated homes without provider credentials; check Cargo's exit status and
every failure or skip. Never weaken the sandbox profile. Fixture tests prove no
native GUI or live model. Record commands and limits.
