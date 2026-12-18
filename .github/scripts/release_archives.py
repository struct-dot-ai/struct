"""Compare SDK distribution bytes with the checkout before sealing a release."""

import base64
import csv
import email
import hashlib
import io
import json
import re
import stat
import tarfile
import tomllib
import zipfile
from collections import Counter
from email.policy import default
from pathlib import Path

import struct_sdk_native_wheels as wheels

ROOT = Path(__file__).resolve().parents[2]
PYTHON = ROOT / "sdks/python"
NATIVE = ROOT / "sdks/native"
NODE = ROOT / "sdks/node"
NOTICES = "THIRD_PARTY_NOTICES.txt"


def require(ok, message):
    if not ok:
        raise ValueError(message)


def check_member(files, name):
    require(name not in files, f"ambiguous archive member {name}")
    require(
        "\\" not in name and not set(name.split("/")) & {"", ".", ".."},
        f"unexpected archive path {name}",
    )


def tar_files(archive):
    files = {}
    for member in archive:
        check_member(files, member.name)
        require(member.isfile(), f"unexpected tar member {member.name}")
        files[member.name] = archive.extractfile(member).read()
    return files


def inventory(files, expected):
    require(
        set(files) == set(expected),
        f"unexpected file set {sorted(set(files) ^ set(expected))}",
    )


def check_record(files, record):
    require(record in files, "missing wheel RECORD")
    rows = csv.reader(io.StringIO(files[record].decode(), newline=""), strict=True)
    listed = set()
    for name, digest, size in rows:
        require(name in files and name not in listed, f"invalid RECORD member {name}")
        listed.add(name)
        if name == record:
            require(not digest and not size, "unexpected RECORD self hash")
            continue
        data = files[name]
        sha = (
            base64.urlsafe_b64encode(hashlib.sha256(data).digest())
            .rstrip(b"=")
            .decode()
        )
        require(
            digest == "sha256=" + sha and size == str(len(data)),
            f"RECORD mismatch for {name}",
        )
    require(listed == files.keys(), "incomplete wheel RECORD")


def project(directory):
    return tomllib.loads((directory / "pyproject.toml").read_text())["project"]


def check_pin(dependencies, version):
    pins = [
        req
        for req in dependencies
        if re.match(r"\s*struct[-_.]+sdk[-_.]+native(?![\w.-])", req, re.IGNORECASE)
    ]
    require(
        pins == ["struct-sdk-native==" + version], "expected approved exact native pin"
    )


def sdk_requirement(value, extra=None):
    """Compare the SDK's registry requirements without evaluating markers on this host."""
    requirement, separator, marker = value.partition(";")
    marker = marker.strip()
    require(not separator or marker, "empty SDK dependency marker")
    if extra is not None:
        # Hatchling groups the original condition before applying the extra.
        condition = f"extra == '{extra}'"
        marker = f"({marker}) and {condition}" if marker else condition

    # Keep the verifier usable with the standard library alone. Accept the SDK's
    # current syntax, including dependency extras, and fail closed on new forms.
    # A backend may reorder comma-separated bounds or quote literals differently.
    match = re.fullmatch(
        r"([\w.-]+(?:\[[\w.,-]+\])?)\s*([<>=!~].*)?", requirement.strip(), re.ASCII
    )
    require(match, f"unsupported SDK requirement: {value}")
    bounds = tuple(sorted(part.strip() for part in (match[2] or "").split(",")))
    marker = re.sub(r'"([\w.-]+)"', r"'\1'", marker)
    return match[1], bounds, marker


