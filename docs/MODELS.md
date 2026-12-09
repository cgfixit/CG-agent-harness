# Select an installed model and check Ollama

Run `ollama list` and check `http://127.0.0.1:11434/v1/models`; start Ollama
only if the listener is down. The harness sends no `num_ctx`. For the shipped
web budgets, set `OLLAMA_CONTEXT_LENGTH=32768` before `ollama serve` (Ollama.app:
`launchctl setenv OLLAMA_CONTEXT_LENGTH 32768`, then relaunch), or use a
derived tag. After a short generate on the exact tag, check `context_length`
in `/api/ps`: inventory and tag names prove neither loaded context nor
backend. For a smaller window, reduce the web budgets and check
`/model profile`.

```bash
curl --fail --silent --show-error http://127.0.0.1:11434/api/generate \
  -d '{"model":"REPLACE-WITH-EXACT-TAG","prompt":"hi","stream":false,"options":{"num_predict":1}}'
curl --fail --silent --show-error http://127.0.0.1:11434/api/ps
```

## Pin 32768 with a local derived tag

```bash
ollama create qwen3.8:27b-mlx-cg -f scripts/qwen3.8-27b-mlx-cg.Modelfile
```

Install the recipe's base tag first; its `num_ctx 32768` overrides the
environment. The derived tag is the shipped chat and planner default;
`models.local_llm.reasoning_effort: none` controls thinking separately. An Ollama compaction summary forces `none`.
`/model use <tag>` picks the exact chat tag, which browser tasks follow; the
planner has its own `agentic.deepagent_github` model, provider and endpoint.
Local endpoints are loopback-only. Inference and the local planner refuse
Ollama cloud models, pulls refuse their tags, and warmup and `auto_tune` skip
them: `:cloud`/`-cloud` tags (even behind `@digest` or invisible characters),
and models whose `/api/show` names `remote_host` or fails.

## Exact-model diagnostics and optional fallback

The desktop app's **Setup and recovery → Check installed chat and planner
models** probes `/models`. `installed`: the tag was listed exactly or in
Ollama's form (`llama3.2` is `llama3.2:latest`; `library/` and
`registry.ollama.ai/` are dropped). `tag_missing`: inventory answered without
it. `unavailable`: the probe failed. `not_probed`: the endpoint or provider is
ineligible. The console offers terminal pull commands; admin
`POST /api/ollama/pull` uses an idle deadline.

`/model profile` reports declared/loaded context and effective limits.
At startup and model selection, `auto_tune` measures local speed and the
loaded window while [loops wait](CONSOLE.md#71-sessions-and-bounded-chat-continuation).
It tightens budgets below 32768, adjusts timeouts and suppresses unsupported
tools; larger windows permit configured increases. Chat and eligible
synthesis deadlines scale up to one hour.
`/model use local` restores the configured backend. Optional
`models.local_llm.fallback` (ships off) picks an exact installed loopback
model at startup when the primary is unavailable, else the degraded primary
stays; re-evaluation requires restart.

Cloud chat (`grok|xai`, `claude|anthropic`) needs an enabled provider, active
key and per-account confirmation each server run. It sends only the new
message, resets to local at restart and never runs in `/loop`. Restart-only
cloud profiles can tighten shared limits; `rpm` counts chats and estimates
per minute, not provider requests. A truncated response
fails without saving the turn. `/model status` reports provider and key
presence. Typed correction loops share [run-wide completion credits](WEB_DECISION_ROUTER.md#budgets-and-verification)
with automatic compaction. See [spend](SPEND_AND_NOTIFICATIONS.md).
