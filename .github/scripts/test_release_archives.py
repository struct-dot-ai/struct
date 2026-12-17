"""Build distribution fixtures in temporary directories, without package managers."""

import base64
import csv
import hashlib
import io
import json
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zipfile
from pathlib import Path

import release
import release_archives as archives


def write_tar(path, files):
    with tarfile.open(path, "w:gz") as tar:
        for name, data in files.items():
            entry = tarfile.TarInfo(name)
            entry.size = len(data)
            tar.addfile(entry, io.BytesIO(data))


def node_files():
    source = Path("sdks/node")
    files = {
        "package/" + n: (source / n).read_bytes()
        for n in (
            "package.json",
            "README.md",
            "LICENSE",
            "THIRD_PARTY_NOTICES.txt",
        )
    }
    version = json.loads(files["package/package.json"])["version"]
    for folder, kind in (("commonjs", "commonjs"), ("esm", "module")):
        base = f"package/dist/{folder}/"
        files.update({base + n: b"fixture" for n in archives.node_outputs()})
        files[base + "package.json"] = json.dumps({"type": kind}).encode()
        files[base + "version.js"] = f"exports.SDK_VERSION = '{version}';".encode()
        files[base + "otlp-serializers.js"] = (
            b"/*! Copyright The OpenTelemetry Authors\n"
            b" * SPDX-License-Identifier: Apache-2.0\n"
            b" * Modified by Struct to bundle only the OTLP trace and log serializers.\n */\n"
        )
        runtime = (
            b"/*! esbuild runtime\n"
            + Path("licenses/esbuild-LICENSE.md").read_bytes()
            + b"*/\n"
        )
        files[base + "preload-batches.js"] = (
            b"/*! Copyright The OpenTelemetry Authors\n"
            b" * SPDX-License-Identifier: Apache-2.0\n"
            b" * Modified by Struct to unref timeouts in automatic startup processors.\n */\n"
            + runtime
        )
        files[base + "otel-bindings.cjs"] = (
            b"/*! Copyright The OpenTelemetry Authors\n"
            b" * SPDX-License-Identifier: Apache-2.0\n"
            b" * Modified by Struct to bundle the OTLP metric serializer and exporter base.\n */\n"
            + runtime
        )
        files[base + "private-trace.cjs"] = (
            b"/*! Copyright The OpenTelemetry Authors\n"
            b" * SPDX-License-Identifier: Apache-2.0\n"
            b" * Modified by Struct to isolate the private trace provider from module load hooks.\n */\n"
            + runtime
        )
        if folder == "commonjs":
            files[base + "otlp-serializers.js"] += runtime
    return files


def write_wheel(path, files):
    record = path.name.split("-", 2)
    output = io.StringIO()
    writer = csv.writer(output)
    for file, data in files.items():
        digest = (
            base64.urlsafe_b64encode(hashlib.sha256(data).digest()).decode().rstrip("=")
        )
        writer.writerow([file, "sha256=" + digest, len(data)])
    name = f"{record[0]}-{record[1]}.dist-info/RECORD"
    writer.writerow([name, "", ""])
    with zipfile.ZipFile(path, "w") as wheel:
        for key, value in files.items():
            wheel.writestr(key, value)
        wheel.writestr(name, output.getvalue())


def python_files(info):
    version = info["version"]
    src = Path("sdks/python/src")
    files = {p.relative_to(src).as_posix(): p.read_bytes() for p in src.rglob("*.py")}
    base = f"struct_sdk-{version}.dist-info/"
    files[base + "licenses/LICENSE"] = Path("LICENSE").read_bytes()
    files[base + "WHEEL"] = (
        b"Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n"
    )
    files[base + "entry_points.txt"] = (
        b"[opentelemetry_distro]\nstruct = struct_sdk._distro:distro\n"
    )
    project = archives.project(archives.PYTHON)
    headers = [f"Requires-Dist: {dep}" for dep in project["dependencies"]]
    for extra, requirements in project["optional-dependencies"].items():
        headers.append(f"Provides-Extra: {extra}")
        for dep in requirements:
            name, _, marker = dep.partition(";")
            guard = f"({marker.strip()}) and " if marker else ""
            headers.append(f"Requires-Dist: {name}; {guard}extra == '{extra}'")
    files[base + "METADATA"] = (
        f"Metadata-Version: 2.4\nName: struct-sdk\nVersion: {version}\nRequires-Python: >=3.10\n"
        "License-Expression: MIT\nLicense-File: LICENSE\n"
        + "".join(line + "\n" for line in headers)
    ).encode()
    return files


