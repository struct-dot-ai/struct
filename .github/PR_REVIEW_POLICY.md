# Automated pull request approvals

A standard change may receive an approval from Struct Review. A human decides whether
to merge and performs production deployment. Every change outside the standard class
needs an independent human reviewer. A protected path requires a human code owner.

## Classification

The trusted workflow on main uses the current pull request files and repository roles.
The author cannot mark a change as standard. All of these conditions must hold.

- The contributor has Write, Maintain or Admin access and proposes a branch in this
  repository. Only a maintainer or administrator can request the paid review. The
  [contract sync](#the-contract-sync) is the one GitHub App treated like a contributor.
- Allow at most 1,000 additions plus deletions. Exclude only verified prose under
  the repository's top-level `docs/` directory in Markdown, MDX, reStructuredText
  or plain text. For renames and copies both paths and both versions must qualify.
  Count scripts, executable documentation and code moved into or out of docs.
  Review the entire diff. A missing patch prevents approval.
- For each changed product or architecture rule check current maintainer confirmation
  in the description or discussion. An author with Maintain or Admin access may
  confirm intent. Require explicit human confirmation. An authorized App may relay
  it as that maintainer's GitHub user. Ask once per missing choice, inline where possible.
  A product or architecture page alone does not require another owner review.
  The guide to writing rules and the review machinery still do.
- [Review](REVIEW.md) and [verification](VERIFYING.md) must establish
  clear intent, adequate evidence and no warnings or errors. Assess open
  discussions on their merits. Informational notes are allowed. A filename or
  ownership rule alone never withholds a bot approval. GitHub enforces human
  code-owner approval separately. Trusted code selects the review event.

## The contract sync

The GitHub App `struct-cli-contract-sync[bot]` opens PRs that refresh the Cloud API
contract. The reviewer treats one like a maintainer's PR, and can approve it, when all of
these conditions hold.

- The account that opened the PR has the App's name, numeric ID and type.
- The branch is in this repository, not in a fork.
- Every commit has the App as its author and GitHub's own signature, which GitHub adds
  to commits an App makes through its API. An author name alone can be faked.
- `contracts/cli/cloud.json` is the only file modified.

Otherwise the PR is an external contribution and needs a human reviewer. One commit by a
person is enough, including the merge commit that **Update branch** adds. The App cannot
confirm a decision, so a maintainer still answers each question. PRs opened by any other
App get comments but never an automated approval.

## Enforcement and evidence

The [workflow](workflows/struct-review.yml) checks the requester's identity and
permissions and pins the base and head at collection. A merge into main during
analysis leaves the comparison unchanged. Before posting, the reviewer rechecks
authority, cited evidence, the target branch and the current PR head. A push
during analysis limits the result to feedback on the original commit.
[Eligibility](reviewer/verdict.py) and [delivery](reviewer/run.py) are separate from
the model. For a complete eligible review, delivery checks current WARNING and
ERROR findings, including those outside the diff. The reviewer interprets natural
language in the full discussion, including earlier bot questions. Delivery verifies
the source and current maintainer authority for each cited confirmation. Missing
or unverifiable confirmation produces a warning. The reviewer must report every
material evidence gap or unclear choice as a finding. The collapsed verification
table explains the evidence. Its cells, earlier findings and open thread status
do not independently select the verdict. Each complete pass reassesses the diff.

[Audit main protections](reviewer/rollout.py) separately. GitHub enforces configured
CI, conversation and owner requirements at merge. Check that the approved commit
is still current, especially when stale review dismissal is disabled. A later
adverse review supersedes an earlier approval of the same commit by requesting
changes. Missing
permissions, incomplete review or an outage cannot grant approval.

Search for `label:ai-approved` to find previously approved PRs. A successful PR Review
check or a thumbs-up reaction indicates delivery. Only a verified APPROVED review
receipt establishes approval.
For each change use the PR's review history to verify the App account, approved
commit, review verdict, verification table and any human approvals. Check the current
head and required checks before merging. A workflow success or an older approval
alone is insufficient. The Actions run and the merge commit provide the execution
and integration records. Cited Actions tests must match a successful relevant job
on the reviewed head. Local results can also establish coverage. A pending check or missing protection alone cannot produce a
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
