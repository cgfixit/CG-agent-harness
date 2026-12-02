# Spend, analytics and completion notifications

## Read spend without mistaking missing data for zero

`/tokens` tracks committed exchanges in the selected session. The home-wide
`logs/spend.jsonl` and `.1` retain provider/model usage and billing outcomes
without message text; failed or cancelled billed calls may appear only there.
`coverage: "retained_generations"` and `complete` describe retained-file
parsing; check `files` and `skipped_rows` for gaps. A complete summary can
still omit old rotations or best-effort writes.

Local usage is unpriced. Missing counts, rates or unknown models are unknown
USD. Provider-reported Grok cost wins when present. Bundled rates older than
30 days are marked stale. Reconcile subtotals with provider bills.

## Analytics: sessions, tokens and coding runs

`/analytics` reads owner-filtered session aggregates and home-wide spend and
coding summaries for administrators and operators, not auditors. Session days
use creation time. Coding totals cover listed records, with truncation shown.
`GET /api/analytics/summary` excludes message bodies and file names/diffs.
Sources are separate: a coding-source failure can leave sessions and spend
available.

## Estimate a cloud draft and configure a per-call cap

Choose the cloud model, then **Analytics → Tokens and cost → Estimate draft**.
Claude can send the draft and generation model to token counting, falling
back on failure to the estimate Grok always uses: UTF-8 bytes divided by
four, which can undercount CJK. No history, memory or attachments leave with
the draft count. The guarded API is `POST /api/spend/predict`: a nonblank
`message` and optional `model`, under the generation gate (it can return
`CHAT_BUSY`).

`models.cloud_chat.max_usd_per_call` is null or positive finite USD.
The estimate reserves output at the configured cap. Unknown
rates cannot enforce it. Estimate-based refusal for a heuristic requires
literal `budget_on_heuristic: true`. Generation rechecks before sending and
returns 422 `CLOUD_CHAT_BUDGET` on refusal. Predictions, counting and
refusals add no ledger rows.

## Configure a completion webhook

Notifications ship off. Merge into private `config.yaml` and restart:

```yaml
notifications:
  enabled: true
  schema_version: 1
  destinations:
    - id: build-alerts
      owner: user_REPLACE_WITH_CURRENT_ACCOUNT_ID
      enabled: true
      url: "https://receiver.example.com/harness-completions"
      events: [finished, failed, cancelled]
      use_bearer: true
      rate_per_minute: 20
```

Use the current account's `user_id`, or `local` with auth off. Legacy global
`webhook_url` cannot supply an owner. Put destination secrets in private
`data/notifications/bearers.json` with
`{"version":1,"tokens":{"build-alerts":"replace-with-secret"}}`.
`CGAGENTHARNESS_WEBHOOK_TOKEN` is a single-owner legacy fallback.

Public receivers need HTTPS. Supported private targets need their exact URL
in `private_url_allowlist` (at most eight) and can use HTTP. Link-local and
mapped IPv6 receivers refuse.
Attempt, rate and retention bounds:
[shipped config](../assets/config.default.yaml). Each send pins validated DNS,
verifies TLS with bundled roots and disallows redirects or proxies. The worker checks owner, startup revision,
subscription, URL and credential before and after DNS. Disk edits revoke
authority until restart. Disabled or deleted owners stay revoked until
deliberately regranted. Already-sent requests may finish.

## Durable payload and recovery

Terminal detached coding jobs emit `finished`, `failed` or `cancelled`.
The private durable outbox persists attempts before networking and resumes
eligible rows after restart. Reconciliation covers a crash between job
persistence and enqueue, so initial enablement can deliver recent retained
terminal jobs under current grants. Version 2 batches carry `batch_id` and events
with `event_id`, `delivery_id`, `job_id`, status and Unix timestamps.
No prompts, repository names, results, owner IDs or credentials are sent.

Deduplicate on `delivery_id`: a timeout or lost acknowledgement can cause
a retry with different batch membership. 2xx completes; 429, 5xx and
network failures may retry within attempt and retention limits. Capacity
evicts terminal rows first. If all are pending, new delivery is refused.
Outbox failures leave job results intact.

## Inspect and replay without rerunning a job

**Job webhooks** or `GET /api/notifications` shows owned delivery metadata.
An administrator can replay an eligible own terminal delivery through
`POST /api/notifications/{delivery_id}/replay` with confirmation and reason.
Revoked, expired or evicted deliveries are ineligible. Replay rechecks
current grants, preserves delivery ID and leaves jobs alone.
Look for `notification_delivery`, `notification_replay`,
`notification_dropped` or `notification_store_failed` in audit.
