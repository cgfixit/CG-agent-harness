#!/usr/bin/env bash
set -euo pipefail
app="${1:?Pass the absolute or relative .app path}"
architecture="${2:-arm64}"
case "$architecture" in
  arm64) expected=arm64 ;;
  universal) expected='arm64 x86_64' ;;
  *) echo 'Expected architecture: arm64 or universal' >&2; exit 2 ;;
esac
codesign --verify --deep --strict "$app"
plutil -lint "$app/Contents/Info.plist"
[[ "$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$app/Contents/Info.plist")" == com.cgfixit.agent-harness ]]
version="$(/usr/libexec/PlistBuddy -c 'Print CFBundleShortVersionString' "$app/Contents/Info.plist")"
build_version="$(/usr/libexec/PlistBuddy -c 'Print CFBundleVersion' "$app/Contents/Info.plist")"
expected_version="${3:-$version}"
expected_version="${expected_version#v}"
[[ "$version" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ && "$version" == "$build_version" && "$version" == "$expected_version" ]] \
  || { echo "Bundle version mismatch: short=$version build=$build_version expected=$expected_version" >&2; exit 1; }
for binary in cgagentharness cg-agent-harness-desktop; do
  path="$app/Contents/MacOS/$binary"
  [[ -x "$path" ]]
  actual="$(lipo -archs "$path" | tr ' ' '\n' | LC_ALL=C sort | paste -sd ' ' -)"
  [[ "$actual" == "$expected" ]] || { echo "Unexpected architectures: $actual (expected $expected)" >&2; exit 1; }
  codesign --verify --strict "$path"
  # Only system libraries are acceptable runtime linkage. Rust/SDK are build
  # prerequisites, never a runtime dylib dependency from the checkout/Homebrew.
  # otool runs on its own line: inside the `if` pipeline its failure ended in
  # grep's "no match" status and read as "only system libraries". Every Mach-O
  # executable links libSystem, so an empty list means otool listed nothing.
  linkage="$(otool -arch all -L "$path")"
  libraries="$(awk '/^[[:space:]]/ {print $1}' <<<"$linkage")"
  [[ -n "$libraries" ]] || { echo "otool listed no dynamic libraries for $binary." >&2; exit 1; }
  if grep -Ev '^(/usr/lib/|/System/Library/)' <<<"$libraries"; then
    echo 'Unexpected non-system dynamic dependency.' >&2; exit 1
  fi
done
# After the bundle codesign: staged sidecar bytes must still be the digest
# compiled into the shell (CGAH_BACKEND_SHA256). Re-signing the sidecar after
# embed would fail this check.
sidecar="$app/Contents/MacOS/cgagentharness"
shell="$app/Contents/MacOS/cg-agent-harness-desktop"
digest="$(shasum -a 256 "$sidecar" | awk '{print $1}')"
# Minimal env and an unopenable home: reporting the digest must not start the
# GUI or touch a harness home.
[[ "$(env -i PATH=/usr/bin:/bin CGAGENTHARNESS_HOME=/nonexistent/never-opened "$shell" --bundled-backend-sha256)" == "$digest" ]] \
  || { echo "Staged sidecar SHA-256 is not the digest compiled into the shell (post-bundle codesign)." >&2; exit 1; }
for resource in prepare-cargo.py start-web.sh icon.icns DESKTOP.md PROCESS_LIFECYCLE.md SECURE_RESEARCH.md DEPENDENCIES.md COMMIT \
  browser/sidecar.mjs browser/package.json browser/package-lock.json; do
  [[ -s "$app/Contents/Resources/$resource" ]]
done
"$app/Contents/MacOS/cgagentharness" --help | grep -q serve
set +e
"$app/Contents/MacOS/cgagentharness" agentic --config /nonexistent/cgah-packaging/config.yaml status >/dev/null 2>&1
code=$?
set -e
[[ "$code" == 3 ]] || { echo "Packaged worker dispatch returned $code; expected 3." >&2; exit 1; }
echo "Bundle resources, $architecture architecture, system linkage, signatures and native worker dispatch passed."
