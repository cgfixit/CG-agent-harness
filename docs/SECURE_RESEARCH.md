# Accounts, HTTPS and permitted web research

Fresh homes seed HTTPS, accounts and a Google search grant; existing homes
keep theirs ([installation](INSTALL.md),
[invariants](../INVARIANTS.md#account-transport-and-request-boundaries)).

## Accounts and roles

The private `<home>/setup-code` bootstraps `admin`; replace it with a
password (>=12 characters). Bootstrap sessions allow only identity,
password change and logout. Administrators manage accounts in **USERS**.
Password reset, role change, disablement and deletion revoke sessions and
stop the account's running chat turn (401 `AUTH_REQUIRED`); a cloud turn
rechecks account and consent before counting tokens and before generating.
The last enabled administrator cannot be removed, disabled or demoted.

| Role | Capabilities |
|---|---|
| `admin` | Account, credential and web policy management, plus normal guarded operations |
| `operator` | Local chat, permitted web, owned sessions/jobs/schedules/notes, coding and permitted MCP |
| `auditor` | Own local chat and prompt preview, audit and `/diag`; excludes memory, attachments, cloud, web and loops |

Own-password change needs the current password and revokes old
sessions. A password, role, disable or delete change is audited and clears
the account's staged `/diag` state only once SQLite commits, even if the
client disconnects; a failed commit keeps that state. Check timed-out writes before retrying.
[Managed keys](INSTALL.md#supported-managed-keys) grant no account access.
Unreadable saved values show as unknown.

### Account storage and recovery

`auth.sqlite3` stores accounts and hashed session tokens; preserve it
with `auth.initialized` during offline recovery. A missing initialized
database, bad schema or unsafe file refuses startup. Legacy
`auth.json` migration keeps a backup. Sign-in failures for valid nonexistent names
persist too (HMAC-keyed, capped at 16,384 names), keeping lockout across restarts.
`auth.session` sets idle and absolute expiry and the per-account cap. A
sign-in past `max_per_account` (shipped 8) ends that account's oldest-used
session and logs `account.session_evicted`. Capacity refusals return
409 `AUTH_LIMIT`.

### Session ownership and legacy adoption

Sessions, transcript search/export, jobs and schedules bind to the stable
account ID. Administrators get no cross-owner session access; auth-disabled
records belong to `local`. Unassigned legacy sessions stay hidden until an
administrator adopts one with confirmation and reason; adoption clears
goal-stage approval and keeps attachment ownership. Unreadable and unknown-schema files remain for recovery.
Clear-history touches owned records only. Recreating a username issues a new owner ID.

## HTTPS and native trust

Generated `tls/server.pem` holds a private P-256 key and leaf for
`localhost`, `127.0.0.1` and `::1`; invalid or expired material fails startup.
The HTTPS listener is TLS 1.3 only. `tls.enabled: false` explicitly selects
HTTP. Native WKWebView pins its owned leaf; browsers need separate trust:
**Setup → Export public browser certificate**, then compare the shown
SHA-256 (CLI: `cgagentharness tls certificate`). Run `cgagentharness tls
renew` with the home owner stopped, then renew browser trust and CLI login.

Host, origin and CSRF guards apply. HTTPS session cookies are Secure,
HttpOnly and SameSite=Strict, without port isolation: use a trusted
loopback host. Forwarding headers and reverse proxies are unsupported.

## Terminal access

`cgagentharness account --url <origin> login <name>` reads the password
without echo; the private CLI session binds to that exact origin and
certificate. `cgagentharness web` calls the running server's guarded
[routes](API_ROUTES.md) (`--url` for desktop and custom ports).

## Web permissions

Web enablement and URL policy are home-wide; selections are account-owned.
`/web off` denies future dispatch, storage and delivery. In-flight and
queued requests recheck authority, as do index, cache and prompt reuse.
Revocation cannot retract text already delivered.

- Default allowlist mode uses exact canonical grants or explicit
  wildcards. `https://example.com/docs/*` covers `/docs/` descendants
  and queries; `*.example.com` excludes the apex; exact URLs match
  exact queries. Schemes, nondefault ports and hostnames matter.
- An administrator can confirm `/web mode denylist` to allow unblocked
  public URLs. Blocks win in either mode, across HTTP/HTTPS and `;` path
  parameters. A host-only block includes subdomains. Named groups stay
  limited to their allow rules.
- `/web allow` validates the batch and each seed before writing
  `tools/web_allowlist.json`. `/web deny` removes an allow rule; `/web block`
  (1–32 patterns or hosts) and `/web unblock` manage blocks. `/web check`
  dials nothing. A missing or invalid policy
  refuses reads. Ambiguous authorities, credentials, dot segments (even
  `..;`), encoded separators and unsupported escapes refuse canonicalization.
- `--group` narrows reads and discovery. Repeat `--seed` to grant concrete
  start pages; each must fit a requested rule. A lowered
  `web.max_rules` below the stored count refuses the policy whole.

## Search, fetch and research

`/web search` lists results, `/web fetch <URL>` reads,
`/web pages` searches permitted pages and `/web research` synthesizes
([repeat `--url` for seeds](CONSOLE.md#78-slash-command-quick-reference)).

### Chat web tools

Local chat and loops use `web_search` and `web_fetch`.
[Read authority](WEB_DECISION_ROUTER.md#read-authority-and-fallback)
governs administrator listing grants (`web.search.result_reads`) and
composed-URL approvals (`web.fetch_provenance`). Empty allowlists, blocks
and private-address checks apply. Busy search slots return `WEB_BUSY`
to `/web`. Chat waits up to `web.request_seconds` (research releases at synthesis).

### Chat capture for offline evaluation

Independent, off-by-default options for disposable single-account macOS/Linux homes.
Restart required.

- `web.capture.enabled` saves fitted strings and restored passages in
  `data/web-capture/capture.jsonl` (0600). `pages.jsonl` adds session, turn
  and extracted pages (4 MiB each, 128 MiB combined). Audit records IDs,
  hashes, channels and write status. `original_sha256` identifies downloads,
  `text_sha256` [replay input](https://github.com/cgfixit/yara-gate/issues/294).
  [Conversion](../examples/research_replay/convert.rs) accepts page-only captures.
  [Scripted replay](../examples/research_replay.rs) needs a listing.
- `web.observe.enabled` queues pre-extraction HTML and delivered strings
  separately. From source run `python -I scripts/observe-web.py HOME` with yara-gate
  installed. Trust same-user processes. Audit `web_observation` by turn,
  channel and SHA-256. Verdicts never gate delivery. See
  [limits](../scripts/observe-web.py).

### Google search

Restart after changing `web.search.provider`. Keys apply next search.
Permit public Google’s search URL (seeded `https://www.google.com/*`).
[Provider rules](WEB_DECISION_ROUTER.md#provider-selection) cover fallback,
blocks and caps. API defaults to permitted pages, `engine: "google"`
requests listings. Console/CLI groups select pages.

### Fetch, discovery and research

Each fetch checks permission, pins public DNS and uses
[bundled roots](../INVARIANTS.md#outbound-tls-trust-boundaries). No proxies,
cookies or compression. Redirects default off. Set `web.follow_permitted_redirects: true`
and restart for [up to three HTTPS hops](../INVARIANTS.md#public-web-evidence-requires-current-content-permission)
to exact saved URLs.
See [PDFs](CONSOLE.md#pdf-text) and [Firecrawl](WEB_DECISION_ROUTER.md#read-authority-and-fallback).
Extraction skips scripts, styles, forms and marked-hidden content. CSS-only
hiding may remain. Complexity refusals save nothing. Receipts bind final URL,
digest, time and passage offsets.

Research starts from permitted URLs, seeds or cached pages. Unseeded
wildcards can return `WEB_SEED_REQUIRED`. Robots checks spend crawl budget;
unreadable robots limit traversal to seeds.
`/web research --engine provider` sends one short query
and reads exact results within policy, group and read limits,
without seeds or links; listings grant nothing.
Both modes check citation IDs and quotes against passages (whitespace aside).

`/web job` and `/web jobs` inspect owner-bound work surviving the tab;
`/web cancel` stops research (no restart resume).

### Saved web selection

`/web inject` stages the owner's last eligible extract for local chat;
`/web forget` clears it; `/prompt` shows it. Listings never become extracts.
Selections recheck before prompt use; copied extracts grant no lasting
URL permission.

## Security boundaries

Operational routes require accounts when enabled; mutations need
`X-CyClaw-CSRF`. URL grants apply only to web evidence: see
[the egress invariant](../INVARIANTS.md#public-web-evidence-requires-current-content-permission)
and [machine MCP authority](MCP.md#private-read-only-memory-gateway).
