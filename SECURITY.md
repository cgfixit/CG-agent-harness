# Security policy

CGagentHarness is early software (`0.1.x` / `main`): a loopback-only Rust chat
and coding harness. Sessions, memory notes, the chat persona and the bounded
public-web cache and research controller are local surfaces.

## Supported versions

| Version | Supported |
|---|---|
| `0.1.x` and `main` | Yes; expect breaking changes. |
| Anything else | No published support window |

There is no LTS release yet. Fixes land on `main`.

## First thing to do

Read [INVARIANTS.md](INVARIANTS.md) and the
[agent security best practices](https://codex-best-practices-d67bea.pages.oit.duke.edu/_sources/best-practices/security.md.txt).

## Reporting a vulnerability

Do **not** file a public issue, discussion, or pull request.

Report privately through GitHub Security Advisories on this repository:

https://github.com/cgfixit/CG-agent-harness/security/advisories

Use **Report a vulnerability**. If that button is missing, open a **draft
security advisory** on the same page, or ask a maintainer to start one and omit
exploit details until it exists.

Include the affected version or commit, impact on a local operator and
reproduction steps.

## Scope

The enforcement contracts live in [INVARIANTS.md](INVARIANTS.md):

- Bind is loopback-only; a non-loopback host is refused at startup.
- Fresh homes require HTTPS and account authentication. Accounts and hashed
  sessions persist in SQLite. Bootstrap `admin` (one-time setup code) may only
  replace its password; roles guard reads and writes.
- Harness API keys are optional metadata and never bypass accounts or coding
  gates. Forwarded/proxy requests are refused.
- Content URLs require current whole-policy permission and DNS-pinned public
  destinations. Discovery, cached passages and injected context use the same
  policy. One exception ships on (`web.search.result_reads`): an administrator's
  own chat or `/loop` turn may also read the exact URLs its search listed, for
  that turn or run. Every other role stays bound by the policy. A URL the model
  composed under a wildcard rule or denylist mode needs an administrator's
  Approve in a live console turn and is refused elsewhere (#901). This is not an
  OS firewall or permission for model/GitHub connections.
- Web providers see only what a request needs: search sends the query to the
  selected provider, and key-gated Firecrawl (ships on) receives one authorized
  URL. Keys go only to their provider's fixed endpoint and never reach model
  context.
- Browser tasks (`/browse`, ship on) need accounts and run in their own child
  with no provider keys, on the origins the request names. The host judges
  every request and redirect hop against the block list and holds password
  fields and anything but GET or HEAD. Assistant replies render as text under a
  CSP with no cross-origin images or connections. A task navigates only to
  URLs it was given or shown, and types only text from its task or page
  ([#901](https://github.com/cgfixit/CG-agent-harness/issues/901)). A
  `read_only` job never asks to send a held request. The app runs its
  compiled-in sidecar from the home and refuses a bundled sidecar or lockfile
  that differs from the build.
- Native TLS trust is bound to the owned sidecar's exact certificate; no system
  root install or global validation bypass.
- I6: the HTTP process never calls the agentic pipeline in-process; it
  only spawns `cgagentharness agentic …` as a child.
- Master, deepagent, and clone-write gates ship closed (`agentic.enabled`,
  `deepagent_github.enabled`, `allow_git_write_tools`). Adjacent fields such as
  `mode: write` and `writes_enabled: true` already ship permissive and cannot
  arm writes alone.
- Cloud chat (Grok, Claude) needs a key and account/provider consent; a turn
  with request attachments, a staged `/diag` excerpt or no consent is refused
  before it creates a session, and only the new message leaves, redacted.
- Provider keys live in the OS credential store; environment variables win and
  the plaintext key file is an opt-in that ships off. Every save or clear is
  read back; a failed read-back restores the prior value or reports failure.
- Netconnect is fail-closed and LAN-scoped: every gate ships false, an empty
  `allowed_cidrs` refuses armed tiers, and only the budgeted `diag` probe dials.
- No push telemetry: `deny.toml` bans such crates; CI runs `cargo deny` and zizmor
  and SHA-pins actions.

## Out of scope

- Social engineering or phishing against operators
- Denial of service against a local loopback listener
- Issues that reproduce only after write or agentic gates are deliberately armed

## Local authority and shared resources

Chat sessions, jobs, schedules, research, web selections and structured memory
are owner-private. Persona, pinned notes, model selection, spend, agentic run
records and the public-page cache (`tools/web_cache`) remain shared; accounts
are not isolated tenants. Recalled facts grant no tool, coding or network
authority. Auditors see designated redacted status and audit information. Filesystem owners can edit configuration, databases and binaries
outside the account boundary; malicious same-user filesystem races are not
covered. Native sandbox limits remain in INVARIANTS.md. See
[secure research](docs/SECURE_RESEARCH.md) for migration, revocation, TLS recovery
and evidence limitations.
