---
name: verify-cg-agent-harness
description: Drive CG-agent-harness account sign-in, the loopback console, a web URL check, and netconnect status from an empty home. Use for a Linux proof of the CLI or the loopback console. The signed Mac app stays unverified here.
---

# Verify CG Agent Harness

Use this skill to launch one disposable console and prove one user action.
Do not copy the neighboring skills.

- A supplied patch you are trying to break is
  [verification-specialist](../verification-specialist/SKILL.md).
- Scoped checks after a code change are
  [cgagentharness-verify](../../../.codex/skills/cgagentharness-verify/SKILL.md).
- The operator smoke, fake model, and Chrome fixtures are
  [run-cg-agent-harness](../run-cg-agent-harness/SKILL.md). That skill is operator-only.
- The signed macOS bundle is
  [cgagentharness-release](../../../.codex/skills/cgagentharness-release/SKILL.md).
- Keep the map honest with `/maintain-verification-skill`.

Entry points this repo ships are the CLI (`serve`, `account`, `web`, `tls`,
`netconnect`, `mcp-key`), the loopback console, a default-off MCP gateway
(`mcp.server.enabled` is false in `assets/config.default.yaml`), and the Mac
app. This skill drives the CLI and loopback HTTP. It does not enable MCP, and
it does not treat a Linux process as the Mac app. See [features/native.md](features/native.md).

Build once from the candidate checkout. Keep `CARGO_TARGET_DIR` outside the
checkout when the stop hook rejects an untracked `target/` directory.

```bash
cargo build --locked --bin cgagentharness
export CGAH_BIN="$CARGO_TARGET_DIR/debug/cgagentharness"
```

`scripts/start-web.sh` and [INSTALL.md](../../../docs/INSTALL.md) use
`cargo build --release --locked` for ordinary operation. A debug binary proves
the same commands and does not prove release packaging or the signed app.
Set `CGAH_BIN` to `target/release/cgagentharness` when that binary is the one
under test.

## Launch

Pick a new evidence directory outside the checkout. `launch` creates it.

```bash
bash .claude/skills/verify-cg-agent-harness/scripts/drive.sh launch /tmp/cgah-evidence-ONE
```

`launch` exits 0 only when the new home is usable. Usable means all of these,
not merely an open port.

- The recorded pid is still running.
- That pid is listening on `127.0.0.1` at the chosen port.
- `tls certificate` wrote a public certificate.
- `GET /api/status` returns JSON with `auth_enabled` true, this binary's
  version, and `status` equal to `login required for operational details`.
- `<home>/setup-code` is a non-empty file.

The child is started with `env -i`. Provider keys and `CGAGENTHARNESS_API_KEY`
are empty. `CGAGENTHARNESS_AGENTIC_WRITE_DISABLE=1`. `HOME` is an empty
scratch directory, not the operator's home. The URL is `https://127.0.0.1:<port>`.
A fresh home turns TLS on. `launch` writes `run.env`, `launch.txt`,
`status-before.json`, and a copy of the server log. It also writes
`<home>/verify-password` (mode 0600) for the account journey. That file is
verification scaffolding. Cleanup deletes it with the home.

Exit 4 means the evidence path already exists, the path is inside the
checkout, or cleanup was asked to delete something it does not own. Exit 2
means the server exited or never became usable. Exit 3 is not used. A second
`launch` on the same evidence path is refused. One home has one server.

## Doctor

Run this before the first drive, and again after anything surprising.

```bash
bash .claude/skills/verify-cg-agent-harness/scripts/drive.sh doctor /tmp/cgah-evidence-ONE
```

Doctor is read-only. It checks that the pid is alive, that `/proc/<pid>/exe`
is the recorded binary, that the binary's sha256 and `git rev-parse HEAD`
still match `launch.txt`, and that this pid owns the listen socket. It curls
`/api/status` and requires the crate version. Auth is valid when either
`setup-code` exists and `GET /api/auth/setup-status` reports `setup_code`
true, or `account whoami` returns username `admin`. It fails if the scratch
`HOME` gained a `.CGagentHarness` directory. `/proc` is required. Off Linux,
doctor is unverified.

## Drive

Read [features/README.md](features/README.md) and one feature file. Source
`run.env` so `CGAGENTHARNESS_HOME`, `CGAH_URL`, and `CGAH_BIN` are set.

```bash
set -a
# shellcheck disable=SC1091
. /tmp/cgah-evidence-ONE/run.env
set +a
```

Pass `--url "$CGAH_URL"` on every `account` and `web` command. Without it,
the CLI uses port 8790 from `harness.json`, which is not this server.
`serve --port` does not rewrite that file.

Drive the real CLI and the loopback routes. Do not call a test-only route.
Capture the command and the following state. Keep `setup-code`,
`verify-password`, and `cli-session.json` out of the evidence directory.
Do not run with `set -x` while those files are read.

## Evidence

The evidence directory is the path you gave `launch`. These files survive
cleanup.

| File | What it proves |
|---|---|
| `launch.txt` | pid, port, URL, home, binary, sha256, crate version, source SHA |
| `status-before.json` | public status before sign-in |
| `serve.log` | startup log copied at ready time |
| `doctor.txt` | redirect doctor stdout here |
| `login.json`, `password.json`, `whoami.json` | account CLI bodies |
| `status.json` | authenticated status, including `home` |
| `web-check.json`, `netconnect.json` | later feature proofs |
| `cleanup.txt` | pid stopped and home removed |

A proof shows the action and the resulting state. A passing dry run still
needs an observation of what it did not touch. `web check` must not be
treated as network-free only because the notice says so. Compare the home
file list. `netconnect diag` is out of this lane because it can send packets.

## Cleanup

Stop only the pid in `run.env`, and only after `/proc/<pid>/environ` still
contains that home and the executable name is `cgagentharness`. Then delete
the disposable home and the scratch `HOME`. Never use `killall`, `pkill`, or
the process name alone.

```bash
bash .claude/skills/verify-cg-agent-harness/scripts/drive.sh cleanup /tmp/cgah-evidence-ONE
```

Confirm `run.env` is gone, `launch.txt` is still readable, and nothing is
listening on the recorded port. A second cleanup is a no-op. It does not
kill a recycled pid. If `launch` fails, it has already stopped anything it
started. Use a new evidence directory for the next attempt.

## Helpers

`scripts/drive.sh` is the helper. Invoke it with `bash` and the three
subcommands above. It is executable. `launch` and `cleanup` change only the
evidence directory and the temporary homes they created. `doctor` does not
write the evidence directory. Redirect its stdout yourself.
