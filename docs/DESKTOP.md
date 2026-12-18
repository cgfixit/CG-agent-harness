# CG Agent Harness for macOS

## Install and launch

Quit any running copy before installing the complete universal
**CG Agent Harness.app**. It is ad-hoc signed and unnotarized, targeting
macOS 12 or newer. Verify source and checksums before any per-app
Gatekeeper approval (macOS behaviour). From Finder, the shell opens
WKWebView and runs its bundled backend. Fresh admin setup: [first run](INSTALL.md#6-first-run).

## Home and credentials

[Home selection](INSTALL.md#home-and-optional-credentials) and
[key rules](INSTALL.md#supported-managed-keys) cover setup. Setup preserves pending imports.
Config, credentials and runs survive bundle replacement.
Private webview storage may require login on reopening.

## Ownership, ports and security boundaries

The shell verifies the bundled sidecar's SHA-256, starts its absolute path
from `/` and checks protocol, PID, inherited-pipe challenge and readiness
(certificate-pinned HTTPS; loopback HTTP only where `tls.enabled` is off). The sidecar binds loopback port zero, so it cannot adopt another
listener. API guards still apply. Native Setup offers status, retry, model
checks, offline Cargo preparation and public certificate export. Readiness
authenticates the owned service; the console still needs its own login.
The bundled backend hosts the same guarded API as the CLI, and no setup
operation accepts a command. Export uses a chooser, refuses overwrites and
installs no trust. Compare the shown fingerprint before
[browser trust](SECURE_RESEARCH.md#https-and-native-trust).

The console accepts only the owned origin. Other validated HTTP(S) links
need native confirmation before opening outside the app. New webviews and
downloads are denied. After native confirmation, the globe runs the bundled
web launcher in Terminal, opening the backend in the default browser (own
sign-in, no native capabilities).
An OS home lock excludes concurrent servers. A private Unix socket can
focus the existing desktop. The coding pipeline still crosses the I6
child boundary; hardened signing does not provide the check sandbox.

## Finder setup and local inference

Setup discovers tools in known directories, not inherited `PATH`. An
owner-private `desktop-tools.json` can add up to eight absolute,
user-owned directories that reject other-user writes:
`{"directories":["/absolute/tool-directory"]}`.

**Check installed chat and planner models** probes eligible loopback
inventories. See [states and fallback](MODELS.md#exact-model-diagnostics-and-optional-fallback).
**Choose repository and prepare offline** runs the hash-verified bundled
preparer with fixed arguments. Supply Python, pinned Cargo/Rust, SDK,
`Cargo.lock` and cached dependencies first. Online preparation is CLI-only.

## Closing, quitting and recovery

Closing the window keeps the backend running. Dock reopen or relaunch focuses
the same home. Cmd-Q mid-work offers **Keep running** or **Cancel work
and quit**. Parent pipe EOF requests shutdown. Check for macOS file-access
prompts during startup. If Setup names a `harness.json` field, correct or
remove that field, then retry.

After a restart, see [retained jobs](INSTALL.md#retained-jobs-and-runs).
Use `/agent runs` and `/agent status <id>` before discarding work. Jobs and
run evidence are stored separately: with the server stopped, preserve
evidence before archiving damaged job history. Process cleanup has
[platform limits](PROCESS_LIFECYCLE.md).

## Rebuild and verify

Packaging requires an Apple Silicon Mac with rustup's
[pinned toolchains](DEPENDENCIES.md), Xcode Command Line Tools and, for
universal builds, `aarch64-apple-darwin` and `x86_64-apple-darwin` on both.
Build with
`scripts/package-desktop.sh --universal --dmg` (without `--universal`,
arm64). The packager signs the combined backend, then embeds its hash in
the shell; keep that signature. Dirty builds require
`CGAH_ALLOW_DIRTY=1` and get a development marker.

Run `scripts/verify-desktop-bundle.sh 'dist/CG Agent Harness.app' universal`,
check `dist/SHA256SUMS` and read `Contents/Resources/COMMIT`.
`scripts/test-desktop-backend.py` accepts `CGAH_TEST_BINARY` for the
bundled sidecar. For WKWebView acceptance, use a disposable home and check
Finder launch, setup and a guarded action on the packaged backend. Release
output includes both Apple CPU slices; an Intel cross-build does not
prove native Intel behavior.

## Update, recovery and uninstall

Verify the new archive, quit the old owner (releasing its home lock) and
replace the bundle. The home and run evidence outlive the app. Preview a
separate home reset with `scripts/reset-macos.sh`.

### Reset failure and recovery

The reset preflights selected Keychain entries. A later delete or lookup
failure preserves the home and reports the successful-delete count.
Completed Keychain deletions cannot be rolled back. With the harness
stopped, fix access and rerun on the same home; missing items are skipped.
A home backup alone cannot restore Keychain items.

## Browser sessions

The app bundles the sidecar, not its packages: run its
`cgagentharness browser prepare` once ([browser use](Browser-Use.md)).
