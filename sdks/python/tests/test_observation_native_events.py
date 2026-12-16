"""Native events go only to Struct, read only the live trace context and share the transport owner."""

import math

import pytest
from opentelemetry import trace
from opentelemetry.trace import NonRecordingSpan, SpanContext, TraceFlags

from struct_sdk._observations.native_events import NativeEvents, NativeLimits, batch_url, current_trace


def test_the_capture_callback_reads_only_the_live_trace_context():
    context = SpanContext(123, 456, False, TraceFlags(1))
    with trace.use_span(NonRecordingSpan(context)):
        assert current_trace() == (123, 456, 1)
    assert current_trace() == (0, 0, 0)


def test_setup_rejects_values_that_json_would_change_type():
    from struct_sdk._observations.native_events import _plain_value

    assert _plain_value(-(1 << 63)) and _plain_value((1 << 63) - 1)
    assert not _plain_value(1 << 63)
    assert not _plain_value(1 << 100)
    assert not _plain_value(float("nan"))
    assert not _plain_value([[1]])
    assert _plain_value(["alpha", "beta"])


@pytest.mark.parametrize("value", [float("inf"), float("nan"), 1e300, None, "soon"])
def test_absurd_limits_are_made_usable(value):
    """A bad limit never reaches native code: each is the default or clamped into its bounds."""
    fields = ("schedule_delay_seconds", "attempt_timeout_seconds", "retry_budget_seconds", "max_records")
    limits = NativeLimits(**{field: value for field in fields}).usable()
    assert 0 <= limits.schedule_delay_seconds <= 3600 and math.isfinite(limits.schedule_delay_seconds)
    assert 0.01 <= limits.attempt_timeout_seconds <= 300
    assert 0 <= limits.retry_budget_seconds <= 3600
    assert 1 <= limits.max_records <= 10_000_000 and type(limits.max_records) is int


def test_unusable_limits_are_made_usable():
    limits = NativeLimits(
        max_records=0,
        max_bytes=-1,
        batch_records=0,
        batch_bytes=0,
        retry_budget_seconds=-1,
        schedule_delay_seconds=-1,
        attempt_timeout_seconds=0,
        initial_backoff_seconds=0,
    ).usable()
    assert (limits.max_records, limits.max_bytes, limits.batch_records, limits.batch_bytes) == (1, 1, 1, 1)
    assert (limits.retry_budget_seconds, limits.schedule_delay_seconds) == (0.0, 0.0)
    assert limits.attempt_timeout_seconds == 0.01 and limits.initial_backoff_seconds == 0.001
    assert NativeLimits().usable() == NativeLimits()


def test_batches_go_to_the_endpoints_own_batch_route():
    assert batch_url("https://ingest.example/") == "https://ingest.example/v1/observations/batches"
    assert batch_url("http://127.0.0.1:9") == "http://127.0.0.1:9/v1/observations/batches"


def test_setup_does_not_call_a_custom_metaclass_equality():
    from struct_sdk._observations.native_events import _plain_value

    calls = []

    class Meta(type):
        def __eq__(self, other):
            calls.append(other)
            return False

    class HostString(str, metaclass=Meta):
        pass

    assert not _plain_value(HostString("secret"))
    assert calls == []


class _Stopped:
    """A native owner stub whose compact queue reports ``reason`` as its first stop."""

    def __init__(self, reason):
        self.reason = reason

    def compact_off_reason(self):
        return self.reason

    def disable_compact(self):
        if self.reason is None:
            self.reason = "disabled"


def test_the_first_stop_cause_is_kept_whatever_python_refuses_later():
    # Native stopped on its own (no batch route); a later poll then finds a proxy Rust can't use.
    events = NativeEvents(_Stopped("route_missing"), (), None, None)
    events._compact_off = "proxy_unsupported"
    assert events.compact_off_code() == "batch_route_missing"
    # Python turned compact off first: native only knows `disabled`, so Python's cause names it.
    events = NativeEvents(_Stopped(None), (), None, None)
    events._compact_off = "delivery_unavailable"
    events.native.disable_compact()
    assert events.compact_off_code() == "delivery_unavailable"
    # Still taking events.
    assert NativeEvents(_Stopped(None), (), None, None).compact_off_code() is None
    # Native's generic stop with no Python cause.
    assert NativeEvents(_Stopped("disabled"), (), None, None).compact_off_code() == "compact_off"
