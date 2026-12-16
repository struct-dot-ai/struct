"""The native trace-context read against the Python callable.

Every state runs through both. A proven native answer must equal the Python reference's
trace ID, span ID and flags; the test surface also compares its remote flag and trace state.
A read the plan cannot decide because of the context itself (`defer` for a changed route or a
runtime context that is not OpenTelemetry's, `unarmed`) sends the event without trace context and
never calls Python. A span the plan cannot decide (`class`, or a `defer` caused by the span: an
instance unlike its proved class) is read through the Python reference instead, one call that runs
the span's own `get_span_context()`; only a failed call sends the event without trace context.
These tests require an `adapter-test-surface` build and real `opentelemetry-api` and
`opentelemetry-sdk`.
"""

from __future__ import annotations

import abc
import asyncio
import builtins
import contextvars
import functools
import os
import signal
import subprocess
import sys
import textwrap
import threading
import time
import types
import typing

import pytest
from struct_sdk_native import _context_proof

# CI sets this: the real libraries are installed, so a skip below would hide a failure.
if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_OTEL"):
    for _required in ("opentelemetry.context", "opentelemetry.sdk.trace"):
        __import__(_required)

# CI also sets this: the test-surface build is in place, so these must not skip without it.
if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER") == "1":
    from struct_sdk_native import _native as native

    if not hasattr(native, "_context_native_read"):
        raise ImportError(
            "STRUCT_SDK_NATIVE_REQUIRE_ADAPTER is set, but the test surface is not built"
        )
native = pytest.importorskip("struct_sdk_native._native")
if not hasattr(native, "_context_native_read"):
    pytest.skip("not a native-context build", allow_module_level=True)
context = pytest.importorskip("opentelemetry.context")
if not hasattr(context, "_RUNTIME_CONTEXT"):
    pytest.skip("opentelemetry.context is a stand-in here", allow_module_level=True)
trace = pytest.importorskip("opentelemetry.trace")
sdk = pytest.importorskip("opentelemetry.sdk.trace")
sampling = pytest.importorskip("opentelemetry.sdk.trace.sampling")
span_module = sys.modules["opentelemetry.trace.span"]
propagation = sys.modules["opentelemetry.trace.propagation"]

SpanContext = trace.SpanContext
TraceFlags = trace.TraceFlags
TraceState = trace.TraceState
NonRecordingSpan = trace.NonRecordingSpan
KEY = propagation._SPAN_KEY
PROVIDER = sdk.TracerProvider()
TRACER = PROVIDER.get_tracer("test")
UNSAMPLED = sdk.TracerProvider(sampler=sampling.ALWAYS_OFF).get_tracer("test")
TRACE_ID = 0x123456789ABCDEF123456789ABCDEF12
SPAN_ID = 0x123456789ABCDEF1
ZERO = (0, 0, 0)
# What the callable raises on a state it cannot read; the extraction adds `OverflowError`.
CALLABLE_ERRORS = (AttributeError, IndexError, LookupError, NameError, TypeError)


def reference():
    span = trace.get_current_span().get_span_context()
    return span.trace_id, span.span_id, int(span.trace_flags)


def python_full():
    found = trace.get_current_span().get_span_context()
    return (
        found.trace_id,
        found.span_id,
        int(found.trace_flags),
        found.is_remote,
        found.trace_state,
    )


def arm() -> bool:
    return native._context_native_arm(_context_proof.prove, reference)


def ask():
    """What an output point does, then the controller's next tick: the native read where the
    span's class is proved; the Python reference, one call, where the span cannot be decided
    natively; or `None` (the event is sent without trace context, counted) where the context
    cannot be proved or that call fails. A span class met for the first time is proved by the
    tick, not by the event."""
    return native._context_native_ask(_context_proof.prove, reference)


def both(expect=None):
    """The native read and the Python callable on the same state; a native value must agree."""
    kind, detail = native._context_native_read(reference)
    try:
        asked, error = reference(), None
    except CALLABLE_ERRORS as raised:  # the callable's own failure is today's behaviour
        asked, error = None, raised
    if kind == "value":
        assert error is None, error
        assert detail[:3] == asked, (detail, asked)
        full = python_full()
        assert detail[3] is full[3] and detail[4] is full[4], (detail, full)
        if type(full[4]) is TraceState and all(
            type(k) is str and type(v) is str for k, v in full[4]._dict.items()
        ):
            assert detail[5] == full[4].to_header(), (detail, full)
    if expect is not None:
        assert expect in (kind, (kind, detail)), (kind, detail, asked, error)
    return kind, detail, asked


def python_read():
    """What the Python reference answers, or `None` where it raises or answers anything but
    three exact ints in range (the event's failed read: nothing else is taken as an ID)."""
    try:
        answer = reference()
    except CALLABLE_ERRORS:
        return None
    if (
        type(answer) is not tuple
        or len(answer) != 3
        or any(type(item) is not int for item in answer)
    ):
        return None
    trace_id, span_id, flags = answer
    if not (0 <= trace_id < 2**128 and 0 <= span_id < 2**64 and 0 <= flags < 2**32):
        return None  # no form in the record
    return answer


def span_level(reason):
    """A defer the current span itself causes: read through Python, as a class not proved is."""
    return isinstance(reason, str) and reason.startswith(
        ("span", "id-", "trace-id", "flags", "remote")
    )


def same_through_an_output():
    """`ask` returns the callable's answer where the native read is proven; for a span class not
    proved, or a span that differs from its proved class, the callable's answer through one
    Python call (`None` where it fails); and no trace context (`None`) everywhere else, with no
    Python call."""
    kind, detail = native._context_native_read(reference)
    answer = ask()
    if kind == "class" or (kind == "defer" and span_level(detail)):
        assert answer == python_read(), answer
        return answer
    if kind != "value":
        assert answer is None, answer
        return None
    assert answer == reference()
    return answer


@pytest.fixture(autouse=True)
def armed():
    native._context_native_forget()
    EQ_CALLS.clear()
    assert arm()
    assert both("value")[2] == ZERO
    yield


class current:
    """Makes `span` the current span, as `trace.use_span` does."""

    def __init__(self, span: object) -> None:
        self.span = span

    def __enter__(self) -> object:
        self.token = context.attach(context.set_value(KEY, self.span))
        return self.span

    def __exit__(self, *_: object) -> None:
        context.detach(self.token)


class attached:
    def __init__(self, value: object) -> None:
        self.value = value

    def __enter__(self) -> None:
        self.token = context._RUNTIME_CONTEXT._current_context.set(self.value)

    def __exit__(self, *_: object) -> None:
        context._RUNTIME_CONTEXT._current_context.reset(self.token)


def parent(trace_id=TRACE_ID, span_id=SPAN_ID, remote=False, flags=None, state=None):
    return SpanContext(
        trace_id, span_id, remote, TraceFlags(1) if flags is None else flags, state
    )


# --- States the native read decides ------------------------------------------------------------