def metadata(raw, approved, licenses):
    pkg = email.message_from_bytes(raw, policy=default)
    require(
        not pkg.defects and pkg.get_all("Metadata-Version") in (["2.4"], ["2.5"]),
        "malformed package metadata",
    )
    for key in ("Name", "Version", "Requires-Python"):
        require(pkg.get_all(key) == [approved[key.lower()]], f"unexpected {key}")
    require(
        approved["license"] == "MIT"
        and pkg.get_all("License-Expression") == ["MIT"]
        and "License" not in pkg
        and not any(c.startswith("License ::") for c in pkg.get_all("Classifier", [])),
        "expected only MIT license expression",
    )
    require(
        sorted(pkg.get_all("License-File", [])) == sorted(licenses),
        "incorrect License-File headers",
    )
    extras = approved.get("optional-dependencies", {})
    require(
        sorted(pkg.get_all("Provides-Extra", [])) == sorted(extras),
        "package extras differ",
    )
    if approved["name"] == "struct-sdk":
        native_version = project(NATIVE)["version"]
        check_pin(approved["dependencies"], native_version)
        dependencies = pkg.get_all("Requires-Dist", [])
        check_pin(dependencies, native_version)
        expected = Counter(map(sdk_requirement, approved["dependencies"]))
        expected.update(
            sdk_requirement(dep, extra)
            for extra, requirements in extras.items()
            for dep in requirements
        )
        actual = Counter(map(sdk_requirement, dependencies))
        require(actual == expected, "SDK dependencies differ")
    else:
        # Maturin writes python_full_version where Hatchling uses python_version.
        expected = approved["dependencies"]
        actual = pkg.get_all("Requires-Dist", [])
        require(
            actual == expected
            or actual
            == [
                dep.replace(";", " ;").replace("python_version", "python_full_version")
                for dep in expected
            ],
            "native dependencies differ",
        )


def sources(base, package):
    return {
        p.relative_to(base).as_posix(): p.read_bytes()
        for p in (base / package).rglob("*")
        if p.suffix in {".py", ".pyi"} or p.name == "py.typed"
    }


def check_bytes(files, expected):
    for path, data in expected.items():
        require(files.get(path) == data, f"missing or changed {path}")


def check_sdist(files, stem, approved):
    prefix = stem + "/"
    expected = {
        prefix + "src/" + name: data
        for name, data in sources(PYTHON / "src", "struct_sdk").items()
    }
    for name in ("README.md", "PYPI.md", "pyproject.toml", ".gitignore"):
        if name != ".gitignore" or prefix + name in files:
            expected[prefix + name] = (PYTHON / name).read_bytes()
    expected[prefix + "LICENSE"] = (ROOT / "LICENSE").read_bytes()
    info = prefix + "PKG-INFO"
    inventory(files, {*expected, info})
    check_bytes(files, expected)
    metadata(files[info], approved, ["LICENSE"])


def check_wheel(path, stem, approved):
    info = stem + ".dist-info/"
    record = info + "RECORD"
    files = {}
    with zipfile.ZipFile(path) as archive:
        for member in archive.infolist():
            check_member(files, member.filename)
            require(
                stat.S_IFMT(member.external_attr >> 16) in (0, stat.S_IFREG),
                "non-file in wheel",
            )
            files[member.filename] = archive.read(member)
    check_record(files, record)
    native = approved["name"] == wheels.PROJECT
    tag = path.name.removeprefix(stem + "-").removesuffix(".whl")
    compiled = native and tag in wheels.NATIVE_TAGS
    require(compiled or tag == wheels.FALLBACK_TAG, "unexpected wheel tag")
    require(info + "WHEEL" in files, "missing WHEEL")
    wheel = email.message_from_bytes(files[info + "WHEEL"], policy=default)
    require(
        not wheel.defects
        and wheel.get_all("Wheel-Version") == ["1.0"]
        and wheel.get_all("Tag") == [tag]
        and wheel.get_all("Root-Is-Purelib") == [str(not compiled).lower()],
        "wheel tag or purelib mismatch",
    )
    base = NATIVE / "native/python" if native else PYTHON / "src"
    expected = sources(base, approved["name"].replace("-", "_"))
    licenses = {
        "native/LICENSE" if native else "LICENSE": (ROOT / "LICENSE").read_bytes()
    }
    extra = {info + "METADATA", info + "WHEEL", record}
    if compiled:
        # The platform manifest always includes wheel-notices/*, even on non-musl builds.
        directory = NATIVE / "native"
        licenses = {
            "LICENSE": (ROOT / "LICENSE").read_bytes(),
            NOTICES: (directory / NOTICES).read_bytes(),
        }
        for name in wheels.RUNTIME_NOTICES:
            licenses["wheel-notices/" + name] = (
                directory / "wheel-notices" / name
            ).read_bytes()
        minor = tag.split("-")[0][2:]
        arch = "x86_64" if tag.endswith("x86_64") else "aarch64"
        target = (
            "darwin"
            if "macosx" in tag
            else arch + "-linux-" + ("musl" if "musllinux" in tag else "gnu")
        )
        binary = f"struct_sdk_native/_native.cpython-{minor}-{target}.so"
        require(files.get(binary), "missing compiled module")
        extra.update({binary, info + "sboms/struct-sdk-native.cyclonedx.json"})
        if "musllinux" in tag:
            key = "wheel-notices/NOTICE"
            actual = files.get(info + "licenses/" + key, b"")
            wheels.verify_dated_notice(licenses[key], actual)
            licenses[key] = actual
            extra.update(
                {
                    info + "sboms/auditwheel.cdx.json",
                    "struct_sdk_native.libs/" + wheels.ALPINE_RUNTIME[arch][0],
                }
            )
    elif not native:
        entry = approved["entry-points"]["opentelemetry_distro"]["struct"]
        expected[info + "entry_points.txt"] = (
            f"[opentelemetry_distro]\nstruct = {entry}\n".encode()
        )
    expected.update({info + "licenses/" + key: data for key, data in licenses.items()})
    inventory(files, extra | expected.keys())
    check_bytes(files, expected)
    metadata(files[info + "METADATA"], approved, licenses)


