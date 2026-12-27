#!/usr/bin/env python3
import importlib.util
import io
import json
import os
import subprocess
import tempfile
import textwrap
import sys
from pathlib import Path
import unittest
from unittest.mock import patch

sys.dont_write_bytecode = True

spec = importlib.util.spec_from_file_location("release_plan", os.path.join(os.path.dirname(__file__), "release-plan.py"))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class ReleasePlanTests(unittest.TestCase):
    def plan(self, **overrides):
        args = dict(event="workflow_run", ref="refs/heads/main", publish="false", sha="a" * 40,
                    tree="new", latest={"tag_name": "v0.1.0", "draft": False, "prerelease": False},
                    latest_tree="old", tags={"v0.1.0"}, releases={"v0.1.0"},
                    reachable_from_main=True)
        args.update(overrides)
        return module.plan(**args)

    def test_changed_main_publishes_next_patch(self):
        result = self.plan()
        self.assertEqual(result["tag"], "v0.1.1")
        self.assertEqual(result["should_release"], "true")
        self.assertEqual(result["source_sha"], "a" * 40)
        self.assertEqual(result["bundle_ok"], "true")

    def test_changed_main_skips_without_successful_bundle(self):
        result = self.plan(bundle_ok=False)
        self.assertEqual(result["changed"], "true")
        self.assertEqual(result["bundle_ok"], "false")
        self.assertEqual(result["should_release"], "false")

    def test_identical_tree_skips_even_with_green_bundle(self):
        self.assertEqual(self.plan(tree="old", bundle_ok=True)["should_release"], "false")

    def test_tag_push_ignores_missing_bundle(self):
        result = self.plan(event="push", ref="refs/tags/v1.0.0", bundle_ok=False)
        self.assertEqual(result["tag"], "v1.0.0")
        self.assertEqual(result["should_release"], "true")

    def test_superseded_bundle_commit_skips_without_failing(self):
        result = self.plan(superseded=True)
        self.assertEqual((result["changed"], result["superseded"]), ("true", "true"))
        self.assertEqual(result["should_release"], "false")

    def test_schedule_is_no_longer_a_release_event(self):
        with self.assertRaisesRegex(ValueError, "Unsupported release event"):
            self.plan(event="schedule")

    def test_workflow_run_plans_the_bundle_commit_not_the_tip(self):
        replies = [
            {"tag_name": "v0.1.0", "draft": False, "prerelease": False},
            {"commit": {"tree": {"sha": "old"}}},
            {"commit": {"tree": {"sha": "new"}}},
            {"workflow_runs": [{"head_sha": "b" * 40, "conclusion": "success", "event": "push"}]},
            [{"name": "v0.1.0"}], [{"tag_name": "v0.1.0"}],
            # Read only by the tip that would release: its workflows and main's.
            [{"name": "workflows", "type": "dir", "sha": "w1"}], [{"name": "workflows", "type": "dir", "sha": "w1"}],
        ]
        for tip, superseded in (("b" * 40, "false"), ("a" * 40, "true")):
            with self.subTest(tip=tip), tempfile.TemporaryDirectory() as tmp:
                output = Path(tmp) / "output"
                env = {"GITHUB_ACTIONS": "true", "GITHUB_REPOSITORY": "example/repo", "GITHUB_SHA": tip,
                       "RELEASE_SOURCE_SHA": "b" * 40, "GITHUB_EVENT_NAME": "workflow_run",
                       "GITHUB_REF": "refs/heads/main", "GITHUB_OUTPUT": str(output)}
                with patch.dict(os.environ, env, clear=True), \
                        patch.object(module, "api", side_effect=list(replies)) as api, \
                        patch("sys.stdout", new_callable=io.StringIO):
                    module.main()
                paths = [c.args[0] for c in api.call_args_list]
                self.assertIn("repos/example/repo/commits/" + "b" * 40, paths)
                self.assertIn("head_sha=" + "b" * 40, paths[3])
                text = output.read_text()
                self.assertIn("source_sha=" + "b" * 40, text)
                self.assertIn(f"superseded={superseded}", text)
                self.assertIn("should_release=" + ("true" if superseded == "false" else "false"), text)

    def test_publish_recheck_skips_once_main_changes_its_workflow_files(self):
        # Run 221: main gained a ci.yml edit while publish waited on
        # the environment timer, and GitHub answered the release with HTTP 403.
        def recheck(event, source_workflows, main_workflows):
            replies = [
                {"tag_name": "v0.1.0", "draft": False, "prerelease": False},
                {"commit": {"tree": {"sha": "old"}}},
                {"commit": {"tree": {"sha": "new"}}},
                {"workflow_runs": [{"head_sha": "b" * 40, "conclusion": "success", "event": "push"}]},
                [{"name": "v0.1.0"}], [{"tag_name": "v0.1.0"}],
                source_workflows, main_workflows,
            ]
            env = {"GITHUB_ACTIONS": "true", "GITHUB_REPOSITORY": "example/repo", "GITHUB_SHA": "b" * 40,
                   "RELEASE_SOURCE_SHA": "b" * 40, "GITHUB_EVENT_NAME": event, "PUBLISH": "true",
                   "GITHUB_REF": "refs/heads/main"}
            with patch.dict(os.environ, env, clear=True), \
                    patch.object(module, "api", side_effect=replies) as api, \
                    patch("sys.stdout", new_callable=io.StringIO) as out, \
                    patch("sys.stderr", new_callable=io.StringIO) as err:
                module.main()
            result = json.loads(out.getvalue())
            # The log line says why, and only when the skip happens.
            self.assertEqual("workflow files" in err.getvalue(), result["superseded"] == "true")
            return result, [c.args[0] for c in api.call_args_list]

        def listing(sha):
            return [{"name": "dependabot.yml", "type": "file", "sha": "f"}, {"name": "workflows", "type": "dir", "sha": sha}]

        for event in ("workflow_run", "workflow_dispatch"):
            with self.subTest(event=event):
                result, paths = recheck(event, listing("w1"), listing("w2"))
                self.assertEqual((result["superseded"], result["should_release"]), ("true", "false"))
                self.assertEqual(paths[-2:], ["repos/example/repo/contents/.github?ref=" + "b" * 40,
                                              "repos/example/repo/contents/.github?ref=main"])
                result, _ = recheck(event, listing("w1"), listing("w1"))
                self.assertEqual((result["superseded"], result["should_release"]), ("false", "true"))
        # A workflows directory only one side has is a difference too.
        self.assertEqual(recheck("workflow_run", listing("w1"), [])[0]["should_release"], "false")

    def test_publish_step_handles_a_tag_that_moved_during_the_build(self):
        workflow = Path(__file__).resolve().parents[1] / ".github/workflows/release.yml"
        step = workflow.read_text().split("- name: Require the original plan\n", 1)[1]
        block = step.split("        run: |\n", 1)[1].split("\n      - ", 1)[0]
        script = textwrap.dedent(block)

        def run(original, current, ready, superseded, gh_exit=0):
            with tempfile.TemporaryDirectory() as tmp:
                output, calls, gh = Path(tmp) / "output", Path(tmp) / "calls", Path(tmp) / "gh"
                output.touch()
                calls.touch()
                gh.write_text(f'#!/bin/sh\necho "$*" >> "{calls}"\nexit {gh_exit}\n')
                gh.chmod(0o755)
                env = {"PATH": tmp + os.pathsep + os.environ["PATH"], "GITHUB_OUTPUT": str(output),
                       "GITHUB_REPOSITORY": "example/repo", "ORIGINAL_TAG": original,
                       "CURRENT_TAG": current, "READY": ready, "SUPERSEDED": superseded}
                done = subprocess.run(["bash", "-c", script], env=env, capture_output=True, text=True)
                return done.returncode, done.stdout, output.read_text(), calls.read_text().splitlines()

        dispatch = ["workflow run release.yml --repo example/repo --ref main -f publish=true"]
        # Run 52129346325: superseded, and an earlier run had taken its tag.
        code, out, output, calls = run("v0.1.133", "v0.1.134", "false", "true")
        self.assertEqual((code, output, calls), (0, "", []))
        self.assertIn("::notice title=Release superseded::", out)
        # Run 52076134684: not superseded, so only a new plan can release main.
        code, out, output, calls = run("v0.1.132", "v0.1.133", "true", "false")
        self.assertEqual((code, output, calls), (0, "", dispatch))
        self.assertIn("::notice title=Release re-dispatched::", out)
        # A refused dispatch must not look like a release was arranged.
        code, out, output, _ = run("v0.1.132", "v0.1.133", "true", "false", gh_exit=1)
        self.assertEqual((code, output), (1, ""))
        self.assertNotIn("::notice", out)
        self.assertEqual(run("v0.1.1", "v0.1.1", "true", "false")[2:], ("publish=true\n", []))
        self.assertEqual(run("v0.1.1", "v0.1.1", "false", "false"), (1, "", "", []))
        publish = workflow.read_text().split("\n  publish:\n", 1)[1].split("    steps:\n", 1)[0]
        self.assertIn("      actions: write", publish)

    def test_workflows_listing_fails_closed_on_an_unexpected_shape(self):
        self.assertEqual(module.workflows_tree([{"name": "workflows", "type": "dir", "sha": "w1"}]), "w1")
        self.assertIsNone(module.workflows_tree([{"name": "workflows", "type": "file", "sha": "w1"}]))
        for bad in ({"name": "workflows"}, None, [{"name": "workflows", "type": "dir"}],
                    [{"name": "workflows", "type": "dir", "sha": ""}], ["workflows"]):
            with self.subTest(listing=bad), self.assertRaises(ValueError):
                module.workflows_tree(bad)

    def test_identical_tree_skips_even_with_different_commit(self):
        self.assertEqual(self.plan(tree="old")["should_release"], "false")

    def test_preview_on_feature_branch_never_publishes(self):
        self.assertEqual(self.plan(event="workflow_dispatch", ref="refs/heads/codex/test")["should_release"], "false")

    def test_manual_main_publish(self):
        self.assertEqual(self.plan(event="workflow_dispatch", publish="true")["should_release"], "true")

    def test_off_main_publication_refused(self):
        for event in ("workflow_run", "workflow_dispatch"):
            with self.subTest(event=event), self.assertRaises(ValueError):
                self.plan(event=event, publish="true", ref="refs/heads/codex/test")

    def test_existing_tag_and_draft_collisions_refused(self):
        for args in ({"tags": {"v0.1.1"}}, {"releases": {"v0.1.1"}}):
            with self.subTest(args=args), self.assertRaises(ValueError):
                self.plan(**args)

    def test_explicit_new_stable_tag(self):
        self.assertEqual(self.plan(event="push", ref="refs/tags/v1.0.0")["tag"], "v1.0.0")

    def test_tag_off_main_refused(self):
        for reachable in (False, None, "true"):
            with self.subTest(reachable=reachable), self.assertRaisesRegex(ValueError, "reachable from main"):
                self.plan(event="push", ref="refs/tags/v1.0.0", reachable_from_main=reachable)

    def test_compare_status_decides_ancestry(self):
        self.assertTrue(module.on_main({"status": "identical"}))
        self.assertTrue(module.on_main({"status": "behind"}))
        for bad in ({"status": "ahead"}, {"status": "diverged"}, {}, [], {"status": None}):
            with self.subTest(compare=bad):
                if isinstance(bad, dict) and isinstance(bad.get("status"), str):
                    self.assertFalse(module.on_main(bad))
                else:
                    with self.assertRaises(ValueError):
                        module.on_main(bad)

    def test_tag_push_from_unmerged_branch_refused_before_outputs(self):
        replies = [
            {"tag_name": "v0.1.0", "draft": False, "prerelease": False},
            {"commit": {"tree": {"sha": "old"}}},
            {"commit": {"tree": {"sha": "new"}}},
            {"sha": "a" * 40},
            {"status": "ahead"},
            [{"name": "v0.1.0"}], [{"tag_name": "v0.1.0"}],
        ]
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "output"
            env = {"GITHUB_REPOSITORY": "example/repo", "GITHUB_SHA": "a" * 40,
                   "GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/tags/v0.2.0",
                   "GITHUB_OUTPUT": str(output)}
            with patch.dict(os.environ, env, clear=True), patch.object(module, "api", side_effect=replies) as api:
                with self.assertRaisesRegex(ValueError, "reachable from main"):
                    module.main()
            self.assertIn("repos/example/repo/compare/main..." + "a" * 40, [c.args[0] for c in api.call_args_list])
            self.assertFalse(output.exists())

    def test_published_tag_cannot_be_reuploaded(self):
        # A newer tag whose release (or draft) already exists.
        with self.assertRaisesRegex(ValueError, "Release already exists"):
            self.plan(event="push", ref="refs/tags/v0.2.0", releases={"v0.1.0", "v0.2.0"})

    def test_tag_not_newer_than_latest_refused(self):
        for ref in ("refs/tags/v0.0.9", "refs/tags/v0.1.0"):
            with self.subTest(ref=ref), self.assertRaisesRegex(ValueError, "newer than the latest"):
                self.plan(event="push", ref=ref)

    def test_invalid_inputs_refused(self):
        for args in ({"sha": "main"}, {"event": "pull_request"},
                     {"event": "push", "ref": "refs/heads/main"},
                     {"event": "push", "ref": "refs/tags/v1.0.0-rc.1"},
                     {"latest": {"tag_name": "v0.1.0\ninjected=true", "draft": False, "prerelease": False}}):
            with self.subTest(args=args), self.assertRaises(ValueError):
                self.plan(**args)

    def test_main_writes_preview_outputs_from_api(self):
        replies = [
            {"tag_name": "v0.1.0", "draft": False, "prerelease": False},
            {"commit": {"tree": {"sha": "old"}}},
            {"commit": {"tree": {"sha": "new"}}},
            {"workflow_runs": [{"head_sha": "a" * 40, "conclusion": "success", "event": "push"}]},
            [{"name": "v0.1.0"}], [{"tag_name": "v0.1.0"}],
        ]
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "output"
            env = {"GITHUB_REPOSITORY": "example/repo", "GITHUB_SHA": "a" * 40,
                   "GITHUB_EVENT_NAME": "workflow_dispatch", "GITHUB_REF": "refs/heads/codex/test",
                   "PUBLISH": "false", "GITHUB_OUTPUT": str(output)}
            with patch.dict(os.environ, env, clear=True), patch.object(module, "api", side_effect=replies):
                module.main()
            self.assertIn("changed=true", output.read_text())
            self.assertIn("should_release=false", output.read_text())

    def test_local_run_previews_main_without_actions_environment(self):
        replies = [
            {"sha": "c" * 40},
            {"tag_name": "v0.1.0", "draft": False, "prerelease": False},
            {"commit": {"tree": {"sha": "old"}}},
            {"commit": {"tree": {"sha": "new"}}},
            {"workflow_runs": [{"head_sha": "c" * 40, "conclusion": "success", "event": "push"}]},
            [{"name": "v0.1.0"}], [{"tag_name": "v0.1.0"}],
        ]
        with patch.dict(os.environ, {}, clear=True), patch.object(module, "api", side_effect=replies) as api, \
                patch("sys.stdout", new_callable=io.StringIO) as out, patch("sys.stderr", new_callable=io.StringIO):
            module.main()
        self.assertEqual(api.call_args_list[0].args[0], "repos/cgfixit/CG-agent-harness/commits/main")
        result = json.loads(out.getvalue())
        self.assertEqual((result["tag"], result["source_sha"]), ("v0.1.1", "c" * 40))
        self.assertEqual(result["should_release"], "false")

    def test_actions_run_missing_environment_fails_closed(self):
        for missing in ("GITHUB_REPOSITORY", "GITHUB_SHA", "GITHUB_EVENT_NAME", "GITHUB_REF", "RELEASE_SOURCE_SHA"):
            env = {"GITHUB_ACTIONS": "true", "GITHUB_REPOSITORY": "example/repo", "GITHUB_SHA": "a" * 40,
                   "RELEASE_SOURCE_SHA": "a" * 40, "GITHUB_EVENT_NAME": "workflow_run",
                   "GITHUB_REF": "refs/heads/main"}
            del env[missing]
            replies = [{"tag_name": "v0.1.0", "draft": False, "prerelease": False},
                       {"commit": {"tree": {"sha": "old"}}}, {"commit": {"tree": {"sha": "new"}}},
                       {"workflow_runs": []}]
            with self.subTest(missing=missing), patch.dict(os.environ, env, clear=True), \
                    patch.object(module, "api", side_effect=replies), \
                    self.assertRaisesRegex(SystemExit, f"{missing} is not set"):
                module.main()

    def test_tag_move_refused_before_outputs(self):
        replies = [
            {"tag_name": "v0.1.0"},
            {"commit": {"tree": {"sha": "old"}}},
            {"commit": {"tree": {"sha": "new"}}},
            {"sha": "b" * 40},
        ]
        env = {"GITHUB_REPOSITORY": "example/repo", "GITHUB_SHA": "a" * 40,
               "GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/tags/v0.2.0"}
        with patch.dict(os.environ, env, clear=True), patch.object(module, "api", side_effect=replies):
            with self.assertRaisesRegex(ValueError, "Tag moved"):
                module.main()

    def test_main_skips_when_bundle_runs_are_empty(self):
        replies = [
            {"tag_name": "v0.1.0", "draft": False, "prerelease": False},
            {"commit": {"tree": {"sha": "old"}}},
            {"commit": {"tree": {"sha": "new"}}},
            {"workflow_runs": []},
            [{"name": "v0.1.0"}], [{"tag_name": "v0.1.0"}],
        ]
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "output"
            env = {"GITHUB_REPOSITORY": "example/repo", "GITHUB_SHA": "a" * 40,
                   "GITHUB_EVENT_NAME": "workflow_run", "GITHUB_REF": "refs/heads/main",
                   "GITHUB_OUTPUT": str(output)}
            with patch.dict(os.environ, env, clear=True), patch.object(module, "api", side_effect=replies):
                module.main()
            text = output.read_text()
            self.assertIn("changed=true", text)
            self.assertIn("bundle_ok=false", text)
            self.assertIn("should_release=false", text)

    def test_bundle_payload_must_be_a_runs_list(self):
        with self.assertRaises(ValueError):
            module.bundle_succeeded([], "a" * 40)

    def test_only_push_or_dispatch_bundle_runs_count(self):
        def runs(**overrides):
            run = {"head_sha": "a" * 40, "conclusion": "success", "event": "push"}
            run.update(overrides)
            return {"workflow_runs": [run]}
        self.assertTrue(module.bundle_succeeded(runs(), "a" * 40))
        self.assertTrue(module.bundle_succeeded(runs(event="workflow_dispatch"), "a" * 40))
        # A docs-only pull_request run skips every job but still reports success.
        for bad in ({"event": "pull_request"}, {"event": None}, {"conclusion": "failure"},
                    {"head_sha": "b" * 40}):
            with self.subTest(run=bad):
                self.assertFalse(module.bundle_succeeded(runs(**bad), "a" * 40))

    def test_api_errors_are_not_unchanged_success(self):
        with patch.object(module.subprocess, "check_output", side_effect=subprocess.CalledProcessError(1, "gh")):
            with self.assertRaises(subprocess.CalledProcessError):
                module.api("repos/example/repo/releases/latest")
        with patch.object(module.subprocess, "check_output", return_value="not JSON"):
            with self.assertRaises(ValueError):
                module.api("repos/example/repo/releases/latest")


if __name__ == "__main__":
    unittest.main()
