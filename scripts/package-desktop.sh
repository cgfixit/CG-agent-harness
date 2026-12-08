#!/usr/bin/env bash
# macOS application package. Toolchains/targets must already be installed.
set -euo pipefail
cd "$(dirname "$0")/.."
[[ "$(uname -s)" == Darwin && "$(uname -m)" == arm64 ]] || { echo 'Requires an Apple Silicon Mac.' >&2; exit 2; }
architecture=arm64
dmg=0
for argument in "$@"; do
  case "$argument" in
    --universal) architecture=universal ;;
    --dmg) dmg=1 ;;
    *) echo 'Usage: package-desktop.sh [--universal] [--dmg]' >&2; exit 2 ;;
  esac
done
# Releases supply the planner's tag; development builds retain the template version.
version="${CGAH_RELEASE_VERSION:-$(/usr/libexec/PlistBuddy -c 'Print CFBundleShortVersionString' desktop/Info.plist)}"
version="${version#v}"
[[ "$version" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] || { echo 'Expected release version: vMAJOR.MINOR.PATCH or MAJOR.MINOR.PATCH' >&2; exit 2; }
# Tauri's native About menu embeds the version independently of Info.plist.
export TAURI_CONFIG="{\"version\":\"$version\"}"
if [[ -n "$(git status --porcelain --untracked-files=normal)" && "${CGAH_ALLOW_DIRTY:-0}" != 1 ]]; then
  echo 'Commit the reviewed change before packaging, or use CGAH_ALLOW_DIRTY=1 for a clearly marked development artifact.' >&2
  exit 2
fi
export MACOSX_DEPLOYMENT_TARGET=12.0
export RUSTUP_AUTO_INSTALL=0
# Explicit-target release builds compile host-side proc-macro dylibs alongside
# target artifacts. Stripping those build dependencies can make rustc unable to
# load their metadata; shipped backend and desktop binaries remain stripped.
export CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP=none
# build.rs hashes the backend at this path; an inherited target directory must
# not make us package a stale file left by an earlier build.
export CARGO_TARGET_DIR="$PWD/target"
if [[ "$architecture" == universal ]]; then
  for target in aarch64-apple-darwin x86_64-apple-darwin; do
    cargo build --release --locked --target "$target"
  done
  mkdir -p target/release
  lipo -create target/aarch64-apple-darwin/release/cgagentharness target/x86_64-apple-darwin/release/cgagentharness -output target/release/cgagentharness
else
  cargo build --release --locked --target aarch64-apple-darwin
  mkdir -p target/release
  cp target/aarch64-apple-darwin/release/cgagentharness target/release/cgagentharness
fi
# Sign before the shell embeds the exact sidecar digest. Do not re-sign the
# copied sidecar afterward or its build-time identity check will fail.
codesign --force --sign - --options runtime target/release/cgagentharness
if [[ "$architecture" == universal ]]; then
  for target in aarch64-apple-darwin x86_64-apple-darwin; do
    (cd desktop && CARGO_TARGET_DIR="$PWD/target" cargo build --release --locked --target "$target")
  done
  mkdir -p desktop/target/release
  lipo -create desktop/target/aarch64-apple-darwin/release/cg-agent-harness-desktop desktop/target/x86_64-apple-darwin/release/cg-agent-harness-desktop -output desktop/target/release/cg-agent-harness-desktop
else
  (cd desktop && CARGO_TARGET_DIR="$PWD/target" cargo build --release --locked --target aarch64-apple-darwin)
  mkdir -p desktop/target/release
  cp desktop/target/aarch64-apple-darwin/release/cg-agent-harness-desktop desktop/target/release/cg-agent-harness-desktop
fi
mkdir -p dist
stage="$(mktemp -d "$PWD/dist/.desktop-stage.XXXXXX")"
trap 'rm -rf "$stage"' EXIT
app="$stage/CG Agent Harness.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/cgagentharness "$app/Contents/MacOS/"
cp desktop/target/release/cg-agent-harness-desktop "$app/Contents/MacOS/"
cp desktop/Info.plist "$app/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set CFBundleShortVersionString $version" "$app/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set CFBundleVersion $version" "$app/Contents/Info.plist"
cp desktop/icons/icon.icns scripts/prepare-cargo.py scripts/start-web.sh "$app/Contents/Resources/"
cp docs/DESKTOP.md docs/PROCESS_LIFECYCLE.md docs/SECURE_RESEARCH.md docs/DEPENDENCIES.md "$app/Contents/Resources/"
# The /browse sidecar and the Playwright pin it loads. Its packages live in
# <home>/browser (`cgagentharness browser prepare`), never in the signed bundle.
mkdir -p "$app/Contents/Resources/browser"
cp browser/sidecar.mjs browser/package.json browser/package-lock.json "$app/Contents/Resources/browser/"
git rev-parse HEAD > "$app/Contents/Resources/COMMIT"
if [[ -n "$(git status --porcelain --untracked-files=normal)" ]]; then
  echo 'DEVELOPMENT BUILD: uncommitted changes' >> "$app/Contents/Resources/COMMIT"
fi
codesign --force --sign - --options runtime "$app/Contents/MacOS/cg-agent-harness-desktop"
codesign --force --sign - --options runtime "$app"
scripts/verify-desktop-bundle.sh "$app" "$architecture" "$version"
# These paths contain only generated bundles, never application homes.
rm -rf 'dist/CG Agent Harness.app'
mv "$app" 'dist/CG Agent Harness.app'
archive="CG-Agent-Harness-macos-$architecture"
ditto -c -k --sequesterRsrc --keepParent 'dist/CG Agent Harness.app' "dist/$archive.zip"
if [[ "$dmg" == 1 ]]; then
  hdiutil create -volname 'CG Agent Harness' -srcfolder 'dist/CG Agent Harness.app' -ov -format UDZO "dist/$archive.dmg"
fi
(cd dist && shasum -a 256 "$archive.zip" > SHA256SUMS)
if [[ "$dmg" == 1 ]]; then
  (cd dist && shasum -a 256 "$archive.dmg" >> SHA256SUMS)
fi
echo "Packaged $PWD/dist/CG Agent Harness.app ($architecture, ad-hoc signed, not notarized)"
