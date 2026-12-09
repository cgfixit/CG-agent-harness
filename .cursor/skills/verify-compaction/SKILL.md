---
name: verify-compaction
description: "Verify CG Agent Harness compaction headings, character cap, pinned identifiers, and the Ollama summary request. Use when src/server/compaction.rs or the summary token default changes."
---

# Verify compaction

## Launch

Rust 1.89:

```
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/cgah-target}"
cargo test --lib -- summary_sections_parse_in_heading_order the_character_cap_is_enforced_on_a_token_boundary pinned_identifiers_survive_whole_and_never_refuse_a_summary an_ollama_summary_request_sets_think_false_and_reasoning_effort_none
```

Ready means the output contains `test result: ok`.

## Doctor

`rustc --version` starts with `rustc 1.89`. `cargo fmt --all -- --check` exits 0.

## Drive

Run the `cargo test --lib` filter named in one `features/` file.

## Evidence

Save stdout to `/tmp/cgah-verify-compaction-evidence/compaction.log`. It must name the test and contain `test result: ok`.

## Cleanup

Kill only this run's cargo pid. Leave the evidence directory.

## Helpers

None.
