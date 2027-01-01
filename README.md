# CG Agent Harness

[![CI](https://github.com/cgfixit/CG-agent-harness/actions/workflows/ci.yml/badge.svg)](https://github.com/cgfixit/CG-agent-harness/actions/workflows/ci.yml)
[![Bundle](https://github.com/cgfixit/CG-agent-harness/actions/workflows/bundle.yml/badge.svg)](https://github.com/cgfixit/CG-agent-harness/actions/workflows/bundle.yml)

**An affordable, secure research agent loop on your machine.** Local models research through a loopback-only Rust service; URL rules and admin search listings govern reads; cloud output is capped.

[![Browser task result](docs/screenshots/demo/browser-use-cgfixit-2026-12-08.png)](docs/screenshots/demo/browser-use-cgfixit-2026-12-08.png)

[Watch the demo (3:35)](docs/screenshots/demo/CG-Agent-Harness-Demo.mp4)

## What you can do

| Capability | What it provides | Fresh home |
|---|---|---|
| **Web research** | Search, permitted reads, [result titles, one-line field citations](docs/WEB_DECISION_ROUTER.md#passage-selection-and-loop-carryover), `/web research` quote checks, PDF text, [opt-in capture](docs/SECURE_RESEARCH.md#chat-capture-for-offline-evaluation) and daily paid-provider caps. | One seeded Google rule. |
| **Goal loops** | Eligible [server runs](docs/CONSOLE.md#71-sessions-and-bounded-chat-continuation) outlive the tab; fruitless repeats end early. | 200 turns, 200,000 completion tokens, five failures; local. |
| **Memory** | Pinned and [uploaded notes](docs/CONSOLE.md#text-file-attachments-and-prompt-preview), account-private facts. | Proposals need review. |
| **Local chat** | Sessions, search, export, DOCX/PDF/YAML/text attachments, code with **Copy**, **STOP**, skills, styles; no Ollama cloud models. | Ollama on loopback. |
| **Browser tasks** | `/browse <site> <task>` drives sandboxed Chrome on named sites, never types passwords, and sends an approved held write once; read-only jobs never ask. | Administrators. |
| **Accounts, diagnostics** | Administrator, operator, auditor roles; eight sessions each; run history, **Estimate draft**, redacted `/diag` logs. | `/diag`: admin or auditor. |
| **Cloud chat** | Grok or Claude; after consent, only the new message leaves, redacted. | Needs a key. |
| **Off by default** | Reviewed coding in isolated clones, MCP, Netconnect, webhooks; native computer use is a closed gate ([#996](https://github.com/cgfixit/CG-agent-harness/issues/996)). | Configure each. |

## The research loop

```mermaid
flowchart TD
    A[Goal turn] --> B{Goal web mode}
    B -->|off, or notes suffice| C[Answer locally; name gaps]
    B -->|fetch or all| E{Outside evidence needed?}
    E -->|no| C
    E -->|already checked| H
    E -->|all| F[One query: tavily → serpapi → google-public]
    F --> G[Model picks pages; listings grant admin-turn reads]
    E -->|fetch: URL known| G
    G --> I[Exact permitted read; key-gated Firecrawl retry]
    I --> H[≤3 passages per read]
    H --> K[Validated digest ≤ 1,024 tokens]
    K -->|survives compaction| A
```

`all` is the default; `GOAL_DONE` is advisory ([#772](https://github.com/cgfixit/CG-agent-harness/issues/772)).

## Design invariants

[INVARIANTS.md](INVARIANTS.md) holds contracts; [the guard](tests/invariant_guard.rs) and focused tests check them. Accounts are not tenants ([shared state](SECURITY.md#local-authority-and-shared-resources)).

- **Loopback only.** Other binds are refused; fresh homes need HTTPS and login.
- **Process isolation (I6).** Coding runs only as an `agentic` child behind an allowlisted [shim](src/shim/mod.rs); browser children get no provider keys.
- **Gated writes.** Gates ship false; approve, push and publish need reason and confirmation; checks run sandboxed.
- **Current permission.** Reads are DNS-pinned to public addresses; policy and sign-ins are rechecked after waits and before delivery.
- **Strict config.** Gates need literal YAML `true`; malformed numbers and linked or non-regular job files stop startup.
- **No secrets out, no telemetry.** Keys default to the OS credential store ([exceptions](docs/INSTALL.md#supported-managed-keys)) and never reach responses, logs or model context; both `deny.toml` files ban telemetry crates.

## Quick start

One home (`~/.CGagentHarness` or `CGAGENTHARNESS_HOME`) per app or server. macOS from scratch: `scripts/install-macos.sh`, then `scripts/start-macos.sh` ([guide](docs/INSTALL.md#1-quick-start-automated-macos-install)).

1. **Local model.** Any OpenAI-compatible loopback server works; create the default [derived tag](docs/MODELS.md#pin-32768-with-a-local-derived-tag) first. Budgets assume a **32,768-token window** (no `num_ctx` sent):

   ```bash
   OLLAMA_CONTEXT_LENGTH=32768 ollama serve
   ```

2. **Run it.** The [ad-hoc signed](docs/DESKTOP.md) macOS app ([Releases](https://github.com/cgfixit/CG-agent-harness/releases/latest)):

   ```bash
   shasum -a 256 -c SHA256SUMS
   unzip CG-Agent-Harness-macos-universal.zip
   open "CG Agent Harness.app"
   ```

   Or the server on macOS or Linux (Rust 1.89, a C compiler; [install](docs/INSTALL.md)):

   ```bash
   git clone https://github.com/cgfixit/CG-agent-harness.git
   cd CG-agent-harness
   cargo build --release --locked
   ./target/release/cgagentharness serve
   ```

   Open `https://127.0.0.1:8790/` and trust the [local certificate](docs/SECURE_RESEARCH.md#https-and-native-trust).

3. **Sign in.** Set a password (12+ characters) with the code from **Setup and recovery** or `<home>/setup-code`. Try `/help`, `/web allow https://example.org/*`, `/web research <question>`, `/goal <question>`, `/loop 3`. `/browse` needs Google Chrome and a [prepared sidecar](docs/Browser-Use.md).

## Commands and docs

CLI commands support `--help`. [Console commands](docs/CONSOLE.md#78-slash-command-quick-reference) · [PDF guide](docs/learning/CG-Agent-Harness-User-Guide.pdf). [Defaults](assets/config.default.yaml) seed new `config.yaml` files; after edits, restart or [reload limits](docs/INSTALL.md#reload-limits-without-a-restart). [Guides](docs/README.md) · [Contributor manual](AGENTS.md). Windows is unsupported ([#1222](https://github.com/cgfixit/CG-agent-harness/issues/1222)).

## License

[MIT](LICENSE).
