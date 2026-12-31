# Accounts, HTTPS and permitted web research

Fresh homes seed HTTPS, accounts and a Google search grant; old homes keep
theirs ([installation](INSTALL.md),
[invariants](../INVARIANTS.md#account-transport-and-request-boundaries)).

## Accounts and roles

The private `<home>/setup-code` bootstraps `admin`, to be replaced by a
12+ character password. Bootstrap sessions allow only identity, password
change, logout. Administrators manage accounts in **USERS**. Session validation
binds the role and account ID together. Reusing a name never transfers sessions.
Password
reset, role change, disablement and deletion revoke sessions and stop the
account's running chat turn (401 `AUTH_REQUIRED`); a cloud turn rechecks
account and consent before counting tokens and again before generating. The last
enabled administrator cannot be removed, disabled or demoted.

Roles: `admin`: accounts, credentials, web policy, guarded operations;
`operator`: local chat, permitted web, owned sessions/jobs/schedules/notes,
coding, permitted MCP; `auditor`: own local chat, prompt preview, audit,
`/diag`, but no memory, attachments, cloud, web or loops.

Self-service changes require your current password and revoke prior sessions.
Audited password, role, disable and delete changes clear staged `/diag`
and stop the owner's chat and browser jobs on commit.
Verify timed-out writes before retrying. [Managed keys](INSTALL.md#supported-managed-keys)
cannot sign in.

### Account storage and recovery

`auth.sqlite3` holds accounts and hashed session tokens; back it up with
`auth.initialized` offline before upgrading. The first portal account
mutation commits schema 4; older builds need that backup restored, losing
later changes. A missing initialized database, bad schema or unsafe file
stops startup.

`account_receipts` retains the latest 4096 creates, deletes, role changes,
enables, disables and password changes/resets by ID; JSONL can lose
events. Inspect them locally with `sqlite3 -readonly auth.sqlite3`.

Lockouts survive restarts, even for unknown valid names (HMAC-keyed, up to
16,384). `auth.session` sets idle/absolute expiry and `max_per_account`
(shipped 8); a sign-in past it evicts the oldest-used session
(`account.session_evicted`). Capacity refusals return 409 `AUTH_LIMIT`.

### Session ownership and legacy adoption

Sessions, transcript search/export, attachments, uploaded notes, jobs and
schedules use stable account IDs (`local` with auth off). Administrators
get no cross-owner access. Recreated usernames get fresh IDs. Legacy sessions
stay hidden until administrator adoption with confirmation and reason
([contract](../INVARIANTS.md#session-export-and-transcript-search-stay-on-the-machine)).

## HTTPS and native trust

Generated `tls/server.pem` holds a private P-256 key and leaf for
`localhost`, `127.0.0.1` and `::1`; invalid or expired material fails
startup. TLS 1.3 only; `tls.enabled: false` explicitly selects HTTP.
WKWebView pins its own leaf; a browser needs **Setup → Export public browser
certificate** and a check of the shown SHA-256 (CLI: `cgagentharness tls
certificate`). Run `cgagentharness tls renew` with the server stopped,
then renew browser trust and CLI login.

HttpOnly, SameSite=Strict cookies lack port isolation. HTTPS adds Secure.
Use trusted loopback. Forwarding headers and reverse proxies are unsupported.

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

`/web search` lists, `/web fetch <URL>` reads (`--crawl`, console only,
also follows permitted links), `/web pages` searches permitted pages,
`/web research` synthesizes
([commands](CONSOLE.md#78-slash-command-quick-reference)).

### Chat web tools

Chat rechecks sign-in before delivering tool results. Local chat and loops
enforce [read authority](WEB_DECISION_ROUTER.md#read-authority-and-fallback), empty-allowlist,
block and private-address checks for `web_search` and `web_fetch`. Decoding
tries BOM, declared charset, early `<meta>`, then UTF-8. Busy search returns
`WEB_BUSY` to `/web`. Chat waits up to `web.request_seconds`.
Research releases search at synthesis.

`/web inject` stages the owner's last eligible extract for local chat,
`/web forget` clears it. Listings never become extracts; selections
recheck before prompt use and grant no lasting URL permission.

### Chat capture for offline evaluation

Opt-ins for disposable single-account macOS/Linux homes; each ships off,
restart-only.

- `web.capture.enabled` writes successful calls’ fitted strings and
  restored passages to mode-0600 `data/web-capture/capture.jsonl`.
  `pages.jsonl` records session, turn and pages. Above 4 MiB/page,
  `text_omitted: over_cap` replaces text. Both share 128 MiB.
  Audit records IDs, hashes, channels and status.
  `original_sha256` names the download, `text_sha256` the
  [replay input](https://github.com/cgfixit/yara-gate/issues/294).
  [Conversion](../examples/research_replay/convert.rs) accepts page-only
  captures; [scripted replay](../examples/research_replay.rs) needs a listing.
- `web.observe.enabled` queues pre-extraction HTML and delivered strings
  separately for `python -I scripts/observe-web.py HOME` (needs yara-gate), which trusts same-user processes. Audit `web_observation` by
  turn, channel and SHA-256; verdicts never gate delivery
  ([limits](../scripts/observe-web.py)).

### Google search

`web.search.provider` changes need a restart; keys apply next search.
Google's public search URL must be permitted (seeded
`https://www.google.com/*`); see
[provider rules](WEB_DECISION_ROUTER.md#provider-selection). The API
defaults to permitted pages; `engine: "google"` requests listings.

### Fetch, discovery and research

Local fetch checks targets before dispatch, pins public DNS, trusts
only [bundled roots](../INVARIANTS.md#outbound-tls-trust-boundaries) and
refuses proxies, cookies and compression.
`web.follow_permitted_redirects` (ships on; restart-only) allows
[up to three HTTPS hops](../INVARIANTS.md#public-web-evidence-requires-current-content-permission)
to exact saved URLs. Policy gates found links
([PDF text](CONSOLE.md#pdf-text),
[Firecrawl fallback](WEB_DECISION_ROUTER.md#read-authority-and-fallback)).
Extraction drops scripts, styles, forms, headers, navigation, footers and
marked-hidden (not CSS-hidden) content; complexity refusals save nothing.

Research starts from permitted URLs, seeds or cached pages (unseeded
wildcards: `WEB_SEED_REQUIRED`). Robots checks spend budget;
unreadable robots confine crawling to seeds. Links past 256 waiting are
dropped (`candidate_limit`). `--engine provider` sends one short query and
reads results within policy, group and read limits, following no seeds
or links; listings grant nothing. Both modes check
citation IDs and quotes against passages (whitespace aside).

`/web job` and `/web jobs` inspect owner-bound work outliving the tab;
`/web cancel` stops research; restarts resume none.

## Security boundaries

With accounts on, operational routes need a session; mutations need
`X-CyClaw-CSRF`. URL grants cover web evidence only
([egress invariant](../INVARIANTS.md#public-web-evidence-requires-current-content-permission),
[machine MCP authority](MCP.md#private-read-only-memory-gateway)).
