import json
import os
import re
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest

SCRIPT = Path(__file__).with_name("ci_push_base.py")
ALL = ("cli", "docs", "licenses", "native", "parity", "rust", "sdk", "stores", "web")


def git(repo, *args):
    return subprocess.check_output(["git", "-C", repo, *args], text=True).strip()


class ApiCase(unittest.TestCase):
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


class PushBaseTests(ApiCase):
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


def step_script(workflow, name):
    """The run block of the named step, as the runner receives it."""
    lines = workflow.read_text().splitlines()
    start = next(index for index, line in enumerate(lines) if line.strip() == f"- name: {name}")
    run = next(index for index in range(start, len(lines)) if lines[index].strip() == "run: |")
    indent = len(lines[run]) - len(lines[run].lstrip()) + 2
    body = []
    for line in lines[run + 1:]:
        if line.strip() and len(line) - len(line.lstrip()) < indent:
            break
        body.append(line[indent:])
    return "\n".join(body) + "\n"


class CliGuardTests(ApiCase):
    """A replaced or failed main run must not hide a removal from the next run's CLI guard."""

    GUARD = step_script(SCRIPT.parents[1] / "workflows/ci.yml", "Detect the CLI and reject removal of required build inputs")

    def commit(self, message, write=(), remove=()):
        for path in write:
            Path(self.repo, path).parent.mkdir(parents=True, exist_ok=True)
            Path(self.repo, path).write_text(message)
        if remove:
            git(self.repo, "rm", "-rq", *remove)
        git(self.repo, "add", "-A")
        git(self.repo, "-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", message)
        self.commits.append(git(self.repo, "rev-parse", "HEAD"))

    def guard(self, base):
        output = Path(self.repo, ".output")
        output.write_text("")
        result = subprocess.run(["bash", "-e", "-c", self.GUARD], cwd=self.repo, capture_output=True, text=True,
                                env=dict(os.environ, BASE=base, GITHUB_OUTPUT=str(output)))
        return result.returncode, output.read_text()

    def selection(self, base):
        result = subprocess.run(
            [sys.executable, "-I", str(SCRIPT.with_name("ci_scope.py"))], cwd=self.repo, check=True,
            capture_output=True, text=True, env=dict(os.environ, GITHUB_EVENT_NAME="push", BASE=base),
        )
        return {line.split("=")[0] for line in result.stdout.split() if line.endswith("=true")}

    def test_the_guard_compares_with_the_selection_base(self):
        workflow = (SCRIPT.parents[1] / "workflows/ci.yml").read_text()
        self.assertIn("      base: ${{ github.event.pull_request.base.sha || github.event.merge_group.base_sha"
                      " || steps.push.outputs.base }}\n", workflow)
        self.assertIn("          BASE: ${{ needs.scope.outputs.base }}\n        run: |\n          set -euo pipefail\n"
                      '          if [[ -d cli || -z "$BASE" ]]', workflow)
        self.assertNotIn("github.event.before", workflow)

    def test_a_removal_in_a_replaced_or_failed_run_still_fails_the_next_run(self):
        cli = ["cli/package.json", "cli/package-lock.json", "contracts/cli/cloud.json", "contracts/cli/core.json"]
        for outcome in ("cancelled", "failure"):
            with self.subTest(outcome=outcome):
                self.commits = []
                git(self.repo, "rm", "-rq", "--ignore-unmatch", ".")
                self.commit("A", write=[*cli, "engineering/cli.md"])
                self.commit("B", write=["engineering/cli.md"], remove=["cli"])
                self.commit("C", write=["engineering/other.md"])
                self.runs = []
                self.run_record(10, 0, "success")
                self.run_record(20, 1, outcome)
                base = self.run_script(run_id=30)[0]
                self.assertEqual(base, self.commits[0])
                self.assertIn("cli", self.selection(base))
                code, output = self.guard(base)
                self.assertNotEqual(code, 0)
                self.assertEqual(output, "")
                # Comparing with the previous push alone would see no CLI to require and pass.
                self.assertEqual(self.guard(self.commits[1]), (0, ""))
                self.assertNotIn("cli", self.selection(self.commits[1]))

    def test_without_a_base_the_cli_is_required(self):
        self.assertNotEqual(self.guard("")[0], 0)
        for path in ("cli/package.json", "cli/package-lock.json", "contracts/cli/cloud.json", "contracts/cli/core.json"):
            Path(self.repo, path).parent.mkdir(parents=True, exist_ok=True)
            Path(self.repo, path).write_text("{}")
        self.assertEqual(self.guard(""), (0, "enabled=true\n"))


