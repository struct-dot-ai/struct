"""Test publication outcomes and archive validation without publishing."""

import base64
import hashlib
import io
import json
import os
import shutil
import subprocess
import tarfile
import tempfile
import textwrap
import tomllib
import unittest
from pathlib import Path

import release
import release_image

WORKFLOW = Path(".github/workflows/release.yml").read_text()


class CliHandoff(unittest.TestCase):
    def test_only_the_verified_release_candidate_reaches_npm(self):
        npm = WORKFLOW.split("\n  npm:\n")[1].split("\n  pypi:\n")[0]
        self.assertNotIn("CLI_APPROVED_RECEIPT", WORKFLOW)
        self.assertIn("github.event_name == 'release'", npm)
        self.assertIn("needs.verify.result == 'success'", npm)
        self.assertIn("environment: npm-${{ needs.plan.outputs.product }}", npm)
        self.assertIn("--tag candidate", npm)
        before_publish = npm.split("      - name: Publish through npm")[0]
        guard, download = before_publish.split("      - uses: actions/download-artifact@")
        self.assertIn("if: needs.plan.outputs.product == 'cli'", guard)
        self.assertIn("ARTIFACT_ID: ${{ needs.candidate.outputs.artifact }}", guard)
        self.assertIn("CHECKSUM: ${{ needs.candidate.outputs.checksum }}", guard)
        self.assertIn("artifact-ids: ${{ needs.candidate.outputs.artifact }}", download)
        self.assertIn("CHECKSUM: ${{ needs.candidate.outputs.checksum }}", download)
        check_outputs = textwrap.dedent(guard.split("run: |\n")[1])
        check_files = textwrap.dedent(download.split("run: |\n")[1].split("      - uses:")[0])

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tag = "struct-cli-v1.2.3"
            sha = "a" * 40
            archive = "dist/struct-ai-cli-1.2.3.tgz"
            (root / "dist").mkdir()
            (root / archive).write_bytes(b"tested archive")
            (root / "manifest.json").write_text(json.dumps({"tag": tag, "revision": sha}))

            def digest(name):
                return hashlib.sha256((root / name).read_bytes()).hexdigest()

            (root / "SHA256SUMS").write_text(f"{digest(archive)}  {archive}\n")
            (root / "receipt").write_text(
                "".join(f"{digest(name)}  {name}\n" for name in ("manifest.json", "SHA256SUMS"))
            )
            env = dict(ARTIFACT_ID="123", CHECKSUM=digest("receipt"), GITHUB_SHA=sha, GITHUB_REF_NAME=tag)

            def run(script, expected, **changes):
                result = subprocess.run(
                    ["bash", "-c", script], cwd=root, env={**env, **changes}, capture_output=True
                )
                self.assertEqual(result.returncode == 0, expected, result)

            run(check_outputs, True)
            for invalid in ("", "0", "123,456"):
                run(check_outputs, False, ARTIFACT_ID=invalid)
            for invalid in ("", "bad"):
                run(check_outputs, False, CHECKSUM=invalid)
            run(check_files, True)
            run(check_files, False, CHECKSUM="0" * 64)
            run(check_files, False, GITHUB_SHA="b" * 40)
            run(check_files, False, GITHUB_REF_NAME="struct-cli-v1.2.4")
            for name in ("receipt", "manifest.json", "SHA256SUMS", archive):
                with self.subTest(file=name):
                    path = root / name
                    original = path.read_bytes()
                    path.unlink()
                    run(check_files, False)
                    path.write_bytes(original + b"changed")
                    run(check_files, False)
                    path.write_bytes(original)
            (root / "dist/extra.tgz").touch()
            run(check_files, False)


