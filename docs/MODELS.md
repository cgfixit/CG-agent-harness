# Select an installed model and check Ollama

Run `ollama list` and check `http://127.0.0.1:11434/v1/models` before
starting Ollama. The harness sends no `num_ctx`; for shipped
web budgets set `OLLAMA_CONTEXT_LENGTH=32768` before `ollama serve`
(Ollama.app: `launchctl setenv OLLAMA_CONTEXT_LENGTH 32768`, then relaunch)
or use a derived tag. After a short generate on the exact tag, read
`context_length` in `/api/ps`: tag names prove no loaded context. For a
smaller window, reduce web budgets.

```bash
curl --fail --silent --show-error http://127.0.0.1:11434/api/generate \
  -d '{"model":"REPLACE-WITH-EXACT-TAG","prompt":"hi","stream":false,"options":{"num_predict":1}}'
curl --fail --silent --show-error http://127.0.0.1:11434/api/ps
```

## Pin 32768 with a local derived tag

Daily driver (shipped default):
`ollama create qwen3.8:27b-mlx-cg -f scripts/qwen3.8-27b-mlx-cg.Modelfile`

Evaluation only (#875), not defaults:
`scripts/inkling-2-mini-32k-cg.Modelfile` → `inkling-2-mini:32k-cg`;
`scripts/qwen3.8-27b-ud-q5-k-xl-cg.Modelfile` → `qwen3.8:27b-ud-q5-k-xl-cg`.
`scripts/tag_ollama_models.py` creates those two tags.

Install the base first; `num_ctx 32768` overrides the environment.
`models.local_llm.reasoning_effort: none` controls thinking
(Ollama compaction forces `none`). `/model use <tag>` picks the chat tag (browser tasks follow);
the planner has its own `agentic.deepagent_github` model, provider and
endpoint. Local endpoints are loopback-only. Pulls reject `:cloud`/`-cloud`
even behind `@digest` or invisible characters. Inference, planning, warmup
and `auto_tune` reject those tags and exclude models when `/api/show` fails
or reports a nonempty `remote_host` or `remote_model`.

## Exact-model diagnostics and optional fallback

The desktop's **Setup and recovery → Check installed chat and planner
models** probes `/models`: `installed` (listed exactly or in Ollama's form:
`llama3.2` is `llama3.2:latest`; `library/` and `registry.ollama.ai/` are
dropped), `tag_missing`, `unavailable` (probe failed) or `not_probed`
(ineligible endpoint or provider). Admin `POST /api/ollama/pull` uses an
idle deadline; revoked sign-ins stop it.

`/model profile` reports declared/loaded context and effective limits. At
startup and selection, `auto_tune` measures speed and window while [loops wait](CONSOLE.md#71-sessions-and-bounded-chat-continuation):
below 32768 it tightens budgets and suppresses unsupported tools; larger
windows permit configured increases. Chat and eligible synthesis deadlines
scale up to one hour. `/model use local` restores the configured backend.
Optional `models.local_llm.fallback` (ships off) picks an installed
loopback model at startup when the primary is unavailable.

Cloud chat (`grok|xai`, `claude|anthropic`) needs an enabled provider,
active key and per-account confirmation each server run; a turn without
consent is refused before creating a session. It sends only the new
message, resets at restart and never runs in `/loop`. Restart-only
cloud profiles can tighten shared limits; `rpm` counts chats and estimates,
not provider requests. A truncated response saves no turn. `/model status` reports provider and key presence. Correction loops share
[run-wide completion credits](WEB_DECISION_ROUTER.md#budgets-and-verification)
with compaction; see [spend](SPEND_AND_NOTIFICATIONS.md).
