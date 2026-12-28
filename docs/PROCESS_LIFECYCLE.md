# Subprocess lifetime and capture

The shim and argv runner share a subprocess owner and deadline;
stdin is written during nonblocking capture, so pipes cannot deadlock.
Cancellation can finish shortly after its HTTP acknowledgement. The 4 MiB capture bound refuses oversized stdout/stderr:
verification overflow is a setup error; publication overflow records an
indeterminate outcome that must not be retried blindly. The direct child stays
unreaped until group signaling completes.

macOS uses bounded `libproc` enumeration and identity checks for observed
descendants across groups; Linux uses process-group cleanup. Reparenting,
enumeration failure or killed owners can leave descendants. Browser shutdown closes
the sidecar's stdin, killing it after five seconds; it owns
Chrome, so this claims no tree containment ([browser policy](Browser-Use.md)).

## Child environments

[Child environment policy](../src/common/child_env.rs) applies telemetry
opt-outs last for MCP, GitHub CLI and verification. The PDF worker has an
empty environment, deadlines and resource ceilings; a heap-cap marker plus
`SIGABRT` reports `PDF_LIMIT`. Other aborts stay local failures.
Each macOS web research run tries `caffeinate -i` to prevent idle sleep.
Check `held` in `web_research_keep_awake`. Signals report `signal`
with `status` unset.

## MCP stdio diagnostics

Stderr is discarded; early stdout close returns fixed `MCP_STDIO`. Reply size (unterminated lines included) and call time are
[bounded](MCP.md#inspect-and-troubleshoot).

### Explicit MCP lifecycle policy

- **Linux strict.** systemd owns a nondelegated cgroup v2 with aggregate
  process and memory limits; bubblewrap adds a PID namespace. The
  supervisor verifies membership over a private liveness socket. Scratch
  disk is unmetered; open network needs a separate grant.
- **`process_group`.** Exception under Linux bubblewrap or macOS
  Seatbelt: best-effort cleanup, no `limits`. macOS refuses strict.

## Desktop ownership and recovery

The desktop's control pipe requests backend shutdown on EOF.
`flock` serializes home ownership; coding operations reload under the
per-run lease. A worker is marked interrupted only once its released
lease proves it ended; legacy running state stays unknown
([desktop recovery](DESKTOP.md#closing-quitting-and-recovery)). Its status shows
edits and new files, except Git-ignored ones. Tests:
`tests/process_lifecycle.rs` and `tests/process_writer_outcome.rs`.
