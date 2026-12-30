# Dependency maintenance

[Backend](../Cargo.toml) and [desktop](../desktop/Cargo.toml) keep separate
locks, deny policies and Rust pins (1.89, 1.90). CI and packaging use
`--locked`. `browser/package-lock.json` pins Playwright for installed Google
Chrome; a daily workflow runs `npm audit` on it. Review a
Playwright bump on its branch with
[`playwright-pin-bump.py`](../scripts/playwright-pin-bump.py); `--apply`
moves the verified pin and [browser use](Browser-Use.md) version.

## Retained constraints

- Cargo's MSRV fallback holds backend `ordered-float` at 5.4 under Rust
  1.89; check the target lock before calling a newer major drift. Keep
  provider upgrades apart from version refreshes.
- `rmcp` is exactly pinned at 3.9.0, desktop Tauri at 2.12.7; desktop
  `tauri-utils` 2.10.4 uses ICU for `urlpattern`. Keep `cargo tree` free of
  Git sources and retired `unic-*` crates. Linux-only GTK3 `glib` and
  `proc-macro-error` are absent from both Apple graphs; keep desktop
  deny ignores empty. Revisit on Linux desktop, a Tauri GTK migration
  or by 2027-02-15
  ([#782](https://github.com/cgfixit/CG-agent-harness/issues/782)).
- Root [deny policy](../deny.toml) waives unmaintained `unsafe-libyaml`
  (RUSTSEC-2024-0449), `chrono` (RUSTSEC-2026-0543; deprecated in 0.4.46) and
  `chrono-tz` (RUSTSEC-2026-0555; zone data frozen). `cgfixit` reviews YAML
  replacements weekly (next 2027-02-15), the schedule chain by 2027-02-17.
  Drop waivers when crates leave the lock.
- Bundled SQLite, bounded Tantivy BM25 and the child PDF parser (default
  features off) are intentional. TLS roots follow
  [trust boundaries](../INVARIANTS.md#outbound-tls-trust-boundaries). TLS
  uses only `aws-lc-rs` (C compiler required). DOCX uses ZIP deflate and
  namespace-aware XML; `encoding_rs` decodes pages. Review feature changes with their call sites.
- Both policies ban telemetry SDKs and `ring`; duplicates warn.

## Check and synchronize

With rustup's pinned Cargo, in root and `desktop/`, inspect
`cargo metadata --locked --format-version 1` and `cargo tree --locked`;
preview with `cargo update --dry-run --locked --verbose`. Respect
Dependabot's seven-day cooldown unless fixing a locked advisory. `cargo deny
check` needs cargo-deny 0.20 or newer (Rust 1.89 builds at most 0.21.0). CI
also checks root all-features and the Seatbelt fixture lock:

```bash
cargo deny --manifest-path tests/fixtures/cargo-sandbox/Cargo.toml --config deny.toml check advisories bans sources
```

Match CI's [workflow commands](../.github/workflows/README.md); policy
checks do not prove behavior.
