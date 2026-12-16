"""Event-loop delay: how long a callback waited on a watched asyncio loop.

Contracts covered here:

* The largest delay since the previous collection is reported, then reset.
* A probe still waiting at collection time counts with its age, so a loop
  that stays blocked through a collection is still reported.
* Only standard asyncio loops are probed; other loop implementations (such as
  Temporal's deterministic workflow loops) and closed loops are left alone.
* A loop that is open but not running is idle, not stalled: it gets no probe,
  and a probe left waiting when it stopped is dropped, so its late run is
  ignored. The known limit: a stop and restart that no probe or collection
  sees counts the stopped time as delay.
* A loop running when the probe looks for one is watched; nothing is reported
  before any loop is watched. A delay recorded on a loop that has since closed
  is reported once, and the probe thread ends when no watched loop is left.
* A process forked while the probe holds its lock starts with nothing watched,
  and its spans watch its own loops without waiting on the parent's probe.
* The largest delay is exported as ``struct.asyncio.eventloop.delay.max``.
"""

from __future__ import annotations

import asyncio
import os
import threading
import time
from typing import Any, Iterator, Optional

import pytest

from struct_sdk._event_loop import EventLoopDelay


class _Clock:
    def __init__(self) -> None:
        self.now = 100.0

    def __call__(self) -> float:
        return self.now


class _RunningLoop:
    """An event loop running on its own thread, which a test can hold busy."""

    def __init__(self) -> None:
        self.loop = asyncio.new_event_loop()
        started = threading.Event()
        self.loop.call_soon(started.set)
        self.thread = threading.Thread(target=self.loop.run_forever, daemon=True)
        self.thread.start()
        assert started.wait(5)

    def hold(self, *, then_stop: bool = False) -> threading.Event:
        """Block the loop inside a callback until the returned event is set."""
        entered, release = threading.Event(), threading.Event()

        def busy() -> None:
            if then_stop:
                self.loop.stop()  # stop after this iteration; later callbacks stay queued
            entered.set()
            release.wait(10)

        self.loop.call_soon_threadsafe(busy)
        assert entered.wait(5)
        return release

    def drain(self) -> None:
        """Return once every callback queued before this call has run."""
        done = threading.Event()
        self.loop.call_soon_threadsafe(done.set)
        assert done.wait(5)

    def close(self) -> None:
        if self.loop.is_running():
            self.loop.call_soon_threadsafe(self.loop.stop)
        self.thread.join(5)
        self.loop.close()


@pytest.fixture
def clock() -> _Clock:
    return _Clock()


@pytest.fixture
def running() -> Iterator[_RunningLoop]:
    loop = _RunningLoop()
    yield loop
    loop.close()


def _delayed(delay: EventLoopDelay, running: _RunningLoop, clock: _Clock, seconds: float) -> None:
    """One probe that waits ``seconds`` behind a busy callback before it runs."""
    release = running.hold()
    delay.probe_once()
    clock.now += seconds
    release.set()
    running.drain()


def test_reports_the_largest_delay_since_the_last_collection(clock: _Clock, running: _RunningLoop) -> None:
    delay = EventLoopDelay(monotonic=clock, start_thread=False)
    delay.watch(running.loop)

    _delayed(delay, running, clock, 0.25)
    _delayed(delay, running, clock, 2.0)

    assert delay.collect() == pytest.approx(2.0)
    assert delay.collect() == 0.0


def test_a_probe_still_waiting_counts_with_its_age(clock: _Clock, running: _RunningLoop) -> None:
    delay = EventLoopDelay(monotonic=clock, start_thread=False)
    delay.watch(running.loop)

    release = running.hold()
    delay.probe_once()
    clock.now += 12.0
    # The loop is blocked: the callback has not run yet.
    assert delay.collect() == pytest.approx(12.0)
    # No second probe is posted while one is outstanding.
    delay.probe_once()
    clock.now += 1.0
    release.set()
    running.drain()
    assert delay.collect() == pytest.approx(13.0)


def test_nothing_is_reported_before_a_loop_is_watched(clock: _Clock) -> None:
    assert EventLoopDelay(monotonic=clock, start_thread=False).collect() is None


class _ForeignLoop(asyncio.AbstractEventLoop):
    """A loop that is not asyncio's own, like Temporal's workflow loops."""

    def call_soon_threadsafe(self, *args: Any, **kwargs: Any) -> Any:  # type: ignore[override]
        raise AssertionError("must never be probed")

    def is_closed(self) -> bool:
        return False

    def is_running(self) -> bool:
        return True


def test_foreign_and_closed_loops_are_never_probed(clock: _Clock) -> None:
    delay = EventLoopDelay(monotonic=clock, start_thread=False)
    closed = asyncio.new_event_loop()
    closed.close()

    delay.watch(_ForeignLoop())
    delay.watch(closed)
    delay.probe_once()

    assert delay.collect() is None


