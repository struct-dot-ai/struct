"""Check project licenses and recreate notices from locked sources without building."""

import argparse
import hashlib
import json
import os
import re
import subprocess
import tomllib
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
NATIVE = Path("sdks/native/native")
DOC_LICENSE = Path("docs/LICENSE") if Path("docs/LICENSE").exists() else Path("external-docs/LICENSE")
RUBY = Path("sdks/native/ruby")
NODE = Path("sdks/node")
IMAGE = Path("image/licenses")
APACHE = IMAGE / "opentelemetry-collector-contrib.LICENSE"
NOTICES = "THIRD_PARTY_NOTICES.txt"
RUNTIME_NOTICES = {
    "COPYING.LIB": "a9bdde5616ecdd1e980b44f360600ee8783b1f99b8cc83a2beb163a0a390e861",
    "COPYING.RUNTIME": "9d6b43ce4d8de0c878bf16b54d8e7a10d9bd42b75178153e3af6a815bdc90f74",
    "COPYING3": "8ceb4b9ee5adedde47b31e975c1d90c73ad27b6b165a1dcd80c7c545eb65b903",
    "MUSL-COPYRIGHT": "f9bc4423732350eb0b3f7ed7e91d530298476f8fec0c6c427a1c04ade22655af",
    "NOTICE": "093b9bb42e67a8cab58f99ca67f4dddfb78e3b71fd97c9c43883281b360fe940",
    "SOFT-FP-NOTICE": "ce034f6112dcca40eb137f9958aaaae76f8c6f6405b25301b7db6f4011626dce",
    "SOURCE": "acde0d9a4ec003d628b119f979ae5ca2ceec921fab854add416f74b1ae9f88fc",
}
TARGETS = [
    f"{arch}-{os}"
    for arch in ("x86_64", "aarch64")
    for os in ("unknown-linux-gnu", "unknown-linux-musl", "apple-darwin")
]


def require(condition, message):
    if not condition:
        raise ValueError(message)


def checked(path, digest):
    data = path.read_bytes()
    require(hashlib.sha256(data).hexdigest() == digest, f"Review changes to {path}")
    return data.decode()


