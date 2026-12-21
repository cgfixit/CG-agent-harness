# CG Agent Harness for macOS

## Install and launch

Quit any running copy, then install the universal **CG Agent Harness.app**
(ad-hoc signed, unnotarized, macOS 12+). Verify checksums before any
Gatekeeper approval. From Finder, the shell opens WKWebView and runs its
bundled backend. Fresh admin setup: [first run](INSTALL.md#6-first-run).

## Home and credentials

[Home selection](INSTALL.md#home-and-optional-credentials) and
[key rules](INSTALL.md#supported-managed-keys) cover setup. Config,
credentials and runs survive bundle replacement; reopening may need login.

## Ownership, ports and security boundaries

The shell verifies the bundled sidecar's SHA-256, starts its absolute path
from `/` and checks protocol, PID, inherited-pipe challenge and readiness
(certificate-pinned HTTPS; loopback HTTP only where `tls.enabled` is off).
The sidecar binds loopback port zero, so it cannot adopt another listener.
The console still needs its own login; the CLI's guarded API applies. Native Setup offers
status, retry, model checks, offline Cargo preparation and public
certificate export; no setup operation accepts a command. Export refuses
overwrites and installs no trust: compare the shown
fingerprint before [browser trust](SECURE_RESEARCH.md#https-and-native-trust).

The console accepts only the owned origin. Other validated HTTP(S) links
need native confirmation before opening outside the app; new webviews and
downloads are denied. After confirmation, the globe runs the bundled web
launcher in Terminal, opening the backend in the default browser (own
sign-in, no native capabilities). An OS home lock excludes concurrent
servers. The coding pipeline still crosses the I6 child boundary; signing
is not the check sandbox.

## Finder setup and local inference

Setup finds tools in known directories, not `PATH`. An owner-private `desktop-tools.json` can add up to eight absolute,
user-owned directories that reject other-user writes:
`{"directories":["/absolute/tool-directory"]}`.

**Check installed chat and planner models** probes eligible loopback
inventories ([states and fallback](MODELS.md#exact-model-diagnostics-and-optional-fallback)).
**Choose repository and prepare offline** runs the hash-verified bundled
preparer with fixed arguments; supply Python, pinned Cargo/Rust, SDK,
`Cargo.lock` and cached dependencies first. Online preparation is CLI-only.

## Closing, quitting and recovery

Window close keeps the backend alive; Dock reopen and relaunch focus the
same home. Cmd-Q mid-work offers **Keep running** or **Cancel work
and quit**; parent pipe EOF requests shutdown. A stalled startup may be
a macOS file-access prompt. If Setup names a `harness.json` field, correct
or remove it, then retry.

After a restart, see [retained jobs](INSTALL.md#retained-jobs-and-runs):
use `/agent runs` and `/agent status <id>` before discarding work. With the server
stopped, preserve run evidence before archiving damaged job history.
Cleanup has [platform limits](PROCESS_LIFECYCLE.md).

## Rebuild and verify

Packaging needs an Apple Silicon Mac with rustup's
[pinned toolchains](DEPENDENCIES.md), Xcode Command Line Tools and, for
universal builds, `aarch64-apple-darwin` and `x86_64-apple-darwin` on both.
Build with `scripts/package-desktop.sh --universal --dmg` (arm64 without
`--universal`). The packager signs the combined backend, then embeds its
hash in the shell; keep that signature. Dirty builds need
`CGAH_ALLOW_DIRTY=1` and get a development marker.

Run `scripts/verify-desktop-bundle.sh 'dist/CG Agent Harness.app' universal`,
check `dist/SHA256SUMS` and read `Contents/Resources/COMMIT`.
`scripts/test-desktop-backend.py` accepts `CGAH_TEST_BINARY`. WKWebView
acceptance uses a disposable home: Finder launch, setup and a guarded
action. An Intel cross-build proves no native Intel behavior.

## Update, recovery and uninstall

Verify the new archive, quit the old owner and replace the bundle; the home
outlives the app. Preview a
separate home reset with `scripts/reset-macos.sh`.

### Reset failure and recovery

The reset preflights selected Keychain entries; a later failure preserves
the home and reports the deletions made, which cannot be rolled back. With the harness
stopped, fix access and rerun on the same home (missing items are skipped).
A home backup alone cannot restore Keychain items.

## Browser sessions

The backend writes its compiled-in `/browse` sidecar into `<home>/browser`
and runs that copy, never the bundle's; a bundled sidecar or lockfile that
differs from the build is refused (reinstall the app). Run
`cgagentharness browser prepare` once for its packages
([browser use](Browser-Use.md)).
