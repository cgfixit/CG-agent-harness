#!/usr/bin/env python3
"""Workflow lint for repository-specific mistakes actionlint and zizmor pass.

  AL001 error  `apt-get` in a workflow. Runner mirrors fail for a minute at a
               time: a partial index left `Unable to locate package` on main on
               2026-12-09, and a third-party list answering 403 failed main on
               2026-12-16. scripts/ci-apt-install.sh retries and reads past both.
  AL002 error  a path-filtered pull_request workflow runs a tracked file, or is
               itself a file, that its own `paths:` do not match, so the change
               that can break it never runs it (fixed by hand in #285, #737,
               ccd46c6d and 9f501d80). A file that a pull_request workflow
               with no filter also runs is covered there.
  AL003 error  a `paths:` entry that matches no tracked file: a renamed input
               leaves the workflow silently unscheduled

A workflow that must break AL001 or AL002 says so in a comment, naming what it
excuses: `# lint-actions: allow AL002 <file>: <why>` (AL001's name is `apt`).
Exit: 0 clean, 1 findings, 2 a workflow could not be read (never a pass).

Usage: python3 scripts/lint-actions.py
"""
import glob
import os
import re
import subprocess
import sys

try:
    import yaml
except ImportError:  # GitHub's Ubuntu images ship it; say so instead of a traceback elsewhere.
    sys.stderr.write("lint-actions: PyYAML is missing (apt: python3-yaml, pip: pyyaml)\n")
    sys.exit(2)

APT_HELPER = "scripts/ci-apt-install.sh"
APT = re.compile(r"\bapt(?:-get)?\s+(?:-\S+\s+)*(?:update|install|upgrade)\b")
ALLOW = re.compile(r"#\s*lint-actions:\s*allow\s+(AL\d{3})\s+(\S+):\s*\S")
REPO_FILE = re.compile(r"(?<![\w/.-])(?:\./)?((?:[\w.-]+/)*[\w.-]+\.(?:sh|py|mjs|js|command))(?![\w/-])")


def path_regex(pattern):
    """A GitHub `paths` glob: `**` crosses `/`, `*` and `?` do not."""
    out, i = "", 0
    while i < len(pattern):
        if pattern.startswith("**/", i):
            out, i = out + "(?:.*/)?", i + 3
        elif pattern.startswith("**", i):
            out, i = out + ".*", i + 2
        elif pattern[i] == "*":
            out, i = out + "[^/]*", i + 1
        else:
            out, i = out + re.escape(pattern[i]), i + 1
    return re.compile(out + r"\Z")


def matched(path, patterns):
    """GitHub reads filters in order: a later `!` entry takes a path back out."""
    hit = False
    for pattern in patterns:
        if path_regex(pattern.lstrip("!")).match(path):
            hit = not pattern.startswith("!")
    return hit


def run_text(workflow):
    """Every shell step, without its comment lines."""
    for body in workflow["jobs"].values():
        for step in body.get("steps") or []:
            if isinstance(step.get("run"), str):
                yield "\n".join(line for line in step["run"].splitlines() if not line.lstrip().startswith("#"))


def line_of(text, needle):
    for number, line in enumerate(text.splitlines(), 1):
        if needle in line and not line.lstrip().startswith("#"):
            return number
    return 1


def load(text):
    workflow = yaml.safe_load(text)
    if not isinstance(workflow, dict) or not isinstance(workflow.get("jobs"), dict):
        raise ValueError("no jobs mapping")
    return workflow


def events_of(workflow):
    """The `on:` mapping. YAML 1.1 reads that bare key as true."""
    events = workflow.get("on", workflow.get(True))
    if isinstance(events, dict):
        return events
    return dict.fromkeys(events if isinstance(events, list) else [events])


def files_run(workflow, tracked):
    return {path for script in run_text(workflow) for path in REPO_FILE.findall(script) if path in tracked}


def run_on_every_pull_request(workflow, tracked):
    events = events_of(workflow)
    if "pull_request" not in events or set(events["pull_request"] or {}) & {"paths", "paths-ignore"}:
        return set()
    return files_run(workflow, tracked)


def lint(name, text, tracked, covered=frozenset()):
    """Findings for one workflow as (line, code, message)."""
    workflow = load(text)
    allowed = {(code, target) for code, target in ALLOW.findall(text)}
    found = []
    for number, line in enumerate(text.splitlines(), 1):
        if APT.search(line) and not line.lstrip().startswith("#") and ("AL001", "apt") not in allowed:
            found.append((number, "AL001", f"calls apt directly; use {APT_HELPER} so a mirror blip is retried."))
    events = events_of(workflow)
    paths = (events.get("pull_request") or {}).get("paths")
    if paths:
        for path in sorted((files_run(workflow, tracked) | {name}) - covered):
            if not matched(path, paths) and ("AL002", path) not in allowed:
                number = 1 if path == name else line_of(text, path)
                found.append((number, "AL002", f"runs `{path}`, but its pull_request `paths:` do not match it."))
    for event in filter(lambda event: isinstance(event, dict), events.values()):
        for key in ("paths", "paths-ignore"):
            for pattern in event.get(key) or []:
                rule = path_regex(pattern.lstrip("!"))
                if not any(rule.match(path) for path in tracked):
                    found.append((line_of(text, pattern), "AL003", f"`{key}:` entry `{pattern}` matches no tracked file."))
    return sorted(set(found))


def main():
    root = subprocess.run(["git", "rev-parse", "--show-toplevel"], check=True, capture_output=True, text=True).stdout.strip()
    os.chdir(root)
    listed = subprocess.run(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
                            check=True, capture_output=True, text=True).stdout
    tracked = {path for path in listed.split("\0") if path}
    names = sorted(glob.glob(".github/workflows/*.yml") + glob.glob(".github/workflows/*.yaml"))
    if not names:
        sys.stderr.write("lint-actions: no workflow found\n")
        return 2
    errors = unread = 0
    texts, covered = {}, set()
    for name in names:
        try:
            with open(name, encoding="utf-8") as handle:
                text = handle.read()
            covered |= run_on_every_pull_request(load(text), tracked)
            texts[name] = text
        except (OSError, ValueError, AttributeError, yaml.YAMLError) as error:
            sys.stderr.write(f"lint-actions: {name} was not checked: {error}\n")
            unread += 1
    for name, text in texts.items():
        for number, code, message in lint(name, text, tracked, covered):
            print(f"{name}:{number}: error {code}: {message}")
            errors += 1
    print(f"lint-actions: {errors} error(s) in {len(names)} workflow(s)")
    return 2 if unread else 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
