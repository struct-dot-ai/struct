"""Print the commit a push to main is compared with, as `base=<sha>`.

Pushes to main share one concurrency group. A newer push replaces an older run that
is still waiting, so that commit never runs. Compare with the newest earlier push
whose run succeeded, so the changes of replaced and failed commits are selected
again until a run passes them. Print an empty base, which runs every suite, when
that commit cannot be found.
"""

import json
import os
import subprocess
import sys
import urllib.request

PASSED = "success"


def fetch_runs(api, repository, workflow, token):
    request = urllib.request.Request(
        f"{api}/repos/{repository}/actions/workflows/{workflow}/runs?event=push&branch=main&per_page=100",
        headers={"Accept": "application/vnd.github+json", "Authorization": f"Bearer {token}"},
    )
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.load(response)["workflow_runs"]


def is_ancestor(sha):
    return subprocess.run(["git", "merge-base", "--is-ancestor", sha, "HEAD"]).returncode == 0


def base(runs, run_id, ancestor=is_ancestor):
    for run in sorted(runs, key=lambda run: run["id"], reverse=True):
        if run["id"] >= run_id:
            continue
        if run["status"] == "completed" and run["conclusion"] == PASSED:
            sha = run["head_sha"]
            return (sha, run) if ancestor(sha) else (None, run)
        print(f"Run {run['id']} for {run['head_sha']} ended {run['conclusion']}; looking further back",
              file=sys.stderr)
    return None, None


def main():
    workflow = os.environ["GITHUB_WORKFLOW_REF"].split("@")[0].rsplit("/", 1)[1]
    try:
        runs = fetch_runs(os.environ["GITHUB_API_URL"], os.environ["GITHUB_REPOSITORY"], workflow,
                          os.environ["GH_TOKEN"])
    except Exception as error:
        print(f"::warning::Could not list earlier runs ({error}); running every suite", file=sys.stderr)
        print("base=")
        return
    sha, run = base(runs, int(os.environ["GITHUB_RUN_ID"]))
    if sha:
        print(f"Comparing with {sha}, the newest earlier push whose run succeeded (run {run['id']})",
              file=sys.stderr)
    elif run:
        print(f"::warning::{run['head_sha']} is not an ancestor of this commit; running every suite",
              file=sys.stderr)
    else:
        print("::warning::No earlier successful push run; running every suite", file=sys.stderr)
    print(f"base={sha or ''}")


if __name__ == "__main__":
    main()
