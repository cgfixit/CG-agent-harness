# Browser use and computer use

## What works today

`/browse <site> [https://site ...] <task>` starts a detached Chrome job
(`POST /api/browser/jobs`). `POST /api/browser/run` waits. Both take
`{task, origins}` and require administrator sign-in and `browser.enabled: true`
(shipped, restart-only). One task holds the selected local model.
`/browse cancel` stops it. Bare first sites imply HTTPS (submit file-like
names twice). Further grants require URLs.

The [sidecar](../browser/sidecar.mjs) uses Playwright 1.66.1, installed Chrome
and a temporary profile. In clones run
`PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm ci --ignore-scripts` in `browser/`.
The app stages its embedded sidecar beside Playwright in `<home>/browser`
after `browser prepare`. It refuses mismatched bundled scripts, manifests
or lockfiles. Children receive no keys. Use a literal
`models.local_llm.api_key` instead of `env:NAME`. Tasks travel in private files.
Audits record hashes and abandoned requests.

Observations carry expiring ARIA refs, 40 elements and 4,000 characters.
`observe` takes `page: 2` to continue or `find` to filter. Scrolling
returns page 1. Small windows return `409 BROWSER_WINDOW` before launch.
Defaults allow 24 turns and 900 seconds, reserving 20 for reporting.
Exhaustion or later model timeouts return `finished: false` with `report.stopped`.
Three consecutive failures stop work. Stuck frames have bounded waits.

- Grants cover exact public origins independently of the web allowlist.
  Ungranted redirects name their origin. Blocked main-frame loads fail
  without a URL. Blocked subresources and frames allow continuation.
  Block rules apply per request and redirect. The loopback proxy pins
  public addresses. Private access requires fixtures. `navigate` accepts
  task URLs, granted roots, page URLs and shown links.
- CDP Fetch holds each write separately, redirects and mid-load forms
  included; `navigate` still returns the page. Typed text from neither task
  nor page is held. Targeting a secret field, or one with unreadable
  attributes, ends the task with a handoff.
- `read_only: true` holds writes without prompting or stopping. Only then
  can `include_page_evidence: true` retain consecutive unfiltered pages 1–3
  with line breaks. Navigation resets capture. Changed text drops subsequent
  pages. Unfiltered observations include the earliest complete prior pages fitting the
  prompt budget as `earlier_pages`, without expired refs.
  The [Mac check](../scripts/e2e-live-mac.py) saves `report.page_evidence` and
  the answer under `youtube_evidence` in `--out` (seven-day workflow artifact).
  Verify first-ten rank manually after title/channel checks.
- With `browser.takeover.enabled` (shipped true), job owners can approve or deny
  mid-action requests/forms within 5s of clicking or pressing Enter.
  Finish awaits both and in-flight writes. `POST /api/browser/jobs/{job_id}/approve`
  requires request ID, body SHA-256, confirmation and reason. Approval binds
  method, URL and body, rechecking sign-in after policy reads. Password
  changes, resets, role changes, disablement and deletion cancel jobs.
  Waiting ends at `browser.takeover.wait_sec` (once per action), the deadline
  or a held `navigate`. Chrome cancellations stay held. Other holds
  never prompt. Restart ends all jobs.
- A killed task's temporary profile lasts until the next task or start.
  Workers and documents over 16 MiB are blocked. WebRTC uses proxied TCP.
  No screenshots. Alerts are reported and dismissed. `/goal`
  and `/loop` have no browser tools.

Tests: [source](../src/common/browser_host.rs), [fixtures](../.github/workflows/README.md),
`scripts/browse-console-acceptance.mjs`.

## Roadmap: broader browser use

1. Approve a page-initiated request, or resume after handoff.
2. Allow cookieless public GET subresources; navigation stays on granted origins.

## Roadmap: computer use

`computer.enabled` ships false. Browser grants confer no native input or capture authority.
