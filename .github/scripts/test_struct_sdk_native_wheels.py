import contextlib
import hashlib
import io
import json
import os
import re
import subprocess
import sys
import tempfile
import tomllib
import types
import unittest
import zipfile
from datetime import date
from pathlib import Path
from unittest import mock

import struct_sdk_native_wheels as wheels

VERSION = "1.2.3"
FALLBACK = f"struct_sdk_native-{VERSION}-py3-none-any.whl"
LINUX = f"struct_sdk_native-{VERSION}-cp312-cp312-manylinux_2_28_x86_64.whl"


def write_wheel_set(dist: Path) -> None:
    for name in wheels.expected_wheels(VERSION):
        with zipfile.ZipFile(dist / name, "w") as wheel:
            wheel.writestr("struct_sdk_native/__init__.py", "")
            if name != FALLBACK:
                wheel.writestr("struct_sdk_native/_native.abi.so", "")


class DistTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.dist = Path(directory.name)
        write_wheel_set(self.dist)

    def test_the_complete_set_passes(self):
        self.assertEqual(wheels.dist_problems(self.dist, VERSION), [])

    def test_the_set_is_the_fallback_and_one_wheel_per_supported_version_and_platform(self):
        tags = {
            name.removeprefix(f"struct_sdk_native-{VERSION}-").removesuffix(".whl")
            for name in wheels.expected_wheels(VERSION)
        }
        self.assertEqual(
            tags,
            {
                "py3-none-any",
                "cp312-cp312-manylinux_2_28_x86_64",
                "cp312-cp312-manylinux_2_28_aarch64",
                "cp312-cp312-musllinux_1_2_x86_64",
                "cp312-cp312-musllinux_1_2_aarch64",
                "cp312-cp312-macosx_11_0_arm64",
                "cp312-cp312-macosx_11_0_x86_64",
                "cp313-cp313-manylinux_2_28_x86_64",
                "cp313-cp313-manylinux_2_28_aarch64",
                "cp313-cp313-musllinux_1_2_x86_64",
                "cp313-cp313-musllinux_1_2_aarch64",
                "cp313-cp313-macosx_11_0_arm64",
                "cp313-cp313-macosx_11_0_x86_64",
                "cp314-cp314-manylinux_2_28_x86_64",
                "cp314-cp314-manylinux_2_28_aarch64",
                "cp314-cp314-musllinux_1_2_x86_64",
                "cp314-cp314-musllinux_1_2_aarch64",
                "cp314-cp314-macosx_11_0_arm64",
                "cp314-cp314-macosx_11_0_x86_64",
            },
        )

    def test_a_missing_platform_wheel_fails(self):
        (self.dist / LINUX).unlink()
        self.assertEqual(wheels.dist_problems(self.dist, VERSION), [f"missing {LINUX}"])

    def test_a_skipped_platform_must_be_absent_and_known(self):
        intel = "macosx_11_0_x86_64"
        self.assertEqual(
            wheels.dist_problems(self.dist, VERSION, (intel,)),
            [f"unexpected struct_sdk_native-{VERSION}-{abi}-{abi}-{intel}.whl" for abi in ("cp312", "cp313", "cp314")],
        )
        for name in self.dist.glob(f"*-{intel}.whl"):
            name.unlink()
        self.assertEqual(len(list(self.dist.iterdir())), 16)
        self.assertEqual(wheels.dist_problems(self.dist, VERSION, (intel,)), [])
        self.assertEqual(len(wheels.dist_problems(self.dist, VERSION)), 3)
        (self.dist / LINUX).unlink()
        self.assertEqual(wheels.dist_problems(self.dist, VERSION, (intel,)), [f"missing {LINUX}"])
        self.assertEqual(wheels.dist_problems(self.dist, VERSION, ("macosx_x86_64",)), ["unknown platform macosx_x86_64"])

    def test_an_sdist_fails_because_installers_would_try_a_rust_build(self):
        (self.dist / f"struct_sdk_native-{VERSION}.tar.gz").write_text("")
        self.assertEqual(
            wheels.dist_problems(self.dist, VERSION),
            [f"unexpected struct_sdk_native-{VERSION}.tar.gz"],
        )

    def test_a_fallback_wheel_holding_a_compiled_module_fails(self):
        with zipfile.ZipFile(self.dist / FALLBACK, "a") as wheel:
            wheel.writestr("struct_sdk_native/_native.abi.so", "")
        self.assertIn("contains compiled files", wheels.dist_problems(self.dist, VERSION)[0])

    def test_a_platform_wheel_without_a_compiled_module_fails(self):
        with zipfile.ZipFile(self.dist / LINUX, "w") as wheel:
            wheel.writestr("struct_sdk_native/__init__.py", "")
        self.assertEqual(wheels.dist_problems(self.dist, VERSION), [f"{LINUX} has no compiled module"])


