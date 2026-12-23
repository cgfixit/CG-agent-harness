# Chat, soul, skills and slash commands

## 7. Chat, soul, skills and goals

Chat and continuation use local context and permitted tools; a reply
confers no shell, file, account or repository authority.

### 7.1 Sessions and bounded chat continuation

**Enter** sends up to 32,768 Unicode characters; **Shift+Enter** adds a
line. Multiline chat keeps indentation and skips direct listing search.
**Up** at the start recalls the last 50 prompts (separate from model
history); **Down** at the end restores your draft. Managed-key commands
omit values.

Sessions own goals, transcripts, skills, styles, pins and selected facts. New sessions keep shared persona, pinned notes and account web selection;
switching stops chat and discards stale replies. **Clear my session
history** deletes owned sessions, attachments and uploaded notes after
confirmation (episodes need separate consent; backups and exports may
persist). Storage keeps the first exchange or summary plus recent
exchanges (500 messages maximum).

`/goal [--web off|fetch|all] <text>` saves the goal and mode: `off`
excludes web tools/context, `fetch` reads without search;
`web.goal_web_default` sets the unspecified mode. A mistyped flag
(`--web=all`, `-web all`, `--web-allow-all`, one typo such as `--wbe al`)
runs as `--web <mode>` and echoes a `normalized:` line; a flag with no
readable mode is refused; `/browser` is `/browse`. A failed `/web` read
names the HTTP status and Firecrawl fallback code, and whether a retry can
help.

