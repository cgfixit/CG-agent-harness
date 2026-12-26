#!/usr/bin/env python3
"""Fixtures for scripts/lint-actions.py and scripts/ci-apt-install.sh: each rule
against the mistake it was written for, and the installer against a fake apt."""
import importlib.util
import os
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("lint_actions", os.path.join(HERE, "lint-actions.py"))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

NAME = ".github/workflows/x.yml"
TRACKED = {NAME, "scripts/a.sh", "scripts/deep/b.py", "src/lib.rs"}


def workflow(run, paths=None, extra=""):
    lines = ["on:", "  pull_request:"]
    if paths is not None:
        lines += ["    paths:", *(f'      - "{path}"' for path in paths)]
    return "\n".join([*lines, extra, "jobs:", "  one:", "    runs-on: x", "    steps:", "      - run: |",
                      *(f"          {line}" for line in run.split("\n")), ""])


def codes(text, **kwargs):
    return [code for _, code, _ in module.lint(NAME, text, TRACKED, **kwargs)]


class RuleTests(unittest.TestCase):
    def test_apt_in_a_step_is_refused_and_the_helper_is_not(self):
        for run in ("sudo apt-get update && sudo apt-get install -y x", "apt-get -qq install x", "apt install x",
                    "docker run image sh -ec 'apt-get update'"):
            self.assertIn("AL001", codes(workflow(run)), run)
        for run in ("scripts/ci-apt-install.sh x", "# apt-get install x", "echo apt-get"):
            self.assertEqual(codes(workflow(run)), [], run)
        self.assertEqual(codes(workflow("apt-get update", extra="# lint-actions: allow AL001 apt: no checkout here")), [])

    def test_a_filtered_workflow_must_run_when_what_it_runs_changes(self):
        run = "bash scripts/a.sh\npython3 ./scripts/deep/b.py"
        self.assertEqual(codes(workflow(run, [NAME, "scripts/a.sh"])), ["AL002"])
        self.assertEqual(codes(workflow(run, [NAME, "scripts/*"])), ["AL002"])
        self.assertEqual(codes(workflow(run, [NAME, "scripts/**"])), [])
        self.assertEqual(codes(workflow(run)), [])
        self.assertEqual(codes(workflow("true", ["scripts/**"])), ["AL002"], "its own file")
        self.assertEqual(codes(workflow(run, [NAME, "scripts/**", "!scripts/a.sh"])), ["AL002"], "a later ! wins")
        self.assertEqual(codes(workflow(run, [NAME, "scripts/a.sh"]), covered={"scripts/deep/b.py"}), [])
        allowed = "# lint-actions: allow AL002 scripts/deep/b.py: a manual helper"
        self.assertEqual(codes(workflow(run, [NAME, "scripts/a.sh"], extra=allowed)), [])

    def test_a_filter_that_matches_nothing_is_an_error(self):
        self.assertEqual(codes(workflow("true", [NAME, "scripts/gone.sh"])), ["AL003"])
        self.assertEqual(codes(workflow("true", [NAME, "src/**", "src/*.rs"])), [])

    def test_only_an_unfiltered_pull_request_covers_what_it_runs(self):
        covers = lambda text: module.run_on_every_pull_request(module.load(text), TRACKED)
        self.assertEqual(covers(workflow("scripts/a.sh")), {"scripts/a.sh"})
        self.assertEqual(covers(workflow("scripts/a.sh", [NAME])), set())
        self.assertEqual(covers(workflow("scripts/a.sh").replace("pull_request", "push")), set())
        listed = workflow("scripts/a.sh").replace("on:\n  pull_request:", "on: [push, pull_request]")
        self.assertEqual(covers(listed), {"scripts/a.sh"})

    def test_a_workflow_that_cannot_be_read_is_not_a_pass(self):
        with tempfile.TemporaryDirectory() as root:
            subprocess.run(["git", "init", "-q", root], check=True)
            os.makedirs(os.path.join(root, ".github/workflows"))
            for text, code in (("on: push\n", 2), ("a: [\n", 2), (workflow("true"), 0), (workflow("apt-get update"), 1)):
                with open(os.path.join(root, NAME), "w", encoding="utf-8") as handle:
                    handle.write(text)
                done = subprocess.run([sys.executable, spec.origin], cwd=root, capture_output=True, text=True, check=False)
                self.assertEqual(done.returncode, code, done.stdout + done.stderr)


class InstallerTests(unittest.TestCase):
    """The two outages it exists for, replayed by a fake `apt-get`."""

    def install(self, script, *packages):
        with tempfile.TemporaryDirectory() as root:
            for name, body in (("apt-get", script), ("sudo", '"$@"'), ("sleep", ":")):
                path = os.path.join(root, name)
                with open(path, "w", encoding="utf-8") as handle:
                    handle.write(f"#!/bin/bash\necho {name} \"$1\" >>{root}/log\n{body}\n")
                os.chmod(path, 0o755)
            env = {**os.environ, "PATH": f"{root}:{os.environ['PATH']}", "ROOT": root}
            done = subprocess.run(["bash", os.path.join(HERE, "ci-apt-install.sh"), *packages], env=env,
                                  capture_output=True, text=True, check=False)
            log = os.path.join(root, "log")
            calls = open(log, encoding="utf-8").read() if os.path.exists(log) else ""
            return done.returncode, calls.count("apt-get install")

    def test_a_broken_unrelated_list_does_not_stop_the_install(self):
        self.assertEqual(self.install('[[ "$1" != update ]] || exit 100', "p"), (0, 1))

    def test_a_partial_index_is_refreshed_and_tried_again(self):
        partial = '[[ "$1" != install ]] || { echo >>"$ROOT/n"; [[ $(wc -l <"$ROOT/n") -ge 3 ]] || exit 100; }'
        self.assertEqual(self.install(partial, "p"), (0, 3))

    def test_a_package_that_never_installs_fails_the_step(self):
        self.assertEqual(self.install('[[ "$1" != install ]] || exit 100', "p"), (1, 4))

    def test_no_package_is_a_usage_error(self):
        self.assertEqual(self.install("exit 0"), (2, 0))


if __name__ == "__main__":
    unittest.main()
