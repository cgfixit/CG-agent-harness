# Web decision router

## Routing design

Use `/goal --web off <goal>` to disable web, `fetch` for reads, and
`all` for search plus reads. Loops inherit the goal mode (default `web.goal_web_default`). Uploaded notes
withhold search until the user requests outside sources. The server enforces authority, provenance and budgets.
Standalone `/web research` runs separately.

1. Search when local evidence is insufficient.
2. Read primary sources and identify gaps.
3. Reuse fresh evidence. Refresh when needed. Publication dates come from
   sources.

Opt-in revision comparisons retain requested publication dates, issue metadata and probabilities.
Disclosures keep collaboration sentences (up to 600 characters) with actor and capacity context.
Restore checks offsets and permission. Dated revisions can continue split sentences.

## Behavior and limits

### Provider selection

`web.search.provider: auto` chooses active Tavily, then SerpAPI, then public
Google. Explicit values are `tavily`, `serpapi` and `google-public`.
Fallback follows that order, SerpAPI only when keyed; both switches ship
true. Hops share one search slot and
`web.request_seconds` deadline. Cooling hops give up their time share.
The public hop gets its outstanding pacing wait plus one second when possible.
Transport/DNS failure (a 0.0.0.0/:: block counts), timeout,
non-200, paid quota or unavailable units can move to a fallback. Clean zero
results, valid rows, other private answers and missing or rejected keys end
the search. A cooling keyed hop may be skipped.
Public Google requires its generated search URL to be permitted and
applies a three-second pacing floor. Challenge/block cooldown ships
600 seconds. Paid quota cooldown defaults to the next clock hour.
`WEB_SEARCH_COOLDOWN` is a no-send outcome. Fallback audit reports the
hop and counts SerpAPI fallback bursts.

Paid hops reserve UTC-day units in `tools/web_units.sqlite` before send.
The restart-only ceilings count all requests on this home across turns,
jobs, CLI and restarts. Shipped ceilings are 30 Tavily credits, 8 SerpAPI
searches and 30 Firecrawl credits per day. An unavailable ledger refuses
paid dispatch. A request that was never sent returns its units. A sent
request retains the reservation after timeout or crash. Provider dashboards
may count other clients separately.

Listings carry rank, title, URL, snippet and bounded optional metadata.
SerpAPI spelling and related queries grant no reads. Provider answer boxes,
AI overviews, knowledge graphs and Tavily answers are excluded. Recognized
`site:` and `-site:` operators constrain results. A provider key anywhere in
a listing refuses it. Search sends the query and count. Firecrawl sends
a qualifying URL only. Neither receives the conversation as a search input.
Typed selection defers sibling searches after a delivered listing with
candidate IDs. Deferred calls consume tool slots. Search budgets remain
available for a later round to refine an ambiguous listing. Active loops retain
up to `result_reads.max_urls` recent candidate IDs across turns. IDs name
delivered URLs. Each read still checks current authority. Plain chat IDs expire
after the turn.

### Read authority and fallback

