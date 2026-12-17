"""Bind direct Git inspection to the authorized revision without checking out the PR."""

import json
import os
import subprocess
from pathlib import Path

from findings import SHA
from mapper import map_changes


class StaleRevision(ValueError):
    """The requested head changed after metadata collection."""


def prepare_source(root, directory):
    def git(*args):
        return subprocess.check_output(["git", *args], cwd=root)

    metadata = json.loads((directory / "pr.json").read_text())
    base, head = metadata["base_sha"], metadata["head_sha"]
    for ref, expected in (("HEAD", base), ("refs/remotes/pr/head", head)):
        if not SHA.fullmatch(expected):
            raise ValueError("Invalid review revision")
        if git("rev-parse", "--verify", ref).strip().decode() != expected:
            raise StaleRevision("Review revision changed. Request a fresh review.")

    # Include both paths of moves. Only trusted base files supply mappings.
    comparison = f"{base}...{head}"
    raw = git("diff", "--no-ext-diff", "--no-textconv", "--no-renames",
              "--name-only", "-z", comparison, "--")
    paths = raw.decode().rstrip("\0").split("\0")
    if not raw:
        raise ValueError("Empty comparison")
    (directory / "mapping.json").write_text(json.dumps(map_changes(root, paths), indent=2))
    with (directory / "review-prompt.md").open("a") as prompt:
        prompt.write(
            f"\nGitHub metadata directory: {directory}\n"
            f"Base: {base}\nHead: {head}\n"
            f"git log --oneline {base}..{head} --\n"
            f"git diff --no-ext-diff --no-textconv {comparison} --\n"
        )


if __name__ == "__main__":
    try:
        prepare_source(Path.cwd(), Path(os.environ["RUNNER_TEMP"]))
    except StaleRevision as stale:
        print(stale)
    else:
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            print("current=true", file=output)
