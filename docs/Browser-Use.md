# Browser use and computer use

## What works today

`/browse <site> [https://site ...] <task>` or `POST /api/browser/run` with
`{task, origins}` starts a Chrome task driven by the selected local model.
An authenticated administrator needs literal `browser.enabled: true` (shipped,
restart-only). One task holds the shared model gate; `/browse cancel` stops
it. A bare first site implies HTTPS (file-like: submit twice); further
grants are explicit URLs.

The shim launches `cgagentharness browser run`, which starts the
[sidecar](../browser/sidecar.mjs) with Playwright 1.66.0, installed Chrome
and a temporary profile. A clone needs
`PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm ci --ignore-scripts` in `browser/`.
The app writes its compiled-in sidecar to `<home>/browser` beside
`browser prepare`'s Playwright, refusing a bundled sidecar, manifest or
lockfile unlike the build. Its environment holds no keys, so
`models.local_llm.api_key` must be literal, not `env:NAME`; task
text travels in a private file, hashed for audit.

Observations carry expiring ARIA refs, 40 elements and 4,000 characters;
`observe` takes `page` and `find`. A tuned window too small for the task
returns `409 BROWSER_WINDOW` before launch. Shipped limits: 12 turns, 300
seconds (20 reserved to report); turn exhaustion or a later model timeout
returns a partial report (`finished: false`, see `report.stopped`).
Three consecutive failures stop a task; a tab or cross-site frame stuck in
a script costs each action a bounded wait. Tasks run as detached jobs.

- Grants are exact public origins, apart from the web allowlist. An
  ungranted redirect from `navigate`, a link or Enter fails naming its
  origin; a block-listed main-frame load fails naming no URL; a blocked
  subresource or iframe stays ok. Every request and redirect meets current
  block policy; the loopback proxy pins public addresses; private access is
  fixture-only. `navigate` takes a task URL, granted
  root, page URL or shown link.
- CDP Fetch holds each write separately, redirects and mid-load forms
  included; `navigate` still returns the page. Typed text from neither task
  nor page is held. Targeting a secret field, or one with unreadable
  attributes, ends the task with a handoff.
- `read_only: true` asks no one: holds stay background, never ending the
  task.
- With `browser.takeover.enabled` (shipped true) the job owner can approve a
  mid-action request, or a form within 5s of click or Enter; finish awaits
  both and in-flight writes. `POST /api/browser/jobs/{job_id}/approve` needs
  request ID, body SHA-256, confirmation and reason, and binds method, URL
  and body under current policy. Waiting ends at `browser.takeover.wait_sec`
  (one per action), the deadline or a held `navigate`. A request Chrome
  cancels while waiting is refused and stays held. Other holds get no prompt.
  Reopening the session reshows it; a restart resumes nothing.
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

Native app automation is a [scaffold](../src/common/computer.rs):
`computer.enabled` ships false and has no caller. Browser grants confer no Accessibility, screen capture or
desktop input authority.
