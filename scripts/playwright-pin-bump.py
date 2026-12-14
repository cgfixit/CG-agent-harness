#!/usr/bin/env python3
"""Review a Playwright bump of the /browse sidecar, then move the verified pin.

Dependabot moves browser/package.json and browser/package-lock.json. It cannot
do the review the telemetry oracle asks for, or move the two hand-kept copies
that T6 requires to agree with the lock: NPM_VERIFIED_PINS in
.claude/skills/cgagentharness-otel-hardening/check_otel.py and the
"Playwright X.Y.Z" sentence in docs/Browser-Use.md.

Default (report only, writes nothing in the repository):
  1. read the verified pin from check_otel.py and the locked versions;
  2. download both releases of every pinned package from the npm registry,
     checking each tarball against the registry's sha512 and the new one also
     against the lock's `integrity`;
  3. diff the unpacked packages and flag added lines that look like network or
     telemetry code (a heuristic: it finds obvious calls, not intent).

--apply also moves the oracle pin and the docs sentence. It is refused while
anything is flagged unless --accept-flagged is given: read the flagged lines
first, then say so in the PR body.

Exit codes: 0 in sync, or reviewed with nothing flagged (and applied with
--apply); 2 flagged lines to review; 3 environment or repository problem
(missing file, registry unreachable, digest mismatch); 4 --apply refused.
"""

from __future__ import annotations

import argparse
import base64
import difflib
import hashlib
import json
import re
import sys
import tarfile
import tempfile
import urllib.request
from collections import Counter
from pathlib import Path

ORACLE_REL = ".claude/skills/cgagentharness-otel-hardening/check_otel.py"
LOCK_REL = "browser/package-lock.json"
PKG_REL = "browser/package.json"
DOC_REL = "docs/Browser-Use.md"
REGISTRY = "https://registry.npmjs.org"
PIN_LINE = re.compile(r"^NPM_VERIFIED_PINS: dict\[str, str\] = (\{.*\})$", re.M)
DOC_NAME = re.compile(r"Playwright (\d+\.\d+\.\d+)")
VERSION = re.compile(r"^\d+\.\d+\.\d+$")
MAX_TARBALL = 64 * 1024 * 1024
MAX_FLAG_SHOWN = 40
# A bundler content hash before the extension: name.BY2vkw8A.js.
HASHED = re.compile(r"(\.)[A-Za-z0-9_-]{8}(\.[a-z]+)$")

# Added-line patterns worth a human look. Kept literal and short: this is a
# pointer for the reviewer, not a classifier, and a hit is not a verdict.
NETWORK_PATTERNS = [
    re.compile(p, re.I)
    for p in (
        r"https?://[^\s\"'`)]+",
        r"\bfetch\s*\(",
        r"\bXMLHttpRequest\b",
        r"\bhttps?\.(request|get)\s*\(",
        r"\b(net|tls)\.(connect|createConnection)\s*\(",
        r"\bdgram\b",
        r"\bdns\.(lookup|resolve)",
        r"\bWebSocket\b",
        r"\bsendBeacon\b",
        r"telemetry|analytics|tracking|phone.?home",
    )
]


class Fail(Exception):
    """An environment or repository problem: exit 3."""


def read_json(path: Path) -> dict:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise Fail(f"{path.name}: unreadable: {exc}") from exc


def verified_pins(root: Path) -> dict[str, str]:
    text = (root / ORACLE_REL).read_text(encoding="utf-8")
    m = PIN_LINE.search(text)
    if not m:
        raise Fail(f"{ORACLE_REL}: no single-line NPM_VERIFIED_PINS literal")
    pins = json.loads(m.group(1))
    if not pins or not all(VERSION.match(v) for v in pins.values()):
        raise Fail(f"{ORACLE_REL}: NPM_VERIFIED_PINS is not name -> X.Y.Z")
    return pins


def locked(root: Path, names: list[str]) -> dict[str, dict]:
    packages = read_json(root / LOCK_REL).get("packages", {})
    out = {}
    for name in names:
        entry = packages.get(f"node_modules/{name}")
        if not entry or not VERSION.match(str(entry.get("version", ""))):
            raise Fail(f"{LOCK_REL}: {name} has no exact locked version")
        out[name] = entry
    return out


