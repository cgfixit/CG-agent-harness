# Install and first run

## 1. Quick start: automated macOS install

```bash
xcode-select --install
git clone https://github.com/cgfixit/CG-agent-harness.git
cd CG-agent-harness
scripts/install-macos.sh
scripts/start-macos.sh
```

Run as your user once the Command Line Tools dialog finishes.
`install-macos.sh` keeps working tools, builds the standalone backend
and verifies a release app's checksums and signature before copying it to
Applications (or `~/Applications`). `--model TAG` pulls a model;
`--with-gh` adds GitHub CLI.
Ollama installation needs macOS 14+. An Intel Mac without Homebrew needs
operator-provided packages or `--no-ollama`.

### One command: `init.sh`

On Apple Silicon, run `scripts/init.sh` or open `init.command`.
It installs missing prerequisites, adds profile paths, keeps the admin
password in the login Keychain, grants the starter web rules, asks
allowlist or block-list mode (`--web-mode`), offers
memory setup, the [`/browse` helper](Browser-Use.md) and launch choices, reusing a running same-home standalone
server. `--choice 0` through `3` picks none,
app, browser or both; `--yes` is unattended. `--reset-home` deletes the
home and its selected Keychain entries (read `--help` before reset or trust
options); interactively it asks before updating an older app. `--no-profile`, `--no-allowlist` and
`--no-auto-memory` and `--no-browse` skip those steps. The Keychain service is
`CGagentHarness admin (<home>)`; the private installer log excludes setup
codes and passwords.

### Step by step in Terminal

