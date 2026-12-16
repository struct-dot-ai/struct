"""Container CPU and memory read from cgroup files (v2, with a v1 fallback).

Contracts covered here:

* Inside a container, the reader reports CPU time, the CPU limit, memory usage,
  the working set (usage minus inactive file cache, as cAdvisor and Azure
  Container Apps' ``WorkingSetBytes`` define it) and the memory limit.
* An unlimited CPU quota or memory limit is reported as no limit.
* Outside a container (a host's root cgroup) nothing is reported.
* Unreadable or malformed files drop only the affected values.
* ``container.cpu.usage`` is CPU time over wall time between samples, and all
  instruments of one collection read the one sample its first callback takes.
* A process forked while a collection holds the sample lock can still collect.
"""

from __future__ import annotations

import os
import time
from pathlib import Path
from typing import Optional

import pytest

from struct_sdk._container import ContainerMetrics, ContainerReader, ContainerSample


def _write(root: Path, files: dict[str, str]) -> Path:
    for relative, text in files.items():
        path = root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
    return root


V2_CONTAINER = {
    "cgroup.controllers": "cpuset cpu io memory pids\n",
    "cpu.stat": "usage_usec 2500000\nuser_usec 2000000\nsystem_usec 500000\n",
    "cpu.max": "200000 100000\n",
    "memory.current": "1073741824\n",
    "memory.max": "4294967296\n",
    "memory.stat": "anon 805306368\nfile 268435456\nactive_file 167772160\ninactive_file 100663296\n",
}


def test_v2_container_reports_cpu_and_memory_against_limits(tmp_path: Path) -> None:
    reader = ContainerReader.detect(str(_write(tmp_path, V2_CONTAINER)))

    assert reader is not None
    assert reader.sample() == ContainerSample(
        cpu_seconds=2.5,
        cpu_limit=2.0,
        memory_usage=1073741824,
        memory_working_set=1073741824 - 100663296,
        memory_limit=4294967296,
    )


def test_v2_unlimited_quota_and_memory_are_no_limit(tmp_path: Path) -> None:
    files = {**V2_CONTAINER, "cpu.max": "max 100000\n", "memory.max": "max\n"}
    reader = ContainerReader.detect(str(_write(tmp_path, files)))

    assert reader is not None
    sample = reader.sample()
    assert (sample.cpu_limit, sample.memory_limit) == (None, None)
    assert sample.memory_working_set == 1073741824 - 100663296


def test_v2_host_root_cgroup_is_not_a_container(tmp_path: Path) -> None:
    # A host's root cgroup has cpu.stat and memory.stat but no memory.current.
    files = {k: v for k, v in V2_CONTAINER.items() if k not in ("memory.current", "memory.max", "cpu.max")}

    assert ContainerReader.detect(str(_write(tmp_path, files))) is None


def test_working_set_never_goes_below_zero(tmp_path: Path) -> None:
    files = {**V2_CONTAINER, "memory.current": "1000\n", "memory.stat": "inactive_file 5000\n"}
    reader = ContainerReader.detect(str(_write(tmp_path, files)))

    assert reader is not None
    assert reader.sample().memory_working_set == 0


def test_unreadable_or_malformed_files_drop_only_their_values(tmp_path: Path) -> None:
    files = {**V2_CONTAINER, "cpu.stat": "garbage\n", "memory.stat": "inactive_file lots\n", "cpu.max": "200000\n"}
    reader = ContainerReader.detect(str(_write(tmp_path, files)))

    assert reader is not None
    sample = reader.sample()
    assert (sample.cpu_seconds, sample.cpu_limit, sample.memory_working_set) == (None, None, None)
    assert (sample.memory_usage, sample.memory_limit) == (1073741824, 4294967296)


