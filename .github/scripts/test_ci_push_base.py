import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest

SCRIPT = Path(__file__).with_name("ci_push_base.py")


def git(repo, *args):
    return subprocess.check_output(["git", "-C", repo, *args], text=True).strip()


class PushBaseTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.repo = self.tmp.name
        git(self.repo, "init", "-q", "-b", "main")
        self.commits = []
        for name in ("a", "b", "c", "d"):
            Path(self.repo, name).write_text(name)
            git(self.repo, "add", name)
            git(self.repo, "-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", name)
            self.commits.append(git(self.repo, "rev-parse", "HEAD"))
        self.runs = []
        self.status = 200
        self.requests = []
        test = self

        class Api(BaseHTTPRequestHandler):
            def do_GET(self):
                test.requests.append((self.path, self.headers["Authorization"]))
                body = json.dumps({"workflow_runs": test.runs}).encode()
                self.send_response(test.status)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Api)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.tmp.cleanup()

    def run_script(self, run_id=40):
        result = subprocess.run(
            [sys.executable, "-I", str(SCRIPT)], cwd=self.repo, capture_output=True, text=True, check=True,
            env=dict(os.environ, GITHUB_API_URL=f"http://127.0.0.1:{self.server.server_address[1]}",
                     GITHUB_REPOSITORY="example/repo", GH_TOKEN="test-token", GITHUB_RUN_ID=str(run_id),
                     GITHUB_WORKFLOW_REF="example/repo/.github/workflows/ci.yml@refs/heads/main"),
        )
        self.assertEqual(result.stdout.count("\n"), 1, result.stdout)
        return result.stdout.removeprefix("base=").strip(), result.stderr

    def run_record(self, run_id, commit, conclusion, status="completed"):
        self.runs.append({"id": run_id, "head_sha": self.commits[commit], "status": status,
                          "conclusion": conclusion})

    def test_the_previous_push_ran(self):
        self.run_record(30, 2, "success")
        self.run_record(20, 1, "success")
        self.assertEqual(self.run_script()[0], self.commits[2])
        self.assertEqual(self.requests, [(
            "/repos/example/repo/actions/workflows/ci.yml/runs?event=push&branch=main&per_page=100",
            "Bearer test-token",
        )])

    def test_a_failed_run_is_selected_again(self):
        self.run_record(10, 0, "success")
        self.run_record(30, 2, "failure")
        base, log = self.run_script()
        self.assertEqual(base, self.commits[0])
        self.assertIn("ended failure; looking further back", log)

    def test_replaced_and_unfinished_runs_widen_the_comparison(self):
        self.run_record(10, 0, "success")
        self.run_record(20, 1, "cancelled")
        self.run_record(25, 2, None, status="in_progress")
        self.run_record(30, 2, "startup_failure")
        self.run_record(50, 3, None, status="queued")
        base, log = self.run_script()
        self.assertEqual(base, self.commits[0])
        self.assertEqual(git(self.repo, "diff", "--name-only", base, "HEAD").split(), ["b", "c", "d"])
        self.assertIn("ended cancelled; looking further back", log)

    def test_a_rerun_compares_with_runs_before_its_own(self):
        self.run_record(10, 0, "success")
        self.run_record(30, 2, "success")
        self.assertEqual(self.run_script(run_id=30)[0], self.commits[0])

    def test_unknown_comparisons_run_every_suite(self):
        for case in ("none", "unrelated", "api"):
            with self.subTest(case=case):
                self.runs = []
                self.status = 200
                if case == "unrelated":
                    self.runs = [{"id": 30, "head_sha": "1" * 40, "status": "completed", "conclusion": "success"}]
                if case == "api":
                    self.run_record(30, 2, "success")
                    self.status = 503
                base, log = self.run_script()
                self.assertEqual(base, "")
                self.assertIn("running every suite", log)


if __name__ == "__main__":
    unittest.main()