def test_no_span_and_the_invalid_span():
    assert both("value")[1] == (0, 0, 0, False, span_module.DEFAULT_TRACE_STATE, "")
    with current(trace.INVALID_SPAN):
        both("value")
    with current(None):
        assert both("value")[2] == ZERO
    with attached(context.Context()):
        assert both("value")[2] == ZERO


@pytest.mark.parametrize(
    "made",
    [
        parent(),
        parent(flags=TraceFlags(0)),
        parent(flags=TraceFlags(3)),
        parent(flags=TraceFlags(255)),
        parent(flags=1),
        parent(flags=0),
        parent(remote=True),
        parent(remote=True, flags=TraceFlags(0)),
        parent(trace_id=2**128 - 1, span_id=2**64 - 1),
        parent(trace_id=1, span_id=1),
        parent(trace_id=2**64, span_id=2**63),
        parent(trace_id=0, span_id=5),
        parent(trace_id=5, span_id=0),
        parent(state=TraceState([("vendor", "bench")])),
        parent(state=TraceState([("a", "1"), ("b@c", "x=y"), ("z", "9")])),
        parent(remote=True, state=TraceState([("vendor", "bench")])),
    ],
    ids=repr,
)
def test_a_non_recording_span(made):
    with current(NonRecordingSpan(made)):
        _, detail, asked = both("value")
    assert asked == (made.trace_id, made.span_id, int(made.trace_flags))
    assert detail[3] is made.is_remote and detail[4] is made.trace_state
    both("value")


def test_a_recording_sdk_span_nested_spans_and_a_remote_parent():
    assert type(TRACER.start_span("probe")) is sdk._Span
    with TRACER.start_as_current_span("outer") as outer:
        _, detail, asked = both("value")
        assert asked[:2] == (outer.context.trace_id, outer.context.span_id)
        assert asked[2] & 1 and detail[3] is False
        with TRACER.start_as_current_span("inner") as inner:
            assert both("value")[2][1] == inner.context.span_id
            assert same_through_an_output()[1] == inner.context.span_id
        assert both("value")[2][1] == outer.context.span_id
    assert both("value")[2] == ZERO
    remote = parent(remote=True, state=TraceState([("vendor", "bench")]))
    with current(NonRecordingSpan(remote)):
        assert both("value")[1][3] is True
        with TRACER.start_as_current_span("child") as child:
            _, detail, asked = both("value")
            assert asked[0] == TRACE_ID and asked[1] == child.context.span_id
            assert detail[3] is False and detail[5] == "vendor=bench"


def test_sampled_and_unsampled():
    with TRACER.start_as_current_span("sampled"):
        assert both("value")[2][2] & 1
    with UNSAMPLED.start_as_current_span("unsampled") as span:
        assert type(span) is NonRecordingSpan
        asked = both("value")[2]
        assert asked[2] & 1 == 0 and asked[0] != 0
    unsampled = NonRecordingSpan(parent(flags=TraceFlags(0)))
    with current(unsampled), TRACER.start_as_current_span("child-of-unsampled"):
        assert both("value")[2][2] & 1 == 0


def test_threads_and_tasks_have_their_own_context():
    seen = {}

    def worker(name, made):
        seen[name + "-before"] = both("value")[2]
        with current(NonRecordingSpan(made)):
            seen[name] = both("value")[2]
            with TRACER.start_as_current_span("in-thread") as span:
                seen[name + "-sdk"] = (both("value")[2][1], span.context.span_id)

    with current(NonRecordingSpan(parent())):
        threads = [
            threading.Thread(target=worker, args=(str(n), parent(span_id=n + 1)))
            for n in range(4)
        ]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(10)
        assert both("value")[2][1] == SPAN_ID
    for n in range(4):
        assert seen[f"{n}-before"] == ZERO  # a new thread starts with an empty context
        assert seen[str(n)][1] == n + 1
        assert seen[f"{n}-sdk"][0] == seen[f"{n}-sdk"][1]

    async def task(n):
        with current(NonRecordingSpan(parent(span_id=100 + n))):
            await asyncio.sleep(0)
            first = both("value")[2][1]
            with TRACER.start_as_current_span("in-task") as span:
                await asyncio.sleep(0)
                assert both("value")[2][1] == span.context.span_id
            await asyncio.sleep(0)
            return first, both("value")[2][1]

    async def main():
        with current(NonRecordingSpan(parent(span_id=7))):
            results = await asyncio.gather(*(task(n) for n in range(5)))
            return results, both("value")[2][1]

    results, after = asyncio.run(main())
    assert results == [(100 + n, 100 + n) for n in range(5)] and after == 7


def test_a_context_with_other_entries():
    entries = {f"key-{n}": n for n in range(20)}
    entries[KEY] = NonRecordingSpan(parent())
    with attached(context.Context(entries)):
        assert both("value")[2][1] == SPAN_ID
    copy = "".join(list(KEY))
    assert copy == KEY and copy is not KEY
    with attached(context.Context({None: 1, 3: 2, copy: NonRecordingSpan(parent())})):
        assert both("value")[2][1] == SPAN_ID


def test_a_subclass_of_the_sdk_span_is_proved_when_first_met():
    class Subclass(sdk._Span):
        pass

    span = Subclass("s", parent(span_id=77))
    with current(span):
        assert both("class")[1] is Subclass
        assert Subclass not in native._context_native_stats()["classes"]
        # The event meeting the class first is read through its own `get_span_context()` (one
        # Python call); the tick proves the class.
        assert ask() == reference()
        assert Subclass in native._context_native_stats()["classes"]
        assert both("value")[2][1] == 77
        before = native._context_native_stats()["native_answers"]
        assert ask() == reference()
        assert native._context_native_stats()["native_answers"] == before + 1


def test_a_materialized_instance_dict_and_a_replaced_context():
    span = TRACER.start_span("s")
    assert isinstance(vars(span), dict)  # the instance now keeps a real dict
    with current(span):
        assert both("value")[2][1] == span.context.span_id
        span._context = parent(span_id=9)
        assert both("value")[2][1] == 9

    def store(target, value):
        target._context = value

    warm = NonRecordingSpan(parent())
    for _ in range(200):  # let the interpreter specialize the store first
        store(warm, warm._context)
    other = NonRecordingSpan(parent())
    with current(other):
        store(other, parent(span_id=11))
        assert both("value")[2][1] == 11


def test_trace_state_is_the_same_object_and_renders_like_to_header():
    state = TraceState([("a", "1"), ("b", "2")])
    with current(NonRecordingSpan(parent(state=state))):
        detail = both("value")[1]
        assert detail[4] is state and detail[5] == "a=1,b=2" == state.to_header()

    class Other(TraceState):
        pass

    other = Other([("a", "1")])
    with current(NonRecordingSpan(parent(state=other))):
        detail = both("value")[1]
        assert (
            detail[4] is other and detail[5] is None
        )  # not rendered, still the same object
    odd = TraceState([("a", "1")])
    odd._dict[3] = "x"
    with current(NonRecordingSpan(parent(state=odd))):
        detail = both("value")[1]
        assert detail[4] is odd and detail[5] is None


