# Web decision router

## Routing design

`/goal --web off <goal>` disables web, `fetch` allows reads and `all`
search plus reads. Loops inherit the goal mode (default `web.goal_web_default`). Uploaded notes
withhold search until the user requests outside sources. The server enforces authority, provenance and budgets.
Standalone `/web research` runs separately.

1. Search when local evidence is insufficient.
2. Read primary sources and identify gaps.
3. Reuse fresh evidence, refreshing when needed; publication dates come
   from sources.

Revision comparisons retain dates, issue metadata, probabilities and requested original funder roles.
Disclosures keep collaboration sentences (up to 600 characters) with actor and capacity context.
Dated revisions can continue split sentences.

## Behavior and limits

### Provider selection

`web.search.provider: auto` picks active Tavily, then SerpAPI, then public
Google; `tavily`, `serpapi` and `google-public` force one.
Fallback follows that order, SerpAPI only when keyed; both switches ship
true. Hops share one search slot and `web.request_seconds` deadline;
cooling hops give up their time share.
The public hop gets its outstanding pacing wait plus one second when possible.
Transport/DNS failure (a 0.0.0.0/:: block counts), timeout,
non-200, paid quota or unavailable units can move to a fallback. Clean zero
results, valid rows, other private answers and missing or rejected keys end
the search. A cooling keyed hop may be skipped.
Public Google has a three-second pacing floor. Challenge/block cooldown
ships 600 seconds; paid quota cooldown defaults to the next clock hour.
`WEB_SEARCH_COOLDOWN` sends nothing. Public Google refusals show the capped
providers and their UTC reset. Audit records fallback hops and SerpAPI bursts.

Paid hops reserve UTC-day units in `tools/web_units.sqlite` before send.
The restart-only ceilings (shipped 30 Tavily credits, 8 SerpAPI searches and
30 Firecrawl credits per day) count every request on this home across turns,
jobs, CLI and restarts. An unavailable ledger refuses paid dispatch. Units
return only for a request never sent; a timeout or crash after sending keeps
them. Provider dashboards may count other clients separately.

Listings carry rank, title, URL, snippet and bounded optional metadata.
SerpAPI spelling and related queries grant no reads. Listings exclude answer
boxes, AI overviews, knowledge graphs and Tavily answers and honor
`site:` and `-site:`. A leaked provider key refuses the listing. Search sends
query and count; Firecrawl receives an eligible URL. Neither receives chat.
Opt-in typed selection (`web.typed_selection`) defers sibling searches after
delivering candidate IDs. Deferred calls consume tool slots; remaining searches
can refine ambiguous listings. Once searches run out, listings offer selection or abstention
when reads remain. Loops keep `result_reads.max_urls` recent IDs across turns;
chat IDs expire each turn. Reads recheck authority.

