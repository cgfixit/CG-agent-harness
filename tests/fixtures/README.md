# tests/fixtures

Deterministic test inputs; no live-provider credentials required.

- [`cargo-sandbox/`](cargo-sandbox/): a serde crate whose build script and test
  assert filesystem and loopback-network denial; its doctest verifies compilation. Used by [`../macos_cargo.rs`](../macos_cargo.rs).
- [`structured_memory/`](structured_memory/): gate, recall and consolidation step
  JSON for [`../structured_memory.rs`](../structured_memory.rs), plus the
  `phase7/corpus.json` evaluation corpus for
  [`../structured_memory_phase7.rs`](../structured_memory_phase7.rs) and
  [examples/structured_memory_eval.rs](../../examples/structured_memory_eval.rs).
  `d7/corpus.json` is the frozen #603 suggestion-qualification corpus, pinned by
  [`../structured_memory_suggestions.rs`](../structured_memory_suggestions.rs).
- [`web-research/`](web-research/): an offline virtual-site page and query
  corpus for [examples/web_research_benchmark.rs](../../examples/web_research_benchmark.rs).
- [`evidence-selection/`](evidence-selection/): #875's frozen pilot corpus with provenance, for [examples/evidence_selection_eval.rs](../../examples/evidence_selection_eval.rs).
- [`research-baseline/`](research-baseline/) holds the approved 12-question corpus, manifest, candidate overlays, replay captures and provenance matrix for [#772](https://github.com/cgfixit/CG-agent-harness/issues/772), checked by [`research_baseline_corpus.rs`](../research_baseline_corpus.rs).

Run the [reference](../../examples/research_replay.rs) with `cargo run --locked --example research_replay -- replay OUTPUT --profile A --captures CAPTURE_DIR`.
A caps searches and reads at three each per run; B adds typed selection and `when_asked` tool offers (same caps, standard synthesis).
Omitting `--profile` runs `baseline`, the historical control. Run limits ship off.
