"""Rebuild the collector supplement from the release SBOMs and verified sources.

This is a maintainer task. Normal image builds use the reviewed output offline.
Pass a directory containing the upstream artifacts described in THIRD_PARTY_NOTICES.md.
"""
import argparse
import collections
import concurrent.futures
import hashlib
import json
from pathlib import Path
import re
import tarfile
import zipfile

PINS = {
    "amd64": "07c781514dc9c8d217eb467b77510ef030aaea0df2d28789dca1a3f2215b7e36",
    "arm64": "b5c5171184b6321e1cadc92bf0e1df81e6c0e075cea47ff0a457b00095375d98",
}
SOURCES = {
    "obi-v0.15.2-source-generated.tar.gz": "d3cbec602e3ab7b357d2f4a57b29e502365f9098808418e8b4d96dec8fa9281f",
    "go1.27.3.src.tar.gz": "6e7749035cf360f06b2575d162ea79df9fda8ef671889e5c375f8e50777f26bb",
}


# Additional license blocks inside Go source files, not in the archive LICENSE.
GO_HEADERS = {
    "go/src/crypto/internal/fips140/edwards25519/scalar.go": (33, 54),
    "go/src/crypto/internal/fips140/nistec/p256_ordinv.go": (84, 106),
    "go/src/debug/elf/elf.go": (1, 44),
    "go/src/internal/profile/graph.go": (1, 13),
    "go/src/math/acosh.go": (12, 19),
    "go/src/math/atan.go": (36, 52),
    "go/src/math/exp.go": (28, 34),
}


def require(condition, where):
    if not condition:
        raise ValueError(f"Check collector source or notice at {where}")


def digest(data):
    return hashlib.sha256(data).hexdigest()


def read_inventory(root):
    previous = None
    for arch, expected in PINS.items():
        path = root / f"otelcol-contrib_0.165.0_linux_{arch}.tar.gz.sbom.json"
        raw = path.read_bytes()
        require(digest(raw) == expected, path)
        doc = json.loads(raw)
        modules = {}
        for package in doc["packages"]:
            if package.get("primaryPackagePurpose") == "FILE":
                continue
            name = package["name"]
            if name in {"stdlib", "github.com/open-telemetry/opentelemetry-collector-releases/contrib",
                        "go.opentelemetry.io/obi"}:
                # The entry point uses the collector release license. OBI is a
                # local replacement in the release manifest. Handle Go separately.
                continue
            checksum, = [s["checksumValue"] for s in package["checksums"] if s["algorithm"] == "SHA256"]
            modules[name, package["versionInfo"]] = checksum
        notices = {ref["licenseId"].removeprefix("LicenseRef-")
                   for ref in doc["hasExtractedLicensingInfos"]
                   if any(link.endswith(("/NOTICE", "/NOTICE.txt")) for link in ref["seeAlsos"])}
        require(len(modules) == 1086 and len(notices) == 29, path)
        require(previous is None or previous == (modules, notices), arch)
        previous = modules, notices
    return previous


def include(name):
    return (not name.endswith((".go", ".yml", ".tmpl", ".prototext"))
            and re.fullmatch(r"(?i)(?:licen[cs]e|notice|copying|copyright|patents|unlicense)(?:[._-].*)?",
                             name.split("/")[-1]))


def escape(name):
    return re.sub("[A-Z]", lambda m: "!" + m[0].lower(), name)


def module(root, item):
    (name, version), expected = item
    path = root / escape(name) / "@v" / (escape(version) + ".zip")
    result = []
    # The Go SBOM records the hexadecimal digest of dirhash.Hash1, not a ZIP hash.
    with zipfile.ZipFile(path) as archive:
        names = sorted(archive.namelist())
        require(len(names) == len(set(names)), path)
        combined = hashlib.sha256()
        for entry in names:
            require(entry.startswith(f"{name}@{version}/") and "\n" not in entry, entry)
            with archive.open(entry) as stream:
                h = hashlib.file_digest(stream, "sha256").hexdigest()
            combined.update(f"{h}  {entry}\n".encode())
            if include(entry):
                result.append((entry, archive.read(entry)))
        require(combined.hexdigest() == expected and result, path)
    return result


def supplement(root):
    modules, notices = read_inventory(root)
    groups = collections.defaultdict(set)
    seen = set()

    def add(path, raw):
        seen.add(digest(raw))
        encoding = "cp1252" if path.startswith("github.com/vmware/go-vmware-nsxt@") else "utf8"
        text = "\n".join(line.rstrip() for line in raw.decode(encoding).splitlines()).strip()
        require(text and "\x00" not in text, path)
        groups[text].add(path)

    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
        for files in pool.map(lambda item: module(root, item), sorted(modules.items())):
            for path, raw in files:
                add(path, raw)
    excerpts = set()
    for name, expected in SOURCES.items():
        path = root / name
        require(digest(path.read_bytes()) == expected, path)
        with tarfile.open(path) as archive:
            for member in archive:
                if member.name in GO_HEADERS:
                    first, last = GO_HEADERS[member.name]
                    lines = archive.extractfile(member).read().splitlines()
                    add(f"{member.name}:{first}-{last}", b"\n".join(lines[first - 1:last]))
                    excerpts.add(member.name)
                if (member.isfile() and include(member.name)
                        and not member.name.startswith(("go/src/cmd/", "go/test/", "go/misc/",
                                                       "obi-v0.15.2-source-generated/examples/"))
                        and "/testdata/" not in member.name):
                    add(member.name, archive.extractfile(member).read())
    require(excerpts == GO_HEADERS.keys(), "Go source headers")
    require(notices <= seen, sorted(notices - seen))
    yield "OpenTelemetry Collector Contrib 0.165.0 for Linux amd64 and arm64\n"
    yield "Module archives, Go 1.27.3 and OBI v0.15.2. Individual builds may use a subset.\n"
    for text, paths in sorted(groups.items(), key=lambda item: min(item[1])):
        yield "\n" + "=" * 72 + "\n" + "\n".join(sorted(paths)) + "\n\n" + text + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("inputs", type=Path)
    args = parser.parse_args()
    print("".join(supplement(args.inputs)), end="")
