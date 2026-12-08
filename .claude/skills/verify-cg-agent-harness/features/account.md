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

Preconditions:

- `drive.sh doctor` just exited 0 on this evidence directory.
- `run.env` is sourced. `CGAGENTHARNESS_HOME/setup-code` and `verify-password` exist.
- You are not using `set -x`.

- **Closed status.** Save the public body. `status-before.json` from `launch` already has `status` equal to `login required for operational details`. Curl it again only if you did not keep that file.
- **Chat refused.** `curl --noproxy '*' --cacert "$CGAGENTHARNESS_HOME/public-certificate.pem" -s -o /dev/null -w '%{http_code}' -X POST "$CGAH_URL/api/chat" -H 'Content-Type: application/json' -d '{"message":"x"}'` prints `401`.
- **Login.** `code=$(cat "$CGAGENTHARNESS_HOME/setup-code")` then `printf '%s\n' "$code" | "$CGAH_BIN" account --url "$CGAH_URL" login admin > "$CGAH_EVIDENCE/login.json"`. The file contains `"username": "admin"` and `"must_change_password": true`.
- **Replace the password.** `pass=$(cat "$CGAGENTHARNESS_HOME/verify-password")` then `printf '%s\n%s\n' "$code" "$pass" | "$CGAH_BIN" account --url "$CGAH_URL" password > "$CGAH_EVIDENCE/password.json"`. The file contains `"ok": true` and `"must_change_password": false`. `$CGAGENTHARNESS_HOME/setup-code` is gone.
- **Whoami.** `"$CGAH_BIN" account --url "$CGAH_URL" whoami > "$CGAH_EVIDENCE/whoami.json"`. Username is `admin` and `must_change_password` is false.
- **Open status.** Build a mode-0600 cookie file under the home from `cli-session.json` (the `cgagentharness_session` value, Netscape format, as `scripts/smoke-ollama.sh` does). `curl --noproxy '*' --cookie "$CGAGENTHARNESS_HOME/status.cookies" --cacert "$CGAGENTHARNESS_HOME/public-certificate.pem" -fsS "$CGAH_URL/api/status" > "$CGAH_EVIDENCE/status.json"`. `home` equals `$CGAGENTHARNESS_HOME`. The closed-status string is absent.
- **Cookie stays put.** `cli-session.json` and `status.cookies` are not under `$CGAH_EVIDENCE`.

## Gotchas

- Omit `--url` and the CLI calls port 8790. This server is not on 8790.
- `serve` exits 0 when the port is taken and never listens. Doctor is the check.
- While `must_change_password` is true, `/api/status` stays the short public body even if a cookie is sent.
- The open status body includes `home` and omits `auth_enabled`. That field is only on the closed body.
- Password replacement revokes the old session and the CLI stores the new cookie. `whoami` uses that new cookie.
- The setup code and `verify-password` are not evidence. Do not copy them.
- `CGAGENTHARNESS_AGENTIC_WRITE_DISABLE=1` in this lane, so this journey does not prove a write.
