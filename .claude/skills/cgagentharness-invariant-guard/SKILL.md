---
name: cgagentharness-invariant-guard
description: Assert CG-agent-harness security invariants still hold against the current tree or a diff. Use before merging changes to src/shim, guards/headers, routes/mod.rs, authz.rs, writer, sandbox, workspace, or assets/config.default.yaml; when asked to check invariants; or as the first gate of a harness security review.
disable-model-invocation: true
---

# CG-agent-harness Invariant Guard

One question: do the invariants still hold? Not style, performance or roadmap.
The checker is the Rust tests; any core-path diff (`AGENTS.md` intro) triggers it.

## Workflow

1. **Read the contracts.** Open `INVARIANTS.md` end-to-end and the core-path
   list in `AGENTS.md`. Code wins over prose: fix the doc, never delete the test.

2. **Run the locking tests that apply.** Prefer the narrowest set that covers
   the diff; expand when the change is shared routing/config/security:

   ```text
   export GROK_API_KEY="" ANTHROPIC_API_KEY="" DEEPAGENT_API_KEY=""
   cargo test --locked --test invariant_guard
   cargo test --locked --test shim_and_agent_routes --test contract_locks
   cargo test --locked --test real_repo_loop --test agentic_foundations --test write_kill_switch
   cargo test --locked --test auth_guards --test security_headers --test secure_portal --test owner_isolation
   ```

   Areas to evidence (non-exhaustive):

   | Concern | Primary evidence |
   |---|---|
   | I6 import / spawn boundary | `invariant_guard::server_side_never_references_agentic`, `only_registered_process_owners_construct_commands`, `agentic_side_never_references_server_or_shim`, ACTIONS whitelist assertions |
   | Shipped gates closed | `invariant_guard::shipped_config_enforces_accounts_tls_and_keeps_execution_gates_closed` |
   | Write-policy / kill switch | `real_repo_loop::writer_gates_in_order_and_plan_integrity`, `invariant_guard::writer_kill_switch_is_and_not_or`, `write_kill_switch` |
   | Exit codes, `confirm` flag, blank `reason` | `contract_locks` |
   | `/browse` takeover binding | `secure_portal::approving_a_held_request_rechecks_policy_and_expiry_after_the_wait`, `auth_guards::approving_a_held_browser_request_is_refused_while_takeover_is_off`, `src/server/browser_jobs.rs` unit tests; the `browser takeover` fixture and `scripts/browse-console-acceptance.mjs` run in CI (non-root Chrome); the console keeps only the `{session_id, job_id}` pair in `sessionStorage` (`console_asset_is_verbatim_with_both_placeholders`) |
   | Owner-bound sessions, jobs, schedules; job file | `owner_isolation`, `agent_jobs::tests::job_file_refuses_symlink_and_fifo` |
   | Sidecar build match; credential read-back; cloud consent first | `browser_host`, `credential_store` unit tests; `cloud_model_selection` |
   | Git / approval binding | `real_repo_loop::loop_iterates_on_feedback_then_accepts_and_finalizes`, `agentic_foundations::manifest_digest_binds_files_and_head` |
   | Clone / read jail | `agentic_foundations::apply_proposal_refuses_jail_escapes_and_oversize_content`, `read_jail_refuses_symlink_escapes_without_following_the_leaf` |
   | Argv / confirm / run_id | `shim_and_agent_routes` hostile-argv matrix |
   | Detached jobs lockstep | `invariant_guard::agent_run_and_jobs_share_prepare_run`, job cancel/finish tests in `shim_and_agent_routes` |
   | CSRF placeholders | `invariant_guard::console_asset_is_verbatim_with_both_placeholders` |
   | Auth / headers | `auth_guards`, `security_headers` |
   | Config reload; private MCP server | `secure_portal` reload tests; `mcp_server` |
   | netconnect scope, dialer | `netconnect_flags`, `netconnect_scope`; `invariant_guard::netconnect_dials_only_through_the_budgeted_dialer` |
   | Outbound TLS roots, telemetry bans, no blocking work in async fns | `invariant_guard::every_reqwest_builder_names_its_tls_verifier`, `deny_lists_ban_the_same_telemetry_crates`, `async_fns_leave_blocking_file_and_database_work_to_the_blocking_pool` |
   | Roles / capability table | `cargo test --lib -- authz::tests routes::tests guards::tests`; `invariant_guard::account_role_comparisons_stay_pinned_to_authz` |

3. **Diff-read the boundary.** Inspect imports across `src/server` ↔
   `src/agentic` (only `src/shim` may spawn). Check that new routes landed in
   `REGISTERED_PATHS` and `ROUTE_CAPS`, new actions updated `shim::ACTIONS` + CLI + whitelist
   together, and that gate defaults in `assets/config.default.yaml` remain
   fail-closed (`flag_is_true` — quoted `"true"` is OFF). Confirm
   `/api/agent/run` and `/api/agent/jobs` still share `prepare_run`.

4. **Report PASS/FAIL per invariant section** with evidence: test name + result,
   or file:line for structural scans. Separate FACT (observed) from INFERENCE.
   State residual risk and skipped coverage.

5. **Never weaken tests to green.** A failing assertion is a blocking finding.
   Never delete, skip or loosen coverage to pass; quarantine needs an explicit
   human decision and a tracked follow-up.

## Boundary

- Changes no gate, default or checker rule, and authorizes no push, merge or
  release. CyClaw I1–I5, RAG and triple-gate do not apply here.
- A green `invariant_guard` alone is not a security review: pair it with the
  changed path's behavioral tests.
