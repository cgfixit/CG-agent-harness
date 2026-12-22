# Accounts, HTTPS and permitted web research

Fresh homes seed HTTPS, accounts and a Google search grant; old homes keep
theirs ([installation](INSTALL.md),
[invariants](../INVARIANTS.md#account-transport-and-request-boundaries)).

## Accounts and roles

The private `<home>/setup-code` bootstraps `admin`, to be replaced by a
12+ character password. Bootstrap sessions allow only identity, password
change, logout. Administrators manage accounts in **USERS**. Password
reset, role change, disablement and deletion revoke sessions and stop the
account's running chat turn (401 `AUTH_REQUIRED`); a cloud turn rechecks
account and consent before counting tokens and again before generating. The last
enabled administrator cannot be removed, disabled or demoted.

Roles: `admin`: accounts, credentials, web policy, guarded operations;
`operator`: local chat, permitted web, owned sessions/jobs/schedules/notes,
coding, permitted MCP; `auditor`: own local chat, prompt preview, audit,
`/diag`, but no memory, attachments, cloud, web or loops.

Own-password changes need the old one and revoke old sessions. Password,
role, disable and delete changes are audited; only a committed change clears
the account's staged `/diag` state, even after a disconnect. Check a
timed-out write before retrying. [Managed keys](INSTALL.md#supported-managed-keys)
grant no account access; unreadable saved values show as unknown.

### Account storage and recovery

`auth.sqlite3` holds accounts and hashed session tokens; back it up with
`auth.initialized` offline before upgrading. The first portal account
mutation commits schema 4; older builds need that backup restored, losing
later changes. A missing initialized database, bad schema or unsafe file
stops startup; legacy `auth.json` migration keeps a backup.

`account_receipts` retains the latest 4096 creates, deletes, role changes,
enables, disables and password changes/resets by ID; JSONL can lose events. Inspect locally
with `sqlite3 -readonly auth.sqlite3 'SELECT * FROM account_receipts ORDER BY seq DESC LIMIT 20'`.

Lockouts survive restarts, even for unknown valid names (HMAC-keyed, up to
16,384). `auth.session` sets idle/absolute expiry and `max_per_account`
(shipped 8); a sign-in past it evicts the oldest-used session
(`account.session_evicted`). Capacity refusals return 409 `AUTH_LIMIT`.

### Session ownership and legacy adoption

Sessions, transcript search/export, jobs and schedules bind to the stable
account ID (`local` with auth off); administrators get no cross-owner
access; a recreated username gets a new ID. Legacy sessions stay hidden
until an administrator adopts one with confirmation and reason, which keeps
attachment ownership ([contract](../INVARIANTS.md#session-export-and-transcript-search-stay-on-the-machine)).

## HTTPS and native trust

Generated `tls/server.pem` holds a private P-256 key and leaf for
`localhost`, `127.0.0.1` and `::1`; invalid or expired material fails
startup. TLS 1.3 only; `tls.enabled: false` explicitly selects HTTP.
WKWebView pins its own leaf; a browser needs **Setup → Export public browser
certificate** and a check of the shown SHA-256 (CLI: `cgagentharness tls
certificate`). Run `cgagentharness tls renew` with the server stopped,
then renew browser trust and CLI login.

Host, origin and CSRF guards apply; cookies are Secure, HttpOnly and
SameSite=Strict without port isolation, so use a trusted loopback host. Forwarding
headers and reverse proxies are unsupported.

## Terminal access

`cgagentharness account --url <origin> login <name>` reads the password
unechoed and binds a private CLI session to that origin and certificate. `cgagentharness web` calls the server's guarded
[routes](API_ROUTES.md) (`--url` for desktop or custom ports).

## Web permissions

Enablement and URL policy are home-wide; selections are account-owned.
`/web off` denies future dispatch, storage and delivery; in-flight and queued
requests, index, cache and prompt reuse recheck authority. Delivered text cannot
be retracted. Matching and canonicalization:
[invariant](../INVARIANTS.md#public-web-evidence-requires-current-content-permission).

- Allowlist mode (default): `https://example.com/docs/*` covers `/docs/`
  descendants and queries; `*.example.com` excludes the apex; exact URLs keep
  scheme, port, host and query.
- An administrator can confirm `/web mode denylist` to allow unblocked
  public URLs. Blocks win in both modes (HTTP and HTTPS); a host-only block
  covers subdomains; named groups stay within their allow rules.
- `/web allow` validates the batch and each seed before writing
  `tools/web_allowlist.json`; `/web deny` removes an allow rule; `/web block`
  (1–32 patterns or hosts) and `/web unblock` manage blocks; `/web check`
  dials nothing. A missing or invalid policy, or one over a lowered
  `web.max_rules`, refuses reads.
- `--group` narrows reads and discovery; each `--seed` grants a concrete
  start page within a requested rule.

## Search, fetch and research

`/web search` lists, `/web fetch <URL>` reads, `/web pages` searches
permitted pages, `/web research` synthesizes
([commands](CONSOLE.md#78-slash-command-quick-reference)).

### Chat web tools

Local chat and loops use `web_search` and `web_fetch` under
[read authority](WEB_DECISION_ROUTER.md#read-authority-and-fallback):
administrator listing grants (`web.search.result_reads`), composed-URL
approvals (`web.fetch_provenance`), empty-allowlist, block and
private-address checks. A busy search slot returns `WEB_BUSY` to `/web`;
chat waits up to `web.request_seconds` (research frees it at synthesis).

`/web inject` stages the owner's last eligible extract for local chat,
`/web forget` clears it, `/prompt` shows it. Listings never become extracts;
selections recheck before prompt use and grant no lasting URL permission.

### Chat capture for offline evaluation

Opt-ins for disposable single-account macOS/Linux homes; each ships off,
restart-only.

- `web.capture.enabled` writes successful calls’ fitted strings and
  restored passages to mode-0600 `data/web-capture/capture.jsonl`, and
  session, turn and extracted pages to `pages.jsonl` (4 MiB each, 128 MiB
  total). Audit holds IDs, hashes, channels, write status;
  `original_sha256` names the download, `text_sha256` the
  [replay input](https://github.com/cgfixit/yara-gate/issues/294).
  [Conversion](../examples/research_replay/convert.rs) accepts page-only
  captures; [scripted replay](../examples/research_replay.rs) needs a listing.
- `web.observe.enabled` queues pre-extraction HTML and delivered strings
  separately for `python -I scripts/observe-web.py HOME` (from source, with
  yara-gate), which trusts same-user processes. Audit `web_observation` by
  turn, channel and SHA-256; verdicts never gate delivery
  ([limits](../scripts/observe-web.py)).

### Google search

`web.search.provider` changes need a restart; keys apply next search. Google's public search URL must be permitted (seeded
`https://www.google.com/*`); fallback, blocks and caps:
[provider rules](WEB_DECISION_ROUTER.md#provider-selection). The API
defaults to permitted pages; `engine: "google"` requests listings;
console/CLI groups select pages.

### Fetch, discovery and research

Local fetch checks exact targets before dispatch, pins public DNS, trusts
only [bundled roots](../INVARIANTS.md#outbound-tls-trust-boundaries) and
refuses proxies, cookies and compression. Redirects default off;
`web.follow_permitted_redirects: true` plus a restart allows
[up to three HTTPS hops](../INVARIANTS.md#public-web-evidence-requires-current-content-permission)
to exact saved URLs. Policy gates found links ([PDF text](CONSOLE.md#pdf-text),
[Firecrawl fallback](WEB_DECISION_ROUTER.md#read-authority-and-fallback)).
Extraction drops scripts, styles, forms and marked-hidden (not CSS-hidden)
content; complexity refusals save nothing. Receipts bind final URL,
digest, time and passage offsets.

Research starts from permitted URLs, seeds or cached pages (unseeded
wildcards: `WEB_SEED_REQUIRED`). Robots checks spend crawl budget;
unreadable robots confine crawling to seeds. `--engine provider` sends one
short query and reads exact results within policy, group and read limits,
following no seeds or links; listings grant nothing. Both modes check
citation IDs and quotes against passages (whitespace aside).

`/web job` and `/web jobs` inspect owner-bound work outliving the tab;
`/web cancel` stops research; restarts resume none.

## Security boundaries

With accounts on, operational routes need a session; mutations need
`X-CyClaw-CSRF`. URL grants cover web evidence only
([egress invariant](../INVARIANTS.md#public-web-evidence-requires-current-content-permission),
[machine MCP authority](MCP.md#private-read-only-memory-gateway)).