def check_project():
    mit_digest = "dfa9b2a3807a43f5cdd6b039bff52a37fca8f72b9392110398bcad9e222986f8"
    mit = checked(Path("LICENSE"), mit_digest)
    for directory in (NATIVE, RUBY, NODE, Path("sdks/python"), IMAGE):
        require((directory / "LICENSE").read_text() == mit, f"MIT text differs in {directory}")
    checked(DOC_LICENSE, mit_digest)
    checked(IMAGE / "clickhouse-rust-supplement.txt", "725c430cdaa6d4cd8973835cc8102894db4a56289e96af45ec9393209151592d")
    checked(IMAGE / "collector-sources.tsv", "549e2a7726fee26fb6dfd7479e5a739180a961673d4a20f5b34688c3f5528763")
    checked(
        IMAGE / "clickhouse-plotters.LICENSE",
        "cab8ff38785be68c4c914b6a01f871711b7c983e98c8f5c5f7057e31c46fe05c",
    )
    checked(
        IMAGE / "clickhouse.LICENSE", "af5d33e7f3dbbd25e889d8bdc61c83562c257d20c22386bb04106cd22937341a"
    )
    checked(
        IMAGE / "opentelemetry-collector-contrib.NOTICE",
        "6d7a5113049e69b6068c8304f4b2b67be17ae4a4679e1534539481cdcfda3dd9",
    )
    checked(
        IMAGE / "collector-go.txt",
        "70c71a5eeb269220c97adc151ec408771505c9b81f07d5fb6264540665578a69",
    )
    dockerfile = Path("image/Dockerfile").read_text().splitlines()
    require(
        "ARG COLLECTOR_IMAGE=otel/opentelemetry-collector-contrib:0.165.0@sha256:"
        "e40d61f10c9a617cca1ffd1be4d7e2b3a4b0f0001798ff07e58cabe82e618cea" in dockerfile,
        "Refresh collector notices for the new image",
    )
    require(
        "ARG CLICKHOUSE_IMAGE=clickhouse/clickhouse-server:26.6.8.7@sha256:"
        "2c870d77ea76e955fb1c8dad536ad40a1236b6093db0c4966e22d21d4428982b" in dockerfile,
        "Review ClickHouse license references for the new image",
    )
    for path, references in [
        (Path("THIRD_PARTY_NOTICES.md"), [NODE / NOTICES, NATIVE / NOTICES, RUBY / NOTICES]),
        (
            Path("image/THIRD_PARTY_NOTICES.md"),
            [
                "opentelemetry-collector-contrib.NOTICE", "rust-crates.tsv", "rust-supplement.txt",
                "collector-sources.tsv",
                "clickhouse-rust-supplement.txt",
                "collector-go.txt", "clickhouse-plotters.LICENSE",
            ],
        ),
    ]:
        inventory = path.read_text()
        for reference in references:
            require(str(reference) in inventory, f"Missing reference to {reference} in {path}")

    notices = NATIVE / "wheel-notices"
    require({f.name for f in notices.iterdir()} == set(RUNTIME_NOTICES), "Check Alpine runtime notices")
    for name, digest in RUNTIME_NOTICES.items():
        checked(notices / name, digest)

    for directory, files in [
        (Path("sdks/python"), ["LICENSE"]),
        (NATIVE.parent, ["native/LICENSE"]),
        (NATIVE, ["LICENSE", NOTICES, "wheel-notices/*"]),
    ]:
        project = tomllib.loads((directory / "pyproject.toml").read_text())["project"]
        require(
            project.get("license") == "MIT" and project.get("license-files") == files,
            f"Check MIT metadata and packaged notices in {directory}",
        )
        require(
            not any(s.startswith("License ::") for s in project.get("classifiers", [])),
            f"Use only the SPDX license expression in {directory}",
        )
    gem = (RUBY / "struct-sdk-native.gemspec").read_text()
    require(re.search(r'^  spec\.license = "MIT"$', gem, re.MULTILINE), "Check Ruby license")
    files = next(line for line in gem.splitlines() if line.strip().startswith("spec.files ="))
    require('"LICENSE"' in files and f'"{NOTICES}"' in files, "Check packaged gem notices")
    for directory in (Path("sdks/python"), RUBY, NODE):
        require(
            "[MIT License](LICENSE)" in (directory / "README.md").read_text(),
            f"Check license in {directory}/README.md",
        )


