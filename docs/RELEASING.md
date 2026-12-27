# Release controls

A successful [Bundle](../.github/workflows/bundle.yml) on a `main` push
triggers [release](../.github/workflows/release.yml). `release-plan.py`
skips superseded tips and trees identical to the latest stable release; a
changed tree, docs included, plans the next patch. Backend CI gates packaging; CLI smoke tests and
checksums gate publication. Existing tags and releases are never
overwritten. The planned version sets the app's versions;
`CGAH_RELEASE_VERSION=vMAJOR.MINOR.PATCH` sets a local candidate's.

## Publication delay

Only `publish` enters the `release` environment, under its wait timer and
reviewer rules; a newer `release-publish` job cancels an older waiting one.
After the wait `publish` replans: if `main`'s workflow files changed since
its commit, it ends green and the newer run releases. Else a tag taken meanwhile
fails: dispatch with **publish** unless a newer run exists.

## Run now or preview

- Dispatch without **publish** to plan without building.
- Dispatch `main` with **publish** to release a changed, Bundle-green tree.
- A new stable `vMAJOR.MINOR.PATCH` tag on a reviewed commit already on
  `main` runs the same pipeline; ahead, diverged, prerelease or not-newer
  tags refuse.

Outside Actions, `python3 scripts/release-plan.py` plans read-only with
authenticated `gh`. After a failed publication, inspect retained drafts.

## Verification limits

The app is universal, the macOS CLI archive arm64; both are ad-hoc signed.
`Resources/COMMIT` records provenance; native acceptance is separate
from CI. For planner changes run
`python3 scripts/test-release-plan.py` and `scripts/lint-workflows.sh`.