class NpmReadback(unittest.TestCase):
    def run_steps(self, product, scenario, expected):
        npm_job = WORKFLOW.split("\n  npm:\n")[1].split("\n  pypi:\n")[0]
        steps = npm_job.split("      - name: Publish through npm trusted publishing")[1].split("\n      - name: ")
        self.assertEqual(len(steps), 2)
        self.assertIn("timeout-minutes: 10", steps[1])
        name = f"@struct-ai/{product}"
        data = b"sealed archive"
        archive_url = f"https://registry.npmjs.org/{name}/-/{product}-1.2.3.tgz"
        metadata = {
            "dist.integrity": "sha512-" + base64.b64encode(hashlib.sha512(data).digest()).decode(),
            "dist.tarball": archive_url,
            "dist-tags": {"latest": "1.2.2", "candidate": "1.2.3"},
        }
        if scenario == "integrity":
            metadata["dist.integrity"] = "sha512-other"
        if scenario == "url":
            metadata["dist.tarball"] = "https://example.invalid/other.tgz"
        if scenario == "latest":
            metadata["dist-tags"]["latest"] = "1.2.3"
        if scenario == "stale":
            metadata["dist-tags"]["candidate"] = "1.2.1"
        stub = r"""
        sleep() { echo "$(( $(<elapsed) + $1 ))" > elapsed; }
        npm() {
          case "$1" in
            --version) echo 11.19.1 ;;
            publish) echo "$2" >> uploads; [[ $scenario != refused ]] ;;
            view)
              if [[ $2 == "$package" && $3 == dist-tags ]]; then
                echo '{"latest":"1.2.2"}'
                return
              fi
              [[ $2 == "$package@1.2.3" ]] || return 1
              echo read >> reads
              if [[ $scenario == delayed && $(<elapsed) -lt 187 ]]; then
                echo 'npm error E404' >&2
                return 1
              fi
              if [[ $scenario == delayed && $(<elapsed) -lt 240 ]]; then
                jq '."dist-tags".candidate = "1.2.1"' metadata.json
              else
                cat metadata.json
              fi ;;
            *) return 1 ;;
          esac
        }
        curl() {
          echo get >> gets
          [[ " $* " == *" $archive_url "* ]] || return 1
          if [[ $scenario == absent || ($scenario == delayed && $(<elapsed) -lt 534) ]]; then
            echo 'curl: (22) HTTP 404' >&2
            return 22
          fi
          if [[ $scenario == oversized ]]; then
            return 63
          elif [[ $scenario == corrupt ]]; then
            printf 'other archive!' > "${!#}"
          else
            cp dist/*.tgz "${!#}"
          fi
        }
        """
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = f"dist/struct-ai-{product}-1.2.3.tgz"
            (root / "dist").mkdir()
            (root / archive).write_bytes(data)
            (root / "manifest.json").write_text(json.dumps({"name": name, "version": "1.2.3"}))
            (root / "metadata.json").write_text(json.dumps(metadata))
            (root / "elapsed").write_text("0")
            for step in steps:
                result = subprocess.run(
                    ["bash", "-c", stub + textwrap.dedent(step.split("run: |\n")[1])],
                    cwd=tmp,
                    env=dict(
                        RUNNER_TEMP=tmp, GITHUB_STEP_SUMMARY=os.devnull, scenario=scenario,
                        package=name, archive_url=archive_url,
                    ),
                    capture_output=True, text=True, timeout=15,
                )
                if result.returncode:
                    break
            self.assertEqual((root / "uploads").read_text().splitlines(), ["./" + archive])
            self.assertEqual(result.returncode, expected, result)
            reads = (root / "reads").read_text().count("read") if (root / "reads").exists() else 0
            gets = (root / "gets").read_text().count("get") if (root / "gets").exists() else 0
            return reads, gets

    def test_waits_for_version_then_archive_without_republishing(self):
        for product in ("sdk", "cli"):
            with self.subTest(product=product):
                reads, gets = self.run_steps(product, "delayed", 0)
                self.assertEqual((reads, gets), (37, 21))

    def test_stops_on_mismatches_and_bounds_stale_reads(self):
        self.assertEqual(self.run_steps("sdk", "refused", 1), (0, 0))
        for scenario in ("integrity", "latest", "url"):
            with self.subTest(scenario=scenario):
                self.assertEqual(self.run_steps("sdk", scenario, 1), (1, 0))
        self.assertEqual(self.run_steps("cli", "corrupt", 1), (1, 1))
        self.assertEqual(self.run_steps("cli", "oversized", 1), (1, 1))
        self.assertEqual(self.run_steps("cli", "stale", 1), (40, 0))
        self.assertEqual(self.run_steps("sdk", "absent", 1), (40, 40))


