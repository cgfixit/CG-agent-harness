# Console and CLI verification map

Read this index, then one feature file. Launch and doctor come from
[the skill](../SKILL.md). One `drive.sh launch` owns the home. Do not point
a second server at it.

## Baseline

- `drive.sh launch` exited 0, then `drive.sh doctor` exited 0.
- `run.env` is sourced. `CGAH_URL` is `https://127.0.0.1:<port>`.
- The home started empty. TLS is on. The admin password is still the setup code.
- Provider keys are unset in the server. Write tools are disabled.

## Features

- [Account sign-in](account.md). First admin login and password replacement.
- [Loopback console](console.md). Public page, closed status, open status.
- [Web URL check](web-check.md). Policy check with no page fetch.
- [netconnect status](netconnect.md). Closed gate, no packets.
- [Native Mac app](native.md). Signed app unverified. The CLI lane runs on Linux and macOS.

A headed browser, a live model, session export, and MCP are outside this map.
