"""Check native job selection and exercise the frozen-install step without Docker."""

import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml


WORKFLOW = Path(__file__).resolve().parents[1] / "workflows/native-wheels.yml"
CONFIG = yaml.safe_load(WORKFLOW.read_text())
JOBS = CONFIG["jobs"]
LOCKS = JOBS["lockfile"]
MACS = ("arm64-darwin", "x86_64-darwin")


class NativeWorkflowTests(unittest.TestCase):
    def test_independent_package_jobs(self):
        # PyYAML's YAML 1.1 resolver reads an unquoted "on" as True.
        events = CONFIG.get("on", CONFIG.get(True))
        self.assertIsNone(events["workflow_dispatch"])
        self.assertNotIn("if", JOBS["checks"])
        for family, roots in (
            ("python", ("fallback", "native", "qualify")),
            ("ruby", ("ruby-tests", "generic", "cross")),
        ):
            option = events["workflow_call"]["inputs"][family]
            self.assertEqual(option["type"], "boolean")
            self.assertIs(option["default"], True)
            for job in roots:
                self.assertEqual(JOBS[job]["needs"], "checks")
                self.assertEqual(JOBS[job]["if"], f"toJSON(inputs.{family}) != 'false'")
        for job in ("verify", "verify-musl", "check-dist"):
            self.assertCountEqual(JOBS[job]["needs"], ["fallback", "native"])
        self.assertCountEqual(JOBS["verify-gems"]["needs"], ["generic", "cross"])
        self.assertEqual(LOCKS["needs"], "verify-gems")
        self.assertCountEqual(JOBS["receipt"]["needs"], ["ruby-tests", "verify-gems", "lockfile"])

    def test_both_locks_for_every_linux_target_and_minor(self):
        matrix = LOCKS["strategy"]["matrix"]
        self.assertEqual(set(matrix), {"ruby", "target"})
        self.assertEqual(matrix["ruby"], ["3.3", "3.4", "4.0"])
        self.assertCountEqual(
            matrix["target"],
            [{"runner": runner, "image": image}
             for runner in ("ubuntu-latest", "ubuntu-24.04-arm")
             for image in ("bookworm", "alpine")],
        )
        download = LOCKS["steps"][-2]["with"]
        self.assertEqual(download["pattern"], "struct-sdk-native-lockfile-*-${{ matrix.ruby }}")
        self.assertIs(download["merge-multiple"], False)
        self.assertEqual(download["path"], "locks")

    def test_frozen_installs(self):
        cases = [("", "")]
        for failure in ("missing", "remote", "checksum", "install"):
            cases.extend((failure, mac) for mac in MACS)
        for failure, broken in cases:
            with self.subTest(failure=failure, mac=broken), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                gems = root / "repo/gems"
                gems.mkdir(parents=True)
                (gems / "example-1.gem").write_bytes(b"sample")
                installs = {}
                for mac in MACS:
                    lock = root / "locks" / f"struct-sdk-native-lockfile-{mac}-3.4"
                    lock.mkdir(parents=True)
                    (lock / "Gemfile").write_text('gem "example"')
                    problem = failure if mac == broken else ""
                    if problem == "missing":
                        continue
                    remote = "file://relative" if problem == "remote" else f"file:///mac/{mac}/"
                    name = "unknown" if problem == "checksum" else "example"
                    (lock / "Gemfile.lock").write_text(
                        f"  remote: {remote}\nCHECKSUMS\n  {name} (1)\n"
                    )
                    if problem in ("", "install"):
                        installs[mac] = lock

                # Record each invocation and simulate failure on either container.
                stub = root / "docker"
                stub.write_text("""#!/bin/sh
echo "$*" >> calls
case "$*" in
  *"GEMS=/mac/$FAIL_MAC "*) exit 1 ;;
esac
""")
                stub.chmod(0o755)
                run = subprocess.run(
                    ["bash", "-e", "-c", LOCKS["steps"][-1]["run"]],
                    cwd=root, capture_output=True, text=True,
                    env=dict(os.environ, PATH=f"{root}:{os.environ['PATH']}", IMAGE="ruby:3.4-alpine",
                             RUBY_MINOR="3.4", GEM_DIR="ruby", FAIL_MAC=broken if failure == "install" else ""),
                )
                self.assertEqual(run.returncode == 0, not failure, run.stderr)
                for mac in MACS:
                    self.assertIn(f"Checking {mac} on ", run.stdout)
                if broken:
                    self.assertIn(f"failed for {broken} on ", run.stdout)
                calls = (root / "calls").read_text()
                self.assertEqual(calls.count("run --rm"), len(installs))
                self.assertEqual(calls.count("BUNDLE_FROZEN=true"), len(installs))
                self.assertEqual(calls.count("bundle exec ruby /check.rb --expect native"), len(installs))
                for mac, lock in installs.items():
                    self.assertIn(f"{lock}:/lock:ro", calls)
                    self.assertIn(f"{gems}:/mac/{mac}/gems:ro", calls)
                    digest = hashlib.sha256(b"sample").hexdigest()
                    self.assertIn(f"sha256={digest}", (lock / "Gemfile.lock").read_text())