def node_outputs():
    # tshy emits the two module formats from the same source tree. Its -cjs
    # overrides replace the matching .ts outputs in the CommonJS build.
    outputs = {
        "package.json",
        "otel-bindings.cjs",
        "otel-bindings.d.cts",
        "private-trace.cjs",
        "private-trace.d.cts",
    }
    for source in (NODE / "src").rglob("*.ts"):
        module = source.relative_to(NODE / "src")
        outputs.update(module.with_suffix(s).as_posix() for s in (".js", ".d.ts"))
    return outputs


def unique_fields(pairs):
    result = dict(pairs)
    require(len(result) == len(pairs), "duplicate npm metadata field")
    return result


def check_npm(files, name, version):
    require("package/package.json" in files, "missing package manifest")
    pkg = json.loads(files["package/package.json"], object_pairs_hook=unique_fields)
    require(
        (pkg["name"], pkg["version"]) == (name, version) and not pkg.get("private"),
        "npm mismatch",
    )
    require(
        not pkg.get("publishConfig", {}).keys() - {"access", "provenance"},
        "unexpected npm publish settings",
    )
    require(pkg.get("license") == "MIT", "unexpected npm license")
    require(
        pkg["repository"]["url"] == "git+https://github.com/struct-dot-ai/struct.git",
        "npm provenance repository mismatch",
    )
    check_bytes(files, {"package/LICENSE": (ROOT / "LICENSE").read_bytes()})
    if name == "@struct-ai/cli":
        require("struct" in pkg["bin"], "missing struct executable")
        notice = (ROOT / "cli" / NOTICES).read_bytes()
        require(notice.strip(), "empty CLI attribution")
        check_bytes(files, {"package/" + NOTICES: notice})
        return
    require(
        pkg == json.loads((NODE / "package.json").read_bytes()), "npm manifest differs"
    )
    expected = {
        "package/package.json",
        "package/LICENSE",
        "package/README.md",
        "package/" + NOTICES,
    }
    check_bytes(
        files, {"package/" + n: (NODE / n).read_bytes() for n in ("README.md", NOTICES)}
    )
    esbuild_license = (ROOT / "licenses/esbuild-LICENSE.md").read_bytes()
    require(
        esbuild_license in files["package/" + NOTICES],
        "missing esbuild runtime license in npm notices",
    )
    entries = [pkg["main"], pkg["module"], pkg["types"], *pkg["bin"].values()]
    for export in pkg["exports"].values():
        for mode in ("import", "require"):
            entries.extend([export[mode]["default"], export[mode]["types"]])
    for entry in entries:
        require(
            files.get("package/" + entry.removeprefix("./")),
            f"missing npm entry {entry}",
        )
    for folder, kind in (("commonjs", "commonjs"), ("esm", "module")):
        base = f"package/dist/{folder}/"
        expected.update(base + n for n in node_outputs())
        require(expected <= files.keys(), "missing npm payload files")
        require(
            json.loads(files[base + "package.json"], object_pairs_hook=unique_fields)
            == {"type": kind},
            "wrong Node module type",
        )
        require(
            re.findall(
                rb"SDK_VERSION = ['\"]([^'\"]+)['\"]", files[base + "version.js"]
            )
            == [version.encode()],
            "unexpected Node SDK version",
        )
        serializer = files[base + "otlp-serializers.js"]
        banner = (
            b"/*! Copyright The OpenTelemetry Authors\n"
            b" * SPDX-License-Identifier: Apache-2.0\n"
            b" * Modified by Struct to bundle only the OTLP trace and log serializers.\n */\n"
        )
        require(serializer.startswith(banner), "missing serializer attribution")
        runtime = b"/*! esbuild runtime\n" + esbuild_license + b"*/\n"
        startup = (
            b"/*! Copyright The OpenTelemetry Authors\n"
            b" * SPDX-License-Identifier: Apache-2.0\n"
            b" * Modified by Struct to unref timeouts in automatic startup processors.\n */\n"
        )
        require(
            files[base + "preload-batches.js"].startswith(startup + runtime),
            "missing startup processor attribution or esbuild runtime license",
        )
        metric_banner = (
            b"/*! Copyright The OpenTelemetry Authors\n"
            b" * SPDX-License-Identifier: Apache-2.0\n"
            b" * Modified by Struct to bundle the OTLP metric serializer and exporter base.\n */\n"
        )
        require(
            files[base + "otel-bindings.cjs"].startswith(metric_banner + runtime),
            "missing metric serializer attribution or esbuild runtime license",
        )
        trace_banner = (
            b"/*! Copyright The OpenTelemetry Authors\n"
            b" * SPDX-License-Identifier: Apache-2.0\n"
            b" * Modified by Struct to isolate the private trace provider from module load hooks.\n */\n"
        )
        require(
            files[base + "private-trace.cjs"].startswith(trace_banner + runtime),
            "missing private trace attribution or esbuild runtime license",
        )
        if folder == "commonjs":
            require(
                serializer.startswith(banner + runtime), "missing esbuild runtime license"
            )
    inventory(files, expected)
    require(all(files.values()), "empty npm file")


