# Memory: save, suggest, review and retrieve

## What counts as memory

| Surface | Scope and use |
|---|---|
| Session history | Account-owned exchanges. The selected session contributes bounded recent messages. |
| Pinned notes | Shared-home `memory/notes.json`, included when `/memory on`. |
| Uploaded notes | Account-owned Markdown, text or PDF in **Memory → Manage uploaded notes**. Local prompt retrieval uses excerpts. |
| Persona | Shared-home `soul.md`, controlled by `/soul on\|off`. |
| Structured memory | Account-owned facts, pending proposals and episodes. Only eligible facts enter prompts. |

Recalled text is untrusted background. See the
[structured-memory contract](STRUCTURED_MEMORY.md) and [commands](CONSOLE.md#78-slash-command-quick-reference).

## Pinned notes

Administrators manage pins. `/memory add <note>` saves literal text;
`/memory on` includes notes in later turns across sessions and `/memory off`
excludes them while keeping them. `/memory forget <id>` removes one note and
`/memory clear` removes all. The store holds 20 notes of up to 500
characters each and shares the [prompt budget](STRUCTURED_MEMORY.md#prompt-budget)
with structured facts. `/memory` and `/prompt` show status and inclusion.

## Enable in an existing home

Fresh homes seed all structured-memory gates on; older homes keep their
settings. To open the store, set `structured_memory.enabled: true` in
the home `config.yaml`, restart, set the
[sub-gates](STRUCTURED_MEMORY.md#gates) and check `GET /api/structured-memory`
for effective settings and `config_drift`. Persisted administrator
overrides take precedence over sub-gate YAML.

## Automatic suggestions and review

Store, capture and the chat or coding source gate must be on, and the
local model must be [supported](STRUCTURED_MEMORY.md#completion-suggestions).

Open **Memory** or `/memory proposals`. Review text, source, action and any
affected fact, enter a reason and use **Save memory** or **Dismiss**; a
stale revision requires another review ([contract](STRUCTURED_MEMORY.md#proposal-contract)).
**Suggestion activity** shows failures, expiry or empty results. Queued
input is RAM-only.

## Save a fact manually

`/memory save <fact> :: <reason>` confirms a private `manual` fact write.
It requires only the store. Ordinary chat text cannot confirm a save;
with suggestions on it may become a proposal.

## Summarize and consolidate episodes

`/memory remember <summary> :: <reason>` attaches a human summary to the
latest completed episode. `/memory consolidate <episode-id...>` asks the
local model for proposals from selected episodes. Idle consolidation requires summarized episodes; completion suggestions
do not fill the human summary. Saving a proposal can create or change a
fact.

## Retrieve and inspect

- `/memory facts` lists saved facts; **Use in this session** selects a
  fact ID and revision.
- `/memory search <query>` lists FTS candidates without injecting them.
- `/memory retrieve <query>` force-includes eligible matches for one chat.
- Gated auto retrieval can match meaningful terms in a local message.
  Retrieval is lexical. Owner, active state, revision and budget are rechecked.
- `/prompt` previews `structured_facts.injected` and `dropped`.

## Turn automation or the store off

Administrators can switch off `capture`, `auto-suggest-chat`,
`auto-suggest-coding`, `auto-consolidate` and `auto-retrieve` with
`/memory <gate> off`. `enabled: false` plus restart closes the store
without deleting it. Sessions Clear removes owned uploaded notes
and cancels chat suggestions. The optional `delete_derived_episodes` also
removes eligible episodes. Facts, proposals and pinned notes survive.