PATTERNS = wheels.leak_patterns()


def component(name):
    return {"bom-ref": name, "name": name, "version": "1.0", "type": "library"}


INVENTORY = {
    "bomFormat": "CycloneDX",
    "specVersion": "1.5",
    "metadata": {"component": {**component("root"), "components": [component("root lib")]}},
    "components": [{**component("a"), "purl": "pkg:cargo/a@1"}, component("b")],
    "dependencies": [{"ref": "root", "dependsOn": ["a"]}, {"ref": "a", "dependsOn": ["b"]}, {"ref": "b"}],
}
MEMBERS = {
    "compiled module": "struct_sdk_native/_native.abi.so",
    "inventory": "struct_sdk_native-1.2.3.dist-info/sboms/struct-sdk-native.cyclonedx.json",
    "metadata": "struct_sdk_native-1.2.3.dist-info/METADATA",
    "file": "struct_sdk_native/lifecycle.py",
}
LEAKS = {
    "a checkout path": "/__w/example/example/sdks",
    "a home folder": "/Users/example/registry",
}


def write_wheel(path: Path, members: dict[str, str]) -> None:
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as wheel:
        for name, content in members.items():
            wheel.writestr(name, content)


def platform_members(inventory=INVENTORY) -> dict[str, str]:
    return {name: json.dumps(inventory) if role == "inventory" else "" for role, name in MEMBERS.items()}


class HygieneTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.dist = Path(directory.name)

    def problems(self, members):
        write_wheel(self.dist / LINUX, members)
        return wheels.hygiene_problems(self.dist, PATTERNS)

    def test_a_clean_platform_wheel_passes(self):
        self.assertEqual(self.problems(platform_members()), [])

    def test_every_member_is_read_and_no_finding_is_quoted(self):
        for number, (role, name) in enumerate(MEMBERS.items(), 1):
            for kind, leak in LEAKS.items():
                with self.subTest(role=role, kind=kind):
                    members = platform_members()
                    components = [{**component("a"), "purl": leak}, component("b")]
                    inventory = json.dumps({**INVENTORY, "components": components})
                    members[name] = inventory if role == "inventory" else leak
                    problems = self.problems(members)
                    self.assertEqual(problems, [f"{LINUX}: member {number} ({role}) holds {kind} (1x)"])
                    self.assertNotIn(leak, problems[0])
        (self.dist / LINUX).unlink()
        write_wheel(self.dist / FALLBACK, {"struct_sdk_native/__w/example/example/module.py": ""})
        self.assertEqual(
            wheels.hygiene_problems(self.dist, PATTERNS),
            [f"{FALLBACK}: member 1 (file) holds a checkout path (1x)"],
        )

    def test_package_name_can_match_the_repository(self):
        members = platform_members()
        members[MEMBERS["metadata"]] = "Name: struct-sdk-native"
        with mock.patch.dict(os.environ, {"GITHUB_REPOSITORY": "example/struct"}):
            self.assertEqual(self.problems(members), [])

    def test_unreadable_wheels_and_members_fail(self):
        write_wheel(self.dist / LINUX, platform_members())
        with zipfile.ZipFile(self.dist / LINUX, "a") as wheel:
            wheel.writestr("struct_sdk_native/extra.py", "x" * 64, zipfile.ZIP_STORED)
        data = (self.dist / LINUX).read_bytes()
        (self.dist / LINUX).write_bytes(data.replace(b"x" * 64, b"y" + b"x" * 63))
        (self.dist / FALLBACK).write_text("not a wheel")
        self.assertEqual(
            wheels.hygiene_problems(self.dist, PATTERNS),
            [
                f"{LINUX}: member 5 (file) could not be read (BadZipFile)",
                f"{FALLBACK} is not a readable wheel",
            ],
        )

    def test_a_platform_wheel_keeps_a_whole_inventory(self):
        def variant(**changes):
            return {**INVENTORY, **changes}

        dependencies = INVENTORY["dependencies"]
        cases = {
            "is not a CycloneDX inventory with components and a dependency graph": [
                {key: value for key, value in INVENTORY.items() if key != "dependencies"},
                variant(dependencies=[{"ref": "root", "dependsOn": "a"}, *dependencies[1:]]),
                variant(components=[{**component("a"), "bom-ref": 1}, component("b")]),
                variant(components=[{"bom-ref": "a"}, component("b")]),
                variant(dependencies=[{"ref": "root"}, *dependencies[1:]]),
                variant(specVersion=""),
                variant(components=[]),
                variant(bomFormat="SPDX"),
            ],
            "repeats a reference": [
                variant(components=[component("a"), component("a"), component("b")]),
                variant(dependencies=[*dependencies, {"ref": "b"}]),
                variant(dependencies=[{"ref": "root", "dependsOn": ["a", "a"]}, *dependencies[1:]]),
            ],
            "components without a dependency entry: 3": [variant(dependencies=[])],
            "references to unlisted components: 1": [
                variant(dependencies=[*dependencies, {"ref": "c"}]),
            ],
        }
        for problem, inventories in cases.items():
            for inventory in inventories:
                with self.subTest(inventory=inventory):
                    self.assertEqual(wheels.inventory_problems(json.dumps(inventory).encode()), [problem])
        members = platform_members()
        del members[MEMBERS["inventory"]]
        self.assertEqual(
            self.problems(members), [f"{LINUX} has a compiled module but no CycloneDX inventory"]
        )

    def test_musl_requires_reviewed_runtime_and_matching_licenses(self):
        name = f"struct_sdk_native-{VERSION}-cp312-cp312-musllinux_1_2_x86_64.whl"
        path = self.dist / name
        members = platform_members()
        lib = "struct_sdk_native.libs/libgcc_s-test.so.1"
        members[lib] = "fixture"
        prefix = f"struct_sdk_native-{VERSION}.dist-info/"
        for notice in wheels.RUNTIME_NOTICES:
            relative = f"wheel-notices/{notice}"
            members[prefix + "METADATA"] += f"License-File: {relative}\n"
            members[prefix + "licenses/" + relative] = (
                wheels.REPO / "sdks/native/native" / relative
            ).read_bytes()
        key = prefix + "licenses/wheel-notices/NOTICE"
        template = members[key]
        members[key] = wheels.dated_notice(template, wheels.utc_day())
        write_wheel(path, members)
        self.assertIn("unrecognized", wheels.hygiene_problems(self.dist, PATTERNS)[0])
        runtime = {"x86_64": ("libgcc_s-test.so.1", hashlib.sha256(b"fixture").hexdigest())}
        with mock.patch.object(wheels, "ALPINE_RUNTIME", runtime):
            self.assertEqual(wheels.hygiene_problems(self.dist, PATTERNS), [])
            for invalid in (template, members[key] + b"extra", wheels.dated_notice(template, date(1980, 1, 1))):
                write_wheel(path, {**members, key: invalid})
                self.assertIn("NOTICE", wheels.hygiene_problems(self.dist, PATTERNS)[0])
            for missing, diagnostic in (
                (lib, "missing Alpine runtime"),
                (prefix + "METADATA", "unreadable runtime metadata"),
                (prefix + "licenses/wheel-notices/SOURCE", "missing or stale GCC license entry SOURCE"),
            ):
                with self.subTest(missing=missing):
                    write_wheel(path, {k: v for k, v in members.items() if k != missing})
                    self.assertIn(diagnostic, wheels.hygiene_problems(self.dist, PATTERNS)[0])
            headers = members[prefix + "METADATA"]
            without_source = headers.replace("License-File: wheel-notices/SOURCE\n", "")
            write_wheel(path, {**members, prefix + "METADATA": without_source})
            self.assertIn("missing or stale GCC license entry SOURCE", wheels.hygiene_problems(self.dist, PATTERNS)[0])
            members[prefix + "licenses/wheel-notices/SOURCE"] = "stale"
            write_wheel(path, members)
            self.assertIn("SOURCE", wheels.hygiene_problems(self.dist, PATTERNS)[0])
            members[lib] = "different"
            write_wheel(path, members)
            self.assertIn("changed", wheels.hygiene_problems(self.dist, PATTERNS)[0])

    def test_gcc_runtime_is_unexpected_in_other_wheels(self):
        members = {**platform_members(), "struct_sdk_native.libs/libgcc_s-test.so.1": "fixture"}
        self.assertIn("unexpected GCC runtime", self.problems(members)[0])

    def test_check_dist_checks_hygiene_first(self):
        version = VERSION
        for name in wheels.expected_wheels(version):
            fallback = "py3-none-any" in name
            write_wheel(self.dist / name, {MEMBERS["file"]: ""} if fallback else platform_members())

        def check():
            errors = io.StringIO()
            with (
                mock.patch.object(wheels, "manifest_version", lambda: version),
                mock.patch.object(wheels, "runtime_problems", return_value=[]),
                mock.patch.object(sys, "argv", ["wheels", "check-dist", str(self.dist)]),
                contextlib.redirect_stderr(errors),
            ):
                return wheels.main(), errors.getvalue()

        self.assertEqual(check(), (0, ""))
        leaky = {"struct_sdk_native/__w/synthetic/synthetic/_native.so": ""}
        write_wheel(self.dist / f"struct_sdk_native-{version}-py3-none-any.whl", leaky)
        code, errors = check()
        self.assertEqual(code, 1)
        self.assertIn("member 1 (compiled module) holds a checkout path (1x)", errors)
        self.assertNotIn("synthetic", errors)