An administrator's own listings can grant exact result URLs for the turn or
`/loop` run under `web.search.result_reads` (on if missing, off only via literal false).
`max_urls` defaults to 20. Optional
`arxiv_pdf` grants the exact PDF corresponding to a listed arXiv abstract
within the same URL cap, with a separate literal-true gate. These are
ephemeral grants, subject to policy, DNS,
redirect and account rechecks. Operators use URL policy only. A model-composed
URL allowed solely by a wildcard requires live administrator approval under
`web.fetch_provenance`. A URL the message or goal wrote is not composed,
whatever its scheme case or trailing punctuation and markdown marks. See [chat web tools](SECURE_RESEARCH.md#chat-web-tools).

Local reads use pinned egress, bundled roots and handle text-bearing PDFs in
`pdf-text-worker`. Opt-in Firecrawl sees only an exact eligible URL after
403, 429, 503, a qualifying script shell, oversize body or a PDF classified
textless, over limit or malformed. Busy, encrypted, timed-out or failed PDF
workers stay local. An abort is over limit only with a worker heap-cap marker.
For a script shell, the local result must be scripted HTML with extracted
text under 200 characters and under 5% of the markup. Firecrawl sends one
Markdown scrape with `maxAge: 0`, `storeInCache: false` and
a 10-page PDF cap. Each fallback reserves 10 units because Firecrawl fetches
the URL itself, so with Firecrawl enabled, startup refuses a daily ceiling
under 10. Final URL must match. Failed fallback keeps the local result
and adds its fallback code in `details.fallback`. Successful excerpts
carry `via: firecrawl` and contribute no links. See [fetch and research](SECURE_RESEARCH.md#fetch-discovery-and-research).

### Passage selection and loop carryover

[Evidence selection](../src/server/chat_web/evidence.rs) uses focused BM25
queries. Reads return three passages maximum. Multi-page ranking keeps two per page.
Receipts cover complete passages. Markdown headings end dated-revision continuations.
Revision quotes may cross adjacent displayed passages of one snapshot in either selection order.
Requested edition titles and URLs use source metadata. Issuers cite the notice. Added affiliations require same-author omission evidence or explicit previous and corrected lists.
Omitted `refresh` favors fresh goal cache. Other reads refresh.
`true` refreshes once per page per turn. `false` permits policy-checked reuse.
[Offline capture](SECURE_RESEARCH.md#chat-capture-for-offline-evaluation) distinguishes `cached-passages` tool results from `restored-passages` shown in the goal context.

A useful changed batch generates a digest of up to 1,024 tokens before the
next decision. Invalid digest JSON leaves valid passages and a visible
failure. Validation binds quotes to supplied passages; quotes above 160
characters drop their claim. Exact quotes still need semantic review.
Each run starts empty and retains its nine latest URL/hash references (the
latest three passage IDs each), sixteen queries and one validated packet. Restore checks permissions,
age and hashes, and maps citations to URLs. The session's `web_sources`
records prior reads. `web.carry_forward_sources` lists permitted URLs and queries.

Batches are validated before dispatch. Bounds fail per call; overflow returns
`WEB_TOOL_LIMIT`. Overflow or total failure withdraws tools, except opt-in typed selection
can retry an overlong fetch focus. Repeating that exact request next round shortens
the focus, rechecks authority and spends another read.
An empty answer gets one tools-off retry.
`WEB_FINAL_EMPTY` can count toward loop failure limits when a read
succeeded. Per-call failures stay visible. A counted loop uses its last turn for a complete answer with gaps.
`GOAL_DONE` reports unverified completion. For opt-in publication revisions with retained passages,
it requests one tools-off synthesis within the remaining turn and completion limits.

### Budgets and verification

At the shipped 32,768-token profile, `web.total_tokens` is 28,000,
`web.evidence_tokens` is 6,000 and `web.chat_tool_calls` is 30.
Budgets reserve room for offered tools (including opt-in `web_select`), a reply,
restored evidence and minimal results before reads. `WEB_TOKEN_BUDGET` refuses a batch that cannot fit.
`WEB_TOOLS_WITHHELD` reserves room to answer after evidence.
Truncated digests keep passages. Discoverer gaps distinguish inspected passages from unread records.
Signer rows select unique spans or quote separate attribution.
Chronology requests retain both publication-date rows; full inventories report
missing dates without discarding facts. A matching notice can establish added affiliations. Before-and-after claims quote both records.
Typed publication-correction loops admit three distinct whole passages per URL, six overall, including
rereads and digests. With a finite completion budget, they reserve half (up to the reply cap) for planning and synthesis.
First-call usage calibrates restored evidence. Off by default, `web.run_limits` counts searches and reads before
dispatch. Excess calls return `WEB_RUN_BUDGET`. On exhaustion, [server loops](CONSOLE.md#71-sessions-and-bounded-chat-continuation)
reserve one answer turn within their caps. See [config](../assets/config.default.yaml) for `when_asked` and
[Models](MODELS.md) for the loaded window.
Standalone research discovery (shipped 1,200 seconds) and synthesis
(shipped 1,800 seconds) have separate deadlines; discovery also bounds
pages, bytes, per-origin reads and time. Account, URL policy and
web rechecks after waits limit dispatch and delivery. See
[config](../assets/config.default.yaml) for active defaults and ranges.

Fixtures cover provider fallback, batch refusal, revocation, refresh and receipt reuse.
Verify live providers, costs and semantics separately. See [invariants](../INVARIANTS.md#public-web-evidence-requires-current-content-permission).
