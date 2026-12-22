"""Build and verify the standalone struct-sdk-native wheel set.

Require one fallback and a native wheel per supported interpreter and platform.
Check all members for build paths, validate the CycloneDX dependency graph and
verify the bundled musl runtime and its notices. The installed checks run on
bare interpreters, including Python 3.10, using only the standard library.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import zipfile
import zlib
from collections.abc import Mapping
from datetime import date, datetime, timezone
from importlib import import_module
from pathlib import Path

PROJECT = "struct-sdk-native"
REPO = Path(__file__).resolve().parents[2]
MANIFEST = REPO / "sdks/native/pyproject.toml"
IDENTITY_VECTORS = REPO / "contracts/sil/identity/identity-vectors.json"
# Stage just the inputs to the nested Cargo workspace and the path-remapping helper.
WHEEL_INPUTS = (
    ".github/scripts/struct_sdk_native_wheels.py",
    ".cargo",
    "rust-toolchain.toml",
    "crates/sil-core",
    "contracts/sil/schema",
    "crates/struct-observation-codec",
    "sdks/native/.cargo",
    "sdks/native/native",
)
NATIVE_TAGS = (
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
)
FALLBACK_TAG = "py3-none-any"
COMPILED_SUFFIXES = (".so", ".pyd", ".dylib")
NEUTRAL_SOURCE_ROOT = "/repo"
NEUTRAL_CARGO_HOME = "/cargo"
HOME_FOLDER = re.compile(rb"/(?:Users|home|root|\.cargo|\.rustup|var/folders)/")
UNREADABLE = (OSError, ValueError, EOFError, RuntimeError, zipfile.BadZipFile, zlib.error)


def expected_wheels(version: str, skip_platforms: tuple[str, ...] = ()) -> set[str]:
    module = PROJECT.replace("-", "_")
    tags = [tag for tag in NATIVE_TAGS if tag.split("-", 2)[2] not in skip_platforms]
    return {f"{module}-{version}-{tag}.whl" for tag in (*tags, FALLBACK_TAG)}


def manifest_version(manifest: Path = MANIFEST) -> str:
    import tomllib

    project = tomllib.loads(manifest.read_text())["project"]
    if project["name"] != PROJECT:
        raise SystemExit(f"Unexpected manifest: package name is {project['name']!r}, expected {PROJECT!r}")
    return project["version"]


def dist_problems(dist: Path, version: str, skip_platforms: tuple[str, ...] = ()) -> list[str]:
    """Why this directory is not exactly the wheel set for `version`, less any skipped platforms."""
    unknown = sorted(set(skip_platforms) - {tag.split("-", 2)[2] for tag in NATIVE_TAGS})
    if unknown:
        return [f"unknown platform {platform}" for platform in unknown]
    found = {path.name for path in dist.iterdir()}
    expected = expected_wheels(version, skip_platforms)
    problems = [f"missing {name}" for name in sorted(expected - found)]
    problems += [f"unexpected {name}" for name in sorted(found - expected)]
    for name in sorted(found & expected):
        with zipfile.ZipFile(dist / name) as wheel:
            compiled = [n for n in wheel.namelist() if n.endswith(COMPILED_SUFFIXES)]
        if FALLBACK_TAG in name and compiled:
            problems.append(f"{name} contains compiled files: {compiled}")
        if FALLBACK_TAG not in name and not compiled:
            problems.append(f"{name} has no compiled module")
    return problems


def leak_patterns() -> dict[str, re.Pattern[bytes]]:
    # The repository name may also be the public package name. Check paths
    # instead of rejecting legitimate package names or URLs in metadata.
    return {
        "a checkout path": re.compile(rb"/(?:__w|work)/[^/\s]+/[^/\s]+/"),
        "a home folder": HOME_FOLDER,
    }


def inventory_problems(data: bytes) -> list[str]:
    """Shape checks that keep a CycloneDX inventory's dependency graph whole and unambiguous."""
    invalid = ["is not a CycloneDX inventory with components and a dependency graph"]
    try:
        bom = json.loads(data)
        root = bom["metadata"]["component"]
        components = [root, *bom["components"]]
        listed = [component["bom-ref"] for component in components]
        known = listed + [part["bom-ref"] for part in root.get("components", [])]
        graph = [(entry["ref"], entry.get("dependsOn", [])) for entry in bom["dependencies"]]
        sources = [ref for ref, _ in graph]
        targets = [ref for _, depends in graph for ref in depends]
        shaped = (
            bom["bomFormat"] == "CycloneDX"
            and re.fullmatch(r"\d+\.\d+", bom["specVersion"])
            and len(listed) > 1
            and all(isinstance(c[k], str) and c[k] for c in components for k in ("type", "name", "version"))
            and all(isinstance(depends, list) and (ref != listed[0] or depends) for ref, depends in graph)
            and all(isinstance(ref, str) and ref for ref in known + sources + targets)
        )
    except (AttributeError, KeyError, TypeError, ValueError):
        return invalid
    if not shaped:
        return invalid
    repeated = len(set(known)) < len(known) or len(set(sources)) < len(sources)
    repeated = repeated or any(len(set(depends)) < len(depends) for _, depends in graph)
    missing = len(set(listed) - set(sources))
    unknown = len(set(sources + targets) - set(known))
    return [
        problem
        for problem, found in (
            ("repeats a reference", repeated),
            (f"components without a dependency entry: {missing}", missing),
            (f"references to unlisted components: {unknown}", unknown),
        )
        if found
    ]