def node_notice(apache):
    manifest = json.loads((NODE / "package.json").read_text())
    packages = json.loads((NODE / "package-lock.json").read_text())["packages"]
    require(manifest.get("license") == packages[""].get("license") == "MIT", "Check npm license")
    require({"LICENSE", NOTICES} <= set(manifest["files"]), "Missing npm notices")
    startup_pins = {
        "sdk-logs": ("0.222.0", "sha512-+19YHODIjaUCArxleaJtuufFZVpz/xvvK+VllQqE+W8hHolxdoRwHfK/s667zezwh1hkx6FFF+oYzetYgqK+Bg=="),
        "sdk-metrics": ("2.12.1", "sha512-HeSblYhpds4QWliBE7ANCfoa2p3QH83uUxX4vO2qtk6BhIcqP7qDYYT36z3LOXftEBpdfbDStZxv+Cw5mqKX5g=="),
        "sdk-trace-base": ("2.12.1", "sha512-CMrcqFxTikYmYQCuHToBO4kQvWIseRk2ztzWidTd7VutIxj1rljvJZCZnFPJEGNOS7FvaSmRL21Jeuu3/wrCAQ=="),
        "sdk-trace-base/node_modules/@opentelemetry/sdk-trace": ("2.12.1", "sha512-vANdmCYnn+Ka/alBKxwICMl4Koa+aQBlRC9zAZy+Ig1Obbo3RZt2oiyv+8/gET5rrBBYrO3YniPcXfwZrN01rg=="),
        "semantic-conventions": ("1.45.0", "sha512-aOP45mbcOKbQVvFWfQmgoOPT8R2iwbbbgl83k4CujGV9BrJhFr3qG55MFpwFs4YLabpuW3HhzUY9eQxPlDqaZw=="),
    }
    startup = []
    for module, (version, integrity) in startup_pins.items():
        entry = packages["node_modules/@opentelemetry/" + module]
        require(
            entry["version"] == version and entry["integrity"] == integrity
            and entry["license"] == "Apache-2.0",
            f"Review startup processor dependency {module}",
        )
        startup.append(f"  @opentelemetry/{module.split('/')[-1]} {version}")
    startup_list = "\n".join(startup)
    name = "@opentelemetry/otlp-transformer"
    dep = packages["node_modules/" + name]
    require(
        dep["version"] == "0.222.0"
        and dep["license"] == "Apache-2.0"
        and dep["integrity"]
        == "sha512-/F3BZ89+CJQnZkMh2tCrtcdB+XT2Dxhj4FFE+WPQ//413hmFL0/RfEX6vgOIWGhiSzrkHWTK3+6SiT7K5/g/jQ==",
        "Review the bundled OpenTelemetry package and its license",
    )
    exporter_name = "@opentelemetry/exporter-metrics-otlp-http"
    exporter = packages["node_modules/" + exporter_name]
    require(
        exporter["version"] == "0.222.0"
        and exporter["license"] == "Apache-2.0"
        and exporter["integrity"]
        == "sha512-6Ko+0bgNP6V4G/RsmNBSk5lO1B/lo9z6tvLpFY3ykPPevXNzFmOW3C9hEmTt0zKCvHovyrol3TYlg4HVb5gwjg==",
        "Review the bundled OpenTelemetry metric exporter and its license",
    )
    trace_packages = {
        "sdk-trace-node": ("2.12.1", "sha512-nRe0mimXZHknAEW2PKN9VbmML+93il5okotyDIUMhgYJ0QPM999fsh7djH6HDheyAbXO/C24t/B4fOQbNap8Vw=="),
        "sdk-trace-base": ("2.12.1", "sha512-CMrcqFxTikYmYQCuHToBO4kQvWIseRk2ztzWidTd7VutIxj1rljvJZCZnFPJEGNOS7FvaSmRL21Jeuu3/wrCAQ=="),
        "sdk-trace-base/node_modules/@opentelemetry/sdk-trace": ("2.12.1", "sha512-vANdmCYnn+Ka/alBKxwICMl4Koa+aQBlRC9zAZy+Ig1Obbo3RZt2oiyv+8/gET5rrBBYrO3YniPcXfwZrN01rg=="),
        "semantic-conventions": ("1.45.0", "sha512-aOP45mbcOKbQVvFWfQmgoOPT8R2iwbbbgl83k4CujGV9BrJhFr3qG55MFpwFs4YLabpuW3HhzUY9eQxPlDqaZw=="),
    }
    for path, (version, integrity) in trace_packages.items():
        package = packages["node_modules/@opentelemetry/" + path]
        require(
            package["version"] == version
            and package["license"] == "Apache-2.0"
            and package["integrity"] == integrity,
            f"Review bundled {path} and its license",
        )
    esbuild = packages["node_modules/esbuild"]
    require(
        esbuild["version"] == "0.28.2"
        and esbuild["license"] == "MIT"
        and esbuild["integrity"]
        == "sha512-HKVLS8dvII+xoKW9kmqxbRKrnWEXfJJr/FZhhJmiqIB0e053QNYFqOBouTMO/k5sID4MvCiUCvv8b9M4h32wIA==",
        "Review the bundled esbuild runtime and its license",
    )
    mit = checked(
        Path("licenses/esbuild-LICENSE.md"),
        "b40ec5baec7bb34fa5b1c09521fa3cd52d5fad7adafed74932a2010d3612a681",
    )
    bundler = (NODE / "scripts/bundle-otlp-serializers.mjs").read_text()
    startup_note = "Modified by Struct to unref timeouts in automatic startup processors."
    require(startup_note in bundler, "Missing startup modification notice")
    modification = "Modified by Struct to bundle only the OTLP trace and log serializers."
    metric_modification = "Modified by Struct to bundle the OTLP metric serializer and exporter base."
    trace_modification = "Modified by Struct to isolate the private trace provider from module load hooks."
    require(
        name in bundler
        and exporter_name in bundler
        and metric_modification in bundler
        and trace_modification in bundler
        and "/*! Copyright The OpenTelemetry Authors" in bundler
        and "SPDX-License-Identifier: Apache-2.0" in bundler
        and modification in bundler
        and "esbuild/LICENSE.md" in bundler,
        "Review serializer bundling and license banners",
    )
    return f"""The ESM and CommonJS preload-batches.js bundles include code from:
{startup_list}
{startup_note}
Both include the esbuild runtime helpers licensed below.

The ESM and CommonJS otlp-serializers.js bundles include the trace and
log serializers from {name} {dep["version"]}.
{modification}
The otel-bindings.cjs bundles include the metric serializer from
{name} {dep["version"]} and the exporter base and
temporality preference from {exporter_name} {exporter["version"]}.
{metric_modification}
The private-trace.cjs bundles include @opentelemetry/sdk-trace-node,
@opentelemetry/sdk-trace-base and @opentelemetry/sdk-trace {trace_packages["sdk-trace-node"][0]},
and @opentelemetry/semantic-conventions {trace_packages["semantic-conventions"][0]}.
{trace_modification}
Copyright The OpenTelemetry Authors. Licensed under Apache-2.0.
https://github.com/open-telemetry/opentelemetry-js

{apache.rstrip()}

The CommonJS otlp-serializers.js, otel-bindings.cjs and private-trace.cjs bundles include runtime helpers from
esbuild {esbuild["version"]}.
https://github.com/evanw/esbuild

{mit}"""


