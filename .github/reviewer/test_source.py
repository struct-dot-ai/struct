"""Read a real three-dot diff, keeping the proposed tree out of the checkout."""

import json
from pathlib import Path
import subprocess
import tempfile
import unittest

from source import prepare_source


class GitReview(unittest.TestCase):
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
                with self.assertRaises(ValueError):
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
