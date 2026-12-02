# Packaged command line

## Sub-features

Help, listen-address validation and missing agent configuration.

## How to get to it (user POV)

Run the CLI shipped inside the Mac app.

## Driving it with the packaged CLI

Use the skill’s `drive cli` command. The maintained smoke invokes `--help`, `serve --host 192.0.2.1` and `agentic --config missing.yaml status` in a disposable directory. Expect exits 0, 1 and 3 with their matching diagnostics.

## Gotchas

Compiler-only and test-support builds cannot prove packaged behavior. Inspect `result.txt` after cleanup.
