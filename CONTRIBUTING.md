# Contributing to Struct

Start with a small, reproducible example of the problem. Use synthetic data and a local
environment. You can contribute without a hosted account.

## Make a change

1. Read the relevant tests, crate README and [self-hosting guides](docs/self-hosting/overview.md).
   Compare the current behavior with what users should be able to do. For a new default,
   removed feature or change in responsibility between components, consider discussing the
   trade-off with a maintainer before building it.
2. Keep the change focused. Add a regression test for a bug and check the failure path
   as well as the successful one. Update affected instructions, examples and engineering
   documentation in the same pull request. Keep current behavior in versioned Markdown
   and the discussion of alternatives in the PR.
3. Run the checks that exercise the change. The [verification guide](.github/VERIFYING.md)
   includes a runnable codec example. The [CI workflow](.github/workflows/ci.yml) lists
   the repository checks.

For Rust work, use the [pinned toolchain](rust-toolchain.toml). From the repository root,
check formatting and run the tests for the affected crate. For example, for the codec run

```sh
cargo fmt --all --check
cargo test --locked -p struct-observation-codec
```

## Before you push

Check that your commit email and co-author credits are suitable for publication.
You can use the noreply address in [GitHub email settings](https://github.com/settings/emails).
Keep private ticket references out of branches, commits and PRs. Link to the PR from
your tracker. Check screenshots and file metadata for personal details.

## Ask for review

Open a draft while work is in progress. When ready, mark the PR ready for review and
request a maintainer. Describe what changed, why, how to reproduce it, what you expected,
what you saw and any limits. Link the exact CI step if it already demonstrates the case.
For changes without runtime impact, a brief explanation and the checks you ran are enough.
Use the [PR template](.github/pull_request_template.md) as a guide. No decision form,
special wording or verification table is required.

Reply in the relevant thread with the fix, evidence or reason you disagree. For a change
in product intent or significant architecture, a person with Maintain or Admin access
must explicitly confirm the specific choice, even on their own PR. They can authorize
an App to relay that decision as their GitHub user in the PR description or discussion.
Independent code review is still required. A fix that restores a documented guarantee
needs no new decision.

A human maintainer decides when to merge. The [review guide](.github/REVIEW.md) explains
how to resolve findings and how maintainers can request a new pass with `/review`.
