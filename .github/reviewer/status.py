"""Report review progress from isolated jobs with no model or App credentials."""

import json
import os
from pathlib import Path
import subprocess
import sys

from context import REPOSITORY, Skip, authorize
from transport import GitHub


def change(method, path, **data):
    args = ["gh", "api", "-X", method, f"repos/{REPOSITORY}/{path}"]
    if data:
        args += ["--input", "-"]
    response = subprocess.run(args, input=json.dumps(data), text=True, capture_output=True)
    if response.returncode:
        raise RuntimeError(f"GitHub could not update {path}")
    return json.loads(response.stdout or "{}")


def begin(api, event, url):
    try:
        _, revision, _ = authorize(api, event)
    except Skip:
        return {}
    result = {"head": revision.head}
    check = change("POST", "check-runs", name="PR Review", head_sha=revision.head,
                   status="in_progress", details_url=url)
    result["check"] = int(check["id"])
    try:
        reaction = change("POST", f"issues/{revision.number}/reactions", content="eyes")
        if reaction.get("id"):
            result["reaction"] = int(reaction["id"])
    except RuntimeError:
        print("::warning::Could not add the review reaction")
    return result


def finish(number, url, env):
    check = int(env["CHECK_ID"])
    issue = f"issues/{number}"
    state = env["REVIEW_STATE"]
    failed = env["JOB_RESULT"] == "failure"
    delivered = state in {"APPROVED", "COMMENTED", "CHANGES_REQUESTED"}
    outcome = "failure" if failed else "success" if delivered else "cancelled"
    change("PATCH", f"check-runs/{check}", status="completed", conclusion=outcome)
    if env.get("REACTION_ID"):
        try:
            change("DELETE", f"{issue}/reactions/{int(env['REACTION_ID'])}")
        except RuntimeError:
            print("::warning::Could not clear the review reaction")
    if failed:
        change("POST", f"{issue}/comments", body=f"⚠️ PR review failed. Check the [workflow logs]({url}).")
    elif delivered:
        if state == "APPROVED":
            # Historical audit label. The GitHub review on the current SHA is authoritative.
            try:
                change("POST", "labels", name="ai-approved", color="0E8A16",
                       description="Received an automated approval. Check the reviewed commit.")
            except RuntimeError:
                # Already present, or unavailable. Attaching the label must succeed.
                pass
            change("POST", f"{issue}/labels", labels=["ai-approved"])
        change("POST", f"{issue}/reactions", content="+1")


if __name__ == "__main__":
    env = os.environ
    event = json.loads(Path(env["GITHUB_EVENT_PATH"]).read_text())
    url = f"https://github.com/{REPOSITORY}/actions/runs/{int(env['GITHUB_RUN_ID'])}"
    if event["repository"]["full_name"] != REPOSITORY or env["GITHUB_RUN_ATTEMPT"] != "1":
        raise ValueError("Unexpected repository or replay")
    if sys.argv[1] == "begin":
        api = GitHub(env["GITHUB_SHA"], env["GITHUB_RUN_ID"], env["GH_TOKEN"])
        result = begin(api, event, url)
        with open(env["GITHUB_OUTPUT"], "a") as output:
            for key, value in result.items():
                print(f"{key}={value}", file=output)
    elif sys.argv[1] == "finish":
        finish(int(event["issue"]["number"]), url, env)