def test_a_stopped_loop_is_idle_not_stalled(clock: _Clock) -> None:
    delay = EventLoopDelay(monotonic=clock, start_thread=False)
    idle = asyncio.new_event_loop()
    try:
        delay.watch(idle)
        delay.probe_once()  # open but not running: no probe
        clock.now += 60.0
        assert delay.collect() == 0.0
        idle.run_until_complete(asyncio.sleep(0))
        assert delay.collect() == 0.0
    finally:
        idle.close()


def test_a_probe_left_waiting_when_the_loop_stopped_is_dropped(clock: _Clock) -> None:
    delay = EventLoopDelay(monotonic=clock, start_thread=False)
    running = _RunningLoop()
    try:
        delay.watch(running.loop)
        release = running.hold(then_stop=True)
        delay.probe_once()  # running: the probe is queued behind the busy callback
        release.set()
        running.thread.join(5)  # the loop stops with the probe still queued
        assert not running.loop.is_running()

        clock.now += 60.0
        assert delay.collect() == 0.0  # 60 idle seconds are not a stall
        running.loop.run_until_complete(asyncio.sleep(0))  # the stale probe runs now
        assert delay.collect() == 0.0
    finally:
        running.loop.close()


def test_a_stop_and_restart_between_probes_counts_the_stopped_time(clock: _Clock) -> None:
    delay = EventLoopDelay(monotonic=clock, start_thread=False)
    running = _RunningLoop()
    try:
        delay.watch(running.loop)
        release = running.hold(then_stop=True)
        delay.probe_once()  # running: the probe is queued behind the busy callback
        release.set()
        running.thread.join(5)  # the loop stops with the probe still queued
        clock.now += 0.5  # stopped for half a second; no probe or collection sees it
        running.loop.run_until_complete(asyncio.sleep(0))  # restarted: the probe runs now

        assert delay.collect() == pytest.approx(0.5)
    finally:
        running.loop.close()


def test_the_running_loop_is_watched(clock: _Clock, running: _RunningLoop) -> None:
    delay = EventLoopDelay(monotonic=clock, start_thread=False)

    running.loop.call_soon_threadsafe(delay.watch_running_loop)
    running.drain()
    delay.watch_running_loop()  # outside any loop: nothing to watch
    _delayed(delay, running, clock, 0.5)

    assert delay.collect() == pytest.approx(0.5)


def test_a_closed_loops_last_delay_is_reported_once(clock: _Clock) -> None:
    delay = EventLoopDelay(monotonic=clock, start_thread=False)
    running = _RunningLoop()
    delay.watch(running.loop)
    _delayed(delay, running, clock, 0.75)
    running.close()
    delay.probe_once()  # finds the loop closed and stops watching it

    assert delay.collect() == pytest.approx(0.75)
    assert delay.collect() is None


def test_the_probe_thread_ends_when_no_watched_loop_is_left() -> None:
    delay = EventLoopDelay(interval_seconds=0.01)
    running = _RunningLoop()
    delay.watch(running.loop)
    thread = delay._thread
    assert thread is not None and thread.is_alive()

    running.close()
    thread.join(timeout=5)

    assert not thread.is_alive()
    assert delay._thread is None


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
def test_a_child_forked_while_the_probe_holds_its_lock_watches_its_own_loops() -> None:
    delay = EventLoopDelay(interval_seconds=0.01)
    running = _RunningLoop()
    try:
        delay.watch(running.loop)  # the parent's probe thread is running
        with delay._lock:  # and is mid-probe at fork time
            pid = os.fork()
            if pid == 0:  # child: a span on a new loop must not wait on the parent's lock

                async def span_start() -> bool:
                    delay.watch_running_loop()
                    return delay._thread is not None and delay._thread.is_alive()

                os._exit(0 if asyncio.run(span_start()) else 3)
        assert _wait_for_child(pid) == 0
    finally:
        delay.stop()
        running.close()


def test_the_largest_delay_is_exported_as_a_gauge(clock: _Clock, running: _RunningLoop) -> None:
    from opentelemetry.sdk.metrics import MeterProvider
    from opentelemetry.sdk.metrics.export import InMemoryMetricReader

    reader = InMemoryMetricReader()
    provider = MeterProvider(metric_readers=[reader])
    delay = EventLoopDelay(monotonic=clock, start_thread=False)
    delay.register(provider.get_meter("test"))
    delay.watch(running.loop)
    _delayed(delay, running, clock, 0.5)

    data = reader.get_metrics_data()
    points = [
        (metric.name, metric.unit, point.value)
        for resource_metrics in data.resource_metrics
        for scope_metrics in resource_metrics.scope_metrics
        for metric in scope_metrics.metrics
        for point in metric.data.data_points
    ]
    assert points == [("struct.asyncio.eventloop.delay.max", "s", pytest.approx(0.5))]
    provider.shutdown()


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