class ReleaseOutcome(unittest.TestCase):
    def outcome(self, expected, event="release", **changes):
        program = textwrap.dedent(
            WORKFLOW.split("  outcome:\n")[1].split("run: |\n")[1]
        )
        env = dict(
            os.environ,
            GITHUB_STEP_SUMMARY=os.devnull,
            GITHUB_EVENT_NAME=event,
            GITHUB_REF_NAME="tag",
            GITHUB_SHA="sha",
            PRODUCT="node",
            WRITERS="skipped:skipped:skipped",
            BUILT="success",
            VERIFIED="success",
        )
        result = subprocess.run(
            ["bash", "-c", program],
            env={**env, **changes},
            check=False,
            capture_output=True,
        )
        self.assertEqual(result.returncode, expected, result)

    def test_dispatch_never_writes(self):
        self.outcome(0, event="workflow_dispatch")
        self.outcome(1, event="workflow_dispatch", WRITERS="success:skipped:skipped")
        self.outcome(1, event="workflow_dispatch", VERIFIED="failure")

    def test_npm_receives_a_local_archive_not_a_github_shorthand(self):
        publish = next(line for line in WORKFLOW.splitlines() if line.strip().startswith("npm publish "))
        for name in ("struct-ai-sdk-1.2.3.tgz", "struct-ai-cli-1.2.3.tgz"):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as tmp:
                dist = Path(tmp) / "dist"
                dist.mkdir()
                (dist / name).touch()
                argument = subprocess.check_output(
                    ["bash", "-c", 'npm() { printf "%s" "$2"; }\n' + publish],
                    cwd=tmp,
                    text=True,
                )
                self.assertEqual(argument, f"./dist/{name}")

    def test_release_requires_one_correct_writer(self):
        # A published release always publishes; no writer is a blocked release.
        self.outcome(1)
        self.outcome(1, VERIFIED="failure")
        self.outcome(1, WRITERS="success:skipped:success")
        self.outcome(1, WRITERS="failure:skipped:skipped")
        writers = {
            "node": "success:skipped:skipped",
            "cli": "success:skipped:skipped",
            "python": "skipped:success:skipped",
            "native": "skipped:success:skipped",
            "image": "skipped:skipped:success",
        }
        for p, states in writers.items():
            self.outcome(0, PRODUCT=p, WRITERS=states)
            for other in set(writers.values()) - {states}:
                self.outcome(1, PRODUCT=p, WRITERS=other)

    def test_every_publishing_environment_requires_another_reviewer(self):
        program = textwrap.dedent(
            WORKFLOW.split("Require another person's approval in every publishing environment")[1]
            .split("run: |\n", 1)[1]
            .split("\n\n", 1)[0]
        )
        environments = program.split("for environment in ", 1)[1].split(";", 1)[0].split()
        # The guard covers the environment of every product a release tag can select.
        self.assertIn("environment: npm-${{ needs.plan.outputs.product }}", WORKFLOW)
        self.assertIn("environment: pypi-${{ needs.plan.outputs.product }}", WORKFLOW)
        self.assertIn("environment: container\n", WORKFLOW)
        publishing = {"node": "npm", "cli": "npm", "python": "pypi", "native": "pypi"}
        self.assertEqual(
            sorted(environments),
            sorted(
                f"{publishing[product]}-{product}" if product in publishing else "container"
                for product, _, _ in release.PRODUCTS.values()
            ),
        )
        gate = {
            "type": "required_reviewers",
            "prevent_self_review": True,
            "reviewers": [{"type": "Team", "reviewer": {"slug": "example"}}],
        }
        branch = {"type": "branch_policy"}
        # GitHub's API stub: one JSON file per environment; a missing file is a failed request.
        stub = 'gh() { cat "$2" 2>/dev/null || { echo "HTTP 404" >&2; return 1; }; }\n'
        for label, change, expected in (
            ("configured", {}, 0),
            ("admin bypass is not checked", {"can_admins_bypass": True}, 0),
            ("self-review allowed", {"protection_rules": [{**gate, "prevent_self_review": False}, branch]}, 1),
            ("no reviewers", {"protection_rules": [{**gate, "reviewers": []}]}, 1),
            ("no reviewer rule", {"protection_rules": [branch]}, 1),
            ("no rules", {"protection_rules": []}, 1),
            ("unreadable", None, 1),
        ):
            for broken in environments:
                with self.subTest(label=label, environment=broken), tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    for environment in environments:
                        body = {"name": environment, "can_admins_bypass": False, "protection_rules": [gate, branch]}
                        if environment == broken:
                            if change is None:
                                continue
                            body.update(change)
                        path = root / "repos/struct-dot-ai/struct/environments" / environment
                        path.parent.mkdir(parents=True, exist_ok=True)
                        path.write_text(json.dumps(body))
                    result = subprocess.run(
                        ["bash", "-c", stub + program],
                        cwd=root,
                        env=dict(os.environ, GITHUB_REPOSITORY="struct-dot-ai/struct"),
                        capture_output=True,
                        check=False,
                    )
                    self.assertEqual(result.returncode, expected, result)
                    if expected:
                        self.assertIn(f"Environment {broken} must".encode(), result.stdout)

    def test_pypi_requires_one_available_file_per_receipt_entry(self):
        program = textwrap.dedent(
            WORKFLOW.split("  pypi:\n")[1].split("  image:\n")[0].split("run: |\n")[-1]
        )
        # Exercise the workflow's retry loop and jq against local registry responses.
        program = "curl() { cat response.json; }\nsleep() { :; }\n" + program
        name = "sdk-1.0.0-py3-none-any.whl"
        digest = "1" * 64
        file = {"filename": name, "digests": {"sha256": digest}, "yanked": False}
        wrong = {**file, "digests": {"sha256": "2" * 64}}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "manifest.json").write_text(
                json.dumps({"name": "sdk", "version": "1.0.0", "files": {name: digest}})
            )
            for files, expected in (
                ([file], 0),
                ([], 1),
                ([wrong], 1),
                ([wrong, file], 1),
                ([{**file, "yanked": True}], 1),
            ):
                with self.subTest(files=files):
                    (root / "response.json").write_text(json.dumps({"urls": files}))
                    result = subprocess.run(
                        ["bash", "-c", program],
                        cwd=root,
                        capture_output=True,
                        check=False,
                    )
                    self.assertEqual(result.returncode, expected, result)

    def test_preflight_second_registry_before_writing(self):
        program = textwrap.dedent(
            WORKFLOW.split("  image:\n")[1]
            .split("  outcome:\n")[0]
            .split("run: |\n")[-1]
        )
        script = """
        skopeo() {
          case $1 in
            login) cat > /dev/null; touch "$3" ;;
            inspect) if [[ "$5" == docker://ghcr.io/* ]]; then echo 'manifest unknown' >&2; return 1; fi; echo conflict ;;
            copy) touch copied ;;
          esac
        }
        """
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "manifest.json").write_text(
                json.dumps({"index": "sha256:" + "0" * 64})
            )
            run = subprocess.run(
                ["bash", "-c", textwrap.dedent(script) + program],
                cwd=root,
                env=dict(
                    os.environ,
                    RUNNER_TEMP=tmp,
                    HUB="example/struct",
                    VERSION="1.0.0",
                    PRERELEASE="false",
                    GH_TOKEN="example",
                    HUB_TOKEN="example",
                    HUB_USER="user",
                    GITHUB_ACTOR="user",
                ),
                check=False,
                capture_output=True,
            )
            self.assertNotEqual(run.returncode, 0)
            self.assertIn(b"FAILED", run.stdout)
            self.assertFalse((root / "copied").exists())


