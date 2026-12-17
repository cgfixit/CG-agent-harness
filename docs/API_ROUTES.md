# HTTP route inventory

[`ROUTE_CAPS`](../src/server/routes/mod.rs) is authoritative; the
invariant guard checks these method and path columns against it. Guards
enforce direct loopback, same-origin, rate limits, account
[role](SECURE_RESEARCH.md#accounts-and-roles) and mutation `X-CyClaw-CSRF`.
"Admin" marks administrator-only routes; audit and diag also admit
auditors. Account data is owner-scoped.

## Console and status

| Method | Path | Purpose |
|---|---|---|
| GET | `/`, `/static/{name}`, `/preview/html` | Console, assets, preview |
| GET | `/api/status`, `/api/tools`, `/api/registry` | Status, wiring, catalog |
| GET | `/api/netconnect`, `/api/netconnect/diag` | LAN panel, probe |
| GET | `/api/audit`, `/api/diag`, `/api/diag/read` | Audit, allowlisted logs |
| POST | `/api/diag/inject`, `/api/diag/forget` | Stage/drop excerpt |
| GET | `/api/harness/runs`, `/api/analytics/summary` | Optimizer runs, analytics |
| POST | `/api/config/reload` | Admin [limit reload](INSTALL.md#reload-limits-without-a-restart) |

## Accounts and sessions

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/auth/setup-status`, `/api/auth/whoami` | Setup-code state, identity |
| POST | `/api/auth/login`, `/api/auth/logout`, `/api/auth/password` | Sign in, revoke, password |
| GET, POST | `/api/auth/users` | Admin list/create |
| DELETE | `/api/auth/users/{username}` | Admin delete |
| POST | `/api/auth/users/{username}/disabled`, `/api/auth/users/{username}/password`, `/api/auth/users/{username}/role` | Admin changes |
| GET, POST | `/api/keys` | Admin managed keys |

## Chat, models and sessions

| Method | Path | Purpose |
|---|---|---|
| POST | `/api/chat`, `/api/chat/cancel` | Turn (JSON/SSE), cancel |
| POST | `/api/chat/fetch-confirm` | Decide composed fetch |
| POST | `/api/chat/attachments` | Upload |
| GET, POST | `/api/notes-corpus` | List/ingest notes |
| DELETE | `/api/notes-corpus/{id}` | Delete note |
| POST | `/api/loop/start`, `/api/loop/stop` | Start/stop run |
| GET | `/api/loop/status`, `/api/loop/events/{run_id}` | Status, SSE |
| POST | `/api/model` | Admin selection |
| GET | `/api/ollama/inventory`, `/api/ollama/profile` | Admin tags, profile |
| POST | `/api/ollama/pull`, `/api/ollama/pull/cancel` | Admin pull/abort |
| POST | `/api/prompt/preview`, `/api/slash/parse` | Preview, parse |
| GET | `/api/spend/summary` | Spend summary |
| POST | `/api/spend/predict` | Draft estimate |
| GET, POST | `/api/sessions` | List/create |
| GET | `/api/sessions/legacy` | Admin unassigned list |
| POST | `/api/sessions/search`, `/api/sessions/clear` | Search/clear |
| GET | `/api/sessions/{session_id}`, `/api/sessions/{session_id}/export` | Session, Markdown |
| POST | `/api/sessions/{session_id}/adopt`, `/api/sessions/{session_id}/rename` | Admin adoption, rename |
| POST | `/api/sessions/{session_id}/goal`, `/api/sessions/{session_id}/prompt-history` | Goal, composer recall |
| GET, POST | `/api/sessions/{session_id}/goal-stage`, `/api/sessions/{session_id}/skills`, `/api/sessions/{session_id}/structured-facts` | Stage, skills, fact selection |
| DELETE | `/api/sessions/{session_id}/attachment-pins` | Clear pins |

## Persona, skills and pins

| Method | Path | Purpose |
|---|---|---|
| GET, POST | `/api/soul`, `/api/soul/document`, `/api/style` | Admin persona (operators read the document), style |
| POST | `/api/soul/proposals` | Propose |
| GET, POST | `/api/soul/proposals/{id}` | Admin review/decide |
| GET | `/api/skills` | Skills |
| POST | `/api/skills/check` | Describe check |
| GET, POST | `/api/memory` | Admin pins status/toggle |
| POST | `/api/memory/add`, `/api/memory/forget`, `/api/memory/clear` | Admin pin edits |

## Structured memory (account-private)

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/structured-memory`, `/api/structured-memory/search`, `/api/structured-memory/export` | Gates, FTS, export |
| GET, POST | `/api/structured-memory/facts`, `/api/structured-memory/proposals`, `/api/structured-memory/consolidation` | List; add, propose, start |
| GET | `/api/structured-memory/facts/{id}`, `/api/structured-memory/episodes`, `/api/structured-memory/episodes/{id}`, `/api/structured-memory/consolidation/{id}` | Reads |
| GET, POST | `/api/structured-memory/proposals/{id}` | Review/decide |
| POST | `/api/structured-memory/gates`, `/api/structured-memory/facts/{id}/deactivate` | Admin gates, confirmed deactivation |
| POST | `/api/structured-memory/episodes/{id}/summary`, `/api/structured-memory/episodes/{id}/delete`, `/api/structured-memory/episodes/purge`, `/api/structured-memory/purge` | Confirmed edits |
| POST | `/api/structured-memory/consolidation/{id}/cancel` | Cancel run |

See [memory confirmations](STRUCTURED_MEMORY.md#http-surfaces).

## Web research

| Method | Path | Purpose |
|---|---|---|
| GET, POST | `/api/web` | Status, admin toggle |
| POST | `/api/web/allow`, `/api/web/deny`, `/api/web/mode`, `/api/web/block`, `/api/web/unblock` | Admin URL policy |
| POST | `/api/web/check`, `/api/web/fetch`, `/api/web/search` | Check, read, search |
| POST | `/api/web/research`, `/api/web/research/cancel` | Research (`engine: "provider"` for provider discovery), cancel |
| GET, POST | `/api/web/research/jobs` | List/start detached research |
| GET | `/api/web/research/jobs/{job_id}` | Job |
| POST | `/api/web/inject`, `/api/web/forget` | Stage/drop extract |

## Browser tasks

| Method | Path | Purpose |
|---|---|---|
| POST | `/api/browser/run`, `/api/browser/jobs` | Admin `{task, origins, read_only?}` |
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
| GET | `/api/github/status`, `/api/agent/checks` | Git posture, checks |
| POST | `/api/agent/run` | Synchronous run |
| GET, POST | `/api/agent/jobs`, `/api/agent/schedules` | List/start |
| GET | `/api/agent/jobs/{job_id}`, `/api/agent/schedules/{schedule_id}` | Status |
| POST | `/api/agent/jobs/{job_id}/cancel`, `/api/agent/schedules/{schedule_id}/cancel`, `/api/agent/schedules/preview` | Cancel, preview |
| GET | `/api/agent/runs`, `/api/agent/runs/{run_id}` | Runs, diff |
| POST | `/api/agent/runs/{run_id}/decision`, `/api/agent/runs/{run_id}/push`, `/api/agent/runs/{run_id}/publish`, `/api/agent/runs/{run_id}/discard` | Decide, push, draft, discard |
| GET | `/api/notifications` | Delivery metadata |
| POST | `/api/notifications/{delivery_id}/replay` | Admin replay |
