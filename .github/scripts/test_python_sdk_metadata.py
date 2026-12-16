"""Check the two native builds and their local Python SDK consumer before compiling."""

import re
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
NATIVE = ROOT / "sdks/native"
SDK = ROOT / "sdks/python"


def read(path):
    with path.open("rb") as file:
        return tomllib.load(file)


class PythonSDKMetadata(unittest.TestCase):
    def setUp(self):
        self.pure = read(NATIVE / "pyproject.toml")
        self.compiled = read(NATIVE / "native/pyproject.toml")
        self.sdk = read(SDK / "pyproject.toml")["project"]
        self.version = self.pure["project"]["version"]

    def test_native_builds_describe_the_same_distribution(self):
        self.assertEqual(self.pure["build-system"]["build-backend"], "hatchling.build")
        self.assertEqual(self.compiled["build-system"]["build-backend"], "maturin")
        self.assertEqual(self.compiled["project"]["dynamic"], ["version"])
        self.assertEqual(self.pure["project"]["name"], "struct-sdk-native")
        for key in ("name", "description", "requires-python", "license", "authors", "dependencies", "urls"):
            with self.subTest(field=key):
                self.assertEqual(self.pure["project"][key], self.compiled["project"][key])
        crate = read(NATIVE / "native/Cargo.toml")["package"]
        self.assertEqual((crate["name"], crate["version"]), ("struct-sdk-native", self.version))

    def test_sdk_pins_exactly_one_native_version_and_uses_the_local_fallback(self):
        native = re.compile(r"^struct[-_.]+sdk[-_.]+native(?![\w.-])", re.IGNORECASE)
        pins = [dep for dep in self.sdk["dependencies"] if native.match(dep.strip())]
        self.assertEqual(pins, [f"struct-sdk-native=={self.version}"])
        sources = read(SDK / "pyproject.toml")["tool"]["uv"]["sources"]
        self.assertEqual(sources["struct-sdk-native"], {"path": "../native", "editable": True})

    def test_lockfiles_resolve_the_local_projects_once_at_the_manifest_versions(self):
        for path, name, version, source in (
            (NATIVE / "native/Cargo.lock", "struct-sdk-native", self.version, None),
            (NATIVE / "uv.lock", "struct-sdk-native", self.version, {"editable": "."}),
            (SDK / "uv.lock", "struct-sdk-native", self.version, {"editable": "../native"}),
            (SDK / "uv.lock", "struct-sdk", self.sdk["version"], {"editable": "."}),
        ):
            with self.subTest(lock=path, package=name):
                entries = [p for p in read(path)["package"] if p["name"] == name]
                self.assertEqual([(p["version"], p.get("source")) for p in entries], [(version, source)])

    def test_native_wheels_and_qualification_use_the_repository_toolchain(self):
        channel = read(ROOT / "rust-toolchain.toml")["toolchain"]["channel"]
        self.assertRegex(channel, r"^\d+\.\d+\.\d+$")
        workflow = (ROOT / ".github/workflows/native-wheels.yml").read_text()
        self.assertIn("rust-toolchain.toml", workflow)
        # Linux and macOS each build and qualify with the same pin.
        self.assertEqual(workflow.count("RUSTUP_TOOLCHAIN: ${{ steps.toolchain.outputs.channel }}"), 4)
        self.assertIn("-e RUSTUP_TOOLCHAIN", workflow)
        self.assertIn('--default-toolchain "$RUSTUP_TOOLCHAIN"', workflow)
        self.assertIn('rustup toolchain install "$RUSTUP_TOOLCHAIN"', workflow)


if __name__ == "__main__":
    unittest.main()
