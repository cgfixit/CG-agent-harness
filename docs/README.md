# Documentation index

Read the owning guide, then the code and
[shipped config](../assets/config.default.yaml).
[AGENTS.md](../AGENTS.md) owns contribution rules,
[INVARIANTS.md](../INVARIANTS.md) security and lifecycle contracts. See the
[source](../src/README.md) and [tests](../tests/README.md) indexes.

## Setup, models and recovery

- [Install](INSTALL.md): first run, managed keys, reload and recovery.
- [Models](MODELS.md): exact tags, allocated context, tuning and cloud consent.
- [Desktop](DESKTOP.md): owned WKWebView, build, packaging and quit.
- [Troubleshooting](TROUBLESHOOTING.md): errors mapped to commands and logs.
- [Releasing](RELEASING.md): Bundle, publication delay and manual dispatch.

## Console and daily use

- [Console](CONSOLE.md): chat, goals, loops, attachments and commands.
- [HTTP routes](API_ROUTES.md): method, path and purpose.
- [Spend and notifications](SPEND_AND_NOTIFICATIONS.md): billing evidence,
  estimates, destination grants and replay.

## Memory

- [Memory guide](MEMORY_GUIDE.md): pinned notes, uploaded notes, fact review
  and retrieval.
- [Structured memory](STRUCTURED_MEMORY.md): owner binding, gates, local
  suggestions, proposals and FTS. Start in
  `src/server/structured_memory.rs` and `src/server/routes/structured_memory.rs`.

## Web, browser and external tools

- [Secure research](SECURE_RESEARCH.md): roles, HTTPS, URL authority and
  standalone research.
- [Web decision router](WEB_DECISION_ROUTER.md): provider fallback, passage
  receipts and goal evidence reuse. Start in `src/server/chat_web`,
  `web_provider.rs`, `web_google.rs` (search fallback) and `web_index.rs`.
- [Browser use](Browser-Use.md): Chrome tasks, read-only mode, takeover and
  egress. Start in `browser/sidecar.mjs` and `src/common/browser_host.rs`.
- [MCP](MCP.md): declared clients and the separate private gateway.
- [Netconnect](netconnect.md): scoped passive data and diagnostics.

## Coding and maintenance

- [Coding pipeline](CODING_PIPELINE.md): gating, clone edits, offline
  verification, approval and draft publication.
- [Process lifecycle](PROCESS_LIFECYCLE.md): capture and per-OS subprocess
  ownership.
- [Git hooks](GITHOOKS.md): staged and pushed checks, operator overrides.
- [Dependencies](DEPENDENCIES.md): toolchain, lock and advisory policy.

## Folders

[Learning](learning/README.md) · [Screenshots](screenshots/README.md) · [Reference PDFs](../assets/learning/)

[Docs policy](../AGENTS.md#docs-policy): keep new PDFs outside `docs/`.
