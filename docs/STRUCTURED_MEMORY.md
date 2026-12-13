# Structured memory contract

## Two memory systems

Pinned notes (`memory/notes.json`) are home-wide and toggled by
`/memory on`. The structured store (`memory/structured.sqlite3`) owns
account-private facts, pending proposals, episodes and runs; only its
active, eligible facts enter model context, and fact mutation requires a
human decision. Uploaded notes have a separate [corpus](MEMORY_GUIDE.md#what-counts-as-memory).

## Gates

All nine `structured_memory.*` flags ship true. Missing and quoted values are
off. Opening the store requires `enabled: true` at restart; administrators
can then override sub-gates live (`/memory <name> on|off`).
`memory/structured_gates.json` saves the override before it takes effect (a
failed save changes nothing); malformed override state fails startup.

| YAML gate | Slash name | Additional prerequisite |
|---|---|---|
| `episode_capture` | `capture` |  |
| `explicit_recall` | `recall` |  |
| `retrieval` | `retrieval` |  |
| `auto_retrieval` | `auto-retrieve` | `retrieval` |
| `consolidation` | `consolidation` |  |
| `auto_consolidation` | `auto-consolidate` | `consolidation` |
| `auto_suggest_chat` | `auto-suggest-chat` | `episode_capture` |
| `auto_suggest_coding` | `auto-suggest-coding` | `episode_capture` |

## Prompt budget

Pinned notes and facts share 3,000 body characters. When both are present,
`pinned_prompt_chars` and `selected_fact_prompt_chars` reserve their portions
(shipped 1,500 each); one source alone may take the full budget.

## Completion suggestions

`completion-suggestions-v1` keeps bounded, redacted completion input in RAM.
Chat stages after persistence; coding stages the submitted instruction and
projected metadata after an eligible shim result (including
`pending_decision`), never file bodies, stdout or tool logs. In `/loop` only a
reply with a standalone `GOAL_DONE`, paired with its human goal, qualifies;
the marker verifies nothing.

The exact local model and `suggestion_mode` must be in
`suggestion_supported`; a missing list supports nothing, and only Ollama
normalizes bare names to `:latest`. An explicit `"*"` opts out of the model
restriction. Invalid lists or unsupported pairs refuse generation with a
reason. Suggestions use local JSON generation without tools, web or recalled
facts; a cloud chat selection still uses the local backend.

Candidates must satisfy schema, source membership, sensitivity, confidence
and fact bindings; duplicates of facts and pending or rejected proposals are
filtered. Full capacity refuses generation or trims a batch to free slots.
Successful runs create pending `session_summary` or `insight` proposals and leave the
episode's human summary and consolidation state alone.

Receipts distinguish queued, running, done, failed and cancelled
outcomes; accepting a queue entry records a metadata-only `idle` receipt.
Chat preempts active generation and requeues it. Clear, cancellation and
expiry discard input. Restart marks lost input or interrupted inference
without replay; pending proposals persist. The queue bound
([configuration](../assets/config.default.yaml)) counts waiting inputs plus
at most one active generation, and capacity is checked before model calls.
Generation uses temperature zero and bounded output; a valid empty candidate
list completes the run. Model, schema and storage errors stay separate from
the originating work.

## Ownership

Each operation uses the authenticated account ID, or `local` when accounts
are disabled; administrators have no cross-owner read or mutation grant.
Episode IDs and turn references are opaque; episodes hold
bounded metadata. Human `semantic_summary` comes from `/memory remember`
or the summary route. TTL and quotas prune oldest first, preserving episodes
referenced by pending proposals. Sessions Clear prunes derived episodes only
with explicit `delete_derived_episodes`.
`GET /api/structured-memory/episodes?latest_completed=true` selects the
owner's latest completed episode before listing bounds. A manual summary
needs a nonblank reason, passes bounds and scanning, and works with capture
off while the completed row exists.

## Proposal contract

Propose creates pending state. Apply, reject, direct add and deactivate
require confirmation and a reason; decisions also take `revision` and
boolean `apply`. Apply checks owner, proposal
revision and affected fact revision/digest in one immediate transaction and
applies once. Fact content and category pass the core injection scanner on
create, propose and apply; a refused apply leaves the proposal pending.
Scanner coverage is limited to core patterns, so treat recalled content as
untrusted even when it passes. Mutations deny unknown fields. Direct
confirmation supplies authority to write the fact; confidence and source
IDs only describe the draft.

## Explicit recall

Select a fact's `id` and `expected_revision` on a session, one chat or a
prompt preview; assembly rechecks owner, active state and revision. Local
chat fences facts before the new message, outside stored history, and puts
pinned notes in the system prompt; `/loop` puts both there. Cloud chat
excludes memory.

## FTS retrieval

Contentless, Porter-stemmed FTS5 indexes active facts and co-updates on mutation; bounded,
quoted tokens keep input out of MATCH syntax. Explicit searches match all
selected terms, and `/search` returns candidates only. `retrieve: true` or
`/memory retrieve` force-includes rechecked candidates for one turn.
`auto_retrieval` can include top hits without an explicit pick, matching
any meaningful term in the message: filler words and words over
`max_retrieval_token_chars` are skipped and the longest
`max_retrieval_tokens` terms kept. `max_retrieval_results`
bounds both paths. Busy or corrupt retrieval fails soft for chat; audit
records status and counts. `/facts?q=…` is a separate literal substring
lookup. Enabling retrieval rebuilds indexes from active facts.

## Consolidation

Manual runs take selected episodes; auto runs require an eligible,
nonblank human summary and idle model access. Extraction uses only local
episode evidence, without tools, web or recalled facts, and yields pending
proposals.
The owner, sorted episode IDs and consolidator version key make completed
batches idempotent. Failed, cancelled or interrupted batches need manual
retry, except eligible owner-retired work when the account returns.

## Threat model (at rest)

Private permissions and no-follow checks protect the plaintext database. Owner-scoped export is escaped, bounded HTML. Audit excludes
content and reasons.

## HTTP surfaces

[Routes](API_ROUTES.md#structured-memory-account-private) sit under
`/api/structured-memory` and answer `no-store`. Episode summary, delete and
purge also need confirmation and a reason; proposing and starting
consolidation are suggestion operations.
`/api/sessions/{id}/structured-facts` stores explicit selection.

## Rollback

Turning a gate off stops its path and keeps rows; export or purge
needs an open store. Schema v5 rebuilt the index for
stemming; older binaries refuse a v5 store.

## Verify

Fixture tests (`tests/structured_memory.rs`, `tests/structured_memory_phase7.rs`)
measure binding, recall, rejection and retention on a synthetic corpus.
Live model quality requires separate evidence.
