# Loopback console

The console is the loopback site `serve` prints. Before the password
replacement it asks for sign-in. After it, status names the home, the model,
and the session count.

## Sub-features

- `console-page` returns the signed-in HTML shell with a CSRF meta tag.
- `console-placeholder` does not leave `__CYCLAW_CSP_NONCE__` in that HTML.
- `console-closed` is the public status body.
- `console-open` is the authenticated status body from [account.md](account.md).
- `console-browser` is the same origin opened in a browser.

## How to get to it (user POV)

- Run `cgagentharness serve` and open the `https://127.0.0.1:<port>/` line it logs.
- Or run `NO_OPEN=1 scripts/start-web.sh <port>` on the default home. Do not use that script for this map. It is not an isolated home.
- Trust the local certificate for a browser. The CLI uses `tls certificate` instead of installing a trust root.

## Driving it with drive.sh

Preconditions:

- `drive.sh doctor` exited 0.
- For `console-open`, the account journey has already replaced the password.

- **Page.** `curl --noproxy '*' --cacert "$CGAGENTHARNESS_HOME/public-certificate.pem" -fsS "$CGAH_URL/" > "$CGAH_EVIDENCE/console.html"`. The file contains `name="csrf-token" content="` and the label `Message the agent, or type a slash command`.
- **Placeholder.** `console.html` does not contain `__CYCLAW_CSP_NONCE__`.
- **Closed status.** `status-before.json` has `auth_enabled` true and `login required for operational details`.
- **Open status.** After [account.md](account.md), `status.json` has `"home"` equal to `$CGAGENTHARNESS_HOME`.
- **Browser entry.** Open `$CGAH_URL/` in a browser whose trust store has this home's certificate. Sign in, replace the password, and confirm the composer label. This harness does not click that page.

## Gotchas

- The browser entry was not driven. Curl of `/` is not that entry. Record it as unverified if no browser was opened.
- Linux has no proof of the Mac app's certificate prompt. See [native.md](native.md).
- A fresh home is HTTPS. `curl` without `--cacert` fails the TLS check. That failure is not a down server.
- Do not follow `serve` with a second `serve` on the same home. The home lock is one owner.
- Session export (**Export .md**) is a console action and is not driven here. It needs a saved session. The framing lives in `src/server/session_export.rs`.
