# src/common

Primitives shared by every side of the I6 boundary. No module here may import
`agentic`; [tests/invariant_guard.rs](../../tests/invariant_guard.rs) enforces it.
Contracts: [INVARIANTS.md](../../INVARIANTS.md); process rules:
[docs/PROCESS_LIFECYCLE.md](../../docs/PROCESS_LIFECYCLE.md).

- [`alloc_cap.rs`](alloc_cap.rs): the binary's global allocator; a pass-through until a worker child arms its heap ceiling.
- [`apikey.rs`](apikey.rs): the `API_KEY_ENV` name; presence is reported, never grants authority.
- [`atomic.rs`](atomic.rs): atomic bytes/JSON writes: stage, sync, rename, optional Unix mode.
- [`audit.rs`](audit.rs): redacted audit JSONL with bounded retention; the server normally queues appends to one writer thread.
- [`auth_sqlite.rs`](auth_sqlite.rs): SQLite schema and commit-before-snapshot writes, included by `auth_store.rs` via `#[path]`.
- [`auth_store.rs`](auth_store.rs): `AuthManager`: users, sessions, lockout, bootstrap admin, one-time `auth.json` migration.
- [`authn.rs`](authn.rs): scrypt n=2^17 password records, lockout math, session and CSRF tokens.
- [`authz.rs`](authz.rs): **core path.** `Role`, `Capability` and the `grants` matrix: where a stored role becomes an access decision.
- [`bounded_log.rs`](bounded_log.rs): two-generation JSONL retention; `append_until` retries a busy lease to a deadline.
- [`browser.rs`](browser.rs): browser session policy: origin grants, per-observation refs, allow/handoff/refuse.
- [`browser_host.rs`](browser_host.rs): Playwright sidecar owner, the model task loop, `browser` CLI and fixtures.
- [`child_env.rs`](child_env.rs): per-child-kind telemetry opt-outs (`DO_NOT_TRACK` and siblings), pinned by the otel skill.
- [`computer.rs`](computer.rs): unwired native computer-use skeleton: kimi-cu op mapping for one granted window.
- [`config.rs`](config.rs): private YAML loading and typed `AppConfig` views; `flag_is_true` requires literal `true`.
- [`credential_store.rs`](credential_store.rs): `CredentialStore` trait and the OS store; env wins; one-time `.env` migration.
- [`dns.rs`](dns.rs): `lookup_bounded`, the one DNS lookup for pinned egress (web, MCP SSE, webhooks, local models), capped at `MAX_PINNED_ADDRESSES` + 1.
- [`errors.rs`](errors.rs): `HarnessError {code, message, details}` and the constructors the console's `detail.code` relies on.
- [`file_lease.rs`](file_lease.rs): `FileLease`: OS-held advisory lock; files never deleted, PIDs never authority.
- [`home.rs`](home.rs): `~/.CGagentHarness` layout, seeding, `harness.json`, `LOOPBACK_HOSTS`, `validate_port`.
- [`home_lock.rs`](home_lock.rs): `HomeLock`: advisory single-server ownership of a home.
- [`identity.rs`](identity.rs): agent committer defaults and `TEMPLATE_BRANCH_PREFIXES`; env override fails closed.
- [`injection.rs`](injection.rs): `Scanner` over core, OWASP and configured prompt-injection patterns; `scan_normalized` also sees through invisible characters and Cyrillic or Greek look-alikes.
- [`local_tls.rs`](local_tls.rs): exact-certificate rustls trust for the loopback portal; also compiled into `desktop/`.
- [`mcp.rs`](mcp.rs): MCP JSON-RPC `StdioClient` and stdio spawn; `SECRET_ENV` names never reach children.
- [`mcp_policy.rs`](mcp_policy.rs): `StdioCapabilities`: operator-owned network, containment, filesystem and resource grants.
- [`mcp_worker.rs`](mcp_worker.rs): Linux strict-mode stdio supervisor, a real `main.rs` subcommand; exits 3 elsewhere.
- [`mod.rs`](mod.rs): module list plus timestamps, random tokens, SHA-256, `is_visibly_blank`, `MAX_PR_BODY_BYTES`, and `refuse_parent_components` (the one parent-directory barrier for log, spend, structured-memory, notification, MCP-key, persona and diagnostics paths).
- [`pdf_text.rs`](pdf_text.rs): text-only PDF extraction in the hidden `pdf-text-worker` child; fixed `PDF_*` refusals, digest cache.
- [`private_sqlite.rs`](private_sqlite.rs): owner-only, size-capped SQLite open shared by auth and memory.
- [`process/`](process/README.md): the Unix half of the argv-list runner.
- [`process.rs`](process.rs): `RunSpec`/`run`/`run_cancellable`: argv-only runner, `MAX_CAPTURE_BYTES`, `which`.
- [`ratelimit.rs`](ratelimit.rs): in-memory per-client sliding window; guards pass live limits to `allow_with_limits`/`retry_after_with_limits`.
- [`repo_paths.rs`](repo_paths.rs): `canonical_repo_relative_path`: rejects absolute, `..`, leading `-`, `:`, trailing dot or space.
- [`run_budget.rs`](run_budget.rs): pure timing inputs (`gh`, git, clone and probe timeouts, retry backoff) shared by console admission and the coding child.
- [`sandbox_wrap.rs`](sandbox_wrap.rs): Seatbelt profile and bubblewrap argv wrapping; refuses binding the host root. Linux also binds `/etc/alternatives` read-only so Debian `cc` links resolve.
- [`tool_broker.rs`](tool_broker.rs): tool-name allowlist `decide`/`assert_allowed`; empty allowlist denies.
- [`typed_urls.rs`](typed_urls.rs): `typed_urls`: the http(s) URLs a person wrote in prose or markdown, for chat and `/browse`.