def concurrency(event, attempt, run_id, pr=None):
    """Evaluate ci.yml's concurrency group and cancel-in-progress for one run.

    GitHub's && and || return one of their operands, left to right; the expression only
    uses comparisons, string literals, format() and these context values.
    """
    workflow = (SCRIPT.parents[1] / "workflows/ci.yml").read_text()
    found = re.search(r"group: >-\n\s+\$\{\{ github.workflow \}\}-\$\{\{ (.*?) \}\}\n"
                      r"  cancel-in-progress: \$\{\{ (.*?) \}\}\n", workflow, re.S)
    values = {
        "github.run_attempt != '1'": attempt != 1,
        "github.run_id": str(run_id),
        "github.event_name == 'pull_request'": event == "pull_request",
        "github.event_name == 'push'": event == "push",
        "format('pr-{0}', github.event.pull_request.number)": f"pr-{pr}",
        "'main'": "main",
    }
    group = None
    for term in " ".join(found[1].split()).split(" || "):
        value = None
        for operand in term.split(" && "):
            value = values[operand]
            if not value:
                break
        if value:
            group = value
            break
    return f"CI-{group}", values[found[2]]


class QueueTests(ApiCase):
    """Main pushes queue in one group; the next run selects what replaced and failed runs changed."""

    def test_groups(self):
        self.assertEqual(concurrency("push", 1, 101), ("CI-main", False))
        self.assertEqual(concurrency("push", 1, 102), ("CI-main", False))
        # A retry has its own group, so it neither waits behind nor replaces automatic main runs.
        self.assertEqual(concurrency("push", 2, 101), ("CI-101", False))
        self.assertEqual(concurrency("pull_request", 1, 103, pr=7), ("CI-pr-7", True))
        self.assertEqual(concurrency("pull_request", 2, 103, pr=7), ("CI-103", True))
        self.assertEqual(concurrency("merge_group", 1, 104), ("CI-104", False))

    def queue(self, pushes):
        """GitHub's rule for a group without cancel-in-progress: one run runs, one waits, and a
        newer waiting run replaces the older one. Returns each run's state when the last arrives."""
        states, running, waiting = {}, None, None
        for run in pushes:
            group, cancel = concurrency("push", 1, run)
            self.assertEqual((group, cancel), ("CI-main", False))
            if running is None:
                running, states[run] = run, "running"
            else:
                if waiting is not None:
                    states[waiting] = "cancelled"
                waiting, states[run] = run, "waiting"
        return states

    def selection(self, base):
        result = subprocess.run(
            [sys.executable, "-I", str(SCRIPT.with_name("ci_scope.py"))], cwd=self.repo, check=True,
            capture_output=True, text=True, env=dict(os.environ, GITHUB_EVENT_NAME="push", BASE=base),
        )
        return {line.split("=")[0] for line in result.stdout.split()
                if line.endswith("=true") and line.split("=")[0] in ALL}

    def test_a_replaced_native_change_is_selected_by_the_next_run(self):
        native = {"licenses", "sdk", "parity", "native"}
        for case in ("A passes", "A fails", "API error", "no successful run", "unrelated ancestry"):
            with self.subTest(case=case):
                git(self.repo, "rm", "-rq", "--ignore-unmatch", ".")
                commits = {}
                for name, path in (("P", "README.md"), ("A", "docs/x.md"), ("B", "sdks/native/native/src/lib.rs"),
                                   ("C", "engineering/x.md")):
                    Path(self.repo, path).parent.mkdir(parents=True, exist_ok=True)
                    Path(self.repo, path).write_text(name + case)
                    git(self.repo, "add", "-A")
                    git(self.repo, "-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", name)
                    commits[name] = git(self.repo, "rev-parse", "HEAD")
                # A (run 10) is running, B (run 20) waits, then C (run 30) arrives.
                states = self.queue([10, 20, 30])
                self.assertEqual(states, {10: "running", 20: "cancelled", 30: "waiting"})
                # A finishes, never cancelled; C then starts and picks its comparison commit.
                a = "failure" if case == "A fails" else "success"
                self.status = 503 if case == "API error" else 200
                history = [(5, commits["P"], "success"), (10, commits["A"], a), (20, commits["B"], "cancelled")]
                if case == "no successful run":
                    history = [(10, commits["A"], "failure"), (20, commits["B"], "cancelled")]
                if case == "unrelated ancestry":
                    history = [(10, "1" * 40, "success"), (20, commits["B"], "cancelled")]
                self.runs = [{"id": run, "head_sha": sha, "status": "completed", "conclusion": conclusion}
                             for run, sha, conclusion in history]
                base, log = self.run_script(run_id=30)
                expected = {"A passes": commits["A"], "A fails": commits["P"]}.get(case, "")
                self.assertEqual(base, expected, log)
                selected = self.selection(base)
                self.assertTrue(native <= selected, selected)
                if case == "A passes":
                    self.assertEqual(selected, native)
                elif case == "A fails":
                    self.assertEqual(selected, native | {"docs", "cli"})
                else:
                    self.assertEqual(selected, set(ALL))
                    self.assertIn("running every suite", log)
                # Comparing with the previous push alone, as before, would miss B entirely.
                self.assertEqual(self.selection(commits["B"]), set())


if __name__ == "__main__":
    unittest.main()
