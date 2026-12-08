# Install and first run

## 1. Quick start: automated macOS install

```bash
xcode-select --install
git clone https://github.com/cgfixit/CG-agent-harness.git
cd CG-agent-harness
scripts/install-macos.sh
scripts/start-macos.sh
```

Run as your user, after the Command Line Tools dialog finishes.
`install-macos.sh` preserves working tools, builds the standalone backend
and verifies a release app's checksums and signature before copying it to
Applications (or `~/Applications`). `--model TAG` pulls a model;
`--with-gh` adds GitHub CLI.
Ollama installation needs macOS 14+. An Intel Mac without Homebrew needs
operator-provided packages or `--no-ollama`.

### One command: `init.sh`

On Apple Silicon, run `scripts/init.sh` or open `init.command`.
It installs missing prerequisites, sets up profile paths, bootstraps the
admin password into the login Keychain, grants the starter web rules and
offers memory setup and launch choices, reusing a running same-home
standalone server for browser setup. `--choice 0` through `3` picks none,
app, browser or both; `--yes` is unattended. `--reset-home` deletes the
home and its selected credentials via the reset script; read `--help`
before reset or trust options. The interactive path asks before updating
an older working app. `--no-profile`, `--no-allowlist` and
`--no-auto-memory` skip those steps. Its saved admin password is in the Keychain service
`CGagentHarness admin (<home>)`. The private installer log excludes setup
codes and passwords.

### Step by step in Terminal

1. Run `scripts/install-macos.sh --check` and `--dry-run` to inspect dependencies.
2. Install with optional `--no-ollama`, `--no-build` or `--no-app`.
   To replace the app, quit it and use `--replace-app`; the installer can
   keep the previous copy in its user cache.
