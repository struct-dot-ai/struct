"""Exercise the generic gem and the six platform payload layouts without compiling."""

import gzip
import hashlib
import io
import json
import tarfile
import tempfile
import unittest
from pathlib import Path

import gem_archives as gems
from struct_sdk_native_gem_receipt import PLATFORMS


def tar_bytes(files, mode):
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode=mode) as archive:
        for name, content in files.items():
            member = tarfile.TarInfo(name)
            member.size = len(content)
            archive.addfile(member, io.BytesIO(content))
    return data.getvalue()


class GemTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dist = Path(temp.name)

    def gem(
        self,
        platform="ruby",
        *,
        license="MIT",
        version=None,
        changes=None,
        extra="",
        corrupt=False,
    ):
        release = gems.tomllib.loads(
            (gems.NATIVE / "native/ruby-ext/Cargo.toml").read_text()
        )["package"]["version"]
        suffix = "" if platform == "ruby" else "-" + platform
        path = self.dist / f"struct-sdk-native-{release}{suffix}.gem"
        files = {
            name: (gems.RUBY / name).read_bytes()
            for name in (
                "lib/struct_sdk_native.rb",
                "lib/struct_sdk_native/version.rb",
                "LICENSE",
                "README.md",
                "THIRD_PARTY_NOTICES.txt",
            )
        }
        if platform != "ruby":
            ext = "bundle" if "darwin" in platform else "so"
            for minor in gems.MINORS:
                files[f"lib/struct_sdk_native/{minor}/struct_sdk_native.{ext}"] = (
                    b"fixture"
                )
        for name, data in (changes or {}).items():
            if data is None:
                del files[name]
            else:
                files[name] = data
        metadata = f"""--- !ruby/object:Gem::Specification
name: struct-sdk-native
version: !ruby/object:Gem::Version
  version: {version or release}
platform: {platform}
licenses:
- {license}
files: {json.dumps(sorted(files))}
{extra}
"""
        members = {
            "data.tar.gz": tar_bytes(files, "w:gz"),
            "metadata.gz": gzip.compress(metadata.encode()),
        }
        checksums = {
            alg.upper(): {
                n: hashlib.new(alg, data).hexdigest() for n, data in members.items()
            }
            for alg in ("sha256", "sha512")
        }
        members["checksums.yaml.gz"] = gzip.compress(json.dumps(checksums).encode())
        if corrupt:
            members["data.tar.gz"] += b"modified"
        path.write_bytes(tar_bytes(members, "w"))
        return path

    def test_all_platforms(self):
        for platform in ("ruby", *PLATFORMS):
            with self.subTest(platform=platform):
                gems.verify_gem(self.gem(platform))

    def test_invalid_spec_or_payload(self):
        for change in (
            {"license": "Apache-2.0"},
            {"version": "9.9.9"},
            {"extra": "licenses: [MIT]"},
            {"changes": {"LICENSE": None}},
            {"changes": {"THIRD_PARTY_NOTICES.txt": b"stale"}},
            {"changes": {"extra.rb": b"extra"}},
            {"corrupt": True},
            {
                "platform": "arm64-darwin",
                "changes": {"lib/struct_sdk_native/3.3/struct_sdk_native.bundle": None},
            },
        ):
            with self.subTest(change=change), self.assertRaises(ValueError):
                gems.verify_gem(self.gem(**change))
