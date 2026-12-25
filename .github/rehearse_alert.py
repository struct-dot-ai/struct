"""Run the workflow's alert step day after day, with gh replaced by this file and GitHub's issues kept in a file.

uv run --no-project --with pyyaml rehearse_alert.py     (from the repository's root; needs jq)
"""
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path


def gh(args):
    store = Path(os.environ["ISSUES"])
    issues = json.loads(store.read_text())

    def option(name):
        return args[args.index(name) + 1]

    def show(value):
        subprocess.run(["jq", "-r", option("--jq")], input=json.dumps(value), text=True, check=True)

    if args[0] == "api":
        assert args[1].startswith("repos/struct-dot-ai/struct/issues?state=open&creator=github-actions%5Bbot%5D")
        return show([issue for issue in issues if issue["open"] and issue["by"] == "github-actions[bot]"])
    if args[1] == "create":
        issues.append({"number": len(issues) + 1, "title": option("--title"), "body": option("--body"), "open": True,
                       "assignee": option("--assignee"), "by": "github-actions[bot]", "comments": []})
        done = f"opens #{len(issues)}, assigned to {option('--assignee')}"
    else:
        issue = issues[int(args[2]) - 1]
        if args[1] == "view":
            return show(issue)
        issue["comments"].append({"body": option("--body" if args[1] == "comment" else "--comment")})
        issue["open"] = args[1] != "close"
        done = f"{args[1]}s {'on ' if args[1] == 'comment' else ''}#{args[2]}"
    store.write_text(json.dumps(issues))
    Path(os.environ["DONE"]).write_text(done)


def days():
    import yaml

    spec = importlib.util.spec_from_file_location("newest", "sdks/python/scripts/newest_packages.py")
    newest = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(newest)
    step = yaml.safe_load(Path(".github/workflows/python-newest-packages.yml").read_text())["jobs"]["alert"]["steps"][0]
    a, b = "`test_a` fails: `TypeError: one`", "`test_b` fails: `assert 1 == 2`"
    with tempfile.TemporaryDirectory() as directory:
        home = Path(directory)
        (home / "gh").write_text(f"#!{sys.executable}\n" + Path(__file__).read_text())
        (home / "gh").chmod(0o755)
        (home / "issues").write_text(json.dumps([
            {"number": 1, "title": step["env"]["TITLE"], "body": "", "open": True, "by": "a-stranger", "comments": []}]))
        for day, found in (
            ("Everything passes", None),
            ("mcp 2.5.0 fails test_a", {"mcp 2.5.0": [a]}),
            ("The same again", {"mcp 2.5.0": [a]}),
            ("Someone edits the issue in a browser, which changes its line endings", "edit"),
            ("The same again", {"mcp 2.5.0": [a]}),
            ("mcp 2.5.1 fails test_a with another error", {"mcp 2.5.1": [a.replace("one", "two")]}),
            ("test_b fails too", {"mcp 2.5.1": [a, b]}),
            ("Only test_a again", {"mcp 2.5.1": [a]}),
            ("openai fails test_a too", {"mcp 2.5.1": [a], "openai 3.90.0": [a]}),
            ("The run stops before it reports", {}),
            ("The same again", {}),
            ("Everything passes", None),
            ("mcp 2.6.0 fails test_a", {"mcp 2.6.0": [a]}),
        ):
            if found == "edit":
                (home / "issues").write_text((home / "issues").read_text().replace("\\n", "\\r\\n"))
                print(day)
                continue
            (home / "done").write_text("nothing")
            subprocess.run(["bash", "-e", "-c", step["run"]], check=True, stdout=subprocess.DEVNULL, env={
                **os.environ, "PATH": f"{home}:{os.environ['PATH']}", "ISSUES": str(home / "issues"), "DONE": str(home / "done"),
                "TITLE": step["env"]["TITLE"], "ASSIGNEE": step["env"]["ASSIGNEE"], "RUN": "https://example.com/run",
                "GH_REPO": "struct-dot-ai/struct", "RESULT": "success" if found is None else "failure",
                "MESSAGE": newest.message(found) if found else step["env"]["MESSAGE"].split("'")[1]})
            print(f"{day}: {(home / 'done').read_text()}")
        print("Still open:", [(issue["number"], issue["by"]) for issue in json.loads((home / "issues").read_text()) if issue["open"]])


if __name__ == "__main__":
    gh(sys.argv[1:]) if Path(__file__).name == "gh" else days()