3. [Select an installed model](MODELS.md), then start via `scripts/start-macos.sh`.
4. Complete [first login](#6-first-run). Optionally sign the admin CLI in
   to the printed console origin and run
   [web-allowlist-bootstrap.sh](../scripts/web-allowlist-bootstrap.sh)
   with `CGAH_BIN` and `CGAH_URL`:

   ```bash
   console_origin='https://127.0.0.1:8790'
   target/release/cgagentharness account --url "$console_origin" login admin
   CGAH_BIN=target/release/cgagentharness CGAH_URL="$console_origin" scripts/web-allowlist-bootstrap.sh
   ```

   Use the printed port, which is dynamic in app mode.

## 2. Prerequisites

### 2.1 Hardware and macOS

The universal app targets macOS 12+ (Finder **Kind: Universal**). On Apple
Silicon use native tools and leave **Open using Rosetta** unchecked.

### 2.2 Xcode Command Line Tools

Install with `xcode-select --install` for source builds and native checks.

### 2.3 Optional package installation

Homebrew can supply Ollama and GitHub CLI.

### 2.4 Rust

Use rustup's Cargo with the pinned toolchains (backend 1.89; desktop 1.90),
`rustfmt` and `clippy`; check `rustup show active-toolchain` in root and
`desktop/`. Packaging disables implicit toolchain installation.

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
Run `target/release/cgagentharness serve`. The locked AWS-LC build uses
the C compiler directly; only an explicitly selected CMake backend needs CMake.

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
before moving the complete bundle. See [desktop](DESKTOP.md) for signing,
packaging and Gatekeeper.

## 6. First run

Fresh homes seed accounts, HTTPS and web controls, with a Google search URL
rule; existing configs are preserved. Launch the app or visit the address
`serve` prints. Fresh `admin` must replace the setup code with a password
of at least 12 characters. **Harness → Setup and recovery** (Cmd and +)
shows the code; standalone users read private `<home>/setup-code`. The
browser's **Where's my setup code?** explains both and can read a file
you select locally; the server never sends the code. Until the password
changes, only password replacement and logout are permitted.

Use `/model list` and `/model use <exact-tag>`, then send a short chat.
The coding planner is chosen separately in `agentic.deepagent_github`;
[Models](MODELS.md) covers the endpoint and defaults. The compatibility
harness API key is optional.

### Memory setup

Use `/memory` and the [Memory guide](MEMORY_GUIDE.md#enable-in-an-existing-home)
to configure memory.

## 7. Open the console in a browser

The app's globe opens its exact owned loopback origin after native
confirmation. `scripts/start-macos.sh` can open the app and its browser
console, starting Ollama if necessary. `--standalone [port]` instead runs
the standalone server (default port 8790). Keep the owner running and sign
in separately in the browser. `start-macos.sh` sets an unset
`OLLAMA_CONTEXT_LENGTH=32768` but cannot change a running Ollama's window.
One server owns a home.

The app verifies its generated certificate for the owned origin. A browser
needs trust for that public leaf: `--trust-cert` uses the login Keychain;
Firefox may use its own store. Recheck the fingerprint and renew trust on
replacement. See [HTTPS](SECURE_RESEARCH.md#https-and-native-trust).

## 8. Persistence, optional keys and recovery

### Home and optional credentials

Both launch paths default to `~/.CGagentHarness`; an absolute
`CGAGENTHARNESS_HOME` in the launching process overrides it (Finder does
not source shell profiles). Confirm the actual home in Setup or the footer.

| Location | Contents |
|---|---|
| `config.yaml`, `harness.json` | Private config and persisted console choices |
| `sessions/`, `soul.md`, `soul-history/`, `skills/` | Conversations, persona and runtime skill files |
| `memory/`, `tools/` | Notes, structured store/overrides, web policy/cache and paid-unit ledger |
| `auth.sqlite3`, `auth.initialized`, `tls/server.pem`, `cli-session.json` | Accounts, initialization, TLS and optional origin-bound CLI session |
| `data/agentic/`, `logs/` | Workspaces, jobs, run evidence and bounded logs |

Startup, reload and policy checks require private `config.yaml` (1 MiB
UTF-8 limit) with owner/link/mode checks and macOS ACL checks. See [config invariant](../INVARIANTS.md#reload-changes-limits-not-authority).
Only supported whole-value `env:NAME` fields resolve at startup (local model
keys and specified MCP fields). Inherit arbitrary names from the launcher.

### Which settings take effect where?

Edit the active config, merging mappings; only literal YAML true enables
boolean gates. See [shipped settings](../assets/config.default.yaml) and
[missing-key exceptions](../AGENTS.md#traps). Model selection, persona,
memory overrides and web-policy UI changes have their own persistence.
Most file edits require a server restart. Coding writes recheck relevant
policy at mutation boundaries.

### Reload limits without a restart

A non-bootstrap administrator may use **Reload limits** or CSRF-guarded
`POST /api/config/reload` with `{}`. Unix SIGHUP targets the owned backend
PID. [RELOADABLE](../src/server/config_reload.rs) owns the limit list
(API rate, loop and selected web budgets). Success reports `changed` and
`limits.revision`; new work takes the new snapshot, while in-flight web
work, rate-limit hits, claims and shared capacity persist. A tighter ceiling
can return 429 at once; SIGHUP still works if the route is rate-limited. Audit records `config_reloaded` or
`config_reload_refused` without raw YAML; the route never saves edits.
`/api/status` shows the active limits.

Invalid input returns `CONFIG_RELOAD_INVALID`. A restart-only change in the
same edit returns `CONFIG_RESTART_REQUIRED`. Both retain the running
snapshot and the edited disk file. Authority, credentials, provider selection,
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

Save via **API Keys** or `/api set <KEY> <value>` in a private console.
`/api clear <KEY>` removes the saved value. Startup loads the OS credential
store; inherited environment wins even when empty. SerpAPI, Tavily and
Firecrawl changes apply at the next request, others after restart.
Legacy `.env` migrates by default. Literal `security.allow_plaintext_key_file`
opts into the private legacy store at restart. If the OS store cannot
be accessed, saving fails closed. **Saved** and **Active** masks can differ
until restart. Clearing a saved value leaves an inherited override intact.
Use a destination-specific file for multiple webhook owners
([credentials](SPEND_AND_NOTIFICATIONS.md#configure-a-completion-webhook)). A key grants no account
session, provider consent or repository write.

### Close, quit and reopen

Ctrl-C or SIGTERM stops `serve`. Quit the current owner before switching
launch modes; the app's close and quit are in
[desktop recovery](DESKTOP.md#closing-quitting-and-recovery).

### Retained jobs and runs

Restart marks running jobs interrupted. `/agent jobs`, `/agent job <id>`
and `/agent status <id>` inspect retained state. Nothing replays an approval,
commit, push or publication. Schedules consume occurrences before launch
and skip expired windows. A durable notification outbox can retry under
current grants. See [coding](CODING_PIPELINE.md) and
[notifications](SPEND_AND_NOTIFICATIONS.md).

### Update, backup, rollback and uninstall

The app has no updater. Stop the owner and back up the active home
privately; keep the previous bundle/source and matching home backup for
rollback. Verify replacement checksums and keep existing YAML.
`uninstall.command` or `scripts/uninstall-macos.sh --dry-run` previews
uninstall scope; removing the app does not reset its home. Backing up the home alone does not copy OS-store credentials
or browser certificate trust. Use [reset recovery](DESKTOP.md#reset-failure-and-recovery)
if a credential deletion failed. Shared tools need separate opt-in removal. The uninstaller preserves a
clone with uncommitted or unpushed work. For an isolated candidate, launch
with a new absolute home and confirm it in Setup:

```bash
candidate_home="$(mktemp -d)"
open -n --env "CGAGENTHARNESS_HOME=$candidate_home" '/Applications/CG Agent Harness.app'
```

## 11. Verify your setup

Check pinned tools, active home, exact installed tag and loaded context.
Use an isolated home for smoke tests. `SKIP_LIVE=1 scripts/verify-local.sh`
runs local quality checks without live inference and reports missing
cargo-deny as a skip. `scripts/smoke-ollama.sh` can skip unavailable
endpoints, so check for an actual reply. `node scripts/chat-browser-acceptance.mjs` needs Chrome and a
WebSocket-capable Node; exercise the packaged WKWebView separately when
desktop behavior changes.

## Tests and CI/CD

[Workflow index](../.github/workflows/README.md) owns the matrix.
Bundle packages Linux and macOS CLI targets and the universal app on main.
Every PR runs the Linux and macOS test suites. Windows is unsupported
([#1222](https://github.com/cgfixit/CG-agent-harness/issues/1222)). See [release controls](RELEASING.md). Packaging, browser
fixtures, GUI and live providers have separate evidence.
