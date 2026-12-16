"""Event-loop delay: how long a callback waited before a watched asyncio loop ran it.

A daemon thread posts one cheap callback to each watched loop every second
with ``call_soon_threadsafe`` and records how late it ran. A collection
reports the largest delay since the previous one; a probe still waiting
counts with its age, so a loop that is blocked through a collection is still
reported. A blocked loop that never runs again is reported as growing delay.
A stall shorter than the probe interval can be missed or measured in part.

A loop that is open but not running (between ``run_until_complete`` calls, or
an ``asyncio.Runner`` between runs) is idle, not stalled: it gets no probe, and
a probe or collection that sees it stopped drops the probe it was given, so
that probe's late run is ignored. A stop and restart between two observations,
shorter than the gap between probes, is counted as delay.

The collection resets the maximum, so the instrument belongs on a meter
provider only Struct's reader collects.

A process forked from a watching one starts with nothing watched: the
parent's probe thread is gone, and a lock it held at fork time would otherwise
hang the child's next span on a new loop. The child's spans watch its loops.

Only asyncio's own loops (and uvloop) are probed. Other implementations, such
as Temporal's deterministic workflow loops, must never receive a callback
from another thread. The probe holds no reference that keeps a loop alive,
and its thread ends once every watched loop is closed or gone.
"""

from __future__ import annotations

import asyncio
import os
import threading
import time
import weakref
from typing import Any, Callable, Optional

from opentelemetry.metrics import CallbackOptions, Meter, Observation

PROBE_INTERVAL_SECONDS = 1.0
DELAY_METRIC = "struct.asyncio.eventloop.delay.max"


def _call_if_alive(method: Callable[[], Optional[Callable[[], None]]]) -> None:
    bound = method()
    if bound is not None:
        bound()


def _probeable(loop: Any) -> bool:
    return isinstance(loop, asyncio.BaseEventLoop) or type(loop).__module__.startswith("uvloop")


class EventLoopDelay:
    def __init__(
        self,
        *,
        interval_seconds: float = PROBE_INTERVAL_SECONDS,
        monotonic: Callable[[], float] = time.monotonic,
        start_thread: bool = True,
    ) -> None:
        self._interval_seconds = interval_seconds
        self._monotonic = monotonic
        self._start_thread = start_thread
        self._lock = threading.Lock()
        self._loops: "weakref.WeakSet[Any]" = weakref.WeakSet()
        # The loop's outstanding probe: (posted at, sequence number).
        self._waiting: "weakref.WeakKeyDictionary[Any, tuple[float, int]]" = weakref.WeakKeyDictionary()
        self._sequence = 0
        self._largest = 0.0
        self._last_seen: Optional["weakref.ref[Any]"] = None
        self._stop = threading.Event()
        self._thread: Optional[threading.Thread] = None
        if hasattr(os, "register_at_fork"):
            reset = weakref.WeakMethod(self._reset_after_fork)
            os.register_at_fork(after_in_child=lambda: _call_if_alive(reset))

    def _reset_after_fork(self) -> None:
        stopped = self._stop.is_set()
        self._lock = threading.Lock()
        self._loops = weakref.WeakSet()
        self._waiting = weakref.WeakKeyDictionary()
        self._largest = 0.0
        self._last_seen = None
        self._thread = None
        self._stop = threading.Event()
        if stopped:
            self._stop.set()

    def watch_running_loop(self) -> None:
        """Watch the loop running on this thread, if any. Cheap enough for hot paths."""
        loop = asyncio._get_running_loop()
        if loop is None or (self._last_seen is not None and self._last_seen() is loop):
            return
        self.watch(loop)

    def watch(self, loop: Any) -> None:
        if not _probeable(loop) or loop.is_closed():
            return
        with self._lock:
            self._last_seen = weakref.ref(loop)
            self._loops.add(loop)
            if self._start_thread and self._thread is None:
                self._thread = threading.Thread(target=self._run, name="struct-sdk-event-loop-delay", daemon=True)
                self._thread.start()

    def probe_once(self) -> None:
        """Post one probe to every watched loop that is running and has none waiting."""
        for loop in list(self._loops):
            if loop.is_closed():
                with self._lock:
                    self._loops.discard(loop)
                    self._waiting.pop(loop, None)
                continue
            if not loop.is_running():
                with self._lock:
                    self._waiting.pop(loop, None)
                continue
            with self._lock:
                if loop in self._waiting:
                    continue
                self._sequence += 1
                probe = (self._monotonic(), self._sequence)
                self._waiting[loop] = probe
            try:
                loop.call_soon_threadsafe(self._ran, loop, probe)
            except RuntimeError:
                # Closed between the check and the call.
                with self._lock:
                    if self._waiting.get(loop) == probe:
                        self._waiting.pop(loop, None)

    def collect(self) -> Optional[float]:
        """Largest delay in seconds since the previous call.

        ``None`` while no loop is watched and nothing is left to report: a
        delay recorded on a loop that has since closed is reported once.
        """
        with self._lock:
            now = self._monotonic()
            waiting = 0.0
            for loop, (posted, _) in list(self._waiting.items()):
                if loop.is_running():
                    waiting = max(waiting, now - posted)
                else:
                    # Stopped since the probe was posted: idle, not stalled.
                    del self._waiting[loop]
            largest = max(self._largest, waiting)
            self._largest = 0.0
            if not self._loops and largest == 0.0:
                return None
            return largest

    def stop(self) -> None:
        self._stop.set()

    def register(self, meter: Meter) -> None:
        """Report the largest delay per collection as ``struct.asyncio.eventloop.delay.max``."""

        def observe(options: CallbackOptions) -> list[Observation]:
            try:
                value = self.collect()
            except Exception:
                return []
            return [] if value is None else [Observation(value)]

        meter.create_observable_gauge(
            DELAY_METRIC,
            callbacks=[observe],
            unit="s",
            description="Largest time a callback waited for the asyncio event loop since the previous collection.",
        )

    def _ran(self, loop: Any, probe: tuple[float, int]) -> None:
        delay = self._monotonic() - probe[0]
        with self._lock:
            if self._waiting.get(loop) != probe:
                return  # dropped while the loop was stopped
            del self._waiting[loop]
            if delay > self._largest:
                self._largest = delay

    def _run(self) -> None:
        while not self._stop.wait(self._interval_seconds):
            with self._lock:
                if not self._loops:
                    # Nothing left to watch; a later watch() starts a new thread.
                    self._thread = None
                    return
            try:
                self.probe_once()
            except Exception:
                # A probe must never end the thread or reach the app.
                continue