def get(url: str) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": "playwright-pin-bump"})
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            body = resp.read(MAX_TARBALL + 1)
    except OSError as exc:
        raise Fail(f"{url}: {exc}") from exc
    if len(body) > MAX_TARBALL:
        raise Fail(f"{url}: larger than {MAX_TARBALL} bytes")
    return body


def sri(data: bytes) -> str:
    return "sha512-" + base64.b64encode(hashlib.sha512(data).digest()).decode()


def fetch_release(name: str, version: str, dest: Path, lock_integrity: str | None) -> Path:
    meta = json.loads(get(f"{REGISTRY}/{name}/{version}"))
    want = meta.get("dist", {}).get("integrity", "")
    if not want.startswith("sha512-"):
        raise Fail(f"{name}@{version}: registry gives no sha512 integrity")
    tarball = get(f"{REGISTRY}/{name}/-/{name.split('/')[-1]}-{version}.tgz")
    got = sri(tarball)
    if got != want:
        raise Fail(f"{name}@{version}: tarball does not match the registry's integrity")
    if lock_integrity is not None and got != lock_integrity:
        raise Fail(f"{name}@{version}: tarball does not match {LOCK_REL}'s integrity")
    out = dest / f"{name.replace('/', '_')}-{version}"
    out.mkdir()
    tgz = dest / f"{out.name}.tgz"
    tgz.write_bytes(tarball)
    with tarfile.open(tgz) as tar:
        # "data" refuses absolute paths, links out of the tree and devices.
        tar.extractall(out, filter="data")
    return out / "package"


def files(base: Path) -> dict[str, Path]:
    return {p.relative_to(base).as_posix(): p for p in base.rglob("*") if p.is_file()}


def text_lines(path: Path) -> list[str] | None:
    data = path.read_bytes()
    if b"\0" in data[:8192]:
        return None
    return data.decode("utf-8", errors="replace").splitlines()


def flag(line: str) -> list[str]:
    """Every pattern match in the line, repeats included (they are counted)."""
    return sorted(m.group(0) for p in NETWORK_PATTERNS for m in p.finditer(line))


def hashed_renames(a: dict[str, Path], b: dict[str, Path]) -> dict[str, str]:
    """Pair a removed file with an added one that differs only by a bundler
    content hash (index.BY2vkw8A.js -> index.DamrDeOs.js), one-to-one per
    stem, so a rebuild diffs as a change instead of a whole new file."""
    def key(rel: str) -> str:
        return HASHED.sub(r"\1*\2", rel)

    gone: dict[str, list[str]] = {}
    for rel in set(a) - set(b):
        gone.setdefault(key(rel), []).append(rel)
    came: dict[str, list[str]] = {}
    for rel in set(b) - set(a):
        came.setdefault(key(rel), []).append(rel)
    return {
        came[k][0]: gone[k][0]
        for k in came
        if HASHED.search(came[k][0]) and len(came[k]) == 1 and len(gone.get(k, [])) == 1
    }


def review(name: str, old: Path, new: Path) -> tuple[list[str], list[str]]:
    """Return (summary lines, flagged lines) for one package's delta."""
    a, b = files(old), files(new)
    renamed = hashed_renames(a, b)
    for new_rel, old_rel in renamed.items():
        a[new_rel] = a.pop(old_rel)
    summary, flagged = [], []
    for rel in sorted(set(a) | set(b)):
        if rel in a and rel in b and a[rel].read_bytes() == b[rel].read_bytes():
            continue
        before = text_lines(a[rel]) if rel in a else []
        after = text_lines(b[rel]) if rel in b else []
        state = "added" if rel not in a else "removed" if rel not in b else "changed"
        if rel in renamed:
            state = f"renamed from `{renamed[rel]}`"
        if before is None or after is None:
            summary.append(f"- `{rel}`: {state} (binary)")
            if rel in b:
                flagged.append(f"{name}/{rel}: binary file {state}; inspect by hand")
            continue
        added, removed = [], []
        for line in list(difflib.unified_diff(before, after, lineterm="", n=0))[2:]:
            if line.startswith("+"):
                added.append(line[1:])
            elif line.startswith("-"):
                removed.append(line[1:])
        summary.append(f"- `{rel}`: {state}, +{len(added)}/-{len(removed)} lines")
        # A token is new only past the count the replaced lines already held,
        # so an edited minified line does not re-flag what it always carried.
        budget = Counter(hit for line in removed for hit in flag(line))
        for line in added:
            hits = []
            for hit in flag(line):
                if budget[hit] > 0:
                    budget[hit] -= 1
                else:
                    hits.append(hit)
            if hits:
                shown = line.strip()
                shown = shown if len(shown) <= 160 else shown[:157] + "..."
                flagged.append(f"{name}/{rel}: {', '.join(hits)} :: {shown}")
    return summary, flagged


