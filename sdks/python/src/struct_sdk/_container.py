"""Container CPU and memory from the process's cgroup files (v2, with a v1 fallback).

Reported only inside a container. On cgroup v2 the namespace root
(``/sys/fs/cgroup``) has ``memory.current`` only inside a container: a host's
root cgroup has none. On v1 a host's root cgroup has the same files as a
container's, so a v1 cgroup is reported only when it sets a CPU quota or a
memory limit.

The working set follows cAdvisor, which Kubernetes and Azure Container Apps'
``WorkingSetBytes`` use: memory usage minus inactive file cache, never below
zero. An unreadable or malformed file drops only the values that need it.

Every process in a container reports the same container values, each under
its own ``service.instance.id``; aggregate across instances with avg or max.
"""

from __future__ import annotations

import os
import threading
import time
import weakref
from dataclasses import dataclass
from typing import Callable, Optional

from opentelemetry.metrics import CallbackOptions, Meter, Observation

from struct_sdk._event_loop import _call_if_alive

CGROUP_ROOT = "/sys/fs/cgroup"

# v1 writes "no limit" as the page-counter maximum (about 2**63 rounded down to
# a page); anything this large is no limit.
_V1_NO_LIMIT = 1 << 62


@dataclass(frozen=True)
class ContainerSample:
    """One reading. ``None`` means unknown, or no limit for the two limits."""

    cpu_seconds: Optional[float]
    cpu_limit: Optional[float]
    memory_usage: Optional[int]
    memory_working_set: Optional[int]
    memory_limit: Optional[int]


def _read_file(path: str) -> Optional[str]:
    try:
        with open(path, encoding="ascii", errors="replace") as handle:
            return handle.read(8192)
    except OSError:
        return None


def _integer(text: Optional[str]) -> Optional[int]:
    if text is None:
        return None
    try:
        return int(text.strip())
    except ValueError:
        return None


def _stat_value(text: Optional[str], key: str) -> Optional[int]:
    """``key value`` from a ``cpu.stat`` or ``memory.stat`` file."""
    if text is None:
        return None
    for line in text.splitlines():
        name, _, value = line.partition(" ")
        if name == key:
            return _integer(value)
    return None


def _working_set(usage: Optional[int], inactive_file: Optional[int]) -> Optional[int]:
    if usage is None or inactive_file is None:
        return None
    return max(usage - inactive_file, 0)


class ContainerReader:
    """Reads one cgroup's CPU and memory; build it with :meth:`detect`."""

    def __init__(self, root: str, version: int, read: Callable[[str], Optional[str]] = _read_file) -> None:
        self._root = root
        self._version = version
        self._read = read

    @classmethod
    def detect(cls, root: str = CGROUP_ROOT) -> Optional["ContainerReader"]:
        """A reader for this process's container, or ``None`` outside one."""
        if os.path.exists(os.path.join(root, "cgroup.controllers")):
            reader = cls(root, 2)
            return reader if reader._path_text("memory.current") is not None else None
        reader = cls(root, 1)
        sample = reader.sample()
        if sample.memory_usage is None and sample.cpu_seconds is None:
            return None
        return reader if sample.cpu_limit is not None or sample.memory_limit is not None else None

    def sample(self) -> ContainerSample:
        if self._version == 2:
            return self._sample_v2()
        return self._sample_v1()

    def _path_text(self, relative: str) -> Optional[str]:
        return self._read(os.path.join(self._root, relative))

    def _sample_v2(self) -> ContainerSample:
        usage_usec = _stat_value(self._path_text("cpu.stat"), "usage_usec")
        usage = _integer(self._path_text("memory.current"))
        memory_max = (self._path_text("memory.max") or "").strip()
        return ContainerSample(
            cpu_seconds=None if usage_usec is None else usage_usec / 1_000_000,
            cpu_limit=self._v2_cpu_limit(),
            memory_usage=usage,
            memory_working_set=_working_set(usage, _stat_value(self._path_text("memory.stat"), "inactive_file")),
            memory_limit=None if memory_max == "max" else _integer(memory_max),
        )

    def _v2_cpu_limit(self) -> Optional[float]:
        # "max 100000" is no quota; "200000 100000" is 2 CPUs.
        parts = (self._path_text("cpu.max") or "").split()
        if len(parts) != 2 or parts[0] == "max":
            return None
        quota, period = _integer(parts[0]), _integer(parts[1])
        if quota is None or not period or quota <= 0:
            return None
        return quota / period

    def _sample_v1(self) -> ContainerSample:
        usage_ns = _integer(self._first("cpuacct/cpuacct.usage", "cpu,cpuacct/cpuacct.usage"))
        quota = _integer(self._first("cpu/cpu.cfs_quota_us", "cpu,cpuacct/cpu.cfs_quota_us"))
        period = _integer(self._first("cpu/cpu.cfs_period_us", "cpu,cpuacct/cpu.cfs_period_us"))
        usage = _integer(self._first("memory/memory.usage_in_bytes", "memory.usage_in_bytes"))
        limit = _integer(self._first("memory/memory.limit_in_bytes", "memory.limit_in_bytes"))
        inactive = _stat_value(self._first("memory/memory.stat", "memory.stat"), "total_inactive_file")
        return ContainerSample(
            cpu_seconds=None if usage_ns is None else usage_ns / 1_000_000_000,
            cpu_limit=quota / period if quota is not None and quota > 0 and period else None,
            memory_usage=usage,
            memory_working_set=_working_set(usage, inactive),
            memory_limit=limit if limit is not None and limit < _V1_NO_LIMIT else None,
        )

    def _first(self, *relatives: str) -> Optional[str]:
        for relative in relatives:
            text = self._path_text(relative)
            if text is not None:
                return text
        return None


