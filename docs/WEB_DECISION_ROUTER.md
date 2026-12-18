# Web decision router

## Routing design

Loops inherit [goal web mode](CONSOLE.md#71-sessions-and-bounded-chat-continuation). Notes
withhold search until outside sources are requested. Sources supply publication dates.
Standalone [research](SECURE_RESEARCH.md#fetch-discovery-and-research) runs separately.
[Chat observation](SECURE_RESEARCH.md#chat-capture-for-offline-evaluation) never changes routing.

Revision comparisons retain dates plus requested issue dates, probabilities and original funder roles.
Disclosures keep collaboration sentences (up to 600 characters) with actor and capacity context;
dated revisions can continue split sentences.

## Behavior and limits

### Provider selection

`web.search.provider: auto` picks active Tavily, then SerpAPI, then public
Google; `tavily`, `serpapi` and `google-public` force one.
Fallback follows that order, SerpAPI only when keyed; both switches ship
true. Hops share one search slot and `web.request_seconds` deadline;
cooling hops take none, and a cooling keyed hop may be skipped. The public hop gets
its pacing wait plus one second if possible.
Transport/DNS failure (a 0.0.0.0/:: block counts), timeout,
non-200, paid quota or unavailable units can fall back. Clean zero
results, valid rows, other private answers and missing or rejected keys end
the search. Public Google paces at least three seconds; challenge, block and
quota refusals pause a provider (600 seconds; paid quota until the next clock hour).
`WEB_SEARCH_COOLDOWN` sends nothing. Public Google refusals show capped
providers and UTC resets; a URL-policy refusal of the fallback returns the
keyed failure. Blocks override allow rules. Refusals and `/web status` offer
`/web unblock` for fully blocked Google. Forced `google-public` offers no key.
Status shows public Google permission. `search_selection` identifies primary and
automatic selection. [Pending imports](INSTALL.md#supported-managed-keys) stay withheld.
Audit records fallback hops and SerpAPI bursts.

Paid hops reserve units before dispatch in `tools/web_units.sqlite`. Restart-only
ceilings per home and UTC day ship 30 Tavily credits, 8 SerpAPI searches and 30
Firecrawl credits across turns, jobs, CLI and restarts. An unavailable ledger
refuses paid dispatch. Only unsent requests release reservations. Local
caps are not provider balances.

Listings carry rank, title, URL, snippet and bounded metadata, honor `site:`
and `-site:`, and exclude answer boxes, AI overviews, knowledge graphs and
Tavily answers; SerpAPI spelling and related queries grant no reads. A leaked
provider key refuses the listing. Providers get only query, count and their own
key, Firecrawl only the URL; neither gets chat.
Opt-in typed selection (`web.typed_selection`) defers sibling searches after
candidate IDs arrive. Deferred calls consume tool slots; remaining searches
can refine ambiguous listings, then listings offer selection or abstention
while reads remain. Loops keep `result_reads.max_urls` recent IDs across turns;
chat IDs expire each turn; reads recheck authority.

### Read authority and fallback

An administrator's own listings grant exact result URLs for the turn or
`/loop` run under `web.search.result_reads` (off only via literal false);
`max_urls` ships 20, later rows carry `needs_url_permission`, and `arxiv_pdf`
adds a listed abstract's PDF. Operators use URL policy only. A model-composed
URL that only a wildcard rule or denylist mode allows needs live administrator
approval (`web.fetch_provenance`); `/loop`, JSON and other-role turns get
`WEB_FETCH_COMPOSED`. Grant scope, rechecks and what counts as composed follow
[content permission](../INVARIANTS.md#public-web-evidence-requires-current-content-permission).

[Direct fetch](SECURE_RESEARCH.md#fetch-discovery-and-research) can follow
up to three permitted HTTPS redirects. Cite the final page.

Opt-in Firecrawl retries original URLs after 403/429/503, oversize bodies,
script shells (text under 200 characters and 5% of markup), or textless,
over-limit or malformed PDFs. Busy, encrypted, timed-out or failed PDF workers
stay local. Uncached Markdown (`maxAge: 0`, `storeInCache: false`, ten PDF pages)
reserves 11 units, the daily minimum. `web.firecrawl.max_per_hour` defaults to
20. Unsent reads release slots. Success requires unchanged URLs and returns
`via: firecrawl` without links.

Failed fallbacks preserve pinned errors or thin pages and both outcomes
(`web_fetch_fallback` audit). Refused redirects and 4xx except 408/429 recur
unsent for one Firecrawl hour or within `/loop` when no fallback could differ.
`WEB_FALLBACK_CAP` means local hourly/daily limits (daily emits
`web_units_refused`). `WEB_FALLBACK_QUOTA` means provider 402/429.

### Passage selection and loop carryover

[Evidence selection](../src/server/chat_web/evidence.rs) uses focused BM25
queries: at most three passages per read, two per page across pages, and
receipts over whole passages. Markdown headings end dated-revision continuations.
Revision quotes may span adjacent passages of one snapshot in either order. Facts retain assigned evidence IDs, including affiliation pairs.
Edition titles and URLs use source metadata; volume and issue may cite the full publisher citation; issuers cite the notice; affiliation evidence may add the same author’s corrected list and heading.
Omitted `refresh` favors fresh goal cache, else reads refresh; `true`
refreshes once per page per turn; `false` permits policy-checked reuse.
[Offline capture](SECURE_RESEARCH.md#chat-capture-for-offline-evaluation) labels cache reuse `cached-passages` and goal context `restored-passages`.

A useful changed batch gets a digest of up to 1,024 tokens before the
next decision; invalid digest JSON keeps valid passages and shows the failure.
Quotes must match supplied passages except whitespace; one over 160 characters drops its
claim. Quotes still need semantic review.
Each run starts empty and keeps nine latest URL/hash references (three
passage IDs each), sixteen queries and one validated packet. Restore checks permissions,
age and hashes and maps citations to URLs. `web.carry_forward_sources` lists
permitted earlier URLs and queries from `web_sources`.

Batches are validated before dispatch, bounds fail per call and overflow returns
`WEB_TOOL_LIMIT`. Overflow or total failure withdraws tools, except opt-in typed selection
can retry an overlong fetch focus: repeating it next round shortens the focus,
rechecks authority and spends another read.
Empty answers get one tools-off retry; loops keep passages across inference failures.
After a successful read, `WEB_FINAL_EMPTY` can count toward loop failure limits; a counted loop uses its last turn for a complete answer with gaps. Per-call failures stay visible.
`GOAL_DONE` reports unverified completion and, for opt-in publication revisions with retained passages,
requests one tools-off synthesis within remaining limits.

### Budgets and verification

Shipped budgets (`web.total_tokens` 28,000, `web.evidence_tokens` 6,000, `web.chat_tool_calls` 30) fit a verified 32,768-token window and reserve room for offered tools (including opt-in `web_select`), a reply,
restored evidence and minimal results before reads. `WEB_TOKEN_BUDGET` refuses a batch that cannot fit.
`WEB_TOOLS_WITHHELD` reserves room to answer after evidence; truncated digests keep passages. Discoverer gaps distinguish inspected passages from unread records.
Signer rows select unique spans or quote separate attribution; notice salary needs the same author’s update and payer; corrected quotations keep publisher framing.
Chronology requests keep both publication-date rows; full inventories report
missing dates without discarding facts; before-and-after claims quote both records.
Typed publication-correction loops admit three distinct whole passages per URL, six overall, including
rereads and digests. A finite completion budget reserves half (up to the reply cap) for planning and synthesis.
First-call usage calibrates restored evidence. Off by default, `web.run_limits` counts searches and reads before
dispatch; excess calls return `WEB_RUN_BUDGET` and [server loops](CONSOLE.md#71-sessions-and-bounded-chat-continuation)
reserve one answer turn within their caps.
Standalone research has discovery (1,200 seconds, search slot held) and synthesis (1,800 seconds) deadlines;
discovery also bounds pages, bytes and per-origin reads. Ranges and
`tool_offer: when_asked`: [config](../assets/config.default.yaml).

Fixtures do not verify live providers, costs or semantics
([invariants](../INVARIANTS.md#public-web-evidence-requires-current-content-permission)).
