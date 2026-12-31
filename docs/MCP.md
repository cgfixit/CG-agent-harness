# MCP: external tools and the private memory gateway

Outbound `mcp.enabled` and inbound `mcp.server.enabled` are independent; both
ship off. `/loop` gets no MCP tools.

## Outbound client capabilities

A call needs an operator or administrator, declared namespaced tool,
broker grant, CSRF and `confirm: true`. Stdio with empty write roots and
`network: deny` is read-only; others (all SSE) are admin-only unless
`operator_allowed: true`. `/tools mcp` and `GET /api/mcp`
inspect authority without launching.

## Migrate a stdio declaration

Declare capabilities in private `config.yaml`, then restart; a bad or
missing declaration refuses startup.

```yaml
mcp:
  enabled: true
  servers:
    - name: documents
      transport: stdio
      command: [/usr/bin/python3, /srv/mcp/server.py]
      tools: [lookup]
      capabilities:
        version: 1
        filesystem: confined
        read_roots: [/srv/mcp/server.py, /srv/documents]
        write_roots: []
        network: deny
        containment: strict
        limits: {processes: 32, memory_mb: 256}
```

Grant only needed absolute roots (up to 16; none overlapping the home).
`cwd` is a read grant; arguments grant no paths. `network: unrestricted`
allows OS network access without URL pinning. A whole-value `env:NAME` (in
`env` or the SSE `url`) reads the inherited environment, refusing reserved
secret and runtime names.

## Lifecycle choices

| Mode | Platform |
|---|---|
| `strict` | Linux: systemd 254+ (`systemd-run --expand-environment`), cgroup v2 process/memory controllers, bubblewrap |
| `process_group` | Linux bubblewrap or macOS Seatbelt; weaker cleanup, no `limits` |

Strict `limits`: 8–128 processes, 64–4096 MiB. Missing protections fail
closed ([lifecycle](PROCESS_LIFECYCLE.md#explicit-mcp-lifecycle-policy)).

### Read-only host files on macOS

`filesystem: confined`, `containment: process_group`, empty `write_roots`,
`network: deny`, minimal tools and read roots, no `limits`.

## Inspect and troubleshoot

`MCP_HOME_REFUSED`: a grant overlaps the home. `HARD_SANDBOX_UNAVAILABLE`,
`MCP_CONTAINMENT_UNAVAILABLE`: OS protections missing. `MCP_TIMEOUT`:
deadline passed (`mcp.timeout_sec`; `mcp.max_result_bytes` caps each
newline-delimited response). `MCP_ROLE_REFUSED` names the server, not its
arguments. SSE uses the 2024-11-05 HTTP+SSE transport, pinned DNS, bundled
roots and its own `sse_allow_loopback` opt-in. Audit records authority and
coarse outcomes, abandoned calls included.

## Private read-only memory gateway

The inbound listener shares the structured store and serves only the
selected `memory_list_facts`, `memory_get_fact` and `memory_search` tools
under `memory:read` scope; search is a bounded literal substring over active
facts.

## Deliberate local activation

1. Stop the backend. On Unix the home must be 0700.
2. Enable `structured_memory.enabled` and `mcp.server.enabled`; set a
   literal loopback host, port (default 8791) and exact `mcp.server.tools`.
3. `cgagentharness mcp-key create --owner <owner-id> --label <label>
   --confirm --reason <reason>`, with a stable account ID (`local` without
   auth). The owner must be enabled, past bootstrap and allowed memory.
4. Restart; point the client's Streamable HTTP POST at
   `http://127.0.0.1:8791/mcp`; store the one-time bearer protected. A wrong
   Host, non-loopback peer, or any Origin or forwarding header gets 403
   `MCP_LOCAL_ONLY`.

## Keys, isolation and revocation

`mcp_keys.sqlite3` holds only secret hashes, beside an initialization
marker. `mcp-key list` shows metadata; `mcp-key revoke <id> --confirm
--reason <reason>` revokes. Disabling, deleting or demoting the owner to
auditor disables their keys; promotion restores none. Admission and delivery recheck keys and owners. Local keys
read local memory only. Failed retirement blocks restoration;
unknown and foreign IDs answer alike. Unix requires private, owner-owned regular files without links.
Missing initialized storage or invalid schemas fail closed.

## Bounds and failures

`mcp.server` in [shipped configuration](../assets/config.default.yaml)
bounds request, response, rate, concurrency and deadline; body size counts
while streaming; oversized results fail whole. Audit holds key IDs, tool
names and coarse outcomes. Loopback plain HTTP only; no remote mode.
