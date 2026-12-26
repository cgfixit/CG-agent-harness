---
name: cgagentharness-config-guard
description: Statically assert assets/config.default.yaml still honors cg-agent-harness security contracts — flag_is_true semantics, confirm never defaulted, shipped execution gates closed, loopback posture. Use before merging config.default.yaml changes or when asked to check config.
---

# Config Guard (CG-agent-harness)

Does `assets/config.default.yaml` still honor the contracts the system assumes?
Code and topology belong to `cgagentharness-invariant-guard`.

The checker is the Rust tests named below. A filter matching zero
tests is not evidence; neither is a Python YAML check.

## Contract checks

| ID | Severity | Contract |
|---|---|---|
| H1 | FAIL | `flag_is_true`: unquoted YAML `true` only; quoted `"true"` / `"false"` / other strings are **OFF** |
| H2 | FAIL | Shipped as **literal `false`** (`bool_opt == Some(false)`, so a renamed or dropped key fails too): `agentic.enabled`, `agentic.deepagent_github.enabled`, `agentic.deepagent_github.allow_git_write_tools`, `agentic.sandbox.allow_linux_netns_fallback`, `unslop.enabled`, `mcp.enabled`, `mcp.sse_allow_loopback`, `mcp.server.enabled`, `notifications.enabled`, `diagnostics.model_tool`, `computer.enabled`, `web.firecrawl.enabled` (opt-in egress), `web.follow_permitted_redirects`, `web.observe.enabled`, `security.allow_plaintext_key_file`, `models.cloud_chat.budget_on_heuristic`, `models.local_llm.fallback.enabled`, every `netconnect.*` gate. Shipped empty: `mcp.server.tools`, `netconnect.allowed_cidrs`. Shipped true: `auth.enabled`, `tls.enabled`, `tls.auto_generate`, `agentic.deepagent_github.retrieval.enabled` (read-only, separate from writes), `web.search.fallback_to_public_google`, `web.search.fallback_to_serpapi`, `web.search.result_reads.enabled`, `diagnostics.{logs_enabled,self_knowledge,live_state}` (none opens `/diag` or grants a tool), `browser.enabled`, `browser.takeover.enabled`. `shipped_config_enforces_accounts_tls_and_keeps_execution_gates_closed` holds the list: when it and this row differ, the test is right |
| H3 | FAIL | Literal YAML needles: `allow_git_write_tools: false` and `allow_plaintext_key_file: false` present, their `: true` forms absent. `security.api_key_optional` is inert: no code reads it (`api_key_optional_stays_an_unread_compatibility_key`) and it bypasses no login |
| H4 | FAIL | Writes need a human `reason` and per-call `confirm`, never defaulted (`contract_locks`, `real_repo_loop`); config must not document or enable a bypass |
| H5 | FAIL | Kill switch remains disable-only env `CGAGENTHARNESS_AGENTIC_WRITE_DISABLE` (AND-ed); `EXECUTION_ENABLED` does not flip itself closed (`tests/write_kill_switch.rs`) |
| H6 | FAIL | Loopback posture: serve binds loopback only; model `base_url` examples stay `127.0.0.1`; non-loopback refused in code |
| H7 | WARN | `writes_enabled: true` in shipped agentic block is **armed-by-construction** and held closed by `agentic.enabled` + kill switch — changing either needs an invariant statement |
| H8 | WARN | `policy.prompt_filter.banned_patterns` length stays aligned with the documentary CyClaw-port count (asserted 40 in `shipped_config_enforces_accounts_tls_and_keeps_execution_gates_closed`) |
| H9 | WARN | Protected paths (e.g. `AGENTS.md` in `protected_write_paths`) still present (`shipped_defaults_protect_agent_instruction_files`) |
| H10 | FAIL | Invalid auth/TLS switch types refuse configuration; missing legacy fields remain off. Quoted-gate OFF behavior does not apply to them |
| H11 | FAIL | Fresh `memory.enabled` and all nine `structured_memory` feature gates are true; persisted explicit off choices still win. Proposals never auto-apply facts. Memory defaults do not arm repository execution/write gates |
| H12 | WARN | `browser.enabled` and `browser.takeover.enabled` ship true but stay administrator-only, need literal `auth.enabled`, and every takeover approval needs `confirm` + `reason` (`tests/auth_guards.rs`, `tests/secure_portal.rs`); a change to that access is a conscious re-tune. `config::MISSING_MEANS_ON` keys read a missing key as on; adding one is an operator decision |
| H13 | FAIL | `web.capture.enabled` (stores fetched page text) and `web.typed_selection` ship false; `invariant_guard` names neither, so run `tests/chat_web.rs`, which fails on a flip |
| H14 | FAIL | Fresh web settings start enabled with one seeded allow rule, `https://www.google.com/*`; existing choices and missing or invalid legacy web values stay unchanged/off (`tests/common_layer.rs`) |
| H15 | FAIL | Shipped numbers load as unquoted non-negative integers, or finite floats when in `config::FLOAT_KEYS` (`numeric_config_reads_are_type_checked_at_load`) |

## Run

```bash
export GROK_API_KEY="" ANTHROPIC_API_KEY="" DEEPAGENT_API_KEY=""
cargo test --locked --test invariant_guard -- shipped_ api_key_optional numeric_config \
  missing_means_on clamped_config_comments writer_kill_switch
cargo test --locked --test common_layer --test shipped_config \
  --test write_kill_switch --test chat_web
```

For a write or jail change also run `real_repo_loop`, `contract_locks` and
`agentic_foundations`. Diff-read the YAML for quoted booleans or opened gates.

### Interpret

1. **Broken contract** — fix the YAML (or the code if code is truth and YAML
   drifted); re-run until green. Do not delete the assert.
2. **Deliberate re-tune** — same change set must update comments +
   `INVARIANTS.md` / `AGENTS.md` as needed, with an explicit PR invariant
   statement.
3. **Env/test failure**: blank the planner keys.

### Report (pasteable)

```text
Config Guard: PASS|FAIL
Evidence: <test names + results>
Gates: <each H1–H15 one line>
Re-tune: <none | list>
Verdict: safe to merge / fix required: ...
```

## Guardrails

- Report; edit config only inside an authorized change set, never to silence
  a check or open a shipped gate.
- Never weaken `flag_is_true` or ship quoted `"true"` as ON.
- Core-path merges also need the operator's `/cgagentharness-invariant-guard`.