def native_files(tag):
    source = Path("sdks/native/native")
    project = archives.project(source.parent)
    base = f"struct_sdk_native-{project['version']}.dist-info/"
    files = {
        p.relative_to(source / "python").as_posix(): p.read_bytes()
        for p in (source / "python").rglob("*")
        if p.suffix in (".py", ".pyi") or p.name == "py.typed"
    }
    pure = tag == "py3-none-any"
    if pure:
        licenses = {"native/LICENSE": source / "LICENSE"}
    else:
        licenses = {
            name: source / name for name in ("LICENSE", "THIRD_PARTY_NOTICES.txt")
        }
        for notice in (source / "wheel-notices").iterdir():
            licenses["wheel-notices/" + notice.name] = notice
        python, _, platform = tag.split("-")
        abi = "darwin"
        if "linux" in platform:
            arch = "x86_64" if platform.endswith("x86_64") else "aarch64"
            abi = arch + ("-linux-musl" if "musl" in platform else "-linux-gnu")
            if "musl" in platform:
                files[base + "sboms/auditwheel.cdx.json"] = b"{}"
                files[
                    "struct_sdk_native.libs/" + archives.wheels.ALPINE_RUNTIME[arch][0]
                ] = b"fixture"
        files[f"struct_sdk_native/_native.cpython-{python[2:]}-{abi}.so"] = b"fixture"
        files[base + "sboms/struct-sdk-native.cyclonedx.json"] = b"{}"
    for name, path in licenses.items():
        files[base + "licenses/" + name] = path.read_bytes()
    if "musllinux" in tag:
        key = base + "licenses/wheel-notices/NOTICE"
        files[key] = archives.wheels.dated_notice(files[key], archives.wheels.utc_day())
    files[base + "WHEEL"] = (
        f"Wheel-Version: 1.0\nTag: {tag}\nRoot-Is-Purelib: {str(pure).lower()}\n".encode()
    )
    files[base + "METADATA"] = (
        f"Metadata-Version: 2.4\nName: struct-sdk-native\nVersion: {project['version']}\nRequires-Python: >=3.10\n"
        f"Requires-Dist: {project['dependencies'][0]}\nLicense-Expression: MIT\n"
        + "".join(f"License-File: {name}\n" for name in licenses)
    ).encode()
    return files


class ArchiveTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dist = Path(temp.name)
        self.sdk = archives.project(archives.PYTHON)
        self.native = archives.project(archives.NATIVE)
        self.stem = "struct_sdk-" + self.sdk["version"]
        self.wheel = self.dist / (self.stem + "-py3-none-any.whl")

    def verify(self, path, manifest):
        release.verify_package(path, manifest["name"], manifest["version"])

    def test_sdk_record_covers_every_member_once(self):
        write_wheel(self.wheel, python_files(self.sdk))
        with zipfile.ZipFile(self.wheel) as archive:
            files = {n: archive.read(n) for n in archive.namelist()}
        key = self.stem + ".dist-info/RECORD"
        rows = files[key].splitlines(keepends=True)
        for record in (
            b"".join(rows[:-1]),
            b"".join(rows[1:]),
            files[key] + rows[0],
            files[key].replace(b"sha256=", b"sha512=", 1),
            files[key].replace(b"RECORD,,", b"RECORD,,0"),
            files[key].replace(rows[0], rows[0].rsplit(b",", 1)[0] + b",999999\n"),
        ):
            with (
                self.subTest(record=record[:30]),
                self.assertRaisesRegex(ValueError, "RECORD"),
            ):
                archives.check_record({**files, key: record}, key)
        # A metadata rewrite with the old record must fail before its new headers are trusted.
        files[self.stem + ".dist-info/METADATA"] += b"License-Expression: MIT\n"
        with zipfile.ZipFile(self.wheel, "w") as archive:
            for name, data in files.items():
                archive.writestr(name, data)
        with self.assertRaisesRegex(ValueError, "RECORD mismatch"):
            self.verify(self.wheel, self.sdk)

    def test_sdk_rehashed_invalid_metadata(self):
        files = python_files(self.sdk)
        key = self.stem + ".dist-info/METADATA"
        for bad in (
            files[key].replace(b"MIT", b"Apache-2.0"),
            files[key] + b"License: Apache\n",
            files[key] + b"License-File: LICENSE\n",
            files[key] + b"Requires-Dist: struct_sdk_native==9.9.9\n",
            files[key] + b"Name: other\n",
        ):
            with self.subTest(bad=bad[-45:]), self.assertRaises(ValueError):
                write_wheel(self.wheel, {**files, key: bad})
                self.verify(self.wheel, self.sdk)

    def sdist_members(self, files):
        prefix = self.stem + "/"
        members = {
            prefix + "src/" + n: v
            for n, v in files.items()
            if n.startswith("struct_sdk/")
        }
        info = prefix + "PKG-INFO"
        members[info] = files[self.stem + ".dist-info/METADATA"]
        for name in ("README.md", "LICENSE", "PYPI.md", "pyproject.toml"):
            members[prefix + name] = (archives.PYTHON / name).read_bytes()
        return members

    def test_sdk_extra_metadata_in_wheel_and_sdist(self):
        files = python_files(self.sdk)
        members = self.sdist_members(files)
        package = self.dist / (self.stem + ".tar.gz")
        key = self.stem + ".dist-info/METADATA"
        info = self.stem + "/PKG-INFO"
        # Hatchling sorts the bounds and can use a different quote style.
        raw = files[key].replace(b"mcp>=1.30.0,<2", b"mcp<2,>=1.30.0")
        raw = raw.replace(b"'3.14'", b'"3.14"')
        write_wheel(self.wheel, {**files, key: raw})
        write_tar(package, {**members, info: raw})
        self.verify(self.wheel, self.sdk)
        self.verify(package, self.sdk)

        extra = b"Provides-Extra: claude-agent-sdk\n"
        dep = b"Requires-Dist: mcp<2,>=1.30.0; extra == 'claude-agent-sdk'\n"
        guard = b'(python_version >= "3.14") and '
        for before, after in (
            (extra, b""),
            (extra, extra + extra),
            (extra, b"Provides-Extra: other\n"),
            (dep, b""),
            (dep, dep + dep),
            (b"mcp<2,>=1.30.0", b"mcp<2"),
            (b"extra == 'claude-agent-sdk'", b"extra == 'mcp'"),
            (b"litellm[mcp]", b"litellm"),
            (guard, b""),
            (guard, b'(python_version >= "3.13") and '),
            (guard, b'(python_version >= "3.14") or '),
            (dep, dep + b"Requires-Dist: other; python_version < '3.11'\n"),
        ):
            with self.subTest(before=before, after=after):
                changed = raw.replace(before, after, 1)
                self.assertNotEqual(raw, changed)
                # Recompute RECORD so the check reaches the metadata comparison.
                write_wheel(self.wheel, {**files, key: changed})
                write_tar(package, {**members, info: changed})
                for path in (self.wheel, package):
                    with self.subTest(path=path), self.assertRaisesRegex(
                        ValueError, "extras differ|dependencies differ"
                    ):
                        self.verify(path, self.sdk)

    def test_sdist_pin_and_manifest_match_the_approved_pair(self):
        files = python_files(self.sdk)
        members = self.sdist_members(files)
        package = self.dist / (self.stem + ".tar.gz")
        prefix = self.stem + "/"
        info = prefix + "PKG-INFO"
        write_tar(package, members)
        write_wheel(self.wheel, files)
        plan = release.plan("struct-sdk-python-v" + self.sdk["version"])
        release.stage(plan, "f" * 40, self.dist)
        for name in (info, prefix + "pyproject.toml"):
            changed = members[name].replace(
                ("struct-sdk-native==" + self.native["version"]).encode(),
                b"struct-sdk-native==9.9.9",
            )
            write_tar(package, {**members, name: changed})
            with self.subTest(member=name), self.assertRaises(ValueError):
                release.stage(plan, "f" * 40, self.dist)

    def test_native_layouts(self):
        for filename in archives.wheels.expected_wheels(self.native["version"]):
            with self.subTest(filename=filename):
                path = self.dist / filename
                write_wheel(path, native_files(path.stem.split("-", 2)[2]))
                self.verify(path, self.native)

    def test_rehashed_notice_requires_real_date_and_exact_template(self):
        tag = "cp312-cp312-musllinux_1_2_x86_64"
        files = native_files(tag)
        stem = "struct_sdk_native-" + self.native["version"]
        path = self.dist / f"{stem}-{tag}.whl"
        key = stem + ".dist-info/licenses/wheel-notices/NOTICE"
        template = Path("sdks/native/native/wheel-notices/NOTICE").read_bytes()
        for invalid in (template, b"extra" + files[key], files[key] + b"extra"):
            write_wheel(path, {**files, key: invalid})
            with self.assertRaises(ValueError):
                self.verify(path, self.native)

    def test_non_musl_notice_stays_undated(self):
        tag = "cp312-cp312-manylinux_2_28_x86_64"
        files = native_files(tag)
        stem = "struct_sdk_native-" + self.native["version"]
        path = self.dist / f"{stem}-{tag}.whl"
        key = stem + ".dist-info/licenses/wheel-notices/NOTICE"
        files[key] = archives.wheels.dated_notice(files[key], archives.wheels.utc_day())
        write_wheel(path, files)
        with self.assertRaisesRegex(ValueError, "NOTICE"):
            self.verify(path, self.native)

    def test_native_rehashed_changes(self):
        tag = "cp312-cp312-musllinux_1_2_x86_64"
        files = native_files(tag)
        stem = "struct_sdk_native-" + self.native["version"]
        path = self.dist / f"{stem}-{tag}.whl"
        base = stem + ".dist-info/"
        for name in (
            base + "licenses/LICENSE",
            base + "licenses/THIRD_PARTY_NOTICES.txt",
            base + "licenses/wheel-notices/NOTICE",
            "struct_sdk_native/__init__.py",
            "extra.py",
        ):
            with self.subTest(member=name), self.assertRaises(ValueError):
                write_wheel(path, {**files, name: b"changed"})
                self.verify(path, self.native)
        metadata = files[base + "METADATA"].replace(
            b"License-File: THIRD_PARTY_NOTICES.txt\n", b""
        )
        write_wheel(path, {**files, base + "METADATA": metadata})
        with self.assertRaisesRegex(ValueError, "License-File"):
            self.verify(path, self.native)
        fallback = self.dist / f"{stem}-py3-none-any.whl"
        write_wheel(
            fallback,
            {**native_files("py3-none-any"), "struct_sdk_native/_native.so": b"binary"},
        )
        with self.assertRaisesRegex(ValueError, "file set"):
            self.verify(fallback, self.native)

    def test_cli_requires_its_exact_template_notice(self):
        manifest = {
            "name": "@struct-ai/cli", "version": "7.0.0", "license": "MIT",
            "repository": {"url": "git+https://github.com/struct-dot-ai/struct.git"},
            "bin": {"struct": "dist/index.js"},
        }
        files = {
            "package/package.json": json.dumps(manifest).encode(),
            "package/LICENSE": b"project",
        }
        (self.dist / "LICENSE").write_bytes(files["package/LICENSE"])
        (self.dist / "cli").mkdir()
        (self.dist / "cli" / archives.NOTICES).write_bytes(b"template notice")
        with patch.object(archives, "ROOT", self.dist):
            for bad in (None, b"changed"):
                if bad:
                    files["package/" + archives.NOTICES] = bad
                with self.assertRaisesRegex(ValueError, "THIRD_PARTY_NOTICES"):
                    archives.check_npm(files, manifest["name"], manifest["version"])
            files["package/" + archives.NOTICES] = b"template notice"
            archives.check_npm(files, manifest["name"], manifest["version"])

    def test_packed_node_requires_both_formats_and_their_licenses(self):
        files = node_files()
        manifest = json.loads(files["package/package.json"])
        archives.check_npm(files, manifest["name"], manifest["version"])
        for key, value in (
            (
                "package.json",
                b'{"license":"Apache-2.0",'
                + files["package/package.json"].lstrip()[1:],
            ),
            ("dist/esm/index.js", None),
            ("dist/commonjs/index.d.ts", None),
            ("dist/esm/package.json", b'{"type":"commonjs"}'),
            ("dist/commonjs/version.js", b"exports.SDK_VERSION = '9.9.9';"),
            ("dist/esm/otlp-serializers.js", b"missing banner"),
            ("dist/esm/private-trace.cjs", b"missing banner"),
            ("dist/commonjs/private-trace.d.cts", None),
            ("LICENSE", b"other"),
            ("THIRD_PARTY_NOTICES.txt", None),
            (
                "THIRD_PARTY_NOTICES.txt",
                files["package/THIRD_PARTY_NOTICES.txt"].replace(
                    b"Copyright (c) 2020 Evan Wallace", b""
                ),
            ),
            ("package.json", json.dumps({**manifest, "main": "other.js"}).encode()),
        ):
            changed = files.copy()
            if value is None:
                del changed["package/" + key]
            else:
                changed["package/" + key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                archives.check_npm(changed, manifest["name"], manifest["version"])

    def test_preload_bundles_retain_both_licenses(self):
        files = node_files()
        manifest = json.loads(files["package/package.json"])
        for folder in ("esm", "commonjs"):
            path = f"package/dist/{folder}/preload-batches.js"
            for mark in (b"Apache-2.0", b"Modified by Struct", b"Permission is hereby granted"):
                with self.subTest(folder=folder, mark=mark), self.assertRaisesRegex(
                    ValueError, "startup processor attribution"
                ):
                    altered = {**files, path: files[path].replace(mark, b"")}
                    archives.check_npm(altered, manifest["name"], manifest["version"])

    def test_node_serializer_banners_require_complete_notices(self):
        files = node_files()
        manifest = json.loads(files["package/package.json"])
        for folder in ("esm", "commonjs"):
            bindings = f"package/dist/{folder}/otel-bindings.cjs"
            for text in (b"Apache-2.0", b"Modified by Struct", b"Permission is hereby granted"):
                changed = {**files, bindings: files[bindings].replace(text, b"")}
                with self.subTest(folder=folder, text=text), self.assertRaisesRegex(
                    ValueError, "metric serializer attribution"
                ):
                    archives.check_npm(changed, manifest["name"], manifest["version"])
            path = f"package/dist/{folder}/otlp-serializers.js"
            # dev.mjs polls for this exact first-line prefix after every rebuild.
            prefix = b"/*! Copyright The OpenTelemetry Authors"
            split = files[path].replace(prefix, b"/*!\n * Copyright The OpenTelemetry Authors")
            with self.subTest(folder=folder), self.assertRaisesRegex(
                ValueError, "serializer attribution"
            ):
                archives.check_npm(
                    {**files, path: split}, manifest["name"], manifest["version"]
                )
            for text in (
                b"Copyright The OpenTelemetry Authors",
                b"Apache-2.0",
                b"Modified by Struct",
            ):
                changed = {**files, path: files[path].replace(text, b"")}
                with self.subTest(folder=folder, text=text), self.assertRaisesRegex(
                    ValueError, "serializer attribution"
                ):
                    archives.check_npm(changed, manifest["name"], manifest["version"])
        path = "package/dist/commonjs/otlp-serializers.js"
        for text in (
            b"Copyright (c) 2020 Evan Wallace",
            b"Permission is hereby granted",
            b"AS IS",
        ):
            changed = {**files, path: files[path].replace(text, b"")}
            with self.subTest(text=text), self.assertRaisesRegex(ValueError, "esbuild runtime"):
                archives.check_npm(changed, manifest["name"], manifest["version"])

    def test_link_and_ambiguous_paths(self):
        path = self.dist / "bad.tgz"
        for name, kind in (
            ("package/LICENSE", tarfile.SYMTYPE),
            ("package/../LICENSE", tarfile.REGTYPE),
        ):
            with tarfile.open(path, "w:gz") as tar:
                entry = tarfile.TarInfo(name)
                entry.type = kind
                tar.addfile(entry)
            with (
                self.subTest(name=name),
                self.assertRaisesRegex(ValueError, "unexpected"),
            ):
                release.verify_package(path, "@struct-ai/sdk", "0.5.4")
