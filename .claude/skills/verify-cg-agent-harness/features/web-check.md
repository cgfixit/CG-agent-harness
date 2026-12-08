# Web URL check

An administrator can ask whether a URL is allowed. The check does not fetch
the page and does not add a rule. A fresh home allows `https://www.google.com/*`
and leaves other hosts denied.

## Sub-features

- `web-check-allow` permits a URL under the seeded Google rule.
- `web-check-deny` refuses `https://example.com/`.
- `web-check-no-fetch` does not store a page body.

## How to get to it (user POV)

- After the password replacement, run `cgagentharness web check` with one or more URLs.
- In the console, the same decision is the web permission check. This file drives the CLI.

## Driving it with drive.sh

Preconditions:

- The account journey finished. `whoami.json` has `must_change_password` false.
- `drive.sh doctor` exited 0 after that journey.
- Record the home file list before the check (`find "$CGAGENTHARNESS_HOME" -type f | sort > "$CGAH_EVIDENCE/home-before.txt"`).

- **Allowed URL.** `"$CGAH_BIN" web --url "$CGAH_URL" check 'https://www.google.com/search?q=cgah' > "$CGAH_EVIDENCE/web-check.json"`. The `checks` entry has `"permitted": true` and `"canonical_url": "https://www.google.com/search?q=cgah"`.
- **Denied URL.** `"$CGAH_BIN" web --url "$CGAH_URL" check 'https://example.com/' > "$CGAH_EVIDENCE/web-deny.json"`. The entry has `"permitted": false` and `"code": "WEB_HOST_DENIED"`.
- **Notice.** Both files contain `Policy check only`.
- **No page.** The file list after the check has no new document body. An audit or session file may change. A fetched page must not appear. Do not run `web fetch`, `web search`, or `web research` in this proof.

## Gotchas

- `www.google.com` and `google.com` are different hosts. The seeded rule is `https://www.google.com/*`.
- `web check` is not `web allow`. Allow would add a rule. This journey must not.
- The CLI help says the check does no DNS. Believe that only after the file list shows no fetched page. The notice alone is not the observation.
- Run this only after the password replacement. Before that, the account cannot use web.