_UNKNOWN = ContainerSample(None, None, None, None, None)


def _available(sample: ContainerSample) -> Optional[float]:
    if sample.memory_limit is None or sample.memory_working_set is None:
        return None
    return max(sample.memory_limit - sample.memory_working_set, 0)


class ContainerMetrics:
    """The container instruments, all observed from one sample per collection.

    The first instrument's callback takes the sample and the others read it,
    so the instruments belong on a meter provider only one reader collects
    (Struct's). ``container.cpu.usage`` is the CPU time used since the previous
    sample divided by the time between them; the first is measured from
    registration. Names and units follow the OpenTelemetry container semantic
    conventions; the limits, which the conventions define only for Kubernetes,
    are ``struct.container.cpu.limit`` and ``struct.container.memory.limit``.
    """

    def __init__(self, reader: ContainerReader, monotonic: Callable[[], float] = time.monotonic) -> None:
        self._reader = reader
        self._monotonic = monotonic
        self._lock = threading.Lock()
        if hasattr(os, "register_at_fork"):
            # A lock a collection held at fork time would hang the child's collections.
            reset = weakref.WeakMethod(self._reset_lock_after_fork)
            os.register_at_fork(after_in_child=lambda: _call_if_alive(reset))
        baseline = reader.sample()
        self._cpu_baseline = (baseline.cpu_seconds, monotonic())
        self._sample = baseline
        self._cpu_usage: Optional[float] = None

    def _reset_lock_after_fork(self) -> None:
        self._lock = threading.Lock()

    def refresh(self) -> tuple[ContainerSample, Optional[float]]:
        """Take this collection's sample and compute CPU usage since the previous one."""
        with self._lock:
            now = self._monotonic()
            try:
                sample = self._reader.sample()
            except Exception:
                # The rest of this collection reports nothing rather than a stale sample.
                self._sample, self._cpu_usage = _UNKNOWN, None
                raise
            previous_cpu, previous_at = self._cpu_baseline
            usage = None
            if sample.cpu_seconds is not None and previous_cpu is not None and now > previous_at:
                usage = max(sample.cpu_seconds - previous_cpu, 0.0) / (now - previous_at)
            self._cpu_baseline = (sample.cpu_seconds, now)
            self._sample, self._cpu_usage = sample, usage
            return sample, usage

    def current(self) -> tuple[ContainerSample, Optional[float]]:
        """The sample the current collection took."""
        with self._lock:
            return self._sample, self._cpu_usage

    def register(self, meter: Meter) -> None:
        def observe(
            pick: Callable[[ContainerSample, Optional[float]], Optional[float]], *, takes_sample: bool = False
        ) -> Callable[[CallbackOptions], list[Observation]]:
            def callback(options: CallbackOptions) -> list[Observation]:
                try:
                    value = pick(*(self.refresh() if takes_sample else self.current()))
                except Exception:
                    return []
                return [] if value is None else [Observation(value)]

            return callback

        # Registered first, so its callback runs first in every collection and
        # takes the sample the instruments after it read.
        meter.create_observable_counter(
            "container.cpu.time",
            callbacks=[observe(lambda sample, usage: sample.cpu_seconds, takes_sample=True)],
            unit="s",
            description="Total CPU time consumed.",
        )
        meter.create_observable_gauge(
            "container.cpu.usage",
            callbacks=[observe(lambda sample, usage: usage)],
            unit="{cpu}",
            description="Container's CPU usage, measured in cpus.",
        )
        meter.create_observable_up_down_counter(
            "container.memory.usage",
            callbacks=[observe(lambda sample, usage: sample.memory_usage)],
            unit="By",
            description="Memory usage of the container.",
        )
        meter.create_observable_up_down_counter(
            "container.memory.working_set",
            callbacks=[observe(lambda sample, usage: sample.memory_working_set)],
            unit="By",
            description="Container memory working set: usage minus inactive file cache.",
        )
        meter.create_observable_up_down_counter(
            "container.memory.available",
            callbacks=[observe(lambda sample, usage: _available(sample))],
            unit="By",
            description="Memory limit minus working set; reported only when a limit is set.",
        )
        meter.create_observable_up_down_counter(
            "struct.container.cpu.limit",
            callbacks=[observe(lambda sample, usage: sample.cpu_limit)],
            unit="{cpu}",
            description="CPU limit of the container (quota / period); reported only when set.",
        )
        meter.create_observable_up_down_counter(
            "struct.container.memory.limit",
            callbacks=[observe(lambda sample, usage: sample.memory_limit)],
            unit="By",
            description="Memory limit of the container; reported only when set.",
        )
