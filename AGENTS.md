# Working on Struct

Follow [Contributing](CONTRIBUTING.md) and the [review guide](.github/REVIEW.md).

- Read the relevant versioned docs, code and tests on the base branch before editing.
  Preserve documented guarantees. Flag a change to a default, compatibility promise or
  component responsibility even if the proposed tests and docs agree with the new code.
- Keep edits focused. Update affected docs and examples with the implementation. Add
  tests that assert the outcome, including relevant failure cases. Point out missing
  coverage and material behavior with no documentation.
- Follow the [verification guide](.github/VERIFYING.md). Run the changed path locally
  with synthetic inputs when possible. Report the build, steps, expected and observed
  results and any limits. Distinguish checks you ran from suggested checks.
- Keep credentials, private links, customer data and real telemetry out of changes and
  evidence. Leave hosted checks to maintainers. Never run contributor code with review
  credentials or repository write access.
- Obtain explicit human confirmation of each product or architecture decision from
  someone with Maintain or Admin access, including a qualified PR author. You may
  relay their exact decision as their GitHub user when they authorize you to do so.
  Never infer consent or approve code on their behalf. Link an existing confirmation
  only if it covers the current decision. Independent review is still required.
  Request feedback with `/review` only when a maintainer authorizes the request
  as their GitHub user. Leave merge decisions to maintainers.

## Before sharing a change

- Treat branch names, commits, pull requests, comments and attachments as public.
  Use descriptive names and public issue links. Keep private ticket IDs and URLs
  in the tracker. Link from the private ticket to the public PR.
- Before committing, check both `git var GIT_AUTHOR_IDENT` and
  `git var GIT_COMMITTER_IDENT`. Use the contributor's GitHub noreply address or
  another address they chose for public use. Check co-author lines and the final
  squash message too. Preserve contributor credit.
- Review every outgoing commit before pushing. Check examples, logs and screenshot
  contents. Remove personal metadata from images and documents while preserving
  required attribution. If anything is unclear, pause before uploading it.
