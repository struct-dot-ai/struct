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
GEMS = JOBS["verify-gems"]
MAC_GEMS = JOBS["verify-gems-macos"]
MACS = ("arm64-darwin", "x86_64-darwin")
MINORS = CONFIG["env"]["RUBY_MINORS"].split(",")


def step(job, name):
    return next(step for step in JOBS[job]["steps"] if step.get("name") == name)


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
        for job in ("verify", "verify-musl"):
            self.assertCountEqual(JOBS[job]["needs"], ["fallback", "native"])
        self.assertCountEqual(
            JOBS["check-dist"]["needs"], ["fallback", "native", "native-macos", "native-macos-intel"]
        )
        self.assertCountEqual(JOBS["verify-gems"]["needs"], ["generic", "cross"])
        self.assertCountEqual(LOCKS["needs"], ["verify-gems-macos", "verify-gems-macos-intel"])
        self.assertCountEqual(
            JOBS["receipt"]["needs"],
            ["ruby-tests", "verify-gems", "verify-gems-macos", "verify-gems-macos-intel", "lockfile"],
        )
        # These also run after a skipped Intel job, but never after a failure or a skipped arm64 job.
        for job, required in (("check-dist", "native-macos"), ("lockfile", "verify-gems-macos"),
                              ("receipt", "lockfile")):
            self.assertEqual(
                JOBS[job]["if"],
                f"${{{{ !cancelled() && !failure() && needs.{required}.result == 'success' }}}}",
            )

    def test_pull_requests_skip_the_intel_mac(self):
        self.assertEqual(CONFIG["env"]["INTEL_MAC"], "${{ github.event_name != 'pull_request' }}")
        intel = {job: config for job, config in JOBS.items() if "macos-15-intel" in str(config.get("strategy"))}
        self.assertEqual(sorted(intel), ["native-macos-intel", "qualify-macos-intel", "verify-gems-macos-intel"])
        for job, config in intel.items():
            self.assertTrue(job.endswith("-intel"))
            self.assertTrue(config["if"].endswith("github.event_name != 'pull_request'"), job)
        self.assertIn('[ "$INTEL_MAC" = true ] || skip=(--skip-platform macosx_11_0_x86_64)',
                      step("check-dist", "Require the exact wheel set")["run"])
        self.assertIn('[ "$INTEL_MAC" = true ] || unchecked=(x86_64-darwin)',
                      step("receipt", "Write the receipt")["run"])

    def test_macs_start_after_the_same_work_passes_on_linux(self):
        for linux, mac, needs in (
            ("native", "native-macos", ["fallback", "native"]),
            ("native", "native-macos-intel", ["fallback", "native"]),
            ("qualify", "qualify-macos-intel", "qualify"),
            ("verify-gems", "verify-gems-macos", "verify-gems"),
            ("verify-gems", "verify-gems-macos-intel", "verify-gems"),
        ):
            with self.subTest(job=mac):
                self.assertEqual(JOBS[mac]["needs"], needs)
                event = "github.event_name != 'pull_request'"
                self.assertEqual(
                    JOBS[mac].get("if"),
                    " && ".join(filter(None, (JOBS[linux].get("if"), event))) if mac.endswith("-intel")
                    else JOBS[linux].get("if"),
                )
                self.assertEqual(JOBS[mac].get("env"), JOBS[linux].get("env"))
                self.assertEqual(JOBS[mac]["timeout-minutes"], JOBS[linux]["timeout-minutes"])
                self.assertIs(JOBS[mac]["steps"], JOBS[linux]["steps"])
                matrix = JOBS[mac]["strategy"]["matrix"]
                runners = [entry.get("runner") or entry["target"]["runner"] for entry in matrix["include"]]
                self.assertTrue(runners and all(runner.startswith("macos-") for runner in runners), runners)
        for job, config in JOBS.items():
            if job.endswith(("-macos", "-macos-intel")):
                continue
            self.assertNotIn("macos-", str((config["runs-on"], config.get("strategy"))), job)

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
        self.assertEqual(download["pattern"], "struct-sdk-native-lockfile-*")
        self.assertIs(download["merge-multiple"], False)
        self.assertEqual(download["path"], "locks")

    def test_frozen_installs(self):
        cases = [(True, "", "")]
        for failure in ("missing", "remote", "checksum", "install"):
            cases.extend((True, failure, mac) for mac in MACS)
        # Without the Intel Mac, only the arm64 lockfile is checked.
        cases += [(False, "", ""), (False, "missing", "x86_64-darwin"), (False, "install", "x86_64-darwin"),
                  (False, "missing", "arm64-darwin")]
        for intel, failure, broken in cases:
            checked = MACS if intel else ("arm64-darwin",)
            fails = bool(failure) and broken in checked
            with self.subTest(intel=intel, failure=failure, mac=broken), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                gems = root / "repo/gems"
                gems.mkdir(parents=True)
                (gems / "example-1.gem").write_bytes(b"sample")
                installs = {}
                for mac in MACS:
                    lock = root / "locks" / f"struct-sdk-native-lockfile-{mac}" / "3.4"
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
                    if problem in ("", "install") and mac in checked:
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
                             RUBY_MINOR="3.4", GEM_DIR="ruby", INTEL_MAC=str(intel).lower(),
                             FAIL_MAC=broken if failure == "install" else ""),
                )
                self.assertEqual(run.returncode == 0, not fails, run.stderr)
                for mac in MACS:
                    (self.assertIn if mac in checked else self.assertNotIn)(f"Checking {mac} on ", run.stdout)
                if fails:
                    self.assertIn(f"failed for {broken} on ", run.stdout)
                calls = (root / "calls").read_text() if (root / "calls").exists() else ""
                self.assertEqual(calls.count("run --rm"), len(installs))
                self.assertEqual(calls.count("BUNDLE_FROZEN=true"), len(installs))
                self.assertEqual(calls.count("bundle exec ruby /check.rb --expect native"), len(installs))
                for mac, lock in installs.items():
                    self.assertIn(f"{lock}:/lock:ro", calls)
                    self.assertIn(f"{gems}:/mac/{mac}/gems:ro", calls)
                    digest = hashlib.sha256(b"sample").hexdigest()
                    self.assertIn(f"sha256={digest}", (lock / "Gemfile.lock").read_text())

    def test_each_mac_installs_its_own_wheels_on_every_supported_python(self):
        native = JOBS["native-macos"]
        macs = [entry["runner"] for job in ("native-macos", "native-macos-intel")
                for entry in JOBS[job]["strategy"]["matrix"]["include"]]
        self.assertEqual(macs, ["macos-15", "macos-15-intel"])
        built = native["steps"][1]["with"]["python-version"].split()
        install = step("native", "Install from the macOS and fallback wheels and check the wheel each Python picked")
        self.assertEqual(install["if"], "runner.os == 'macOS'")
        self.assertIn(f"for version in {' '.join(sorted(built))}; do", install["run"])
        self.assertIn("check-installed --expect native", install["run"])
        fallback = next(s for s in native["steps"] if s.get("with", {}).get("name") == "struct-sdk-native-wheels-fallback")
        self.assertEqual(fallback["with"]["path"], install["env"]["CANDIDATES"])
        self.assertLess(native["steps"].index(install), len(native["steps"]) - 1)
        verify = JOBS["verify"]["strategy"]["matrix"]["include"]
        self.assertFalse([entry for entry in verify if entry["runner"].startswith("macos")])

    def test_each_mac_checks_every_ruby_minor_in_one_job(self):
        matrix = GEMS["strategy"]["matrix"]
        self.assertEqual(matrix["ruby"], MINORS)
        self.assertFalse([target for target in matrix["target"] if "darwin" in target["name"]])
        self.assertEqual(
            [(entry["ruby"], entry["target"]["name"]) for job in ("verify-gems-macos", "verify-gems-macos-intel")
             for entry in JOBS[job]["strategy"]["matrix"]["include"]],
            [("all", mac) for mac in MACS],
        )
        rubies = [s for s in GEMS["steps"] if s.get("uses", "").startswith("ruby/setup-ruby@")]
        self.assertEqual([s["with"]["ruby-version"] for s in rubies], MINORS)
        for minor, ruby in zip(MINORS, rubies):
            self.assertEqual(ruby["if"], "runner.os == 'macOS'")
            self.assertEqual(
                step("verify-gems", "Install from the full gem set and run the installed check")["env"][
                    f"RUBY_{minor.replace('.', '_')}"
                ],
                f"${{{{ steps.{ruby['id']}.outputs.ruby-prefix }}}}",
            )
        locks = GEMS["steps"][-1]
        self.assertEqual(locks["with"]["name"], "struct-sdk-native-lockfile-${{ matrix.target.name }}")

    def test_installed_gem_checks(self):
        script = step("verify-gems", "Install from the full gem set and run the installed check")["run"]
        for target, minors, broken in (
            ("arm64-darwin", MINORS, ""),
            ("arm64-darwin", MINORS, "3.4"),
            ("x86_64-linux-musl", ["3.4"], ""),
            ("x86_64-linux-musl", ["3.4"], "3.4"),
        ):
            with self.subTest(target=target, broken=broken), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                env = dict(os.environ, MINORS=",".join(minors), TARGET=target, EXPECT="native", GEM_DIR="ruby",
                           TARGET_IMAGE="" if "darwin" in target else "alpine")
                # Each Ruby is a prefix of stubs that record their own minor and pass unless broken.
                for minor in MINORS:
                    bin = root / "rubies" / minor / "bin"
                    bin.mkdir(parents=True)
                    for tool in ("gem", "ruby", "bundle"):
                        (bin / tool).write_text(f"""#!/bin/sh
echo "{minor} {tool} $*" >> "{root}/calls"
[ "{minor}" != "{broken}" ] || [ "{tool}" != ruby ] || [ "$1" = --version ] || exit 1
case "$*" in *--receipt*) touch "$OUT/$NAME.json" ;; lock) touch Gemfile.lock ;; esac
""")
                        (bin / tool).chmod(0o755)
                    env[f"RUBY_{minor.replace('.', '_')}"] = str(bin.parent)
                stub = root / "docker"
                stub.write_text(f"""#!/bin/sh
echo "docker $*" >> "{root}/calls"
case "$*" in *"ruby:{broken}-"*) exit 1 ;; esac
""")
                stub.chmod(0o755)
                env["PATH"] = f"{root}:{os.environ['PATH']}"
                run = subprocess.run(["bash", "-e", "-c", script], cwd=root, capture_output=True, text=True, env=env)
                self.assertEqual(run.returncode == 0, not broken, run.stdout + run.stderr)
                calls = (root / "calls").read_text().splitlines()
                for minor in minors:
                    self.assertIn(f"::group::{target}-{minor}", run.stdout)
                if broken:
                    self.assertIn(f"::error::The installed check failed for {target}-{broken}", run.stdout)
                if "darwin" in target:
                    for minor in MINORS:
                        mine = [c for c in calls if c.startswith(minor + " ")]
                        self.assertIn(f"{minor} gem generate_index --directory {root}/repo", mine)
                        self.assertIn(f"{minor} ruby --version", mine)
                        if minor != broken:
                            self.assertIn(f"{minor} bundle exec ruby {root}/ruby/test/installed_check.rb --expect native", mine)
                            self.assertTrue((root / "receipts" / f"{target}-{minor}.json").exists())
                            self.assertTrue((root / "receipts" / "lock" / minor).is_dir())
                else:
                    runs = [c for c in calls if c.startswith("docker run --rm")]
                    self.assertEqual(len(runs), len(minors))
                    for minor, call in zip(minors, runs):
                        self.assertIn("-e MINOR ", call)
                        self.assertIn(f" ruby:{minor}-alpine sh -c ", call)
