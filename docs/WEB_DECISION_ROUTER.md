# Web decision router

## Routing design

Loops inherit [goal web mode](CONSOLE.md#71-sessions-and-bounded-chat-continuation);
notes withhold search until outside sources are asked for; sources supply
publication dates. Standalone [research](SECURE_RESEARCH.md#fetch-discovery-and-research)
is separate.

## Behavior and limits

### Provider selection

`web.search.provider: auto` picks active Tavily, else SerpAPI, else public
Google; `tavily`, `serpapi` or `google-public` forces one. Fallback keeps
that order (SerpAPI only when keyed); both switches ship true. Hops share one
search slot and `web.request_seconds` deadline; cooling hops take none (a
cooling keyed hop may be skipped); the public hop gets its pacing wait plus
a second if possible. Transport/DNS failure (0.0.0.0/:: blocks count),
timeout, non-200, paid quota or unavailable units can fall back; clean zero
results, valid rows, other private answers and missing or rejected keys end
the search. Public Google paces ≥3 seconds; challenge, block and quota refusals
pause a provider 600 seconds (paid quota: until the next clock hour);
`WEB_SEARCH_COOLDOWN` sends nothing.

Public Google refusals show capped providers and UTC resets; a URL-policy
refusal of the fallback returns the keyed failure. Blocks override allow
rules; refusals and `/web status` (which shows Google's permission) offer
`/web unblock` for a fully blocked Google. Forced `google-public` offers no
key. `search_selection` names primary and automatic selection;
[pending imports](INSTALL.md#supported-managed-keys) stay withheld. Audit
records fallback hops and SerpAPI bursts.

Paid hops reserve units in `tools/web_units.sqlite` before dispatch.
Restart-only per-home UTC-day ceilings ship 30 Tavily credits, 8 SerpAPI
searches and 30 Firecrawl credits, across turns, jobs, CLI and restarts. An
unavailable ledger refuses paid dispatch; only unsent requests release
units. Local caps aren't provider balances.

Listings carry rank, title, URL, snippet and bounded metadata, honor `site:`
and `-site:`, and drop answer boxes, AI overviews, knowledge graphs and
Tavily answers; SerpAPI spelling and related queries grant no reads. A
leaked provider key refuses the listing. Providers get only query, count and
their own key, Firecrawl the URL; none sees chat. Opt-in
`web.typed_selection` defers sibling searches until candidate IDs arrive
(deferred calls use tool slots); later searches can refine ambiguous
listings, which offer selection or abstention while reads remain. Loops keep
`result_reads.max_urls` recent IDs across turns; chat IDs expire each turn;
reads recheck authority.

### Read authority and fallback

Per [content permission](../INVARIANTS.md#public-web-evidence-requires-current-content-permission),
an administrator's own listings grant exact result URLs per turn or `/loop`
run (`web.search.result_reads`, off only via literal false; `max_urls` ships
20, later rows carry `needs_url_permission`; `arxiv_pdf` adds a listed
abstract's PDF). Operators use URL policy alone. Composed URLs
allowed only by wildcards or denylist mode need live administrator approval
(`web.fetch_provenance`). `/loop`, JSON and other-role turns get
`WEB_FETCH_COMPOSED`. Chat prompts reinforce source limits and fallbacks. Retries
distinguish unread URLs. “Search results” queries favor the first marked
title when requested or acceptable. Verify receipts independently.
[Direct fetch](SECURE_RESEARCH.md#fetch-discovery-and-research)
may follow three permitted HTTPS redirects; cite the final page.

Opt-in Firecrawl retries original URLs after 403/429/503, oversize bodies,
thin script shells (text under 200 characters and 5% of markup), or
textless, over-limit or malformed PDFs; busy, encrypted, timed-out or failed
PDF workers stay local. Each uncached Markdown scrape (`maxAge: 0`,
`storeInCache: false`, ten-page PDF cap) reserves 11 units, so enabling
needs 11/day; `web.firecrawl.max_per_hour` ships 20, unsent reads freeing
slots. Success needs an unchanged URL and returns `via: firecrawl`, linkless.

A failed fallback keeps the pinned error or thin page and both statuses
and codes; `web_fetch_fallback` audits outcomes. A refused redirect or site
4xx (not 408/429) recurs unsent: from Firecrawl for an hour, in a `/loop` run
once no fallback could differ. `WEB_FALLBACK_CAP` is a local hourly or daily
limit (daily refusals also emit `web_units_refused`); `WEB_FALLBACK_QUOTA` is
Firecrawl's 402/429.

### Passage selection and loop carryover

[Focused BM25](../src/server/chat_web/evidence.rs) selects ≤3 passages/read,
2/page across pages. Receipts require whole passages. arXiv prefixes
favor unseen entries (ID/title/opening, ≤1,200 characters). “Second
paper arXiv ID” selects #2. Completed ID-only lists use verified headers.
Contiguous follow-ups favor source order. Headings end dated-revision
continuations. Revision quotes span adjacent same-snapshot passages
either way. Facts retain evidence IDs, including affiliation pairs.
[Revision answers](../src/server/chat_web/revision_answer.rs) preserve issue
dates, probabilities, funder roles and collaboration sentences (600 characters,
actor and capacity), citing editions, issues, notices, signers, salaries,
corrections and chronologies. Omitted `refresh` permits reuse after in-loop delivery only.
`true` refreshes once/URL/turn. `false` permits
policy-checked reuse.

[Capture](SECURE_RESEARCH.md#chat-capture-for-offline-evaluation)
never changes routing. Check fitted `web_observation` hashes per
turn/channel. Time scans separately. Missing scans leave coverage
unknown. `cached-passages` and `restored-passages` need no HTML. Google challenges
can lack listings.

Loops audit new ranges (`web_loop_batch`). With `GOAL_DONE`, replayed
batches on one unchanged cached page can prompt tools-off synthesis
before dispatch. Refresh requests proceed. Duplicate deliveries can trigger synthesis.

Changed evidence gets a digest (≤1,024 tokens). Invalid JSON preserves
passages and reports failure. Quotes match modulo whitespace. Over 160
characters invalidates claims. Review meaning. Runs retain 9 URL/hash
pairs (3 passages each, or 10 ordered arXiv ID headers), 16 queries and
one validated packet. Restore rechecks permissions, age and hashes,
mapping citations to URLs. `web.carry_forward_sources` lists permitted
prior URLs and queries from `web_sources`.

Harness validates batches before dispatch, enforcing per-call limits.
Overflow (`WEB_TOOL_LIMIT`) or total failure withdraws tools. Typed selection
can retry shortened, rechecked overlong fetch queries. After multiple
rounds deliver passages, Harness adds a closing reminder if space permits.
Overflow includes one. Empty answers get one tools-off retry. Loops keep
passages through inference failures. `WEB_FINAL_EMPTY` increments
`tool_failures` despite successful reads. Recovery resets the streak, retaining
errors. The last counted turn requests gaps. `GOAL_DONE` reports unverified
completion and requests one bounded tools-off synthesis for opt-in publication
revisions with retained passages.

### Budgets and verification

Shipped budgets (`web.total_tokens` 28,000, `web.evidence_tokens` 6,000,
`web.chat_tool_calls` 30) fit a verified 32,768-token window, reserving room
for offered tools (opt-in `web_select` too), a reply, restored evidence and
minimal results before reads. `WEB_TOKEN_BUDGET` refuses an unfitting batch;
`WEB_TOOLS_WITHHELD` keeps room to answer after evidence; truncated digests
keep passages. Discoverer gaps separate inspected passages from unread
records; full inventories report missing dates, keeping facts. Typed
publication-correction loops admit 3 distinct whole passages per URL, 6
overall (rereads and digests included). A finite completion budget keeps
half (up to the reply cap) for planning and synthesis; first-call usage
calibrates restored evidence.

Result-title queries favor the first marked, numbered entry. In chat, an
identical cached selection returns `already_delivered`, repeating no
passages or receipts; truncated answers still fail. `/api/chat` puts
successful read metadata in `detail.details.web_reads`.

`web.run_limits` (off by default) pre-counts searches and reads; excess
calls return `WEB_RUN_BUDGET`, and [server loops](CONSOLE.md#71-sessions-and-bounded-chat-continuation)
reserve one answer turn within their caps. Standalone research has discovery
(1,200 seconds, holding the search slot; also bounding pages, bytes and
per-origin reads) and synthesis (1,800 seconds) deadlines. Ranges and
`tool_offer: when_asked`: [config](../assets/config.default.yaml).

Fixtures prove no live providers, costs or semantics
([invariants](../INVARIANTS.md#public-web-evidence-requires-current-content-permission)).