def cargo(workspace, command, *args):
    return subprocess.check_output(
        ["cargo", command, "--offline", "--locked", *args], cwd=workspace, text=True
    )


def registry(workspace):
    data = json.loads(cargo(workspace, "metadata", "--format-version=1"))
    packages = {}
    for pkg in data["packages"]:
        if pkg["source"] is None:
            require(pkg["license"] == "MIT", f"Expected MIT for {pkg['name']}")
        else:
            require(
                pkg["source"] == "registry+https://github.com/rust-lang/crates.io-index",
                f"Review source for {pkg['name']}",
            )
            packages[pkg["name"], pkg["version"]] = pkg
    return packages


def native_crates(package):
    targets = [arg for target in TARGETS for arg in ("--target", target)]
    features = []
    if package == "struct-sdk-native":
        options = tomllib.loads((NATIVE / "pyproject.toml").read_text())["tool"]["maturin"]
        features = ["--features", ",".join(options["features"])]
    tree = cargo(
        NATIVE,
        "tree",
        "--package",
        package,
        "--edges",
        "normal",
        "--prefix",
        "none",
        "--format",
        "{p}",
        *targets,
        *features,
    )
    selected = set()
    for line in tree.splitlines():
        if line and " (/" not in line:  # Exclude path dependencies.
            name, version, *_ = line.split()
            selected.add((name, version.removeprefix("v")))
    require(selected, f"Empty dependency graph for {package}")
    return selected


def ring_isc(directory):
    # ring's top-level license also points to ISC notices in individual source files.
    notices = set()
    for path in directory.rglob("*"):
        if path.suffix in {".rs", ".c", ".h", ".inl"}:
            header = path.read_text().split("Permission to use, copy,", 1)
            if len(header) == 2:
                notices.update(
                    re.findall(r"^(?:/\*|//| \*) ((?:Portions )?Copyright .+)", header[0], re.MULTILINE)
                )
    require(any("Google Inc." in s for s in notices), "Review ring source notices")
    return "\n".join(sorted(notices)) + "\n\n" + (directory / "LICENSE-other-bits").read_text()


