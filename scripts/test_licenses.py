"""Regression tests and small SDK packaging checks. No Rust or Node builds."""

import json
import shutil
import subprocess
import tarfile
import unittest
import zipfile
from contextlib import chdir
from email.parser import BytesParser
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import check_licenses as licenses


class LicenseTests(unittest.TestCase):
    def test_project_notices(self):
        licenses.check_project()

    def test_reject_altered_attribution(self):
        read = Path.read_bytes
        for path in (
            Path("LICENSE"),
            licenses.DOC_LICENSE,
            licenses.IMAGE / "clickhouse-plotters.LICENSE",
            licenses.IMAGE / "collector-go.txt",
            licenses.IMAGE / "collector-sources.tsv",
            licenses.IMAGE / "clickhouse-rust-supplement.txt",
            licenses.NATIVE / "wheel-notices" / "SOFT-FP-NOTICE",
            licenses.IMAGE / "opentelemetry-collector-contrib.NOTICE",
            licenses.NATIVE / "wheel-notices" / "SOURCE",
        ):
            with (
                self.subTest(path=path),
                patch.object(
                    Path, "read_bytes", lambda p, target=path: b"truncated" if p == target else read(p)
                ),
                self.assertRaisesRegex(ValueError, "Review changes"),
            ):
                licenses.check_project()

    def test_reject_non_mit_workspace_crate(self):
        for license_name in (None, "Apache-2.0"):
            pkg = {"name": "example", "license": license_name, "source": None}
            with (
                patch.object(licenses, "cargo", return_value=json.dumps({"packages": [pkg]})),
                self.assertRaisesRegex(ValueError, "Expected MIT"),
            ):
                licenses.registry(Path("."))

    def test_reject_new_transformer_without_license_review(self):
        with TemporaryDirectory() as directory:
            node = Path(directory)
            shutil.copy(licenses.NODE / "package.json", node)
            lock = json.loads((licenses.NODE / "package-lock.json").read_text())
            lock["packages"]["node_modules/@opentelemetry/otlp-transformer"]["integrity"] = "changed"
            (node / "package-lock.json").write_text(json.dumps(lock))
            with (
                patch.object(licenses, "NODE", node),
                self.assertRaisesRegex(ValueError, "OpenTelemetry"),
            ):
                licenses.node_notice("Apache-2.0")

    def test_nested_notices_and_missing_text(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            crate = {"license": "MIT", "manifest_path": str(root / "Cargo.toml")}
            packages = {("example", "1.0.0"): crate}
            with self.assertRaisesRegex(ValueError, "No license text"):
                licenses.rust_notices(packages, packages, "")
            (root / "LICENSE").write_text("First license")
            (root / "src").mkdir()
            (root / "src/NOTICE").write_text("Upstream work")
            notices = licenses.rust_notices(packages, packages, "")
            self.assertIn("First license", notices)
            self.assertIn("src/NOTICE", notices)
            self.assertIn("Upstream work", notices)
            self.assertNotIn(str(root), notices)

    def test_require_license_text_in_both_distributions(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            key = ("example", "1.0.0")
            packages = {key: {"license": "MIT", "manifest_path": str(root / "Cargo.toml")}}
            (root / "NOTICE").write_text("Authors")
            (root / "LICENSES").mkdir()
            (root / "LICENSES/NOTICE").write_text("Authors")
            for image in (False, True):
                with self.assertRaisesRegex(ValueError, "No license text"):
                    licenses.rust_notices(packages, packages, "", image=image)
            (root / "LICENSE").write_text("  ")
            with self.assertRaisesRegex(ValueError, "Empty license"):
                licenses.rust_notices(packages, packages, "")
            (root / "LICENSE").write_text("Full terms")
            for section in ("", "--- NOTICE\n\nAuthors", "--- LICENSE\n\nIncomplete"):
                with self.assertRaisesRegex(ValueError, "Missing image license"):
                    licenses.rust_notices(
                        packages, packages, "", image=True, image_texts={key: section}
                    )

    def test_rust_notice_coverage(self):
        python = (licenses.NATIVE / licenses.NOTICES).read_text()
        ruby = (licenses.RUBY / licenses.NOTICES).read_text()
        image = (licenses.IMAGE / "rust-supplement.txt").read_text()

        def check_section(text, source, *required):
            sections = text.split("\n" + "=" * 72 + "\n")
            matches = [part for part in sections if source in part]
            self.assertEqual(len(matches), 1, source)
            for notice in required:
                self.assertIn(notice, matches[0])

        for product, text in (("python", python), ("ruby", ruby), ("image", image)):
            with self.subTest(product=product):
                check_section(
                    text, "library/std/src/sync/mpmc", "2019 The Crossbeam Project Developers",
                    "2014 Alex Crichton", "Permission is hereby granted",
                )
                check_section(
                    text, "library/core/src/unicode", "1991-2024 Unicode, Inc.",
                    "UNICODE LICENSE V3", "Permission is hereby granted",
                )
                self.assertIn("compiler-builtins/libm/LICENSE.txt", text)
                check_section(
                    text, "src/mpsc/queue.rs", "2010-2011 Dmitry Vyukov",
                    "Redistributions in binary form", "policies, either expressed or implied",
                )
                for path, author in (
                    ("src/subject_name/mod.rs", "2022 Rafael Fernández López"),
                    ("src/crl/mod.rs", "2023 Daniel McCarney"),
                    ("src/subject_name/dns_name.rs", "2015-2020 Brian Smith"),
                    ("src/end_entity.rs", "2015-2021 Brian Smith"),
                    ("src/time.rs", "2015-2016 Brian Smith"),
                    ("untrusted 0.9.0 (ISC) / src/input.rs", "2015-2021 Brian Smith"),
                ):
                    check_section(text, path, author, "this permission notice appear in all copies")
        for text in (python, ruby):
            self.assertIn("1991-2023 Unicode, Inc.", text)
        check_section(python, "src/buffer.rs", "2017 Daniel Grunwald", "DEALINGS IN THE SOFTWARE")
        self.assertNotIn("Daniel Grunwald", ruby)
        check_section(
            image, "src/snappy.c", "snappy_compat.h", "2005 Google Inc.",
            "Neither the name of Google Inc.", "OF THE POSSIBILITY OF SUCH DAMAGE",
        )
        check_section(
            image, "src/rdsysqueue.h", "Magnus Edenhill", "Andreas Öman",
            "Redistributions in binary form",
        )
        check_section(image, "src/fmt/time/datetime.rs", "2005-2020 Rich Felker", "Permission is hereby")
        check_section(image, "src/extract/ws.rs", "Alexey Galakhov", "Jason Housley")
        check_section(image, "src/_private/regex_syntax.rs", "2014 The Rust Project Developers")
        check_section(image, "divsufsort.c:1-25", "2003-2008 Yuta Mori")

    def test_reject_changed_source_notices(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "LICENSE").write_text("Umbrella license")
            crate = {"license": "MIT", "manifest_path": str(root / "Cargo.toml")}
            packages = {("futures-channel", version): crate for version in ("0.3.34", "0.3.35")}

            def generate(version, image):
                key = ("futures-channel", version)
                return licenses.rust_notices(
                    packages, [key], "", image=image,
                    image_texts={key: "--- LICENSE\n\nUmbrella license"},
                )

            source = root / "src/mpsc/queue.rs"
            source.parent.mkdir(parents=True)
            for image in (False, True):
                with self.assertRaisesRegex(ValueError, "Review source notices"):
                    generate("0.3.35", image)
                with self.assertRaisesRegex(ValueError, "Missing source notice"):
                    generate("0.3.34", image)
            source.write_text("/* Copyright (c) 2010-2011 Dmitry Vyukov. */")
            for image in (False, True):
                with self.assertRaisesRegex(ValueError, "Review source notice in src/mpsc/queue.rs"):
                    generate("0.3.34", image)

    def test_reject_unreviewed_standard_library(self):
        with (
            patch.object(licenses.tomllib, "loads", return_value={"toolchain": {"channel": "new"}}),
            self.assertRaisesRegex(ValueError, "Review Rust standard library notices"),
        ):
            licenses.rust_notices({}, [], "")

    def test_npm_pack(self):
        with TemporaryDirectory() as directory:
            subprocess.run(
                ["npm", "pack", "--silent", "--ignore-scripts", "--pack-destination", directory],
                cwd=licenses.NODE,
                check=True,
            )
            (archive,) = Path(directory).glob("*.tgz")
            with tarfile.open(archive) as tar:
                package = json.load(tar.extractfile("package/package.json"))
                self.assertEqual(package["license"], "MIT")
                for name in ("LICENSE", licenses.NOTICES):
                    self.assertEqual(
                        tar.extractfile("package/" + name).read(), (licenses.NODE / name).read_bytes()
                    )

    def test_pure_wheels(self):
        for project, license_file in (("python", "LICENSE"), ("native", "native/LICENSE")):
            with self.subTest(project=project), TemporaryDirectory() as directory:
                subprocess.run(
                    ["uv", "build", "--wheel", "--out-dir", directory, f"sdks/{project}"], check=True
                )
                (archive,) = Path(directory).glob("*.whl")
                with zipfile.ZipFile(archive) as wheel:
                    (info,) = [
                        n.removesuffix("/METADATA")
                        for n in wheel.namelist()
                        if n.endswith(".dist-info/METADATA")
                    ]
                    metadata = BytesParser().parsebytes(wheel.read(info + "/METADATA"))
                    self.assertEqual(metadata.get_all("License-Expression"), ["MIT"])
                    self.assertEqual(metadata.get_all("License-File"), [license_file])
                    self.assertEqual(
                        wheel.read(f"{info}/licenses/{license_file}"), Path("LICENSE").read_bytes()
                    )


if __name__ == "__main__":
    with chdir(licenses.ROOT):
        unittest.main()
