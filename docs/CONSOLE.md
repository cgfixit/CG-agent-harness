# Chat, soul, skills and slash commands

## 7. Chat, soul, skills and goals

Start with `/status`, `/model`, `/tools` and `/prompt`. Chat and bounded
continuation use local context and permitted tools. A reply confers no
shell, file, account or repository authority. `/agent` is the separate
[coding workflow](CODING_PIPELINE.md).

### 7.1 Sessions and bounded chat continuation

A session owns its saved goal, transcript, skills, style, pins and selected
facts. New sessions keep home-wide persona and pinned notes, and the
account's web selection. Switching stops chat and discards stale replies.
**Clear my session history** removes
owned sessions, attachments and uploaded notes after confirmation.
Derived episodes need a separate explicit choice. Private export and
backups may outlive deletion. Session storage keeps the first exchange
or summary plus bounded newer whole exchanges (500 stored message limit).
Composer Up-arrow recall is separate from model history and keeps up to 50
lines. Managed-key commands keep only the key name.

`/goal [--web off|fetch|all] <text>` saves the goal and mode. Use `off`
to exclude web tools/context or `fetch` for reads without search.
`web.goal_web_default` chooses the unspecified mode.

`/loop [auto] [--web off|fetch|all] [n] [text]` continues local chat.
Bare `/loop` defaults to three turns. Text sets a goal. Auto starts after
five seconds. Use `/loop stop` to cancel. The last turn requests a complete answer.
Goal changes, repeats, turn/token caps and consecutive failures can end a run.
A final non-empty `GOAL_DONE` line signals model-reported completion.
At `web.run_limits`, the server requests a tools-off answer within the remaining caps.
Opt-in publication corrections also finish at their [completion reserve](WEB_DECISION_ROUTER.md#budgets-and-verification) or after `GOAL_DONE` with retained passages.
Tuned replies obey the chat reply cap. Two unlimited caps warn.
See [reloadable limits](INSTALL.md#reload-limits-without-a-restart).

When `/api/status` advertises `server_loop`, eligible auto runs survive
the tab, persist run state under `loops/` and recheck the owner per turn.
Reattach through `/api/loop/status` and `/api/loop/events/{run_id}`.
Loops wait out a bounded rate-limit delay; a server run's failed turn
retries after a doubling pause.
Attachment and manual loops run in the browser. Each turn has its own `web.run_limits` counters.
Server loops wait up to
two hours for a busy model. Ordinary chat refuses busy immediately.
Restart does not resume loops. To code from a goal use
[goal staging](CODING_PIPELINE.md#94-stage-a-session-goal-as-a-coding-task).

#### Search and export session transcripts

**Search my transcripts** uses `POST /api/sessions/search` with a
query up to 200 characters, matched locally as literal case-insensitive
phrases. The per-owner index reads at most 200 sessions and 2,000,000
bytes and returns at most 16 hits, two per session. A session or account
switch discards stale results. **Export .md** uses
`GET /api/sessions/{session_id}/export`, writes private Markdown under
`exports/` and offers a download, with attachment metadata only. Both are
owner-scoped and guarded.

### 7.2 Default soul, effective prompt and persona editing

Fresh homes leave `soul.md` unset. `/soul edit` previews bounded text,
then saves with reason, confirmation and revision checking.
`/soul history` lists administrator backups. `/soul propose` stages text
for `/soul review <id>`, then `apply` or `reject` with a reason. A stale
revision refuses. After an interruption, a private pending-apply marker lets
reconciliation compare saved content with the candidate and prior revision
to decide applied, pending or interrupted; preserve the marker, document and
backups during repair. Backups and proposals keep at most 32 records.

`/prompt` previews the next local turn. The system prompt includes
enabled persona, style, selected skills, goal, pinned notes and chosen
web context as applicable. Local chat fences dynamic web receipts,
selected/retrieved facts, manual excerpts, attachments, uploaded notes
and staged diagnostics before the new message. That turn context counts
toward the prompt and is excluded from saved history. Loop turns carry it
in their system prompt. Context is untrusted and reflects current gates.
`diagnostics.self_knowledge` and `diagnostics.live_state` add the bundled
self-manual and live status.
Preview is private, `no-store` and local-chat only.

### 7.3 Runtime skills and Codex development skills

Place optional prompt skills under `<home>/skills/<id>/SKILL.md` and use
`/skill use <id...>`. This replaces the session's selection, up to four
directory IDs. Files must be readable, bounded and valid.
`/skill status` reports the last successful snapshot's hashes. Repository
[development skills](../AGENTS.md#project-skills) are separate.

### 7.4 Customize response style

`/style <name>` selects a session preset.
See [shipped styles](../data/styles/). A private `styles/<name>.md`
overrides that preset. `/prompt` reports omissions or load errors.
Style changes presentation within policy.

### 7.7 Tools and connectors: available versus catalog-only

`/tools` separates registration, enablement and readiness.
`/tools mcp` shows [declared MCP grants](MCP.md#outbound-client-capabilities)
without calling them. `/connectors` and `/registry` list inventory only.
Local chat and loops can use eligible [search and fetch](WEB_DECISION_ROUTER.md).
Admin or auditor `/diag` reads bounded logs; opt-in `diagnostics.model_tool`
(ships off) offers them to plain local chat turns when the model supports
tools. Browser tasks, MCP, netconnect and coding each have their own
guarded entry points.

### 7.8 Slash-command quick reference

Commands are single lines parsed by the server. Suggestions and composer
inserts execute nothing. Unknown or malformed fixed commands refuse.
Exact `/loop stop` can cancel even when the parser is unavailable.
Memory requires an exact command. `save` and `remember` split the reason
at the last `::`. For web queries, `--` ends flag parsing.

| Command family | Supported use |
|---|---|
| `/agent [help]` | Coding command help ([workflow](CODING_PIPELINE.md)). |
| `/analytics` | Read session, spend and coding analytics. |
| `/api`, `/api set <KEY> <value>`, `/api clear <KEY>` | Manage a supported credential. |
| `/browse <site> [site ...] <task>` | Administrator browser task on the named sites only; **Page request details** lists others, and a redirect needs its exact origin granted ([browser use](Browser-Use.md)). |
| `/clear` | Clear display, staged reviews and continuation. |
| `/connectors` | Connector catalog; activates nothing |
| `/diag [status]`, `/diag audit\|spend\|unslop\|errors [flags]`, `/diag inject\|forget` | Read allowlisted logs or stage one excerpt. |
| `/github` | Read-only agentic GitHub status |
| `/goal`, `/goal [--web off\|fetch\|all] [text]`, `/goal clear` | Inspect, set or clear the saved goal and web mode. |
| `/goal stage <branch>`, `/goal task` | Stage goal for coding or read task status. |
| `/harness` | List retained optimizer runs; does not start optimization |
| `/help [topic\|search words\|all]` | Command help and searchable catalog. |
| `/loop [auto] [--web off\|fetch\|all] [n] [goal text]`, `/loop stop` | Goal-driven chat continuation ([§7.1](#71-sessions-and-bounded-chat-continuation)); exact `stop` also cancels a streaming chat turn |
| `/memory`, `status`, `on`, `off`, `add <note>`, `forget <id>`, `clear` | Shared pinned notes; [operator memory notes](MEMORY_GUIDE.md#pinned-notes) |
| `/memory capture\|recall\|retrieval\|auto-retrieve\|consolidation\|auto-consolidate\|auto-suggest-chat\|auto-suggest-coding on\|off` | Administrator sub-gate override. |
| `/memory consolidate <episode-id> [episode-id ...]` | Propose from selected episodes. |
| `/memory proposals` | Open the Memory panel; Apply/Reject requires review and a reason |
| `/memory remember <sentence> :: <reason>` | Confirm human summary on latest completed episode. |
| `/memory facts`, `/memory retrieve <query>`, `/memory search <query>` | List facts, retrieve for one turn or search without injection. |
| `/memory save <text> :: <reason>` | Confirm an immediate private fact write |
| `/model [status]`, `profile`, `list`, `use <name>` | Inspect or select chat model; `use` refuses Ollama cloud tags and aliases ([models](MODELS.md)). |
| `/net status`, `/net devices`, `/net diag` | LAN panel or budgeted diagnostics. |
| `/prompt` | Private preview of the next local chat turn's prompt |
| `/registry` | Combined skill, tool and connector catalog |
| `/session`, `list`, `info`, `new [title]`, `rename <title>`, `unpin`, `use <id>` | List, inspect, create, rename or reopen sessions; `unpin` clears attachment pins |
| `/skill`, `status`, `use <id...>`, `clear` | Inspect, replace or clear session prompt-skill selection |
| `/skill check:<profile>` | Select one fixed check for an already staged coding request |
| `/skills [all\|help\|<name>]` | List or inspect skills. |
| `/soul`, `status`, `on`, `off`, `edit`, `history`, `propose` | Inspect, toggle or open persona editing/proposal flows |
| `/soul apply <id> <reason>`, `reject <id> <reason>`, `review <id>` | Review a retained proposal, then apply or reject its exact revision |
| `/status` | Runtime status and unlimited-loop warning; account access required |
| `/style`, `/style <name>`, `/style off` | Inspect/select a session output style, or clear it without changing soul.md |
| `/tokens` | Current session token tally |
| `/tools [all\|help\|mcp\|<name>]` | Collect tool and capability metadata. |
| `/users` | Administrator account panel; [accounts](SECURE_RESEARCH.md#accounts-and-roles) |
| `/web [status\|help]`, `/web on`, `/web off` | Inspect shared-home rules; administrators enable/disable web |
| `/web allow <pattern> [pattern ...] [--group name] [--seed URL ...]`, `/web deny <id-or-pattern>` | Admin grant/remove. |
| `/web mode allowlist\|denylist`, `/web block <pattern-or-host> [...]`, `/web unblock <id-or-pattern>` | Admin mode and blocks. Denylist needs confirmation. |
| `/web check <URL> [URL ...] [--group name]` | Exact permission diagnostic, with no network request or grant |
| `/web cancel`, `/web fetch <URL> [URL ...] [--group name] [--crawl]`, `/web forget`, `/web inject` | Cancel research, fetch, drop or select extract. |
| `/web job [id]`, `/web jobs` | Inspect owned detached research. |
| `/web pages [--group name] <query>`, `/web research [--group name] [--url URL ...] <question>` | Search or research permitted pages. `--engine provider` uses a provider query instead of URL seeds. |
| `/web search [--count 1..10] [--engine google\|pages] [--group name] <query>` | Google listings by default; a group selects permitted-page search |

Coding subcommands and the approval workflow are in
[Coding pipeline](CODING_PIPELINE.md#93-run-it-from-the-console).
`/agent checks` lists fixed check profiles: `cargo-test`, `cargo-fmt`,
`cargo-clippy`, `pytest` and `ruff`. Arbitrary shell commands are not accepted.

### Text-file attachments and prompt preview

The picker takes up to three `.txt`, `.md`, `.json`, `.csv`, `.log`, `.docx`
or `.pdf` files, each at most 15 MiB. `/prompt` uploads and previews fenced
text. The next message uses the selected IDs. Owner-scoped pins (up to 12)
supply matching passages to later local turns. `/session unpin` clears
references while keeping blobs. Cloud chat and coding refuse live pins or
attachments (`ATTACHMENT_SURFACE_FORBIDDEN`). Attachment bytes count toward
the home quota until cleanup. A failed preview keeps selected attachments
and a session or account switch clears the picker.

**Memory → Manage uploaded notes** takes owner-scoped `.md`, `.txt` and
`.pdf` batches and supplies local BM25 excerpts. `notes_corpus.enabled: false`
refuses ingest and withholds excerpts while allowing list and delete.
Cleanup can be partial (`notes_cleanup`): missing blobs are skipped,
unreadable or changed blobs refuse, and failed unlinks or index saves can
leave quota charged. Restore storage access and retry for the same owner.
See the [memory guide](MEMORY_GUIDE.md).

### DOCX attachments

The parser reads main-document text, tables and breaks, skipping hidden or
deleted runs and instructions; it follows no relationships and loads no
macros or images. Ambiguous ZIP or XML layouts, invalid types and
empty documents refuse within bounded expansion and a two-second deadline.
The parser caps 256 package parts, 16 MiB declared expansion, 1 MiB
document XML/output and 128 XML nesting levels.

### PDF text

Attachments, uploaded notes and permitted web reads use the isolated
`pdf-text-worker` for text layers. No OCR. `# Page N` preserves page
locators. Positional joining recovers nearby inline fragments. Columns
follow stream order. Refetch cached copies after extraction changes.

Distinct refusals include `PDF_NO_TEXT`, `PDF_ENCRYPTED`, `PDF_MALFORMED`,
`PDF_LIMIT`, `PDF_TIMEOUT`, `PDF_BUSY` and `PDF_WORKER_FAILED`.
Worker limits are 200 pages, 8 MiB decoded per stream or page,
32 MiB decoded per document, 1 MiB extracted text, a 768 MiB heap and
five seconds per file; notes and web add their own byte bounds.
See [I6](../INVARIANTS.md#i6--process-isolation-between-the-console-and-the-agentic-pipeline).

### Streaming chat and cancellation

`POST /api/chat` returns JSON or SSE with `Accept: text/event-stream`.
`delta` events are provisional. `done` includes the committed answer and
usage. `error` carries application status after HTTP 200 stream headers.
Failed or cancelled text is removed and excluded from history. Malformed
or truncated model streams fail. The owner and URL permissions are
rechecked before evidence delivery. Revocation cannot retract sent text.

`POST /api/chat/cancel` stops a local turn or browser-driven loop turn.
`POST /api/loop/stop` stops a server run mid-turn. Closing a chat stream aborts
its request and releases claims. Client disconnect does not promise
immediate GPU release. The transport requires a completion
reason and terminal marker; tool calls validate before network dispatch.

### Local history compaction

Local chat and loops summarize middle turns above the estimated trigger.
The goal, first user message and recent whole exchanges survive.
Opt-in `chat.compact_follow_window` scales the trigger for tuned larger
windows; other `chat.compact_*` keys set the trigger, kept messages and tail.
Briefs retain bounded assistant quotations as untrusted history. Spare room can preserve
a preceding source paragraph when the quotation refers to its passages and the URL
matches the pinned request. `compaction.summary_max_tokens` ships 2048 (768 if
absent). Summary failures preserve history and calibration.
Within-budget uncompacted fallback reports `compaction_skipped`.

Historical source notes display earlier assistant wording. Removing the ledger entry or blocking its URL suppresses display. Viewing grants no read authority.

The hard limit reserves one reply for resolved Ollama with explicit
`reasoning_effort: none` and two otherwise. Counting includes dynamic turn
context and restored web evidence. An unfit prompt returns 422
`CHAT_PROMPT_TOO_LARGE` with `details.limit_source` and the effective reply
budget. See the [compaction invariant](../INVARIANTS.md#local-chat-compaction-preserves-goal-and-the-first-user-turn)
and [model diagnostics](MODELS.md).