`/loop [auto] [--web off|fetch|all] [n] [text]` continues local chat:
bare `/loop` runs three turns, text sets a goal, auto starts after five
seconds and the last turn requests a complete answer. A run ends on a
goal change, a repeated reply, a persistent web refusal, the turn or
completion-token cap, or `loop.max_failures` consecutive failed turns or,
counted separately, turns whose web reads all fail. Replies show tokens;
compaction summaries and server runs' failed or stopped turns also count.
A final `GOAL_DONE` line signals model-reported completion; at
`web.run_limits` the server requests a tools-off answer. Opt-in publication corrections also stop at their
[completion reserve](WEB_DECISION_ROUTER.md#budgets-and-verification)
or after `GOAL_DONE` with retained passages. Tuned replies obey the chat reply
cap. Two zero caps warn; a missing key uses the shipped cap
([reloadable limits](INSTALL.md#reload-limits-without-a-restart)).

An unattended browser loop retries a rate-limited turn once, within five
minutes; a timer over a minute late (hidden tabs) stops it.

When `/api/status` advertises `server_loop`, eligible auto runs survive
the tab, persist state under `loops/` and recheck the owner per turn;
a restart marks them `failed`.
Attachment and manual loops run in the browser. Each turn has its own
`web.run_limits` counters; loops wait out a bounded rate-limit delay. A
failed server-run turn retries after a doubling pause; while the model server is down (refused or reset
connection, HTTP 502–504, including Ollama's `/api/show` and a tuned
model's window check) it retries past `loop.max_failures` for up to two
minutes. Server loops wait up to two hours for a busy model; a browser
loop turn waits five minutes for the speed measurement, then runs once or
stops. Ordinary chat refuses busy at once (`CHAT_BUSY` during
server-run turns).

#### Search and export session transcripts

**Search transcripts** matches case-insensitive literal phrases (200
characters maximum) across up to 200 sessions and 2,000,000 bytes: ≤16
hits, two per session. Memory caches 32 owners' indexes; clearing history
or deleting the account evicts yours.
**Export .md** saves private Markdown in `exports/` (attachment metadata
only).

### 7.2 Default soul, effective prompt and persona editing

Fresh homes leave `soul.md` unset. `/soul edit` previews, then saves with
reason, confirmation and a revision check.
`/soul history` lists administrator backups. After an interruption, a
private pending-apply marker lets reconciliation decide the outcome;
preserve it, the document and backups during repair.
Backups and proposals keep at most 32 records.

`/prompt` previews the next local turn. The system prompt holds enabled
persona, style, selected skills, goal, pinned notes and chosen web
context. Local chat fences web receipts, facts, manual excerpts, attachments,
uploaded notes and staged diagnostics before the new message (loops: in
the system prompt); this counts toward the prompt, stays out of saved
history, is untrusted and reflects current gates.
`diagnostics.self_knowledge` and `diagnostics.live_state` add the bundled
self-manual and live status. An excerpt needs
`diagnostics.self_manual_min_coverage` (ships 0.75) of a message's content
words in the manual and `diagnostics.self_manual_min_harness_terms` (ships
1) harness words or `/commands`, so off-topic turns carry none. Preview is private, `no-store` and
local-chat only.

### 7.3 Runtime skills and Codex development skills

Place prompt skills under `<home>/skills/<id>/SKILL.md`; `/skill use
<id...>` replaces the session's selection (up to four readable, bounded,
valid IDs; none is bundled). `/skill status` shows snapshot hashes. Repository [development skills](../AGENTS.md#project-skills) are
separate.

### 7.4 Customize response style

A private `styles/<name>.md` overrides the
[shipped style](../data/styles/) of that name; `/prompt` reports load
errors. Style changes presentation, not policy.

### 7.7 Tools and connectors

`/tools` separates registration, enablement and readiness; `/tools mcp`
shows [declared MCP grants](MCP.md#outbound-client-capabilities) without
calling them. Chat and loops can use eligible
[search and fetch](WEB_DECISION_ROUTER.md). See
[diagnostics](TROUBLESHOOTING.md#diagnostics) for `/diag` and its opt-in
chat tool (`diagnostics.model_tool`, ships off).

### 7.8 Slash-command quick reference

Commands are one line; the server refuses unknown or malformed fixed
commands; suggestions only insert text. Exact `/loop stop` cancels even
without the parser. Memory needs an exact command; `save` and `remember`
split the reason at the last `::`. In web queries `--` ends flags.

| Command family | Supported use |
|---|---|
| `/agent [help]` | Coding commands and approval: [workflow](CODING_PIPELINE.md#93-run-it-from-the-console) |
| `/analytics` | Session, spend and coding analytics |
| `/api`, `/api set <KEY> <value>`, `/api clear <KEY>` | [Credentials](INSTALL.md#supported-managed-keys) |
| `/browse <site> [site ...] <task>`, `/browse cancel` | Administrator [browser task](Browser-Use.md) on the named sites only (a redirect needs its exact origin) |
| `/clear` | Clear display, staged reviews and continuation |
| `/connectors` | Connector catalog; activates nothing |
| `/diag [status]`, `/diag audit\|spend\|unslop\|errors [flags]`, `/diag inject\|forget` | Read allowlisted logs (`--rotated`: the `.1` generation) or stage one excerpt; aliases `/diagnostics`, `/logs` |
| `/github` | Read-only GitHub status |
| `/goal [--web off\|fetch\|all] [text]`, `/goal clear` | Inspect, set or clear the saved goal and web mode |
| `/goal stage <branch>`, `/goal task` | [Stage the goal](CODING_PIPELINE.md#94-stage-a-session-goal-as-a-coding-task) for coding, or read task status |
| `/harness` | Retained optimizer runs; starts nothing |
| `/help [topic\|search words\|all]` | Searchable help; footer items insert their command into an empty composer |
| `/loop [auto] [--web off\|fetch\|all] [n] [goal text]`, `/loop stop` | [Chat continuation](#71-sessions-and-bounded-chat-continuation); exact `stop` also cancels a streaming turn |
| `/memory`, `status`, `on`, `off`, `add <note>`, `forget <id>`, `clear` | Shared [pinned notes](MEMORY_GUIDE.md#pinned-notes) |
| `/memory <gate> on\|off` | Administrator [sub-gate override](STRUCTURED_MEMORY.md#gates) |
| `/memory save\|remember <text> :: <reason>`, `consolidate <episode-id...>`, `proposals`, `facts`, `search\|retrieve <query>` | Structured facts: [memory guide](MEMORY_GUIDE.md) |
| `/model [status]`, `profile`, `list`, `use <name>` | Inspect or select the chat [model](MODELS.md); `use` refuses Ollama cloud tags |
| `/net status`, `/net devices`, `/net diag` | LAN panel or budgeted diagnostics |
| `/prompt` | Preview the next local prompt |
| `/registry` | Combined skill, tool and connector catalog |
| `/session`, `list`, `info`, `new [title]`, `rename <title>`, `unpin`, `use <id>` | Manage sessions |
| `/skill`, `status`, `use <id...>`, `clear` | Session prompt skills |
| `/skill check:<profile>` | Fixed check for a staged coding request |
| `/skills [all\|help\|<name>]` | List or inspect skills |
| `/soul`, `status`, `on`, `off`, `edit`, `history`, `propose` | Inspect, toggle, edit or propose persona |
| `/soul apply <id> <reason>`, `reject <id> <reason>`, `review <id>` | Review, apply or reject a proposal's exact revision |
| `/status` | Runtime status, unlimited-loop warning (details need sign-in; auditors see less) |
| `/style`, `/style <name>`, `/style off` | Inspect, select or clear the session style |
| `/tokens` | Current session token tally |
| `/tools [all\|help\|mcp\|<name>]` | Tool and capability metadata |
| `/users` | Administrator [account](SECURE_RESEARCH.md#accounts-and-roles) panel |
| `/web [status\|help]`, `on`, `off` | Inspect shared-home rules; administrators toggle web |
| `/web allow`, `deny`, `mode allowlist\|denylist`, `block`, `unblock` | Administrator [URL policy](SECURE_RESEARCH.md#web-permissions); denylist needs confirmation |
| `/web check <URL> [URL ...] [--group name]` | Permission diagnostic; no request or grant |
| `/web search [--count 1..10] [--engine google\|pages] [--group name] <query>` | Google listings by default; a group searches permitted pages |
| `/web fetch`, `pages`, `research [--engine provider]`, `job`, `jobs`, `cancel`, `inject`, `forget` | [Read, search or research](SECURE_RESEARCH.md#fetch-discovery-and-research) permitted URLs (check redirects in coverage); manage owned jobs and extracts |

`/agent checks` lists the fixed profiles `cargo-test`, `cargo-fmt`,
`cargo-clippy`, `pytest` and `ruff`; no shell command is accepted.

### Text-file attachments and prompt preview

The picker takes up to three `.txt`, `.md`, `.json`, `.csv`, `.log`, `.docx`
or `.pdf` files of at most 15 MiB. `/prompt` uploads and previews fenced
text for the next message. Owner-scoped pins (up to 12)
supply matching passages to later local turns; `/session unpin` clears
references, keeping blobs. Cloud chat and coding refuse live pins or
attachments (`ATTACHMENT_SURFACE_FORBIDDEN`). Bytes count toward the home
quota until cleanup; switching session or account clears the picker.

**Memory → Manage uploaded notes** ([guide](MEMORY_GUIDE.md)) takes
owner-scoped `.md`, `.txt` and `.pdf` batches for local BM25 excerpts.
`notes_corpus.enabled: false` refuses ingest and withholds excerpts; list
and delete still work. Cleanup (`notes_cleanup`) can be partial: missing
blobs are skipped, unreadable or changed ones refuse, and failed unlinks or
index saves can leave quota charged until a retry.

### DOCX attachments

The parser reads main-document text, tables and breaks, skipping hidden or
deleted runs and instructions; it follows no relationships and loads no
macros or images. Ambiguous ZIP or XML, invalid types and empty documents
refuse. Caps: 256 package parts, 16 MiB declared
expansion, 1 MiB document XML/output, 128 XML nesting levels and two
seconds.

### PDF text

Attachments, uploaded notes and permitted web reads use the isolated
`pdf-text-worker` for text layers (no OCR). `# Page N` keeps page
locators, positional joining recovers inline fragments, and columns follow
stream order.

Refusals: `PDF_NO_TEXT`, `PDF_ENCRYPTED`, `PDF_MALFORMED`, `PDF_LIMIT`,
`PDF_TIMEOUT`, `PDF_BUSY`, `PDF_WORKER_FAILED`.
Worker limits: 200 pages, 8 MiB decoded per stream or page, 32 MiB per
document, 1 MiB extracted text, a 768 MiB heap and five seconds per file;
notes and web add byte bounds
([I6](../INVARIANTS.md#i6--process-isolation-between-the-console-and-the-agentic-pipeline)).

### Streaming chat and cancellation

`POST /api/chat` returns JSON, or SSE with `Accept: text/event-stream`:
`delta` events are provisional, `done` carries the committed answer and
usage, `error` the application status after HTTP 200 headers. Failed or
cancelled text is removed and kept out of history; malformed or truncated
model streams fail. Owner and URL permissions are rechecked before
evidence delivery; revocation cannot retract sent text.

`POST /api/chat/cancel` stops a local or browser loop turn,
`POST /api/loop/stop` a server run mid-turn. Closing a chat stream
aborts it and releases claims (GPU release may lag). The transport needs a completion reason and terminal marker; tool
calls validate before dispatch.

### Local history compaction

Local chat and loops summarize middle turns above the estimated trigger;
the goal, first user message and recent whole exchanges survive. Opt-in
`chat.compact_follow_window` scales the trigger for tuned larger windows;
other `chat.compact_*` keys set trigger, kept messages and tail. Briefs
copy summarized user turns verbatim, newest first within
`2 × summary_max_tokens` bytes, and keep bounded assistant quotations as
untrusted history; spare room can keep a preceding source paragraph when
the quotation refers to its passages and the URL matches the pinned
request. Qualifications reach later prompts, though
restating them isn't guaranteed. `compaction.summary_max_tokens` ships 1500, also when absent.
Summary failures preserve history and calibration; a within-budget
uncompacted fallback reports `compaction_skipped`.

A **Historical source note** shows earlier assistant wording. When an answer
cites that source and repeats a quoted line but drops its tie to the
fetched passages or its background or coverage paragraphs, the note shows
just those (a tie with its quotes); quote-only,
verbatim and format requests get none. Removing its ledger entry or blocking its URL hides it; viewing grants
no read authority.

The hard limit reserves one reply for resolved Ollama with explicit
`reasoning_effort: none`, two otherwise, counting turn context and restored
web evidence. An unfit prompt returns 422
`CHAT_PROMPT_TOO_LARGE` with `details.limit_source` and the reply budget. See the [compaction invariant](../INVARIANTS.md#local-chat-compaction-preserves-goal-and-the-first-user-turn)
and [model diagnostics](MODELS.md).
