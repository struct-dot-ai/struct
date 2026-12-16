"""Validate an immutable candidate before any registry credentials are available."""

import argparse
import hashlib
import json
import re
import tomllib
from pathlib import Path

# Each prefix is covered by a protected release tag pattern.
PRODUCTS = {
    "struct-sdk-typescript": ("node", "@struct-ai/sdk", "sdks/node/package.json"),
    "struct-cli": ("cli", "@struct-ai/cli", "cli/package.json"),
    "struct-sdk-python": ("python", "struct-sdk", "sdks/python/pyproject.toml"),
    "struct-sdk-native": ("native", "struct-sdk-native", "sdks/native/pyproject.toml"),
    "struct": ("image", "struct-server", "crates/struct-server/Cargo.toml"),
}


def require(ok, message):
    if not ok:
        raise ValueError(message)


def plan(tag, root=Path(".")):
    prefix, sep, version = tag.partition("-v")
    require(
        prefix in PRODUCTS
        and sep
        and re.fullmatch(r"(?:0|[1-9]\d*)(?:\.(?:0|[1-9]\d*)){2}", version, re.ASCII),
        "unexpected release tag",
    )
    product, name, manifest = PRODUCTS[prefix]
    path = root / manifest
    if path.suffix == ".json":
        package = json.loads(path.read_bytes())
        require(not package.get("private"), "private npm package")
    else:
        package = tomllib.loads(path.read_text())[
            "package" if product == "image" else "project"
        ]
    require(
        (package["name"], package["version"]) == (name, version),
        "source identity or version mismatch",
    )
    return {"product": product, "name": name, "version": version, "tag": tag}


def verify_package(path, name, version):
    from release_archives import verify

    verify(path, name, version)


def check_index(raw):
    index = json.loads(raw)
    platforms = [
        m["platform"]
        for m in index["manifests"]
        if m.get("annotations", {}).get("vnd.docker.reference.type")
        != "attestation-manifest"
    ]
    require(
        sorted((p["os"], p["architecture"]) for p in platforms)
        == [("linux", "amd64"), ("linux", "arm64")],
        "incomplete or unexpected image index",
    )
    return "sha256:" + hashlib.sha256(raw).hexdigest()


def stage(info, sha, dist):
    require(re.fullmatch("[0-9a-f]{40}", sha), "expected a full git revision")
    product, name, version = info["product"], info["name"], info["version"]
    entries = sorted(dist.iterdir())
    require(
        all(p.is_file() and not p.is_symlink() for p in entries),
        "unexpected artifact type",
    )
    if product == "native":
        # The reusable matrix also validates platform tags, runtime notices and installed imports.
        import struct_sdk_native_wheels as wheels

        require(
            {p.name for p in entries} == wheels.expected_wheels(version),
            "native wheel set mismatch",
        )
        issues = wheels.dist_problems(dist, version) + wheels.hygiene_problems(dist)
        require(not issues, str(issues))
    else:
        if product == "python":
            expected = [
                f"struct_sdk-{version}-py3-none-any.whl",
                f"struct_sdk-{version}.tar.gz",
            ]
        elif product == "image":
            expected = ["index.json", "struct.oci"]
        else:
            expected = [name[1:].replace("/", "-") + "-" + version + ".tgz"]
        require([p.name for p in entries] == expected, "unexpected candidate files")
    result = dict(info, revision=sha, files={})
    if product == "image":
        import release_image

        raw_index = (dist / "index.json").read_bytes()
        result["index"] = check_index(raw_index)
        release_image.validate(dist / "struct.oci", raw_index)
    for path in entries:
        if product != "image":
            verify_package(path, name, version)
        with path.open("rb") as stream:
            result["files"][path.name] = hashlib.file_digest(
                stream, "sha256"
            ).hexdigest()
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag")
    parser.add_argument("--sha")
    parser.add_argument("--dist", type=Path, default=Path("dist"))
    args = parser.parse_args()
    info = plan(args.tag)
    if not args.sha:
        for key, value in info.items():
            print(f"{key}={value}")
        return
    data = stage(info, args.sha, args.dist)
    Path("manifest.json").write_text(json.dumps(data, indent=2, sort_keys=True) + "\n")
    Path("SHA256SUMS").write_text(
        "".join(f"{sha}  dist/{name}\n" for name, sha in data["files"].items())
    )


if __name__ == "__main__":
    main()
