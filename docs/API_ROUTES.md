# HTTP route inventory

[`ROUTE_CAPS`](../src/server/routes/mod.rs) is authoritative; the invariant
guard checks these method and path columns against it. Guards enforce direct
loopback, same-origin, rate limits, account
[role](SECURE_RESEARCH.md#accounts-and-roles) and mutation `X-CyClaw-CSRF`.
"Admin" marks administrator-only routes; audit and diag also admit auditors.
Account data is owner-scoped.

## Console and status

| Method | Path | Purpose |
|---|---|---|
| GET | `/`, `/static/{name}`, `/preview/html`, `/api/status`, `/api/tools`, `/api/registry` | Console, assets, preview, status, wiring, catalog |
| GET | `/api/netconnect`, `/api/netconnect/diag`, `/api/harness/runs`, `/api/analytics/summary` | LAN panel and probe, optimizer runs, analytics |
| GET | `/api/audit`, `/api/diag`, `/api/diag/read` | Audit, allowlisted logs |
| POST | `/api/diag/inject`, `/api/diag/forget` | Stage/drop excerpt |
| POST | `/api/config/reload` | Admin [limit reload](INSTALL.md#reload-limits-without-a-restart) |

## Accounts and sessions

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/auth/setup-status`, `/api/auth/whoami` | Setup-code state, identity |
| POST | `/api/auth/login`, `/api/auth/logout`, `/api/auth/password` | Sign in, revoke, password |
| GET, POST | `/api/auth/users`, `/api/keys` | Admin users, managed keys |
| DELETE | `/api/auth/users/{username}` | Admin delete |
| POST | `/api/auth/users/{username}/disabled`, `/api/auth/users/{username}/password`, `/api/auth/users/{username}/role` | Admin changes |

## Chat, models and sessions

| Method | Path | Purpose |
|---|---|---|
| POST | `/api/chat`, `/api/chat/cancel`, `/api/chat/fetch-confirm`, `/api/chat/attachments` | Turn (JSON/SSE), cancel, composed-fetch decision, upload |
| GET, POST | `/api/notes-corpus`, `/api/sessions` | List/ingest notes, list/create sessions |
| DELETE | `/api/notes-corpus/{id}` | Delete note |
| POST | `/api/loop/start`, `/api/loop/stop` | Start/stop run |
| GET | `/api/loop/status`, `/api/loop/events/{run_id}` | Status, SSE |
| POST | `/api/model`, `/api/ollama/pull`, `/api/ollama/pull/cancel` | Admin selection, pull/abort |
| GET | `/api/ollama/inventory`, `/api/ollama/profile` | Admin tags, profile |
| POST | `/api/prompt/preview`, `/api/slash/parse`, `/api/spend/predict` | Preview, parse, draft estimate |
| GET | `/api/spend/summary`, `/api/sessions/legacy` | Spend summary, admin unassigned sessions |
| POST | `/api/sessions/search`, `/api/sessions/clear` | Search/clear |
| GET | `/api/sessions/{session_id}`, `/api/sessions/{session_id}/export` | Session, Markdown |
| POST | `/api/sessions/{session_id}/adopt`, `/api/sessions/{session_id}/rename`, `/api/sessions/{session_id}/goal`, `/api/sessions/{session_id}/prompt-history` | Admin adoption, rename, goal, composer recall |
| GET, POST | `/api/sessions/{session_id}/goal-stage`, `/api/sessions/{session_id}/skills`, `/api/sessions/{session_id}/structured-facts` | Stage, skills, fact selection |
| DELETE | `/api/sessions/{session_id}/attachment-pins` | Clear pins |

## Persona, skills and pins

| Method | Path | Purpose |
|---|---|---|
| GET, POST | `/api/soul`, `/api/soul/document`, `/api/style` | Admin persona (operators read the document), style |
| POST | `/api/soul/proposals`, `/api/skills/check` | Propose, describe check |
| GET, POST | `/api/soul/proposals/{id}`, `/api/memory` | Admin review/decide, pins status/toggle |
| GET | `/api/skills` | Skills |
| POST | `/api/memory/add`, `/api/memory/forget`, `/api/memory/clear` | Admin pin edits |

## Structured memory (account-private)

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/structured-memory`, `/api/structured-memory/search`, `/api/structured-memory/export` | Gates, FTS, export |
| GET, POST | `/api/structured-memory/facts`, `/api/structured-memory/proposals`, `/api/structured-memory/consolidation` | List; add, propose, start |
| GET | `/api/structured-memory/facts/{id}`, `/api/structured-memory/episodes`, `/api/structured-memory/episodes/{id}`, `/api/structured-memory/consolidation/{id}` | Reads |
| GET, POST | `/api/structured-memory/proposals/{id}` | Review/decide |
| POST | `/api/structured-memory/gates`, `/api/structured-memory/facts/{id}/deactivate` | Admin gates, confirmed deactivation |
| POST | `/api/structured-memory/episodes/{id}/summary`, `/api/structured-memory/episodes/{id}/delete`, `/api/structured-memory/episodes/purge`, `/api/structured-memory/purge`, `/api/structured-memory/consolidation/{id}/cancel` | Confirmed edits, cancel run |

See [memory confirmations](STRUCTURED_MEMORY.md#http-surfaces).

## Web research

| Method | Path | Purpose |
|---|---|---|
| GET, POST | `/api/web`, `/api/web/research/jobs` | Status, admin toggle; list/start detached research |
| POST | `/api/web/allow`, `/api/web/deny`, `/api/web/mode`, `/api/web/block`, `/api/web/unblock` | Admin URL policy |
| POST | `/api/web/check`, `/api/web/fetch`, `/api/web/search`, `/api/web/inject`, `/api/web/forget` | Check, read, search, stage/drop extract |
| POST | `/api/web/research`, `/api/web/research/cancel` | Research (`engine: "provider"` for provider discovery), cancel |
| GET | `/api/web/research/jobs/{job_id}` | Job |

## Browser tasks

| Method | Path | Purpose |
|---|---|---|
| POST | `/api/browser/run`, `/api/browser/jobs` | Admin `{task, origins, read_only?, include_page_evidence?}` ([read-only evidence](Browser-Use.md)) |
| GET | `/api/browser/jobs/{job_id}` | Admin report, pending request |
| POST | `/api/browser/jobs/{job_id}/cancel`, `/api/browser/jobs/{job_id}/deny` | Admin stop/deny |
| POST | `/api/browser/jobs/{job_id}/approve` | Admin one-shot `{request, sha256, confirm, reason}` |

## MCP

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/mcp` | Declared capabilities |
| POST | `/api/mcp/call` | Confirmed tool call |

The gateway's `POST /mcp` uses a
[separate listener](MCP.md#deliberate-local-activation).

## Coding agent

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/github/status`, `/api/agent/checks`, `/api/notifications` | Git posture, checks, delivery metadata |
| POST | `/api/agent/run` | Synchronous run |
| GET, POST | `/api/agent/jobs`, `/api/agent/schedules` | List/start |
| GET | `/api/agent/jobs/{job_id}`, `/api/agent/schedules/{schedule_id}`, `/api/agent/runs`, `/api/agent/runs/{run_id}` | Status, runs, diff |
| POST | `/api/agent/jobs/{job_id}/cancel`, `/api/agent/schedules/{schedule_id}/cancel`, `/api/agent/schedules/preview` | Cancel, preview |
| POST | `/api/agent/runs/{run_id}/decision`, `/api/agent/runs/{run_id}/push`, `/api/agent/runs/{run_id}/publish`, `/api/agent/runs/{run_id}/discard` | Decide, push, draft, discard |
| POST | `/api/notifications/{delivery_id}/replay` | Admin replay |
