# assets

Embedded configuration, persona reference, console and manual.
Product Markdown is exempt from documentation budgets; folder indexes are not.

- [`config.default.yaml`](config.default.yaml): every tunable and its shipped
  default; the only place defaults live. **Core path**: read
  [INVARIANTS.md](../INVARIANTS.md) before editing. Gates need literal `true`.
- [`soul.default.md`](soul.default.md): preserved reference persona; never seeded or loaded implicitly
  (`DEFAULT_SOUL` in `src/common/home.rs`). Copy it into `soul.md`, editable per home from the console.
- [`skills_registry.json`](skills_registry.json): the empty runtime skills
  registry seeded into a fresh home's `data/agentic/`.
- [`static/`](static/README.md): the console page and admin script served by
  `cgagentharness serve`.
- [`self/MANUAL.md`](self/MANUAL.md): generated, embedded background for local
  chat, loaded by `src/server/self_manual.rs`. Regenerate with
  [`build-self-manual.py`](../scripts/build-self-manual.py); never edit by hand.
- [`learning/`](learning/): [user guide](learning/CG-Agent-Harness-User-Guide.pdf) and other reference PDFs. These are for readers, not the embedded manual.

Related: [docs/CONSOLE.md](../docs/CONSOLE.md), [docs/INSTALL.md](../docs/INSTALL.md#8-persistence-optional-keys-and-recovery)
(which copy of the config takes effect).
