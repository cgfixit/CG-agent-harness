# Pinned identifier survival

A path, URL, commit, or issue number from the first user message stays in the summary.

## Sub-features

- `ids-append` adds identifiers the model dropped.

## How to get to it (user POV)

The first message's path is still readable after compaction.

## Driving it with cargo test

- **Survival.** `cargo test --lib -- pinned_identifiers_survive_whole_and_never_refuse_a_summary` exits 0. The log names that test and `ok`.

## Gotchas

- See README.
