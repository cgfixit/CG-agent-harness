# Summary headings

Prompt and parser share six headings.

## Sub-features

- `headings-order` accepts six headings in order.

## How to get to it (user POV)

They appear in the stored note after a long local chat.

## Driving it with cargo test

- **Parse.** `cargo test --lib -- summary_sections_parse_in_heading_order` exits 0. The log names that test and `ok`.

## Gotchas

- See README.
