"""Read a real three-dot diff, keeping the proposed tree out of the checkout."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from unittest.mock import patch

import run
from source import StaleRevision, prepare_source
from test_review import Service, command
from test_verdict import finding, sample_result


class GitReview(unittest.TestCase):
    def test_delivery_is_serialized_and_requires_a_current_checkout(self):
        workflow = (Path(__file__).resolve().parents[1] / "workflows/struct-review.yml").read_text()
        feedback = workflow.split("\n  feedback:\n", 1)[1].split("\n  finish:\n", 1)[0]
        self.assertIn("group: struct-review-feedback-${{ github.event.issue.number }}\n", feedback)
        self.assertIn("cancel-in-progress: false", feedback)
        self.assertEqual(feedback.count("if: steps.source.outputs.current == 'true'"), 4)

    def test_large_divergent_review(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            root = directory / "repo"
            root.mkdir()

            def git(*args):
                return subprocess.check_output(
                    ["git", "-c", "user.name=Test", "-c", "user.email=test@example.org",
                     "-c", "commit.gpgSign=false", *args], cwd=root
                )

            git("init", "-q", "-b", "main")
            page = root / "engineering/product/task.md"
            page.parent.mkdir(parents=True)
            page.write_text("---\ncovers:\n  - src/*\n---\n# Task\nA prior guarantee.\n")
            git("add", ".")
            git("commit", "-qm", "base")
            git("switch", "-qc", "proposal")
            page.unlink()
            (root / "src").mkdir()
            path = "src/large file.txt"
            (root / path).write_text("contents\n" * 50000 + "last line\n")
            git("add", "-A")
            git("commit", "-qm", "proposal")
            git("update-ref", "refs/remotes/pr/head", "HEAD")
            head = git("rev-parse", "HEAD").decode().strip()
            git("switch", "-q", "main")
            (root / "unrelated").write_text("base only")
            git("add", ".")
            git("commit", "-qm", "unrelated")
            base = git("rev-parse", "HEAD").decode().strip()

            def bind(left, right):
                (directory / "pr.json").write_text(json.dumps({"base_sha": left, "head_sha": right}))
                prepare_source(root, directory)

            for left, right in ((head, head), (base, base)):
                with self.assertRaises(StaleRevision):
                    bind(left, right)
            bind(base, head)
            mapping = json.loads((directory / "mapping.json").read_text())
            self.assertEqual(mapping[path], ["engineering/product/task.md"])
            self.assertNotIn("unrelated", mapping)
            prompt = (directory / "review-prompt.md").read_text()
            self.assertIn(f"{base}...{head}", prompt)
            self.assertNotIn("last line", prompt)
            diff = git("diff", "--no-ext-diff", "--no-textconv", f"{base}...{head}", "--")
            self.assertGreater(len(diff), 320_000)
            self.assertIn(b"+last line", diff)
            self.assertNotIn(b"base only", diff)
            self.assertTrue(page.is_file())
            self.assertFalse((root / path).exists())
            self.assertFalse(git("status", "--porcelain"))

            # Exercise all workflow stages with real Git objects and synthetic
            # provider output. Only the delivery stage may request GitHub hunks.
            api = Service()
            api.base = api.main = base
            api.pr["base"]["sha"] = base
            api.pr["head"]["sha"] = head
            api.pr["changed_files"] = 2
            api.rows.pop("pulls/3/files")
            event = directory / "event.json"
            event.write_text(json.dumps(command(head=head)))
            output = directory / "out"
            env = dict(STRUCT_REVIEW_MODE="feedback", GITHUB_EVENT_NAME="issue_comment",
                       GITHUB_RUN_ATTEMPT="1", APP_SLUG="example", ISSUED_APP_SLUG="example",
                       GITHUB_EVENT_PATH=str(event), GITHUB_SHA=base, GITHUB_RUN_ID="100",
                       RUNNER_TEMP=temp, GITHUB_OUTPUT=str(output), REVIEW_HEAD=head)
            with patch.dict(os.environ, env, clear=True), patch("run.GitHub", return_value=api), \
                    patch("transport.request") as send:
                os.environ["REVIEW_HEAD"] = base
                with self.assertRaises(run.Skip):
                    run.main("collect")
                os.environ["REVIEW_HEAD"] = head
                run.main("collect")
                prepare_source(root, directory)
                result = sample_result(base, head)
                result["findings"] = [dict(finding("INFO", path), start_line=50001, line=50001)]
                result["decisions"] = [dict(
                    key="include-end", kind="product", title="Include the last line",
                    before="Skip the last line", after="Include the last line",
                    confirmation_comment_id=0, confirmation_quote="", path=path, line=50000,
                )]
                result["requirements"][0].update(change="changed", decision_key="include-end")
                (directory / "codex-output.json").write_text(json.dumps(result))
                run.main("validate")
                send.assert_not_called()
                api.rows["pulls/3/files"] = [
                    dict(filename=path, status="added", additions=50001, deletions=0,
                         patch="@@ -0,0 +1,50001 @@\n" + "+contents\n" * 50000 + "+last line"),
                    dict(filename="engineering/product/task.md", status="removed",
                         additions=0, deletions=6, patch=None),
                ]
                send.return_value = dict(id=30, state="COMMENTED", commit_id=head)
                os.environ["REVIEW_TOKEN"] = "synthetic"
                original = api.pr["body"]
                api.pr["body"] = "Changed after validation"
                with self.assertRaises(run.Skip):
                    run.main("deliver")
                api.pr["body"] = original
                api.pr["head"]["sha"] = base
                with self.assertRaises(run.Skip):
                    run.main("deliver")
                api.pr["head"]["sha"] = head
                send.assert_not_called()
                run.main("deliver")
                send.assert_called_once()
                fields = send.call_args.args[-1]
                self.assertEqual((fields["event"], fields["commit_id"]), ("COMMENT", head))
                self.assertEqual(fields["comments"][0]["line"], 50001)
                self.assertIn("INFO", fields["comments"][0]["body"])
                self.assertIn("I confirm P1.", fields["comments"][1]["body"])
                self.assertIn("| Requirement |", fields["body"])
                self.assertIn("<details>", fields["body"])
                self.assertIn("review_state=COMMENTED", output.read_text())
