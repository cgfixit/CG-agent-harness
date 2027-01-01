# Spend, analytics and completion notifications

## Read spend without mistaking missing data for zero

`/tokens` tracks the selected session's committed exchanges. Home-wide
`logs/spend.jsonl` and `.1` keep provider/model usage and billing outcomes
without message text; some failed or cancelled billed calls appear only
there. `coverage: "retained_generations"` and `complete` cover retained
files only; `files` and `skipped_rows` show gaps. Old rotations and
best-effort writes can be missing. Cloud rows wait
`logging.audit_lease_wait_ms` for a busy ledger (cancelled replies 50 ms); a
torn tail is ended before the next row, so rows never merge.

Unpriced local turns include reported compaction usage once.
Incomplete counts, unknown models or missing rates leave USD unknown.
Grok's reported cost wins. Rates over 30 days old are stale.
Check invoices. Output includes reasoning once.

## Analytics: sessions, tokens and coding runs

`/analytics` gives administrators and operators (not auditors)
owner-filtered session aggregates and home-wide spend and coding summaries:
session days by creation time, coding totals over listed records with
truncation shown. `GET /api/analytics/summary` omits message bodies, file
names and diffs. Sources fail separately.

## Estimate a cloud draft and configure a per-call cap

Pick a cloud model, then **Analytics → Tokens and cost → Estimate draft**.
Claude may send the draft alone (no history, memory or attachments) to
token counting; else (always for Grok) UTF-8 bytes / 4, which
undercounts CJK. `POST /api/spend/predict` (nonblank `message`, optional
`model`) runs under the generation gate and can return `CHAT_BUSY`.

`models.cloud_chat.max_usd_per_call` is null or positive finite USD. The
estimate reserves output at the configured cap; unknown rates cannot
enforce it; a heuristic count refuses only with literal
`budget_on_heuristic: true`. Generation rechecks before sending (422
`CLOUD_CHAT_BUDGET`). Predictions, counts and refusals add no ledger rows.

## Configure a completion webhook

Notifications ship off. Merge into private `config.yaml`; restart:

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

`owner` is the account's `user_id` (`local` with auth off); legacy
`webhook_url` cannot supply one. Secrets go in private
`data/notifications/bearers.json` as
`{"version":1,"tokens":{"build-alerts":"replace-with-secret"}}`;
`CGAGENTHARNESS_WEBHOOK_TOKEN` is a single-owner legacy fallback.

Public receivers need HTTPS; private ones need their exact URL in
`private_url_allowlist` (at most eight) and may use HTTP; link-local and
mapped IPv6 refuse. Bounds: [shipped config](../assets/config.default.yaml);
DNS pinning, redirects and revocation: [invariant](../INVARIANTS.md#completion-notifications-do-not-grant-job-or-content-authority).
Disabled or deleted owners stay revoked until regranted.

## Durable payload and recovery

Terminal detached coding jobs emit `finished`, `failed` or `cancelled`.
The private outbox persists each attempt before networking and resumes after
restart. Reconciliation covers a crash between job persistence and enqueue,
so first enablement may deliver recent retained jobs under current grants. Version 2 batches carry `batch_id` and
events with `event_id`, `delivery_id`, `job_id`, status and Unix timestamps;
never prompts, repository names, results, owner IDs or credentials.

Deduplicate on `delivery_id`: a timeout or lost acknowledgement may retry
in another batch. 2xx completes; 429, 5xx and network failures may retry
within attempt and retention limits. Capacity evicts terminal rows first;
all pending refuses new delivery. Outbox failures spare jobs.

## Inspect and replay without rerunning a job

**Job webhooks** or `GET /api/notifications` shows owned deliveries.
An administrator can replay an eligible own terminal delivery
(`POST /api/notifications/{delivery_id}/replay`, confirmation and reason);
revoked, expired or evicted ones are ineligible. Replay rechecks grants,
keeps the delivery ID and leaves jobs alone.
Audit: `notification_delivery`, `notification_replay`, `notification_dropped`,
`notification_evicted`, `notification_store_failed`.
