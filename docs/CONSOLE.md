# Chat, soul, skills and slash commands

## 7. Chat, soul, skills and goals

Chat and bounded continuation use local context and permitted tools. A
reply confers no shell, file, account or repository authority.

### 7.1 Sessions and bounded chat continuation

**Enter** sends up to 32,768 Unicode characters. **Shift+Enter** adds a
line. Multiline chat preserves indentation and skips direct listing search.
**Up** at the start recalls the last 50 prompts separately from model history.
**Down** at the end restores your draft after the newest prompt. Managed-key
commands omit values.

Sessions own their goals, transcripts, skills, styles, pins and selected
facts. New sessions retain shared persona, pinned notes and account web
selection. Switching stops chat and discards stale replies.
**Clear my session history** deletes owned sessions, attachments and
uploaded notes after confirmation. Episodes require separate consent.
Backups and exports may persist. Storage retains the first exchange or
summary plus recent whole exchanges (500 messages maximum).

`/goal [--web off|fetch|all] <text>` saves the goal and mode. Use `off`
to exclude web tools/context or `fetch` for reads without search.
`web.goal_web_default` chooses the unspecified mode.
A mistyped flag (`--web=all`, `-web all`, `--web-allow-all`, or one typo such as
`--wbe al`) runs as `--web <mode>` and echoes the `normalized:` line; a flag with no
readable mode is refused; `/browser` is `/browse`.
A failed `/web` read names the site's HTTP status and Firecrawl fallback
code (numbers and code names only), and says when a retry cannot help.

