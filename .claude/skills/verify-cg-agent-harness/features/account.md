# Account sign-in

A new home has one admin. The first sign-in uses the private setup code.
The admin then replaces that code with a password of at least 12 characters.
Until the replacement, operational status stays closed.

## Sub-features

- `account-closed` shows the public status before any session.
- `account-login` signs in as `admin` with the setup code.
- `account-password` replaces the setup code and drops the code file.
- `account-whoami` reports admin with `must_change_password` false.
- `account-open` shows the disposable home in authenticated status.

## How to get to it (user POV)

- In a terminal, run `cgagentharness account login admin` against the console you just started.
- On the console sign-in form, sign in as **admin**, then choose a new password.
- This file drives the terminal. The form is the same account and is not clicked here.

## Driving it with drive.sh

Preconditions: `drive.sh doctor` just exited 0, and `setup-code` plus `verify-password` exist. Do not use `set -x`.

```bash
bash .claude/skills/verify-cg-agent-harness/scripts/drive.sh account /tmp/cgah-evidence-ONE
```

The command writes `chat-unauth.txt` (`401`), `login.json` (`username` `admin`, `must_change_password` true), `password.json` (`ok` true, `must_change_password` false), `whoami.json` (admin, `must_change_password` false), and `status.json` (`home` equals the disposable home, no closed-status string). It removes `setup-code`. The cookie file stays under the home, not under the evidence directory. The setup code and the password are not in those JSON files.

## Gotchas

- Omit `--url` and the CLI calls port 8790. This server is not on 8790.
- `serve` exits 0 when the port is taken and never listens. Doctor is the check.
- While `must_change_password` is true, `/api/status` stays the short public body even if a cookie is sent.
- The open status body includes `home` and omits `auth_enabled`. That field is only on the closed body.
- Password replacement revokes the old session and the CLI stores the new cookie. `whoami` uses that new cookie.
- The setup code and `verify-password` are not evidence. Do not copy them.
- `CGAGENTHARNESS_AGENTIC_WRITE_DISABLE=1` in this lane, so this journey does not prove a write.