# --- States the read cannot prove (sent without trace context, counted) ---------------------


class IntLike(int):
    def __int__(self):
        return 1


EQ_CALLS: list[object] = []


class KeyLike(str):
    __hash__ = str.__hash__

    def __eq__(self, other):
        EQ_CALLS.append(other)
        return str.__eq__(self, other)


@pytest.mark.parametrize(
    ("made", "reason"),
    [
        (lambda: parent(trace_id=2**128), "trace-id-range"),
        (lambda: parent(trace_id=-1), "trace-id-range"),
        (lambda: parent(span_id=2**64), "span-id-range"),
        (lambda: parent(span_id=-1), "span-id-range"),
        (lambda: parent(flags=2**32), "flags-range"),
        (lambda: parent(flags=-1), "flags-range"),
        (lambda: parent(flags=True), "flags-type"),
        (lambda: parent(flags=IntLike(7)), "flags-type"),
        (lambda: parent(trace_id=IntLike(7)), "id-type"),
        (lambda: parent(span_id=True), "id-type"),
        (lambda: tuple.__new__(SpanContext, (1, 2, False)), "span-context-size"),
        (lambda: (1, 2, False, TraceFlags(1), None, True), "span-context-type"),
        (lambda: None, "span-context-type"),
    ],
)
def test_a_span_context_python_must_read(made, reason):
    with current(NonRecordingSpan(made())):
        both(("defer", reason))
        same_through_an_output()
    both("value")


def test_a_remote_flag_that_is_not_a_bool_defers_only_the_full_read():
    with current(NonRecordingSpan(parent(remote=1))):
        both(("defer", "remote-type"))
        before = native._context_native_stats()["native_answers"]
        assert ask() == reference() == (TRACE_ID, SPAN_ID, 1)
        # The output reads three fields, as the callable does, and never looks at the flag.
        assert native._context_native_stats()["native_answers"] == before + 1


def test_a_subclass_of_span_context_is_left_to_python():
    class Other(SpanContext):
        @property
        def trace_id(self):
            return 5

    with current(NonRecordingSpan(Other(1, 2, False))):
        assert both(("defer", "span-context-type"))[2] == (5, 2, 0)


def test_a_span_class_with_a_property_for_its_context_is_never_read_natively():
    calls = []

    class Guarded(NonRecordingSpan):
        @property
        def _context(self):
            calls.append(1)
            return parent(span_id=31)

        @_context.setter
        def _context(self, value):
            pass

    with current(Guarded(parent())):
        for _ in range(3):
            assert native._context_native_read(reference)[0] == "class"
            assert calls == []  # the getter is host code: the native read never runs it
            answer = (
                ask()
            )  # never read natively: read through the class's own method, once
            assert calls  # which runs the getter, as Python's read does
            calls.clear()
            assert answer == python_read()
            calls.clear()
    assert Guarded not in native._context_native_stats()["classes"]
    assert native._context_native_stats()["candidates"].count(Guarded) == 1
    both("value")


def refused_classes():
    made = parent(span_id=41)

    class Overrides(NonRecordingSpan):
        def get_span_context(self):
            return made

    class Hooked(NonRecordingSpan):
        def __getattr__(self, name):
            raise AttributeError(name)

    class Intercepts(NonRecordingSpan):
        def __getattribute__(self, name):
            return object.__getattribute__(self, name)

    class Slotted(trace.Span):
        __slots__ = ("_context",)

        def __init__(self, value):
            self._context = value

        def get_span_context(self):
            return self._context

        end = is_recording = set_attributes = set_attribute = add_event = None
        add_link = update_name = set_status = record_exception = None

    class Meta(abc.ABCMeta):
        pass

    class OddMeta(NonRecordingSpan, metaclass=Meta):
        pass

    class Lies(NonRecordingSpan):
        @property
        def __class__(self):
            return NonRecordingSpan

    return [Overrides, Hooked, Intercepts, Slotted, OddMeta, Lies]


@pytest.mark.parametrize("index", range(6))
def test_a_span_class_that_is_not_a_plain_stored_context_is_refused(index):
    cls = refused_classes()[index]
    with current(cls(parent(span_id=43))):
        assert both("class")[1] is cls
        assert ask() == python_read()
        assert (
            both("class")[1] is cls
        )  # offered once, refused, and read through its own method from then on
    assert cls not in native._context_native_stats()["classes"]


def test_a_foreign_object_and_a_registered_foreign_class():
    class Foreign:
        def __init__(self):
            self._context = parent(span_id=51)

        def get_span_context(self):
            return self._context

    with current(Foreign()):
        # Not a `Span`: Python falls back to the invalid span, and the read through Python does
        # too. The class is never offered to the prover, so it takes none of the class places.
        assert both(("class", None))[2] == ZERO
        assert ask() == ZERO
        assert both(("class", None))[2] == ZERO

    class Registered:
        def get_span_context(self):
            return parent(span_id=52)

    trace.Span.register(Registered)
    with current(Registered()):
        # A virtual subclass (or a proxy forwarding `__class__`):
        # `isinstance` says `Span`, so Python reads its context, and so does the event.
        assert both(("class", None))[2] == (TRACE_ID, 52, 1)
        assert ask() == (TRACE_ID, 52, 1)
    with current(object()):
        assert both(("class", None))[2] == ZERO
    with current(5):
        assert both(("class", None))[2] == ZERO and ask() == ZERO
    assert native._context_native_stats()["candidates"] == []
    both("value")


def test_an_instance_that_shadows_the_method_or_loses_its_context():
    span = NonRecordingSpan(parent())
    with current(span):
        span.get_span_context = lambda: parent(span_id=61)
        assert both(("defer", "span-method"))[2][1] == 61
        del span.get_span_context
        both("value")
        del span._context
        both(("defer", "span-context-missing"))
        assert ask() is None  # read through Python, whose own read fails here
        vars(span)[KeyLike("_context")] = parent(span_id=62)
        # Storing the key can itself call its `__eq__`: CPython 3.13 keeps the deleted `_context`
        # in the materialized dict's shared keys and compares the new key with it. Only what the
        # native read calls counts here.
        EQ_CALLS.clear()
        assert native._context_native_read(reference)[0] == "defer"
        assert (
            EQ_CALLS == []
        )  # the key's `__eq__` would be host code inside the native read
        assert reference()[1] == 62 and EQ_CALLS
        # A span that differs from its proved class is read through Python, as Python reads it.
        assert ask() == reference()
    both("value")


def test_an_instance_whose_class_is_swapped():
    class Other(NonRecordingSpan):
        def get_span_context(self):
            return parent(span_id=71)

    span = NonRecordingSpan(parent())
    with current(span):
        both("value")
        span.__class__ = Other
        assert both("class")[2][1] == 71
        span.__class__ = NonRecordingSpan
        both("value")


