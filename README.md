# CG Agent Harness

[![CI](https://github.com/cgfixit/CG-agent-harness/actions/workflows/ci.yml/badge.svg)](https://github.com/cgfixit/CG-agent-harness/actions/workflows/ci.yml)
[![Bundle](https://github.com/cgfixit/CG-agent-harness/actions/workflows/bundle.yml/badge.svg)](https://github.com/cgfixit/CG-agent-harness/actions/workflows/bundle.yml)

**An affordable, secure research agent loop on your own machine.** One loopback-only Rust service researches with a local model; cloud calls are optional, output-capped; reads follow your URL rules or admin search listings.

[![Console chat with token counts](docs/screenshots/console-chat-2026-10-30.png)](docs/screenshots/console-chat-2026-10-30.png)

[60-second demo](docs/screenshots/demo/CG-Agent-Harness-60-second-demo.mp4)

## What you can do

| Capability | What it provides | Fresh home |
|---|---|---|
| **Web research** | Search, permitted reads and crawls, `/web research` with checked quotes, PDF text, and [opt-in chat and restored-passage capture](docs/SECURE_RESEARCH.md#chat-capture-for-offline-evaluation). Paid providers have daily caps. | On; one seeded Google rule. |
| **Goal loops** | Eligible [server runs](docs/CONSOLE.md#71-sessions-and-bounded-chat-continuation) outlive the tab. The last counted turn asks for its best answer. | 200 turns, 200,000 tokens, five failures; local only. |
| **Memory** | Pinned and [uploaded notes](docs/CONSOLE.md#text-file-attachments-and-prompt-preview), account-private facts. | On; proposals need review. |
| **Local chat** | Sessions, search, export, DOCX/PDF/text attachments, skills, styles; no Ollama cloud models (tags or aliases). | Ollama on loopback. |
| **Browser tasks** | `/browse <site> <task>` drives sandboxed Chrome on named sites only, never types passwords, and sends an approved held non-GET/HEAD request once. | On for administrators. |
| **Accounts, diagnostics** | Administrator, operator and auditor roles, eight sessions per account; token and run history, **Estimate draft**, redacted `/diag` logs. | On; `/diag` admin or auditor. |
| **Cloud chat** | Optional Grok or Claude; only the new message leaves, redacted. | Needs a key. |
| **Off by default** | Reviewed coding in isolated clones (local or cloud planner), MCP tools and gateway, Netconnect, Firecrawl, webhooks; native computer use is a closed gate ([#996](https://github.com/cgfixit/CG-agent-harness/issues/996)). | Configure each. |

## The research loop

Models choose searches, pages and conclusions within permissions, budgets and deadlines.

```mermaid
flowchart TD
    A[Goal turn] --> B{Goal web mode}
    B -->|off, or notes suffice| C[Answer locally; name gaps]
    B -->|fetch or all| E{Outside evidence needed?}
    E -->|no| C
    E -->|already checked; rechecked| H
    E -->|all| F[One query: tavily → serpapi → google-public]
    F --> G[Model picks pages; listings grant admin-turn reads]
    E -->|fetch: URL known| G
    G --> I[Exact permitted read, cached unless refresh; opt-in same-URL Firecrawl retry]
    I --> H[≤ 3 BM25 passages per page, receipt IDs]
    H --> K[Digest ≤ 1,024 tokens; quotes and IDs validated]
    K -->|references survive compaction| A
```

`all` is the default. Digests establish provenance. Opt-in revision citations follow fact IDs. `GOAL_DONE` is advisory ([#772](https://github.com/cgfixit/CG-agent-harness/issues/772)).

## Design invariants

Contracts: [INVARIANTS.md](INVARIANTS.md), checked by [the guard](tests/invariant_guard.rs) and focused tests.

- **Loopback only.** Other binds are refused; fresh homes need HTTPS and login.
- **Process isolation (I6).** Coding runs only as an `agentic` child behind an allowlisted [shim](src/shim/mod.rs); browser children get no provider keys.
- **Gated writes.** Gates ship false; approve, push and publish need a reason and confirmation; review tags expose a changed redacted value; checks run under Seatbelt or bubblewrap.
- **Current permission.** Reads are DNS-pinned to public addresses; policy and sign-ins are rechecked after waits and before delivery. Replies render as text.
- **Strict config.** Gates need literal YAML `true`; malformed numbers stop startup.
- **No secrets out.** Keys default to the OS credential store ([exceptions](docs/INSTALL.md#supported-managed-keys)), never in responses, logs or model context.
- **No telemetry.** Both `deny.toml` files ban telemetry crates in CI.

Accounts are not tenants ([shared state](SECURITY.md#local-authority-and-shared-resources)).

## Quick start

A **home** (`~/.CGagentHarness`, `CGAGENTHARNESS_HOME`) serves one app or server. **macOS from scratch:** `scripts/install-macos.sh`, then `scripts/start-macos.sh` ([guide](docs/INSTALL.md#1-quick-start-automated-macos-install)).

### 1. Local model

Any OpenAI-compatible loopback server works; the default `qwen3.8:27b-mlx-cg` is a [derived tag](docs/MODELS.md#pin-32768-with-a-local-derived-tag). Budgets assume a **32,768-token window**; no `num_ctx` is sent:

```bash
OLLAMA_CONTEXT_LENGTH=32768 ollama serve
```

### 2. Run it

**macOS app** ([ad-hoc signed](docs/DESKTOP.md)), from [Releases](https://github.com/cgfixit/CG-agent-harness/releases/latest):

```bash
shasum -a 256 -c SHA256SUMS
unzip CG-Agent-Harness-macos-universal.zip
open "CG Agent Harness.app"
```

**Server, macOS or Linux** (Rust 1.89, a C compiler; [Install](docs/INSTALL.md)):

```bash
git clone https://github.com/cgfixit/CG-agent-harness.git
cd CG-agent-harness
cargo build --release --locked
./target/release/cgagentharness serve
```

Open `https://127.0.0.1:8790/` and trust the [local certificate](docs/SECURE_RESEARCH.md#https-and-native-trust).

### 3. Sign in

1. **Set a password** (12+ characters) using the code in **Setup and recovery** or `<home>/setup-code`.
2. `/model list`, `/model use <tag>`, `/help`.
3. `/web status` (provider), `/web allow https://example.org/*`, `/web research <question>` or `/goal <question>`, `/loop 3`.
4. `/browse` needs Google Chrome and `PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm ci --ignore-scripts` in `browser/`: `/browse docs.python.org what does zipfile.Path do?`.

## Commands and docs

`--help` covers `serve`, `account`, `web`, `tls`, `mcp-key` and `netconnect`. See [console commands](docs/CONSOLE.md#78-slash-command-quick-reference). [Loop budgets include compaction summaries](docs/CONSOLE.md#71-sessions-and-bounded-chat-continuation).

[Defaults](assets/config.default.yaml) seed new `config.yaml` files. After edits, restart or [reload limits](docs/INSTALL.md#reload-limits-without-a-restart). See [guides](docs/README.md) and [contributor instructions](AGENTS.md). Windows is unsupported ([#1222](https://github.com/cgfixit/CG-agent-harness/issues/1222)).

## License

[MIT](LICENSE).
