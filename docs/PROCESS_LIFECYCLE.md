# Subprocess lifetime and capture

The shim and synchronous argv runner share a subprocess owner and
deadline for nonblocking pipe I/O. Stdin is written during stdout/stderr
capture, avoiding pipe deadlock. Cancellation can complete shortly after its
HTTP acknowledgement. The 4 MiB capture bound refuses oversized
stdout/stderr. Verification overflow is a setup error. Publication overflow
records an indeterminate outcome and must not be retried blindly.
Cancellation signals a blocking worker with no detached readers. The direct
child stays unreaped until group signaling completes.

macOS uses bounded `libproc` enumeration and identity checks for observed
descendants across groups. Linux uses process-group cleanup. Reparenting,
enumeration failure or a hard-killed owner can leave descendants. Filesystem
and network restrictions are separate. Browser shutdown closes the
sidecar's stdin and kills a lingering sidecar after five seconds.
The sidecar owns Chrome; this path claims no process-tree containment
([browser policy](Browser-Use.md)).

## Child environments

[Child environment policy](../src/common/child_env.rs) applies telemetry
opt-outs last for MCP, GitHub CLI and verification. The PDF worker has an
empty environment, deadlines and resource ceilings. A heap-cap marker plus
`SIGABRT` reports `PDF_LIMIT`; other aborts stay local failures.
On macOS every web research run, synchronous or detached, holds a scoped
`caffeinate -i` idle-sleep guard until it ends. Signals report `signal` with
`status` unset in `process::Output`.

## MCP stdio diagnostics

Stderr is drained and discarded. Early stdout close returns fixed
`MCP_STDIO`. Reply size (unterminated lines included) and call time
are [bounded](MCP.md#inspect-and-troubleshoot).

### Explicit MCP lifecycle policy

- **Linux strict.** systemd owns a nondelegated cgroup v2 with aggregate
  process and memory limits. Bubblewrap adds a PID namespace. The supervisor
  verifies membership and uses a private liveness socket. Scratch disk is
  unmetered. Unrestricted network requires a separate grant.
- **`process_group`.** Explicit exception under Linux bubblewrap or macOS
  Seatbelt: best-effort cleanup, no `limits`. macOS refuses strict.

## Desktop ownership and recovery

The desktop's inherited control pipe requests backend shutdown on EOF.
`flock` serializes home ownership; coding
operations reload under the per-run lease. Reconciliation marks a
worker interrupted only once its released lease proves it ended; legacy
running state stays unknown ([desktop recovery](DESKTOP.md#closing-quitting-and-recovery)).
Tests: `tests/process_lifecycle.rs`,
`tests/process_writer_outcome.rs` and platform MCP lifecycle tests.
