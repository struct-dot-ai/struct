import io
import json
import os
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path

import ci_scope
import release
import release_archives as archives
from test_release_archives import node_files, python_files, write_tar, write_wheel


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.dist = Path(directory.name)
        self.sha = "b" * 40

    def test_reject_tags(self):
        for tag in (
            "v1.2.3",
            "struct-v01.2.3",
            "struct-v1.0.0-rc",
            "struct-v1.2.3\n",
            "struct-sdk-typescript-v9999.1.0",
        ):
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                release.plan(tag)

    def test_node(self):
        source = Path("sdks/node")
        package = json.loads((source / "package.json").read_bytes())
        tag = "struct-sdk-typescript-v" + package["version"]
        info = release.plan(tag)
        archive = self.dist / f"struct-ai-sdk-{info['version']}.tgz"
        write_tar(archive, node_files())
        first = release.stage(info, self.sha, self.dist)
        self.assertEqual(first["revision"], self.sha)
        self.assertEqual(list(first["files"]), [archive.name])
        with archive.open("ab") as f:
            f.write(b"modified")
        self.assertNotEqual(release.stage(info, self.sha, self.dist), first)
        (self.dist / "extra").touch()
        with self.assertRaisesRegex(ValueError, "unexpected candidate"):
            release.stage(info, self.sha, self.dist)

    def test_cli_tag(self):
        cli = self.dist / "cli"
        cli.mkdir()
        (cli / "package.json").write_text('{"name":"@struct-ai/cli","version":"7.0.0"}')
        self.assertEqual(release.plan("struct-cli-v7.0.0", self.dist)["product"], "cli")
        with self.assertRaises(ValueError):
            release.plan("struct-cli-v6.2.0", self.dist)

    def test_ambiguous_package(self):
        with tarfile.open(self.dist / "bad.tgz", "w:gz") as tar:
            for _ in range(2):
                tar.addfile(tarfile.TarInfo("package/package.json"), io.BytesIO())
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            release.verify_package(self.dist / "bad.tgz", "@struct-ai/cli", "7.0.0")

    def test_python_pin(self):
        version = archives.project(archives.PYTHON)["version"]
        info = release.plan("struct-sdk-python-v" + version)
        wheel = self.dist / f"struct_sdk-{version}-py3-none-any.whl"
        key = f"struct_sdk-{version}.dist-info/METADATA"
        files = python_files(info)
        write_wheel(wheel, files)
        release.verify_package(wheel, info["name"], version)
        pin = ("==" + archives.project(archives.NATIVE)["version"]).encode()
        for replacement in [b"", b">=0.2.4", b"==9.9.9"]:
            with self.subTest(replacement=replacement):
                write_wheel(wheel, {**files, key: files[key].replace(pin, replacement)})
                with self.assertRaisesRegex(ValueError, "exact native"):
                    release.verify_package(wheel, info["name"], version)

    def test_native_partial(self):
        with self.assertRaisesRegex(ValueError, "wheel set"):
            release.stage(
                {"name": "struct-sdk-native", "product": "native", "version": "1.2.3"},
                self.sha,
                self.dist,
            )

    def test_platforms(self):
        def index(*arches):
            return json.dumps(
                {
                    "manifests": [
                        {"platform": {"os": "linux", "architecture": a}} for a in arches
                    ]
                }
            ).encode()

        self.assertTrue(
            release.check_index(index("amd64", "arm64")).startswith("sha256:")
        )
        for values in [("amd64",), ("amd64", "amd64"), ("amd64", "arm64", "386")]:
            with self.assertRaises(ValueError):
                release.check_index(index(*values))

    def test_scope(self):
        for path in ("docs/changelog/node.mdx", "docs/downloads/file.zip", "docs-tests/check_guides.py"):
            self.assertEqual(ci_scope.scope([path]), {"docs"})
        for path in ("docs/self-hosting/keys.md", "docs/snippets/input.mdx", "docs/quickstart.mdx"):
            self.assertEqual(ci_scope.scope([path]), {"docs", "cli"})
        self.assertEqual(ci_scope.scope([".github/reviewer/run.py"]), set())
        self.assertEqual(ci_scope.scope(["crates/struct-api/Cargo.toml"]), {"rust", "stores", "licenses", "cli"})
        self.assertIn("cli", ci_scope.scope(["crates/struct-api/contract/openapi.json"]))
        self.assertEqual(ci_scope.scope(["sdks/node/test.ts"]), {"sdk", "parity", "licenses"})
        self.assertEqual(ci_scope.scope(["sdks/python/uv.lock"]), {"sdk", "parity", "licenses"})
        for event in ("push", "merge_group"):
            self.assertEqual(ci_scope.scope(["sdks/python/uv.lock"], event), {"sdk", "parity", "native", "licenses"})
            self.assertEqual(ci_scope.scope(["sdks/python/README.md"], event), {"sdk", "licenses"})
        self.assertEqual(ci_scope.scope(["sdks/native/native/Cargo.lock"]), {"sdk", "parity", "native", "licenses"})
        self.assertEqual(ci_scope.scope(["sdks/python/src/struct_sdk/core.py", "sdks/native/pyproject.toml"]),
                         {"sdk", "parity", "native", "licenses"})
        for path in ("sdks/python/README.md", "sdks/python/PYPI.md"):
            self.assertEqual(ci_scope.scope([path, "docs/observability/instrumentation/python.mdx"]),
                             {"docs", "cli", "sdk", "licenses"})
        self.assertIn("native", ci_scope.scope(["sdks/native/README.md"]))
        self.assertEqual(ci_scope.scope(["contracts/cli/core.json"]), {"cli", "rust"})
        self.assertEqual(ci_scope.scope(["web/app/src/App.tsx", "web/pnpm-lock.yaml"]), {"web"})
        for path in (
            "contracts/sil/schema", "crates/sil-core/src/lib.rs", "rust-toolchain.toml",
            ".github/workflows/ci.yml", "new-directory/input",
        ):
            self.assertEqual(ci_scope.scope([path]), ci_scope.ALL)
        for event in ("pull_request", "push", "merge_group"):
            self.assertEqual(ci_scope.scope(["Cargo.lock"], event), {"rust", "stores", "licenses"})
        self.assertEqual(ci_scope.scope(["Cargo.lock", "crates/struct-store/src/lib.rs"]), {"rust", "stores", "licenses"})
        for shared in ("crates/sil-core/Cargo.toml", "crates/struct-observation-codec/src/lib.rs"):
            self.assertEqual(ci_scope.scope(["Cargo.lock", shared]), ci_scope.ALL)
        self.assertEqual(ci_scope.scope(["Cargo.lock", "sdks/native/native/Cargo.lock"]),
                         {"rust", "stores", "licenses", "sdk", "parity", "native"})
        self.assertEqual(ci_scope.scope([".github/CODEOWNERS"]), set())
        self.assertEqual(ci_scope.scope([".github/CODEOWNERS", "cli/src/index.ts"]), {"cli"})

    def test_workflow_scope(self):
        cases = {
            "struct-review.yml": set(),
            "licenses.yml": {"licenses"},
            "integration.yml": {"stores"},
            "sdk-integration.yml": {"parity"},
            "sdk-rehearsal.yml": {"sdk"},
            "native-wheels.yml": {"native"},
            "release.yml": set(),
            "python-newest-packages.yml": set(),
            "ci.yml": ci_scope.ALL,
            "unknown.yml": ci_scope.ALL,
        }
        for name, expected in cases.items():
            with self.subTest(name=name):
                self.assertEqual(ci_scope.scope([f".github/workflows/{name}"]), expected)

        review = ".github/workflows/struct-review.yml"
        policy = ".github/PR_REVIEW_POLICY.md"
        self.assertEqual(ci_scope.scope([review, policy, ".github/reviewer/README.md"]), set())
        self.assertEqual(ci_scope.scope([policy, "cli/src/index.ts"]), {"cli"})
        self.assertEqual(ci_scope.scope([policy, ".github/scripts/ci_scope.py"]), ci_scope.ALL)
        self.assertEqual(ci_scope.scope([review, "cli/src/index.ts"]), {"cli"})
        self.assertEqual(ci_scope.scope([".github/workflows/integration.yml", review,
                                         ".github/workflows/licenses.yml"]), {"stores", "licenses"})
        release = ".github/workflows/release.yml"
        release_test = ".github/scripts/test_release_delivery.py"
        self.assertEqual(ci_scope.scope([release, release_test, ".github/RELEASING.md"]), set())
        self.assertEqual(ci_scope.scope([".github/scripts/release_environments.sh",
                                         ".github/scripts/test_release_environments.py"]), set())
        for unknown in (".github/scripts/test_release_helpers/helper.py", ".github/scripts/test_release.sh",
                        ".github/scripts/test_release-helper.py", ".github/scripts/test_release.helper.py"):
            self.assertEqual(ci_scope.scope([unknown]), ci_scope.ALL)
        self.assertEqual(ci_scope.scope([release, "sdks/python/pyproject.toml"]),
                         {"sdk", "parity", "licenses"})
        for helper in (".github/scripts/release.py", ".github/scripts/release_archives.py",
                       ".github/scripts/test_struct_sdk_native_wheels.py"):
            self.assertEqual(ci_scope.scope([release, helper]), ci_scope.ALL)
        for shared in ("rust-toolchain.toml", ".github/scripts/ci_scope.py", ".github/workflows/new.yml"):
            self.assertEqual(ci_scope.scope([review, shared]), ci_scope.ALL)
            self.assertEqual(ci_scope.scope([shared, review]), ci_scope.ALL)

    def test_native_families(self):
        python = "sdks/python/tests/test_capture.py"
        ruby = "sdks/native/ruby/test/installed_check.rb"
        shared = "sdks/native/native/Cargo.lock"
        families = ci_scope.native_families
        self.assertEqual(families([ruby], "pull_request"), {"ruby"})
        for paths in (None, [], [python], [python, ruby], [shared], [python, shared], [ruby, ".github/workflows/ci.yml"]):
            self.assertEqual(families(paths, "pull_request"), {"python", "ruby"})
        for event in ("merge_group", "push"):
            self.assertEqual(families([python], event), {"python", "ruby"})

    def test_merge_diff(self):
        # A base-only SDK change must not cause an unrelated PR to build wheels.
        original = Path.cwd()
        self.addCleanup(os.chdir, original)
        os.chdir(self.dist)

        def git(*args):
            return subprocess.check_output(["git", *args], text=True).strip()

        git("init", "-q", "-b", "main")
        git("config", "user.name", "Test")
        git("config", "user.email", "test@example.invalid")
        git("config", "commit.gpgSign", "false")
        old = Path("cli/old\nname")
        old.parent.mkdir()
        old.write_text("old")
        git("add", ".")
        git("commit", "-qm", "base")
        base = git("rev-parse", "HEAD")
        git("switch", "-qc", "topic")
        Path("docs/changelog").mkdir(parents=True)
        old.rename("docs/changelog/entry.mdx")
        git("add", "-A")
        git("commit", "-qm", "move")
        head = git("rev-parse", "HEAD")
        git("switch", "-q", "main")
        Path("sdks/native").mkdir(parents=True)
        Path("sdks/native/input").touch()
        git("add", ".")
        git("commit", "-qm", "unrelated")
        git("merge", "-q", "--no-ff", "topic", "-m", "merge")
        paths = ci_scope.changes(base, head)
        self.assertCountEqual(paths, [str(old), "docs/changelog/entry.mdx"])
        self.assertEqual(ci_scope.scope(paths), {"docs", "cli"})
        self.assertIn("native", ci_scope.scope(ci_scope.changes(base)))
        self.assertIsNone(ci_scope.changes(base, base))
        self.assertIsNone(ci_scope.changes("0" * 40))

        # Replay a review-only merge through the exact Actions entry point.
        git("switch", "-qc", "review")
        for name in (".github/workflows/struct-review.yml", ".github/reviewer/README.md"):
            path = Path(name)
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("fixture")
        git("add", ".")
        git("commit", "-qm", "review workflow")
        head = git("rev-parse", "HEAD")
        git("switch", "-q", "main")
        git("merge", "-q", "--no-ff", "review", "-m", "merge review")

        def outputs(pr_head):
            result = subprocess.check_output(
                ["python3", ci_scope.__file__],
                env={**os.environ, "GITHUB_EVENT_NAME": "pull_request", "PR_HEAD": pr_head},
                text=True,
            )
            return dict(line.split("=") for line in result.splitlines())

        selected = outputs(head)
        self.assertEqual(selected["workflows"], "true")
        self.assertEqual({selected[job] for job in ci_scope.ALL}, {"false"})
        stale = outputs(base)
        self.assertEqual({stale[job] for job in ci_scope.ALL}, {"true"})

    def test_required_check(self):
        # Exercise the real aggregate script on Linux runners.
        script = (
            Path(".github/workflows/ci.yml")
            .read_text()
            .split("          jq -e '", 1)[1]
        )
        script = "jq -e '" + script
        jobs = {
            k: {"result": "success"}
            for k in ["docs", "rust", "licenses", "cli", "scope", "sdk", "parity"]
        }
        jobs["scope"]["outputs"] = {
            "native": "false", "sdk": "true", "parity": "true", "stores": "false",
            "docs": "true", "cli": "true", "rust": "true", "licenses": "true", "web": "false",
        }
        jobs.update(
            native={"result": "skipped"}, stores={"result": "skipped"}, web={"result": "skipped"}
        )

        def passes():
            return (
                subprocess.run(
                    ["bash", "-ec", script],
                    check=False,
                    env={**os.environ, "NEEDS": json.dumps(jobs)},
                    capture_output=True,
                ).returncode
                == 0
            )

        self.assertTrue(passes())
        for result in ["failure", "skipped", "cancelled"]:
            jobs["parity"]["result"] = result
            self.assertFalse(passes())
        jobs["parity"]["result"] = "success"
        jobs["cli"]["result"] = "skipped"
        self.assertFalse(passes())
        jobs["cli"]["result"] = "success"
        for key in ("native", "stores", "cli", "rust", "licenses", "docs", "sdk", "parity", "web"):
            before = jobs[key]["result"]
            jobs[key]["result"] = "cancelled"
            self.assertFalse(passes())
            jobs[key]["result"] = before
        for key in jobs["scope"]["outputs"]:
            jobs["scope"]["outputs"][key] = "false"
            jobs[key]["result"] = "skipped"
        self.assertTrue(passes())
        for key in ("sdk", "parity"):
            jobs["scope"]["outputs"][key] = "true"
            self.assertFalse(passes())
            jobs[key]["result"] = "success"
            self.assertTrue(passes())
            jobs["scope"]["outputs"][key] = "false"
            self.assertFalse(passes())
            jobs[key]["result"] = "skipped"
        jobs["scope"]["result"] = "failure"
        self.assertFalse(passes())
        jobs["scope"]["result"] = "success"
        jobs["scope"]["outputs"].pop("stores")
        self.assertFalse(passes())


if __name__ == "__main__":
    unittest.main()
