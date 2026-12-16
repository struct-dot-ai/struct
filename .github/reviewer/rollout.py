"""Read-only preflight. This cannot enable or issue an approval."""

import json
import re
import sys


def missing_requirements(rules):
    required = {
        "pull request review",
        "code owners",
        "conversation resolution",
        "stale review dismissal",
        "GitHub Actions CI Status",
    }
    for rule in rules:
        params = rule.get("parameters", {})
        if rule["type"] == "pull_request":
            if params.get("required_approving_review_count", 0) >= 1:
                required.discard("pull request review")
            for key, name in (
                ("require_code_owner_review", "code owners"),
                ("required_review_thread_resolution", "conversation resolution"),
                ("dismiss_stale_reviews_on_push", "stale review dismissal"),
            ):
                if params.get(key) is True:
                    required.discard(name)
        if rule["type"] == "required_status_checks" and any(
            check.get("context") == "CI Status" and check.get("integration_id") == 15368
            for check in params.get("required_status_checks", [])
        ):
            required.discard("GitHub Actions CI Status")
    return sorted(required)


def current_approval(rules, latest_review, head):
    """Simulate the policy on the latest authenticated App review only."""
    return bool(
        not missing_requirements(rules)
        and re.fullmatch("[0-9a-f]{40}", head)
        and latest_review.get("commit_id") == head
        and latest_review.get("state") == "APPROVED"
    )


if __name__ == "__main__":
    missing = missing_requirements(json.load(sys.stdin))
    if missing:
        sys.exit("Keep approval disabled. Missing " + ", ".join(missing))
    print(
        "Branch prerequisites present. A separate App trial and maintainer decision are required."
    )
