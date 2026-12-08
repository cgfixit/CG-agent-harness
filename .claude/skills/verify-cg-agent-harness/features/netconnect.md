# netconnect status

`netconnect status` prints the LAN gates. With the shipped config it refuses
because `netconnect.enabled` is false. It sends no packets. `diag` is the
action that can dial, and this journey does not run it.

## Sub-features

- `netconnect-status` exits 4 and reports `NETCONNECT_DISABLED`.
- `netconnect-isolated` reads the disposable home, not `~/.CGagentHarness`.
- `netconnect-no-diag` does not run `diag`.

## How to get to it (user POV)

- Run `cgagentharness netconnect status` to see whether LAN tools are on.
- Run `cgagentharness netconnect devices` for interfaces and neighbors. It also sends no packets. This journey uses `status` only.

## Driving it with drive.sh

Preconditions:

- `drive.sh launch` has created the home, so `config.yaml` exists.
- The server may stay up. `status` does not use the listen port.

- **Status.** `"$CGAH_BIN" netconnect --config "$CGAGENTHARNESS_HOME/config.yaml" status > "$CGAH_EVIDENCE/netconnect.json"` exits 4. The JSON has `"ok": false`, `"code": "NETCONNECT_DISABLED"`, `"enabled": false`, and `"message": "netconnect.enabled is false"`.
- **No diag.** The command line does not contain `diag`. Do not add it to see a richer failure.

## Gotchas

- Exit 4 is the closed gate, not a crash. Exit 0 would mean the gate was on.
- Without `--config`, `netconnect` uses `CGAGENTHARNESS_HOME` when that variable is set, otherwise `~/.CGagentHarness`. Always pass `--config` in this lane.
- `diag` can send packets when the diagnostics tier is allowed. Do not run it to prove `status`.
- A quoted `"true"` in YAML is still off. This journey uses the seeded file, which says `enabled: false`.
