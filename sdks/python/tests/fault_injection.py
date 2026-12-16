"""Reusable fault-injection fixtures for SDK fault-isolation tests.

These helpers wrap real OTel objects (exporters, tracers, spans) so a chosen
operation raises a configured exception. They are used by tests that verify
the SDK swallows downstream failures instead of propagating them to user
code.
"""

from __future__ import annotations

import threading
from contextlib import contextmanager
from typing import Any, Callable, Sequence

from opentelemetry.sdk._logs.export import LogRecordExporter
from opentelemetry.sdk.trace.export import SpanExporter, SpanExportResult
from opentelemetry.trace import NonRecordingSpan


class ThrowingSpanExporter(SpanExporter):
    """SpanExporter whose export() raises a configured exception.

    If ``shutdown_raises`` is provided, ``shutdown()`` raises it as well —
    used to verify the SDK swallows exporter-shutdown faults at atexit time.
    """

    def __init__(
        self,
        export_raises: Exception = Exception("boom"),
        shutdown_raises: Exception | None = None,
    ) -> None:
        self._exc = export_raises
        self._shutdown_exc = shutdown_raises
        self.export_calls = 0
        self.shutdown_calls = 0

    def export(self, spans: Sequence[Any]) -> SpanExportResult:
        self.export_calls += 1
        raise self._exc

    def shutdown(self) -> None:
        self.shutdown_calls += 1
        if self._shutdown_exc is not None:
            raise self._shutdown_exc


class HangingSpanExporter(SpanExporter):
    """SpanExporter whose export() blocks for `delay` seconds (interruptible).

    When ``hang_on_shutdown`` is True, ``shutdown()`` also blocks — used to
    verify the SDK enforces a timeout on provider.shutdown() rather than
    waiting forever for a dead ingest endpoint.
    """

    def __init__(self, delay: float = 60.0, hang_on_shutdown: bool = True) -> None:
        self._delay = delay
        self._stop = threading.Event()
        self._hang_on_shutdown = hang_on_shutdown
        self.export_calls = 0
        self.shutdown_calls = 0

    def export(self, spans: Sequence[Any]) -> SpanExportResult:
        self.export_calls += 1
        # Wait returns True if the event was set (i.e. someone wants us to stop).
        # Either way, we then return SUCCESS so the test can continue.
        self._stop.wait(self._delay)
        return SpanExportResult.SUCCESS

    def shutdown(self) -> None:
        self.shutdown_calls += 1
        if self._hang_on_shutdown:
            # Block until the configured delay elapses — simulating a dead
            # ingest endpoint. The SDK's _shutdown timeout must abandon us.
            self._stop.wait(self._delay)


class ThrowingLogExporter(LogRecordExporter):
    """LogRecordExporter whose export() raises a configured exception."""

    def __init__(
        self,
        export_raises: Exception = Exception("boom"),
        shutdown_raises: Exception | None = None,
    ) -> None:
        self._exc = export_raises
        self._shutdown_exc = shutdown_raises
        self.export_calls = 0
        self.shutdown_calls = 0

    def export(self, batch: Sequence[Any]) -> Any:
        self.export_calls += 1
        raise self._exc

    def force_flush(self, timeout_millis: int = 30000) -> bool:
        """No records are buffered by this test exporter."""
        return True

    def shutdown(self) -> None:
        self.shutdown_calls += 1
        if self._shutdown_exc is not None:
            raise self._shutdown_exc


class HangingLogExporter(LogRecordExporter):
    """LogRecordExporter whose shutdown() blocks for `delay` seconds.

    Mirrors ``HangingSpanExporter`` for the logs pipeline. Used to verify
    the SDK shutdown timeout applies to the LoggerProvider as well.
    """

    def __init__(self, delay: float = 60.0, hang_on_shutdown: bool = True) -> None:
        self._delay = delay
        self._stop = threading.Event()
        self._hang_on_shutdown = hang_on_shutdown
        self.export_calls = 0
        self.shutdown_calls = 0

    def export(self, batch: Sequence[Any]) -> Any:
        self.export_calls += 1
        self._stop.wait(self._delay)
        # LogExportResult.SUCCESS is expressed via integer enum in OTel; returning
        # None here is safe because we only invoke shutdown in our tests. The
        # processor never calls export() in the timeout path.
        return None

    def force_flush(self, timeout_millis: int = 30000) -> bool:
        """No records are buffered by this test exporter."""
        return True

    def shutdown(self) -> None:
        self.shutdown_calls += 1
        if self._hang_on_shutdown:
            self._stop.wait(self._delay)


