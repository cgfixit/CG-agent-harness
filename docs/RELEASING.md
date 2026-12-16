# Release controls

A successful [Bundle](../.github/workflows/bundle.yml) on a `main`
push triggers [release](../.github/workflows/release.yml).
`release-plan.py` skips superseded tips and trees identical to the latest
regular release. A changed tree, docs included, plans the next patch.
Backend CI gates packaging; extracted CLI smoke tests and
checksums gate publication. Existing tags and releases are never overwritten. Planning needs the
latest regular stable release. The planned version sets the app's About
and bundle versions. `CGAH_RELEASE_VERSION=vMAJOR.MINOR.PATCH` builds
a local candidate with that version.

## Publication delay

Only `publish` enters the `release` environment, under its wait timer and
reviewer rules. A newer `release-publish` job cancels an older
waiting one. After the wait `publish` replans: once `main`'s workflow
files differ from its commit, GitHub refuses the tag, so it ends green;
the newer tip's run releases. Builds can overlap before publication.

## Run now or preview

- Dispatch without **publish** to plan without building.
- Select `main` and **publish** to release a changed tree with a green
  Bundle.
- A new stable `vMAJOR.MINOR.PATCH` tag on a reviewed commit already on
  `main` runs the same pipeline. Ahead, diverged, prerelease or not-newer
  tags refuse.

Outside Actions, `python3 scripts/release-plan.py` plans read-only
with authenticated `gh`. After a publication failure, inspect retained
drafts and assets.

## Verification limits

The app is universal, the macOS CLI archive arm64; both are ad-hoc signed.
Check `Resources/COMMIT` for provenance. Interactive native acceptance is separate from CI.
For planner changes run `python3 scripts/test-release-plan.py` and
`scripts/lint-workflows.sh`.
