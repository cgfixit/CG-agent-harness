# Compaction checks

Index of the compaction verifier. Each file is one proof. The skill is `.cursor/skills/verify-compaction/SKILL.md`.

- `headings.md` — six summary headings, in order.
- `character-cap.md` — the character cap is applied in code, on a token boundary.
- `identifier-survival.md` — pinned identifiers from the first user message survive.
- `think-off.md` — an Ollama summary request sends `think: false` and `reasoning_effort: none`.

Repair still accepts an older heading line. Quotes added after the character cap are outside it. `and/or` is not a path. Ollama ignores `think` today; `reasoning_effort: none` is what it honors.