class ThrowingSpan(NonRecordingSpan):
    """Wraps a real span; raises a configured exception when a chosen method is called.

    Inherits from ``NonRecordingSpan`` so ``isinstance(_, Span)`` is True —
    OTel's ``trace.use_span()`` checks span type before recording errors, and
    a non-Span proxy silently bypasses those branches.

    All methods other than the broken one delegate to ``real_span``. The
    inherited NonRecordingSpan implementations are no-ops, so we override the
    breakable methods explicitly to keep the proxy faithful.
    """

    _BREAKABLE = {
        "set_attribute",
        "set_status",
        "record_exception",
        "add_event",
        "end",
        "set_attributes",
    }

    # Declared so mypy sees them; NonRecordingSpan declares empty __slots__,
    # but subclasses still get a __dict__ so plain attribute assignment works
    # at runtime.
    _real_span: Any
    _method_to_break: str
    _exc: Exception
    broken_calls: int

    def __init__(
        self,
        real_span: Any,
        method_to_break: str = "set_attribute",
        exc: Exception = Exception("boom"),
    ) -> None:
        if method_to_break not in self._BREAKABLE:
            raise ValueError(
                f"method_to_break={method_to_break!r} not in {sorted(self._BREAKABLE)}"
            )
        super().__init__(real_span.get_span_context())
        self._real_span = real_span
        self._method_to_break = method_to_break
        self._exc = exc
        self.broken_calls = 0

    def _maybe_break(self, name: str) -> None:
        if name == self._method_to_break:
            self.broken_calls += 1
            raise self._exc

    def set_attribute(self, key: str, value: Any) -> None:
        self._maybe_break("set_attribute")
        self._real_span.set_attribute(key, value)

    def set_attributes(self, attributes: Any) -> None:
        self._maybe_break("set_attributes")
        self._real_span.set_attributes(attributes)

    def set_status(self, *args: Any, **kwargs: Any) -> None:
        self._maybe_break("set_status")
        self._real_span.set_status(*args, **kwargs)

    def record_exception(self, *args: Any, **kwargs: Any) -> None:
        self._maybe_break("record_exception")
        self._real_span.record_exception(*args, **kwargs)

    def add_event(self, *args: Any, **kwargs: Any) -> None:
        self._maybe_break("add_event")
        self._real_span.add_event(*args, **kwargs)

    def end(self, *args: Any, **kwargs: Any) -> None:
        self._maybe_break("end")
        self._real_span.end(*args, **kwargs)


def make_throwing_tracer(real_tracer: Any, span_factory: Callable[[Any], Any]) -> Any:
    """Wrap a tracer so its returned spans are passed through ``span_factory``.

    Both ``start_span`` and ``start_as_current_span`` delegate to ``real_tracer``;
    the resulting span is wrapped via ``span_factory(real_span)``. For
    ``start_as_current_span`` (a context manager), a context manager is returned
    that yields the wrapped span.
    """

    class _ThrowingTracer:
        def start_span(self, *args: Any, **kwargs: Any) -> Any:
            real_span = real_tracer.start_span(*args, **kwargs)
            return span_factory(real_span)

        @contextmanager
        def start_as_current_span(self, *args: Any, **kwargs: Any) -> Any:
            with real_tracer.start_as_current_span(*args, **kwargs) as real_span:
                yield span_factory(real_span)

        def __getattr__(self, name: str) -> Any:
            return getattr(real_tracer, name)

    return _ThrowingTracer()
