"""Tests for the struct-sdk-native gem lane's receipt."""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import re
import tarfile
import tempfile
import unittest
from pathlib import Path

import struct_sdk_native_gem_receipt as receipt


def tar_bytes(files: dict[str, bytes], gzip: bool) -> bytes:
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w:gz" if gzip else "w") as archive:
        for name, data in files.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            archive.addfile(info, io.BytesIO(data))
    return out.getvalue()


class ReceiptTests(unittest.TestCase):
    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.dir = Path(directory.name)
        self.gems = self.dir / "gems"
        self.checks = self.dir / "checks"
        self.gems.mkdir()
        self.checks.mkdir()
        for platform in receipt.PLATFORMS:
            self.gem(
                f"struct-sdk-native-0.1.0-{platform}.gem",
                {
                    self.library(platform, minor): f"{platform} {minor}".encode()
                    for minor in receipt.MINORS
                },
            )
            for minor in receipt.MINORS:
                self.check(
                    f"{platform}-{minor}",
                    ruby=f"{minor}.1",
                    extension_sha256=hashlib.sha256(
                        f"{platform} {minor}".encode()
                    ).hexdigest(),
                )
        self.gem(
            "struct-sdk-native-0.1.0.gem", {"lib/struct_sdk_native.rb": b"# loader"}
        )
        for minor in receipt.MINORS:
            self.check(f"generic-{minor}", ruby=f"{minor}.1")

    @staticmethod
    def library(platform: str, minor: str) -> str:
        return f"lib/struct_sdk_native/{minor}/struct_sdk_native.{'bundle' if 'darwin' in platform else 'so'}"

    def gem(self, name: str, files: dict[str, bytes]) -> None:
        data = tar_bytes(files, gzip=True)
        (self.gems / name).write_bytes(
            tar_bytes({"metadata.gz": b"", "data.tar.gz": data}, gzip=False)
        )

    def check(self, name: str, **fields: object) -> None:
        (self.checks / f"{name}.json").write_text(
            json.dumps({"passed": True, "gem_version": "0.1.0", **fields})
        )

    def run_receipt(self, *unchecked: str) -> dict:
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            receipt.main(str(self.gems), str(self.checks), *unchecked)
        return json.loads(out.getvalue())

    def test_every_gem_with_a_passing_check_is_recorded_with_its_digests(self) -> None:
        result = self.run_receipt()
        self.assertEqual(
            sorted(entry["platform"] for entry in result["gems"]),
            sorted(receipt.PLATFORMS + ("ruby",)),
        )
        musl = next(
            entry
            for entry in result["gems"]
            if entry["platform"] == "x86_64-linux-musl"
        )
        self.assertEqual(
            musl["extensions"],
            {
                self.library("x86_64-linux-musl", minor): hashlib.sha256(
                    f"x86_64-linux-musl {minor}".encode()
                ).hexdigest()
                for minor in receipt.MINORS
            },
        )
        self.assertEqual(sorted(musl["installed_checks"]), sorted(receipt.MINORS))

    def test_an_unchecked_platform_is_listed_and_records_no_check(self) -> None:
        self.assertEqual(self.run_receipt()["unchecked_platforms"], [])
        for minor in receipt.MINORS:
            (self.checks / f"x86_64-darwin-{minor}.json").unlink()
        with self.assertRaisesRegex(SystemExit, "x86_64-darwin.gem: no passing installed check"):
            self.run_receipt()
        result = self.run_receipt("x86_64-darwin")
        self.assertEqual(result["unchecked_platforms"], ["x86_64-darwin"])
        checks = {entry["platform"]: entry["installed_checks"] for entry in result["gems"]}
        self.assertEqual(checks.pop("x86_64-darwin"), {})
        self.assertTrue(all(sorted(found) == sorted(receipt.MINORS) for found in checks.values()))
        (self.gems / "struct-sdk-native-0.1.0-x86_64-darwin.gem").unlink()
        with self.assertRaisesRegex(SystemExit, "missing gems: x86_64-darwin"):
            self.run_receipt("x86_64-darwin")
        with self.assertRaisesRegex(SystemExit, "unknown platforms: ruby"):
            self.run_receipt("ruby")

    def test_a_missing_platform_fails(self) -> None:
        (self.gems / "struct-sdk-native-0.1.0-aarch64-linux-musl.gem").unlink()
        with self.assertRaisesRegex(SystemExit, "missing gems: aarch64-linux-musl"):
            self.run_receipt()

    def test_an_unexpected_gem_fails(self) -> None:
        self.gem("unrelated-0.1.0.gem", {})
        with self.assertRaisesRegex(SystemExit, "unexpected gem name"):
            self.run_receipt()

    def test_the_installed_version_must_match_the_artifact(self) -> None:
        self.check("generic-3.4", ruby="3.4.1", gem_version="0.1.1")
        with self.assertRaisesRegex(SystemExit, "installed a different version"):
            self.run_receipt()

    def test_a_different_version_for_the_generic_gem_fails(self) -> None:
        (self.gems / "struct-sdk-native-0.1.0.gem").rename(self.gems / "struct-sdk-native-0.1.1.gem")
        for minor in receipt.MINORS:
            self.check(f"generic-{minor}", ruby=f"{minor}.1", gem_version="0.1.1")
        with self.assertRaisesRegex(SystemExit, "all at the same version"):
            self.run_receipt()

    def test_a_check_of_another_extension_fails(self) -> None:
        self.check("arm64-darwin-3.4", ruby="3.4.1", extension_sha256="0" * 64)
        with self.assertRaisesRegex(
            SystemExit, "did not load this gem's 3.4 extension"
        ):
            self.run_receipt()

    def test_a_check_that_loaded_another_minors_extension_fails(self) -> None:
        other = hashlib.sha256(b"x86_64-linux-gnu 3.3").hexdigest()
        self.check("x86_64-linux-gnu-4.0", ruby="4.0.1", extension_sha256=other)
        with self.assertRaisesRegex(
            SystemExit, "did not load this gem's 4.0 extension"
        ):
            self.run_receipt()

    def test_a_check_on_the_wrong_ruby_fails(self) -> None:
        self.check("generic-4.0", ruby="3.4.1")
        with self.assertRaisesRegex(SystemExit, "Ruby 4.0 check ran on Ruby 3.4.1"):
            self.run_receipt()

    def test_a_failed_check_fails(self) -> None:
        (self.checks / "generic-3.3.json").write_text(json.dumps({"passed": False}))
        with self.assertRaisesRegex(
            SystemExit, "no passing installed check on Ruby 3.3"
        ):
            self.run_receipt()

    def test_a_minor_without_a_check_fails(self) -> None:
        (self.checks / "aarch64-linux-gnu-4.0.json").unlink()
        with self.assertRaisesRegex(
            SystemExit, "no passing installed check on Ruby 4.0"
        ):
            self.run_receipt()

    def test_a_platform_gem_missing_a_minor_fails(self) -> None:
        minors = [minor for minor in receipt.MINORS if minor != "3.3"]
        self.gem(
            "struct-sdk-native-0.1.0-x86_64-darwin.gem",
            {
                self.library("x86_64-darwin", minor): f"x86_64-darwin {minor}".encode()
                for minor in minors
            },
        )
        with self.assertRaisesRegex(
            SystemExit,
            r"missing \['lib/struct_sdk_native/3.3/struct_sdk_native.bundle'\]",
        ):
            self.run_receipt()

    def test_a_single_minor_extension_outside_a_minor_directory_fails(self) -> None:
        self.gem(
            "struct-sdk-native-0.1.0-x86_64-linux-gnu.gem",
            {"lib/struct_sdk_native/struct_sdk_native.so": b"x"},
        )
        with self.assertRaisesRegex(SystemExit, "unexpected"):
            self.run_receipt()

    def test_the_lane_builds_and_checks_every_minor(self) -> None:
        workflow = (
            Path(__file__).resolve().parents[1]
            / "workflows"
            / "native-wheels.yml"
        ).read_text()
        self.assertEqual(
            re.search(r"^  RUBY_MINORS: '([^']*)'$", workflow, re.MULTILINE).group(1),
            ",".join(receipt.MINORS),
        )
        matrices = re.findall(r"^        ruby: \[(.*)\]$", workflow, re.MULTILINE)
        self.assertEqual(len(matrices), 2)
        for matrix in matrices:
            self.assertEqual(
                [item.strip(" '") for item in matrix.split(",")], list(receipt.MINORS)
            )

    def test_build_and_install_cover_every_platform(self) -> None:
        workflow = (Path(__file__).resolve().parents[1] / "workflows/native-wheels.yml").read_text()
        builds = re.findall(r"- { platform: ([^,]+), target:", workflow)
        installs = re.findall(r"{ name: ([^,]+), runner: [^}]+expect: native }", workflow)
        self.assertCountEqual(builds, receipt.PLATFORMS)
        self.assertCountEqual(installs, receipt.PLATFORMS)

    def test_a_generic_gem_with_compiled_files_fails(self) -> None:
        self.gem(
            "struct-sdk-native-0.1.0.gem",
            {"lib/struct_sdk_native/struct_sdk_native.so": b"x"},
        )
        with self.assertRaisesRegex(SystemExit, "generic gem holds compiled files"):
            self.run_receipt()


if __name__ == "__main__":
    unittest.main()
