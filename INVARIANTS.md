# CGagentHarness invariants

These are the guarantees the codebase enforces by structure, and where each one
lives. When code and this file disagree, code wins; fix this file.

## I6 — process isolation between the console and the agentic pipeline

The HTTP console (`src/server`, `src/shim`, `src/llm`, `src/common`,
`src/netconnect`) never links or calls the agentic pipeline (`src/agentic`). The only edge is
`src/shim/mod.rs`, which builds an argv list from a 12-action whitelist and
spawns `current_exe() agentic <action>` as a CHILD PROCESS with a hard timeout
(shared bounded Unix runner with cancellation cleanup; `kill_on_drop` elsewhere). The agentic side never references
the server or the shim.

- Locked by: `tests/invariant_guard.rs` (source checks in both directions).
  Console-side process creation is restricted to `shim/mod.rs`, `common/process.rs`,
  `common/browser_host.rs`, `common/mcp.rs` and `common/mcp_worker.rs`;
  shared runners preserve I6. The browser host is a
  session process, not an MCP call and not a coding-sandbox check. `/api/browser/run`
  is admin-only behind literal `browser.enabled` and refused unless `auth.enabled` is
  literal `true` (`BROWSER_AUTH_REQUIRED`); origins come only from the request
  (argv, audit and report keep each URL's origin only; the task travels in a 0600 temp file),
  the child gets `browser_host::child_environment` (no provider keys), the browser-wide
  CDP `Fetch` gate holds every request but GET and HEAD, including redirects and
  worker requests, every document carries `worker-src 'none'` so no
  worker or its WebSocket runs, the sidecar proxy answers only its session's Chrome
  (per-session credential), WebRTC sends no UDP past the sidecar proxy
  (session profile; `browser enter` fixture), an origin whose root URL (`{origin}/`)
  the web block list blocks is refused (rechecked each turn and before delivery),
  the host answers the sidecar about every request and redirect hop from that list
  before it is sent (`Policy::blocks_request`; an unreadable policy, or an unjudgeable
  URL on a host a rule names, is refused; `browser guards`), and a granted name or IP literal
  must be public; only `test-support` fixtures may use loopback. A model task
  navigates only to a URL its task names, a granted origin's root, a page URL or an
  observed link target, else it is refused; typed text must appear in the task or the
  current page, else it is held (#901). Report and audit name origins, never paths.
- A SIGKILL'd child may leave a clone (discard removes it), never corrupted
  server memory or bypassed guards. The exit-code contract is 0 ok / 2 failed / 3 env_config / 4 write_refused.

Process edges; update this map when adding one.

- **Renderer:** the console (`assets/static/harness.html`, `/static/auth_admin.js`)
  in a browser or desktop webview, and the setup window (`desktop/ui/`). It never
  supplies a command: it calls same-origin `/api/*` through the guard chain, and
  `setup.js` invokes only the Tauri commands `desktop_status`, `retry_backend`,
  `prepare_cargo`, `check_models` and `export_browser_certificate`. The last saves
  only the owned public leaf through a native file picker, never a private key or
  trust-store change; the renderer supplies no destination path.
- **Main:** `cgagentharness serve` (`src/server`) owns every guard, gate and store. The
  desktop shell (`desktop/src/`) hash-checks the bundled backend and runs it as the
  hidden, Unix-only `cgagentharness desktop` sidecar, whose pipe carries readiness and
  ownership, never API authority (`src/server/desktop.rs`). It also runs
  `python3 prepare-cargo.py` for `prepare_cargo` and, once natively confirmed,
  `/usr/bin/open -- <url>`. The console's fixed `/__desktop/open-web` navigation
  requests native confirmation to run the integrity-checked `start-web.sh` in
  Terminal, opening the owned origin. No renderer command, path or URL is accepted.
- **Pipeline child:** hidden `cgagentharness agentic <action>`, a `shim::ACTIONS` entry.
- **Browser child:** `/api/browser/run` runs hidden `cgagentharness browser run` through
  `shim::run_argv_with_env` (task and each origin one `--opt=value` element), which starts
  `node browser/sidecar.mjs`; that launches installed Chrome, sandbox on, on a temporary
  profile. The app runs its compiled-in sidecar from `<home>/browser` (filled by
  `browser prepare`), never from the bundle; a bundled sidecar or lockfile that is
  linked or differs from this build is refused before anything is staged
  (`common::browser_host` tests). A timeout kills the tree. `browser-verify` is the separate PR-check session.
  `/api/browser/jobs` runs the same child with `--job` through
  `shim::run_argv_streaming`: the argv rules, environment, deadline, byte ceiling and
  tree kill are unchanged; the server also reads its stdout by line and holds its stdin.
- **MCP stdio children:** declared servers, spawned by `src/common/mcp.rs` in the
  sandbox wrapper. Strict Linux mode puts the hidden `cgagentharness mcp-stdio-worker`
  byte pump between them, in a transient `systemd-run` service.
- **PDF text worker:** `src/common/pdf_text.rs` runs the hidden
  `cgagentharness pdf-text-worker` through `common::process::run`: fixed argv, empty
  environment, PDF bytes on stdin, one JSON reply under the 4 MiB capture ceiling, a
  5 s kill deadline and at most two at once. Before reading, the worker caps its own
  CPU time, sets core and regular-file writes to zero, arms a 768 MiB heap ceiling
  on every OS (`common::alloc_cap`; only its marked abort is `PDF_LIMIT`) and on Linux caps its
  address space at 1 GiB. That bounds parsing; it is not a sandbox (no filesystem or network
  denial). Text is cached in memory by content digest only after the caller's
  owner and digest checks; refusals carry fixed `PDF_*` codes, never parser text.
- **Keep-awake child (macOS):** while a `/web research` run holds the model,
  `src/common/process.rs` runs `/usr/bin/caffeinate -i -w <server pid>` with a fixed
  argv and empty environment, and kills it when the run ends.
- **LAN table readers (macOS):** for device lists, `src/netconnect/sources.rs` runs
  `/usr/sbin/arp -an` and `/usr/sbin/netstat -rn -f inet` with a fixed argv and
  environment and a 2 s bound, from the server or the `netconnect` CLI. Linux reads
  `/proc/net` instead.
- **Operator CLI:** `account` and `web` call the portal, `tls` inspects or renews the
  certificate, `mcp-key` manages machine keys by file authority, `netconnect` runs
  `status`, `devices` and `diag` in-process. The server never spawns them.

MCP stdio children are spawned from `src/common/mcp.rs` with a constructed
environment (secret and linker-hijack names stripped). Required per-server
versioned capabilities select explicit read/write roots, network denial or an
unrestricted grant, and strict containment or a process-group exception. Missing
or invalid capability declarations fail closed; authority changes require restart.
Filesystem confinement is the default. Linux probe failures never silently remove
network/filesystem protection. The confined default
is `linux-bwrap`; `linux-bwrap-fs` exists only after an explicit unrestricted network
grant. macOS uses `darwin-seatbelt`.

Strict Linux calls use `linux-systemd-bwrap`: a private lifeline connects the
harness to a transient systemd service, whose dedicated cgroup owns supervisor
and descendants before tool execution. The worker validates actual membership
and process/memory limits; non-delegated control files and bubblewrap mounts
prevent child migration. Service-main exit and its external runtime bound kill
the cgroup, including detached descendants. Strict mode on other hosts refuses.
An explicit `process_group` exception keeps filesystem/network confinement but
only kills the owned Unix group/direct child; runner death or detached children
can escape cleanup.

The harness home and its `.env`
are unreachable from confined MCP stdio children: command paths, cwd, and read/write
roots overlapping that home are refused (`MCP_HOME_REFUSED`). Actual backend,
probe result and declared capabilities are audited on `mcp_stdio_spawn`;
`MCP_HOME_REFUSED`, `MCP_SSRF_DENIED` and `MCP_TIMEOUT` audit as `mcp_refused` with
the error code. See `docs/MCP.md` and
`docs/PROCESS_LIFECYCLE.md` for residual limits.
Servers are operator-declared in `mcp.servers`; unknown names fail closed.
SSE URLs reuse DNS-pinned SSRF checks; loopback SSE is `mcp.sse_allow_loopback`
and ships false. Namespaced tools (`mcp:<server>:<tool>`) pass `tool_broker`
and require `confirm: true`. MCP stays off `/loop` ([loop runs](#a-detached-run-cannot-outlive-its-gates)). Owner-scoped
unpinning excludes generation and retains blobs and messages. `GET /api/mcp`
discloses declared server and tool names to authenticated accounts; declarations
are shared. Calls and refusals are audited (`mcp_stdio_spawn`,
`mcp_sse_call`, `mcp_refused`) without arguments or payloads. The mutation CSRF token
has the same single-operator scope: `src/server/mod.rs` mints one per process and
embeds it in the console page, which is served before login, so it is bound to no
account or session. SameSite=Strict session cookies and exact same-origin checks are
what stop cross-site use; the CSRF token provides no account isolation.

## Account, transport and request boundaries

Fresh configuration requires `auth.enabled: true` and `tls.enabled: true`;
existing explicit values are kept. Invalid auth/TLS switch types fail closed.
The optional harness key grants no authority; legacy key-required mode is
ignored. Forwarded requests are refused.

Every API request passes rate limiting, exact same-origin and direct loopback
checks. Operational reads and writes also need an enabled account and its
server-side role. Mutations need the CSRF header/token; only
status/static/login/setup-status are public, and none sets a password.
`auditor` reaches only local chat in its own sessions, prompt preview,
`/api/audit` and `/diag` (the capability table below); its chat and preview
withhold persona, memory, attachments, notes, skills, web tools, cloud,
loops and model choice, including earlier-role data;
`/api/status` names only the model.

The gate resolves each authenticated request to its matched route template
and looks the (method, template) pair up in `routes::ROUTE_CAPS`, the
exhaustive capability table covering every registered route; `common::authz`
maps each role to the capabilities it grants. An authenticated request whose
template or method is unlisted is denied by default: a new route has no role
access until the table names it. Roles are parsed once at the gate; unknown
stored roles fail closed. A body that arrives after the gate
rereads the session and role before use (`auth::SessionRecheck`). Handler-level role checks call
`common::authz` helpers (`grants_stored`, `is_role`); the invariant guard
rejects a new ad-hoc comparison until its PR pins it. Storing `auditor` upgrades schemas 1–2 to 3.
At open, retired `audit` (disabled) and `portal_auditor` become `auditor`,
revoking sessions and retaining each user ID until `auth.role_migrated` lands.
The first committed portal account change upgrades the store to schema 4. Older
binaries refuse it. Downgrade requires a pre-upgrade backup. A fresh
`admin` signs in with a one-time code in the owner-only `<home>/setup-code`
(never shipped or rendered); older `admin`/`admin` and pending-password
homes rotate to one at startup. Until replaced, any client (console, HTTP, CLI)
may only change the password, read whoami or log out, under shorter session
limits. Each `auth.session` timeout outside 60 s–30 days (NIST SP 800-63B-4's
longest single-factor reauthentication interval) refuses startup; expiry ends
a session, never an account's detached job or schedule. The replacement must differ from the code and revokes old sessions. The
last enabled administrator is protected.

SQLite is authoritative after transactional legacy migration; corrupt, empty or
missing initialized storage never recreates default credentials. Failed commits
never publish an in-memory account mutation. Private account identity scopes web
selection and structured memory (facts, governed proposals, and optional
episodes), sessions, detached jobs and schedule management. Unassigned legacy
sessions are quarantined until explicit admin adoption into the acting account,
which clears prior coding approval. Pinned notes/persona, model selection,
spend and agentic run records remain explicitly shared. Structured memory
owners are the authenticated `user_id`, `local` (`context_owner`, accounts
disabled) or `user_*` fixture labels. Canonical facts change only through
an explicit human confirm+reason path; proposals may suggest but never apply
themselves. Episode capture never writes facts. `structured_memory.enabled`,
`structured_memory.episode_capture`, `structured_memory.explicit_recall`,
`structured_memory.retrieval`, `structured_memory.auto_retrieval`,
`structured_memory.consolidation`, `structured_memory.auto_consolidation`,
`structured_memory.auto_suggest_chat`, and `structured_memory.auto_suggest_coding` are
independent literal-boolean gates (`flag_is_true`); slash overrides use
versioned explicit booleans and are administrator-only when accounts are enabled.
An explicit override `false` wins over config `true`; legacy override `false`
keeps its prior unset meaning. The store-opening gate remains config + restart only.
All nine ship true in fresh configuration; existing config files and explicit off
overrides remain authoritative. Fresh pinned-note inclusion comes from
`memory.enabled: true`; existing harness.json values remain unchanged. Capture off means no episode writes; recall off
means no selected-fact prompt injection; retrieval off means no FTS search or
force-include. Search returns candidates only; injection needs an explicit pick
(`selected_facts`, `/memory retrieve`, or the per-request `retrieve` flag) plus
an assembly-time owner/active/revision recheck, unless the separately gated
`auto_retrieval` path is on. FTS indexes facts only,
never episode summaries. Consolidation off means no manual summarizer call or
proposal write from selected episodes; on, the local model creates pending
proposals only.
`auto_consolidation` additionally requires consolidation (AND) and lets a
bounded idle worker enqueue the same runner; feature-off starts no worker.
Disabling stops new claims without corrupting in-flight work. Interactive
chat preempts only a running memory suggestion (bounded 5 s wait); any other
gate holder returns `CHAT_BUSY` naming it. The run persists with
`state=cancelled`, `error_class=preempted` and returns to the queue front unless
its chat was cleared; only that error class resumes, and an owner's cancel is
final. Completion suggestions require store+capture and a model/mode
pair in `structured_memory.suggestion_supported` (missing supports nothing), use
bounded current evidence for the initiating owner, and produce pending proposals
only. They never read shared archives or write human semantic summaries.
`/memory save <text> :: <reason>` is an explicit human-confirmed fact write, not
model authority.
`/memory on` remains pinned-note prompt inclusion
only and does not open capture, recall, retrieval, or consolidation. Recalled text is
untrusted background context and cannot authorize tools, coding, or network.
The structured SQLite file relies on owner-private mode, not encryption at
rest. Pinned `/memory` notes stay on
`memory/notes.json` and are not migrated. Session clear keeps derived episodes
unless the operator confirms `delete_derived_episodes`; that cascade still
preserves facts, proposals, and episodes referenced by pending proposals.

The HTTP/1 Host and HTTP/2 authority must be unambiguous loopback names. HTTPS
scheme comes from the actual listener, never forwarding headers. TLS generation
is atomic and private; certificates are reused and invalid/expired material fails
startup. Native readiness and webview trust bind to the exact certificate supplied
by the owned sidecar's private handshake. No global TLS bypass or root installation.
Cookies are Secure over HTTPS, HttpOnly and SameSite=Strict, including clearing.

Locked by `tests/auth_guards.rs`, `tests/secure_portal.rs`,
`tests/security_headers.rs`, `tests/diag_routes.rs`, transport/account units
and native trust checks.
See [migration and operation](docs/SECURE_RESEARCH.md).

## Public web evidence requires current content permission

Fresh homes enable web and seed only `https://www.google.com/*`.
Other reads need administrator permission or, on an administrator's own
turn, a listing from that turn's search (`web.search.result_reads`). `/web deny` removes the seed.
Empty allowlists refuse reads (`WEB_ALLOWLIST_EMPTY`). Only administrators
can confirm block-list mode (`/api/web/mode`, `confirm: true`), permitting
unblocked public URLs. Named groups always require matching allow rules.
Blocks override both modes across HTTP and HTTPS and match
target and pattern with unreserved escapes decoded, `;` parameters dropped,
`/` runs merged (RFC 3986 6.2.2.2; Tomcat, nginx defaults): `/priv%61te/`,
`/private;x/`, `//private/` stay covered; path case is kept. Private
addresses stay refused, with no exception for any search provider. Existing choices persist; absent/invalid legacy
`web_enabled` stays off. `tools/web_allowlist.json` is versioned and bounded by
restart-only `web.max_rules` (default 256); over-cap, malformed, missing,
unreadable or partially invalid policy refuses access.
Exact rules preserve scheme, host, port, path and query.
Only `*.host` and `/path/*` broaden scope. Path wildcards include queries. Encoded query data cannot
alter host/path, and encoded path separators, dots, spaces and `%` stay refused. Legacy rows authorize
only their stored fetch target, never old host aliases or implicit descendants.
Wildcard grants can send arbitrary query data to the allowed site: an accepted
single-operator residual that prompt framing does not prevent; exact URL grants
restrict queries. Injected extracts are bounded, fenced and labeled untrusted,
their instructions denied authority, which does not prove a model ignores them.

Each GET pins Reqwest to one validated `common::dns` lookup, refusing fallback,
mixed/special-use answers and over 32 addresses. Only `test-support` permits
fixture resolvers. TLS uses bundled roots. Proxies, automatic redirects,
retries, compression and reuse stay off. Headers, bodies and concurrency are bounded.
Restart-only `web.follow_permitted_redirects` (ships on) permits `web_fetch`
and direct `/web fetch` up to three HTTPS redirects (301/302/303/307/308).
Saved in-group allow rules, not search grants or block-list mode, cover every
URL and name destinations exactly. Each hop reloads policy, DNS/public-IP.
Loops, downgrades and ambiguous locations refuse. No grant,
validator or Firecrawl fallback transfers. Every GET shares one deadline
including queueing, DNS and extraction. Chat charges each attempt. Batches
pace and count each. Only the final page supplies evidence.
HTML parse/extract runs off async workers, stops on cancel/deadline, and keeps
its permit; `web.html_parser_handles` bounds parser state, and excess
complexity returns no partial evidence.

### Outbound TLS trust boundaries

Controlled public web, webhook and remote MCP clients share
`src/server/web_search.rs::pinned_client_builder`, using bundled Mozilla roots
exclusively (`tls_certs_only`, `webpki-root-certs`) without the OS verifier.

After their existing cloud authorization gates, `CloudChat` (`src/llm/cloud_chat.rs`)
and `CloudProposerClient` (`src/agentic/cloud_proposer.rs`) intentionally retain the
OS store and platform verifier (operator decision, 2026-12-07). Machine-installed or
MDM-installed roots can therefore affect provider certificate acceptance. On macOS,
certificate evaluation may cause OCSP, CRL, AIA or root-update requests outside
Reqwest's DNS pinning, proxy and redirect refusal, retry policy and request deadline,
exposing provider-certificate metadata. This is an accepted cloud-provider residual,
not a property of the controlled public web path.

Loopback model (`src/llm/openai_chat.rs`, `src/agentic/proposer.rs`,
`src/llm/ollama.rs`, `src/common/browser_host.rs`) and portal/sidecar
(`src/server/client.rs`, `desktop/src/backend.rs`) clients remain separate.

- Locked by: `tests/invariant_guard.rs::every_reqwest_builder_names_its_tls_verifier`
  (proves source classification, not OS verifier behavior), `tests/pinned_tls.rs`,
  `server::web_search::tests::bundled_roots_match_the_mozilla_certificate_set`.

The one exception is key-gated `web.firecrawl.enabled` (ships on), for exact reads
only, never discovery, crawl or search. After a pinned read gets a 403, 429 or
503, a near-empty script shell, a body over `web.response_bytes` (a PDF:
`web.pdf_response_bytes`) or a PDF local extraction refuses (the last two by
operator decision, 2026-11-10; nothing else escalates), the authorized URL,
rechecked just before sending, may go once to Firecrawl and so leaves the
machine, within twice `web.request_seconds` (at most 60 s) and a 10-page PDF
cap. Its answer must name that URL as final, keeps no links, carries
`via: firecrawl` and is capped by `web.firecrawl.max_per_hour`; a failure keeps
the original outcome.

Paid requests (Tavily, SerpAPI, Firecrawl) first reserve units in private
`tools/web_units.sqlite` against restart-only daily ceilings (#772 D10), one
transaction across processes; units return only if nothing was sent. An unusable
ledger refuses (`WEB_UNITS_UNAVAILABLE`); a spent search ceiling falls through.

Web enablement and URL policy are rechecked after permit, DNS and pacing
waits, before dispatch, storage and delivery; disabling web refuses later
sends and discards responses there (`WEB_DISABLED`). Revoked or
unproven saved evidence, old shared plain-text context included, is inaccessible;
revocation cannot erase historical chat or text already sent to a model. No
atomicity against external file edits between a check and an OS operation is claimed.

A chat `web_fetch` URL that only a `/*` or `*.` rule, or denylist mode, permits, that no
search in the turn or its `/loop` run listed and the turn's message or goal did not name, is composed (#901): an
administrator's streaming console turn pauses for Approve or Decline
(`/api/chat/fetch-confirm`; owner-bound, one answer, 120 s) and rechecks web and policy
before reading; `/loop`, JSON and other-role turns refuse it (`WEB_FETCH_COMPOSED`).
Audit lines name its origin only; a turn that ends mid-wait logs `abandoned`. `web.fetch_provenance: false` turns this off.

Chat exposes only two read-only model tools while web is enabled: configured-provider
search and permitted URL fetch. The dispatcher bounds calls, tokens, time and
arguments and rechecks current account/URL permissions before reads and evidence
delivery. A turn that already holds a notes-corpus read (a `source=notes_corpus` note section, not an omission line) does not offer or run `web_search` or its `search_web`/`websearch` aliases unless that user message asks for outside, web, or internet sources. `web.chat_tool_calls` (default 30, range 1–30) remains the tool-round ceiling. Every hop writes up to the chat token ceiling at the configured temperature, since the model may answer on a hop that offers tools instead of calling one. When a hop that offers no tools returns no text after web activity, the harness asks once more in that turn with a note that no tools remain: no tool is offered, no call is spent, the usage is counted and the note is never stored. If that is empty too, the harness writes a reply listing what the web calls did and, when something had succeeded, marks the turn `WEB_FINAL_EMPTY`, which a `/loop` counts toward `loop.max_failures`. It cannot mutate policy, credentials, accounts or repositories, including
local `/loop` turns. Search-provider snippets are listings, not fetched
linked pages; each content fetch still requires its own URL permission.
Restart-only `web.search.result_reads.enabled` (ships true; operator decision,
2026-11-12) is the one exception: an administrator's chat or `/loop` web turn may read the exact
URLs its own search listings returned, as listed, for that turn or that loop run
only, at most `max_urls` (default 100) held. The one derived URL: with `result_reads.arxiv_pdf` (a `flag_is_true` gate; ships true, operator decision 2026-11-14, #883), a listed `https://arxiv.org/abs/<id>` also grants exactly `https://arxiv.org/pdf/<id>` (same host and identifier, no query or fragment), counted in `max_urls`. Only `admin` (operator decision, 2026-11-12, after review): that role keeps the URL policy and could add the same rule, so a listing grants nothing the account lacks. `operator` turns stay bound by the policy, and `/api/web` reports the setting off to them. A home without accounts has one local user, who owns the policy file and is treated as its administrator. A server-run loop reloads the account before each turn, so a demoted account loses the grant on its next turn and evidence read under it no longer restores. Literal `false` keeps reads to the URL policy alone. Like the two self-knowledge switches, this one is not a `flag_is_true` gate: a home whose config lacks the key reads it as on (operator decision, 2026-11-12), so an existing home gains these reads at its next start without an edit, a literal boolean is used as written, and any other value fails boot. `common::config::MISSING_MEANS_ON` lists every such key; the guard requires each to be read through `flag_missing_on` and no other key to use it. The grant lives in memory on that
turn's policy snapshot and is never written to `tools/web_allowlist.json`. Blocked
rules, private addresses, refused redirects and an empty allowlist still refuse;
each such read is audited as `web_result_read`. Model output still grants
nothing: the model only chooses among URLs a provider returned. Listings are text
an outside party can influence, so while this is on the URL policy does not bound what an administrator's searching turn reads: that account's unattended `/loop` in web mode `all` can read whatever its searches return. Blocked rules and web mode `fetch` narrow it. A
restart-only `web.search.provider` picks the backend: `auto` follows the saved keys
(operator decision, 2026-11-10): an active Tavily key selects Tavily, else a configured
SerpAPI key selects the fixed Google-results API transport, else public Google; with both
keys Tavily wins, so saving a Tavily key sends queries to its fixed endpoint.
`google-public`, `serpapi` or `tavily` force one;
the removed `searxng` provider and a non-empty `web.search.searxng_url` fail boot by
name. Fallback hops follow tavily → serpapi → google-public (both hops ship on; SerpAPI by operator decision, 2026-11-22) within one deadline and search slot; they are audited
with the provider that answered. A hop moves on only when it cannot answer: an unusable provider or a spent SerpAPI or Tavily quota (the next hop costs less or nothing). A rejected or missing key, a refused query and a clean zero-result answer never fall through. Keyed listings (SerpAPI, Tavily) require enabled web and current
account authority, independently of page URL grants; public Google and linked-page
fetches retain URL policy checks. Tavily requests pin `include_answer`,
`include_raw_content` and `include_images` off and retain bounded listing fields,
so no provider-written answer or page body enters a listing. Saved SerpAPI and Tavily
keys apply on the next search; explicit environment values retain precedence. Both providers
recheck their effective key after DNS and before sending. Challenges and provider failures never become
fabricated results. A provider refusal starts a bounded cooldown: a public Google
challenge or block (an answer, not a failed connection), or a SerpAPI or Tavily quota refusal, pauses
that provider in memory and later searches answer `WEB_SEARCH_COOLDOWN` before any request; a
rejected key, transport failure (including an interrupted body) or timeout never pauses. Keys remain server-side, go only to their own provider's fixed endpoint and never enter model context.

Content permission grants no account or provider-configuration authority, and
none of these substitutes for coding/write/publication gates. Page text is
data, never a tool command. A reply renders as text, so a Markdown image or
`<img>` that page text asked for fetches nothing; the console CSP refuses
cross-origin images and connections even for markup past the renderer, and the
preview frame's CSP refuses every connection.

- Locked by: `server::web_policy::tests`, `server::web_search::tests`,
  `server::web_provider::tests`, `tests/web_research.rs`, `tests/web_phase2_redteam.rs`, `tests/chat_web.rs`,
  the web section of `tests/panels.rs` and `scripts/chat-browser-acceptance.mjs`
  (reply, inserted markup and preview against a collector, under the CSPs read from `console.rs`).

Goal evidence of server runs and browser `/loop`s holds bounded references, not
page bodies. A browser loop's binds account, sign-in, session, loop and goal,
without search grants. Reuse requires current account/URL authority, matching cache hashes and acceptable age;
quote validation proves provenance, not logical support. No evidence is promoted
to private memory. Ending a run, stopping chat or signing out clears them.


## The browser never supplies a command

`POST /api/agent/run` carries check profile NAMES; `src/server/agent_policy.rs`
maps them to fixed argv. Free-text values cross the shim as `--opt=value`
single elements or temp files, never as separate argv tokens.
Console run, job and schedule budgets carry a digest of the startup local planner model, endpoint, provider,
timeout, output limit and reasoning setting. The child checks its loaded config
before repository work; a mismatch exits 3 and requires server restart. Reloadable
web limits do not change that identity; I6 remains a child-process boundary.

- Locked by: `tests/shim_and_agent_routes.rs` (hostile-argv matrix, run_id
  `\A[0-9a-f]{32}\z` fullmatch, branch namespace, `confirm` never defaulted).

## Every write to a repository is gated

Repository mutation boundaries (proposal apply, approval commit, push) and
PR execution reload `config.yaml` and require `agentic.enabled`, write mode,
`writes_enabled`, `deepagent_github.enabled`, `allow_git_write_tools`, a visibly
nonblank human reason (white space and format controls alone are blank), and
explicit confirmation. The emergency disable switch is AND-ed
with `EXECUTION_ENABLED`; it cannot arm writes. Missing/invalid config refuses.
A changed repository, workspace root, protected scope, scanner setting or budget,
or a disabled cloud provider, requires a new invocation; no stale snapshot continues.

Run confirmation authorizes isolated candidate edits only. Approval verifies the
manifest and commits locally with fresh reason/confirmation. Push and draft PR
publication each require separate actions and fresh intent; combined
`real-repo-run-decide --push/--publish` is refused. Default master, deepagent, and clone-write
flags remain false (mode/write-enabled defaults alone cannot arm writes).
Master-disabled CLI calls banner and exit 0, except two intent refusals that
precede the master gate and exit 4: that combined decide, and
`real-repo-run-publish` without `--confirm`. Mutation-boundary denials exit 4;
invalid or missing config exits 3.

Read-only diff/status do not require write enablement. Git optional index refresh,
fsmonitor, external diff and textconv are disabled for inspection. Reject/discard
remain available with writes disabled while the master layer is enabled.

The kill switch is read from the environment inherited at process creation:
exporting it in another shell changes nothing until restart, while revoking YAML
write policy blocks later mutation boundaries in a running child. Neither
interrupts a running Git command or check, and no atomicity between an external
policy edit and a syscall is claimed.

- Locked by: `tests/write_policy.rs`, `tests/real_repo_loop.rs`, and
  `tests/invariant_guard.rs::shipped_config_enforces_accounts_tls_and_keeps_execution_gates_closed`.

## The clone jail

Writes: `canonical_repo_relative_path` (the read rule, so the review diff can
read back every written path) -> per-segment `.git` name-equivalence refusal
(trailing dot/space, NTFS `git~1`, HFS-ignored codepoints, case folding) ->
resolve (dangling-leaf aware) -> containment -> landed-path vs the real
`.git` dir -> report the LANDED path (so a symlink onto a protected file is
judged by where it lands). Reads: after `canonical_repo_relative_path`
succeeds, refuse if any path segment is `.git` name-equivalent (same
`is_dotgit_name` helper as writes), then resolve inside a `cap_std::fs::Dir`
capability held open on the clone: each path component is opened relative to
the previous one (`openat` semantics), so a symlink pointing outside the clone
fails to resolve rather than being followed; the leaf is additionally opened
with `O_NOFOLLOW` (unix). 256 000-byte cap, UTF-8 required.

- Locked by: `tests/agentic_foundations.rs::apply_proposal_refuses_jail_escapes_and_oversize_content`
  (the loop's only file write), `workspace_reads_and_inspection_stay_inside_the_clone`,
  `read_jail_refuses_symlink_escapes_without_following_the_leaf`,
  `read_jail_refuses_dotgit_metadata`.
- Capability-relative opens stay inside the clone; checked parents and leaves
  refuse replacement symlinks on Unix without ambient-path reopening.

Clone jail ≠ secrets. After a selector canonicalizes inside the jail, local
planner `=== READ ===` requests and operator `--read-file` values are refused
when the final path segment matches `agentic.deepagent_github.denied_read_basenames`
(name-equivalence folded; audit `agentic_real_repo_read_request_refused` /
`sensitive_basename`). Cloud proposers still refuse every model-requested read
(`cloud_proposer`). The deny-list is not a secret scanner: secrets can have
any name, and hiding a basename does not remediate repository history.

- Locked by: `src/agentic/real_repo_loop.rs` (`denied_read_basename`,
  `apply_model_read_request`) and `tests/real_repo_loop.rs`.

Local repository retrieval (ships on) reuses these clone reads and basename
refusals. `agentic.deepagent_github.retrieval.enabled` must be literal true;
cloud proposers cannot expand their declared read set through retrieval.
A bounded Git inventory feeds a per-step Tantivy RAM index; ignored untracked
files, metadata aliases, unsafe selectors, binaries, oversized files and
injection-scanner hits are omitted. It never shares the public web index.
Opened file descriptors must be regular files, and reads remain bounded even
if a file grows after its metadata check. Each retrieved excerpt is re-read,
bound to the indexed full-file SHA-256, scanned again and charged against
existing read limits plus its configured UTF-8-byte token reservation.
A changed hash omits that hit. Each iteration rebuilds from current content,
prior edits included. Explicit selections keep priority. Run/audit traces contain path, line selection, hash and counts,
not query or source bytes. Existing exact-edit, check and approval gates apply.

- Locked by: `src/agentic/repo_retrieval.rs`, `src/agentic/edits.rs`,
  `tests/real_repo_loop.rs` and the clone-jail regression suite.

## Nothing lands before it is judged

Every proposed file is injection-scanned and code-shape-scanned, scope-checked
against `protected_write_paths` (name-equivalence folded), and budget-checked
BEFORE candidate content is changed. Whole-proposal preflight precedes staging;
application failures roll back installed replacements, and failed rollback is
fatal/quarantined with recovery backups retained. This is neither crash-atomic nor
a compare-and-swap against concurrent writers. A run that matches the
base is rejected even if its checks pass. A file not shown in full through declared, retrieved or run-created context is refused for
whole-file replacement. Exact
edits require a fresh full-file hash and unique original text in the displayed
excerpt. Every attempt takes new snapshots; earlier writes grant no exemption.
Verification runs only inside a
hard sandbox (Seatbelt / bubblewrap or `unshare --net`); no backend
means exit 3.

- Locked by: `tests/real_repo_loop.rs`, `tests/exact_edits.rs`, workspace transaction tests,
  `tests/agentic_foundations.rs::sandbox_*`.

### Native macOS Cargo boundary

Cargo sources are prepared explicitly against a Cargo.lock digest before model
execution. Verification uses the selected installed toolchain, vendored sources,
`--frozen`, an empty Cargo home, and fresh build/temp directories. Seatbelt uses
deny-default with explicit grants for process execution/forking, same-sandbox
signals/process inspection, metadata/sysctl reads, and file data/executable maps
within candidate, prepared inputs, OS/SDK/runtime roots, and scratch. Mach lookup,
Apple Events and LaunchServices are denied. Verification has no network grant;
only owned scratch is writable. Candidate source, `.git` and shared caches stay
read-only. Checks must use the provided temporary directory. MCP shares this
profile with its explicitly declared write roots and optional unrestricted network.

Metadata discovery remains allowed. Seatbelt is no memory/disk quota, and process
groups do not contain every escaped descendant.
Linux prefers bubblewrap with an allowlisted read-only filesystem, writable
scratch, tmpfs `/tmp`, and `--unshare-net`. Binding the host root (`--ro-bind / /`)
is forbidden because it exposes SSH keys and any plaintext key file. When
`bwrap` is missing or its probe fails, verification refuses with
`HARD_SANDBOX_UNAVAILABLE` (exit 3) naming `agentic.sandbox.allow_linux_netns_fallback`,
which ships false (#782). Only literal `true` selects `unshare --net`
(`name()` is `linux-netns`): network isolation without filesystem confinement. Filesystem Unix sockets remain reachable, including
user-service-manager, D-Bus/Secret Service and SSH-agent sockets; network namespaces
do not remove that local-service authority. That opt-in is explicit in the backend name, a
stderr warning naming the key (shim `stderr`), agentic `status`, the self-test line, and
the audit `sandbox` field. `/api/status` does not report the backend. Both missing is
`HARD_SANDBOX_UNAVAILABLE` (exit 3). Each compiling Cargo configuration must first
build an empty crate (30 s shared), linked where needed, or refuse. SIGKILL with live grandchildren remains unverified.
Preparation: `docs/CODING_PIPELINE.md#offline-cargo-verification`.

- Locked by: `tests/macos_cargo.rs` (no sandbox capability skip),
  `tests/linux_bwrap.rs`, `tests/exact_edits.rs`,
  `src/agentic/executor/sandbox.rs::prefer_linux_sandbox_falls_back_only_when_opted_in_then_fails_closed`,
  `tests/invariant_guard.rs` (ships false).

## Approval is bound to what was reviewed

`pending_decision` records carry an acceptance digest (`run_id + base HEAD +
path -> sha256 + file mode`). `real-repo-run-status` renders every path approve
would commit: tracked edits as a `--text` diff (a `-diff` or `binary` attribute
cannot collapse them), every other changed path by full content whatever
`.gitignore` says, and the diff as unavailable when a path cannot be read; the
console withholds approve on that text. Each redacted span carries a per-value
HMAC tag (`[REDACTED_IP#…]`), so a hidden change shows; read values in the clone. Approval rechecks live files and a disposable copy,
then builds an exact tree in a private Git index. An existing index lock refuses
approval unless it is the run's own, left by a killed approve and reclaimed
under its lease. A retry adopts a branch only when its parent, tree,
message and identity match the acceptance; an installed index must match that
tree. The lock holds until the new index is installed.
Unrelated staged content refuses approval, never incorporated or erased.

The shared agentic Git boundary disables ambient Git configuration, executable
extensions, replacement objects and automatic maintenance. Unsupported local
configuration, graft/attribute/alternate metadata and content-transforming
attributes (including the legacy `crlf`) refuse the operation. Off Unix, where
file modes cannot be read, approving a path that is executable or a symbolic
link in the base refuses rather than committing it as `100644`. Inspection shares
it; no server or shim imports it.

Runs retain their origin from candidate creation and the exact approved commit.
Push checks those pins, refuses a local branch head that differs from the approved
commit, and uses an object-ID refspec; publication checks the remote branch and
targets the branch the clone checked out (its recorded `origin/HEAD`), never a
fixed name.
HTTPS credentials use identity-checked `gh`, ambient Git helpers, hooks and prompts
disabled and `child_env` gh opt-outs forced.
Accepted SSH origins can use the operator's SSH configuration and keys.
Current policy and separate reason/confirmation remain required;
older records without these need a new reviewed run. No transaction
against hostile filesystem races or later remote changes is claimed
([limits](docs/CODING_PIPELINE.md#git-approval-and-publication)).

- Locked by: `tests/git_approval.rs`, `tests/write_policy.rs`,
  `tests/real_repo_loop.rs::loop_iterates_on_feedback_then_accepts_and_finalizes`,
  `tests/agentic_foundations.rs::manifest_digest_binds_files_and_head`,
  `tests/agentic_foundations.rs::pending_diff_covers_ignored_new_files_and_attribute_hidden_edits`.

## Secrets never reach a response or a log line

Audit records are redacted recursively (emails, IPs, checked financial numbers, secret shapes, startup-loaded key values);
model error bodies are never echoed; `AppConfig`/MCP Debug output omits raw
secrets and local-backend Debug/Serialize omit API keys. `/api/keys` returns presence and a masked
tail only; the tool broker logs an argv digest, never argv; validation errors
substitute `(unexpected field)` for a caller-supplied key. A `query` field is
stored as a SHA-256 hash or, with `logging.audit_fields.include_query_hash:
false`, omitted; never raw. `logging.audit_file` stays home-relative: absolute,
`..` and root- or prefix-component paths fall back to `logs/audit.jsonl`.

One ordered server writer drains `logging.audit_queue_lines` (4096,
0 inline). Full queues refuse immediately. Refusals update
`<audit file>.gaps` (0600), reloaded as `audit_gap` on
`/api/{status,diag}`. Crashes can lose accepted lines silently. A disconnect drops
neither `portal.request` (null `status`) nor saved changes' events.
Sign-in, keys, adoption and account create/delete/role/disable/enable require
admission (else `AUDIT_NOT_RECORDED`). Those five require
`<event>_requested` before mutation, then best-effort `<event>` or
`<event>_failed`. They and password changes/resets (best-effort JSONL) commit a
`change_id` receipt atomically in `auth.sqlite3` (latest 4096): actor/target
IDs, timestamp, action, role/disabled transitions, no credentials.
Only committed changes clear staged diagnostics. Flush waits ≤10 s
before agentic spawn (timeout permits spawn),
`GET /api/{audit,diag/read}`, Ctrl-C/SIGTERM and desktop shutdown.

- Locked by: `tests/common_layer.rs`, `tests/panels.rs`, `tests/chat_and_sessions.rs`,
  `src/common/audit.rs` units,
  `tests/auth_guards.rs::a_request_whose_client_left_keeps_its_line_in_the_trail`,
  `tests/invariant_guard.rs::a_saved_change_is_audited_where_it_is_saved`,
  `tests/diag_routes.rs::an_account_change_sqlite_refuses_writes_no_completion_and_keeps_the_excerpt`,
  `tests/shim_and_agent_routes.rs::an_agentic_child_starts_after_the_audit_line_that_authorized_it`,
  `tests/secure_portal.rs::ctrl_c_and_sigterm_stop_serve_after_its_queued_audit_lines_land`.

## Telemetry and unreviewed dependencies stay out

`deny.toml` and `desktop/deny.toml` ban push-telemetry and crash-reporting crates
(OpenTelemetry, Sentry and similar) by exact name; the lists match. CI runs
`cargo deny check` with `unsound = "all"` on the root, `desktop/` and
`tests/fixtures/cargo-sandbox` lockfiles (fixture: no licenses); each advisory
ignore carries a removal condition. Workflow actions are SHA-pinned and
zizmor-linted; Rust pins: 1.89 backend, 1.90 desktop.

- Locked by: `tests/invariant_guard.rs::deny_lists_ban_the_same_telemetry_crates`,
  `.github/workflows/{ci,dependency-advisories,desktop,desktop-check}.yml`.

## Provider keys live in the OS credential store

Managed keys (`GROK_API_KEY`, `ANTHROPIC_API_KEY`, `DEEPAGENT_API_KEY`,
`SERPAPI_API_KEY`, `TAVILY_API_KEY`, `FIRECRAWL_API_KEY`, `GH_TOKEN`, `CGAGENTHARNESS_API_KEY`, and
`CGAGENTHARNESS_WEBHOOK_TOKEN`) use macOS Keychain or Linux Secret Service.
Inherited environment values, including empty, win.
Legacy home `.env` migration removes only store-verified assignments;
unknown/failed lines stay. Failures warn without values and leave keys unloaded.
Settings save/clear use the store and fail closed when unavailable. Each
change is read back (`update_verified`); a failed read-back restores and
re-verifies every prior value in reverse order, or reports `CleanupFailed`,
never success.
`security.allow_plaintext_key_file` ships false; only literal boolean `true`
permits managed keys in `.env`; quoted `"true"` is off. Unix requires owner uid, 0600
access and one link. Failures preserve destinations. Services
include canonical home; targets select a macOS domain, not a namespace. `..`
path components are refused before open; undecodable entries fail. Values never enter argv, logs or diagnostics; `/api` shows presence
and masked tails only.
Account passwords stay scrypt-hashed in `auth.sqlite3`. Startup loads keys into
the harness environment. Git/`gh` children receive an allowlist without provider
keys. Shim children receive a separate allowlist; only `real-repo-run` receives
`DEEPAGENT_API_KEY` for its local planner. Sandboxed checks receive a scrubbed
environment.

Local primary/fallback API keys, MCP environment values and the complete MCP
SSE URL accept whole-value `env:NAME` references. Resolution occurs once at
startup after managed keys load; raw YAML remains unchanged. Missing/invalid
references fail closed when resolved; no interpolation or recursive expansion
occurs. Changes need restart. MCP strips blocked destination environment names
and rejects references to reserved source names, including in SSE URLs.

- Locked by: `common::credential_store::tests`, `server::env_keys::tests`,
  `server::slash::tests::api_set_never_echoes_the_credential`,
  `tests/panels.rs`, `tests/child_env.rs`,
  `tests/invariant_guard.rs::shipped_config_enforces_accounts_tls_and_keeps_execution_gates_closed`.

## A detached run cannot outlive its gates

`POST /api/agent/jobs` runs the identical validated request as
`POST /api/agent/run` in a tokio task, but the run gate and (when the local
model is also the planner) the chat gate are held by the TASK via
`GateGuard`'s `Drop`, not by the HTTP request. A closed tab or dead client
cannot strand the gate: cancelling
(`POST /api/agent/jobs/{job_id}/cancel`) aborts the task, dropping guards and
child (`kill_on_drop`). A job's terminal state is set exactly once
(`JobStore::finish` is a no-op after cancellation), so a slow child cannot
resurrect a job the operator killed. The job file
(`data/agentic/console-jobs.json`), like the schedule store, needs a real 0700
parent and a regular, unlinked file read `O_NOFOLLOW|O_NONBLOCK` under 16 MiB;
a link or FIFO stops startup (`job_file_refuses_symlink_and_fifo`).

- Locked by: `tests/shim_and_agent_routes.rs::cancelling_a_running_job_aborts_it_and_a_finish_after_cancel_does_not_resurrect_it`,
  `::a_job_holds_the_run_gate_so_a_concurrent_sync_run_is_busy`,
  `src/server/agent_jobs.rs` unit tests.

`POST /api/web/research/jobs` runs `POST /api/web/research`'s run the same way.
Its task takes the research lease, the search gate (for discovery only) and the generation gate, and
the route answers 202 only once they are held, so validation, policy and busy
refusals stay synchronous. `POST /api/web/research/cancel` reaches it through the
owner's lease. Jobs are owner-bound (another account's read is
`WEB_JOB_NOT_FOUND`), memory-only (at most eight; finished ones
evicted oldest first); a restart ends them. Every read
of a finished job reloads current account and URL policy, as the synchronous route
does before delivery; a revoked or unproven source withholds the passages and the
answer (`WEB_POLICY_CHANGED`). On macOS the run holds an idle-sleep assertion until
it ends; lid-close and manual sleep still apply.

- Locked by: `tests/web_research.rs::a_detached_research_job_outlives_its_request_and_refuses_like_the_route`,
  `src/server/web_research.rs` and `src/common/process.rs` unit tests.

`POST /api/browser/jobs` runs `POST /api/browser/run`'s checked request the same
way (macOS and Linux). Both start from one `prepare`, so refusals stay synchronous;
202 means the job's task holds the generation gate, the task file and the child.
Jobs are administrator-only, owner-bound (`BROWSER_JOB_NOT_FOUND`), memory-only (at
most eight) and ended by a restart. Cancel sends one `cancel` line: the child stops
before its next model turn, keeping its report, or ten seconds
later is killed with its tree. A closed stdin is a cancel. A change to the asking account kills
the child and withholds its report (`AUTH_REQUIRED`). The terminal state is set once; every read of
a stored report rechecks the block list.

An administrator can let one held request of their own job be sent (takeover,
#995), behind literal `browser.takeover.enabled` (ships `true`; restart-only).
Only a non-`read_only` job asks; `/api/browser/run` holds writes. The CDP gate pauses the operator's request; the job
reads `waiting`, showing method, whole URL, content type, size, body SHA-256 and
a text preview for at most `browser.takeover.wait_sec`.
`POST /api/browser/jobs/{job_id}/approve` needs that request's id and hash,
`confirm: true` and a `reason` (no defaults); it rechecks both gates, the block
list for that URL and origin, and that the request still waits, then passes the
verdict on once. The CDP gate releases only that paused request, with its reviewed
method, URL and SHA-256, after rechecking the block list. A no, a late
answer, cancel, a navigate away, a request Chrome cancelled, one while another waits, or an unreadable body
is held; only a request sent mid-action, or one form posted within 5s of
a click or Enter, is asked. Each decision
writes one `browser.approval` audit line (never path or body).

- Locked by: `browser takeover` (by what its loopback server received),
  `src/server/browser_jobs.rs` (verdict binding), `src/shim/mod.rs` and
  `src/common/process.rs` unit tests;
  `tests/secure_portal.rs::https_bootstrap_roles_revocation_and_private_web_context`.

`/loop` requires a goal, uses the loop rate limit and refuses cloud
(`CLOUD_CHAT_LOOP`). It reuses owned attachments and permitted web tools.
Modes `off`/`fetch`/`all` restrict tools without granting URLs. Restart-only
`web.goal_web_default` ships `all`; `fetch` or `off` withholds unattended search.
The console can take its last prompt as the goal. Turns resume after compaction.

`POST /api/loop/start` outlives the tab. The session stores `Loop turn N of M.`
Each `chat_inner` turn (`loop_turn: true`) re-reads the owner. Deletion, disable,
pending password or loss of operator/admin access fails the run. Role or password
changes mid-turn withhold replies. `auditor` cannot start one. Start, stop,
status and events are owner-bound (`LOOP_RUN_NOT_FOUND` for foreign runs). A session holds one run (`LOOP_IN_FLIGHT`).
Runs end on stop, goal changes (`LOOP_GOAL_CHANGED`), `loop.max_turns`,
`loop.max_total_completion_tokens`, `loop.max_failures` consecutive failed turns or
web rounds, unverified `GOAL_DONE`, a near-repeat or persistent web refusal.
A busy-model wait is stoppable and lasts at most two hours, without a failure.
A `LOOP_RATE_LIMIT` refusal is waited out the same way (at most ten minutes,
else the run fails with that code). A failed turn retries after the cooldown
doubled per consecutive failure, at most five minutes. A model-server outage
(connection refused or reset, HTTP 502–504, on chat or Ollama's `/api/show`
check) keeps retrying past `loop.max_failures` until its streak spans two
minutes, unless the cooldown is zero; timeouts and bad replies count as before.
`/loop stop` ends the
turn in flight through the run's own token, never another turn's lease, and
is not a failure. An abort names the last failing code.
The budgets ship 200 turns and 200,000 completion tokens (#675). Zero means
unlimited; a missing key uses the shipped value (#1225). With both unlimited, startup and transitions into unbounded
warn and audit `loop_budgets_unlimited`; unchanged or finite reloads do not.
`/api/status.loop.unbounded` is authoritative (audit is best effort); console
`/status` and `/loop` preflight only warn.
`loop_run_started.unbounded` describes the effective per-run caps. Reaching a
configured `web.run_limits` cap schedules one final server-run turn with web
tools withdrawn and only still-authorized evidence restored. Its reason names
the spent web limit. Turn/token caps, cancellation and authority still apply.
Runs live in process memory: a restart ends them, and the next
start rewrites a `loops/<run_id>.json` record left `running` to `failed`. Audits hold start and
finish metadata, never replies.

- Locked by: `tests/loop_runner.rs` (`runs_are_owner_bound_and_end_when_the_account_is_disabled`,
  `a_rate_limited_loop_turn_waits_out_the_window_and_is_not_a_failure`, `stopping_a_run_ends_its_turn_in_flight`,
  `loop_start_validates_goal_config_and_run_ids`, `unlimited_turns_do_not_stop_at_five`,
  `unbounded_startup_status_and_run_audit_use_effective_limits`,
  `unbounded_reload_warns_only_on_transition_and_preserves_config`),
  `config_reload::tests::loop_unbounded_requires_both_budgets_to_be_zero`,
  `scripts/test-loop-continuation.mjs`, `scripts/chat-browser-acceptance.mjs`,
  `src/server/loop_runner.rs` units.

## Local chat compaction preserves goal and the first user turn

The initial estimator is UTF-8 `bytes.div_ceil(4)`, not a tokenizer.
Successful local exchanges persist an observed/estimated prompt-token ratio
with the session, scoped to model and backend URL: it starts at 1, stays within
1–3, rises immediately and decays by a half-weight EMA. Missing, zero or non-integer prompt usage leaves calibration unchanged. Web turns calibrate on the first model call's usage, never their aggregate, against an estimate that counts the evidence a `/loop` turn restores ahead of that call;
summary and cloud usage never train it. An `auto_tune`-verified window above 32768
scales the compaction trigger up in proportion, within `chat.compact_max_prefill_sec`
of measured prefill, unless `chat.compact_follow_window` is false.
`auto_tune` lowers configured budgets only for a window below 32768; at or above
it the configured values stand inside that window's caps, and a tuned loop turn
never writes more than the chat reply cap.
Chat, tool rounds and research retain whether their limits used tuning. Each late
model call rechecks the live window even after tuning is cleared; limits that no
longer fit are refused before dispatch.
The send window is stored prompt history (user and assistant turns, persist
cap `MAX_MESSAGES`); no 20-turn or 8000-char clip; compaction owns overflow.
The effective trigger is
`max(chat.compact_prompt_tokens, max_tokens + 4096 +
calibrated_tool_definition_tokens)`, capped at 30000 (scaled to an `auto_tune`-verified
window); that cap, floored with `compaction::reply_reservation` in place of
`max_tokens`, is the hard limit a compacting turn may still send. Web-enabled chat tightens both
toward `web.total_tokens - minimal tool result` (the projection carries the reservation and definitions, so every admitted
prompt fits a round)
and never below their floors; the web dispatcher charges each call's prompt once,
offers tools only while the prompt, definitions, a minimal result and one reply
fit, runs a batch only when each result's minimum fits, cuts a result to the
room left, and returns a failed read to the model as its result (a batch that
fails entirely ends the tool rounds: the model answers without web evidence
it does not have, and each failure stays an `ok: false` event). A web turn's
deadline adds a measured tool-round allowance, at most doubling the chat timeout.
Startup and reload warn below 4096 remaining input tokens. Ollama with explicit `reasoning_effort: "none"` reserves the reply ceiling
once; anything else reserves it twice in validation, the hard limit and dispatch
(the trigger counts one reply on every backend; exceeding the hard limit also compacts),
and startup caps both reply settings ([CONSOLE.md](docs/CONSOLE.md#local-history-compaction)).
The incoming user paste is never compacted. One local-model call
(`compaction.summary_max_tokens`, seed/fallback 1500/1500, clamped 128–2048, sent as its
reservation) summarizes within 24000 characters and the calibrated budget: goal
and first message read-only, the prior `[session-compacted]`
summary intact, then the newest middle turns clipped to
an equal share of that budget (800 to 4000 characters each, head and tail kept),
gaps marked. Ungrounded identifiers (whole-token match) become `[unverified]`;
absence claims and corrections quoting no user turn (unmarked verbatim bullets
count, stored quoted; quotes under 8 characters match whole turns) are dropped,
unmatched quotes unquoted. Harness-copied user turns follow as JSON lines, newest
first within `2 × summary_max_tokens` bytes. The tail is whole exchanges
within `chat.compact_keep_messages` and `chat.compact_tail_percent` of the
trigger, at least one; the summary goes as a user-role note ranked below
exact messages, copied turns included, as records, not requests.
A failed, empty, cut-off, timed-out or aborted summary leaves the session
unrewritten. An unusable one (empty, cut off, prior summaries too big), or a middle
under twice the summary's cost, sends the turn uncompacted within the hard
limit (audit `chat_compaction_skipped`); other failures refuse it. A new
message alone must fit the trigger; a compacted prompt above the hard limit is
refused. Otherwise the summary persists atomically with the next successful exchange,
with calibration, via `write_json_atomic_mode` at `0o600`. The system prompt is
composed each turn, never stored in `messages`; `Session.goal` and the first
user message are preserved, even at `MAX_MESSAGES`. A local chat turn's
per-message sections (earlier web reads, memory facts, manual and attachment
excerpts, a staged `/diag` excerpt) are fenced ahead of the new message
(`prompts::with_turn_context`), counted with it and never stored, so a changed
excerpt leaves the prompt before the last exchange unchanged; `/loop` turns keep
them in the system prompt. The audits `chat_session_compacted`, `chat_compaction_skipped`, `chat_prompt_too_large`
(projected sizes) and `chat_busy` store no bodies.

- Locked by: `src/server/compaction.rs`,
  `src/server/sessions.rs::record_exchange_inner`,
  `src/server/routes/core.rs::prompt_history`,
  `tests/chat_and_sessions.rs::minimum_compaction_threshold_still_allows_an_ordinary_turn`,
  `tests/chat_and_sessions.rs::compaction_is_persisted_only_with_a_successful_exchange`,
  `tests/chat_and_sessions.rs::observed_cjk_usage_compacts_repeatedly_and_persists_only_successful_calibration`,
  `tests/chat_and_sessions.rs::reasoning_and_compatible_backends_enforce_the_effective_reply_reservation`,
  `tests/chat_and_sessions.rs::web_chat_charges_the_reply_reservation_once_against_the_web_budget`,
  `tests/chat_web.rs::web_chat_tool_rounds_stay_inside_the_web_token_budget`,
  `tests/chat_and_sessions.rs::irreducible_prompt_is_rejected_without_rewriting_the_session`,
  `tests/chat_and_sessions.rs::cancel_aborts_the_in_flight_turn_and_releases_the_gate`,
  `tests/chat_and_sessions.rs::a_long_normal_session_compacts_instead_of_clipping_at_8000_chars`,
  `src/server/compaction.rs::projection_uses_next_prompt_not_lifetime_tally`,
  `src/server/compaction.rs::the_sent_history_alternates_roles_for_every_keep_and_ranks_the_summary_below_exact_turns`,
  `src/server/sessions.rs::the_message_cap_drops_whole_exchanges_after_the_pinned_turn_and_its_summary`.

## Signals weaker than their name

- `unslop.enabled` is a prose nudge, never a gate.
- `agentic/context` injection findings are advisory on reads; only the
  model-feeding commands refuse on them (selected by CODE, not severity).
- Linux `linux-netns` (only with `agentic.sandbox.allow_linux_netns_fallback: true`) is network isolation only. Treat `linux-bwrap` as the
  filesystem-confined backend; do not claim Seatbelt parity when the fallback
  is selected.
- `auth.sqlite3` and `memory/structured.sqlite3` get owner, owner-only mode,
  single-link and directory checks (`common::private_sqlite`).
- The macOS app is ad-hoc signed and not notarized, and the installer's
  checksum comes from the same release page: integrity, not publisher
  identity. Accepted for single-operator use (#782); revisit before others install it.
- The direct-loopback check sees only the socket peer and forwarding headers:
  a same-host proxy that strips them is indistinguishable from local use, so
  keep `auth.enabled: true` there. `security.api_key_optional` is a
  compatibility key no code reads; setting it `false` changes nothing.

Unix subprocess capture is deadline- and byte-bounded; descendant cleanup is
best-effort, not containment ([limits and tests](docs/PROCESS_LIFECYCLE.md)).

## Native Ollama pull stays on loopback and never sends num_ctx

`GET /api/ollama/inventory` reuses the `/v1/models` readiness probe plus
`GET /api/tags`; `/api/ollama/profile` reads `/api/show` and `/api/ps`. All are
CSRF-guarded (admin). `POST /api/ollama/pull` streams NDJSON (SSE on
`Accept: text/event-stream`) to a derived loopback origin. The pull is
single-flighted, abortable (`POST /api/ollama/pull/cancel` or disconnect), and
never sends `num_ctx`. Once its sign-in loses `manage_models` it stops at the next
progress line and withholds progress and result (401 `AUTH_REQUIRED`). It takes only `name` or `ns/name`; Ollama dials `host` in
`host/ns/name`. Startup warmup and the `models.local_llm.auto_tune` speed sample
(one raw generate) are `flag_is_true`, send no `num_ctx` and never fail `serve`.
Provider errors are not echoed.

- Locked by: `src/llm/ollama.rs`, `src/llm/profile.rs`,
  `src/server/routes/ollama.rs`, `tests/ollama_manage.rs`.

## Session export and transcript search stay on the machine

`GET /api/sessions` returns the acting owner's metadata without message bodies
or goals. Normal storage queries require an `OwnedSessionStore`; search, export,
chat, prompt preview, styles, skills, selected facts and goal bindings use it.
`GET /api/sessions/{session_id}/export` writes `{home}/exports/{id}.md` at `0600`
and returns the same bytes. Search reconciles the owner's RAM Tantivy index before each query.
It never writes to the web cache or sends transcripts off-machine.

Records without schema/owner are legacy shared data. They stay outside normal
reads and clear-history. An administrator can inspect metadata at
`GET /api/sessions/legacy`, then `POST /api/sessions/{id}/adopt` with explicit
`confirm: true` and a reason to adopt into their own account. Adoption clears
`goal_stage`; no owner can be supplied in the request. Explicit auth-off mode
uses `local`. Corrupt, unknown-schema, foreign and interrupted staged files remain
untouched by account clear-history. A late turn cannot recreate a deleted session.
Chat cancellation and pending chat-suggestion cleanup affect only the initiator.

Detached jobs and schedule reads/cancellation are owner checked inside their
stores. Legacy ownerless jobs remain unavailable through account APIs; startup
marks any old running record interrupted. Schedule dispatch rechecks the current
account's enabled, non-bootstrap operator/admin authority. Deleting/recreating an
account never transfers its old random owner identity.

- Locked by: `src/server/sessions.rs`, `src/server/session_search.rs`,
  `src/server/routes/session_io.rs`, `tests/session_export.rs`,
  `tests/owner_isolation.rs`.

## Scheduled agentic runs cannot skip reviewed-goal or write gates

A persisted schedule (`$CGAGENTHARNESS_HOME/data/agentic/console-schedules.json`,
`0o600`) fires the same validated request as `POST /api/agent/jobs` through
`prepare_run`. Creating a schedule without a bound/reviewed `goal_stage` fails
closed, as does one naming a cloud planner (`SCHEDULED_CLOUD_PLANNER`). `confirm` is never defaulted; write gates stay closed. Each occurrence
is consumed before the job starts (at-most-once): versioned interval/cron specs,
occurrence identity and `next_fire_at` / `last_fired_at`
survive restart. Startup skips elapsed work; normal polling has
a bounded grace. Activation requires a single-use owner-bound preview of the
exact reviewed request. Calendar gaps skip; repeated wall times select only
the first UTC mapping. Stale poll snapshots cannot consume a future occurrence.
The store lock serializes cancellation and registration, where activation
rechecks its account. Cancelled schedules never fire; cancelling
the job makes `JobStore::finish` a no-op. Start, complete and
fail are audited (JSONL, never raises), even if cancelled while registering.

- Locked by: `src/server/agent_schedules.rs`,
  `src/server/routes/agent.rs`,
  `tests/agent_schedules.rs`, `tests/owner_isolation.rs`.

## Inference spend keeps recorded usage separate from prediction

Cloud Grok/Claude 2xx responses and local OpenAI-compat usage append one JSONL
row to `$CGAGENTHARNESS_HOME/logs/spend.jsonl` (or home-relative `logging.spend_file`;
absolute values and parent-directory components fall back to `logs/spend.jsonl`) through
the audit spend sink, one write per row; after a torn record (no
trailing newline) the next row starts on its own line. A busy ledger is
waited for (`logging.audit_lease_wait_ms`) outside the append mutex. Rows store provider, model, source
(`chat`/`loop`/`agentic`/`eval`), token counts, optional vendor ticks and
`usage_missing`, never prompt/query/content/messages, credentials or
`usd`. Dollars are derived at read time (`estimate_usd`): prefer Grok
`vendor_cost_ticks` (`TICKS_PER_USD = 10_000_000_000`); otherwise the dated
rate table (output includes reasoning, once); incomplete usage and unknown models stay unpriced; local rows are
`local_unpriced`. `usage_reported` needs input and
output counts that parsed as JSON numbers. HTTP 2xx with an interrupted (or cancelled),
oversized or malformed body, empty text, leaked thinking, or a cloud reply not reported as
finished (Claude `stop_reason` other than `end_turn`, Grok `status` other than `completed`), appends
`outcome: failed_after_billing` then errors the chat; the text is never shown or
saved. A failed turn's row sums its calls.
A leaked reply whose retry fails keeps its counts as an unpriced lower bound (`usage_missing: true`).
`TokenTally` and local prompt/compaction token estimates are context
budgets, not USD.
`priced_as_of()` is the oldest `RATE_VERIFIED` date; a table older than 30 days
warns once per process without failing the chat. Guarded
`GET /api/spend/summary` rolls the file up by provider/model/UTC-day with
a loaded session's CSRF/authz class. Ollama pull, keep_alive warmup
and MCP broker dispatch bill no inference and are excluded.
A later MCP tool billing a cloud model must record
`source: "agentic"` here.

- Locked by: `src/llm/spend.rs`,
  `src/llm/cloud_chat.rs`,
  `src/server/routes/core.rs`,
  `tests/spend_ledger.rs`.

Cloud selection needs active keys and account/provider consent; restart resets local.
A cloud turn's request-only refusals (attachments sent with the request, then
a staged `/diag` excerpt, then missing consent) run before it creates a
session, takes the chat lease or preempts a suggestion
(`tests/cloud_model_selection.rs`).
Prediction precedes generation. Guarded `POST /api/spend/predict` takes only the
explicit message/model and shares the generation/cancellation gate. Claude counts
that body at its fixed count endpoint (`count_timeout_sec`, 4 MiB response cap);
Grok and count failures use a labelled bytes/4 heuristic. No history, attachments,
local context or calibration reaches the counter. A null
`models.cloud_chat.max_usd_per_call` leaves generation ungated; known-rate vendor
estimates enforce a cap, heuristic ones only with literal `budget_on_heuristic: true`.
Prediction, counting and refusal create no spend rows. An estimate, never an invoice
ceiling ([configuration](docs/SPEND_AND_NOTIFICATIONS.md#estimate-a-cloud-draft-and-configure-a-per-call-cap)).

## Completion notifications do not grant job or content authority

`notifications.enabled` is literal-true, default-off and restart-only. Explicit
versioned destinations bind a stable account owner, subscriptions, exact target,
credential selection and rate. No global URL receives an invented owner. The
private bounded outbox atomically persists stable event/delivery identity and
attempt/rate timing before networking, then records the result. Retained terminal
jobs reconcile the job-commit/enqueue crash gap; no completed coding job is rerun.

Only job IDs, terminal status, timestamps and deduplication IDs leave the process.
Status/replay storage methods require the acting owner. Replay additionally needs
explicit reason/confirmation and has finite count/retention limits. Every attempt
and replay rechecks startup destination authority against current disk grants and
the enabled operator/admin owner. Attempts recheck after DNS before sending.
Disk changes only revoke until restart; already dispatched requests may finish.
Per-destination credentials live in private
`data/notifications/bearers.json` (64 KiB maximum), independently of
`security.allow_plaintext_key_file`. The legacy environment bearer is limited to
one owner. Both credential sources stay out of outbox rows, responses and audits.

All DNS answers are validated/pinned, redirects/proxies are disabled, public
receivers require HTTPS and private receivers require exact URL grants. Retries
remain at most three per cycle. Delivery is at least once within finite bounds:
receiver deduplication is required after timeout/crash/replay. Pressure, expiry or
storage failures are explicit and never change job authority/outcomes. No payload
content adapter or inbound listener is enabled. See
`docs/SPEND_AND_NOTIFICATIONS.md` for crash/retention limits.

## Reload changes limits, not authority

The exact non-secret allowlist in `src/server/config_reload.rs::RELOADABLE`
holds API, web and `loop.*` limits. Startup, reload and disk-policy rechecks use the same
private, UTF-8 config reader (1 MiB maximum). Unix checks the open file's owner,
owner-only mode and single link; symlink files are refused. macOS also refuses
extended ACL entries.
Seeded and rewritten configs stay private. Every number the shipped default
declares must, when present, be an unquoted number of its kind (finite for
`common::config::FLOAT_KEYS`, else a non-negative integer): a quoted, empty,
non-finite or wrong-kind value refuses startup, reload and every CLI or child
load (`AppConfig::load`), naming the key, never the value. A missing number
reads as the value the shipped default declares, so a home whose file predates
a key runs as a new one (#1225; `a_home_missing_a_numeric_key_gets_the_shipped_value`). A range clamps only for a clamp row of `common::config::NUMERIC_LIMITS`
or `FLOAT_LIMITS`, documented "clamped to" in the shipped default and named at
`serve` startup when it applies; every other range refuses, a refuse row
("refused outside") at load. Parsed limits are fully validated
before one runtime snapshot is replaced. Any invalid limit,
malformed YAML, unknown or restart-only change refuses the entire candidate
and leaves running limits intact. Refusal audit/errors never echo YAML contents.
HTTP reload requires a current non-bootstrap admin session and CSRF, even in
legacy auth-disabled homes. Unix SIGHUP uses the same reload implementation.

TLS, authentication, secrets, sandbox, provider/model and write authority are
not reconfigured by reload. `web.concurrency` stays restart-only: web snapshots
share existing fetch permits, mutation locks and cancellation rather than
creating more capacity. New operations see the new limits; in-flight web
operations retain their snapshot. Rate counters survive reload; widening a
window cannot restore expired history. A refusal does not rewrite the
operator's file. Fresh-disk coding-policy and URL-permission checks stay
independent and fail closed.

- Locked by: `tests/secure_portal.rs` (HTTP, actual SIGHUP, role/CSRF,
  atomic refusal, rate history and web response bounds), `config_reload` and
  `common::config` units, `tests/invariant_guard.rs`
  (`numeric_config_reads_are_type_checked_at_load`), and the existing
  web/research tests.


## Private MCP memory server is a separate authority boundary

`mcp.server.enabled` is literal-true, default-off and independent of the outbound
client. Disabled means no listener or automatic key-store initialization. Enabled
local mode binds only to a loopback IP; it refuses non-loopback interfaces, foreign
Host, Origin and forwarding headers. The console remains separately guarded.
An empty tool list grants nothing. Only fact list/get/literal search are recognized,
and every query uses the immutable owner in a current `memory:read` machine-key
row. Inactive/foreign facts are unavailable. No writes, proposals, prompts, jobs,
notes, spend, sessions or coding tools are published. I6 remains unchanged.

Machine credentials use their own STRICT schema/version/initialized marker and
private no-follow database. Only hashes of random 256-bit secrets persist; keys
are not users or cookie sessions. The CLI mints/revokes with explicit confirm and
reason by filesystem authority, never for a missing, disabled,
`auditor` or setup-code owner. Table/rate/concurrency/body/result/time
ceilings are finite; revocation is rechecked before reads. In-flight reads may
finish. Disabling or deleting an account disables its machine keys and retires
its schedules, completion notifications and coding jobs, running or registered
later; `auditor` demotion retires keys and jobs.
Key rows stay until a key-id revoke.
Audits contain recognized tools, public IDs and coarse outcomes, never content.
Gateway settings are restart-only, outside `RELOADABLE`.
A non-loopback `mcp.server.host` is `MCP_SERVER_CONFIG_INVALID`; nothing
here opens a LAN/public service or tunnel.

## Self-knowledge never widens authority

`diagnostics.self_knowledge` and `diagnostics.live_state` read a missing key as
on, use a literal boolean as written and fail boot on any other value; they are
restart-only. The manual is compiled in (`assets/self/MANUAL.md`, regenerated by
`scripts/build-self-manual.py` and diffed in CI), scanner-clean, indexed once in
a RAM index and never persisted. The live block renders in-memory state and
never keys, masked tails, the sandbox backend or allowlist URLs. Both enter only
local chat turns and `/prompt`, fenced as untrusted and counted as prompt
tokens (the live block in the system prompt, excerpts with the new message);
a message of only stopwords, mostly non-manual words or no harness term
selects no excerpt (`diagnostics.self_manual_min_*`). Cloud chat, `/loop` and
`/agent` never receive them, nor does `auditor` receive the live block. Audits hold chunk
ids, counts and the manual hash, never text. Neither is a model tool.

- Locked by: `server::self_manual` and `server::live_state` tests,
  `tests/self_manual.rs`, `invariant_guard::self_knowledge_reads_no_file_and_never_reaches_agent_runs`.

## /diag log inspection never widens authority

`diagnostics.logs_enabled` ships the literal boolean true for a new home and
is restart-only. A missing or quoted value stays off. A new seed never
rewrites an existing home `config.yaml`. `diagnostics.self_knowledge` and
`diagnostics.live_state` do not open this route. Routes need it and an `admin`
or `auditor` account: `DIAG_DISABLED` or `DIAG_REFUSED`, never empty
success. A request names a `logs_allowed_files` entry
byte for byte (bare names, distinct after case folding, checked at boot); the
server joins that entry to `<home>/logs/`. Reads refuse linked or non-private
leaves, stay within `logs_max_bytes` of the tail, drop partial lines, count
malformed ones, redact, then refuse the whole result on a scanner hit.
`/diag inject` stages the last read in memory for that session's next
stored local chat turn, fenced as untrusted; cloud chat and `/agent` refuse while
staged (`DIAG_SURFACE_FORBIDDEN`), `/loop` never receives it, and clear, logout,
account changes or a turn lacking log reads drop it. Audits hold names,
counts, hashes and codes, never log text. With `diagnostics.model_tool` the
literal boolean true (ships false, restart-only), an `admin`/`auditor` account's local chat turn may instead
offer the model four read-only log tools (`logs_list`, `logs_read`,
`logs_search`, `logs_stats`): the same allowlist, redaction and scanner
refusal, byte-offset paging, the allowlisted file and filter shape (never
model text) in audits, the untrusted header in results, and a live grant
re-check before every batch. Cloud chat, `/loop`, `/agent`, web-tool turns,
accounts-off homes and every other role never see them.

- Locked by: `server::diag_reader`, `server::chat_diag` and `server::slash`
  tests, `tests/diag_routes.rs`,
  `invariant_guard::diag_reads_only_named_files_under_home_logs` and
  `shipped_config_enforces_accounts_tls_and_keeps_execution_gates_closed`.

## Netconnect is fail-closed and LAN-scoped

`netconnect.enabled` and every tier flag ship false: `passive_listen`,
`discovery`, `port_scan`, `diagnostics`, `throughput`, `anomaly_detection`,
`home_automation`. A tier is armed only when both `enabled` and that flag are
the literal boolean `true`. Quoted `"true"` is off. `allowed_cidrs` ships
empty, and an empty scope refuses every armed tier. Scope is never derived
from local interfaces. Entries are IPv4 CIDRs that lie fully inside RFC1918
(10/8, 172.16/12, 192.168/16) or 127/8, with prefix length 16 through 32.
Config load rejects IPv6, a wider prefix, 0.0.0.0/8, link-local
169.254.0.0/16, CGNAT 100.64.0.0/10, multicast 224.0.0.0/4, 240.0.0.0/4, and
255.255.255.255. Active tiers dial only IPv4 addresses that pass
`Scope::check_target` at dial time, through one budgeted `Dialer`
(`src/netconnect/connect.rs`, the only netconnect file that opens a socket)
that never resolves names. A run stops at `host_cap` hosts, at
`min(max_dials, rate_limit_per_min)` dials, when the shared per-minute bucket
cannot refill before its deadline, and at that deadline (`connect_timeout_ms`
per allowed dial, at most 60 s); a cut run returns partial results with
`NETCONNECT_BUDGET`. `netconnect_diag` probes `diagnostics_targets` x
`port_allowlist` from config, never from the caller. `status` serializes
config and scope and loads no collector. `devices` and the panel device list
send no packets. `passive_listen` is a flag only (joining multicast is
not passive). Device strings are length-capped, control-stripped, marked
untrusted, and never argv, commands or paths. `throughput` has no
default endpoint; setting its flag or endpoint warns at load (internet egress
outside this scope). These keys are outside `RELOADABLE`.
Outside tests, `src/netconnect` imports only `crate::common` and
`crate::server::slash`, never `crate::agentic`, and spawns only fixed argv
through `common::process::run`. A false master gate exits 4. Invalid
scope exits 3. `netconnect_status` and `netconnect_devices` register only
when `enabled` is literal true. A tier's tools register only when
`tier_may_run` is true; this build registers only `netconnect_diag`.
Registering adds an `/api/tools` row, not a chat tool. Release builds
dispatch no netconnect tool by name (that evaluator is test-only); they serve
`/net`, `GET /api/netconnect` and `GET /api/netconnect/diag`. A call whose tier may
not run returns `NETCONNECT_REFUSED` or `NETCONNECT_DISABLED`, not an empty
success. `/net` keeps the exact aliases `/netconnect`, `/lan`, `/scan`,
`/ports`, and `/speed` only when they collide with no existing slash root. Exact `status` and `devices` are read-only. A near-miss only suggests.
`device` always refuses and is not a fuzzy match. `GET /api/netconnect` is
the console panel on the existing Host and CSRF guards: GET only; browser
input never becomes a command. `GET /api/netconnect/diag` uses the same guards.

- Locked by: `src/netconnect` tests, `tests/netconnect_cli.rs`,
  `tests/netconnect_flags.rs`, `tests/netconnect_scope.rs`,
  `tests/netconnect_collectors.rs`, `tests/netconnect_untrusted.rs`,
  `tests/netconnect_workflow.rs`, `scripts/netconnect-syscall-proof.sh`,
  `tests/netconnect_syscall.rs`, `invariant_guard::server_side_never_references_agentic`,
  `invariant_guard::netconnect_dials_only_through_the_budgeted_dialer`,
  `tests/panels.rs`, `tests/chat_web.rs` (the chat tool list), and
  `shipped_config_enforces_accounts_tls_and_keeps_execution_gates_closed`.
