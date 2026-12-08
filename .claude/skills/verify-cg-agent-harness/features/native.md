# Native Mac app

Unverified on Linux. The signed app, its WKWebView, and the macOS sandbox
are a different program from `cgagentharness serve` on this machine. Do not
mark this file passed from a Linux run.

## Sub-features

- `native-bundle` is the built `CG Agent Harness.app`.
- `native-signature` is `codesign` on that bundle.
- `native-commit` matches `Contents/Resources/COMMIT` to the candidate SHA.
- `native-window` shows the disposable home after sign-in.

## How to get to it (user POV)

- Install the universal ZIP or a Bundle artifact, as [INSTALL.md](../../../../docs/INSTALL.md) describes.
- Quit any copy already running, then open the candidate app.
- Sign in as admin and replace the setup code. Send `/status` in the native composer.

## Driving it with drive.sh

Preconditions:

- The machine is arm64 macOS. This Linux helper cannot satisfy that.
- `CGAH_BIN` is the binary inside the candidate bundle, not a `cargo` debug build.
- Read [cgagentharness-release](../../../../.codex/skills/cgagentharness-release/SKILL.md) before trusting a bundle.

- **Unverified bundle.** `bash scripts/package-desktop.sh` from the candidate checkout. Confirm `Contents/Resources/COMMIT` equals `git rev-parse HEAD`.
- **Unverified signature.** `codesign --verify --deep --strict` on `CG Agent Harness.app`.
- **Unverified window.** Launch that app with a disposable `CGAGENTHARNESS_HOME`. Match the WKWebView origin to the child listen port. Sign in and send `/status`. The reply shows that home.
- **Do not substitute.** `drive.sh launch` on Linux does not run this list. Record each bullet unverified until a Mac run captures it.

## Gotchas

- #1270 added `.cursor/skills/verify-cg-agent-harness/` for the signed app. #1314 deleted `.cursor/`. Do not recreate it.
- A browser window pointed at a Linux `serve` is not the native window.
- An ad-hoc signature is not Developer ID acceptance. The release skill owns that distinction.
- Keep the operator's installed app running on its own home. This journey uses a different home.
