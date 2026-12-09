# Summary character cap

Code enforces twice the summary token setting and does not cut inside a token.

## Sub-features

- `cap-boundary` keeps a short first token and drops the rest.

## How to get to it (user POV)

A cut stored note ends on a space, not inside a path.

## Driving it with cargo test

- **Cap.** `cargo test --lib -- the_character_cap_is_enforced_on_a_token_boundary` exits 0. The log names that test and `ok`.

## Gotchas

- See README.
