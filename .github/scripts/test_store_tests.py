"""Run the store test launcher without building Rust or starting containers."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


class StoreTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.work = Path(directory.name)
        self.stub("timeout", "exit 0")  # Readiness probes.
        self.stub(
            "docker",
            """
case "$1" in
  port) echo "127.0.0.1:1${3%/tcp}" ;;
  exec) if [ "$2" = -i ]; then cat > "$TMPDIR/schema"; exit "$PSQL_STATUS"; fi ;;
  rm|network) echo "$*" >> "$TMPDIR/docker.log" ;;
esac
""",
        )
        self.stub(
            "cargo",
            """
case " $* " in *' --no-run '*) exit 0 ;; esac
echo "$*" > "$TMPDIR/args"
env | grep -E 'TEST_.*URL=|TEST_CLICKHOUSE=' > "$TMPDIR/urls"
""",
        )

    def stub(self, name, body):
        command = self.work / name
        command.write_text("#!/bin/sh\n" + body + "\n")
        command.chmod(0o755)

    def launch(self, *args, status=0):
        run = subprocess.run(
            ["bash", ROOT / "scripts/store-tests.sh", *args],
            env={
                "PATH": f"{self.work}:{os.environ['PATH']}",
                "TMPDIR": str(self.work),
                "PSQL_STATUS": str(status),
            },
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(run.returncode, status, run.stderr)
        cleanup = (self.work / "docker.log").read_text()
        self.assertRegex(cleanup, r"rm -f -v .*postgres .*clickhouse .*pgbouncer")
        self.assertIn("network rm ", cleanup)
        if not status:
            self.args = (self.work / "args").read_text().split()
            self.urls = dict(
                line.split("=", 1) for line in (self.work / "urls").read_text().splitlines()
            )

    def test_quick_selects_store_suites_and_routes_monitor_connections(self):
        self.launch("--quick")
        for name in ("concurrency", "monitoring_postgres", "raw_walk_clickhouse", "stores", "live"):
            self.assertIn(name, self.args)
        for name in (
            "memory_bound",
            "room_clickhouse",
            "typed_reads_stores",
            "observation_reads_stores",
        ):
            self.assertNotIn(name, self.args)
        self.assertIn("--ignored", self.args)
        self.assertTrue(self.urls["MONITOR_STORE_TEST_ADMIN_URL"].endswith("@127.0.0.1:15432/postgres"))
        self.assertTrue(self.urls["MONITOR_STORE_TEST_URL"].endswith("@127.0.0.1:16432/postgres"))
        self.assertEqual(self.urls["STRUCT_API_TEST_CLICKHOUSE"], "http://127.0.0.1:18123")
        self.assertNotIn("ONE_INSTALLATION_TEST_URL", self.urls)

    def test_targeted_run_preserves_the_filter_without_loading_an_unrelated_schema(self):
        self.launch("--test", "monitoring_postgres", "--", "group")
        self.assertEqual(self.args[-5:], ["--test", "monitoring_postgres", "--", "--ignored", "group"])
        self.assertFalse((self.work / "schema").exists())

    def test_full_includes_library_tests_with_a_dedicated_schema(self):
        self.launch()
        self.assertIn("--tests", self.args)
        self.assertIn("--ignored", self.args)
        self.assertEqual(self.args[self.args.index("--test-threads") + 1], "1")
        self.assertTrue(
            self.urls["ONE_INSTALLATION_TEST_URL"].endswith("@127.0.0.1:15432/evaluator_test")
        )
        schema = (self.work / "schema").read_text()
        self.assertLess(schema.index("SET search_path TO struct"), schema.index("CREATE TABLE monitors"))
        self.assertIn("CREATE TABLE monitor_evaluator_jobs", schema)

    def test_failed_migration_stops_before_running_tests_and_cleans_up(self):
        self.launch(status=3)
        self.assertFalse((self.work / "args").exists())


if __name__ == "__main__":
    unittest.main()