class ImageTags(unittest.TestCase):
    """Run the image writer against a file-backed registry: one file per tag holds its index."""

    REGISTRY = textwrap.dedent(
        """
        skopeo() {
          local command=$1 ref; shift
          ref=${*: -1}; ref=${ref#docker://}
          case $command in
            login) cat > /dev/null; touch "$2" ;;
            list-tags)
              [[ -d "registry/$ref" ]] || { echo 'repository name not known' >&2; return 1; }
              ls "registry/$ref" | jq -R . | jq -s '{Tags: .}' ;;
            inspect)
              [[ -f "registry/${ref%:*}/${ref##*:}" ]] || { echo 'manifest unknown' >&2; return 1; }
              cat "registry/${ref%:*}/${ref##*:}" ;;
            copy)
              mkdir -p "registry/${ref%:*}"
              cp dist/index.json "registry/${ref%:*}/${ref##*:}"
              if [[ "$ref" == *":${IGNORE_WRITE:-none}" ]]; then echo stale > "registry/${ref%:*}/${ref##*:}"; fi
              echo "$ref" >> copies ;;
          esac
        }
        """
    )
    REPOS = ("ghcr.io/struct-dot-ai/struct", "docker.io/example/struct")

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / "dist").mkdir()
        self.program = textwrap.dedent(
            WORKFLOW.split("  image:\n")[1].split("  outcome:\n")[0].split("run: |\n")[-1]
        )

    def tags(self, repo):
        folder = self.root / "registry" / repo
        return {p.name: p.read_text() for p in folder.iterdir()} if folder.exists() else {}

    def publish(self, version, image=None, prerelease="false", ignore_write="none"):
        index = json.dumps({"manifests": [], "image": image or version})
        (self.root / "dist/index.json").write_text(index)
        digest = "sha256:" + hashlib.sha256(index.encode()).hexdigest()
        (self.root / "manifest.json").write_text(json.dumps({"index": digest}))
        (self.root / "copies").unlink(missing_ok=True)
        result = subprocess.run(
            ["bash", "-c", self.REGISTRY + self.program],
            cwd=self.root,
            env=dict(
                os.environ, RUNNER_TEMP=str(self.root), HUB="example/struct", VERSION=version,
                PRERELEASE=prerelease, IGNORE_WRITE=ignore_write, GH_TOKEN="example", HUB_TOKEN="example", HUB_USER="user",
                GITHUB_ACTOR="user",
            ),
            capture_output=True,
            text=True,
            check=False,
        )
        copies = (self.root / "copies").read_text().split() if (self.root / "copies").exists() else []
        return result, index, copies

    def assert_tags(self, expected):
        for repo in self.REPOS:
            self.assertEqual(self.tags(repo), expected, repo)

    def test_releases_move_latest_and_their_series_to_the_highest_version(self):
        result, first, copies = self.publish("0.1.0")
        self.assertEqual(result.returncode, 0, result)
        self.assert_tags({"0.1.0": first, "0.1": first, "latest": first})
        self.assertEqual(result.stdout.count("published.json: OK"), 6)

        result, second, _ = self.publish("0.1.1")
        self.assertEqual(result.returncode, 0, result)
        self.assert_tags({"0.1.0": first, "0.1.1": second, "0.1": second, "latest": second})

        result, minor, _ = self.publish("0.10.0")
        self.assertEqual(result.returncode, 0, result)
        # A hotfix to an older series moves only that series, never latest.
        result, hotfix, _ = self.publish("0.1.5")
        self.assertEqual(result.returncode, 0, result)
        self.assertEqual(result.stdout.count("published.json: OK"), 4)
        # Versions compare as numbers: 0.9.1 is older than 0.10.0.
        result, older, _ = self.publish("0.9.1")
        self.assertEqual(result.returncode, 0, result)
        self.assert_tags({
            "0.1.0": first, "0.1.1": second, "0.10.0": minor, "0.1.5": hotfix, "0.9.1": older,
            "0.1": hotfix, "0.9": older, "0.10": minor, "latest": minor,
        })
        # A late release below its series' highest version leaves the series tag alone.
        result, late, _ = self.publish("0.1.2")
        self.assertEqual(result.returncode, 0, result)
        for repo in self.REPOS:
            self.assertEqual(self.tags(repo)["0.1.2"], late)
            self.assertEqual(self.tags(repo)["0.1"], hotfix)
            self.assertEqual(self.tags(repo)["latest"], minor)

    def test_a_rerun_copies_nothing_and_still_verifies_every_tag(self):
        self.publish("0.1.0")
        result, first, copies = self.publish("0.1.0")
        self.assertEqual(result.returncode, 0, result)
        self.assertEqual(copies, [])
        self.assertEqual(result.stdout.count("published.json: OK"), 6)
        self.assert_tags({"0.1.0": first, "0.1": first, "latest": first})

    def test_a_rerun_finishes_moving_tags_a_failed_run_left_behind(self):
        self.publish("0.1.0")
        _, second, _ = self.publish("0.1.1")
        latest = self.root / "registry" / self.REPOS[1] / "latest"
        latest.write_text("stale")
        result, _, copies = self.publish("0.1.1")
        self.assertEqual(result.returncode, 0, result)
        self.assertEqual(copies, [self.REPOS[1] + ":latest"])
        self.assertEqual(latest.read_text(), second)

    def test_the_readback_checks_every_moved_tag(self):
        for tag in ("0.1.0", "0.1", "latest"):
            with self.subTest(tag=tag):
                shutil.rmtree(self.root / "registry", ignore_errors=True)
                result, _, _ = self.publish("0.1.0", ignore_write=tag)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("FAILED", result.stdout)

    def test_a_prerelease_or_an_occupied_version_writes_nothing(self):
        result, _, copies = self.publish("0.1.0", prerelease="true")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(copies, [])
        self.assert_tags({})
        _, first, _ = self.publish("0.1.0")
        result, _, copies = self.publish("0.1.0", image="different bytes")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("FAILED", result.stdout)
        self.assertEqual(copies, [])
        self.assert_tags({"0.1.0": first, "0.1": first, "latest": first})