`/loop [auto] [--web off|fetch|all] [n] [text]` continues local chat.
Bare `/loop` defaults to three turns. Text sets a goal. Auto starts after
five seconds. The last turn requests a complete answer.
A goal change, a repeated reply, the turn or completion-token cap
or `loop.max_failures` consecutive failed
turns (including turns whose web reads all failed) end a run.
The reply displays its own token use. The run also charges compaction summaries.
Server runs count known completion tokens even when a turn fails or is stopped mid-turn.
A final non-empty `GOAL_DONE` line signals model-reported completion.
At `web.run_limits`, the server requests a tools-off answer within the remaining caps.
Opt-in publication corrections also finish at their [completion reserve](WEB_DECISION_ROUTER.md#budgets-and-verification) or after `GOAL_DONE` with retained passages.
Tuned replies obey the chat reply cap. Two explicit zero caps warn; a
missing key uses the shipped cap.
See [reloadable limits](INSTALL.md#reload-limits-without-a-restart).

An unattended browser loop retries a rate-limited turn once, after a wait of
at most five minutes. A late timer gets one more minute (hidden tabs wake once
a minute); if the browser resumes after that, the loop stops.

When `/api/status` advertises `server_loop`, eligible auto runs survive
the tab, persist run state under `loops/` and recheck the owner per turn;
restart does not resume them, and the next start marks their records `failed`. Attachment and manual loops run in the
browser. Each turn has its own `web.run_limits` counters. Loops wait out a
bounded rate-limit delay. A server run's failed turn retries after a
doubling pause; while the model server is down (refused or reset
connection, HTTP 502–504, including Ollama's `/api/show` check and a tuned
model's window check) it retries
past `loop.max_failures` for up to two minutes. Server loops wait up to two
hours for a busy model. A browser loop turn waits up to five minutes for
the model speed measurement alone, then runs once or stops. Ordinary chat
refuses busy immediately, so it gets `CHAT_BUSY` during server-run
turns.

#### Search and export session transcripts

**Search transcripts** matches case-insensitive literal phrases (200 characters
maximum) in your sessions. Indexes cover up to 200 sessions and
2,000,000 bytes. Results include ≤16 hits, two per session.
Memory caches 32 owners' indexes. Clearing history or deleting your
account evicts yours. Switching sessions or accounts discards stale results.
**Export .md** privately saves Markdown in `exports/` with trailing
newlines and attachment metadata only.

### 7.2 Default soul, effective prompt and persona editing

Fresh homes leave `soul.md` unset. `/soul edit` previews bounded text,
then saves with reason, confirmation and revision checking; a stale
revision refuses. `/soul history` lists administrator backups. After an
interruption, a private pending-apply marker lets reconciliation decide
applied, pending or interrupted; preserve the marker, document and backups
during repair. Backups and proposals keep at most 32 records.

`/prompt` previews the next local turn. The system prompt includes
enabled persona, style, selected skills, goal, pinned notes and chosen
web context. Local chat fences dynamic web receipts,
selected/retrieved facts, manual excerpts, attachments, uploaded notes
and staged diagnostics before the new message; that context counts
toward the prompt and is excluded from saved history. Loop turns carry it
in their system prompt. Context is untrusted and reflects current gates.
`diagnostics.self_knowledge` and `diagnostics.live_state` add the bundled
self-manual and live status. Excerpts need at least
`diagnostics.self_manual_min_coverage` (ships 0.75) of a message's content
words to occur in the manual and at least
`diagnostics.self_manual_min_harness_terms` (ships 1) harness words or
typed `/commands`, so most off-topic turns carry none.
Preview is private, `no-store` and local-chat only.

### 7.3 Runtime skills and Codex development skills

Place prompt skills under `<home>/skills/<id>/SKILL.md` and use
`/skill use <id...>` to replace the session's selection (up to four
IDs). Files must be readable, bounded and valid. None is bundled or seeded.
`/skill status` reports the last successful snapshot's hashes. Repository
[development skills](../AGENTS.md#project-skills) are separate.

### 7.4 Customize response style

A private `styles/<name>.md` overrides the
[shipped style](../data/styles/) of that name; `/prompt` reports omissions
or load errors. Style changes presentation within policy.

### 7.7 Tools and connectors

`/tools` separates registration, enablement and readiness; `/tools mcp`
shows [declared MCP grants](MCP.md#outbound-client-capabilities) without
calling them. Local chat and loops can use eligible
[search and fetch](WEB_DECISION_ROUTER.md). `/diag` and its opt-in chat
tool (`diagnostics.model_tool`, ships off):
[diagnostics](TROUBLESHOOTING.md#diagnostics).

### 7.8 Slash-command quick reference

Commands require one line. The server refuses unknown or malformed
fixed commands. Suggestions insert text only.
Exact `/loop stop` can cancel even when the parser is unavailable.
Memory requires an exact command. `save` and `remember` split the reason
at the last `::`. For web queries, `--` ends flag parsing.

| Command family | Supported use |
|---|---|
| `/agent [help]` | Coding commands and approval: [workflow](CODING_PIPELINE.md#93-run-it-from-the-console) |
| `/analytics` | Read session, spend and coding analytics. |
| `/api`, `/api set <KEY> <value>`, `/api clear <KEY>` | [Credentials](INSTALL.md#supported-managed-keys). Unknown means unreadable. |
| `/browse <site> [site ...] <task>`, `/browse cancel` | Administrator browser task on the named sites only, stopped by `cancel`; **Page request details** lists others, and a redirect needs its exact origin granted ([browser use](Browser-Use.md)). |
| `/clear` | Clear display, staged reviews and continuation. |
| `/connectors` | Connector catalog; activates nothing |
| `/diag [status]`, `/diag audit\|spend\|unslop\|errors [flags]`, `/diag inject\|forget` | Read allowlisted logs or stage one excerpt. `--rotated` reads the `.1` generation; aliases `/diagnostics`, `/logs`. |
| `/github` | Read-only agentic GitHub status |
| `/goal [--web off\|fetch\|all] [text]`, `/goal clear` | Inspect, set or clear the saved goal and web mode |
| `/goal stage <branch>`, `/goal task` | [Stage the goal](CODING_PIPELINE.md#94-stage-a-session-goal-as-a-coding-task) for coding or read task status. |
| `/harness` | List retained optimizer runs; starts nothing |
| `/help [topic\|search words\|all]` | Searchable command help: 12 everyday commands, then every family under **More**. Footer items (provider, session, goal, loop) insert their command into an empty composer |
| `/loop [auto] [--web off\|fetch\|all] [n] [goal text]`, `/loop stop` | Goal-driven chat continuation ([§7.1](#71-sessions-and-bounded-chat-continuation)); exact `stop` also cancels a streaming chat turn |
| `/memory`, `status`, `on`, `off`, `add <note>`, `forget <id>`, `clear` | Shared [pinned notes](MEMORY_GUIDE.md#pinned-notes) |
| `/memory <gate> on\|off` | Administrator [sub-gate override](STRUCTURED_MEMORY.md#gates) |
| `/memory save\|remember <text> :: <reason>`, `consolidate <episode-id...>`, `proposals`, `facts`, `search\|retrieve <query>` | Structured facts: [memory guide](MEMORY_GUIDE.md) |
| `/model [status]`, `profile`, `list`, `use <name>` | Inspect or select chat model; `use` refuses Ollama cloud tags and aliases ([models](MODELS.md)). |
| `/net status`, `/net devices`, `/net diag` | LAN panel or budgeted diagnostics. |
| `/prompt` | Preview the next local turn's prompt |
| `/registry` | Combined skill, tool and connector catalog |
| `/session`, `list`, `info`, `new [title]`, `rename <title>`, `unpin`, `use <id>` | List, inspect, create, rename or reopen sessions |
| `/skill`, `status`, `use <id...>`, `clear` | Inspect, replace or clear the session's prompt skills |
| `/skill check:<profile>` | Select one fixed check for a staged coding request |
| `/skills [all\|help\|<name>]` | List or inspect skills. |
| `/soul`, `status`, `on`, `off`, `edit`, `history`, `propose` | Inspect, toggle, edit or propose persona |
| `/soul apply <id> <reason>`, `reject <id> <reason>`, `review <id>` | Review a retained proposal, then apply or reject its exact revision |
| `/status` | Runtime status and unlimited-loop warning; details need sign-in, auditors see less |
| `/style`, `/style <name>`, `/style off` | Inspect, select or clear the session style; soul.md is unchanged |
| `/tokens` | Current session token tally |
| `/tools [all\|help\|mcp\|<name>]` | Collect tool and capability metadata. |
| `/users` | Administrator [account](SECURE_RESEARCH.md#accounts-and-roles) panel |
| `/web [status\|help]`, `on`, `off` | Inspect shared-home rules; administrators toggle web |
| `/web allow`, `deny`, `mode allowlist\|denylist`, `block`, `unblock` | Administrator [URL policy](SECURE_RESEARCH.md#web-permissions); denylist needs confirmation |
| `/web check <URL> [URL ...] [--group name]` | Exact permission diagnostic, with no network request or grant |
| `/web search [--count 1..10] [--engine google\|pages] [--group name] <query>` | Google listings by default; a group selects permitted-page search |
| `/web fetch`, `pages`, `research [--engine provider]`, `job`, `jobs`, `cancel`, `inject`, `forget` | [Read, search or research](SECURE_RESEARCH.md#fetch-discovery-and-research) permitted URLs. Check redirects in coverage. Manage owned jobs and extracts |

`/agent checks` lists fixed check profiles: `cargo-test`, `cargo-fmt`,
`cargo-clippy`, `pytest` and `ruff`. Arbitrary shell commands are not accepted.

### Text-file attachments and prompt preview

The picker takes up to three `.txt`, `.md`, `.json`, `.csv`, `.log`, `.docx`
or `.pdf` files, each at most 15 MiB. `/prompt` uploads and previews fenced
text; the next message uses the selected IDs. Owner-scoped pins (up to 12)
supply matching passages to later local turns. `/session unpin` clears
references while keeping blobs. Cloud chat and coding refuse live pins or
attachments (`ATTACHMENT_SURFACE_FORBIDDEN`). Attachment bytes count toward
the home quota until cleanup. A failed preview keeps the selection; a
session or account switch clears the picker.

**Memory → Manage uploaded notes** ([guide](MEMORY_GUIDE.md)) takes owner-scoped `.md`, `.txt` and
`.pdf` batches for local BM25 excerpts. `notes_corpus.enabled: false`
refuses ingest and withholds excerpts; list and delete still work.
Cleanup (`notes_cleanup`) can be partial: missing blobs are skipped,
unreadable or changed blobs refuse, and failed unlinks or index saves can
leave quota charged; restore storage access and retry as the same owner.

### DOCX attachments

The parser reads main-document text, tables and breaks, skipping hidden or
deleted runs and instructions; it follows no relationships and loads no
macros or images. Ambiguous ZIP or XML layouts, invalid types and
empty documents refuse. Caps: 256 package parts, 16 MiB declared
expansion, 1 MiB document XML/output, 128 XML nesting levels and two
seconds.

### PDF text

Attachments, uploaded notes and permitted web reads use the isolated
`pdf-text-worker` for text layers; there is no OCR. `# Page N` preserves
page locators, positional joining recovers nearby inline fragments, and
columns follow stream order.

Distinct refusals include `PDF_NO_TEXT`, `PDF_ENCRYPTED`, `PDF_MALFORMED`,
`PDF_LIMIT`, `PDF_TIMEOUT`, `PDF_BUSY` and `PDF_WORKER_FAILED`.
Worker limits are 200 pages, 8 MiB decoded per stream or page,
32 MiB decoded per document, 1 MiB extracted text, a 768 MiB heap and
five seconds per file; notes and web add their own byte bounds
([I6](../INVARIANTS.md#i6--process-isolation-between-the-console-and-the-agentic-pipeline)).

### Streaming chat and cancellation

`POST /api/chat` returns JSON or SSE with `Accept: text/event-stream`.
`delta` events are provisional; `done` carries the committed answer and
usage; `error` carries application status after HTTP 200 stream headers.
Failed or cancelled text is removed and excluded from history. Malformed
or truncated model streams fail. The owner and URL permissions are
rechecked before evidence delivery; revocation cannot retract sent text.

`POST /api/chat/cancel` stops a local or browser-driven loop turn;
`POST /api/loop/stop` stops a server run mid-turn. Closing a chat stream
aborts its request and releases claims, but does not promise immediate GPU
release. The transport requires a completion reason and terminal marker;
tool calls validate before network dispatch.

### Local history compaction

Local chat and loops summarize middle turns above the estimated trigger;
the goal, first user message and recent whole exchanges survive.
Opt-in `chat.compact_follow_window` scales the trigger for tuned larger
windows; other `chat.compact_*` keys set the trigger, kept messages and tail.
Briefs copy the summarized user turns verbatim, newest first within
`2 × summary_max_tokens` bytes, and retain bounded assistant quotations as untrusted history. Spare room can preserve
a preceding source paragraph when the quotation refers to its passages and the URL
matches the pinned request. Quotation qualifications reach later prompts;
restating them isn't guaranteed. `compaction.summary_max_tokens` ships 1500, also
when absent. Summary failures preserve history and calibration.
Within-budget uncompacted fallback reports `compaction_skipped`.

A **Historical source note** shows earlier assistant wording. When an answer
cites that source and repeats a quoted line but drops the tie to the fetched
passages, background or coverage paragraphs, the note shows just those (a tie
with its quotes); quote-only, verbatim and format requests get none. Removing its ledger entry or blocking its URL hides it; viewing grants
no read authority.

The hard limit reserves one reply for resolved Ollama with explicit
`reasoning_effort: none`, two otherwise, and counts dynamic turn context
and restored web evidence. An unfit prompt returns 422
`CHAT_PROMPT_TOO_LARGE` with `details.limit_source` and the effective reply
budget. See the [compaction invariant](../INVARIANTS.md#local-chat-compaction-preserves-goal-and-the-first-user-turn)
and [model diagnostics](MODELS.md).
