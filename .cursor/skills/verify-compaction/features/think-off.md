# Summary thinking off

An Ollama summary sends `think: false` and `reasoning_effort: none`.

## Sub-features

- `think-false` is the Ollama body.

## How to get to it (user POV)

The compacted note has no scratch trace.

## Driving it with cargo test

- **Request.** `cargo test --lib -- an_ollama_summary_request_sets_think_false_and_reasoning_effort_none` exits 0. The log names that test and `ok`.

## Gotchas

- See README.
