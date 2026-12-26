---
name: run-cg-agent-harness
description: Build, run, drive, screenshot, and smoke-test the cgagentharness console (Rust axum server + browser UI) on a headless Linux box with a fake local model. Use when asked to run, start, launch, screenshot, or verify the harness/console/server end-to-end.
disable-model-invocation: true
---

# Run and verify the harness

Fresh homes use HTTPS and restricted account bootstrap. Use the maintained
public-backend and browser scripts below. Never assume HTTP/auth-off startup on a
real home or use a key as a login substitute.

From the repository root, with the pinned toolchain and an isolated home:

```bash
cargo build --release --locked
python3 scripts/test-desktop-backend.py
node scripts/chat-browser-acceptance.mjs
```

The Python suite uses disposable homes, a real built backend, HTTPS/account
login and a mock local model; one test fetches `https://example.com/` directly,
so it fails (`WEB_FETCH_FAILED`) without unproxied egress. `CGAH_TEST_BINARY`
selects another binary (`target/debug/cgagentharness` skips the release build). The
browser suite uses installed Chrome and a Node runtime with WebSocket; it serves
mock APIs and checks the real console/CSP. `CHROME_BIN` selects Chrome. Neither
suite establishes actual-model or native WebKit acceptance.

Without a model or Chrome, the
[verify-cg-agent-harness](../verify-cg-agent-harness/SKILL.md) `drive.sh` lane
launches one disposable HTTPS console and proves sign-in in seconds.

For `/browse` (Playwright sidecar plus installed Chrome), mirror CI's
`browser-guards` job as an unprivileged user; Chrome keeps its sandbox, so the
fixtures refuse root:

```bash
(cd browser && PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm ci --ignore-scripts)
cargo build --locked --features test-support --bin cgagentharness
for mode in guards takeover enter reach; do
  target/debug/cgagentharness browser "$mode" --sidecar=browser/sidecar.mjs
done
target/debug/cgagentharness browser --sidecar=browser/sidecar.mjs
target/debug/cgagentharness browser-verify --sidecar=browser/sidecar.mjs
python3 scripts/test-browser-route.py target/debug/cgagentharness
node scripts/browse-console-acceptance.mjs target/debug/cgagentharness
```

A hand-written `config.yaml` must be mode 0600, and every omitted ship-true key
reads as off (except `config::MISSING_MEANS_ON`); `serve` logs one WARN naming them.

For a real disposable Chrome/model coding workflow, follow
`docs/CODING_PIPELINE.md` and `scripts/browser-fixture.py`. That fixture explicitly
opts into HTTP, retains account login, uses a local bare remote and mocks GitHub
publication. No actual GitHub write is part of acceptance.

For ordinary operation:

```bash
./target/release/cgagentharness serve
```

Use an unused port and one server per home. A fresh installation signs in as
`admin` with the one-time code in `<home>/setup-code` and requires password replacement. Native app trust and external
browser trust differ; follow `docs/SECURE_RESEARCH.md` rather than bypassing
certificate checks. Use its authenticated `account` and `web` CLI examples for
terminal operations. Preserve existing home/config/model state and never set a
global Git identity for disposable tests.

Run repository checks per `AGENTS.md`. Native desktop verification is
macOS-only: `scripts/e2e-live-mac.py` drives an installed app against real Ollama
and Chrome (`macbook-e2e.yml` runs it on the operator's Mac). Linux builds prove
no sandbox or WebKit equivalence.
