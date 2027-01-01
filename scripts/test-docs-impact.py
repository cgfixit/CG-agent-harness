#!/usr/bin/env python3
"""Exercise the docs check and trusted repair with disposable Git history."""
import base64
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

SCRIPTS = Path(__file__).resolve().parent
IMPACT = runpy.run_path(str(SCRIPTS / "docs-impact.py"))
VERIFIER = runpy.run_path(str(SCRIPTS / "verify-dependabot.py"))
REPAIR = runpy.run_path(str(SCRIPTS / "repair-docs-impact.py"))
COMPUTER = "src/common/computer.rs"
WEB = "src/server/web_provider.rs"
BROWSER_GUIDE = "docs/Browser-Use.md"
WEB_GUIDE = "docs/WEB_DECISION_ROUTER.md"
REPO = "fixture/harness"


class DocsImpact(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        old_cwd = Path.cwd()
        os.chdir(temp.name)
        self.addCleanup(os.chdir, old_cwd)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "Docs Fixture")
        self.git("config", "user.email", "fixture@example.com")
        for file in (COMPUTER, WEB):
            self.write(file, "const ENABLED: bool = false;\n")
        for file in (BROWSER_GUIDE, WEB_GUIDE, "docs/SECURE_RESEARCH.md", "docs/MEMORY_GUIDE.md",
                     "docs/STRUCTURED_MEMORY.md"):
            self.write(file, "# Fixture\n\nThe feature is disabled.\n")
        self.write("tests/invariant_guard.rs", """const DOCS_BUDGET: &[(&str, Kind, usize)] = &[
    ("docs/Browser-Use.md", Guide, 100),
    ("docs/WEB_DECISION_ROUTER.md", Guide, 100),
];
""")
        self.write(IMPACT["CONFIG"], "web:\n  enabled: false\nstructured_memory:\n  enabled: false\n")
        self.base = self.commit("fixture baseline")

    def git(self, *args):
        return subprocess.check_output(["git", *args], text=True).strip()

    def write(self, file, text):
        path = Path(file)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def commit(self, message):
        self.git("add", "--all")
        self.git("commit", "--allow-empty", "-qm", message)
        return self.git("rev-parse", "HEAD")

    def plan(self, head="HEAD"):
        return IMPACT["review_plan"](self.base, head)

    def check(self, *args):
        return subprocess.run([sys.executable, str(SCRIPTS / "docs-impact.py"), "--base", self.base, *args],
                              text=True, capture_output=True)

    def dependabot_proof(self, commits, *, locks_only=False, **overrides):
        """Run the workflow verifier against real Git objects and fixture GitHub records."""
        head = self.git("rev-parse", "HEAD")
        pr = {
            "number": 1374,
            "user": {"id": 49699333, "login": "dependabot[bot]", "type": "Bot"},
            "base": {"sha": self.base, "ref": "main", "repo": {"id": 1}},
            "head": {"sha": head, "ref": "dependabot/cargo/fixture", "repo": {"id": 1}},
            **overrides,
        }
        event = {"repository": {"id": 1, "full_name": REPO}, "pull_request": pr}
        records = [{"sha": sha, "author": {"id": author}, "commit": {"verification": {"verified": signed}}}
                   for sha, author, signed in commits or []]
        fetch = Mock(return_value=records) if commits is not None else Mock(side_effect=OSError("API unavailable"))
        main = VERIFIER["main"]
        self.write(".git/event.json", json.dumps(event))
        self.write(".git/output", "")
        env = dict(GITHUB_EVENT_NAME="pull_request", GITHUB_EVENT_PATH=".git/event.json", GITHUB_OUTPUT=".git/output")
        with patch.dict(os.environ, env), patch.dict(main.__globals__, pr_commits=fetch), \
                patch.object(sys, "argv", ["verify"] + (["--locks-only"] if locks_only else [])), \
                patch("sys.stdout", new_callable=io.StringIO):
            main()
        output = Path(".git/output").read_text()
        if output:
            self.assertEqual(output, f"verified_range={self.base}..{head}\n")
        return bool(output)

    def test_dependabot_template_accepts_only_reproducible_signed_main_merges(self):
        self.git("switch", "-qc", "update")
        self.write("Cargo.lock", "bot change")
        bot = self.commit("update")
        records = [(bot, 49699333, True)]
        self.assertTrue(self.dependabot_proof(records))
        for i in range(2):
            self.git("switch", "-q", "main")
            self.write("other", str(i))
            self.base = self.commit("main change")
            self.git("switch", "-q", "update")
            self.git("merge", "-q", "--no-edit", "main")
            records.append((self.git("rev-parse", "HEAD"), 7, True))
            self.assertTrue(self.dependabot_proof(records))
        self.assertFalse(self.dependabot_proof(records, locks_only=True))
        self.assertFalse(self.dependabot_proof(records[:-1]))
        self.assertFalse(self.dependabot_proof([*records[:-1], (records[-1][0], 7, False)]))
        main = self.base
        self.base = self.git("rev-parse", "main^")
        self.assertFalse(self.dependabot_proof(records))
        self.base = main
        self.write("Cargo.lock", "maintainer edit inside the merge")
        self.git("commit", "-qam", "sync", "--amend")
        records[-1] = (self.git("rev-parse", "HEAD"), 7, True)
        self.assertFalse(self.dependabot_proof(records))

    def test_dependabot_proof_requires_the_bot_repository_branch_signatures_and_both_rename_paths(self):
        self.write(".github/workflows/ci.yml", "fixture")
        bot = self.commit("bump")
        records = [(bot, 49699333, True)]
        self.assertTrue(self.dependabot_proof(records))
        self.assertFalse(self.dependabot_proof(records, user={"id": 1, "login": "dependabot[bot]", "type": "Bot"}))
        for ref, repo in (("update", 1), ("dependabot/update", 2)):
            self.assertFalse(self.dependabot_proof(records, head={"sha": bot, "ref": ref, "repo": {"id": repo}}))
        for wrong in (None, [], [(bot, 7, True)], [(bot, 49699333, False)], [(self.base, 49699333, True)]):
            self.assertFalse(self.dependabot_proof(wrong))
        self.write(".github/workflows/ci.yml", "additional edits")
        edit = self.commit("maintainer edit")
        self.assertFalse(self.dependabot_proof([*records, (edit, 7, True)]))
        self.git("mv", WEB, "Cargo.lock")
        rename = self.commit("rename into scope")
        self.assertFalse(self.dependabot_proof([(sha, 49699333, True) for sha in (bot, edit, rename)]))

    def test_dependabot_docs_warns_only_on_verified_lock_updates_without_constraint_changes(self):
        self.write(VERIFIER["INVENTORY"], 'DENIED_TELEMETRY_CRATE_PATTERNS: tuple = ("^opentelemetry",)\n'
                   'LAST_VERIFIED_CRATE_PINS: dict = {"rustls": "1.0.0"}\n'
                   'DESKTOP_VERIFIED_CRATE_PINS: dict = {"tauri": "1.0.0"}\n')
        for guide in ("docs/DEPENDENCIES.md", "docs/DESKTOP.md"):
            self.write(guide, "# Guide\n")

        def lock(*crates):
            return "version = 4\n" + "".join(
                f'[[package]]\nname = "{name}"\nversion = "1.0.0"\nchecksum = "{"a" * 64}"\n'
                'source = "registry+https://github.com/rust-lang/crates.io-index"\n' for name in crates)

        root = lock("rustls", "chrono", "rcgen")
        desktop = lock("tauri", "rcgen")
        self.write("Cargo.lock", root)
        self.write("desktop/Cargo.lock", desktop)
        self.base = self.commit("locks and inventory")
        for path, text in (("Cargo.lock", root), ("desktop/Cargo.lock", desktop)):
            self.write(path, text.replace('name = "rcgen"\nversion = "1.0.0"', 'name = "rcgen"\nversion = "1.0.1"'))
        head = self.commit("update")
        records = [(head, 49699333, True)]
        self.assertTrue(self.dependabot_proof(records, locks_only=True))
        self.assertEqual(self.check("--head", head).returncode, 1)
        with patch.dict(os.environ, GITHUB_EVENT_NAME="pull_request",
                        VERIFIED_DEPENDABOT_LOCKS=f"{self.base}..{head}"):
            result = self.check("--head", head)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.count("::warning file="), 2)
            self.assertEqual(self.check("--head", head, "--each-commit").returncode, 1)
            self.assertEqual(self.check("--staged").returncode, 1)
            with patch.dict(os.environ, GITHUB_EVENT_NAME="merge_group"):
                self.assertEqual(self.check("--head", head).returncode, 1)
            self.assertEqual(self.check("--head", self.commit("different head")).returncode, 1)

        for path, text in (("Cargo.lock", root.replace("1.0.0", "1.0.1", 1)),
                           ("desktop/Cargo.lock", desktop.replace("tauri", "removed")),
                           ("Cargo.lock", root.replace("chrono", "removed")),
                           ("Cargo.lock", root.replace("rcgen", "opentelemetry-sdk")),
                           ("Cargo.lock", root.replace("rcgen", "unic-retired")),
                           ("Cargo.lock", root.replace("registry+", "git+")),
                           ("Cargo.lock", "not toml"), ("Cargo.toml", "manifest")):
            with self.subTest(path=path, text=text[:30]):
                self.git("switch", "-q", "--detach", head)
                self.write(path, text)
                change = self.commit("outside the exception")
                self.assertFalse(self.dependabot_proof([*records, (change, 49699333, True)], locks_only=True))

        self.git("switch", "-qc", "base", self.base)
        self.write("other", "main change")
        self.base = self.commit("sync target")
        self.git("switch", "-q", "--detach", head)
        self.git("merge", "-q", "--no-edit", "base")
        records.append((self.git("rev-parse", "HEAD"), 7, True))
        self.assertTrue(self.dependabot_proof(records))
        self.assertFalse(self.dependabot_proof(records, locks_only=True))

    def test_staged_source_needs_guide_and_unstaged_guide_cannot_satisfy_it(self):
        self.assertEqual(self.check().returncode, 0)
        self.assertEqual(self.check().stderr, "")
        self.write(WEB, "const ENABLED: bool = true;\n")
        self.git("add", WEB)
        self.write(WEB_GUIDE, "# Fixture\n\nThe feature is enabled.\n")
        clean_head = self.check()
        self.assertEqual(clean_head.returncode, 0)
        self.assertIn("uncommitted", clean_head.stderr)
        self.assertIn(WEB, clean_head.stderr)
        staged = self.check("--staged")
        self.assertEqual(staged.returncode, 1)
        self.assertIn(f"{WEB_GUIDE} needs review", staged.stdout)

        self.git("commit", "-qm", "Unreviewed source change")
        committed = self.check()
        self.assertEqual(committed.returncode, 1)
        self.assertIn(f"{WEB_GUIDE} needs review", committed.stdout)
        self.git("add", WEB_GUIDE)
        self.assertEqual(self.check("--staged").returncode, 0)
        self.git("commit", "-qm", "Update owning guide")
        reviewed = self.check()
        self.assertEqual(reviewed.returncode, 0)
        self.assertEqual(reviewed.stderr, "")

    def test_warning_includes_owned_unstaged_and_untracked_paths(self):
        misc = "scratch.txt"
        untracked = "src/server/web_extra.rs"
        self.write(misc, "unrelated\n")
        self.assertEqual(self.check().stderr, "")
        self.write(WEB, "const ENABLED: bool = true;\n")
        self.write(untracked, "const OTHER: bool = false;\n")
        warning = self.check()
        self.assertEqual(warning.returncode, 0)
        self.assertIn(WEB, warning.stderr)
        self.assertIn(untracked, warning.stderr)
        self.assertNotIn(misc, warning.stderr)
        self.assertEqual(self.check("--staged").returncode, 0)

    def test_staged_config_reads_index_and_receipt_binds_the_prospective_diff(self):
        self.write(IMPACT["CONFIG"], "web:\n  enabled: true\nstructured_memory:\n  enabled: false\n")
        self.git("add", IMPACT["CONFIG"])
        self.write(IMPACT["CONFIG"], "web:\n  enabled: false\nstructured_memory:\n  enabled: true\n")
        staged = self.check("--staged")
        self.assertEqual(staged.returncode, 1)
        self.assertIn(f"{WEB_GUIDE} needs review", staged.stdout)
        self.assertNotIn("docs/MEMORY_GUIDE.md", staged.stdout)
        receipts = [
            line.replace("<specific reason the guide remains accurate>", "The guide already records both settings.")
            for line in staged.stdout.splitlines() if line.startswith("Docs-Impact: ")
        ]
        self.assertEqual(len(receipts), 2)
        self.git("commit", "-qm", "Change web\n\n" + "\n".join(receipts))
        self.assertEqual(self.check().returncode, 0)
        self.git("add", IMPACT["CONFIG"])
        self.assertEqual(self.check("--staged").returncode, 1)

    def test_author_update_and_diff_bound_explanation(self):
        self.write(COMPUTER, "const ENABLED: bool = true;\n")
        self.write(WEB, "const ENABLED: bool = true;\n")
        self.commit("change browser and web")
        pending, fingerprints = self.plan()
        self.assertEqual(pending, {BROWSER_GUIDE: [COMPUTER], WEB_GUIDE: [WEB]})
        self.write(BROWSER_GUIDE, "# Fixture\n\nThe  feature is disabled.\n")
        self.commit("whitespace alone")
        self.assertIn(BROWSER_GUIDE, self.plan()[0])
        self.write(BROWSER_GUIDE, "# Fixture\n\nThe feature is enabled.\n")
        self.commit(f"docs review\n\nDocs-Impact: {WEB_GUIDE} {fingerprints[WEB_GUIDE]} The public behavior is unchanged.")
        self.commit("another metadata-only commit")
        self.assertFalse(self.plan()[0])
        self.write(WEB, "const ENABLED: bool = false;\nconst FALLBACK: bool = true;\n")
        self.commit("change a previously reviewed feature")
        self.assertEqual(self.plan()[0], {WEB_GUIDE: [WEB]})

    def test_a_squash_candidate_keeps_the_pr_receipt(self):
        self.write(WEB, "const ENABLED: bool = true;\n")
        self.commit("change web")
        receipt = f"Docs-Impact: {WEB_GUIDE} {self.plan()[1][WEB_GUIDE]} The public behavior is unchanged."
        self.commit(f"review web\n\n{receipt}")
        self.commit("final trailer-free commit")
        self.assertFalse(self.plan()[0])
        # The merge queue's squash commit, as GitHub writes it (COMMIT_MESSAGES).
        tree = self.git("rev-parse", "HEAD^{tree}")
        message = (f"[fix] - Change web (#1)\n\n* change web\n\n* review web\n\n{receipt}\n\n"
                   "* final trailer-free commit\n\n---------\n\nCo-authored-by: Fixture <fixture@example.com>")
        squash = self.git("commit-tree", tree, "-p", self.base, "-m", message)
        self.assertEqual(self.git("log", "-1", "--format=%(trailers:key=Docs-Impact)", squash), "")
        self.assertFalse(self.plan(squash)[0])

    def lines(self, changed=None):
        """A twelve-line source file; `changed` maps a line number to new text."""
        return "".join((changed or {}).get(n, f"const L{n}: u8 = {n};\n") for n in range(12))

    def reviewed_change(self, branch, file, text):
        """A branch off the baseline that changes `file`, with its receipt."""
        self.git("checkout", "-q", "-b", branch, self.base)
        self.write(file, text)
        self.commit(f"change {file}")
        receipt = f"Docs-Impact: {WEB_GUIDE} {self.plan()[1][WEB_GUIDE]} The public behavior is unchanged."
        self.commit(f"review\n\n{receipt}")
        self.assertFalse(self.plan()[0])
        return receipt

    def squash(self, parent, receipt):
        message = f"[fix] - Change web (#1)\n\n* change web\n\n{receipt}\n\n---------\n\nCo-authored-by: Fixture <fixture@example.com>"
        return self.git("commit-tree", self.git("rev-parse", "HEAD^{tree}"), "-p", parent, "-m", message)

    def test_a_receipt_survives_main_changing_the_same_file_elsewhere(self):
        self.write(WEB, self.lines())
        self.base = self.commit("a longer source file")
        receipt = self.reviewed_change("pr", WEB, self.lines({0: "const L0: u8 = 100;\n"}))
        # Another pull request lands first and edits the last line of that file.
        self.git("checkout", "-q", "main")
        self.write(WEB, self.lines({11: "const L11: u8 = 111;\n"}))
        moved_main = self.commit("another pull request lands")
        # The author merges main in: the same change, on a base that moved.
        self.git("checkout", "-q", "pr")
        self.git("merge", "-q", "--no-edit", "main")
        self.assertFalse(IMPACT["review_plan"](moved_main, "HEAD")[0])
        # So does the merge queue's squash candidate on the new main.
        candidate = self.squash(moved_main, receipt)
        self.assertFalse(IMPACT["review_plan"](moved_main, candidate)[0])
        moved, exact = IMPACT["change_fingerprints"](moved_main, candidate, [WEB])
        self.assertIn(f" {moved} ", receipt)
        self.assertNotIn(exact, receipt)
        # A line the change adds is still bound: editing it needs a new review.
        self.write(WEB, self.lines({0: "const L0: u8 = 101;\n", 11: "const L11: u8 = 111;\n"}))
        self.commit("change the reviewed line again")
        self.assertEqual(IMPACT["review_plan"](moved_main, "HEAD")[0], {WEB_GUIDE: [WEB]})

    def test_a_receipt_written_with_the_exact_fingerprint_still_counts(self):
        self.write(WEB, "const ENABLED: bool = true;\n")
        self.commit("change web")
        moved, exact = IMPACT["change_fingerprints"](self.base, "HEAD", [WEB])
        self.assertNotEqual(moved, exact)
        self.assertEqual(self.plan()[1][WEB_GUIDE], moved)
        self.commit(f"review web\n\nDocs-Impact: {WEB_GUIDE} {exact} The public behavior is unchanged.")
        self.assertFalse(self.plan()[0])
        # A contributor's diff settings do not change either fingerprint.
        for key, value in (("diff.noprefix", "true"), ("diff.algorithm", "histogram"), ("diff.context", "9")):
            self.git("config", key, value)
        self.assertEqual(IMPACT["change_fingerprints"](self.base, "HEAD", [WEB]), (moved, exact))

    def test_the_same_lines_at_another_place_keep_the_receipt(self):
        # The limit of the position-free fingerprint, stated as a test: it binds
        # the lines a change removes and adds, not where in the file they sit.
        self.write(WEB, self.lines())
        self.base = self.commit("a longer source file")
        added = "const NEW: u8 = 1;\n"
        at_top = IMPACT["change_fingerprints"](self.base, self.commit_file(WEB, added + self.lines()), [WEB])
        at_end = IMPACT["change_fingerprints"](self.base, self.commit_file(WEB, self.lines() + added), [WEB])
        self.assertEqual(at_top[0], at_end[0])
        self.assertNotEqual(at_top[1], at_end[1])

    def commit_file(self, file, text):
        self.write(file, text)
        return self.commit(f"write {file}")

    def test_a_queue_candidate_is_judged_one_pull_request_at_a_time(self):
        other = "src/server/web_intent.rs"
        self.assertIn("WEB_DECISION_ROUTER", IMPACT["guides_for"](other))
        self.write(other, "const A: u8 = 0;\n")
        self.base = self.commit("a second file of the same guide")
        first = self.reviewed_change("first", WEB, "const ENABLED: bool = true;\n")
        second = self.reviewed_change("second", other, "const A: u8 = 1;\n")
        # The queue stacks one squash commit per pull request on main.
        self.git("checkout", "-q", "first")
        ahead = self.squash(self.base, first)
        self.git("checkout", "-q", "--detach", ahead)
        self.git("merge", "-q", "--no-edit", "second")
        candidate = self.squash(ahead, second)
        steps = IMPACT["review_steps"](self.base, candidate, True)
        self.assertEqual(steps, [(self.base, ahead), (ahead, candidate)])
        self.assertEqual([IMPACT["review_plan"](*step)[0] for step in steps], [{}, {}])
        # As one range the two files share a fingerprint neither receipt holds.
        self.assertEqual(IMPACT["review_steps"](self.base, candidate, False), [(self.base, candidate)])
        self.assertEqual(self.plan(candidate)[0], {WEB_GUIDE: sorted([other, WEB])})
        # A queued change with no receipt and no guide edit still fails its own step.
        self.write(WEB, "const ENABLED: bool = false; // unreviewed\n")
        unreviewed = self.commit("[fix] - Unreviewed (#3)")
        self.assertEqual(IMPACT["review_plan"](candidate, unreviewed)[0], {WEB_GUIDE: [WEB]})

    def test_a_whitespace_only_guide_edit_is_unchanged_on_every_git(self):
        # git 2.43 prints no numstat record for a whitespace-only edit under -w;
        # a git that prints one with zero counts must read the same way.
        changed = IMPACT["content_changed"]
        self.assertEqual(changed(""), set())
        self.assertEqual(changed("0\t0\tdocs/a.md\0"), set())
        records = ("0\t0\tdocs/a.md", "2\t1\tdocs/b c.md", "-\t-\tdocs/d.md", "")
        self.assertEqual(changed("\0".join(records)), {"docs/b c.md", "docs/d.md"})

    def test_config_only_and_no_production_diff(self):
        self.assertFalse(self.plan()[0])
        self.write("tests/local.rs", "// only a fixture\n")
        self.commit("test-only")
        self.assertFalse(self.plan()[0])
        self.write(IMPACT["CONFIG"], "web:\n  enabled: false\nstructured_memory:\n  enabled: true\n")
        self.commit("change structured memory default")
        self.assertEqual(set(self.plan()[0]), {"docs/MEMORY_GUIDE.md", "docs/STRUCTURED_MEMORY.md"})
        self.assertEqual(IMPACT["guides_for"]("src/common/tool_broker.rs"), {"CONSOLE", "MCP"})

    def test_hosted_repair_updates_only_docs_at_the_expected_head(self):
        # Both fixture guides feed the self-manual: the base carries the real
        # generator and its other inputs, so the repair also regenerates it.
        repository = SCRIPTS.parent
        inputs = runpy.run_path(str(SCRIPTS / "build-self-manual.py"))["INPUTS"]
        for name in [*inputs, REPAIR["MANUAL"]]:
            if name not in (BROWSER_GUIDE, WEB_GUIDE):
                self.write(name, (repository / name).read_text())
        self.base = self.commit("manual input snapshot")
        self.write(COMPUTER, "const ENABLED: bool = true;\n")
        self.write(WEB, "const ENABLED: bool = true;\n")
        head = self.commit("candidate")
        self.git("update-ref", "refs/pull/7/head", head)
        self.git("remote", "add", "origin", ".")
        self.git("checkout", "-q", "--detach", self.base)
        repo = {"full_name": REPO}
        pr = {"number": 7, "state": "open", "author_association": "OWNER",
              "base": {"ref": "main", "repo": repo}, "head": {"ref": "codex/fixture", "sha": head, "repo": repo}}
        event = {"pull_request": pr, "repository": {"default_branch": "main"}}
        receipts = [
            {"guide": BROWSER_GUIDE, "decision": "edit", "reason": "The feature is now enabled.",
             "edits": [{"old": "The feature is disabled.", "new": "The feature is enabled."}]},
            {"guide": WEB_GUIDE, "decision": "unchanged", "reason": "The public behavior stayed the same.", "edits": []},
        ]
        written = {"data": {"createCommitOnBranch": {"commit": {"oid": "0" * 40}}}}

        with (patch.dict(os.environ, {"DOCS_SYNC_OPENAI_API_KEY": "synthetic-model-key",
                                     "DOCS_SYNC_GITHUB_TOKEN": "synthetic-writer"}),
              patch.dict(REPAIR["repair"].__globals__) as scope):
            scope["proposal"] = Mock(return_value=receipts)
            scope["gh_api"] = Mock(side_effect=[pr, pr, written])
            REPAIR["repair"](event, REPO)
            model_args = scope["proposal"].call_args.args
            self.assertEqual(set(model_args[0]), {BROWSER_GUIDE, WEB_GUIDE})
            self.assertIn("+const ENABLED: bool = true;", model_args[1])
            self.assertEqual(scope["gh_api"].call_count, 3)
            mutation = scope["gh_api"].call_args.kwargs
            payload = json.loads(mutation["data"])["variables"]["input"]
            self.assertEqual(payload["expectedHeadOid"], head)
            self.assertEqual(payload["branch"], {"branchName": "codex/fixture", "repositoryNameWithOwner": REPO})
            self.assertIn(f"Docs-Impact: {WEB_GUIDE} ", payload["message"]["body"])
            additions = payload["fileChanges"]["additions"]
            added = {file["path"]: base64.b64decode(file["contents"]) for file in additions}
            self.assertEqual(set(added), {BROWSER_GUIDE, REPAIR["MANUAL"]})
            self.assertIn(b"The feature is enabled.", added[BROWSER_GUIDE])
            self.assertIn(b"The feature is enabled.", added[REPAIR["MANUAL"]])
            self.assertEqual(self.git("rev-parse", "HEAD"), self.base)
            self.assertFalse(self.git("status", "--porcelain"))

            self.git("checkout", "-q", "--detach", head)
            for file in additions:
                self.write(file["path"], base64.b64decode(file["contents"]).decode())
            repaired = self.commit(payload["message"]["headline"] + "\n\n" + payload["message"]["body"])
            self.assertFalse(self.plan(repaired)[0])
            self.git("checkout", "-q", "--detach", self.base)

            os.environ.update(DOCS_SYNC_OPENAI_API_KEY="synthetic-model-key", DOCS_SYNC_GITHUB_TOKEN="synthetic-writer")
            moved = {**pr, "head": {**pr["head"], "sha": "1" * 40}}
            scope["gh_api"] = Mock(side_effect=[pr, moved])
            REPAIR["repair"](event, REPO)
            self.assertEqual(scope["gh_api"].call_count, 2)

            fork = {**pr, "head": {**pr["head"], "repo": {"full_name": "someone/else"}}}
            scope["gh_api"].reset_mock()
            REPAIR["repair"]({**event, "pull_request": fork}, REPO)
            scope["gh_api"].assert_not_called()

    def test_regeneration_reads_the_candidate_inputs_without_running_candidate_code(self):
        repository = SCRIPTS.parent
        inputs = runpy.run_path(str(SCRIPTS / "build-self-manual.py"))["INPUTS"]
        for name in [*inputs, REPAIR["MANUAL"]]:
            self.write(name, (repository / name).read_text())
        candidate = self.commit("manual input snapshot")
        name = "docs/CONSOLE.md"
        before = Path(name).read_text()
        anchor = "| Command family | Supported use |"
        self.assertIn(anchor, before)
        after = before.replace(anchor + "\n|---|---|", anchor + "\n|---|---|\n| Example slot | Manual fixture |")
        self.assertNotEqual(before, after)
        updates = {name: after}
        REPAIR["regenerate_manual"](candidate, updates)
        self.assertIn("Example slot: Manual fixture", updates[REPAIR["MANUAL"]])
        self.assertEqual(Path(name).read_text(), before)

    def test_repair_rejects_an_unowned_path_and_heading_changes(self):
        apply = REPAIR["apply_reviews"]
        guides = {BROWSER_GUIDE: "# Stable\n\nOld text.\n"}
        review = {"guide": "AGENTS.md", "decision": "edit", "reason": "This would be an unrelated edit.",
                  "edits": [{"old": "# Stable", "new": "# Drift"}]}
        with self.assertRaisesRegex(ValueError, "ineligible guide"):
            apply(guides, {}, [review], {BROWSER_GUIDE: 100})
        with self.assertRaisesRegex(ValueError, "keep headings"):
            apply(guides, {}, [{**review, "guide": BROWSER_GUIDE}], {BROWSER_GUIDE: 100})
        with self.assertRaisesRegex(ValueError, "did not cover"):
            apply(guides, {}, [], {BROWSER_GUIDE: 100})


if __name__ == "__main__":
    unittest.main()