# Alpine 3.22 GCC 14.2.0-r6, after the wheel repair step changes the SONAME.
ALPINE_RUNTIME = {
    "aarch64": ("libgcc_s-2d945d6c.so.1", "35d3a03b621ff2ba18dcf4a727cd42b016b5ae332f37fb963c2a3f5744e1c046"),
    "x86_64": ("libgcc_s-0cd532bd.so.1", "42b5f2c8ca13e5e173d837f5117a04b6c042437548112bde7879251ae8dcff8f"),
}
RUNTIME_NOTICES = ("COPYING.RUNTIME", "COPYING3", "COPYING.LIB", "MUSL-COPYRIGHT", "SOFT-FP-NOTICE", "NOTICE", "SOURCE")


def utc_day() -> date:
    return datetime.now(timezone.utc).date()


def dated_notice(template: bytes, day: date) -> bytes:
    return template + (
        f"\nVillageAI Inc. modified the libgcc_s SONAME during wheel repair on {day.isoformat()} UTC.\n"
    ).encode("ascii")


def verify_dated_notice(template: bytes, actual: bytes) -> None:
    """Later checks may run on another day. Only the ISO date can vary."""
    match = re.search(rb" ([0-9]{4}-[0-9]{2}-[0-9]{2}) UTC\.\n\Z", actual)
    if not match:
        raise ValueError("missing GCC modification date")
    day = date.fromisoformat(match[1].decode("ascii"))
    # GCC 14.2 was released on 2024-08-01. A repair cannot predate it.
    if not date(2024, 8, 1) <= day <= utc_day() or actual != dated_notice(template, day):
        raise ValueError("invalid GCC modification notice")


def build_musl(project: Path, command: list[str]) -> None:
    """Bracket Maturin's repair in UTC. Stamp only the disposable build context."""
    notice = project / "wheel-notices/NOTICE"
    template = notice.read_bytes()
    dist = project / "dist"
    if any(dist.glob("*.whl")):
        raise SystemExit("Use a clean wheel output directory")
    day = utc_day()
    expected = dated_notice(template, day)
    try:
        notice.write_bytes(expected)
        subprocess.run(command, cwd=project, check=True)
        if utc_day() != day:
            raise SystemExit("Repair crossed a UTC date boundary. Rebuild in a fresh context")
    finally:
        notice.write_bytes(template)
    paths = sorted(dist.glob("*.whl"))
    if not paths:
        raise SystemExit("Missing repaired wheels")
    for path in paths:
        info = "-".join(path.name.split("-")[:2]) + ".dist-info"
        member = f"{info}/licenses/wheel-notices/NOTICE"
        with zipfile.ZipFile(path) as wheel:
            if (
                "-musllinux_" not in path.name
                or wheel.namelist().count(member) != 1
                or wheel.read(member) != expected
            ):
                raise SystemExit(f"Incorrect GCC repair notice in {path.name}")
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        print(f"{path.name} sha256={digest} GCC repair date {day.isoformat()} UTC")


def runtime_problems(path: Path, wheel: zipfile.ZipFile) -> list[str]:
    """Never ship an unreviewed runtime or a stale source pointer in a musl wheel."""
    libraries = [name for name in wheel.namelist() if Path(name).name.startswith("libgcc_s")]
    if "-musllinux_" not in path.name:
        return ["unexpected GCC runtime"] if libraries else []
    expected = next((value for arch, value in ALPINE_RUNTIME.items() if path.name.endswith(f"_{arch}.whl")), None)
    if not expected or libraries != [f"struct_sdk_native.libs/{expected[0]}"]:
        return ["unrecognized or missing Alpine runtime"]
    if hashlib.sha256(wheel.read(libraries[0])).hexdigest() != expected[1]:
        return ["Alpine runtime changed, review source and notices"]
    info = "-".join(path.name.split("-")[:2]) + ".dist-info"
    notices = REPO / "sdks/native/native/wheel-notices"
    headers = wheel.read(f"{info}/METADATA").split(b"\n\n", 1)[0].splitlines()
    problems = []
    for name in RUNTIME_NOTICES:
        member = f"{info}/licenses/wheel-notices/{name}"
        if f"License-File: wheel-notices/{name}".encode() not in headers or wheel.namelist().count(member) != 1:
            problems.append(f"missing or stale GCC license entry {name}")
            continue
        expected_bytes = (notices / name).read_bytes()
        if name == "NOTICE":
            try:
                verify_dated_notice(expected_bytes, wheel.read(member))
            except ValueError:
                problems.append("missing or stale GCC license entry NOTICE")
        elif wheel.read(member) != expected_bytes:
            problems.append(f"missing or stale GCC license entry {name}")
    return problems


