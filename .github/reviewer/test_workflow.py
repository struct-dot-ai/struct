"""Rehearse review job handoffs with local Git objects and no network access."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import run
import status
from source import prepare_source
from test_review import Service, command
from test_verdict import file, sample_result


GUIDE = "docs/self-hosting/backups-and-upgrades.md"
SMOKE = "image/tests/smoke.sh"
LOCK = "crates/struct-telemetry/src/lock.rs"
PYTHON_GUIDE = "docs/observability/instrumentation/python.mdx"
POLLER = "sdks/python/src/struct_sdk/_observations/poller.py"
SITE = "docs/help/faq.mdx"
RULES = "engineering/product/python-observations.md"


class Workflow(unittest.TestCase):
    def test_request_lifecycle(self):
        workflow = (Path(__file__).resolve().parents[1] / "workflows/struct-review.yml").read_text()
        begin, rest = workflow.split("\n  progress:\n")
        progress, rest = rest.split("\n  feedback:\n")
        feedback, finish = rest.split("\n  finish:\n")
        for job in (progress, feedback):
            self.assertIn("needs: begin\n", job)
            self.assertIn("needs.begin.outputs.target", job)
        self.assertIn("needs: [begin, progress, feedback]", finish)
        for ref in ("begin.outputs.target", "begin.outputs.reaction", "progress.outputs.check",
                    "feedback.outputs.skip_code", "feedback.outputs.review_state"):
            self.assertIn("needs." + ref, finish)
        # PR reactions and labels failed with an issues-only write token.
        for job in (begin, finish):
            self.assertIn("      pull-requests: write", job)
            self.assertIn("      issues: write", job)
        self.assertNotIn("pull-requests: write", progress)
        self.assertNotIn("issues: write", progress)
        for job in (begin, progress, finish):
            self.assertNotIn("contents: write", job)
            self.assertIn("persist-credentials: false", job)
            self.assertIn("ref: ${{ github.sha }}", job)
            self.assertNotIn("secrets.", job)
            self.assertNotIn("environment: struct-review", job)
        # The analysis job inherits read-only workflow permissions. Only
        # delivery mints a separate narrowly scoped App token after validation.
        self.assertNotIn(": write", begin.split("jobs:", 1)[0])
        self.assertNotIn("permissions:", feedback)
        self.assertLess(feedback.index("run.py validate"), feedback.index("permission-pull-requests: write"))
        self.assertIn("environment: struct-review", feedback)

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            def git(*args):
                return subprocess.check_output(
                    ["git", "-c", "user.name=Test", "-c", "user.email=test@users.noreply.github.com",
                     "-c", "commit.gpgSign=false", *args], cwd=root, text=True,
                ).strip()

            git("init", "-q", "-b", "main")
            git("commit", "--allow-empty", "-qm", "event")
            event_sha = git("rev-parse", "HEAD")
            git("switch", "-qc", "proposal")
            path = root / "cli/test.ts"
            path.parent.mkdir()
            path.write_text("new\n")
            git("add", "cli")
            git("commit", "-qm", "proposal")
            head = git("rev-parse", "HEAD")
            git("update-ref", "refs/remotes/pr/head", head)
            git("switch", "-q", "main")
            git("commit", "--allow-empty", "-qm", "queued advance")
            base = git("rev-parse", "HEAD")
            for case in ("fresh", "push", "lost-check", "cancel", "unrelated-cached",
                         "unrelated-refreshed", "overlap", "rewrite", "incomplete"):
                with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                    self.rehearse(Path(tmp), root, event_sha, base, head, case)

            # The guide depends on both the smoke test and the lock implementation.
            # Check a second pair whose only shared consumer is a trusted
            # engineering page. A site-only edit must remain independent.
            for reviewed, changed in (
                (GUIDE, SMOKE), (SMOKE, GUIDE), (GUIDE, LOCK), (LOCK, GUIDE),
                (PYTHON_GUIDE, POLLER), (POLLER, PYTHON_GUIDE), (POLLER, SITE), (SITE, POLLER),
                (RULES, POLLER), (POLLER, RULES),
            ):
                git("switch", "--detach", "-q", event_sha)
                path = root / reviewed
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("---\ncovers:\n  - sdks/python/**\n---\n" if reviewed == RULES else "new\n")
                git("add", reviewed)
                git("commit", "-qm", "proposal")
                head = git("rev-parse", "HEAD")
                git("update-ref", "refs/remotes/pr/head", head)
                git("switch", "--detach", "-q", base)
                other = root / changed
                other.parent.mkdir(parents=True, exist_ok=True)
                other.write_text("changed recovery command\n")
                git("add", changed)
                git("commit", "-qm", "updated commands")
                advance = git("rev-parse", "HEAD")
                self.assertEqual(git("merge-base", advance, head), git("merge-base", base, head))
                git("switch", "--detach", "-q", base)
                pair = "site" if SITE in (reviewed, changed) else "related"
                for case in (pair + "-cached", pair + "-refreshed"):
                    with self.subTest(case=case, path=reviewed), tempfile.TemporaryDirectory() as tmp:
                        self.rehearse(Path(tmp), root, event_sha, base, head, case, reviewed, changed, advance)

    def rehearse(self, tmp, root, event_sha, base, head, case,
                 reviewed="cli/test.ts", changed=None, advance=None):
        api = Service()
        api.base = api.main = base
        api.pr["base"]["sha"] = base
        api.pr["head"]["sha"] = head
        api.rows["pulls/3/files"] = [dict(file(reviewed), status="added", deletions=0,
                                         patch="@@ -0,0 +1 @@\n+new")]
        event = command()
        event["comment"]["body"] = "/review"
        (tmp / "event").write_text(json.dumps(event))
        output = tmp / "outputs"
        env = dict(GITHUB_EVENT_NAME="issue_comment", GITHUB_SHA=event_sha,
                   GITHUB_EVENT_PATH=str(tmp / "event"), GITHUB_OUTPUT=str(output),
                   GITHUB_RUN_ATTEMPT="1", GITHUB_RUN_ID="100", RUNNER_TEMP=str(tmp),
                   GH_TOKEN="fixture")
        calls = []

        def record(method, path, **data):
            calls.append((method, path, data))
            if method == "GET":
                self.assertIn(f"commits/{head}/check-runs", path)
                return {"check_runs": [
                    dict(app={"id": 15368}, name="PR Review", head_sha=head, id=i,
                         details_url=f"https://github.com/struct-dot-ai/struct/actions/runs/{i}")
                    for i in (99, 100)
                ]}
            return {"id": 100 if path == "check-runs" else 71}

        def stage(entry, name, **values):
            output.write_text("")
            with patch.dict(os.environ, {**env, **values}, clear=True):
                entry(name)
            return dict(line.split("=", 1) for line in output.read_text().splitlines())

        with patch("status.GitHub", return_value=api), patch("status.change", side_effect=record), \
                patch("run.GitHub", return_value=api), patch("transport.request") as publish:
            start = stage(status.main, "begin")
            self.assertEqual(start, {"target": head, "reaction": "71"})
            self.assertEqual(calls[0][2], {"content": "eyes"})
            check = stage(status.main, "progress", TARGET=start["target"])
            self.assertEqual(calls[1][2]["head_sha"], head)
            if case == "lost-check":
                check.clear()
            if case in ("push", "lost-check"):
                api.pr["head"]["sha"] = "f" * 40
            outcome = {}
            if case != "cancel":
                settings = dict(STRUCT_REVIEW_MODE="feedback", APP_SLUG="example", REVIEW_BASE=base)
                outcome = stage(run.entrypoint, "collect", REVIEW_HEAD=start["target"], **settings)
                if outcome.get("eligible"):
                    prepare_source(root, tmp)
                    self.assertEqual(json.loads((tmp / "pr.json").read_text())["base_sha"], base)
                    (tmp / "codex-output.json").write_text(json.dumps(sample_result(base, head)))
                    stage(run.entrypoint, "validate", **settings)
                    if case != "fresh":
                        api.main = advance or "e" * 40
                        if case.endswith("-refreshed"):
                            api.pr["base"]["sha"] = api.main
                        for sha in (base, api.main):
                            api.bases[f"compare/{sha}...{head}?per_page=1"] = event_sha
                        delta = changed or ("cli/other.ts" if case == "overlap" else "web/app.ts")
                        api.deltas[f"compare/{base}...{api.main}?per_page=1"] = dict(
                            status="diverged" if case == "rewrite" else "ahead",
                            merge_base_commit={"sha": base},
                            files=[] if case == "incomplete" else [dict(file(delta), status="added" if changed else "modified")],
                        )
                    publish.return_value = dict(id=8, commit_id=head, state="COMMENTED")
                    outcome = stage(run.entrypoint, "deliver", REVIEW_TOKEN="fixture",
                                    ISSUED_APP_SLUG="example", **settings)
            stage(status.main, "finish", TARGET=start["target"], COMMENT_ID="80",
                  CHECK_ID=check.get("check", ""), REACTION_ID=start["reaction"],
                  BEGIN_RESULT="success", JOB_RESULT="cancelled" if case == "cancel" else "success",
                  REVIEW_STATE=outcome.get("review_state", ""), SKIP_CODE=outcome.get("skip_code", ""))
            delivered = case == "fresh" or case.startswith(("unrelated-", "site-"))
            self.assertIn(("DELETE", "issues/comments/80/reactions/71", {}), calls)
            self.assertEqual([p for m, p, _ in calls if m == "PATCH"], ["check-runs/100"])
            self.assertEqual([v["conclusion"] for m, _, v in calls if m == "PATCH"],
                             ["success" if delivered else "cancelled"])
            if delivered:
                publish.assert_called_once()
                fields = publish.call_args.args[-1]
                self.assertEqual((fields["commit_id"], fields["event"]), (head, "COMMENT"))
                self.assertIn(base, fields["body"])
                self.assertEqual(calls[-1][2], {"content": "+1"})
            else:
                publish.assert_not_called()
                self.assertEqual(calls[-1][:2], ("POST", "issues/3/comments"))
                reason = "cancelled" if case == "cancel" else "head" if case in ("push", "lost-check") else "base"
                for expected in (status.REASONS[reason], "#issuecomment-80", "actions/runs/100"):
                    self.assertIn(expected, calls[-1][2]["body"])
            print(f"Review rehearsal {case} {reviewed} vs {changed} delivered={delivered} check=100 eyes=cleared")
