"""Route changes using git objects, including deletions and both sides of renames."""

import os
import subprocess


def scope(paths):
    all_jobs = {"stores", "sdk", "native"}
    selected = set()
    for path in paths:
        if path.startswith(
            (
                ".github/",
                "rust-toolchain",
                "Cargo.",
                ".cargo/",
                "scripts/",
                "contracts/sil/",
                "crates/sil-core/",
                "crates/struct-observation-codec/",
            )
        ):
            return all_jobs
        if path.startswith(("contracts/", "crates/", "image/")):
            selected.add("stores")
        if path.startswith("sdks/"):
            selected.add("sdk")
        if path.startswith(("sdks/native/", "sdks/python/")):
            selected.add("native")
    return selected


def changes(base):
    if not base or base == "0" * 40:
        return [".github/"]
    # A rewritten base can be absent. Run the full suite in that case.
    try:
        data = subprocess.check_output(
            ["git", "diff", "--no-renames", "--name-only", "-z", base, "HEAD", "--"]
        )
    except subprocess.CalledProcessError:
        return [".github/"]
    return os.fsdecode(data).split("\0")


if __name__ == "__main__":
    jobs = scope(changes(os.environ.get("BASE")))
    for job in ("stores", "sdk", "native"):
        print(f"{job}={str(job in jobs).lower()}")