def apply(root: Path, pins: dict[str, str], new: dict[str, str]) -> list[str]:
    oracle = root / ORACLE_REL
    text = oracle.read_text(encoding="utf-8")
    literal = "{" + ", ".join(f'"{k}": "{new[k]}"' for k in pins) + "}"
    text, n = PIN_LINE.subn(f"NPM_VERIFIED_PINS: dict[str, str] = {literal}", text)
    if n != 1:
        raise Fail(f"{ORACLE_REL}: expected one NPM_VERIFIED_PINS line, found {n}")
    doc = root / DOC_REL
    doc_text = doc.read_text(encoding="utf-8")
    named = set(DOC_NAME.findall(doc_text))
    if named != {pins["playwright"]}:
        raise Fail(f"{DOC_REL} names Playwright {sorted(named) or 'nowhere'}, "
                   f"expected {pins['playwright']}: fix it by hand")
    doc_text = doc_text.replace(f"Playwright {pins['playwright']}", f"Playwright {new['playwright']}")
    oracle.write_text(text, encoding="utf-8")
    doc.write_text(doc_text, encoding="utf-8")
    return [ORACLE_REL, DOC_REL]


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--repo-root", type=Path, default=Path(__file__).resolve().parent.parent)
    ap.add_argument("--apply", action="store_true", help="move the oracle pin and docs sentence")
    ap.add_argument("--accept-flagged", action="store_true",
                    help="with --apply: flagged lines were read and are not new network behavior")
    args = ap.parse_args(argv)
    root = args.repo_root.resolve()
    if args.accept_flagged and not args.apply:
        print("--accept-flagged only means something with --apply", file=sys.stderr)
        return 3
    try:
        pins = verified_pins(root)
        lock = locked(root, list(pins))
        new = {name: lock[name]["version"] for name in pins}
        direct = read_json(root / PKG_REL).get("dependencies", {})
        if direct.get("playwright") != new["playwright"]:
            raise Fail(f"{PKG_REL} pins playwright {direct.get('playwright')!r}, "
                       f"the lock has {new['playwright']}: run npm install in browser/ first")
        if new == pins:
            print(f"in sync: {LOCK_REL} matches NPM_VERIFIED_PINS {pins}")
            return 0
        print(f"# Playwright pin review: {pins} -> {new}\n")
        flagged: list[str] = []
        with tempfile.TemporaryDirectory(prefix="pw-pin-") as tmp:
            tmp_path = Path(tmp)
            for name in pins:
                old_dir = fetch_release(name, pins[name], tmp_path, None)
                new_dir = fetch_release(name, new[name], tmp_path, lock[name].get("integrity"))
                summary, hits = review(name, old_dir, new_dir)
                print(f"## {name} {pins[name]} -> {new[name]} "
                      f"(sha512 matches registry and lock)")
                print("\n".join(summary) or "- no file changes")
                print()
                flagged += hits
        print("## Flagged added lines (network/telemetry heuristic)")
        if flagged:
            print("\n".join(f"- {h}" for h in flagged[:MAX_FLAG_SHOWN]))
            if len(flagged) > MAX_FLAG_SHOWN:
                print(f"- ... and {len(flagged) - MAX_FLAG_SHOWN} more")
        else:
            print("- none")
        print()
        if not args.apply:
            print("report only: rerun with --apply to move the pin" if not flagged else
                  "read the flagged lines; if none is new network behavior, rerun with "
                  "--apply --accept-flagged and say so in the PR body")
            return 2 if flagged else 0
        if flagged and not args.accept_flagged:
            print(f"refused: {len(flagged)} flagged line(s) unread; pass --accept-flagged "
                  "after reading them", file=sys.stderr)
            return 4
        changed = apply(root, pins, new)
        print("moved the pin in: " + ", ".join(changed))
        print("next: bash .claude/skills/cgagentharness-otel-hardening/verify.sh")
        return 0
    except Fail as exc:
        print(f"playwright-pin-bump: {exc}", file=sys.stderr)
        return 3


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
