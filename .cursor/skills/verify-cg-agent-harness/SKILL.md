---
name: verify-cg-agent-harness
description: Verify the signed Mac Harness CLI, authenticated browser console or native WKWebView against a specific candidate revision.
---

# Verify CG Agent Harness

## Launch

From the skill checkout, set `candidate` to the absolute clean product checkout and `evidence` to a new directory under an existing private parent. If needed, run `bash scripts/package-desktop.sh` from the candidate on arm64 macOS. Choose one surface at a time.

```sh
.cursor/skills/verify-cg-agent-harness/scripts/drive cli "$candidate" "$evidence"
```

Replace `cli` with `browser` or `native` for interactive checks. Launch creates an isolated home, strips inherited credentials and disables model warmup and automatic tuning.

## Doctor

The helper checks the signature and embedded commit against candidate HEAD. For browser, run `lsof -nP -a -p "$pid" -iTCP -sTCP:LISTEN` using the printed PID. For native, obtain the backend PID with `pgrep -P "$pid" -x cgagentharness` and inspect that listener. Match the visible window origin. On a collision, exit and relaunch with a new evidence directory.

## Drive

Use the [feature map](features/README.md). Read the one-time code privately from the printed home's `setup-code`. Sign in as admin and replace it with a disposable password. Ready means the authenticated composer is available.

## Evidence

Record the action, observed result and isolated home shown by `/status`. Save a post-login screenshot with the identity receipt. CLI writes its own result. Keep credentials and setup screens out of evidence.

## Cleanup

Stop the foreground helper with Ctrl-C or close its owned native window. Check the recorded listener is gone and the evidence still opens. A closed browser tab leaves its server running.

## Helpers

`scripts/drive` accepts surface, candidate checkout and fresh evidence directory.
