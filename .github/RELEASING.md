# Rehearsing a release

Run the **Release** workflow manually on a reviewed commit. Enter the component tag matching its source version. A dispatch only creates a candidate. Download the candidate artifact, check the revision and filenames in `manifest.json`, compare the receipt hash against the job summary and run `sha256sum -c receipt && sha256sum -c SHA256SUMS` from the extracted directory.

| Product | Protected tag prefix | Environment | Destination |
| --- | --- | --- | --- |
| Node | struct-sdk-typescript-v | npm-node | @struct-ai/sdk |
| CLI | struct-cli-v | npm-cli | @struct-ai/cli |
| Native | struct-sdk-native-v | pypi-native | struct-sdk-native |
| Python | struct-sdk-python-v | pypi-python | struct-sdk |
| Server | struct-v | container | GHCR and Docker Hub |

## Before enabling publication

- Each npm and PyPI project needs its own trusted publisher for owner `struct-dot-ai`, repository `struct`, workflow `release.yml` and the exact environment above. Register them only at the approved handoff from the previous publisher. Never configure long-lived package tokens.
- Configure protected environments with the corresponding tag pattern and required reviewers with self-review prevented, so a release manager other than the person who published the release approves each upload. An administrator can set the reviewers with `.github/scripts/release_environments.sh <team>`. It shows the team's members, asks before applying and reads the settings back. Run it without a team to show the current settings. The plan job stops a release when any publishing environment lacks required reviewers or allows self-review. Confirm the source is public. No upload job can run in a private repository.
- Set `DOCKERHUB_REPOSITORY` to the approved namespace followed by `/struct`, and configure the container environment with `DOCKERHUB_USER` and a single-repository `DOCKERHUB_TOKEN`. GHCR uses the job's package permission.
- The CLI needs a standalone npm project in `cli/`. Check profile and command coverage before release.
- Validate candidate installs, image startup, upgrades, runtime attribution and platform results before approving a release. Keep the native version available on PyPI before building the Python SDK that pins it.

## After cutover approval

Publish a stable GitHub Release for one protected tag on a reviewed main commit. Publishing the release selects what to upload; no repository variables are involved. Pushing a tag alone never uploads. The job requires a matching source version and a successful main CI run on that commit (a main run replaced by a newer push has none; see [When you push another commit](VERIFYING.md#when-you-push-another-commit)). Another release manager compares the candidate with the release plan before approving the protected job. The person who published the release cannot approve it.

Only the upload jobs can request a registry identity. They receive the candidate by artifact ID, verify the checksums and complete file list, and never check out the project. npm stages under `candidate` and never moves npm's `latest`. PyPI stable files become available immediately. The image job copies one index, with its digest preserved, to the version tag in both registries. It also moves `latest` and `<major>.<minor>` to that digest unless a higher stable version already holds them, so a hotfix to an older series moves only that series. A rerun copies only the tags that differ and reads every tag back.

If verification fails, stop promotion. Inspect the registry's existing files and compare hashes with the retained candidate before retrying. A partial PyPI upload needs manual reconciliation against that candidate. Never recreate an occupied version, move a release tag, or silently skip mismatched files. Retain historical source and notices independently of Actions artifact expiry.

## Candidate checks and recovery

Manual dispatch builds a rehearsal candidate. A published GitHub Release builds a new candidate.
Approve only the artifact ID and receipt from **that release run**. Each run downloads its
candidate onto a fresh runner for verification.
Check the outcome job for the difference between a rehearsal, a blocked or incomplete
publication and successful registry readback.

For the CLI, review the independent Cloud check for that exact package before approving
`npm-cli`. Reject the upload if evidence is missing or the package differs. This GitHub
approval is the only manual upload step. No one needs to copy a receipt into a variable.
The upload job takes the artifact ID and receipt checksum directly from the candidate job.
It stops before upload if either is missing or invalid, or if the downloaded files fail
verification. The workflow checks the package, not the Cloud result.

The imported versions may already exist in a registry with earlier license terms. Keep those
files intact. Before preparing a new native release, choose an unused version and update the
Python pin, native manifests, and lockfiles together. Verify the compiled and fallback wheels
in CI. Publish native first and compare the complete 19-wheel registry inventory with the
receipt. Then rehearse Python against that public dependency.

A stable npm version published with the candidate tag is publicly installable and can satisfy
version ranges immediately. Verify the candidate tag, integrity and unchanged latest tag.
Metadata can appear before the archive is downloadable. After npm accepts an upload, the
workflow checks the exact version up to 40 times, 15 seconds apart, for at most ten minutes.
It waits for `candidate` and the public archive. Unexpected integrity, archive URL, `latest`
or downloaded bytes fail verification. A timeout does not mean the version is free.

**Verify npm without publishing again.** Never rerun the publishing job to repeat readback.
In a clean temporary directory without credentials, verify the original release attempt's
artifact ID, receipt, checksums, revision, tag and single expected archive as above.
Set `RUNNER_TEMP` to a new empty directory and save the `latest_before_publish` JSON from
the job summary as `$RUNNER_TEMP/before.json`. Never use the current tag as the baseline.
On Linux, run only the reviewed **Verify the public npm candidate without publishing again**
shell block from `release.yml` with a ten-minute timeout. Record the result separately
from the original run. If evidence is missing or readback still fails, stop promotion and
reconcile with npm. Verify provenance and a clean exact-version install before promotion.

For images, verify the OCI archive and boot both architectures before either registry receives
a copy. Check both destinations before the first write. Two registries cannot update atomically.
If only one upload succeeds, keep the original archive, manifest, checksums and receipt together.
Compare the uploaded digest with the receipt and finish the missing copy from those exact bytes
under the same release approval. Do not rebuild or overwrite an occupied version.