def source_notices():
    # Reviewed exceptions inside ordinary source files. Ranges are inclusive,
    # one-based lines, hashed as UTF-8 joined with LF without a final newline.
    table = checked(
        Path("licenses/rust-source-notices.tsv"),
        "0375c194057d76ff6d1c8e756afb374c1ea6067675b4ee1d7ba049f60b5a42bb",
    )
    notices = defaultdict(list)
    for row in table.splitlines()[1:]:
        name, version, path, first, last, digest = row.split("\t")
        notices[name].append((version, path, int(first), int(last), digest))
    return notices


def source_excerpt(root, path, first, last, digest):
    source = root / path
    require(source.is_file(), f"Missing source notice in {path}")
    lines = source.read_text(encoding="utf-8").splitlines()
    text = "\n".join(lines[first - 1 : last])
    require(hashlib.sha256(text.encode()).hexdigest() == digest, f"Review source notice in {path}")
    return text


def standard_library_notices(groups):
    # The minimal CI toolchain omits share/doc/rust/COPYRIGHT-library.html.
    # Keep its applicable in-tree credits and grants with the pinned release.
    toolchain = tomllib.loads(Path("rust-toolchain.toml").read_text())["toolchain"]
    require(toolchain["channel"] == "1.99.1", "Review Rust standard library notices")
    rust = checked(
        Path("licenses/rust-LICENSE-MIT"),
        "b71bd43a069ca0641a9ecfe585ca7b3c53b5cc1608f8b68321168698e28b5ea1",
    )
    groups[rust.rstrip()].extend([
        "Rust standard library / https://github.com/rust-lang/rust/blob/1.99.1/LICENSE-MIT",
        "library/backtrace / Copyright (c) 2014 Alex Crichton",
        "library/std/src/sync/mpmc / Copyright (c) 2019 The Crossbeam Project Developers",
    ])
    unicode_license = checked(
        Path("licenses/rust-Unicode-3.0.txt"),
        "f5062c9a188d81dfe66b56db4182dcf9e4b17c0d9b0d311a8e20b3a1b075c443",
    )
    groups[unicode_license.rstrip()].append(
        "Rust 1.99.1 library/core/src/unicode (except mod.rs) / licenses/Unicode-3.0.txt"
    )
    dependencies = checked(
        Path("licenses/rust-std-dependencies.txt"),
        "31ed55444fa5d97243fe1568cb431c2a55d207e2bea354ffd905c62be1d41fae",
    )
    groups[dependencies.rstrip()].append("Rust 1.99.1 / standard library dependencies")


