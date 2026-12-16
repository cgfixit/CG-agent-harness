# Troubleshooting

| Symptom | Likely cause | Fix |
|---|---|---|
| `tag_missing` or unexpected fallback | Inventory lacks the exact tag | Compare `/model` with [Models](MODELS.md); restart to reevaluate fallback. |
| `CHAT_OTHER_ACCOUNT` | Another account holds the shared model | Wait. |
| `HARNESS_LLM_ERROR` | Local endpoint error, truncation or repeated output | Check `/model profile` and `chat_model_call` audit (`finish_reason`, `tools_offered`). |
| `/loop` appears stuck | Model busy or down, cooldown or a retried failure | Check `/api/loop/status`; `/loop stop` if needed ([loop limits](CONSOLE.md#71-sessions-and-bounded-chat-continuation)). |
| `/browse` cannot find Playwright | Sidecar packages not prepared | Prepare [browser use](Browser-Use.md): `npm ci` in a clone, `cgagentharness browser prepare` in the app. |
| `BROWSER_AUTH_REQUIRED` or `BROWSER_ORIGIN_BLOCKED` | Accounts off, or origin blocked/unreadable | Sign in as an administrator with accounts on; check `/web status`. Private origins refuse. |
| `AUTH_REQUIRED` or login refused | Session expired, revoked or evicted | Sign in again ([account caps](SECURE_RESEARCH.md#account-storage-and-recovery)). |
| `AUTH_LIMIT` | Account or session cap | Check both inventories first. |
| `WEB_SEARCH_COOLDOWN` | Paused after a challenge, block or quota failure | Read the provider code and cooldown ([provider selection](WEB_DECISION_ROUTER.md#provider-selection)). |
| `WEB_UNITS_UNAVAILABLE` or `WEB_SEARCH_DAILY_CAP` | Paid ledger unavailable or UTC-day allocation exhausted | Inspect provider and ledger metadata; a failed daily dispatch can use an eligible fallback. |
| Home lock or occupied port | Another server owns it | Quit the owner, or use another home and port. |
| App waits at startup | OS file access or incomplete bundle | Check macOS prompts; retry from the complete Applications bundle. |
| Config changes have no effect | Wrong home or restart-only setting | Check Setup and [reloadable limits](INSTALL.md#reload-limits-without-a-restart); closing the window keeps the backend running. |
| No memory suggestions | Source/store gate, model or queue failure | Read **Suggestion activity** and `/api/structured-memory` ([memory](MEMORY_GUIDE.md)). |
| A persona or skill is missing from chat | Wrong home, invalid file, toggle off or stale edit | Check `/soul status`, `/skill status` and `/prompt`. |
| Coding check refuses before inference | Missing preparation or sandbox | See [Cargo verification](CODING_PIPELINE.md#offline-cargo-verification) and [execution boundary](CODING_PIPELINE.md#execution-boundary). |
| Coding write refuses | Gate, revoked authority, or missing confirmation, reason or reviewed PR body | Check [policy](CODING_PIPELINE.md#git-approval-and-publication) and [kill switch](CODING_PIPELINE.md#95-the-kill-switch). |
| Spend is partial | Retained ledger unreadable or invalid | Keep the ledger; check [coverage](SPEND_AND_NOTIFICATIONS.md#read-spend-without-mistaking-missing-data-for-zero). |
| Webhook missing or duplicated | Grant, outbox failure or retry | Check **Job webhooks** and the delivery audit; deduplicate by `delivery_id`. |
| `stdio MCP child closed` | Child stdout closed | Reproduce in a controlled environment ([stdio diagnostics](PROCESS_LIFECYCLE.md#mcp-stdio-diagnostics)). |
| Cloud TLS fails behind enterprise inspection | Untrusted interception CA | Check the OS roots ([TLS trust](../INVARIANTS.md#outbound-tls-trust-boundaries)). |

## Read-only host inspection

Use a [read-only MCP server](MCP.md#read-only-host-files-on-macos); grants
overlapping the home refuse. Keep secrets out of grants. Chat and `/loop`
cannot call MCP.

## Diagnostics

`/diag` reads bounded allowlisted `<home>/logs/` files for admin/auditor
with literal `diagnostics.logs_enabled`. Redaction precedes scanning.
`/diag inject` stages one untrusted excerpt for a local turn;
`diagnostics.model_tool: true` gives eligible local chat log tools.

| Symptom | Likely cause | Fix |
|---|---|---|
| `DIAG_DISABLED` | Gate off or missing | Set literal true and restart. |
| `DIAG_SCANNER_REFUSED` | Redacted text matched the scanner | Narrow `--event`, `--since` or `--last`. |
| `DIAG_REFUSED` | Role lacks log permission | Use an administrator or auditor. |
| `DIAG_SURFACE_FORBIDDEN` | Staged logs with cloud or coding | Use local chat, or `/diag forget`. |