class PlatformTests(unittest.TestCase):
    def test_each_supported_interpreter_is_installed_on_each_platform(self):
        workflow = (wheels.REPO / ".github/workflows/native-wheels.yml").read_text()
        versions = ("3.12", "3.13", "3.14")
        linux = ("ubuntu-latest", "ubuntu-24.04-arm")
        mac = ("macos-15", "macos-15-intel")
        installs = re.findall(r"- { runner: (\S+), python: '([^']+)', expect: (\w+) }", workflow)
        self.assertCountEqual(
            installs,
            [(runner, version, "native") for runner in linux for version in versions]
            + [("ubuntu-latest", version, "fallback") for version in ("3.10", "3.14t", "3.15")],
        )
        # Each Mac installs the wheels it built, on every supported interpreter.
        self.assertCountEqual(re.findall(r"- { name: macos-[^,]+, runner: ([^,]+), arch:", workflow), mac)
        self.assertIn(f"for version in {' '.join(versions)}; do", workflow)
        musl = re.findall(r"- { runner: (\S+), image: '([^']+)', expect: native }", workflow)
        images = ["alpine:3.22", *(f"python:{version}-alpine" for version in versions)]
        self.assertCountEqual(musl, [(runner, image) for runner in linux for image in images])
        qualify = re.findall(r"- { name: \S+, runner: (\S+), python: '([^']+)'", workflow)
        self.assertCountEqual(
            qualify, [(runner, version) for runner in (*linux, "macos-15-intel") for version in versions]
        )


