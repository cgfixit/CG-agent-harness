# Web decision router

## Routing design

Loops inherit [goal web mode](CONSOLE.md#71-sessions-and-bounded-chat-continuation). Notes
withhold search until outside sources are requested. Sources supply publication dates.
Standalone [research](SECURE_RESEARCH.md#fetch-discovery-and-research) runs separately.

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

Chat asks models to honor source limits and requested fallbacks.
After failed reads, retries distinguish unread URLs from evidence.
Verify receipts independently.

Admin listings grant exact URLs per turn or `/loop` run (`web.search.result_reads`,
off only via literal false). `max_urls` defaults to 20. Later rows carry
`needs_url_permission`. `arxiv_pdf` adds listed abstracts' PDFs. Operators need URL policy.
Composed URLs relying on wildcards or denylist mode require live admin approval
[`web.fetch_provenance`](../INVARIANTS.md#public-web-evidence-requires-current-content-permission).
`/loop`, JSON and other roles get `WEB_FETCH_COMPOSED`.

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

[Focused BM25](../src/server/chat_web/evidence.rs) selects up to three passages
per read, two per page across pages. Receipts cover whole passages.
Markdown headings end dated-revision continuations.
Revision quotes may span adjacent passages of one snapshot in either order. Facts retain assigned evidence IDs, including affiliation pairs.
Edition titles and URLs use source metadata; volume and issue may cite the full publisher citation; issuers cite the notice; affiliation evidence may add the same author’s corrected list and heading.
Omitted `refresh` permits reuse only after delivery within that loop.
`true` refreshes once per URL per turn. `false` permits policy-checked reuse.

[Capture and observation](SECURE_RESEARCH.md#chat-capture-for-offline-evaluation)
distinguish `cached-passages` (reuse) and `restored-passages` (goal context).
Neither requires fresh HTML. Google challenges can supply HTML without listings.
Observation preserves routing. For successful calls, compare delivery
`web_observation` hashes against fitted bytes by turn and channel. Missing scans
leave coverage unknown. Time scans separately.

Useful batch changes trigger a digest (maximum 1,024 tokens) before decisions.
Invalid digest JSON preserves passages and reports failure. Quotes require semantic review
and exact passage matches except whitespace. Quotes over 160 characters drop their claims.
Runs start empty, retaining nine latest URL/hash references (three passage IDs each),
sixteen queries and one validated packet. Restore validates permissions, age and
hashes, mapping citations to URLs. `web.carry_forward_sources` lists
permitted earlier URLs and queries from `web_sources`.

Harness validates batches before dispatch. Bounds fail per call. Overflow
(`WEB_TOOL_LIMIT`) or total failure withdraws tools. With opt-in typed selection,
retrying an overlong fetch focus next round shortens it, rechecks permission
and spends another read.
Empty answers retry once without tools. Loops retain passages across inference
failures. `WEB_FINAL_EMPTY` increments `tool_failures` despite successful reads.
Recovery resets the streak, preserving per-call errors.
Counted loops request answers identifying gaps on their last turn.
`GOAL_DONE` reports unverified completion and, for opt-in publication revisions with retained passages,
requests one tools-off synthesis within remaining limits.

### Budgets and verification

Defaults (`web.total_tokens` 28,000, `web.evidence_tokens` 6,000, `web.chat_tool_calls` 30)
fit 32,768 tokens including tools (optional `web_select`), reply, restored evidence and minimal results.
`WEB_TOKEN_BUDGET` refuses oversized batches. `WEB_TOOLS_WITHHELD` reserves reply space.
Truncated digests keep passages. Discoverer gaps distinguish inspected from unread records.
Signers need unique spans or separate attribution. Salary needs the author’s update and payer.
Corrected quotations preserve publisher framing. Chronologies retain both publication dates.
Inventories flag missing dates without dropping facts. Before-and-after claims quote both records.
Typed publication corrections allow three distinct whole passages per URL, six overall,
including rereads and digests. Finite completion budgets reserve half (reply cap applies)
for planning and synthesis. First-call usage calibrates restored evidence.

Result-title queries favor the first marked, numbered entry. In chat, identical cached selections
return `already_delivered` without repeating passages or receipts. Truncated answers still fail.
`/api/chat` includes successful read metadata in `detail.details.web_reads`.

Optional `web.run_limits` counts searches and reads before dispatch.
Excess calls return `WEB_RUN_BUDGET`. [Server loops](CONSOLE.md#71-sessions-and-bounded-chat-continuation)
reserve one answer turn.
Standalone discovery (1,200 seconds, search slot held) limits pages, bytes and per-origin reads.
Synthesis allows 1,800 seconds. See [config](../assets/config.default.yaml) for ranges and
`tool_offer: when_asked`.

Fixtures do not verify live providers, costs or semantics
([invariants](../INVARIANTS.md#public-web-evidence-requires-current-content-permission)).
