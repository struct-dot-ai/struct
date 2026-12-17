"""Exercise the environment reviewer script against an in-memory GitHub API."""

import json
import os
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

SCRIPT = Path(".github/scripts/release_environments.sh").resolve()
ENVIRONMENTS = ("container", "npm-cli", "npm-node", "pypi-native", "pypi-python")

# Serves GET from state files and applies PUT bodies the way the environments API does.
STUB = textwrap.dedent(
    """
    import json, os, subprocess, sys
    state = os.environ["STUB_STATE"]
    args = sys.argv[2:]
    method = "GET"
    jq = None
    path = None
    while args:
        arg = args.pop(0)
        if arg == "--method":
            method = args.pop(0)
        elif arg == "--jq":
            jq = args.pop(0)
        elif arg == "--input":
            args.pop(0)
        elif arg == "--paginate":
            pass
        else:
            path = arg
    with open(os.path.join(state, "calls"), "a") as log:
        log.write(f"{method} {path}\\n")
    file = os.path.join(state, path.replace("/", "_") + ".json")
    if method == "PUT":
        body = json.load(sys.stdin)
        current = json.load(open(file))
        rules = [r for r in current["protection_rules"] if r["type"] == "branch_policy"]
        rules.append({"type": "required_reviewers", "prevent_self_review": body["prevent_self_review"],
                      "reviewers": [{"type": "Team", "reviewer": {"id": r["id"], "slug": "release"}}
                                    for r in body["reviewers"]]})
        if body["wait_timer"]:
            rules.append({"type": "wait_timer", "wait_timer": body["wait_timer"]})
        current.update(protection_rules=rules, deployment_branch_policy=body["deployment_branch_policy"])
        json.dump(current, open(file, "w"))
        json.dump(body, open(file + ".put", "w"))
        sys.exit(0)
    if not os.path.exists(file):
        print("HTTP 404", file=sys.stderr)
        sys.exit(1)
    data = open(file).read()
    if jq:
        data = subprocess.run(["jq", "-r", jq], input=data, capture_output=True, text=True, check=True).stdout
    sys.stdout.write(data)
    """
)


class EnvironmentReviewers(unittest.TestCase):
    def run_script(self, *args, members=("one", "two"), answer="y\n", user_gate=False):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        state = root / "state"
        state.mkdir()
        bin_dir = root / "bin"
        bin_dir.mkdir()
        (bin_dir / "stub.py").write_text(STUB)
        gh = bin_dir / "gh"
        gh.write_text(f'#!/bin/sh\nexec "{sys.executable}" -I "{bin_dir / "stub.py"}" "$@"\n')
        gh.chmod(0o755)

        def put(path, body):
            (state / (path.replace("/", "_") + ".json")).write_text(json.dumps(body))

        for name in ENVIRONMENTS:
            rules = [{"type": "branch_policy"}, {"type": "wait_timer", "wait_timer": 5}]
            if user_gate:
                rules.append({"type": "required_reviewers", "prevent_self_review": False,
                              "reviewers": [{"type": "User", "reviewer": {"login": "someone"}}]})
            put(f"repos/example/struct/environments/{name}", {
                "name": name, "can_admins_bypass": True, "protection_rules": rules,
                "deployment_branch_policy": {"protected_branches": False, "custom_branch_policies": True},
            })
            put(f"repos/example/struct/environments/{name}/deployment-branch-policies",
                {"branch_policies": [{"type": "tag", "name": f"{name}-v*"}]})
        put("orgs/example/teams/release", {"id": 42})
        put("orgs/example/teams/release/members", [{"login": m} for m in members])
        (root / ".github").mkdir()
        (root / ".github/CODEOWNERS").write_text("/.github/ @one @two\n")
        result = subprocess.run(
            ["bash", str(SCRIPT), *args], cwd=root, input=answer, text=True, capture_output=True,
            env=dict(os.environ, PATH=f"{bin_dir}:{os.environ['PATH']}", STUB_STATE=str(state)),
            check=False,
        )
        calls = (state / "calls").read_text().splitlines()
        bodies = {n: json.loads((state / f"repos_example_struct_environments_{n}.json.put").read_text())
                  for n in ENVIRONMENTS
                  if (state / f"repos_example_struct_environments_{n}.json.put").exists()}
        return result, calls, bodies

    def test_without_a_team_only_shows_the_current_settings(self):
        result, calls, bodies = self.run_script("", "example/struct", user_gate=True)
        self.assertEqual(result.returncode, 0, result)
        self.assertEqual(bodies, {})
        self.assertTrue(all(call.startswith("GET ") for call in calls))
        self.assertIn("npm-cli: reviewers=someone prevent_self_review=false admin_bypass=true", result.stdout)

    def test_applies_the_team_to_every_environment_and_reads_it_back(self):
        result, calls, bodies = self.run_script("release", "example/struct", user_gate=True)
        self.assertEqual(result.returncode, 0, result)
        self.assertIn("  one\n  two\n", result.stdout)
        self.assertIn("CODEOWNERS owners of /.github/:  @one @two", result.stdout)
        self.assertEqual(set(bodies), set(ENVIRONMENTS))
        for body in bodies.values():
            # Admin bypass is not part of the request; the API leaves it unchanged.
            self.assertEqual(body, {
                "wait_timer": 5, "prevent_self_review": True, "reviewers": [{"type": "Team", "id": 42}],
                "deployment_branch_policy": {"protected_branches": False, "custom_branch_policies": True},
            })
        self.assertIn("container: reviewers=release prevent_self_review=true admin_bypass=true", result.stdout)
        self.assertIn("deployment policies: tag pypi-python-v*", result.stdout)

    def test_declining_or_a_single_member_team_changes_nothing(self):
        for options in ({"answer": "n\n"}, {"answer": ""}, {"members": ("one",)}):
            with self.subTest(**options):
                result, calls, bodies = self.run_script("release", "example/struct", **options)
                self.assertEqual(result.returncode, 1, result)
                self.assertEqual(bodies, {})
                self.assertFalse(any(call.startswith("PUT ") for call in calls))


if __name__ == "__main__":
    unittest.main()