Standalone research supports [provider discovery](SECURE_RESEARCH.md#fetch-discovery-and-research).

### Read authority and fallback

An administrator's own listings can grant exact result URLs for the turn or
`/loop` run under `web.search.result_reads` (on if missing, off only via literal false).
`max_urls` ships 20. `arxiv_pdf` (literal true; shipped on) also grants
the exact PDF of a listed arXiv abstract within that cap. These grants are
ephemeral, nothing is saved to policy, and blocks, DNS, redirect and account
checks still apply. Operators use URL policy only. A model-composed URL
allowed solely by a wildcard rule or denylist mode needs live administrator
approval under `web.fetch_provenance`; operator, `/loop` and JSON turns get
`WEB_FETCH_COMPOSED`. A URL the message or goal wrote is not composed,
despite scheme case, trailing punctuation or markdown marks. See [chat web tools](SECURE_RESEARCH.md#chat-web-tools).

Opt-in Firecrawl sees only an exact eligible URL after
403, 429, 503, a qualifying script shell, oversize body or a PDF classified
textless, over limit or malformed. Busy, encrypted, timed-out or failed PDF
workers stay local. An abort is over limit only with a worker heap-cap marker.
A script shell is scripted HTML whose extracted text is under 200
characters and 5% of the markup. Firecrawl sends one
Markdown scrape with `maxAge: 0`, `storeInCache: false` and
a 10-page PDF cap. Enabled configurations require at least 11 daily credits. Each fallback
reserves one standard scrape credit plus ten for PDF parsing. The
final URL must match. A failed fallback keeps the local result, with its code
in `details.fallback`. Successful excerpts
carry `via: firecrawl` and contribute no links. See [fetch and research](SECURE_RESEARCH.md#fetch-discovery-and-research).

### Passage selection and loop carryover

[Evidence selection](../src/server/chat_web/evidence.rs) uses focused BM25
queries. Reads return at most three passages. Multi-page ranking keeps two per page.
Receipts cover complete passages. Markdown headings end dated-revision continuations.
Revision quotes may cross adjacent displayed passages of one snapshot in either selection order.
Edition titles and URLs use source metadata. Volume and issue can cite the edition’s full publisher citation. Issuers cite the notice. Affiliation evidence can include the same author’s corrected list and heading.
Omitted `refresh` favors fresh goal cache. Other reads refresh.
`true` refreshes once per page per turn. `false` permits policy-checked reuse.
[Offline capture](SECURE_RESEARCH.md#chat-capture-for-offline-evaluation) labels cache-reused fetch results `cached-passages` and goal-context passages `restored-passages`.

A useful changed batch generates a digest of up to 1,024 tokens before the
next decision. Invalid digest JSON leaves valid passages and a visible
failure. Quotes must come from supplied passages; one over 160 characters
drops its claim. Exact quotes still need semantic review.
Each run starts empty, keeping its nine latest URL/hash references (the
latest three passage IDs each), sixteen queries and one validated packet. Restore checks permissions,
age and hashes, and maps citations to URLs. `web.carry_forward_sources` lists
permitted earlier URLs and queries from the session's `web_sources`.

Batches are validated before dispatch. Bounds fail per call; overflow returns
`WEB_TOOL_LIMIT`. Overflow or total failure withdraws tools, except opt-in typed selection
can retry an overlong fetch focus. Repeating that exact request next round shortens
the focus, rechecks authority and spends another read.
Empty answers get one tools-off retry. Loops retain passages across inference failures.
After a successful read, `WEB_FINAL_EMPTY` can count toward loop failure limits. Per-call failures stay visible. A counted loop uses its last turn for a complete answer with gaps.
`GOAL_DONE` reports unverified completion. For opt-in publication revisions with retained passages,
it requests one tools-off synthesis within the remaining turn and completion limits.

### Budgets and verification

At the shipped 32,768-token profile, `web.total_tokens` is 28,000,
`web.evidence_tokens` is 6,000 and `web.chat_tool_calls` is 30.
Budgets reserve room for offered tools (including opt-in `web_select`), a reply,
restored evidence and minimal results before reads. `WEB_TOKEN_BUDGET` refuses a batch that cannot fit.
`WEB_TOOLS_WITHHELD` reserves room to answer after evidence.
Truncated digests keep passages. Discoverer gaps distinguish inspected passages from unread records.
Signer rows select unique spans or quote separate attribution. Notice salary needs the same author’s update and payer. Corrected quotations retain publisher framing.
Chronology requests retain both publication-date rows; full inventories report
missing dates without discarding facts. Before-and-after claims quote both records.
Typed publication-correction loops admit three distinct whole passages per URL, six overall, including
rereads and digests. With a finite completion budget, they reserve half (up to the reply cap) for planning and synthesis.
First-call usage calibrates restored evidence. Off by default, `web.run_limits` counts searches and reads before
dispatch. Excess calls return `WEB_RUN_BUDGET`. On exhaustion, [server loops](CONSOLE.md#71-sessions-and-bounded-chat-continuation)
reserve one answer turn within their caps. [Models](MODELS.md) covers the loaded window.
Standalone research discovery (shipped 1,200 seconds) and synthesis
(shipped 1,800 seconds) have separate deadlines; discovery also bounds
pages, bytes and per-origin reads. Account, URL policy and
web rechecks after waits limit dispatch and delivery. Ranges and
`tool_offer: when_asked`: [config](../assets/config.default.yaml).

Fixtures do not verify live providers, costs or semantics. See
[invariants](../INVARIANTS.md#public-web-evidence-requires-current-content-permission).
