# Troubleshooting

| Symptom | Likely cause | Fix |
|---|---|---|
| `agentic` or `netconnect` exit code | Child result | `0` ok, `2` failed, `3` env/config, `4` refused; through the shim a non-zero child is HTTP 200 `ok=false`. |
| Shim HTTP 400, 502, 504 or 409 | Shim failure or a disabled layer | 400/502/504 are shim failures; 409 is the disabled-layer banner. |
| CLI or hidden child exit code | Per command | `serve`, `account`, `web`, `tls`, `mcp-key`: `1`. `desktop`, `mcp-stdio-worker`: `3`. `pdf-text-worker`: `0` text, `2` refused, `3` environment. |
| `browser` or `browser-verify` exit code | Fixture or task verdict | `0` passed, `2` failed, `3` bad args or config. |
| `tag_missing`, unexpected fallback | Inventory lacks the exact tag | Compare `/model` with [Models](MODELS.md); restart re-evaluates fallback. |
| `CHAT_OTHER_ACCOUNT` | Another account holds the model | Wait. |
| `HARNESS_LLM_ERROR` | Local endpoint error, truncation or repetition | `/model profile`; `chat_model_call` audit (`finish_reason`, `tools_offered`). |
| `/loop` seems stuck | Model busy/down, cooldown, retried failure | `/api/loop/status`, then `/loop stop` ([limits](CONSOLE.md#71-sessions-and-bounded-chat-continuation)). |
| `/browse` cannot find Playwright | Sidecar not prepared | [Prepare it](Browser-Use.md): `npm ci` in a clone, `cgagentharness browser prepare` for the app. |
| `BROWSER_AUTH_REQUIRED` | Accounts disabled | Enable accounts, restart and sign in as administrator. |
| `BROWSER_PRIVATE_ADDRESS` | Private or loopback IP literal | Grant only public origins. |
| `BROWSER_ORIGIN_BLOCKED` | Origin blocked | Check the block list with `/web status`. |
| `WEB_POLICY_UNAVAILABLE` | Browser task cannot read URL policy at launch | Check that the policy file exists and is readable. |
| `WEB_POLICY_CHANGED` | Current policy blocks a grant or cannot be read | The report is withheld. Check policy before retrying. |
| YouTube order unverified | Missing or mismatched observations | Compare the [saved pages](Browser-Use.md#what-works-today) and answer from the same run. A fresh search may reorder results. |
| `AUTH_REQUIRED`, login refused | Session expired, revoked or evicted | Sign in ([account caps](SECURE_RESEARCH.md#account-storage-and-recovery)). |
| `AUTH_LIMIT` | Account or session cap | Check both inventories. |
| `WEB_SEARCH_COOLDOWN` | Paused after challenge, block or quota failure | Provider code and cooldown ([providers](WEB_DECISION_ROUTER.md#provider-selection)). |
| `WEB_UNITS_UNAVAILABLE`, `WEB_SEARCH_DAILY_CAP` | Paid ledger unavailable or UTC-day allocation spent | Restore `tools/web_units.sqlite` or delete it and `tools/web_units.established`; caps reset at 00:00 UTC. |
| Home lock or port taken | Another server owns it | Quit it, or use another home and port. |
| App waits at startup | OS file access or incomplete bundle | Answer macOS prompts; run the whole bundle from Applications. |
| Config change ignored | Wrong home or restart-only key | Check Setup and [reloadable limits](INSTALL.md#reload-limits-without-a-restart); a closed window leaves the backend up. |
| No memory suggestions | Gate, model or queue failure | **Suggestion activity**, `/api/structured-memory` ([memory](MEMORY_GUIDE.md)). |
| Persona or skill missing from chat | Wrong home, invalid file, toggle off, stale edit | `/soul status`, `/skill status`, `/prompt`. |
| Coding check refuses before inference | Unprepared, unsandboxed or no working compiler | [Cargo verification](CODING_PIPELINE.md#offline-cargo-verification), [execution boundary](CODING_PIPELINE.md#execution-boundary). |
| Coding write refuses | Gate, revoked authority, missing confirm, reason or reviewed PR body | [Policy](CODING_PIPELINE.md#git-approval-and-publication), [kill switch](CODING_PIPELINE.md#95-the-kill-switch). |
| `push failed`, `publish failed` | Git or GitHub refused | Read its own lines under the message; they name a rule, a login problem or a pull request that already exists. |
| Spend is partial | Retained ledger unreadable or invalid | Keep it; read [coverage](SPEND_AND_NOTIFICATIONS.md#read-spend-without-mistaking-missing-data-for-zero). |
| Webhook missing or doubled | Grant, outbox failure or retry | Check **Job webhooks** and delivery audit; deduplicate by `delivery_id`. |
| `stdio MCP child closed` | Child stdout closed | Reproduce it ([stdio diagnostics](PROCESS_LIFECYCLE.md#mcp-stdio-diagnostics)). |
| Cloud TLS fails behind inspection | Untrusted interception CA | Check OS roots ([TLS trust](../INVARIANTS.md#outbound-tls-trust-boundaries)). |

## Read-only host inspection

Use a [read-only MCP server](MCP.md#read-only-host-files-on-macos); home-overlapping
grants refuse; keep secrets out. Chat and `/loop` cannot call
MCP.

## Diagnostics

`/diag` reads bounded, allowlisted `<home>/logs/` files for
administrators and auditors, given literal `diagnostics.logs_enabled`;
redaction precedes scanning. `/diag inject` stages one untrusted excerpt for
a local turn, kept if that turn fails; `diagnostics.model_tool: true` gives eligible local chat log tools.

| Symptom | Likely cause | Fix |
|---|---|---|
| `DIAG_DISABLED` | Gate off or missing | Set literal true; restart. |
| `DIAG_SCANNER_REFUSED` | Redacted text matched the scanner | Narrow `--event`, `--since`, `--last`. |
| `DIAG_REFUSED` | Role lacks log permission | Use administrator or auditor. |
| `DIAG_SURFACE_FORBIDDEN` | Staged logs on a cloud or coding turn | Use local chat, or `/diag forget`. |
| `DIAG_TOOL_LIMIT` | The model asked for more log reads than `web.chat_tool_calls` | Reads that fit still ran; ask for less. |
