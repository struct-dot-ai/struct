# Automated pull request approvals

A standard change may receive an approval from Struct Review. A human decides whether
to merge and performs production deployment. Every change outside the standard class
needs an independent human reviewer. A protected path requires a human code owner.

## Classification

The trusted workflow on main uses the current pull request files and repository roles.
The author cannot mark a change as standard. All of these conditions must hold.

- The contributor has Write, Maintain or Admin access and proposes a branch in this
  repository. Only a maintainer or administrator can request the paid review.
- Additions plus deletions across **all** files total at most 1,000 lines, including
  documentation. Both paths of a rename must be outside the base [CODEOWNERS](CODEOWNERS)
  rules. Unsupported patterns, missing patches and incomplete comparisons require a human.
- [Review policy](REVIEW.md) and [verification](VERIFYING.md) checks find a routine change
  with clear intent, adequate evidence, no unresolved threads, no warnings or errors
  and no significant product, infrastructure or architecture decisions. Informational
  notes are allowed. The model supplies findings and evidence. Trusted code selects
  the review event.

## Enforcement and evidence

The [workflow](workflows/struct-review.yml) checks the requester's identity and
permissions, collects the base and head, and rechecks them before posting.
[Eligibility](reviewer/verdict.py) and [delivery](reviewer/run.py) are separate from
the model. Approval mode requires [effective main protections](reviewer/rollout.py)
for a review, code owners, stale approval dismissal, resolved conversations and the
required GitHub Actions CI Status. Approval waits for a successful check on the
reviewed head. A later adverse review supersedes an earlier approval of the same
commit by requesting changes. GitHub enforces those rules at merge. Missing
permissions, incomplete review or an outage cannot grant approval.

For each change use the PR's review history to verify the App account, approved
commit, review verdict, verification table and any human approvals. Check the current
head and required checks before merging. A workflow success or an older approval
alone is insufficient. The Actions run and the merge commit provide the execution
and integration records. Each test claim must cite its specific successful job URL
on the reviewed head. A pending check or missing protection alone cannot produce a
request for changes.

The main ruleset permits a designated user to bypass rules through a pull request.
The reviewer cannot exercise this exception. For each use record the actor, PR, reason,
compensating review and outcome, and include it in the quarterly assessment. Follow the [operator guide](reviewer/README.md) to disable
approvals or request another review.

## Quarterly review

At least quarterly, maintainers review the line threshold, protected paths and effective
rules, count human and automated approvals, and examine exceptions, reverts and incidents
associated with automated review. Sample merged PRs against their reviewed revisions
and supporting evidence. Record the period, reviewers, results and follow-up owners in
the organization's compliance records.
