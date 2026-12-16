# Netconnect

Fail-closed LAN observation. `status` collects nothing; `devices` and the
LAN panel read local tables without sending packets; only `diag` dials.
See [invariants](../INVARIANTS.md#netconnect-is-fail-closed-and-lan-scoped).

## Gates

All `netconnect.*` flags ship false. An active tier needs literal
`enabled: true`, its own literal true flag and nonempty accepted scope.
An armed tier may still have no implementation. Changes need a server
restart; the CLI loads config on each invocation.

## `allowed_cidrs`

Up to 64 distinct canonical IPv4 CIDRs, /16 through /32, wholly inside
RFC1918 or loopback ([full rules](../INVARIANTS.md#netconnect-is-fail-closed-and-lan-scoped)).
Any invalid entry refuses the list; empty scope refuses every target.
Interfaces, neighbors, gateways and a route's whole prefix must be in scope.

## Other keys

The active probe uses only configured IPv4 `diagnostics_targets` and
`port_allowlist`, inside scope; no names or caller-provided ports. The
bounds below cap diagnostics; see [shipped config](../assets/config.default.yaml)
for values and [src/netconnect](../src/netconnect/README.md) for validation.
Passive and diagnostic commands never use the stored throughput, automation
or MQTT endpoint.

| Bound | Accepted values |
|---|---|
| `diagnostics_targets` | Up to 64 distinct in-scope IPv4 literals |
| `port_allowlist` | Up to 128 distinct integers, 1–65535 |
| `host_cap` | 1–4096 |
| `rate_limit_per_min` | 1–10000 |
| `connect_timeout_ms` | 100–60000 |
| `max_dials` | 1–65536 |

To enable passive reporting, merge into the existing YAML:

```yaml
netconnect:
  enabled: true
  allowed_cidrs: [192.168.1.0/24]
```

## CLI

```text
cgagentharness netconnect [--config /path/to/config.yaml] status|devices|diag
```

JSON goes to stdout; warnings and failures to stderr.
Exit 0 completed, 2 collector/OS failure, 3 invalid config, 4
disabled, refused or budget-truncated. `status` may succeed with empty
scope and `active_tiers_refused: true`. `devices` reports `packets_sent: 0`.
Linux reads proc tables and interfaces; macOS runs fixed-argv arp and
netstat plus interface reads; other platforms report unsupported collectors. Scope filters all exposed rows.
Labels that survive validation are emitted as `{"value":"…","untrusted":true}`.
Interface and route labels must start with an ASCII alphanumeric and use
only alphanumerics, underscore, period, colon or hyphen. Invalid labels
are omitted. Hostnames are capped, controls stripped.

## `/net` and its aliases

`/net`, `/netconnect`, `/lan`, `/scan`, `/ports` and `/speed` are one
family. `status` and `devices` open the read-only LAN panel.
`diag` calls the budgeted probe. `ports`, `watch` and `device` refuse.
Misspellings suggest, never execute.

## Panel

Guarded `GET /api/netconnect` shows gates, scope, tier flags and passive rows.
It loads passive data only when enabled, supplies no scan or control
input, and query parameters cannot choose commands or addresses.
Tool inventory separates diagnostic enablement from invocation.
See [routes](API_ROUTES.md#console-and-status).

## Tiers in this build

Only diagnostics is active-capable. `passive_listen` joins no multicast.
Discovery, port scanning, throughput, anomaly detection and device
control have flags without implementations. A configured throughput
endpoint can warn at load; it is never contacted.

## Diagnostics

`netconnect diag`, `/net diag` and guarded `GET /api/netconnect/diag`
probe the configured target/port pairs, given enabled diagnostics,
scope, targets and ports; a gate refusal returns HTTP 409.

One sequential payload-free TCP connect per pair. The dialer rechecks
scope. Results are `open`, `closed`, `timeout`, `unreachable` or
`refused_scope`; successful sockets close immediately. The
[dial budget](../INVARIANTS.md#netconnect-is-fail-closed-and-lan-scoped)
can stop a run early: HTTP 200 with `ok: false`, `NETCONNECT_BUDGET` and
`truncated_reason`. `/net diag` and the route probe in the server, sharing
one rate bucket and stopping on request drop or deadline; the CLI probes in
its own process with a full bucket.