def test_a_large_context_and_odd_contexts_are_left_to_python():
    entries = {f"key-{n}": n for n in range(40)}
    entries[KEY] = NonRecordingSpan(parent())
    with attached(context.Context(entries)):
        assert both(("defer", "context"))[2][1] == SPAN_ID
    with attached({KEY: NonRecordingSpan(parent())}):
        assert both(("defer", "context"))[2][1] == SPAN_ID
    with attached(context.Context({KeyLike("k"): 1, KEY: NonRecordingSpan(parent())})):
        both(("defer", "context"))
    assert EQ_CALLS == []

    class Other(context.Context):
        def get(self, key, default=None):
            return NonRecordingSpan(parent(span_id=81))

    with attached(Other()):
        assert both(("defer", "context"))[2][1] == 81
    shadowed = context.Context({KEY: NonRecordingSpan(parent())})
    shadowed.get = lambda key: NonRecordingSpan(parent(span_id=82))
    with attached(shadowed):
        assert both(("defer", "context"))[2][1] == 82
    runtime = context._RUNTIME_CONTEXT
    original = runtime._current_context
    try:
        runtime._current_context = contextvars.ContextVar("no-default")
        both("defer")
    finally:
        runtime._current_context = original
    both("value")


def test_objects_that_are_not_spans_never_take_a_class_place():
    """A mock or stray value under the span key: Python's `get_current_span` answers
    `INVALID_SPAN` for it (no trace context), and the event's read through Python does too. It
    is never offered to the prover, so real span classes keep their places."""
    strays = [type(f"Stray{n}", (), {}) for n in range(12)]
    for cls in strays:
        with current(cls()):
            assert ask() == reference() and reference()[:2] == (0, 0)
    assert native._context_native_stats()["candidates"] == []
    late = type("Late", (NonRecordingSpan,), {})
    with current(late(parent(span_id=7))):
        assert (
            ask() == reference()
        )  # met first: read through Python; the tick proves it
        assert ask() == reference() and reference()[1] == 7


class Proxy:
    """Forwards `__class__`, as `wrapt.ObjectProxy` does: `isinstance`
    sees the wrapped span's class, but its own type is not a `Span`."""

    def __init__(self, wrapped, fail=None):
        self.__wrapped__ = wrapped
        self.fail = fail

    @property
    def __class__(self):
        return type(self.__wrapped__)

    def get_span_context(self):
        if self.fail is not None:
            raise self.fail
        return self.__wrapped__.get_span_context()


def test_a_wrapper_span_is_read_through_its_own_method_once_per_event():
    """A span the native read cannot prove (a proxy, a wrapper class) is read through its own
    `get_span_context()`, one Python call per event, as OpenTelemetry's log correlation does.
    It takes no class place, so real span classes keep theirs."""
    before = native._context_native_stats()["python_reads"]
    with current(Proxy(NonRecordingSpan(parent(span_id=81)))):
        assert both(("class", None))[2] == (TRACE_ID, 81, 1)
        assert ask() == ask() == (TRACE_ID, 81, 1)
    stats = native._context_native_stats()
    assert stats["python_reads"] == before + 2 and stats["candidates"] == []


def test_a_wrapper_span_whose_method_fails_sends_no_context_and_the_hosts_interrupt_goes_back():
    before = native._context_native_stats()["context_unproven"]
    with current(Proxy(NonRecordingSpan(parent()), fail=RuntimeError("wrapper fault"))):
        assert (
            ask() is None
        )  # sent without trace context, counted; nothing reaches the host
    assert native._context_native_stats()["context_unproven"] == before + 1
    interrupted = Proxy(NonRecordingSpan(parent()), fail=KeyboardInterrupt())
    with current(interrupted), pytest.raises(KeyboardInterrupt):
        assert ask() is None
        for _ in range(10_000):
            pass  # a signal handler's Ctrl-C: raised again on this, the main thread


class SoftTimeLimit(Exception):
    """A plain `Exception` a job runner's `SIGALRM` handler raises, as Celery's
    `SoftTimeLimitExceeded` is."""


class Task:
    def on_alarm(self, signum, frame):
        raise SoftTimeLimit("soft time limit")


def on_alarm(signum, frame):
    raise SoftTimeLimit("soft time limit")


class Alarmed(Proxy):
    """A wrapper whose `get_span_context()` is still running when the host's alarm fires."""

    def get_span_context(self):
        signal.setitimer(signal.ITIMER_REAL, 0.001)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            pass  # the handler runs here, inside the call, and raises
        raise AssertionError("the alarm never fired")


@pytest.mark.skipif(not hasattr(signal, "setitimer"), reason="no interval timers")
@pytest.mark.parametrize(
    "handler",
    [on_alarm, Task().on_alarm, functools.partial(on_alarm)],
    ids=["function", "bound method", "partial"],
)
def test_what_the_hosts_signal_handler_raises_inside_a_wrapper_read_goes_back_to_the_host(
    handler,
):
    """An `Exception` the host's own Python signal handler raised during the call (its frame is
    in the traceback) is the host's: raised again, the same object, on the main thread. A failure
    with no handler frame is still the read's own: sent without trace context and counted."""
    previous = signal.signal(signal.SIGALRM, handler)
    try:
        before = native._context_native_stats()["context_unproven"]
        with current(
            Proxy(NonRecordingSpan(parent()), fail=SoftTimeLimit("the wrapper's own"))
        ):
            assert ask() is None  # no handler frame: swallowed, counted
        assert native._context_native_stats()["context_unproven"] == before + 1
        with (
            current(Alarmed(NonRecordingSpan(parent()))),
            pytest.raises(SoftTimeLimit) as raised,
        ):
            assert ask() is None
            for _ in range(10_000):
                pass  # given back here, on the main thread
        assert str(raised.value) == "soft time limit"
        assert native._context_native_stats()["context_unproven"] == before + 2
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


def test_more_span_classes_than_the_bound_are_read_through_their_own_method():
    made = [type(f"Extra{n}", (NonRecordingSpan,), {}) for n in range(12)]
    for cls in made:
        with current(cls(parent())):
            # Met first: read through Python; the tick proves it if there is room.
            assert ask() == reference()
    stats = native._context_native_stats()
    assert stats["candidates"] == made[:8]
    assert [cls for cls in made if cls in stats["classes"]] == made[:8]
    for cls in made:
        with current(cls(parent(span_id=5))):
            assert both("value" if cls in made[:8] else "class")[2][1] == 5
            assert (
                ask() == reference()
            )  # natively for the first eight, through Python after


# --- Every link the proof names: a change ends the plan or defers ------------------------------


def swap(owner, name, value):
    """Sets `owner.name` and returns the undo."""
    missing = object()
    own = name not in ("__code__", "__defaults__", "__kwdefaults__")
    old = vars(owner).get(name, missing) if own else getattr(owner, name)
    setattr(owner, name, value)

    def undo():
        if old is missing:
            delattr(owner, name)
        else:
            setattr(owner, name, old)

    return undo


OTHER = parent(span_id=99)


def other_span(*_args, **_kwargs):
    return NonRecordingSpan(OTHER)


def other_context(*_args, **_kwargs):
    return OTHER


