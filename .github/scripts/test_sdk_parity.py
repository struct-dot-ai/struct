"""Exercise the real orchestrator and comparator with deterministic span producers."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

HARNESS = Path(__file__).resolve().parents[2] / "sdks/node/scripts/parity/run.mjs"


class ParityTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.bin = Path(directory.name)
        (self.bin / "node").symlink_to(shutil.which("node"))
        # Both languages emit the same first topology. Vary only the second.
        for command in ("npm", "uv"):
            producer = self.bin / command
            producer.write_text("""#!/bin/sh
case "$*" in
  --version) exit 0 ;;
  *vercel*)
    if [ "$MODE" = empty ]; then echo '[]'; exit 0; fi
    if [ "$MODE" = mismatch ] && [ "$1" = run ]; then echo '[]'; exit 0; fi ;;
esac
echo '[{"op":"chat","attr_keys":[]}]'
""")
            producer.chmod(0o755)

    def harness(self, mode="", *, strict=True):
        args = ["--strict"] if strict else []
        return subprocess.run(
            ["node", HARNESS, *args],
            env={**os.environ, "PATH": str(self.bin), "MODE": mode},
            capture_output=True,
            text=True,
            timeout=15,
        )

    def test_both_comparisons_pass(self):
        run = self.harness()
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(run.stdout.count("PASS:"), 2)

    def test_missing_uv_is_optional_only_outside_strict_mode(self):
        (self.bin / "uv").unlink()
        self.assertEqual(self.harness(strict=False).returncode, 0)
        run = self.harness()
        self.assertNotEqual(run.returncode, 0)
        self.assertIn("SKIP", run.stdout)

    def test_first_pass_cannot_hide_empty_or_mismatched_second_pair(self):
        for mode in ("empty", "mismatch"):
            with self.subTest(mode=mode):
                run = self.harness(mode)
                self.assertIn("PASS:", run.stdout)
                self.assertNotEqual(run.returncode, 0)
                self.assertIn("MISMATCH" if mode == "mismatch" else "no passing comparison", run.stderr)


if __name__ == "__main__":
    unittest.main()
