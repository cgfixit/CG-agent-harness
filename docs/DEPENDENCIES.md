# Dependency maintenance

[Backend](../Cargo.toml) and [desktop](../desktop/Cargo.toml) keep separate
locks, deny policies and Rust pins (1.89, 1.90). CI and packaging use
`--locked`. `browser/package-lock.json` pins Playwright for installed Google
Chrome; a daily workflow audits it. Review a Dependabot Playwright
bump on its branch with [`playwright-pin-bump.py`](../scripts/playwright-pin-bump.py);
`--apply` moves the verified pin and [browser use](Browser-Use.md) version.

## Retained constraints

- Cargo's MSRV fallback holds backend `ordered-float` at 5.4 under Rust
  1.89; check the target lock before calling a newer major drift. Keep
  provider/runtime upgrades apart from version refreshes.
- `rmcp` is exactly pinned at 3.9.0, desktop Tauri at 2.12.7.
  Desktop `tauri-utils` 2.10.4 uses ICU for `urlpattern`.
  Keep `cargo tree` free of Git sources and retired `unic-*` crates. Linux-only
  GTK3 crates `glib` and `proc-macro-error` are absent from both Apple
  target graphs. Keep desktop deny ignores empty.
  Owner `cgfixit` revisits this if adding Linux desktop, on a Tauri GTK
  migration or by 2027-02-15 ([#782](https://github.com/cgfixit/CG-agent-harness/issues/782)).
- Root [deny policy](../deny.toml) records the unmaintained
  `unsafe-libyaml` (RUSTSEC-2024-0449), `chrono` (RUSTSEC-2026-0543)
  and `chrono-tz` (RUSTSEC-2026-0555) waivers. Owner `cgfixit` reviews YAML
  replacements weekly and on Cargo Dependabot PRs (next by 2027-02-15) and
  the schedule chain by 2027-02-17. Drop a waiver when its crate leaves the lock.
- Bundled SQLite, bounded Tantivy BM25 and the child PDF parser are
  intentional. TLS roots follow
  [trust boundaries](../INVARIANTS.md#outbound-tls-trust-boundaries). The
  locked AWS-LC build needs a C compiler. Review feature changes with their
  call sites. The DOCX reader uses ZIP deflate and namespace-aware XML; the PDF crate runs out of
  process with default features off.
- Both policies ban telemetry SDKs; duplicate versions warn.

## Check and synchronize

Use rustup's pinned Cargo. In root and `desktop/`, inspect
`cargo metadata --locked --format-version 1` and `cargo tree --locked`;
preview with `cargo update --dry-run --locked --verbose`. Respect
Dependabot's seven-day cooldown unless fixing a locked advisory; inspect
manifest, lock and transitive changes first.
`cargo deny check` needs cargo-deny 0.20 or newer (Rust 1.89 builds
at most 0.21.0). CI also checks root all-features and the Seatbelt
fixture lock:

```bash
cargo deny --manifest-path tests/fixtures/cargo-sandbox/Cargo.toml --config deny.toml check advisories bans sources
```

Exact versions live in the locks, action pins in workflows. Match CI's
[workflow commands](../.github/workflows/README.md) and verify the affected
surface; policy checks do not prove behavior.
