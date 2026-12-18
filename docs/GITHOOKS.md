# Git hooks security gate

## Install (once per clone)

```sh
bash scripts/ensure-githooks.sh
git config --get core.hooksPath
```

Expect `.githooks`; the installer preserves an existing hook manager and
honors `GITHOOKS_SKIP_INSTALL=1`.
Optional `gitleaks` and `exiftool` add checks.

## What runs when

Pre-commit scans the index; pre-push scans each published commit, including
one that adds then removes a secret. Blocked classes: credential material
and filenames, session residue, private identifiers, absolute user paths,
ambiguous filenames, invisible control characters and removed ignore rules.
Pre-commit also checks new files' size and media metadata; pre-push guards
protected branches, existing tags and rewritten history. Quoted,
colon-containing or control-character paths are refused (the scanner reads
line-oriented Git records); spaces and Unicode work. The author-email check
enforces the private denylist independently of GitHub email privacy.

The [gate](../.githooks/_security.sh) loads defaults, repository
[policy](../.githooks/security.conf), private
`${XDG_CONFIG_HOME:-$HOME/.config}/githooks/private.conf` (mode 0600; keep
identifiers and email patterns here), then ignored
`.githooks/security.local.conf`.

Staged Rust runs root formatting; every commit runs `scripts/lint-diff.py
--staged` when Python exists. Agent instruction, dependency and core-path
changes print PR reminders. Coding-pipeline Git pins its hook path to the
null device. GitHub gitleaks uses the immutable PR-base config and excludes
candidate inline allowances. An uninstalled or skipped hook has no local
coverage, and prefix checks alone miss some unprefixed credentials: inspect
any gitleaks or metadata skip before relying on the result.

## Overrides: operator only

| Variable | Acknowledges |
|---|---|
| `HOOK_OPERATOR_ACK=1` | Protected control-file change or removed ignore rule |
| `ALLOW_MAIN_PUSH=1` | Direct protected-branch push |
| `ALLOW_FORCE_WITH_LEASE=true` | Existing tag update or ref rewrite |

Protected-branch deletion always refuses. Agents show the operator the
refusal and diff, and fix blocked content rather than override. Synthetic
fixture exceptions need review under the matching local and hosted policies.
