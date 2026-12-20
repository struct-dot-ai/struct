"""The struct-sdk-native gem lane's receipt: every gem's digest, the digest of each extension inside
it, and the installed checks that passed on its platform, one per supported Ruby minor. Fails unless
every platform gem holds exactly one extension per minor (`lib/struct_sdk_native/<minor>/`) and
every gem, the generic one included, passed its check on every minor with that minor's extension.

    python3 struct_sdk_native_gem_receipt.py <gems dir> <checks dir> [<unchecked platform>...] > RECEIPT.json

A run that did not check a platform names it after the directories. Its gem must still be
complete, the receipt lists it under `unchecked_platforms`, and no gem of it is marked checked.
"""

from __future__ import annotations

import hashlib
import io
import json
import os
import sys
import tarfile
from pathlib import Path

PLATFORMS = (
    "x86_64-linux-gnu",
    "aarch64-linux-gnu",
    "x86_64-linux-musl",
    "aarch64-linux-musl",
    "arm64-darwin",
    "x86_64-darwin",
)
# The Ruby minors struct-sdk supports: RUBY_MINORS in native-wheels.yml.
MINORS = ("3.3", "3.4", "4.0")


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def extensions(gem: Path) -> dict[str, str]:
    """Each compiled file in a gem's data archive, by path, with its SHA-256."""
    found: dict[str, str] = {}
    with tarfile.open(gem) as outer:
        member = outer.extractfile("data.tar.gz")
        if member is None:
            raise SystemExit(f"{gem.name}: no data.tar.gz")
        with tarfile.open(fileobj=io.BytesIO(member.read()), mode="r:gz") as data:
            for entry in data.getmembers():
                if entry.isfile() and entry.name.endswith((".so", ".bundle")):
                    handle = data.extractfile(entry)
                    if handle is not None:
                        found[entry.name] = sha256(handle.read())
    return found


def platform_of(gem: Path) -> str:
    """A gem file is named <name>-<version>[-<platform>].gem."""
    stem = gem.name.removesuffix(".gem")
    for platform in PLATFORMS:
        if stem.endswith("-" + platform):
            return platform
    return "ruby"


def main(gems_dir: str, checks_dir: str, *unchecked: str) -> int:
    unknown = sorted(set(unchecked) - set(PLATFORMS))
    if unknown:
        raise SystemExit(f"unknown platforms: {', '.join(unknown)}")
    gems = sorted(Path(gems_dir).glob("*.gem"))
    checks = {
        path.stem: json.loads(path.read_text())
        for path in Path(checks_dir).glob("*.json")
    }
    entries = []
    versions = set()
    for gem in gems:
        platform = platform_of(gem)
        stem = gem.stem if platform == "ruby" else gem.stem.removesuffix("-" + platform)
        version = stem.removeprefix("struct-sdk-native-")
        if version == stem or not version:
            raise SystemExit(f"unexpected gem name: {gem.name}")
        versions.add(version)
        built = extensions(gem)
        if platform == "ruby" and built:
            raise SystemExit(f"{gem.name}: the generic gem holds compiled files")
        if platform != "ruby":
            suffix = "bundle" if "darwin" in platform else "so"
            expected = {
                f"lib/struct_sdk_native/{minor}/struct_sdk_native.{suffix}"
                for minor in MINORS
            }
            if set(built) != expected:
                missing = sorted(expected - set(built))
                raise SystemExit(
                    f"{gem.name}: expected one extension per Ruby minor {', '.join(MINORS)}; "
                    f"missing {missing or 'none'}, unexpected {sorted(set(built) - expected) or 'none'}"
                )
        installed = {}
        for minor in () if platform in unchecked else MINORS:
            check = checks.get(
                f"{'generic' if platform == 'ruby' else platform}-{minor}"
            )
            if not check or not check.get("passed"):
                raise SystemExit(
                    f"{gem.name}: no passing installed check on Ruby {minor}"
                )
            if check.get("gem_version") != version:
                raise SystemExit(f"{gem.name}: the Ruby {minor} check installed a different version")
            if not str(check.get("ruby", "")).startswith(minor + "."):
                raise SystemExit(
                    f"{gem.name}: the Ruby {minor} check ran on Ruby {check.get('ruby')}"
                )
            if (
                platform != "ruby"
                and check.get("extension_sha256")
                != built[f"lib/struct_sdk_native/{minor}/struct_sdk_native.{suffix}"]
            ):
                raise SystemExit(
                    f"{gem.name}: the Ruby {minor} check did not load this gem's {minor} extension"
                )
            installed[minor] = check
        entries.append(
            {
                "gem": gem.name,
                "platform": platform,
                "sha256": sha256(gem.read_bytes()),
                "extensions": built,
                "installed_checks": installed,
            }
        )
    platforms = {entry["platform"] for entry in entries}
    missing = sorted(set(PLATFORMS + ("ruby",)) - platforms)
    if missing:
        raise SystemExit(f"missing gems: {', '.join(missing)}")
    if len(versions) != 1 or len(entries) != len(platforms):
        raise SystemExit("expected exactly one gem per platform, all at the same version")
    json.dump(
        {
            "source_sha": os.environ.get("SOURCE_SHA"),
            "run_id": os.environ.get("RUN_ID"),
            "unchecked_platforms": sorted(set(unchecked)),
            "gems": entries,
        },
        sys.stdout,
        indent=2,
        sort_keys=True,
    )
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