class RepairDateTests(unittest.TestCase):
    def test_date_validation_after_build(self):
        template = b"reviewed text\n"
        with mock.patch.object(wheels, "utc_day", return_value=date(2026, 6, 2)):
            good = wheels.dated_notice(template, date(2026, 6, 1))
            wheels.verify_dated_notice(template, good)
            for bad in (b"1980-01-01", b"2026-6-1", b"2026-02-29", b"2026-06-03"):
                with self.subTest(bad=bad), self.assertRaises(ValueError):
                    wheels.verify_dated_notice(template, good.replace(b"2026-06-01", bad))

    def test_staged_notice_matches_the_repair_day(self):
        for case in ("ok", "rollover", "stale", "failure"):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                template = b"reviewed text\n"
                notice = root / "wheel-notices/NOTICE"
                notice.parent.mkdir()
                notice.write_bytes(template)
                day = date(2026, 6, 1)

                def repair(*args, **kwargs):
                    self.assertEqual(notice.read_bytes(), wheels.dated_notice(template, day))
                    if case == "failure":
                        raise subprocess.CalledProcessError(1, "maturin")
                    path = root / "dist/test-1-py3-none-musllinux_1_2_x86_64.whl"
                    path.parent.mkdir()
                    data = template if case == "stale" else notice.read_bytes()
                    with zipfile.ZipFile(path, "w") as archive:
                        archive.writestr("test-1.dist-info/licenses/wheel-notices/NOTICE", data)

                end = date(2026, 6, 2) if case == "rollover" else day
                with (
                    mock.patch.object(wheels, "utc_day", side_effect=[day, end]),
                    mock.patch.object(wheels.subprocess, "run", side_effect=repair),
                ):
                    if case == "ok":
                        wheels.build_musl(root, ["maturin", "build"])
                        with self.assertRaisesRegex(SystemExit, "clean"):
                            wheels.build_musl(root, ["maturin", "build"])
                    else:
                        with self.assertRaises(subprocess.CalledProcessError if case == "failure" else SystemExit):
                            wheels.build_musl(root, ["maturin", "build"])
                self.assertEqual(notice.read_bytes(), template)


