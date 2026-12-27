# Netconnect

Fail-closed LAN observation ([invariants](../INVARIANTS.md#netconnect-is-fail-closed-and-lan-scoped)):
`status` collects nothing; `devices` and the LAN panel read local tables
without sending packets; only `diag` dials.

## Gates

All `netconnect.*` flags ship false. An active tier needs literal
`enabled: true`, its own literal true flag and nonempty scope; an armed tier
may still lack an implementation. Changes need a server restart; the CLI
reads config each run.

## `allowed_cidrs`

Up to 64 distinct canonical IPv4 CIDRs, /16–/32, wholly inside RFC1918
or loopback ([full rules](../INVARIANTS.md#netconnect-is-fail-closed-and-lan-scoped)).
One invalid entry refuses the list; empty scope refuses every target.
Interfaces, neighbors, gateways and a route's whole prefix must be in scope.

## Other keys

The active probe dials only configured in-scope IPv4
`diagnostics_targets` and `port_allowlist`: no names, no caller ports.
Values: [shipped config](../assets/config.default.yaml); validation:
[src/netconnect](../src/netconnect/README.md). Passive and diagnostic
commands never use the stored throughput, automation or MQTT endpoint.

Accepted: `diagnostics_targets` ≤64 distinct in-scope IPv4 literals,
`port_allowlist` ≤128 distinct ports (1–65535), `host_cap` 1–4096,
`rate_limit_per_min` 1–10000, `connect_timeout_ms` 100–60000, `max_dials`
1–65536.

Passive reporting (merge into existing YAML):

```yaml
netconnect:
  enabled: true
  allowed_cidrs: [192.168.1.0/24]
```

## CLI

```text
cgagentharness netconnect [--config /path/to/config.yaml] status|devices|diag
```

JSON to stdout, warnings and failures to stderr. Exit 0 completed, 2
collector/OS failure, 3 invalid config, 4 disabled, refused or
budget-truncated. `status` may succeed with empty scope and
`active_tiers_refused: true`; `devices` reports `packets_sent: 0`. Linux
reads proc tables (skipping `0x0` ARP) and interfaces; macOS runs fixed-argv
arp and netstat (including shorthand CIDRs) plus interfaces; other OSes
report unsupported. Scope
filters every row. Labels are emitted as
`{"value":"…","untrusted":true}`. Interface and route labels must start with
an ASCII alphanumeric and use only alphanumerics, `_`, `.`, `:` or `-`;
invalid ones are omitted. Hostnames are capped, controls stripped.

## `/net` and its aliases

`/net`, `/netconnect`, `/lan`, `/scan`, `/ports` and `/speed` are one
family: `status` and `devices` open the read-only LAN panel, `diag` calls
the budgeted probe, `ports`, `watch` and `device` refuse. Misspellings
suggest, never execute.

## Panel

Guarded `GET /api/netconnect` ([routes](API_ROUTES.md#console-and-status))
shows gates, scope, tier flags and passive rows, loading passive data only
when enabled. It has no scan or control input; query parameters cannot
choose commands or addresses. Tool inventory separates diagnostic
enablement from invocation.

## Tiers in this build

Only diagnostics can go active. `passive_listen` joins no multicast.
Discovery, port scanning, throughput, anomaly detection and device control
are flags without implementations; a configured throughput endpoint makes the
CLI warn and is never contacted.

## Diagnostics

`netconnect diag`, `/net diag` and guarded `GET /api/netconnect/diag`
probe configured target/port pairs once diagnostics, scope, targets and
ports are set; a gate refusal returns HTTP 409.

One sequential payload-free TCP connect per pair; the dialer rechecks
scope. Results: `open`, `closed`, `timeout`, `unreachable` or
`refused_scope`; successful sockets close at once. The
[dial budget](../INVARIANTS.md#netconnect-is-fail-closed-and-lan-scoped)
can stop a run early (HTTP 200, `ok: false`, `NETCONNECT_BUDGET`,
`truncated_reason`). `/net diag` and the route probe in-server, sharing
one rate bucket and stopping on request drop or deadline; the CLI probes in
its own process with a full bucket.