V1_CONTAINER = {
    "cpu/cpu.cfs_quota_us": "150000\n",
    "cpu/cpu.cfs_period_us": "100000\n",
    "cpuacct/cpuacct.usage": "7500000000\n",
    "memory/memory.usage_in_bytes": "2147483648\n",
    "memory/memory.limit_in_bytes": "3221225472\n",
    "memory/memory.stat": "cache 536870912\ninactive_file 1\ntotal_inactive_file 268435456\n",
}


def test_v1_container_reports_cpu_and_memory_against_limits(tmp_path: Path) -> None:
    reader = ContainerReader.detect(str(_write(tmp_path, V1_CONTAINER)))

    assert reader is not None
    assert reader.sample() == ContainerSample(
        cpu_seconds=7.5,
        cpu_limit=1.5,
        memory_usage=2147483648,
        memory_working_set=2147483648 - 268435456,
        memory_limit=3221225472,
    )


@pytest.mark.parametrize(
    "files",
    [
        # A v1 host: no CPU quota and the "unlimited" page-counter maximum.
        {**V1_CONTAINER, "cpu/cpu.cfs_quota_us": "-1\n", "memory/memory.limit_in_bytes": "9223372036854771712\n"},
        # No cgroup files at all (not Linux, or /sys not mounted).
        {},
    ],
    ids=["v1-host", "no-cgroup"],
)
def test_no_container_limits_or_files_report_nothing(tmp_path: Path, files: dict[str, str]) -> None:
    assert ContainerReader.detect(str(_write(tmp_path, files))) is None


class _SteppedReader:
    """Returns the given CPU totals in turn; memory never changes."""

    def __init__(self, cpu_seconds: list[float]) -> None:
        self._cpu = list(cpu_seconds)
        self.reads = 0

    def sample(self) -> ContainerSample:
        self.reads += 1
        return ContainerSample(self._cpu.pop(0), 2.0, 100, 80, 1000)


def test_cpu_usage_is_cpu_time_over_wall_time_between_samples() -> None:
    now = [0.0]
    reader = _SteppedReader([10.0, 40.0, 70.0])  # baseline at registration, then two collections
    metrics = ContainerMetrics(reader, monotonic=lambda: now[0])  # type: ignore[arg-type]

    now[0] = 60.0
    first, first_usage = metrics.refresh()
    now[0] = 60.5  # the other instruments of the same collection
    again, again_usage = metrics.current()
    now[0] = 120.0
    _, second_usage = metrics.refresh()

    assert (first.cpu_seconds, first_usage) == (40.0, pytest.approx(0.5))
    assert (again, again_usage) == (first, first_usage)
    assert second_usage == pytest.approx(0.5)
    assert reader.reads == 3


def test_each_collection_reads_the_cgroup_once() -> None:
    from opentelemetry.sdk.metrics import MeterProvider
    from opentelemetry.sdk.metrics.export import InMemoryMetricReader

    reader = _SteppedReader([10.0, 40.0, 70.0])
    collector = InMemoryMetricReader()
    provider = MeterProvider(metric_readers=[collector])
    ContainerMetrics(reader).register(provider.get_meter("test"))  # type: ignore[arg-type]

    collector.get_metrics_data()
    collector.get_metrics_data()

    assert reader.reads == 3  # the baseline, then one per collection
    provider.shutdown()


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_child_forked_mid_collection_can_still_collect() -> None:
    metrics = ContainerMetrics(_SteppedReader([1.0, 2.0, 3.0]))  # type: ignore[arg-type]
    with metrics._lock:  # a collection holds the lock at fork time
        pid = os.fork()
        if pid == 0:
            metrics.refresh()
            os._exit(0)
    assert _wait_for_child(pid) == 0


def _wait_for_child(pid: int) -> Optional[int]:
    """The forked child's exit code, or None if it hung for 10 seconds."""
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        finished, status = os.waitpid(pid, os.WNOHANG)
        if finished:
            return os.waitstatus_to_exitcode(status)
        time.sleep(0.05)
    os.kill(pid, 9)
    os.waitpid(pid, 0)
    return None