class BuildContextTests(unittest.TestCase):
    def test_staged_workspace_contains_local_dependencies_and_runtime_notices(self):
        with tempfile.TemporaryDirectory() as directory:
            context = Path(directory) / "context"
            wheels.build_context(context)
            native = context / "sdks/native/native"
            for crate in ("sil-core", "struct-observation-codec"):
                # The isolated wheel context excludes the outer workspace.
                shared = context / "crates" / crate / "Cargo.toml"
                self.assertEqual(tomllib.loads(shared.read_text())["package"]["license"], "MIT")
            for path in native.rglob("Cargo.toml"):
                dependencies = tomllib.loads(path.read_text()).get("dependencies", {})
                for spec in dependencies.values():
                    if isinstance(spec, dict) and "path" in spec:
                        self.assertTrue((path.parent / spec["path"] / "Cargo.toml").is_file(), spec)
            self.assertTrue((context / "contracts/sil/schema/sil-0.1.0.schema.json").is_file())
            self.assertTrue((context / "rust-toolchain.toml").is_file())
            self.assertTrue((context / ".github/scripts/struct_sdk_native_wheels.py").is_file())
            for notice in wheels.RUNTIME_NOTICES:
                self.assertTrue((native / "wheel-notices" / notice).is_file(), notice)
            manifest = native / "pyproject.toml"
            original = tomllib.loads(manifest.read_text())
            wheels.include_notices(context)
            self.assertEqual(original["project"]["license-files"], ["LICENSE", "THIRD_PARTY_NOTICES.txt", "wheel-notices/*"])
            self.assertEqual(tomllib.loads(manifest.read_text()), original)

    def test_notice_staging_preserves_multiple_license_paths_and_is_idempotent(self):
        with tempfile.TemporaryDirectory() as directory:
            context = Path(directory)
            manifest = context / "sdks/native/native/pyproject.toml"
            manifest.parent.mkdir(parents=True)
            manifest.write_text('[project]\nlicense-files = [\n  "COPYING",\n  "licenses/*",\n]\n')
            wheels.include_notices(context)
            wheels.include_notices(context)
            self.assertEqual(
                tomllib.loads(manifest.read_text())["project"]["license-files"],
                ["COPYING", "licenses/*", "wheel-notices/*"],
            )

    def test_the_context_holds_the_tracked_inputs_as_checked_out(self):
        with tempfile.TemporaryDirectory() as directory:
            repo, context = Path(directory, "checkout"), Path(directory, "context")
            fixtures = [
                "sdks/native/native/pyproject.toml",
                "sdks/python/pyproject.toml",
            ]
            for fixture in fixtures:
                (repo / fixture).parent.mkdir(parents=True)
                (repo / fixture).write_text('dynamic = ["version"]\n')
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            subprocess.run(["git", "add", "--", *fixtures], cwd=repo, check=True)
            native = repo / fixtures[0]
            native.write_text('version = "0.dev1"\n')
            (native.parent / "target").mkdir()
            (native.parent / "target/untracked.rlib").write_text("")
            wheels.build_context(context, repo)
            copied = [str(path.relative_to(context)) for path in context.rglob("*") if path.is_file()]
            self.assertEqual(copied, ["sdks/native/native/pyproject.toml"])
            self.assertEqual((context / copied[0]).read_text(), 'version = "0.dev1"\n')
            with self.assertRaises(FileExistsError):
                wheels.build_context(context, repo)

    def test_remaps_cover_links_and_both_cargo_homes_longest_last(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(os.path.realpath(directory))
            for folder in ("private/tmp/repo", "home/cargo-redirect", "cargo"):
                (root / folder).mkdir(parents=True)
            (root / "tmp").symlink_to(root / "private/tmp")
            (root / "home/.cargo").symlink_to(root / "home/cargo-redirect")
            environ = {"HOME": str(root / "home"), "CARGO_HOME": str(root / "cargo")}
            flags = wheels.remap_flags(root / "tmp/repo", environ).split()
            pairs = [flag.removeprefix("--remap-path-prefix=").split("=") for flag in flags]
            self.assertCountEqual(
                pairs,
                [
                    [str(root / "tmp/repo"), "/repo"],
                    [str(root / "private/tmp/repo"), "/repo"],
                    [str(root / "home/.cargo"), "/cargo"],
                    [str(root / "home/cargo-redirect"), "/cargo"],
                    [str(root / "cargo"), "/cargo"],
                ],
            )
            self.assertEqual([len(path) for path, _ in pairs], sorted(len(path) for path, _ in pairs))
            with self.assertRaisesRegex(SystemExit, "white space"):
                wheels.remap_flags(root / "a folder", environ)


class ManifestTests(unittest.TestCase):
    def test_the_real_manifest_names_this_project(self):
        self.assertTrue(wheels.manifest_version())

    def test_another_package_name_is_refused(self):
        with tempfile.TemporaryDirectory() as directory:
            manifest = Path(directory) / "pyproject.toml"
            manifest.write_text('[project]\nname = "other"\nversion = "1"\n')
            with self.assertRaisesRegex(SystemExit, "Unexpected manifest"):
                wheels.manifest_version(manifest)


class InstalledTests(unittest.TestCase):
    def setUp(self):
        from dataclasses import dataclass

        @dataclass
        class Report:
            available: bool = False
            native_loaded: bool = False
            reason: str = "native_module_missing"

        self.report = Report()
        self.compiler = types.SimpleNamespace(available=False, reason="native_module_missing")
        self.digests = {}
        self.refusals = {}

        class SilRefused(Exception):
            def __init__(self, code):
                self.diagnostics = [types.SimpleNamespace(code=code)]

        def compile_definition(definition, runtime="python"):
            key = runtime, definition
            if key in self.refusals:
                raise SilRefused(self.refusals[key])
            return types.SimpleNamespace(content_digest=self.digests.get(key, "sha256:other"))

        module = types.ModuleType("struct_sdk_native")
        module.capability_report = lambda: self.report
        module.sil = types.SimpleNamespace(
            compiler_status=lambda: self.compiler,
            compile_definition=compile_definition,
            SilRefused=SilRefused,
        )
        sys.modules["struct_sdk_native"] = module
        self.addCleanup(sys.modules.pop, "struct_sdk_native")

    def problems(self, expect):
        with contextlib.redirect_stdout(io.StringIO()):
            return wheels.installed_problems(expect)

    def test_a_fallback_install_passes_when_fallback_is_expected(self):
        self.assertEqual(self.problems("fallback"), [])

    def test_a_package_that_loads_native_code_at_import_fails(self):
        sys.modules["struct_sdk_native._native"] = types.ModuleType("_native")
        self.addCleanup(sys.modules.pop, "struct_sdk_native._native")
        self.assertEqual(
            self.problems("fallback"), ["importing struct_sdk_native loaded the compiled module"]
        )

    def test_a_fallback_install_fails_when_a_platform_wheel_was_expected(self):
        self.assertEqual(len(self.problems("native")), 4)

    def use_a_native_install(self):
        self.report.native_loaded = True
        self.report.available = True
        self.report.reason = None
        self.compiler = types.SimpleNamespace(available=True, reason=None)
        # Loaded by the report, not at import, so it isn't in sys.modules beforehand.
        compiled = types.SimpleNamespace(adapter_layout_verified=lambda: True)
        patcher = mock.patch.object(wheels, "import_module", lambda name: compiled)
        patcher.start()
        self.addCleanup(patcher.stop)
        vectors = json.loads(wheels.IDENTITY_VECTORS.read_text())
        retired = next(vector for vector in vectors if vector["name"] == "ruby-boundary-events/checkout.failed/0")
        self.refusals = {("ruby", json.dumps(retired["definition"]).encode()): "unsupported_on_runtime"}
        vectors.remove(retired)
        self.digests = {
            (vector["runtime"], json.dumps(vector["definition"]).encode()): vector["content_digest"]
            for vector in vectors
        }
        return vectors

    def test_a_native_install_passes_when_its_digests_match_the_vectors(self):
        self.use_a_native_install()
        self.assertEqual(self.problems("native"), [])

    def test_an_install_must_refuse_the_retired_vector_with_the_expected_code(self):
        self.use_a_native_install()
        key, = self.refusals
        self.refusals[key] = "json_schema"
        name = "ruby-boundary-events/checkout.failed/0"
        self.assertEqual(self.problems("native"), [f"retired identity vector {name} refused for the wrong reason"])
        self.refusals.clear()
        self.assertEqual(self.problems("native"), [f"retired identity vector {name} was accepted"])

    def test_a_digest_that_differs_on_this_platform_fails(self):
        vectors = self.use_a_native_install()
        del self.digests[(vectors[0]["runtime"], json.dumps(vectors[0]["definition"]).encode())]
        self.assertEqual(
            self.problems("native"), [f"identity vector {vectors[0]['name']} digests differently"]
        )

    def test_every_vector_compiles_for_its_own_runtime(self):
        vectors = self.use_a_native_install()
        self.assertEqual({vector["runtime"] for vector in vectors}, {"python", "node", "ruby", "go", "rust"})
        expected = []
        for runtime in ("node", "ruby", "go", "rust"):
            vector = next(vector for vector in vectors if vector["runtime"] == runtime)
            source = json.dumps(vector["definition"]).encode()
            self.digests[("python", source)] = vector["content_digest"]
            del self.digests[(runtime, source)]
            expected.append(f"identity vector {vector['name']} digests differently")
        self.assertCountEqual(self.problems("native"), expected)

    def test_a_fallback_whose_compiler_failed_to_load_fails(self):
        self.compiler = types.SimpleNamespace(available=False, reason="native_module_failed")
        self.assertEqual(len(self.problems("fallback")), 1)


if __name__ == "__main__":
    unittest.main()