def false(*_args, **_kwargs):
    return False


def empty_context():
    return {}


REAL_INT = int
REAL_ISINSTANCE = isinstance
REAL_INSTANCECHECK = abc._abc_instancecheck
REAL_SUBCLASSCHECK = abc._abc_subclasscheck
REAL_META_CHECK = abc.ABCMeta.__instancecheck__


def same_int(*args):
    return REAL_INT(*args)


def same_isinstance(found, classes):
    return REAL_ISINSTANCE(found, classes)


def same_instancecheck(cls, instance):
    return REAL_INSTANCECHECK(cls, instance)


def same_subclasscheck(cls, subclass):
    return REAL_SUBCLASSCHECK(cls, subclass)


def same_meta_check(cls, instance):
    return REAL_META_CHECK(cls, instance)


EMPTY_MODULE = types.ModuleType("empty")
# The name `abc`'s own functions load, so a replacement body compiles the same global load.
_abc_instancecheck = abc._abc_instancecheck


def watched_swaps():
    """Changes a dict or type watcher reports: the plan ends before the change is visible."""
    return {
        "trace.get_current_span": lambda: swap(trace, "get_current_span", other_span),
        "the callable's trace module": lambda: swap(
            sys.modules[__name__], "trace", propagation
        ),
        "the callable's own int": lambda: swap(
            sys.modules[__name__], "int", lambda v: 9
        ),
        "builtins.int": lambda: swap(builtins, "int", same_int),
        "propagation.get_value": lambda: swap(propagation, "get_value", other_span),
        "propagation._SPAN_KEY": lambda: swap(propagation, "_SPAN_KEY", "another-key"),
        "propagation.Span": lambda: swap(propagation, "Span", int),
        "propagation.INVALID_SPAN": lambda: swap(
            propagation, "INVALID_SPAN", NonRecordingSpan(OTHER)
        ),
        "propagation's own isinstance": lambda: swap(propagation, "isinstance", false),
        "builtins.isinstance": lambda: swap(builtins, "isinstance", same_isinstance),
        "context.get_current": lambda: swap(
            context, "get_current", lambda: {KEY: NonRecordingSpan(OTHER)}
        ),
        "context._RUNTIME_CONTEXT": lambda: swap(
            context, "_RUNTIME_CONTEXT", type(context._RUNTIME_CONTEXT)()
        ),
        "abc._abc_instancecheck": lambda: swap(
            abc, "_abc_instancecheck", same_instancecheck
        ),
        "abc._abc_subclasscheck": lambda: swap(
            abc, "_abc_subclasscheck", same_subclasscheck
        ),
        "sdk typing": lambda: swap(sdk, "typing", EMPTY_MODULE),
        "sdk trace_api": lambda: swap(sdk, "trace_api", EMPTY_MODULE),
        "typing.cast": lambda: swap(typing, "cast", other_context),
        "trace_api.SpanContext": lambda: swap(trace, "SpanContext", tuple),
        "NonRecordingSpan.get_span_context": lambda: swap(
            NonRecordingSpan, "get_span_context", other_context
        ),
        "NonRecordingSpan._context": lambda: swap(
            NonRecordingSpan, "_context", property(other_context, lambda s, v: None)
        ),
        "NonRecordingSpan.__getattr__": lambda: swap(
            NonRecordingSpan, "__getattr__", other_context
        ),
        "sdk Span.get_span_context": lambda: swap(
            sdk.Span, "get_span_context", other_context
        ),
        "ReadableSpan._context": lambda: swap(
            sdk.ReadableSpan, "_context", property(other_context, lambda s, v: None)
        ),
        "Span.__subclasshook__": lambda: swap(
            trace.Span, "__subclasshook__", classmethod(false)
        ),
        "ABCMeta.__instancecheck__": lambda: swap(
            abc.ABCMeta, "__instancecheck__", same_meta_check
        ),
        "SpanContext.trace_id": lambda: swap(
            SpanContext, "trace_id", property(lambda self: 5)
        ),
        "SpanContext.span_id": lambda: swap(
            SpanContext, "span_id", property(lambda self: 5)
        ),
        "SpanContext.trace_flags": lambda: swap(
            SpanContext, "trace_flags", property(lambda self: 5)
        ),
        "SpanContext.__getitem__": lambda: swap(
            SpanContext, "__getitem__", lambda self, index: 5
        ),
        "TraceFlags.__int__": lambda: swap(TraceFlags, "__int__", lambda self: 5),
        "runtime context class": lambda: swap(
            type(context._RUNTIME_CONTEXT), "get_current", lambda self: {}
        ),
        "Context.get": lambda: swap(
            context.Context, "get", lambda self, key, default=None: None
        ),
        # Python reads each ID through the span context's lookup; the native read takes the
        # tuple's slots, so an override must never be proved.
        "SpanContext.__getattribute__": lambda: swap(
            SpanContext, "__getattribute__", lying_lookup
        ),
        "SpanContext.__getattr__": lambda: swap(
            SpanContext, "__getattr__", lambda self, name: 99
        ),
    }


def lying_lookup(self, name):
    return 99 if name == "trace_id" else tuple.__getattribute__(self, name)


@pytest.mark.parametrize("name", list(watched_swaps()))
def test_a_watched_change_ends_the_plan(name):
    sdk_span = TRACER.start_span("s")
    undo = watched_swaps()[name]()
    try:
        assert native._context_native_read(reference)[0] == "unarmed", name
        for span in (None, NonRecordingSpan(parent()), sdk_span):
            with current(span):
                kind, detail, asked = both()
                assert kind != "value" or detail[:3] == asked
                same_through_an_output()
    finally:
        undo()
    # A class refused while the link was different stays refused until a new plan is built.
    native._context_native_forget()
    assert arm()
    with current(sdk_span):
        both("value")
    both("value")


def code_of(function):
    return function.__code__


def retyped(function, constant, replacement):
    """`function`'s code with the int constant `constant` replaced by an equal one of another type."""
    code = function.__code__
    consts = tuple(
        replacement if type(c) is int and c == constant else c for c in code.co_consts
    )
    assert consts != code.co_consts or replacement == constant
    return code.replace(co_consts=consts)


