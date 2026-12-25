# Showing that a change works

Use a local candidate build and synthetic data. You can contribute without a hosted
account. In the PR or a linked comment, explain how someone else can repeat the check.
Identify the commit or package digest, relevant environment, commands and inputs.
Compare the expected result with what you observed. Include a failure case or boundary
when relevant and say what remains unverified.

An existing CI run can supply this evidence. Link the exact step and point to the assertion
or output demonstrating the behavior. For a change to docs, tests, comments or formatting
alone, explain why runtime proof is unnecessary and say what you checked.

For the optional review trial, put the full commit SHA or successful Actions step
link and the observed result on one line, with the result last. For example,
replace the placeholder in `<full-head-sha> Shutdown took 4.99 seconds.` with the
tested commit and report your own measurement. Put earlier measurements and
planned checks on separate lines. A review submitted on that commit can supply
the revision through GitHub's review metadata.

For a deadline, use the same subject in the expectation and the result.
For example, pair `shutdown within five seconds` with `Shutdown took 4.99 seconds.`
Use seconds or milliseconds and write one unqualified measurement per line.
The reviewer leaves ambiguous comparisons open for a maintainer.

## Pick the shortest useful example

| Change | What to show |
| --- | --- |
| Compiler or query engine | Run valid and invalid inputs through the changed path. Compare output or diagnostics with the expected result. |
| Observation codec | Encode and decode a known batch. Show a rejected input and whether subsequent records still decode. |
| Ingest or processing | Send a synthetic batch to a local receiver. Inspect the resulting records and exercise invalid input or receiver failure. |
| SDK | Install the candidate package in a clean project. Trigger capture and inspect the records at a local receiver. |
| CLI | Run the packed command against a local endpoint. Show its exit status, output and observable effect. |
| Server, image or migration | Start disposable services, exercise the request or upgrade and inspect the resulting state. Demonstrate recovery if the operation can fail midway. |
| Docs site | Check the affected links and build the site. Include before and after screenshots for a visual change. |
| CI workflow | Link a run that exercised the changed step and show its outcome. |

## Which checks run for workflow changes

Every change runs the scope checks, including the offline reviewer and release
tests, and requires `CI Status`. Editing a workflow also runs actionlint.
A Struct Review workflow change alone needs no product builds. Changes to the
store, license, native, SDK rehearsal or SDK integration workflow run the
corresponding suite. No suite runs the release workflow, so a change to it, to a
`.github/scripts/test_release*.py` module or to `release_environments.sh` runs only
the scope checks. Rehearse a release workflow change with a manual **Release**
dispatch, which builds and verifies a candidate without publishing. The daily
[Python packages workflow](workflows/python-newest-packages.yml) runs itself on a PR
that changes it or its script.

Mixed changes combine their checks. Changes to the CI dispatcher, its selection
logic or an unknown workflow run all suites. If the merge diff cannot be
verified, CI also runs all suites. A selected suite must pass.

## When you push another commit

A new push cancels older automatic CI runs on the same PR, including CLI contract checks.
Check the results for the latest commit. Manual retries run independently, as do
checks on other PRs and merge queue entries.

Pushes to `main` run one at a time and never cancel a running build. While one runs,
only the newest push waits; a newer push replaces an older waiting run, which then shows
as cancelled. The next run compares with the last `main` commit whose run succeeded,
so it selects the suites for every change since then, including those of replaced and
failed runs. A green `main` run therefore means every suite those changes select has
passed. A replaced commit has no CI result of its own. Release a newer commit, or rerun
that commit's CI if it must be released.

## Try the codec example

With the repository's [pinned Rust toolchain](../rust-toolchain.toml), run these commands
from the repository root.

```sh
cargo fetch --locked
bash .github/scripts/verify-codec.sh
```

After the fetch, the [script](scripts/verify-codec.sh) runs two examples offline with
synthetic inputs. [The batch example](../crates/struct-observation-codec/examples/live_check.rs)
rebuilds OTLP and tries a batch truncated by one byte. The script compares the rebuilt
size with the prediction and checks that the truncated batch is refused.
[The replay example](../crates/struct-observation-codec/examples/format2_replay.rs)
damages one record. The script checks that record 3 is refused for a value type mismatch
and record 4 is accepted. On success it prints

```text
Codec example passed. OTLP size matched, truncated input was refused, and decoding continued after a bad record.
```

The [Rust CI job](workflows/ci.yml) runs this script in the step **Fetch locked dependencies
and check Rust with loopback only**. This check covers the codec. For changes to ingestion
or storage, also demonstrate the result at the receiver or database.

## Share safe evidence

Use invented values. Remove headers, credentials, real traces, account identifiers,
customer data and private links. Inspect logs and screenshots before posting. Keep
sensitive reports out of public threads.

If a dependency is unavailable, run the closest local simulation and say exactly what was
simulated. For Cloud-only compatibility, ask a maintainer to run a separate private check.
Share only a sanitized result tied to the commit or package digest.

If a reviewer identifies a gap, reply in the thread with the missing scenario, result and
revision. Explain which earlier evidence still applies. The [review guide](REVIEW.md)
describes how to request another pass and resolve disagreements.

## How CI chooses jobs

Every PR runs the scope tests, reviewer checks, repository link and navigation checks,
and the required **CI Status**. CI compares the tested merge with its first parent.
Both paths of a rename count. An unknown input or unavailable comparison runs the full suite.

- Site changes validate the docs. Pages and snippets that may ship in the CLI also run its
  tests and package installation. Engineering pages run the mapping checks.
- CLI and API contract changes compile and test both contracts in the CLI job before
  testing the packaged CLI.
- SDK changes run packaging, parity and license checks. On Linux, parity tests the
  compiled Python SDK on CPython 3.12, 3.13 and 3.14. A second, parallel 3.12 job
  runs the additional Observation suites, including fork and re-arm checks with
  and without jemalloc. Both 3.12 jobs must pass. Each builds and verifies its own
  shipping extension before running the corresponding public SDK tests.
  The Python package's `README.md` and `PYPI.md` run only packaging and license checks.
- Native changes also run native qualification, including macOS and musl wheels. On a PR,
  a change only under `sdks/python/` skips it; its push to main and merge groups run it.
  A PR also skips the Intel Mac jobs, which every other selected native run includes.
  A later commit that selects no native suite does not repeat it, and a green run on
  that commit does not show native passed. Before a release, confirm native
  qualification passed on main for every SDK change since the previous release, with the
  platform results in [Releasing](RELEASING.md). For a PR only under
  `sdks/native/ruby/` the selector requests only gems. The native workflow runs both
  wheels and gems otherwise.
- Server crates and the root `Cargo.lock` run Rust, database and license checks. The native
  SDK keeps its own lock in `sdks/native/native`. Shared codec, language, toolchain and CI
  inputs run the full suite. `CODEOWNERS` changes run only the scope checks.

A selected job must succeed. CI Status also checks that every other job was skipped.
