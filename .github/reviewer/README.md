# Running the Struct Review trial

The workflow is off by default. This version can submit only a GitHub review with the
`COMMENT` event. A recommendation, a green workflow and a human approval have separate
meanings. Keep [CI Status and human review](../REVIEW.md) in force.

## Rehearse without credentials

From the repository root run Python 3.11 or newer.

```sh
python3 -I .github/reviewer/mapper.py check --root .
python3 -B -m unittest discover -s .github/reviewer
python3 -B .github/reviewer/test_trial.py
```

The last command prints two [example reviews](examples.md). It uses synthetic GitHub
records and model results. A maintainer answers the versioned question, supplies the
missing observation and requests another review. The second review links to that reply
and updates the matrix. Both reviews remain comments.

## Maintainer setup

1. On the organization installation page verify the **Struct Review** App can access
   only the intended repositories. Select this repository and verify metadata read and
   pull requests write. The workflow requests a token for this repository only and only
   after analysis. Delivery uses the REST reviews API. The App needs no webhook receiver,
   Actions write, contents write, merge, administration, or organization access.
2. Create the `struct-review` environment restricted to the default branch. Set
   `STRUCT_REVIEW_CLIENT_ID` and the exact `STRUCT_REVIEW_APP_SLUG` without
   `[bot]`. Store the App key in `STRUCT_REVIEW_PRIVATE_KEY` as an environment secret.
   Confirm the installation owner, identity and repository selection before testing.
3. Approve a provider and its data handling before enabling feedback. This adapter sends
   bounded PR content, discussion, relevant source and tests to the selected Azure OpenAI
   deployment. Set `STRUCT_REVIEW_AZURE_RESOURCE` to the resource name,
   `STRUCT_REVIEW_AZURE_DEPLOYMENT` to a Responses API deployment supporting strict
   structured outputs and `STRUCT_REVIEW_AZURE_KEY` as an environment secret. Keep these
   credentials out of contributor CI. The reviewer uses `/openai/v1/responses` with storage
   disabled and no provider fallback. HTTP errors report only the status code. For 401
   or 403, verify access to the configured resource. For 404, check the deployment name
   and API support. For 400, check structured output support and input limits. For 429,
   wait for capacity before requesting another review.
4. Once the trusted workflow is on main, set the **repository variable**
   `STRUCT_REVIEW_MODE` to `feedback`. Unset it to stop new runs. Cancel any remaining
   jobs if stopping the trial. No setting enables approval.

## Verify event delivery

The trial uses only new PR comments. Keep GitHub's default restrictions on
`pull_request_target`. Opening a PR, marking it ready and pushing commits never request a
review. Unrelated comments may appear as skipped workflow runs. The collector checks
the requester's current repository role before analysis. A maintainer or admin can
request one pass with a new top-level
`/review <full-head-sha>` comment. Use the PR's full 40-character lowercase head
SHA. GitHub's comment event omits the head, so the collector requires the SHA in
the original command and checks it against the live head at collection and
delivery. A later push needs a new request on every PR. A workflow approval
for fork CI does not request a review.

Use a disposable branch and synthetic input. Check the Actions run, App identity, comment
on the intended SHA, evidence matrix and actual PR review state after each case.

| Case | Expected outcome |
| --- | --- |
| Open a ready PR to main or push another commit | No review requested |
| Maintainer or admin requests the current head directly or via an App acting as that user | One feedback review for the base and head pair |
| Draft, bot requester, unrelated comment, stale event or replay | No paid review |
| External contributor or fork | Wait for a maintainer or admin to comment `/review <full-head-sha>`. Require human review |
| Bare command, abbreviated SHA or push before the queued request starts | Skip before analysis |
| Change to `engineering/` or rename out of that directory | Require human review |
| Edit a default and its docs and tests together | A focused question with the old and new behavior |
| Independent maintainer replies and requests another review | Link only a matching reply. A changed decision needs a new confirmation |
| Missing runtime result | Request the exact scenario. Recheck the observation for this revision after a fresh request |
| Push during analysis | Discard stale output. Feedback racing a push stays pinned to the older commit |
| Provider outage, excessive diff or missing permissions | Human review required. Inspect the failed step, correct the problem, then request a fresh review |

The trusted workflow checks out the base SHA only. It checks the live main ref
during collection and delivery. GitHub can retain an older base SHA on a PR.
A retry can use current policy when both three-dot comparisons share the same
merge base. If that merge base changed, update the PR branch before retrying. It reads the PR through GitHub APIs
and uses no PR actions or scripts. The model receives static data without tools. The
collector checks repository roles using the read-only workflow token. Verify collaborator
permission lookup and GraphQL thread access during the trial. A run can skip before
delivery. Check the delivery step and GitHub receipt rather than relying on the job color.
The GitHub job group coalesces duplicate triggers. Superseded inputs are discarded on
collection and delivery. An in-flight provider call may finish after a push.

Review packets above 320,000 serialized characters require manual inspection. Partial
source excerpts are labelled and omitted full files preclude an eligible recommendation.
A CI link needs a matching successful job on this head and an observation. The reviewer
does not download arbitrary logs or run reproductions. Follow [VERIFYING.md](../VERIFYING.md)
for independent execution.

The validator looks for a completed outcome on the same line as its revision
or step link. It checks simple elapsed-time limits in seconds or milliseconds.
It can leave unfamiliar phrasing unverified. A reviewer still needs to compare
the observation with the expected behavior and inspect the underlying evidence.

## Before considering approvals

Require dismissal of stale approvals on new commits in the active main ruleset. This
covers the interval between the final API read and GitHub accepting a review. Preserve
one independent review, code-owner review, conversation resolution and CI Status.
Run this read-only preflight with an account that can read effective rules.

```sh
gh api repos/struct-dot-ai/struct/rules/branches/main | python3 -I .github/reviewer/rollout.py
```

Test on an actual PR that an earlier approval no longer counts after a new commit.
Repeat the external contributor test with a real fork when available. Record links
to the runs and the resulting reviews. Settle author confirmation policy before a
separately reviewed change to delivery. The trial accepts independent human maintainers
only. Keep human review mandatory for uncertain, protected, large and non-routine changes.
A person decides whether to merge.