def unwatched_swaps():
    """Changes no watcher reports: each is compared at every read."""
    properties = {
        name: vars(SpanContext)[name].fget for name in ("trace_id", "span_id")
    }
    return {
        "get_current_span code": lambda: swap(
            propagation.get_current_span, "__code__", code_of(lambda context=None: 5)
        ),
        "get_current_span defaults": lambda: swap(
            propagation.get_current_span,
            "__defaults__",
            ({KEY: NonRecordingSpan(OTHER)},),
        ),
        "get_value code": lambda: swap(
            context.get_value, "__code__", code_of(lambda key, context=None: None)
        ),
        "get_current code": lambda: swap(
            context.get_current, "__code__", code_of(empty_context)
        ),
        "runtime get_current code": lambda: swap(
            type(context._RUNTIME_CONTEXT).get_current,
            "__code__",
            code_of(lambda self: {}),
        ),
        "NonRecordingSpan.get_span_context code": lambda: swap(
            NonRecordingSpan.get_span_context,
            "__code__",
            code_of(lambda self: (self._context, 0)[0]),
        ),
        "sdk get_span_context code": lambda: swap(
            sdk.Span.get_span_context,
            "__code__",
            code_of(lambda self: (self._context, 0)[0]),
        ),
        "typing.cast code": lambda: swap(
            typing.cast, "__code__", code_of(lambda typ, val: (val, typ)[0])
        ),
        "trace_id getter code": lambda: swap(
            properties["trace_id"], "__code__", code_of(lambda self: 5)
        ),
        "span_id getter code": lambda: swap(
            properties["span_id"], "__code__", code_of(lambda self: 5)
        ),
        # Equal under `==`, but `self[0.0]` and `self[True]` are other code: Python raises or
        # reads another slot, so the proof compares constants with their types.
        "trace_id getter index 0.0": lambda: swap(
            properties["trace_id"], "__code__", retyped(properties["trace_id"], 0, 0.0)
        ),
        "span_id getter index True": lambda: swap(
            properties["span_id"], "__code__", retyped(properties["span_id"], 1, True)
        ),
        "ABCMeta.__instancecheck__ code": lambda: swap(
            abc.ABCMeta.__instancecheck__,
            "__code__",
            code_of(lambda cls, instance: _abc_instancecheck(cls, instance) or False),
        ),
        "the callable's code": lambda: swap(
            reference, "__code__", code_of(lambda: (1, 2, 3))
        ),
    }


@pytest.mark.parametrize("name", list(unwatched_swaps()))
def test_a_change_no_watcher_reports_is_seen_at_the_next_read(name):
    sdk_span = TRACER.start_span("s")
    undo = unwatched_swaps()[name]()
    try:
        for span in (None, NonRecordingSpan(parent()), sdk_span):
            with current(span):
                assert native._context_native_read(reference) == ("defer", "route"), (
                    name
                )
        with current(sdk_span):
            # The event is sent without context, and the tick proves again: without the broken
            # class when only a class-level link broke, or not at all when the route itself did.
            assert ask() is None
            if name in ("sdk get_span_context code", "typing.cast code"):
                assert both("class")[1] is type(sdk_span)
            else:
                assert native._context_native_read(reference) == ("defer", "route"), (
                    name
                )
    finally:
        undo()
    with current(sdk_span):
        # A class-level break dropped the SDK span class from the re-proof; once whole, the next
        # event that meets it gets the controller to prove it again.
        ask()
        both("value")  # the route is whole again, and no answer was ever remembered


@pytest.mark.parametrize(
    "mutate",
    [
        lambda d: d.__setitem__("get_value", other_span),
        lambda d: d.update(get_value=other_span),
        lambda d: d.__ior__({"get_value": other_span}),
        lambda d: d.pop("get_value"),
        lambda d: d.__delitem__("get_value"),
        lambda d: dict.__init__(d, get_value=other_span),
        lambda d: d.setdefault(KeyLike("a_new_key_that_is_not_exactly_a_str"), 1),
        lambda d: d.clear(),
    ],
    ids=["setitem", "update", "ior", "pop", "delitem", "init", "setdefault", "clear"],
)
def test_every_way_of_changing_a_watched_dict_is_reported(mutate):
    names = vars(propagation)
    saved = dict(names)
    try:
        mutate(names)
        assert native._context_native_read(reference)[0] == "unarmed"
    finally:
        names.clear()
        names.update(saved)
    assert arm()
    both("value")


def test_unrelated_changes_to_watched_namespaces_keep_the_plan():
    propagation.an_unrelated_name = 1
    del propagation.an_unrelated_name
    context.another_unrelated_name = 1
    del context.another_unrelated_name
    builtins.an_unrelated_builtin = 1
    del builtins.an_unrelated_builtin
    with current(NonRecordingSpan(parent())):
        both("value")


def test_a_module_or_runtime_context_whose_class_is_swapped_defers_before_any_lookup():
    calls = []

    class Lazy(types.ModuleType):
        @property
        def get_current_span(self):
            calls.append(1)
            return other_span

    trace.__class__ = Lazy
    try:
        assert native._context_native_read(reference) == ("defer", "route")
        assert calls == []  # the getter would be host code inside the native read
        # A fresh copy of the reference's code: 3.14 specializes `LOAD_ATTR_MODULE` for module
        # subclasses, and warmed code then skips the getter (CPython gh-156399, still in 3.14.10).
        cold = types.FunctionType(reference.__code__.replace(), reference.__globals__)
        assert cold() == (TRACE_ID, 99, 1) and calls
        assert ask() is None
    finally:
        trace.__class__ = types.ModuleType
    both("value")
    runtime = context._RUNTIME_CONTEXT
    variable = runtime._current_context
    calls.clear()

    class Counting(type(runtime)):
        @property
        def _current_context(self):
            calls.append(1)
            return variable

    plain = type(runtime)
    runtime.__class__ = Counting
    try:
        assert native._context_native_read(reference) == ("defer", "route")
        assert calls == []
        assert reference() == ZERO and calls
    finally:
        runtime.__class__ = plain
    both("value")


def test_a_change_made_while_the_first_proof_ran_is_caught_by_the_second():
    calls = []
    undo = []

    def prover(candidate, classes):
        plan = _context_proof.prove(candidate, classes)
        if not calls:  # after the first proof was taken, before any watcher exists
            undo.append(swap(propagation, "_SPAN_KEY", "another-key"))
        calls.append(1)
        return plan

    native._context_native_forget()
    try:
        assert native._context_native_arm(prover, reference) is False
        assert len(calls) == 2
        assert native._context_native_read(reference) == ("unarmed", None)
    finally:
        undo[0]()
    assert arm()
    both("value")


def test_a_proved_class_that_changes_is_proved_again_or_dropped():
    class Subclass(sdk._Span):
        pass

    span = Subclass("s", parent(span_id=77))
    with current(span):
        ask()
        both("value")
        Subclass.get_span_context = lambda self: OTHER
        assert native._context_native_read(reference)[0] == "unarmed"
        assert ask() is None
        assert both("class")[1] is Subclass  # armed again, without this class
        del Subclass.get_span_context
        assert (
            both("class")[1] is Subclass
        )  # listed already: not offered as a new class
        # Read through Python; meeting it again gets the tick to prove it, now that it is whole.
        assert ask() == reference()
        assert ask() == reference() == (TRACE_ID, 77, 1)


def links_already_different():
    return {**watched_swaps(), **unwatched_swaps()}