class Archive(unittest.TestCase):
    def bundle(
        self, missing=False, wrong_arch=False, corrupt=False, statement_change=None
    ):
        data = io.BytesIO()
        blobs = {}

        def add(obj):
            body = json.dumps(obj).encode()
            key = hashlib.sha256(body).hexdigest()
            blobs["blobs/sha256/" + key] = body
            return {"digest": "sha256:" + key, "size": len(body)}

        manifests = []
        for arch in ("amd64", "arm64"):
            platform = {"os": "linux", "architecture": arch}
            config = add({**platform, "architecture": "arm64" if wrong_arch else arch})
            image = add({"config": config, "layers": [add({"layer": arch})]})
            manifests.append({**image, "platform": platform})
            layers = []
            for kind in (
                "https://spdx.dev/Document",
                "https://slsa.dev/provenance/v0.2",
            ):
                if missing and "slsa" in kind:
                    continue
                statement = {
                    "_type": "https://in-toto.io/Statement/v0.1",
                    "predicateType": kind,
                    "subject": [
                        {"name": "image", "digest": {"sha256": image["digest"][7:]}}
                    ],
                    "predicate": {"SPDXID": "SPDXRef-DOCUMENT"}
                    if "spdx" in kind
                    else {"builder": {"id": "fixture"}},
                }
                if statement_change and arch == "arm64" and "spdx" in kind:
                    statement.update(statement_change)
                layers.append(
                    {
                        **add(statement),
                        "mediaType": "application/vnd.in-toto+json",
                        "annotations": {"in-toto.io/predicate-type": kind},
                    }
                )
            manifests.append(
                {
                    **add({"config": add({}), "layers": layers}),
                    "annotations": {
                        "vnd.docker.reference.type": "attestation-manifest",
                        "vnd.docker.reference.digest": image["digest"],
                    },
                }
            )
        index = {"manifests": manifests}
        blobs["index.json"] = json.dumps({"manifests": [add(index)]}).encode()
        if corrupt:
            blobs[next(iter(blobs))] = b"altered"
        with tarfile.open(fileobj=data, mode="w") as t:
            for path, body in blobs.items():
                item = tarfile.TarInfo(path)
                item.size = len(body)
                t.addfile(item, io.BytesIO(body))
        return data.getvalue(), json.dumps(index).encode()

    def validate(self, **options):
        archive, index = self.bundle(**options)
        with tempfile.TemporaryDirectory() as base:
            path = Path(base) / "struct.oci"
            path.write_bytes(archive)
            release_image.validate(path, index)

    def test_export_names_the_image_without_publishing(self):
        command = WORKFLOW.split("Export one multi-platform OCI index", 1)[1]
        command = command.split("docker buildx build ", 1)[1].split("skopeo inspect", 1)[0]
        result = subprocess.run(
            ["bash", "-eu", "-c", 'printf "%s\n" ' + command],
            env=dict(os.environ, TAG="struct-v1.2.3", GITHUB_SHA="a" * 40),
            check=True,
            capture_output=True,
            text=True,
        )
        args = result.stdout.splitlines()
        self.assertEqual(args[args.index("--tag") + 1], "ghcr.io/struct-dot-ai/struct:1.2.3")
        self.assertEqual(args[args.index("--output") + 1], "type=oci,dest=dist/struct.oci")
        self.assertNotIn("--push", args)

    def test_statement_must_describe_the_referenced_platform(self):
        for change in (
            {"subject": []},
            {"subject": [{"name": "image", "digest": {"sha256": "0" * 64}}]},
            {"predicateType": "https://slsa.dev/provenance/v0.2"},
            {"predicate": None},
            {"_type": "unrelated"},
        ):
            with (
                self.subTest(change=change),
                self.assertRaisesRegex(ValueError, "statement"),
            ):
                self.validate(statement_change=change)
        # BuildKit SBOMs may be larger than the index or manifest size limit.
        self.validate(statement_change={"predicate": {"description": "x" * 4_000_000}})

    def test_image_receipt_and_downloaded_bytes(self):
        def run_block(start, end):
            return textwrap.dedent(
                WORKFLOW.split(start, 1)[1].split(end, 1)[0].split("run: |\n", 1)[1]
            )

        seal = run_block("      - id: seal\n", "      - id: bundle")
        verify = run_block("      - name: Rehearse the handoff", "      - uses:")
        writer = run_block("  image:\n", "      - run: sudo")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for path in (".github", "crates"):
                (root / path).symlink_to(Path(path).resolve())
            dist = root / "dist"
            dist.mkdir()
            archive, index = self.bundle()
            (dist / "index.json").write_bytes(index)
            image = dist / "struct.oci"
            version = tomllib.loads(
                Path("crates/struct-server/Cargo.toml").read_text()
            )["package"]["version"]
            tag = "struct-v" + version
            outputs = root / "outputs"
            env = dict(
                os.environ,
                TAG=tag,
                GITHUB_REF_NAME=tag,
                GITHUB_SHA="a" * 40,
                GITHUB_OUTPUT=str(outputs),
                GITHUB_STEP_SUMMARY=os.devnull,
            )

            def run(script, success):
                result = subprocess.run(
                    ["bash", "-c", script],
                    cwd=root,
                    env=env,
                    capture_output=True,
                    check=False,
                )
                self.assertEqual(result.returncode == 0, success, result)

            image.write_bytes(self.bundle(statement_change={"subject": []})[0])
            run(seal, False)
            self.assertFalse(outputs.exists())
            image.write_bytes(archive)
            run(seal, True)
            env["CHECKSUM"] = outputs.read_text().strip().split("=")[1]
            for step, script in (("verify", verify), ("image", writer)):
                with self.subTest(step=step):
                    run(script, True)
                    image.write_bytes(archive + b"changed")
                    run(script, False)
                    image.write_bytes(archive)
                    (dist / "extra").touch()
                    run(script, False)
                    (dist / "extra").unlink()
                    receipt = root / "receipt"
                    original = receipt.read_bytes()
                    receipt.write_bytes(original + b"changed")
                    run(script, False)
                    receipt.write_bytes(original)

    def test_archive(self):
        self.validate()
        for condition in ("missing", "wrong_arch", "corrupt"):
            with self.assertRaises(ValueError):
                self.validate(**{condition: True})