1. Inspect dependencies with `scripts/install-macos.sh --check` and `--dry-run`.
2. Install with optional `--no-ollama`, `--no-build` or `--no-app`.
   To replace the app, quit it and use `--replace-app` (the previous copy
   can stay in the installer's user cache).
3. [Select an installed model](MODELS.md), then run `scripts/start-macos.sh`.
4. Complete [first login](#6-first-run). Optionally sign in the admin CLI
   (`cgagentharness account --url <origin> login admin`) and run
   [web-allowlist-bootstrap.sh](../scripts/web-allowlist-bootstrap.sh)
   with `CGAH_BIN` (the binary) and `CGAH_URL` (the printed origin; its
   port is dynamic in app mode).

## 2. Prerequisites

### 2.1 Hardware and macOS

The universal app targets macOS 12+ (Finder **Kind: Universal**). On Apple
Silicon use native tools and leave **Open using Rosetta** unchecked.

### 2.2 Xcode Command Line Tools

Source builds and native checks need `xcode-select --install`.

### 2.3 Optional package installation

Homebrew can supply Ollama and GitHub CLI.

### 2.4 Rust

Use rustup's Cargo with the pinned toolchains (backend 1.89; desktop 1.90),
`rustfmt` and `clippy` (`rustup show active-toolchain` in root and
`desktop/`). Packaging disables implicit toolchain installation.

### 2.5 Ollama

Install Ollama, start its app or `ollama serve` and check the exact local
tag; [Models](MODELS.md) covers the context check, derived tag and pulls.

### 2.6 (Optional, for the coding pipeline only) GitHub CLI

Install `gh` and run `gh auth login`, then `gh auth status`.
See [coding setup](CODING_PIPELINE.md).

### 2.7 Linux server

The app and `*-macos.sh` scripts are macOS-only. Building the server
needs `pkg-config` and libdbus headers (`libdbus-1-dev` on Debian and Ubuntu). Coding checks need `bubblewrap`;
without it they refuse unless `agentic.sandbox.allow_linux_netns_fallback`
is literal `true` (network isolation only). [Managed keys](#supported-managed-keys)
need Secret Service in a session with `DBUS_SESSION_BUS_ADDRESS`, else
saving fails closed.
[Strict MCP containment](MCP.md#lifecycle-choices) adds systemd and cgroup v2.

## 3. Get the code

Clone as above; refresh a clean `main` with `git pull --ff-only`.

## 5. Build or install

### 5.1 Standalone backend

With pinned Rust and a C compiler, use `cargo build --release --locked`.
Run `target/release/cgagentharness serve`. The locked AWS-LC build needs
no CMake unless a CMake backend is selected.

### 5.2 macOS app

Use the universal ZIP and checksums from [Latest](https://github.com/cgfixit/CG-agent-harness/releases/latest)
or a successful [main Bundle](../.github/workflows/bundle.yml) artifact.
Extract the outer Actions artifact first. In the inner archive directory:

```bash
shasum -a 256 -c SHA256SUMS
ditto -x -k CG-Agent-Harness-macos-universal.zip .
cat 'CG Agent Harness.app/Contents/Resources/COMMIT'
```

Match the commit to the selected release or run, and quit an existing copy
before moving the complete bundle. [Desktop](DESKTOP.md) covers signing,
packaging and Gatekeeper.

## 6. First run

Fresh homes seed accounts, HTTPS and a Google search URL rule; existing
configs are kept. Launch the app or visit the address `serve` prints. Fresh `admin` must replace the setup code with a password
of at least 12 characters. **Harness → Setup and recovery** (Cmd and +)
shows the code; standalone users read private `<home>/setup-code`. The
browser's **Where's my setup code?** explains both and reads a locally
selected file; the server never sends the code. Until the password
changes, only password replacement and logout are permitted.

Use `/model list` and `/model use <exact-tag>`, then send a short chat.
The coding planner is set separately in `agentic.deepagent_github`
([Models](MODELS.md)). Configure memory with `/memory` and the
[Memory guide](MEMORY_GUIDE.md#enable-in-an-existing-home).

## 7. Open the console in a browser

The app's globe opens its exact owned loopback origin after native
confirmation. `scripts/start-macos.sh` opens the app and its browser
console, starting Ollama if needed; `--standalone [port]` runs the
standalone server instead (default port 8790). Keep the owner running and sign
in separately in the browser. `start-macos.sh` sets an unset
`OLLAMA_CONTEXT_LENGTH=32768` but cannot change a running Ollama's window.
One server owns a home.

A browser needs its own trust for the app's certificate (`--trust-cert`
uses the login Keychain; Firefox may keep its own store); see
[HTTPS](SECURE_RESEARCH.md#https-and-native-trust) for export and renewal.

## 8. Persistence, optional keys and recovery

### Home and optional credentials

Both launchers use `~/.CGagentHarness` unless given an absolute
`CGAGENTHARNESS_HOME`. Finder skips shell profiles. Setup and the footer
show the active home.

| Location | Contents |
|---|---|
| `config.yaml`, `harness.json` | Private configuration and console choices. Invalid soul, memory, model or port fields stop startup. Invalid `web_enabled` stays off. |
| `sessions/`, `soul.md`, `soul-history/`, `skills/` | Conversations, persona, runtime skills |
| `memory/`, `tools/` | Notes, structured store/overrides, web policy/cache and paid-unit ledger |
| `auth.sqlite3`, `auth.initialized`, `tls/server.pem`, `cli-session.json` | Accounts, initialization, TLS and optional origin-bound CLI session |
| `data/agentic/`, `logs/` | Workspaces, jobs, run evidence and bounded logs |

Startup, reload and policy checks require a private `config.yaml` (1 MiB
UTF-8 limit; owner, link, mode and macOS ACL checks). See [config invariant](../INVARIANTS.md#reload-changes-limits-not-authority).
Only supported whole-value `env:NAME` fields (local model keys and specified
MCP fields) resolve at startup; other names come from the launcher.

### Which settings take effect where?

Edit the active config, merging mappings; only literal YAML true enables
boolean gates ([shipped settings](../assets/config.default.yaml),
[missing-key exceptions](../AGENTS.md#traps)). Model selection, persona,
memory overrides and web-policy UI changes persist separately. Most file
edits need a restart; coding writes recheck policy at mutation boundaries.

### Reload limits without a restart

A non-bootstrap administrator may use **Reload limits** or CSRF-guarded
`POST /api/config/reload` with `{}`, or send SIGHUP to the owned backend
PID. [RELOADABLE](../src/server/config_reload.rs) owns the limit list
(API rate, loop and selected web budgets). Success reports `changed` and
`limits.revision`; new work takes the new snapshot, while in-flight web
work, rate-limit hits, claims and capacity carry over. A tighter ceiling
can return 429 at once; SIGHUP still works if the route is rate-limited. Audit records `config_reloaded` or
`config_reload_refused` without raw YAML; the route never saves edits.
`/api/status` shows the active limits.

Invalid input returns `CONFIG_RELOAD_INVALID`; a restart-only change in the
same edit returns `CONFIG_RESTART_REQUIRED`. Both keep the running snapshot
and the edited file. Authority, credentials, provider selection,
`web.concurrency` and notifications need a restart. An unbounded loop
warns when both caps are zero; a missing cap uses its shipped value.

### Supported managed keys

| Key | Consumer |
|---|---|
| `CGAGENTHARNESS_API_KEY` | Optional compatibility metadata |
| `CGAGENTHARNESS_WEBHOOK_TOKEN` | Single-owner webhook bearer |
| `GH_TOKEN` | GitHub CLI and Git credential helper |
| `GROK_API_KEY`, `ANTHROPIC_API_KEY` | Explicit cloud chat or governed planner |
| `DEEPAGENT_API_KEY` | Compatible local planner bearer |
| `SERPAPI_API_KEY`, `TAVILY_API_KEY` | Search |
| `FIRECRAWL_API_KEY` | Opt-in exact-URL rereads |

Use **API Keys** or `/api set <KEY> <value>` privately. Clear with `/api clear <KEY>`.
Keys default to macOS Keychain or Linux Secret Service.
Updates require read-back. Failed verification triggers rollback.
Check uncertain outcomes before retrying. **Unknown** means unreadable.
Failed imports stay in `.env`, withheld. Verified saves and clears
remove matching legacy lines to prevent reimport. Literal
`security.allow_plaintext_key_file: true` opts into private plaintext storage
at restart. Inherited environment wins even when empty.
SerpAPI, Tavily and Firecrawl reload next request, others after restart.
Use a destination-specific file for multiple webhook owners
([credentials](SPEND_AND_NOTIFICATIONS.md#configure-a-completion-webhook)). A key grants no account
session, provider consent or repository write.

### Close, quit and reopen

Ctrl-C or SIGTERM stops `serve`. Quit the current owner before switching
launch modes ([desktop recovery](DESKTOP.md#closing-quitting-and-recovery)).

### Retained jobs and runs

Restart marks running jobs interrupted; `/agent jobs`, `/agent job <id>`
and `/agent status <id>` inspect retained state. Nothing replays an approval,
commit, push or publication. Schedules consume occurrences before launch
and skip expired windows. A durable notification outbox can retry under
current grants. See [coding](CODING_PIPELINE.md) and
[notifications](SPEND_AND_NOTIFICATIONS.md).

### Update, backup, rollback and uninstall

The app has no updater. Stop the owner and back up the active home
privately; keep the previous bundle or source and its home backup for
rollback. Verify replacement checksums; existing YAML is kept.
`uninstall.command` or `scripts/uninstall-macos.sh --dry-run` previews
uninstall scope; removing the app does not reset its home. A home backup
omits OS-store credentials and browser certificate trust. Use [reset recovery](DESKTOP.md#reset-failure-and-recovery)
if a credential deletion failed. Shared tools need separate opt-in removal. The uninstaller preserves a
clone with uncommitted or unpushed work. For an isolated candidate, launch
with a new absolute home and confirm it in Setup:

```bash
candidate_home="$(mktemp -d)"
open -n --env "CGAGENTHARNESS_HOME=$candidate_home" '/Applications/CG Agent Harness.app'
```

## 11. Verify your setup

Check pinned tools, active home, exact installed tag and loaded context,
using an isolated home for smoke tests. `SKIP_LIVE=1 scripts/verify-local.sh`
runs local quality checks without live inference and reports missing
cargo-deny as a skip. `scripts/smoke-ollama.sh` can skip unavailable
endpoints, so check for a real reply. `node scripts/chat-browser-acceptance.mjs` needs Chrome and a
WebSocket-capable Node; test the packaged WKWebView separately for
desktop changes.

## Tests and CI/CD

[Workflow index](../.github/workflows/README.md) owns the matrix.
Bundle packages Linux and macOS CLI targets and the universal app on main.
Every PR runs the Linux and macOS test suites. Windows is unsupported
([#1222](https://github.com/cgfixit/CG-agent-harness/issues/1222)). See [release controls](RELEASING.md). Packaging, browser
fixtures, GUI and live providers have separate evidence.
