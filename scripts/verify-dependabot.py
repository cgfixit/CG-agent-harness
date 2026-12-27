#!/usr/bin/env python3
"""Prove a Dependabot exception for one PR range, or leave the usual checks in force."""
import argparse
import ast
import json
import os
from pathlib import Path
import re
import subprocess
import tomllib

BOT_ID = 49699333
MANAGED = re.compile(r"\.github/workflows/[^/]+\.ya?ml|(?:desktop/)?Cargo\.(?:toml|lock)|browser/package(?:-lock)?\.json")
INVENTORY = ".claude/skills/cgagentharness-otel-hardening/check_otel.py"
LOCKS = {"Cargo.lock": "LAST_VERIFIED_CRATE_PINS", "desktop/Cargo.lock": "DESKTOP_VERIFIED_CRATE_PINS"}
# Version and source constraints in docs/DEPENDENCIES.md, in addition to the reviewed pins.
RETAINED = {
    "ordered-float", "tauri-utils", "urlpattern", "glib", "proc-macro-error", "unsafe-libyaml",
    "chrono", "chrono-tz", "rusqlite", "libsqlite3-sys", "aws-lc-rs", "aws-lc-sys", "encoding_rs",
}


def git(*args):
    return subprocess.check_output(["git", *args], timeout=30, stderr=subprocess.PIPE).decode()


def pr_commits(repository, number):
    pages = subprocess.check_output(
        ["gh", "api", f"repos/{repository}/pulls/{number}/commits?per_page=100", "--paginate", "--slurp"],
        timeout=45, stderr=subprocess.PIPE,
    )
    return [commit for page in json.loads(pages) for commit in page]


def verified_history(base, head, commits, *, allow_sync):
    # The API can be truncated or already describe a different push. Match every
    # signature by SHA to the event's actual graph, independent of API ordering.
    by_sha = {c["sha"]: c for c in commits}
    history = git("log", "--reverse", "--topo-order", "--format=%H %T %P", f"{base}..{head}").splitlines()
    if not history or len(history) != len(commits) or len(by_sha) != len(commits):
        return False
    previous = None
    for line in history:
        sha, tree, *parents = line.split()
        commit = by_sha[sha]
        if commit["commit"]["verification"]["verified"] is not True:
            return False
        if previous and parents[:1] != [previous]:
            return False
        if len(parents) == 1:
            if commit["author"]["id"] != BOT_ID:
                return False
        elif allow_sync and previous and len(parents) == 2:
            # Only a clean merge of main into the verified chain. A conflict
            # exits nonzero, and any extra edit changes the resulting tree.
            git("merge-base", "--is-ancestor", parents[1], base)
            if git("merge-tree", "--write-tree", *parents).strip() != tree:
                return False
        else:
            return False
        previous = sha
    return previous == head


def protected_packages(ref, path, pins, denied):
    lock = tomllib.loads(git("show", f"{ref}:{path}"))
    if lock["version"] != 4 or not pins or not denied:
        raise ValueError("unknown lock or pin inventory")
    packages = {}
    for package in lock["package"]:
        name, version = package["name"], package["version"]
        if not isinstance(version, str) or not version or any(re.search(pattern, name) for pattern in denied):
            raise ValueError("unexpected package")
        if "source" not in package:
            if name not in ("cgagentharness", "cg-agent-harness-desktop"):
                raise ValueError("unexpected local package")
        elif (package["source"] != "registry+https://github.com/rust-lang/crates.io-index"
              or name.startswith("unic-") or not re.fullmatch("[0-9a-f]{64}", package["checksum"])):
            raise ValueError("unexpected dependency")
        if name in pins or name in RETAINED or "source" not in package:
            packages.setdefault(name, []).append((version, package.get("checksum")))
    for name, expected in pins.items():
        if expected not in {v for v, _ in packages.get(name, [])}:
            raise ValueError("reviewed pin missing")
    return packages


def constraints_unchanged(base, start, head, paths):
    # Read the T5/T6 inventory from the trusted base as data. Never import
    # code from a PR, or keep a second set of reviewed versions here.
    inventory = ast.parse(git("show", f"{base}:{INVENTORY}"))
    names = {*LOCKS.values(), "DENIED_TELEMETRY_CRATE_PATTERNS"}
    policies = {node.target.id: ast.literal_eval(node.value) for node in inventory.body
                if isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name)
                and node.target.id in names}
    denied = policies["DENIED_TELEMETRY_CRATE_PATTERNS"]
    for path in paths:
        pins = policies[LOCKS[path]]
        if protected_packages(start, path, pins, denied) != protected_packages(head, path, pins, denied):
            return False
    return True


def eligible(event, *, locks_only):
    pr, repo = event["pull_request"], event["repository"]
    author, base, head = pr["user"], pr["base"], pr["head"]
    if not (author["id"] == BOT_ID and author["login"] == "dependabot[bot]" and author["type"] == "Bot"
            and head["ref"].startswith("dependabot/") and base["ref"] == "main"
            and head["repo"]["id"] == base["repo"]["id"] == repo["id"] and repo["id"]):
        return False
    base, head = base["sha"], head["sha"]
    if not all(re.fullmatch("[0-9a-f]{40}", ref) for ref in (base, head)):
        return False
    start = git("merge-base", base, head).strip()
    # No rename detection: both the deleted and the added name must qualify.
    paths = git("diff", "--no-renames", "--name-only", "-z", start, head).split("\0")[:-1]
    if not paths or not all(MANAGED.fullmatch(path) for path in paths):
        return False
    # --summary reports creations, deletions and mode changes. Docs only
    # permits content updates to the existing lockfiles.
    if locks_only and (not set(paths) <= LOCKS.keys() or git("diff", "--summary", "--no-renames", start, head)):
        return False
    commits = pr_commits(repo["full_name"], pr["number"])
    if not verified_history(base, head, commits, allow_sync=not locks_only):
        return False
    return not locks_only or constraints_unchanged(base, start, head, paths)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--locks-only", action="store_true")
    args = parser.parse_args()
    if os.environ.get("GITHUB_EVENT_NAME") != "pull_request":
        return
    try:
        event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
        if not eligible(event, locks_only=args.locks_only):
            print("Dependabot exception does not apply. Running the full check.")
            return
    except (AttributeError, KeyError, OSError, SyntaxError, TypeError, ValueError, subprocess.SubprocessError):
        print("::warning::Could not verify Dependabot evidence. Running the full check.")
        return
    pr = event["pull_request"]
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        print(f"verified_range={pr['base']['sha']}..{pr['head']['sha']}", file=output)


if __name__ == "__main__":
    main()
