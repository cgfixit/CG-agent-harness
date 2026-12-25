#!/usr/bin/env bash
# Install Ubuntu or Debian packages on a CI runner, retrying a mirror blip.
#
# Only the install decides. `apt-get update` fails on a package list this job
# does not need (a third-party list answered 403 on 2026-12-16), and it also
# exits 0 with a partial index that lacks the package (2026-12-09). So each try
# refreshes the index, whatever that returns, and then installs; apt still
# verifies every package it installs.
#
# Usage: scripts/ci-apt-install.sh PACKAGE...
# Env:   CI_APT_TRIES (default 4), CI_APT_WAIT seconds, doubled per try (default 10)
# Exit:  0 installed, 1 every try failed, 2 no package named.
set -euo pipefail

[[ $# -gt 0 ]] || { echo "usage: scripts/ci-apt-install.sh PACKAGE..." >&2; exit 2; }
sudo=()
[[ "$(id -u)" -eq 0 ]] || sudo=(sudo)
tries="${CI_APT_TRIES:-4}"
wait="${CI_APT_WAIT:-10}"

for ((try = 1; try <= tries; try++)); do
  "${sudo[@]}" apt-get update || echo "ci-apt-install: the index refresh failed; trying the install anyway" >&2
  if "${sudo[@]}" env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "$@"; then
    exit 0
  fi
  if ((try < tries)); then
    echo "ci-apt-install: try $try of $tries failed; next in ${wait}s" >&2
    sleep "$wait"
    wait=$((wait * 2))
  fi
done
echo "ci-apt-install: could not install: $*" >&2
exit 1
