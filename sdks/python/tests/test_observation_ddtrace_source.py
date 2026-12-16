"""The ddtrace trace source.

With ddtrace loaded at `init()` and its tracer enabled, every event reads ddtrace's public
`current_span()` (the named exception to "no Python call per event"), IDs only, falling back to
`current_trace_context()`. A failure goes out to the native caller, which sends the event without
trace context and counts it, or gives back what the host's own signal handler raised. The
OpenTelemetry API is then not read. `init(trace_source="opentelemetry")`
turns the source off. These tests use a stand-in module with ddtrace's public surface; the real
ddtrace 2.21, 3.19 and 4.17 run `test_the_reader_against_real_ddtrace` in CI. The end-to-end test
through `init()` is in `test_observation_init_native.py`, which needs the compiled module.
"""

from __future__ import annotations

import importlib
import importlib.util
import os
import sys
import types
from collections.abc import Callable

import pytest

from struct_sdk._observations import native_events


TRACE_ID = 0x0123456789ABCDEF0123456789ABCDEF
SPAN_ID = 0x1122334455667788


class Span:
    def __init__(self, trace_id: int, span_id: int) -> None:
        self.trace_id, self.span_id = trace_id, span_id

    @property
    def sampled(self) -> bool:  # ddtrace 2.x; never read by the source
        raise AssertionError("the sampled flag must never be read")


class Tracer:
    def __init__(self) -> None:
        self.span: object = None
        self.context: object = None
        self.fail = False
        # What the host's own signal handler raises while the call runs, if anything.
        self.interrupt: type[BaseException] | None = None
        # Runs in place of the lookup, as a slow ddtrace call would.
        self.during: Callable[[], object] | None = None

    def current_span(self) -> object:
        if self.during is not None:
            return self.during()
        if self.interrupt is not None:
            raise self.interrupt
        if self.fail:
            raise RuntimeError("tracer fault")
        return self.span

    def current_trace_context(self) -> object:
        return self.context


def install(monkeypatch: pytest.MonkeyPatch, layout: str) -> Tracer:
    tracer = Tracer()
    ddtrace = types.ModuleType("ddtrace")
    monkeypatch.setitem(sys.modules, "ddtrace", ddtrace)
    if layout == "2.x":
        # ddtrace's own pytest plugin may have imported the real `ddtrace.trace` already.
        monkeypatch.delitem(sys.modules, "ddtrace.trace", raising=False)
        vars(ddtrace)["tracer"] = tracer
    else:
        trace = types.ModuleType("ddtrace.trace")
        vars(trace)["tracer"] = tracer
        vars(ddtrace)["trace"] = trace
        monkeypatch.setitem(sys.modules, "ddtrace.trace", trace)
    return tracer


@pytest.mark.parametrize("layout", ["2.x", "3.x and 4.x"])
def test_the_reader_takes_ids_only_falls_back_and_lets_failures_out_to_the_native_caller(
    monkeypatch, layout
):
    tracer = install(monkeypatch, layout)
    reader = native_events.ddtrace_reader()
    assert reader is not None
    assert reader() == (0, 0, 0)
    tracer.context = types.SimpleNamespace(trace_id=TRACE_ID, span_id=SPAN_ID)
    assert reader() == (TRACE_ID, SPAN_ID, 1)  # a continued context with no local span
    tracer.span = Span(TRACE_ID, 7)
    assert reader() == (TRACE_ID, 7, 1)  # "sampled", whatever ddtrace decides
    tracer.fail = True
    with pytest.raises(RuntimeError):
        reader()  # the native caller sends no trace context and counts `context_unproven`


def test_a_disabled_tracer_is_not_a_trace_source(monkeypatch):
    tracer = install(monkeypatch, "3.x and 4.x")
    vars(tracer)["enabled"] = False
    assert native_events.ddtrace_reader() is None


def test_the_reader_against_real_ddtrace(monkeypatch):
    """With a real ddtrace installed: the IDs of the span current at the call, from its public API."""
    if importlib.util.find_spec("ddtrace") is None:
        if os.environ.get("STRUCT_DDTRACE_REQUIRED"):
            pytest.fail("STRUCT_DDTRACE_REQUIRED is set, but ddtrace is not installed")
        pytest.skip("ddtrace is not installed")
    ddtrace = importlib.import_module("ddtrace")
    tracer = getattr(sys.modules.get("ddtrace.trace"), "tracer", None) or ddtrace.tracer
    reader = native_events.ddtrace_reader()
    assert reader is not None
    assert reader() == (0, 0, 0)
    with tracer.trace("outer") as outer:
        assert reader() == (outer.trace_id, outer.span_id, 1)
        with tracer.trace("inner") as inner:
            assert reader() == (inner.trace_id, inner.span_id, 1)
    assert reader() == (0, 0, 0)


def test_no_ddtrace_or_the_off_switch_means_no_ddtrace_source(monkeypatch):
    monkeypatch.delitem(sys.modules, "ddtrace", raising=False)
    assert native_events.ddtrace_reader() is None
    install(monkeypatch, "3.x and 4.x")
    assert native_events.ddtrace_reader("auto") is not None
    assert native_events.ddtrace_reader("opentelemetry") is None