def wheel_hygiene_problems(path: Path, patterns: Mapping[str, re.Pattern[bytes]]) -> list[str]:
    """Read every member in full. Messages name a member by number and role, never by its text."""
    try:
        wheel = zipfile.ZipFile(path)
    except UNREADABLE:
        return [f"{path.name} is not a readable wheel"]
    problems: list[str] = []
    compiled = inventories = 0
    with wheel:
        try:
            problems.extend(f"{path.name}: {problem}" for problem in runtime_problems(path, wheel))
        except (*UNREADABLE, KeyError):
            problems.append(f"{path.name}: unreadable runtime metadata")
        for number, member in enumerate(wheel.infolist(), 1):
            name = member.filename
            role = (
                "compiled module" if name.endswith(COMPILED_SUFFIXES)
                else "inventory" if name.endswith(".cyclonedx.json")
                else "metadata" if ".dist-info/" in name
                else "file"
            )
            label = f"{path.name}: member {number} ({role})"
            try:
                content = wheel.read(member)
            except UNREADABLE as error:
                problems.append(f"{label} could not be read ({type(error).__name__})")
                continue
            data = name.encode() + b"\n" + content
            problems += [
                f"{label} holds {kind} ({count}x)"
                for kind, pattern in patterns.items()
                if (count := len(pattern.findall(data)))
            ]
            compiled += role == "compiled module"
            if role == "inventory":
                inventories += 1
                problems += [f"{label} {problem}" for problem in inventory_problems(content)]
    if compiled and not inventories:
        problems.append(f"{path.name} has a compiled module but no CycloneDX inventory")
    return problems


def hygiene_problems(dist: Path, patterns: Mapping[str, re.Pattern[bytes]] | None = None) -> list[str]:
    """Why a wheel in `dist` fails the content checks."""
    patterns = leak_patterns() if patterns is None else patterns
    wheels = sorted(dist.glob("*.whl"))
    if not wheels:
        return ["no wheels to check"]
    return [problem for wheel in wheels for problem in wheel_hygiene_problems(wheel, patterns)]


def build_context(destination: Path, repo: Path = REPO) -> None:
    """Copy the tracked wheel inputs, as checked out, to a new folder to build in."""
    tracked = subprocess.check_output(["git", "ls-files", "-z", "--", *WHEEL_INPUTS], cwd=repo)
    destination.mkdir(parents=True)
    for name in map(os.fsdecode, filter(None, tracked.split(b"\0"))):
        (destination / name).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(repo / name, destination / name, follow_symlinks=False)


def include_notices(context: Path) -> None:
    """Extend only the staged project, preserving its configured license files."""
    import tomllib

    manifest = context / "sdks/native/native/pyproject.toml"
    source = manifest.read_text()
    metadata = tomllib.loads(source)
    files = metadata["project"]["license-files"]
    if "wheel-notices/*" in files:
        return
    files.append("wheel-notices/*")
    updated = re.sub(
        r"(?m)^license-files\s*=\s*\[[^\]]*\]",
        lambda _: "license-files = " + json.dumps(files),
        source,
        count=1,
    )
    if tomllib.loads(updated) != metadata:
        raise SystemExit("Could not stage the runtime notice files")
    manifest.write_text(updated)


def remap_flags(context: Path, environ: Mapping[str, str] = os.environ) -> str:
    """RUSTFLAGS recording the build folder and Cargo's home, as given and as resolved through
    links, under neutral roots. rustc applies the last matching prefix, so the longest goes last."""
    home = environ.get("HOME") or os.path.expanduser("~")
    roots = {str(context): NEUTRAL_SOURCE_ROOT, os.path.join(home, ".cargo"): NEUTRAL_CARGO_HOME}
    if environ.get("CARGO_HOME"):
        roots[environ["CARGO_HOME"]] = NEUTRAL_CARGO_HOME
    prefixes = {
        spelling: neutral
        for path, neutral in roots.items()
        for spelling in (os.path.abspath(path), os.path.realpath(path))
    }
    flags = [
        f"--remap-path-prefix={path}={neutral}"
        for path, neutral in sorted(prefixes.items(), key=lambda item: len(item[0]))
        if path != neutral
    ]
    if any(character.isspace() for flag in flags for character in flag):
        raise SystemExit("Refusing to build: RUSTFLAGS cannot carry a path with white space")
    return " ".join(flags)


