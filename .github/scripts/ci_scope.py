"""Select CI jobs from the actual merge diff. Unclassified inputs run everything."""

import os
import re
import subprocess

ALL = frozenset({"docs", "cli", "rust", "licenses", "stores", "sdk", "parity", "native", "web"})

# Only workflows with a known, isolated consumer belong here. The scope job
# validates the workflows and runs the review and release helper tests.
WORKFLOW_JOBS = {
    ".github/workflows/struct-review.yml": set(),
    ".github/workflows/integration.yml": {"stores"},
    ".github/workflows/licenses.yml": {"licenses"},
    ".github/workflows/native-wheels.yml": {"native"},
    ".github/workflows/sdk-rehearsal.yml": {"sdk"},
    ".github/workflows/sdk-integration.yml": {"parity"},
    # No suite runs this workflow. The scope job lints it and runs its release tests;
    # a manual Release dispatch rehearses the candidate.
    ".github/workflows/release.yml": set(),
    # Runs itself on a pull request that changes it.
    ".github/workflows/python-newest-packages.yml": set(),
}


def scope(paths, event="pull_request"):
    selected = set()
    for path in paths:
        if path in WORKFLOW_JOBS:
            selected.update(WORKFLOW_JOBS[path])
            continue
        # The scope job discovers these release test modules. People run the environment helper.
        if re.fullmatch(r"\.github/scripts/test_release\w*\.py", path) or (
            path == ".github/scripts/release_environments.sh"
        ):
            continue
        # The scope job always checks engineering mappings, reviewer behavior,
        # repository links and the self-hosting navigation.
        if path.startswith(("engineering/", ".github/reviewer/")) or path in {
            "AGENTS.md", "SECURITY.md", ".github/REVIEW.md", ".github/VERIFYING.md",
            ".github/PR_REVIEW_POLICY.md", ".github/RELEASING.md", ".github/pull_request_template.md",
            ".github/CODEOWNERS",
        }:
            continue
        if path.startswith("docs-tests/") or path in {"README.md", "CONTRIBUTING.md"}:
            selected.add("docs")
        elif path.startswith("docs/"):
            selected.add("docs")
            if path == "docs/LICENSE":
                selected.add("licenses")
            # Offline CLI topics, imported snippets and guide links are build inputs.
            # Keep new content areas in scope unless known to be site-only.
            if not path.startswith((
                "docs/account/", "docs/agent/", "docs/changelog/", "docs/downloads/",
                "docs/help/", "docs/logo/", "docs/skill-bundles/",
            )):
                selected.add("cli")
        elif path.startswith("contracts/cli/"):
            selected.update(("rust", "cli"))
        elif path.startswith("cli/"):
            selected.add("cli")
        elif path in {"sdks/python/README.md", "sdks/python/PYPI.md"}:
            # Package metadata and license links; the native wheels never contain them.
            selected.update(("licenses", "sdk"))
        elif path.startswith("sdks/python/"):
            # Parity tests this SDK with a compiled module on Linux. Main and merge groups
            # also run its native platform checks, which a release requires.
            selected.update(("licenses", "sdk", "parity"))
            if event != "pull_request":
                selected.add("native")
        elif path.startswith("sdks/native/"):
            selected.update(("licenses", "sdk", "parity", "native"))
        elif path.startswith("sdks/node/"):
            selected.update(("licenses", "sdk", "parity"))
        elif path.startswith(("crates/sil-core/", "crates/struct-observation-codec/")):
            return ALL
        elif path.startswith("crates/struct-api/"):
            selected.update(("rust", "stores", "licenses", "cli"))
        elif path.startswith("crates/") or path == "Cargo.lock":
            # sdks/native/native is its own workspace with its own lock, so the root lock
            # reaches only the crates' suites.
            selected.update(("rust", "stores", "licenses"))
        elif path.startswith("image/"):
            selected.update(("stores", "licenses"))
        elif path.startswith("web/"):
            selected.add("web")
        else:
            # Includes shared contracts, toolchains, locks, CI selection and unknown workflows.
            return ALL
    return selected


def native_families(paths, event):
    """Narrow only single-family PRs. Keep full coverage on main and merge groups."""
    if event == "pull_request" and paths:
        if all(path.startswith("sdks/native/ruby/") for path in paths):
            return {"ruby"}
    return {"python", "ruby"}


def changes(base, pr_head=None):
    try:
        if pr_head is not None:
            # A rerun may be checking a different merge base than the event payload.
            # Compare the tested tree to its own first parent, never the PR fork point.
            parents = subprocess.check_output(
                ["git", "show", "-s", "--format=%P", "HEAD"]
            ).decode("ascii").split()
            if len(parents) != 2 or parents[1] != pr_head:
                return None
            base = parents[0]
        if not base or base == "0" * 40:
            return None
        data = subprocess.check_output(
            ["git", "diff", "--no-renames", "--name-only", "-z", base, "HEAD", "--"]
        )
    except subprocess.CalledProcessError:
        return None
    return [os.fsdecode(path) for path in data.split(b"\0") if path]


if __name__ == "__main__":
    event = os.environ["GITHUB_EVENT_NAME"]
    head = os.environ.get("PR_HEAD", "") if event == "pull_request" else None
    paths = changes(os.environ.get("BASE"), head)
    workflows = paths is None or any(path.startswith(".github/workflows/") for path in paths)
    print(f"workflows={str(workflows).lower()}")
    jobs = ALL if paths is None else scope(paths, event)
    for job in sorted(ALL):
        print(f"{job}={str(job in jobs).lower()}")
    families = native_families(paths, event)
    for family in ("python", "ruby"):
        print(f"native_{family}={str(family in families).lower()}")