@pytest.mark.parametrize("name", list(links_already_different()))
def test_a_link_that_is_already_different_is_not_proved(name):
    undo = links_already_different()[name]()
    try:
        plan = _context_proof.prove(reference, [sdk._Span])
        # A class-level change drops that class; any other change refuses the whole plan.
        dropped = {
            "sdk typing": sdk._Span,
            "sdk trace_api": sdk._Span,
            "typing.cast": sdk._Span,
            "sdk Span.get_span_context": sdk._Span,
            "ReadableSpan._context": sdk._Span,
            "sdk get_span_context code": sdk._Span,
            "typing.cast code": sdk._Span,
        }
        still_a_route = {
            "the callable's trace module",
            "propagation._SPAN_KEY",
            "propagation.INVALID_SPAN",
            "context._RUNTIME_CONTEXT",
            "trace_api.SpanContext",
        }
        if name in dropped:
            assert plan is not None and dropped[name] not in plan[-2], name
        elif name in still_a_route:
            assert plan is not None, (
                name
            )  # another route of the same shape; proved afresh
        else:
            assert plan is None, name
    finally:
        undo()
    assert arm()
    both("value")


def test_a_different_runtime_context_is_never_read_natively():
    class Local(type(context._RUNTIME_CONTEXT)):
        def get_current(self):
            return context.Context({KEY: NonRecordingSpan(parent(span_id=91))})

    undo = swap(context, "_RUNTIME_CONTEXT", Local())
    try:
        assert arm() is False
        assert both("unarmed")[2] == (TRACE_ID, 91, 1)
        assert ask() is None
    finally:
        undo()
    assert arm()
    both("value")


def test_only_the_reference_callable_or_the_sdks_method_is_proved():
    def custom():
        return (1, 2, 3)

    def near():
        span = trace.get_current_span().get_span_context()
        return span.trace_id, span.span_id, span.trace_flags

    for candidate in (custom, near, lambda: reference(), len):
        assert _context_proof.prove(candidate, []) is None
        assert native._context_native_read(candidate) == ("unarmed", None)
    both("value")


def test_a_forked_child_reads_its_own_state():
    script = textwrap.dedent(
        """
        import os, sys
        from struct_sdk_native import _native as native, _context_proof
        from opentelemetry import context, trace
        def reference():
            span = trace.get_current_span().get_span_context()
            return span.trace_id, span.span_id, int(span.trace_flags)
        def read(): return native._context_native_read(reference)
        assert native._context_native_arm(_context_proof.prove, reference)
        span = trace.NonRecordingSpan(trace.SpanContext(5, 6, False, trace.TraceFlags(1)))
        token = context.attach(trace.set_span_in_context(span))
        pid = os.fork()
        if pid == 0:
            ok = read()[1][:3] == reference() == (5, 6, 1)
            context.detach(token)
            ok = ok and read()[1][:3] == reference() == (0, 0, 0)
            trace.get_current_span = lambda: span
            ok = ok and read()[0] == "unarmed"
            os._exit(0 if ok else 1)
        assert os.waitpid(pid, 0)[1] == 0
        assert read()[1][:3] == (5, 6, 1)  # the child's change is its own
        print("ok")
        """
    )
    done = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    assert done.returncode == 0 and done.stdout.strip() == "ok", done.stderr[-2000:]


def test_no_python_frame_runs_during_a_native_read():
    frames = []

    def profile(frame, event, arg):
        frames.append((event, frame.f_code.co_name))

    with TRACER.start_as_current_span("s"):
        sys.setprofile(profile)
        try:
            read = native._context_native_read(reference)
        finally:
            sys.setprofile(None)
    assert read[0] == "value"
    # Only the C call into the test function itself is reported: no Python frame, no other C call.
    assert [f for f in frames if f[0] in ("call", "return")] == []


@pytest.mark.parametrize("when", ["first proof", "re-proof"])
def test_a_metaclass_that_hides_a_classs_own_method_cannot_get_it_proved(when):
    """`ABCMeta.__getattribute__` patched to answer a subclass's `__mro__` and `__dict__` with
    `NonRecordingSpan`'s would hide the subclass's own `get_span_context()`. The proof reads the
    class itself, so the subclass is never proved as a `NonRecordingSpan`: its events carry what
    its own method returns, never the context it stores."""

    class Hidden(NonRecordingSpan):
        def get_span_context(self):
            return parent(trace_id=5, span_id=99)

    def lookup(cls, name):
        if cls is Hidden and name in ("__mro__", "__dict__"):
            return type.__getattribute__(NonRecordingSpan, name)
        return type.__getattribute__(cls, name)

    span = Hidden(parent(trace_id=5, span_id=22))
    abc.ABCMeta.__getattribute__ = lookup
    try:
        assert Hidden.__mro__ == NonRecordingSpan.__mro__  # what the metaclass answers
        if when == "first proof":
            native._context_native_forget()
            arm()
        with current(span):
            for _ in range(3):  # met, offered to the proof, then read again
                got = ask()
                assert got is None or got[1] == 99, got
                kind, detail = native._context_native_read(reference)
                assert kind != "value" or detail[1] == 99, (kind, detail)
    finally:
        del abc.ABCMeta.__getattribute__
    native._context_native_forget()
    assert arm()


class CallsTheHandler(Proxy):
    """A wrapper whose `get_span_context()` calls `on_alarm` itself, with no signal: its frame
    is in the traceback whether or not it is installed."""

    def get_span_context(self):
        on_alarm(signal.SIGALRM, None)


@pytest.mark.skipif(not hasattr(signal, "setitimer"), reason="no interval timers")
def test_a_handler_installed_or_removed_after_a_failure_counts_as_it_is_then():
    """The installed handlers are read at each failed call, never remembered: a function seen in
    a failure while it was no handler is the host's once installed, and one seen as a handler is
    the read's own again once removed."""
    previous = signal.signal(signal.SIGALRM, signal.SIG_DFL)
    before = native._context_native_stats()["context_unproven"]
    try:
        with current(CallsTheHandler(NonRecordingSpan(parent()))):
            assert ask() is None  # not installed: the read's own failure, swallowed
        signal.signal(signal.SIGALRM, on_alarm)
        with (
            current(CallsTheHandler(NonRecordingSpan(parent()))),
            pytest.raises(SoftTimeLimit),
        ):
            assert ask() is None
            for _ in range(10_000):
                pass  # the same function, installed since: the host's, given back here
        signal.signal(signal.SIGALRM, signal.SIG_DFL)
        with current(CallsTheHandler(NonRecordingSpan(parent()))):
            assert ask() is None  # removed since: the read's own again
            for _ in range(10_000):
                pass  # nothing is given back
        assert native._context_native_stats()["context_unproven"] == before + 3
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


def test_a_route_dict_holding_a_key_that_compares_by_its_own_eq_is_not_proved():
    """A key with a proved name's hash and its own `__eq__` in a namespace the context proof
    watches could later answer that lookup differently with no write the watcher sees: no plan is
    proved through it; without it, the same route proves."""

    class Shadow:
        def __hash__(self):
            return hash("get_current_span")

        def __eq__(self, other):
            return False

    names = vars(propagation)
    names[Shadow()] = None  # a write: the standing plan ends
    try:
        native._context_native_forget()
        assert _context_proof.prove(reference, [sdk._Span]) is not None  # the Python side accepts
        assert not arm()
        assert native._context_native_read(reference)[0] != "value"
    finally:
        for key in [key for key in names if type(key) is Shadow]:
            del names[key]
    native._context_native_forget()
    assert arm()
    both("value")


