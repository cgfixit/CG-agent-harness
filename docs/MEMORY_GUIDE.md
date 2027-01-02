# Memory: save, suggest, review and retrieve

## What counts as memory

| Surface | Scope and use |
|---|---|
| Session history | Account-owned; the selected session adds bounded recent messages. |
| Pinned notes | Shared-home `memory/notes.json`, included when `/memory on`. |
| Uploaded notes | Markdown, text or PDF (**Memory → Manage uploaded notes**). Uploads recheck ownership. Local excerpts exclude over-limit notes and count other omissions. |
| Persona | Shared-home `soul.md`, controlled by `/soul on\|off`. |
| Structured memory | Account-owned facts, proposals and episodes; only eligible facts enter prompts. |

Recalled text is untrusted background ([contract](STRUCTURED_MEMORY.md),
[commands](CONSOLE.md#78-slash-command-quick-reference)).

## Pinned notes

Administrators manage pins: `/memory add <note>` saves literal text;
`/memory on|off` includes or excludes (keeping) notes; `/memory forget <id>` removes one, `/memory clear` all. The store
holds 20 notes of up to 500 characters, sharing the
[prompt budget](STRUCTURED_MEMORY.md#prompt-budget) with structured facts.
`/memory` (administrators) and `/prompt` show inclusion.

## Enable in an existing home

Fresh homes seed every structured-memory gate on; old homes keep theirs.
Set `structured_memory.enabled: true` in the home `config.yaml`, restart,
set the [sub-gates](STRUCTURED_MEMORY.md#gates), and read effective settings
and `config_drift` from `GET /api/structured-memory`. Saved administrator overrides
beat sub-gate YAML.

## Automatic suggestions and review

Requires store, capture, source permission and a [supported](STRUCTURED_MEMORY.md#completion-suggestions)
local model. Chat rechecks access before queuing. **Memory** counts drafts.
Review text, source, action and fact there or via `/memory proposals`.
**Save memory** or **Dismiss** needs a reason. [Review](STRUCTURED_MEMORY.md#proposal-contract)
stale revisions again. **Suggestion activity** shows failures, expiry,
empty results and partial checks. Long inputs can lose the middle.

## Save a fact manually

`/memory save <fact> :: <reason>` confirms a private `manual` fact write;
it needs only the store. Plain chat cannot confirm a save (it may
become a proposal).

## Summarize and consolidate episodes

`/memory remember <summary> :: <reason>` attaches a human summary to the
latest completed episode. `/memory consolidate <episode-id...>` asks the
local model for proposals from those episodes. Idle consolidation needs
summarized episodes, which completion suggestions never fill.
Saving a proposal may create or change a fact.

## Retrieve and inspect

- `/memory facts` lists facts. **Use in this session** pins an ID and revision.
- `/memory search <query>` lists candidates. `/memory retrieve <query>` requests matches once.
- Automatic retrieval matches message terms. Both paths recheck
  ownership, activity and revision.
- Chat, `/loop` and `/prompt` report whole facts included and reasons for omissions.
  Preview cannot predict future queries.

## Turn automation or the store off

Administrators switch off `capture`, `auto-suggest-chat`,
`auto-suggest-coding`, `auto-consolidate` and `auto-retrieve` with
`/memory <gate> off`. `enabled: false` plus restart closes the store,
deleting nothing. Sessions Clear removes owned uploaded notes and cancels
chat suggestions; optional `delete_derived_episodes` also removes eligible
episodes. Facts, proposals and pinned notes survive.