def sil_problems(expect: str) -> list[str]:
    """Check the SIL compiler. A digest that differs on one platform would split identity."""
    from struct_sdk_native import sil

    status = sil.compiler_status()
    if expect == "fallback":
        wanted = "native_module_missing"
        return [] if status.reason == wanted else [f"the SIL compiler reports {status.reason!r}, expected {wanted!r}"]
    if not status.available:
        return [f"the SIL compiler is unavailable: {status.reason}"]
    problems = []
    for vector in json.loads(IDENTITY_VECTORS.read_text()):
        name = vector["name"]
        source = json.dumps(vector["definition"]).encode()
        if name == "ruby-boundary-events/checkout.failed/0":
            try:
                sil.compile_definition(source, runtime=vector["runtime"])
            except sil.SilRefused as error:
                if [problem.code for problem in error.diagnostics] != ["unsupported_on_runtime"]:
                    problems.append(f"retired identity vector {name} refused for the wrong reason")
            else:
                problems.append(f"retired identity vector {name} was accepted")
            continue
        if sil.compile_definition(source, runtime=vector["runtime"]).content_digest != vector["content_digest"]:
            problems.append(f"identity vector {name} digests differently")
    return problems


def installed_problems(expect: str) -> list[str]:
    """Check the wheel the installer picked in this interpreter."""
    from struct_sdk_native import capability_report

    # Before the report, which is what loads the compiled module.
    eager = "struct_sdk_native._native" in sys.modules
    report = capability_report()
    print(report)
    native = expect == "native"
    wanted = {
        "available": native,
        "native_loaded": native,
        "reason": None if native else report.reason,
    }
    problems = ["importing struct_sdk_native loaded the compiled module"] if eager else []
    if not native and report.reason not in {"native_module_missing", "unsupported_platform"}:
        problems.append("the fallback wheel did not report missing native capability")
    if native and report.native_loaded:
        compiled = import_module("struct_sdk_native._native")
        if not compiled.adapter_layout_verified():
            problems.append("the CPython adapter refused this interpreter's object layouts")
        if hasattr(compiled, "_adapter_read"):
            problems.append("the wheel contains the adapter's test surface")
    return (
        problems
        + [
            f"{field} is {getattr(report, field)!r}, expected {value!r}"
            for field, value in wanted.items()
            if getattr(report, field) != value
        ]
        + sil_problems(expect)
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    check_dist = commands.add_parser("check-dist", help="Require the exact, clean wheel set in a directory")
    check_dist.add_argument("dist", type=Path)
    check_dist.add_argument(
        "--skip-platform", action="append", default=[], help="Accept a set without this platform's wheels"
    )
    check_hygiene = commands.add_parser("check-hygiene", help="Require clean members in every wheel here")
    check_hygiene.add_argument("dist", type=Path)
    context = commands.add_parser("build-context", help="Copy the tracked wheel inputs to a new folder")
    context.add_argument("destination", type=Path)
    remap = commands.add_parser("remap-flags", help="Print RUSTFLAGS that record neutral source paths")
    remap.add_argument("context", type=Path)
    notices = commands.add_parser("include-notices", help="Add runtime notices to a staged musl build")
    notices.add_argument("context", type=Path)
    musl = commands.add_parser("build-musl", help="Date the staged runtime notice during wheel repair")
    musl.add_argument("build", nargs=argparse.REMAINDER)
    check_installed = commands.add_parser("check-installed", help="Check the wheel installed here")
    check_installed.add_argument("--expect", choices=("native", "fallback"), required=True)
    args = parser.parse_args()

    if args.command == "build-musl":
        if args.build[:2] != ["maturin", "build"]:
            parser.error("build-musl requires maturin build")
        build_musl(Path.cwd(), args.build)
        return 0

    if args.command == "include-notices":
        include_notices(args.context)
        return 0

    if args.command == "build-context":
        build_context(args.destination)
        return 0

    if args.command == "remap-flags":
        print(remap_flags(args.context))
        return 0

    if args.command == "check-installed":
        problems = installed_problems(args.expect)
    else:
        problems = hygiene_problems(args.dist)
        if args.command == "check-dist" and not problems:
            problems = dist_problems(args.dist, manifest_version(), tuple(args.skip_platform))
    for problem in problems:
        print(f"::error::{problem}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    raise SystemExit(main())