class TimeLimitExceeded(BaseException):
    """A job runner's time limit, injected into a worker thread (dramatiq's is a `BaseException`
    that is not an `Exception`)."""


def test_the_hosts_baseexception_on_a_worker_thread_goes_back_on_that_thread():
    """A `BaseException` that is not an `Exception`, raised inside a read on a worker thread (a
    time limit a job runner injects there), is the host's: given back on that thread, the same
    object, and counted as an event without context; the main thread sees nothing."""
    limit, seen = TimeLimitExceeded("time limit"), []
    before = native._context_native_stats()["context_unproven"]

    def worker():
        with current(Proxy(NonRecordingSpan(parent()), fail=limit)):
            try:
                ask()
                seen.append("nothing")
            except TimeLimitExceeded as raised:
                seen.append(raised)

    thread = threading.Thread(target=worker)
    thread.start()
    thread.join(10)
    assert not thread.is_alive() and seen == [limit]
    assert native._context_native_stats()["context_unproven"] == before + 1
    for _ in range(10_000):
        pass  # nothing reaches the main thread


class CallableHandler:
    """A signal handler installed as an instance of a class with `__call__`."""

    def __call__(self, signum, frame):
        raise SoftTimeLimit("soft time limit")


class CatchesAndReplaces(Proxy):
    """A wrapper whose own code catches the handler's exception and raises another from it."""

    def get_span_context(self):
        try:
            on_alarm(signal.SIGALRM, None)
        except SoftTimeLimit as limit:
            raise RuntimeError("the wrapper's own") from limit


class CallsTheCallableHandler(Proxy):
    def get_span_context(self):
        HANDLER(signal.SIGALRM, None)


HANDLER = CallableHandler()


@pytest.mark.skipif(not hasattr(signal, "setitimer"), reason="no interval timers")
@pytest.mark.parametrize("case", ["callable instance", "raised from"])
def test_a_handlers_exception_is_found_through_a_callable_instance_or_a_chained_raise(case):
    """A handler installed as a callable instance (its class's `__call__`), and a handler's
    exception the call catches and raises another from (`raise X from e`), are both recognised:
    the handler's own exception goes back to the host, the same object."""
    handler = HANDLER if case == "callable instance" else on_alarm
    wrapper = CallsTheCallableHandler if case == "callable instance" else CatchesAndReplaces
    previous = signal.signal(signal.SIGALRM, handler)
    try:
        with current(wrapper(NonRecordingSpan(parent()))), pytest.raises(SoftTimeLimit) as raised:
            ask()
        assert str(raised.value) == "soft time limit"
    finally:
        signal.signal(signal.SIGALRM, previous)


def test_a_failure_while_the_host_handles_its_own_interrupt_does_not_raise_it_again():
    """Read while the host is handling its own `KeyboardInterrupt` (in its `except` block), a
    wrapper's own failure has that interrupt as its `__context__`: the walk stops there, so the
    failure is the read's own, swallowed and counted, and the handled interrupt is not raised
    again."""
    before = native._context_native_stats()["context_unproven"]
    try:
        raise KeyboardInterrupt("the host's, handled")
    except KeyboardInterrupt:
        with current(Proxy(NonRecordingSpan(parent()), fail=RuntimeError("the wrapper's own"))):
            assert ask() is None
    assert native._context_native_stats()["context_unproven"] == before + 1


class Planted:
    """Stands in for a module entry the registry scan can't read without running Python (a lazy
    module): records every attribute read, which would load (run) it."""

    def __init__(self):
        object.__setattr__(self, "reads", [])

    def __getattribute__(self, name):
        if name == "reads":
            return object.__getattribute__(self, name)
        self.reads.append(name)
        raise AttributeError(name)


@pytest.mark.skipif(not hasattr(signal, "setitimer"), reason="no interval timers")
def test_with_functools_unreadable_only_a_partial_handler_goes_unrecognised():
    """With `_functools` an entry the scan can't read, a `functools.partial` handler can't be
    unwrapped: its exception is the read's own, contained and counted, and nothing on the entry
    is touched. A function handler is still recognised, and once the module is back the partial
    is again."""
    partial = functools.partial(on_alarm)
    previous = signal.signal(signal.SIGALRM, partial)
    real, planted = sys.modules["_functools"], Planted()
    before = native._context_native_stats()["context_unproven"]
    try:
        sys.modules["_functools"] = planted
        with current(CallsTheHandler(NonRecordingSpan(parent()))):
            assert ask() is None  # the read's own: swallowed, counted
        native.hand_back_kept()  # nothing was kept for the host
        signal.signal(signal.SIGALRM, on_alarm)
        with current(CallsTheHandler(NonRecordingSpan(parent()))), pytest.raises(SoftTimeLimit):
            ask()  # a function handler needs no `_functools`: the host's, given back
        assert planted.reads == []

        sys.modules["_functools"] = real
        signal.signal(signal.SIGALRM, partial)
        with current(CallsTheHandler(NonRecordingSpan(parent()))), pytest.raises(SoftTimeLimit):
            ask()  # the module is back: the partial's exception is the host's again
        assert native._context_native_stats()["context_unproven"] == before + 3
    finally:
        sys.modules["_functools"] = real
        signal.signal(signal.SIGALRM, previous)


@pytest.mark.skipif(not hasattr(signal, "setitimer"), reason="no interval timers")
def test_with_no_main_thread_record_threading_decides_where_a_handlers_exception_goes():
    """With no main-thread record from the pending call, a handler's exception goes back only
    where `threading` says this is the main thread. `threading` not loaded: no other thread was
    started through it, so it goes back. An entry the scan can't read: dropped, never raised
    later, nothing on the entry touched. The real module back: it goes back again."""
    previous = signal.signal(signal.SIGALRM, on_alarm)
    real, planted = sys.modules["threading"], Planted()
    native._host_interrupt_forget_main_thread(True)
    try:
        del sys.modules["threading"]
        with current(CallsTheHandler(NonRecordingSpan(parent()))), pytest.raises(SoftTimeLimit):
            ask()
        assert "threading" not in sys.modules  # nothing imported it again meanwhile

        sys.modules["threading"] = planted
        with current(CallsTheHandler(NonRecordingSpan(parent()))):
            assert ask() is None  # kept for the host, then dropped: not provably the main thread
        native.hand_back_kept()
        with current(Proxy(NonRecordingSpan(parent()))):
            ask()  # a later read raises nothing: the dropped exception is gone
        assert planted.reads == []

        sys.modules["threading"] = real
        with current(Proxy(NonRecordingSpan(parent()))):
            ask()  # recovered: still nothing stale is raised
        with current(CallsTheHandler(NonRecordingSpan(parent()))), pytest.raises(SoftTimeLimit):
            ask()
    finally:
        sys.modules["threading"] = real
        native._host_interrupt_forget_main_thread(False)
        signal.signal(signal.SIGALRM, previous)
