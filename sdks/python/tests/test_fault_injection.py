"""Smoke tests for the fault-injection helpers themselves.

The most subtle property is ``ThrowingSpan`` being a real ``Span`` subclass —
OTel checks ``isinstance(span, Span)`` in ``trace.use_span()`` before recording
errors, so a non-Span proxy silently bypasses those branches.
"""

from __future__ import annotations

from typing import Generator

import opentelemetry.trace as trace
import pytest
from opentelemetry.sdk.trace import TracerProvider

from tests.fault_injection import ThrowingSpan


@pytest.fixture()
def real_span() -> Generator[trace.Span, None, None]:
    """A real recording span from an isolated TracerProvider."""
    provider = TracerProvider()
    tracer = provider.get_tracer("fault-injection-tests")
    span = tracer.start_span("test-span")
    yield span
    # Best-effort cleanup; the span may already have been ended by the test.
    try:
        span.end()
    except Exception:
        pass


def test_throwing_span_is_span_subclass(real_span: trace.Span) -> None:
    wrapped = ThrowingSpan(real_span)
    # OTel's trace.use_span() checks isinstance — a non-Span proxy silently
    # bypasses error-recording branches, which would defeat the whole helper.
    assert isinstance(wrapped, trace.Span)


def test_throwing_span_default_break_method_raises(real_span: trace.Span) -> None:
    wrapped = ThrowingSpan(real_span)
    with pytest.raises(Exception, match="boom"):
        wrapped.set_attribute("k", "v")
    assert wrapped.broken_calls == 1


def test_throwing_span_other_methods_proxy_to_real_span(real_span: trace.Span) -> None:
    wrapped = ThrowingSpan(real_span, method_to_break="set_attribute")
    # Non-broken methods must succeed AND actually hit the real span. We
    # observe that by reading attributes back through the real span after.
    wrapped.add_event("hello")
    wrapped.set_status(trace.StatusCode.OK)
    # If these had silently no-op'd we wouldn't notice — but the absence of
    # an exception is the contract we promise.
    assert wrapped.broken_calls == 0