def rust_notices(packages, selected, apache, *, image=False, image_texts=None):
    # Group identical texts without dropping crate names, original paths or copyrights.
    groups = defaultdict(list)
    standard_library_notices(groups)
    inline = source_notices()
    for name, version in sorted(selected):
        pkg = packages[name, version]
        root = Path(pkg["manifest_path"]).parent
        label = f"{name} {version} ({pkg['license']})"
        require(pkg["license"], f"Review {name} license")
        files = {}
        # Require the actual license, not just a copyright or NOTICE. The image
        # emits top-level files separately. Check them against the source crate.
        has_license = False
        for file in sorted(root.rglob("*")):
            license_dir = file.parent == root / "LICENSES"
            # A LICENSES directory can contain notices and documentation too.
            # Review new license IDs before counting them as the grant.
            is_license = (
                license_dir and file.name in {"Apache-2.0.txt", "MIT.txt"}
            ) or file.name.lower().startswith(("license", "licence", "copying", "unlicense"))
            if not file.is_file() or not (
                is_license or file.name.lower().startswith(("copyright", "notice"))
            ):
                continue
            relative = file.relative_to(root)
            if is_license and (file.parent == root or license_dir):
                body = file.read_text()
                require(body.strip(), f"Empty license for {label}")
                if image:
                    section = (image_texts or {}).get((name, version), "")
                    require(
                        f"--- {relative}\n\n{body}" in section, f"Missing image license for {label}"
                    )
                has_license = True
            # image/rust-crates.sh already emits top-level files and the C libraries.
            if image and (
                file.parent == root or license_dir or name in {"rdkafka-sys", "zstd-sys", "libz-sys"}
            ):
                continue
            if name == "libz-sys" and len(relative.parts) > 1 and str(relative) != "src/zlib/LICENSE":
                continue
            files[str(relative)] = file.read_text()
        for reviewed, path, first, last, digest in inline.get(name, ()):
            require(version == reviewed, f"Review source notices for {label}")
            files[f"{path}:{first}-{last}"] = source_excerpt(root, path, first, last, digest)
        if name == "ring":
            files["ISC source notices"] = ring_isc(root)
        if name in {"opentelemetry", "opentelemetry_sdk", "opentelemetry-proto"}:
            require(pkg["license"] == "Apache-2.0", f"Review {name}")
            files["OpenTelemetry Authors, Apache-2.0"] = apache
            has_license = True
        if name == "rdkafka-sys":
            # rust-rdkafka's workspace license is omitted from the bindings archive.
            require(version == "4.10.0+2.12.1", "Review rust-rdkafka bindings")
            license_path = Path(packages["rdkafka", "0.39.0"]["manifest_path"]).with_name("LICENSE")
            files["rust-rdkafka LICENSE"] = checked(
                license_path, "170c12ecdda861b90f057a788f70b5d270a9f7292fd06263ec1d6bffc404f933"
            )
            has_license = True
        require(has_license, f"No license text for {label}")
        for path, text in files.items():
            normalized = "\n".join(line.rstrip() for line in text.splitlines()).strip("\n")
            require(normalized, f"Empty notice for {label}")
            groups[normalized].append(f"{label} / {path}")

    header = (
        "Supplement to rust-crates-licences.txt for the Struct image."
        if image
        else "Third-party notices for the native extension. This list includes normal\n"
        "Cargo dependencies and macros across Linux (glibc and musl) and macOS\n"
        "on x86_64 and aarch64. Individual builds may use a subset."
    )
    sections = [header + "\nSources by name and version at https://crates.io/"]
    for text, labels in groups.items():
        sections.append("=" * 72 + "\n" + "\n".join(labels) + "\n\n" + text)
    return "\n\n".join(sections) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true", help="regenerate third-party notices")
    args = parser.parse_args()
    check_project()
    # Byte-identical in the locked Node transformer and the Rust OpenTelemetry source.
    apache = checked(APACHE, "c71d239df91726fc519c6eb72d318ec65820627232b2f796219e87dcf35d0ab4")
    outputs = {NODE / NOTICES: node_notice(apache)}
    native = registry(NATIVE)
    for directory, package in [(NATIVE, "struct-sdk-native"), (RUBY, "struct-sdk-native-ruby")]:
        selected = native_crates(package)
        outputs[directory / NOTICES] = rust_notices(native, selected, apache)
        print(f"{package}: {len(selected)} dependencies")

    inventory = subprocess.check_output(["image/rust-crates.sh"], text=True)
    require(
        inventory == (IMAGE / "rust-crates.tsv").read_text(), "Refresh image/licenses/rust-crates.tsv"
    )
    crates = {tuple(line.split("\t")[:2]) for line in inventory.splitlines()[1:]}
    texts = subprocess.check_output(["image/rust-crates.sh", "--texts"], text=True)
    sections = {}
    for section in texts.split("\n" + "=" * 100 + "\n")[1:]:
        heading, _, contents = section.partition("\n")
        match = re.fullmatch(r"([\w-]+) ([\w.+-]+): .+", heading)
        if match:
            sections[match.groups()] = contents
    require(crates == sections.keys(), "Check image license inventory")
    outputs[IMAGE / "rust-supplement.txt"] = rust_notices(
        registry(ROOT), crates, apache, image=True, image_texts=sections
    )

    print(f"Image: {len(crates)} dependencies")
    for path, expected in outputs.items():
        if args.write:
            path.write_text(expected)
        else:
            require(path.read_text() == expected, f"Stale {path}, run scripts/check_licenses.py --write")
    print("License metadata and notices checked.")


if __name__ == "__main__":
    os.chdir(ROOT)
    main()
