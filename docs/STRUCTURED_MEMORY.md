# Structured memory contract

## Two memory systems

Pinned notes (`memory/notes.json`) are home-wide (`/memory on`).
The structured store (`memory/structured.sqlite3`) owns account-private
facts, pending proposals, episodes and runs; only active, eligible facts
enter model context, and changing a fact takes a human decision. Uploaded notes have a separate [corpus](MEMORY_GUIDE.md#what-counts-as-memory).

## Gates

All nine `structured_memory.*` flags ship true; missing and quoted values
are off. The store opens with `enabled: true` at restart; administrators can
then override sub-gates live (`/memory <name> on|off`).
`memory/structured_gates.json` saves an override before it applies (a failed
save changes nothing); malformed override state fails startup.

YAML gate → slash name (prerequisite): `episode_capture` → `capture`;
`explicit_recall` → `recall`; `retrieval`; `auto_retrieval` →
`auto-retrieve` (`retrieval`); `consolidation`; `auto_consolidation` →
`auto-consolidate` (`consolidation`); `auto_suggest_chat`,
`auto_suggest_coding` → `auto-suggest-chat`, `auto-suggest-coding`
(`episode_capture`).

## Prompt budget

Pins and facts share 4,800 characters with separators (5% of the
compaction trigger); `pinned_prompt_chars` reserves 1,500 and
`selected_fact_prompt_chars` 3,300. Either alone gets 4,800.
Selections precede matches. Drops: `over_budget`, `reserved_marker`.

## Completion suggestions

`completion-suggestions-v2` keeps bounded redacted evidence in RAM.
After recall, chat scans both roles but uses only user evidence.
Chat rechecks permission before capture and enqueue. Coding uses instructions
and projected `pending_decision` metadata without files, stdout or logs.
Coding insights name the projected repository.
`/loop` requires the human goal and a standalone `GOAL_DONE` line,
which proves nothing.

The exact local model and `suggestion_mode` must be in
`suggestion_supported`: a missing list supports nothing, only Ollama
normalizes bare names to `:latest`, and an explicit `"*"` lifts the model
restriction. An invalid list or unsupported pair refuses with a reason.
Generation is local JSON without tools, web or recalled facts, even with
a cloud chat model.

Candidates must pass schema, source membership, sensitivity, confidence and
fact bindings; duplicates of facts and of pending or rejected proposals are
dropped. Full capacity refuses generation or trims a batch to free slots. A
run yields pending `session_summary` or `insight` proposals, leaving the
episode's human summary and consolidation state alone.

After scanning and redaction, roles share `suggestion_max_input_chars`,
lending unused space. Truncated roles send separate beginning and ending
excerpts. Receipts count retained and total characters per role when known.

One generation serves a [bounded queue](../assets/config.default.yaml)
(`idle` → running → done, failed or cancelled). Chat preempts and requeues.
Clear, cancellation and expiry discard inputs. Restart records interruptions
without replay, preserving proposals. Temperature-zero JSON has bounded output.
Empty lists succeed. Suggestion errors never fail originating work.

## Ownership

Operations use the signed-in account ID (`local` without accounts);
administrators get no cross-owner access. Episode IDs and turn references
are opaque; episodes hold bounded metadata. The human `semantic_summary`
comes from `/memory remember` or the summary route. TTL and quotas prune
oldest first, sparing episodes pending proposals cite. Sessions Clear prunes
derived episodes only with explicit `delete_derived_episodes`.
`GET /api/structured-memory/episodes?latest_completed=true` picks the
latest completed episode before listing bounds. A manual summary needs a
nonblank reason, passes bounds and scanning, and works with capture off
while the row exists.

## Proposal contract

Propose creates pending state; apply, reject, direct add and deactivate
need confirmation and a reason; decisions also take `revision` and boolean
`apply`. Apply checks owner, proposal revision and fact revision/digest in one
immediate transaction, applying once. Fact content
and category pass the core injection scanner on create, propose and apply; a
refused apply leaves the proposal pending. The scanner knows only core
patterns; recalled content stays untrusted. Mutations deny unknown fields.
Updates without `category` keep it. Confirmation authorizes the write;
confidence and source IDs do not.

## Explicit recall

Pick a fact's `id` and `expected_revision` for a session, one chat or a
preview; assembly rechecks owner, active state and revision. Local
chat fences facts before the new message, outside stored history, with
pinned notes in the system prompt; `/loop` puts both there. Cloud chat
excludes memory.

## FTS retrieval

A contentless, Porter-stemmed FTS5 index tracks active facts; bounded,
quoted tokens keep input out of MATCH syntax.
Explicit searches match all terms whole, refusing over
`max_retrieval_tokens` words; `/search` returns candidates only.
`retrieve: true` or `/memory retrieve` force-includes rechecked hits
for one turn. `auto_retrieval` adds top hits unpicked matching a meaningful
term in the message's first 4,096 characters, skipping filler and words
over `max_retrieval_token_chars`, keeping the longest `max_retrieval_tokens`.
`max_retrieval_results` bounds both paths.
Busy or corrupt chat retrieval fails soft, naming its class in
`retrieval_error` and audit `structured_memory_retrieval_failed`.
`/facts?q=…` is a literal substring lookup. Enabling retrieval reindexes.

## Consolidation

Manual runs take chosen episodes; auto runs need an eligible, nonblank
human summary and idle model. Extraction uses only local episode evidence
(no tools, web or recalled facts), yielding pending proposals. Owner,
sorted episode IDs and consolidator version make completed batches
idempotent until a summary changes. Failed, cancelled or interrupted batches need a manual retry,
except eligible owner-retired work when the account returns.

## Threat model (at rest)

Private permissions and no-follow checks protect the plaintext database.
Owner-scoped export is escaped, bounded HTML. Audit omits content and
reasons.

## HTTP surfaces

[Routes](API_ROUTES.md#structured-memory-account-private) live under
`/api/structured-memory` and answer `no-store`. Episode summary, delete and
purge need confirmation and a reason; proposing and starting
consolidation are suggestion operations.
`/api/sessions/{id}/structured-facts` stores explicit selection.

## Rollback

A gate off stops its path and keeps rows; export or purge needs an open
store. Schema v5 rebuilt the index for stemming; older binaries refuse it.

## Verify

Fixture tests (`tests/structured_memory*.rs`) measure binding, recall,
rejection and retention on synthetic data; live model quality needs its
own evidence.
