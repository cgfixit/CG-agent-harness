# Web decision router

## Routing design

Loops inherit [goal web mode](CONSOLE.md#71-sessions-and-bounded-chat-continuation);
excerpted notes withhold search until outside sources are requested; sources supply
publication dates. Standalone [research](SECURE_RESEARCH.md#fetch-discovery-and-research)
is separate.

## Behavior and limits

### Provider selection

`web.search.provider: auto` picks active Tavily, else SerpAPI, else public
Google; `tavily`, `serpapi` or `google-public` forces one. Fallback keeps
that order (SerpAPI only when keyed); both switches ship true. Hops share one
search slot and `web.request_seconds` deadline; cooling hops take none (a
cooling keyed hop may be skipped); the public hop gets its pacing wait plus
1s if possible. Transport/DNS failure (0.0.0.0/:: blocks count),
timeout, non-200, paid quota or unavailable units can fall back; clean zero
results, valid rows, other private answers and missing or rejected keys end
the search. Public Google paces ≥3 seconds; challenge, block and quota refusals
pause a provider 600 seconds (paid quota: until the next clock hour);
`WEB_SEARCH_COOLDOWN` sends nothing.

Public Google refusals show capped providers and UTC resets; a URL-policy
refusal of the fallback returns the keyed failure. Blocks override allow
rules; refusals and `/web status` (showing Google's permission) offer
`/web unblock` for fully blocked Google. Forced `google-public` offers
no key. Unreadable or [pending](INSTALL.md#supported-managed-keys) keys refuse
dependent searches.

Paid hops reserve units in `tools/web_units.sqlite` before dispatch.
Restart-only per-home UTC-day ceilings ship 30 Tavily credits, 8 SerpAPI
searches and 220 Firecrawl credits, across turns, jobs, CLI and restarts. An
unavailable ledger refuses paid dispatch; only unsent requests release
units. Local caps aren't provider balances.

Listings carry rank, title, URL, snippet and bounded metadata, honor `site:`
(suffixes, `OR` groups) and `-site:`, and drop answer boxes, AI overviews, knowledge graphs and
Tavily answers; SerpAPI spelling and related queries grant no reads. A
leaked provider key refuses the listing. Providers get only query, count and
their own key, Firecrawl the URL; none sees chat. Opt-in
`web.typed_selection` defers sibling searches until candidate IDs arrive
(deferred calls use tool slots); later searches can refine ambiguous
listings, which offer selection or abstention while reads remain. Loops keep
`result_reads.max_urls` recent IDs across turns; chat IDs expire each turn;
reads recheck authority.

### Read authority and fallback

Per
[content permission](../INVARIANTS.md#public-web-evidence-requires-current-content-permission),
an administrator's own listings grant exact result URLs per turn or
`/loop` run (`web.search.result_reads`, off only via literal false;
`max_urls` ships 100, later rows carry `needs_url_permission`; `arxiv_pdf`
adds a listed abstract's PDF). Operators use URL policy alone. Composed
URLs allowed only by wildcards or denylist mode need live administrator
approval (`web.fetch_provenance`). `/loop`, JSON and other-role turns get
`WEB_FETCH_COMPOSED`. Verify receipts independently. After a
[redirect](SECURE_RESEARCH.md#fetch-discovery-and-research), cite the
final page.

Key-gated Firecrawl retries original URLs after 403/429/503, oversized bodies,
thin script shells (text under 200 characters and 5% of markup), or
textless, over-limit or malformed PDFs. Busy, encrypted, timed-out or failed
PDF workers stay local. Uncached Markdown scrapes (`maxAge: 0`,
`storeInCache: false`, ten-page PDF cap) reserve 11 units (minimum daily limit).
`web.firecrawl.max_per_hour` defaults to 20. Changing the active key in-app
before dispatch stops the read (`WEB_FALLBACK_KEY_CHANGED`) and refunds both
reservations. Success requires URL equality, returning `via: firecrawl`
without links.

Failures retain the pinned error or thin page and available status codes.
`web_fetch_fallback` audits outcomes. Refused redirects and site 4xx except
408/429 suppress retries for an hour and per `/loop` when outcomes cannot
change. `WEB_FALLBACK_CAP` marks hourly/daily limits (daily emits
`web_units_refused`). `WEB_FALLBACK_QUOTA` means Firecrawl 402/429.

### Passage selection and loop carryover

“Give the finish and each supporting URL on one line.”
Citations match whole delivered fields (`Finish: Blue`) and literal
answers; later lines stay. Verify prose yourself.

[Selection](../src/server/chat_web/evidence.rs) credits ≤3 whole passages/read,
≤2/page across pages. arXiv favors unseen entries (ID, title, opening,
≤1,200 characters). “second paper arXiv ID” selects #2. Completed ID lists
require verified headers. End single-listing prompts with “Report positions
1 through 5 in order with the arXiv ID and title for each.” Buffered
answers mark gaps per snapshot (2–10 positions). Contiguous follow-ups
preserve order. Dated revisions stop at headings, quoting adjacent passages
within snapshots.

With one URL, start chat with `Read <URL> once. Use only this URL.`
Tools close after success. Result-title queries favor the first numbered
title plus whole ranked passages.

[Revision answers](../src/server/chat_web/revision_answer.rs) preserve issue
dates, probabilities, funder roles and collaboration sentences (600
characters, actor and capacity), citing editions, issues, notices, signers,
salaries, corrections and chronologies. `refresh: true` refetches once
per URL/turn. `false` permits policy-checked reuse. Default reuse requires prior loop delivery.

[Capture](SECURE_RESEARCH.md#chat-capture-for-offline-evaluation) preserves
routing. Check `web_observation` hashes per turn/channel. Missing scans
mean unknown coverage. Cached/restored passages need no HTML.

Loops audit new ranges (`web_loop_batch`). With `GOAL_DONE`, replaying
unchanged cached pages can trigger tools-off synthesis before dispatch.
Refreshes proceed. A fruitless third pass withdraws tools (`web_replay_stop`).

Changed evidence triggers digests (≤1,024 tokens). Invalid JSON fails
without losing passages. Quotes match modulo whitespace. Quotes over
160 characters invalidate claims. Loops retain nine URL/hash pairs (three
passages each or ten ordered arXiv ID headers), 16 queries and one
validated packet. Restoration rechecks permissions, age and hashes and maps
citations to URLs.

`web.carry_forward_sources` ranks permitted URLs and queries from
`web_sources` by goal relevance, then recency. `cited` counts URL mentions,
including rejections.

Batches validate before dispatch. Overflow (`WEB_TOOL_LIMIT`) or total
failure withdraws tools. Reminders cover overflow, multiple passage rounds
and single-read or window stops when space permits. Empty answers get one
tools-off retry. `WEB_FINAL_EMPTY` increments `tool_failures` despite successful
reads. Loops retain passages across inference failures. The last counted turn
requests gaps. `GOAL_DONE` reports unverified completion and requests bounded
tools-off synthesis for opt-in publication revisions with retained passages.

### Budgets and verification

Defaults (`web.total_tokens` 28,000, `web.evidence_tokens` 6,000,
`web.chat_tool_calls` 30) fit 32,768 tokens, reserving tools (including
opt-in `web_select`), reply, restored evidence and minimal results before
reads. `WEB_TOKEN_BUDGET` refuses oversized batches. `WEB_TOOLS_WITHHELD`
reserves answer space.
Typed publication-correction loops admit 3 distinct whole passages per
URL, 6 overall (rereads and digests included). A finite completion budget
keeps half (up to the reply cap) for planning and synthesis; first-call
usage calibrates restored evidence.

Cached duplicates return `already_delivered` without passages or receipts.
Truncated answers or tool calls fail. `/api/chat` preserves read metadata
in `detail.details.web_reads`.

`web.run_limits` (default off) pre-counts searches and reads; excess calls
return `WEB_RUN_BUDGET`. [Server loops](CONSOLE.md#71-sessions-and-bounded-chat-continuation)
reserve one answer turn. Standalone research has discovery
(1,200 seconds, holding the search slot; also bounding pages, bytes and
per-origin reads) and synthesis (1,800 seconds) deadlines. Ranges and
`tool_offer: when_asked`: [config](../assets/config.default.yaml).

Fixtures prove no live providers, costs or semantics
([invariants](../INVARIANTS.md#public-web-evidence-requires-current-content-permission)).