def verify(path, name, version):
    if path.suffix == ".tgz" and name in ("@struct-ai/sdk", "@struct-ai/cli"):
        with tarfile.open(path, "r:gz") as archive:
            check_npm(tar_files(archive), name, version)
        return
    directory = NATIVE if name == wheels.PROJECT else PYTHON
    approved = project(directory)
    require(
        (approved["name"], approved["version"]) == (name, version),
        "source identity or version mismatch",
    )
    stem = name.replace("-", "_") + "-" + version
    if path.suffix == ".whl" and path.name.startswith(stem + "-"):
        check_wheel(path, stem, approved)
    elif directory == PYTHON and path.name == stem + ".tar.gz":
        with tarfile.open(path, "r:gz") as archive:
            check_sdist(tar_files(archive), stem, approved)
    else:
        raise ValueError("unexpected distribution")


def main():
    import argparse

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("package", choices=("node", "native", "python"))
    parser.add_argument("files", type=Path, nargs="+")
    args = parser.parse_args()
    if args.package == "node":
        approved = json.loads((NODE / "package.json").read_bytes())
    else:
        approved = project(NATIVE if args.package == "native" else PYTHON)
    for path in args.files:
        verify(path, approved["name"], approved["version"])
        print(f"Verified {path.name}")


if __name__ == "__main__":
    main()
