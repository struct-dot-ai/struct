"""Check downloaded gem metadata and payloads before issuing the installed-check receipt."""

import gzip
import hashlib
import io
import re
import sys
import tarfile
import tomllib
from pathlib import Path

import yaml
from release_archives import (
    NATIVE,
    NOTICES,
    ROOT,
    check_bytes,
    inventory,
    require,
    tar_files,
)
from struct_sdk_native_gem_receipt import MINORS, platform_of

RUBY = NATIVE / "ruby"


class GemLoader(yaml.BaseLoader):
    """Read Ruby's tagged YAML as plain strings, sequences and mappings only."""

    def construct_mapping(self, node, deep=False):
        fields = super().construct_mapping(node, deep)
        require(len(fields) == len(node.value), "duplicate gem metadata field")
        return fields


def verify_gem(path):
    with tarfile.open(path, "r:") as outer:
        members = tar_files(outer)
    inventory(members, {"metadata.gz", "data.tar.gz", "checksums.yaml.gz"})
    checksums = yaml.load(
        gzip.decompress(members["checksums.yaml.gz"]), Loader=GemLoader
    )
    for algorithm in ("SHA256", "SHA512"):
        for member in ("metadata.gz", "data.tar.gz"):
            digest = hashlib.new(algorithm.lower(), members[member]).hexdigest()
            require(
                checksums[algorithm][member] == digest,
                f"incorrect gem checksum for {member}",
            )

    spec = yaml.load(gzip.decompress(members["metadata.gz"]), Loader=GemLoader)
    with tarfile.open(fileobj=io.BytesIO(members["data.tar.gz"]), mode="r:gz") as inner:
        files = tar_files(inner)
    version = tomllib.loads((NATIVE / "native/ruby-ext/Cargo.toml").read_text())[
        "package"
    ]["version"]
    source = (RUBY / "lib/struct_sdk_native/version.rb").read_text()
    require(
        re.findall(r'^\s*VERSION = "([^"]+)"', source, re.MULTILINE) == [version],
        "Ruby source version differs",
    )
    platform = platform_of(path)
    suffix = "" if platform == "ruby" else "-" + platform
    require(
        path.name == f"struct-sdk-native-{version}{suffix}.gem"
        and spec["name"] == "struct-sdk-native"
        and spec["version"]["version"] == version
        and spec["platform"] in {platform, platform.removesuffix("-gnu")},
        "gem identity differs",
    )
    require(spec.get("licenses") == ["MIT"], "expected MIT gem license")
    require(sorted(spec["files"]) == sorted(files), "gemspec inventory differs")
    expected = {
        p.relative_to(RUBY).as_posix(): p.read_bytes()
        for p in (RUBY / "lib").rglob("*.rb")
    }
    expected["LICENSE"] = (ROOT / "LICENSE").read_bytes()
    for name in ("README.md", NOTICES):
        expected[name] = (RUBY / name).read_bytes()
    check_bytes(files, expected)
    if platform != "ruby":
        extension = "bundle" if "darwin" in platform else "so"
        for minor in MINORS:
            name = f"lib/struct_sdk_native/{minor}/struct_sdk_native.{extension}"
            require(files.get(name), f"missing gem extension for {minor}")
            expected[name] = files[name]
        # Rake's native specification may retain the build descriptor as a file.
        descriptor = "ext/struct_sdk_native/extconf.rb"
        if descriptor in files:
            expected[descriptor] = (RUBY / descriptor).read_bytes()
            check_bytes(files, {descriptor: expected[descriptor]})
    inventory(files, expected)


if __name__ == "__main__":
    for gem in sys.argv[1:]:
        verify_gem(Path(gem))
        print(f"Verified {gem}")
