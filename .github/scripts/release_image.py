"""Validate the actual OCI export and its attestation links before sealing."""

import hashlib
import json
import re
import tarfile
from pathlib import Path


def check(condition, reason):
    if not condition:
        raise ValueError(reason)


def validate(archive, raw_index):
    blobs = {}
    root = None
    with tarfile.open(archive, "r:") as bundle:
        for item in bundle:
            if not item.isfile():
                continue
            path = item.name.removeprefix("./")
            if path == "index.json":
                check(item.size < 4_000_000 and root is None, "invalid root")
                root = json.load(bundle.extractfile(item))
                continue
            if not path.startswith("blobs/"):
                continue
            check(re.fullmatch(r"blobs/sha256/[0-9a-f]{64}", path), "invalid blob path")
            with bundle.extractfile(item) as data:
                digest = "sha256:" + hashlib.file_digest(data, "sha256").hexdigest()
            check(
                path.endswith("/" + digest[7:]) and digest not in blobs,
                "invalid digest",
            )
            blobs[digest] = item
        check(isinstance(root, dict), "missing root index")
        validate_index(bundle, blobs, root, raw_index)


def validate_index(bundle, blobs, root, raw_index):
    def referenced(descriptor):
        digest = descriptor["digest"]
        check(
            digest in blobs and blobs[digest].size == descriptor["size"],
            "missing or truncated blob",
        )
        return digest

    def document(digest):
        # Read only the referenced JSON objects, including large SPDX reports.
        # Filesystem layers stay on disk.
        with bundle.extractfile(blobs[digest]) as data:
            return json.load(data)

    selected = json.loads(raw_index)
    if root != selected:
        digest = "sha256:" + hashlib.sha256(raw_index).hexdigest()
        check(
            len(root["manifests"]) == 1 and referenced(root["manifests"][0]) == digest,
            "index does not describe the archive",
        )
    images, attestations = set(), {}
    for child in selected["manifests"]:
        digest = referenced(child)
        manifest = document(digest)
        config = document(referenced(manifest["config"]))
        check(manifest["layers"], "empty image or attestation")
        annotations = child.get("annotations", {})
        if annotations.get("vnd.docker.reference.type") == "attestation-manifest":
            subject = annotations["vnd.docker.reference.digest"]
            predicates = attestations.setdefault(subject, set())
            for layer in manifest["layers"]:
                check(
                    layer["mediaType"] == "application/vnd.in-toto+json",
                    "invalid attestation",
                )
                kind = layer["annotations"]["in-toto.io/predicate-type"]
                statement = document(referenced(layer))
                check(
                    isinstance(statement, dict)
                    and statement.get("_type")
                    in (
                        "https://in-toto.io/Statement/v0.1",
                        "https://in-toto.io/Statement/v1",
                    )
                    and statement.get("predicateType") == kind
                    and isinstance(statement.get("predicate"), dict)
                    and statement["predicate"]
                    and any(
                        entry.get("digest", {}).get("sha256")
                        == subject.removeprefix("sha256:")
                        for entry in statement.get("subject", [])
                    ),
                    "attestation statement does not match its predicate and image",
                )
                if kind.startswith("https://slsa.dev/provenance/"):
                    predicates.add("provenance")
                if kind == "https://spdx.dev/Document":
                    predicates.add("sbom")
        else:
            for layer in manifest["layers"]:
                referenced(layer)
            platform = child["platform"]
            check(
                all(config[k] == platform[k] for k in ("architecture", "os")),
                "platform mismatch",
            )
            images.add(digest)
    check(
        len(images) == 2
        and images == set(attestations)
        and all(kinds == {"sbom", "provenance"} for kinds in attestations.values()),
        "expected SBOM and provenance per platform",
    )


if __name__ == "__main__":
    validate(Path("dist/struct.oci"), Path("dist/index.json").read_bytes())
