"""Real SIL -> native hooks -> native Observation spans and real OTel context, across suspension.

Coroutines, generators, async generators and `contextlib` context managers. Run with CPython
3.12 and the built native module. No services or credentials.

Observation spans are native records. Each "matches a span written by hand"
test runs the Observation with its span set current in OpenTelemetry's context too, as when
Struct is the only tracer, and compares the parent and child relations of every span, the
application's and the Observation's, by their IDs, with the same function wrapped by hand in
`start_as_current_span`.
"""

import asyncio
import contextvars
from contextlib import asynccontextmanager, contextmanager
import gc
import inspect
import logging
import os
import subprocess
import sys
import types
from pathlib import Path
from threading import Thread

import pytest
from opentelemetry import trace
from struct_sdk_native import sil

from .test_observation_outputs import pipeline as pipeline

if not sil.compiler_status().available or sys.version_info[:2] not in ((3, 12), (3, 13), (3, 14)):
    if os.environ.get("STRUCT_OBSERVATIONS_REQUIRE_NATIVE"):
        raise RuntimeError("acceptance requires the release CPython 3.12, 3.13 or 3.14 native module")
    pytest.skip("requires CPython 3.12, 3.13 or 3.14 native hooks", allow_module_level=True)

from ._native_spans import Native  # noqa: E402 - needs the native module
from .test_observation_compact_events import start as start  # noqa: E402,F401 - fixture

# CPython 3.12.3, 3.12.4 and 3.13.0 to 3.13.11 close or collect a generator suspended outside any
# `try` with no return or unwind event. The lifecycle retires it on the next drain, so its span ends `stopped`.
SILENT_CLOSE = sys.version_info[:3] in ((3, 12, 3), (3, 12, 4)) or (
    (3, 13, 0) <= sys.version_info[:3] < (3, 13, 12)
)
OURS = ("observed", "helper")


class Seen(str):
    """The span current at one step: its name, or "" for a span with none (an Observation span
    in OpenTelemetry's context), with its ID, so `resolve` can name it once its record arrives.
    Compares as its name, so a test can wait for a named span while it runs."""

    span_id = 0


def mark(span):
    context = span.get_span_context()
    if not context.is_valid:
        return None
    seen = Seen(getattr(span, "name", "") or "")
    seen.span_id = context.span_id
    return seen


SOURCE = '''
import asyncio
from contextlib import asynccontextmanager, contextmanager


def current():
    return MARK(TRACE.get_current_span())


class Pause:
    """Suspends once without an event loop, so a test can drive the coroutine by hand."""

    def __await__(self):
        yield "paused"


async def manual(value, log):
    log.append(("manual", "first", current()))
    await Pause()
    with TRACER.start_as_current_span("customer.db"):
        await Pause()
        log.append(("manual", "inside", current()))
    log.append(("manual", "after", current()))
    return value


async def leaf(log, name, gate=None):
    """An awaited child that records the span it sees at every step, cancellation included."""
    log.append((name, "start", current()))
    try:
        if gate is None:
            await asyncio.sleep(0.01)
        else:
            await gate.wait()
    except BaseException as error:
        log.append((name, type(error).__name__, current()))
        raise
    log.append((name, "end", current()))


async def fetch(value, log, gate=None):
    await leaf(log, "outer")
    with TRACER.start_as_current_span("customer.db"):
        await leaf(log, "inner", gate)
    log.append(("fetch", "done", current()))
    return value


async def quick(value):
    return value


async def nest(value, log, gate=None):
    """Awaits itself: each level is its own invocation, nested under the one above."""
    if value:
        return await nest(value - 1, log, gate) + 1
    await leaf(log, "deep", gate)
    return 0


def items(value, log):
    for index in range(value):
        log.append(("items", index, current()))
        yield index
    return value


def relay(value, log):
    log.append(("relay", "start", current()))
    result = yield from items(value, log)
    log.append(("relay", "end", current()))
    return result


def spanning(value, log):
    """Keeps the application's own span open across its first yield."""
    with TRACER.start_as_current_span("customer"):
        log.append(("spanning", 0, current()))
        yield 0
    for index in range(1, value):
        log.append(("spanning", index, current()))
        yield index


def closing(value, log):
    """An inner generator whose cleanup opens the application's own span."""
    try:
        for index in range(value):
            yield index
    finally:
        with TRACER.start_as_current_span("inner.cleanup"):
            log.append(("closing", "cleanup", current()))


def outer(value, log):
    return (yield from closing(value, log))


async def stream(value, log):
    for index in range(value):
        await asyncio.sleep(0)
        log.append(("stream", index, current()))
        yield index


@asynccontextmanager
async def session(value, log):
    await asyncio.sleep(0)
    log.append(("session", "setup", current()))
    try:
        yield value
    finally:
        await asyncio.sleep(0)
        log.append(("session", "cleanup", current()))


@contextmanager
def scope(value, log):
    log.append(("scope", "setup", current()))
    try:
        yield value
    finally:
        log.append(("scope", "cleanup", current()))


@contextmanager
def twice(value, log):
    """A generator `contextlib` rejects: it yields again instead of finishing."""
    try:
        yield value
        log.append(("twice", "again", current()))
        yield value
    finally:
        log.append(("twice", "closed", current()))


@contextmanager
def twice_by_hand(value, log):
    """`twice` with the span written inside it, where it sees the close as the Observation does."""
    with TRACER.start_as_current_span("observed"):
        try:
            yield value
            log.append(("twice", "again", current()))
            yield value
        finally:
            log.append(("twice", "closed", current()))


def open_scope(value, manager):
    """Enters a scope and returns with it open, as a wrapping `__enter__` does."""
    return manager.__enter__()


def close_scope(value, manager):
    return manager.__exit__(None, None, None)


async def pipeline_step(value, log):
    """Every delegation form in one coroutine: await, async with, async for, comprehension."""
    total = 0
    async with session(value, log) as opened:
        async for item in stream(opened, log):
            total += item
            log.append(("step", item, current()))
    extra = [item async for item in stream(2, log)]
    return total + len(extra)
'''


@pytest.fixture
def app(pipeline):
    mod = types.ModuleType("_observation_suspension_app")
    mod.TRACE = trace
    mod.MARK = mark
    mod.TRACER = pipeline.traces.get_tracer("customer")
    exec(compile(SOURCE, "/app/suspension_sample.py", "exec"), mod.__dict__)  # noqa: S102
    sys.modules[mod.__name__] = mod
    yield mod
    del sys.modules[mod.__name__]


def source(app, symbol, *, span=True, parent="current", name="observed"):
    definition = {
        "target": {"module": app.__name__, "symbol": symbol},
        "start": {
            "at": {"event": "enter"},
            "capture": {"initial": {"read": "args['value']", "type": "int"}},
        },
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": "return"},
                "capture": {
                    "saved": {"read": "start['initial']", "type": "int"},
                    "duration": {"read": "duration_ns", "type": "int"},
                },
                "emit": {
                    "event": {
                        "name": "returned",
                        "attributes": {
                            "initial": {"field": "saved"},
                            "duration": {"field": "duration"},
                        },
                    },
                },
            },
            {
                "at": {"event": "unwind"},
                "capture": {"error": {"read": "exception.type", "type": "string"}},
                "emit": {
                    "event": {
                        "name": "exception",
                        "attributes": {"exception.type": {"field": "error"}},
                    },
                },
            },
        ],
    }
    if span:
        definition["emit"] = {
            "span": {"name": name, "kind": "internal", "parent": parent}
        }
        definition["on"][0]["emit"]["span_update"] = {
            "target": "observation",
            "attributes": {"initial": {"field": "saved"}},
        }
        definition["on"][1]["emit"]["span_update"] = {
            "target": "observation",
            "attributes": {"error.type": {"field": "error"}},
        }
    return definition


def names(pipeline, spans=()):
    """Every span's name by its ID: the application's, and the Observation spans' records."""
    found = {s.context.span_id: s.name for s in pipeline.spans.get_finished_spans()}
    found.update({int(s["span_id"], 16): s["name"] for s in spans})
    return found


def resolve(value, known):
    """``value`` with every `Seen` named."""
    if isinstance(value, Seen):
        return str(value) if value else known.get(value.span_id, "?")
    if isinstance(value, tuple):
        return tuple(resolve(item, known) for item in value)
    if isinstance(value, list):
        return [resolve(item, known) for item in value]
    if isinstance(value, dict):
        return {key: resolve(item, known) for key, item in value.items()}
    return value


def shape(pipeline, spans=()):
    """Every finished span as (name, parent's name), whoever created it."""
    known = names(pipeline, spans)
    found = [
        (s.name, known.get(s.parent.span_id) if s.parent else None)
        for s in pipeline.spans.get_finished_spans()
    ]
    found += [
        (s["name"], known.get(int(s["parent_span_id"], 16)) if s["parent_span_id"] else None)
        for s in spans
    ]
    return sorted(found)


def control(pipeline, run, *args):
    """The oracle's result, named, and its shape; then forgets its spans."""
    result = run(*args)
    found = resolve(result, names(pipeline)), shape(pipeline)
    pipeline.spans.clear()
    return found


def ours(control_shape):
    return sum(name in OURS for name, _ in control_shape)


@pytest.fixture
def harness(app, pipeline, start, caplog):
    """A real SDK whose Observation spans are also OpenTelemetry's current span, checked for
    leaks and host log noise at exit."""
    yield from _harness(app, pipeline, start, caplog, set_current=True)


@pytest.fixture
def harness_beside(app, pipeline, start, caplog):
    """The same SDK beside another tracer, as production runs it whenever ddtrace is enabled:
    Observation spans never enter OpenTelemetry's context."""
    yield from _harness(app, pipeline, start, caplog, set_current=False)


def _harness(app, pipeline, start, caplog, *, set_current):
    caplog.set_level(logging.DEBUG)
    # The application's spans here are OpenTelemetry's: under ddtrace-run too
    # (`test_suspension_suite_under_ddtrace_run`), they are the trace source.
    native = Native(start(trace_source="opentelemetry"), set_current=set_current)

    def observe(result, count):
        """``result`` named, and the shape, once ``count`` Observation spans arrived."""
        spans = native.spans(count)
        return resolve(result, names(pipeline, spans)), shape(pipeline, spans)

    state = types.SimpleNamespace(
        native=native,
        runtime=native.lifecycle,
        install=lambda symbol, **kwargs: native.install(source(app, symbol, **kwargs))[0],
        observe=observe,
        observed=lambda count=1: [s for s in native.spans(count) if s["name"] == "observed"],
        named=lambda name: [
            s for s in pipeline.spans.get_finished_spans() if s.name == name
        ],
        events=native.events,
    )
    yield state
    assert native.lifecycle.drain()["entries"] == 0
    assert native.lifecycle.faults == 0
    stats = native.session.stats()
    assert stats["spans_open"] == 0 and stats["open_invocation_keys"] == 0, stats
    assert not [
        r
        for r in caplog.records
        if r.levelno >= logging.WARNING and r.name.startswith(("struct_sdk", "opentelemetry"))
    ], "instrumentation logged into the host"


def host(pipeline, name="request"):
    return pipeline.traces.get_tracer("host").start_as_current_span(name)


def by_hand(app, symbol, name="observed"):
    """The oracle: the same function with `start_as_current_span` written around its body."""
    function = getattr(app, symbol)
    wrapped = getattr(function, "__wrapped__", None)
    if inspect.iscoroutinefunction(function):

        async def twin(*args):
            with app.TRACER.start_as_current_span(name):
                return await function(*args)

    elif inspect.isasyncgenfunction(wrapped):
        # A context manager's body is its generator: the span is open across the one yield.

        @asynccontextmanager
        async def twin(*args):
            with app.TRACER.start_as_current_span(name):
                async with function(*args) as value:
                    yield value

    elif inspect.isgeneratorfunction(wrapped):

        @contextmanager
        def twin(*args):
            with app.TRACER.start_as_current_span(name):
                with function(*args) as value:
                    yield value

    elif not inspect.isgeneratorfunction(function):

        def twin(*args):
            with app.TRACER.start_as_current_span(name):
                return function(*args)

    else:

        def twin(*args):
            with app.TRACER.start_as_current_span(name):
                return (yield from function(*args))

    return twin


def hex_id(span):
    return "%016x" % span.get_span_context().span_id


async def interleaved(app, pipeline, call):
    logs = {1: [], 2: []}

    async def request(value):
        with host(pipeline, f"request-{value}") as parent:
            result = await call(value, logs[value])
            assert trace.get_current_span() is parent
            return result

    return await asyncio.gather(request(1), request(2)), logs


async def cancelled(app, pipeline, call):
    log, gate = [], asyncio.Event()
    with host(pipeline) as parent:
        task = asyncio.ensure_future(call(3, log, gate))
        while ("inner", "start", "customer.db") not in log:
            await asyncio.sleep(0)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert trace.get_current_span() is parent
    return None, log


async def eager(app, pipeline, call):
    asyncio.get_running_loop().set_task_factory(asyncio.eager_task_factory)
    log = []
    with host(pipeline) as parent:
        task = asyncio.ensure_future(call(4, log))
        # The first step already ran, inside the task's own Context.
        assert log and trace.get_current_span() is parent
        result = await task
        assert trace.get_current_span() is parent
    return result, log


COROUTINE_SCENARIOS = {
    "interleaved": (
        interleaved,
        [("customer.db", "observed"), ("observed", "request-1"), ("observed", "request-2")],
    ),
    "cancelled": (cancelled, [("customer.db", "observed"), ("observed", "request")]),
    "eager": (eager, [("customer.db", "observed"), ("observed", "request")]),
}


@pytest.mark.parametrize("scenario", sorted(COROUTINE_SCENARIOS))
def test_coroutine_span_matches_one_written_by_hand(app, pipeline, harness, scenario):
    run, expected = COROUTINE_SCENARIOS[scenario]
    expected_result, control_shape = control(
        pipeline, asyncio.run, run(app, pipeline, by_hand(app, "fetch"))
    )
    harness.install("fetch")
    result = asyncio.run(run(app, pipeline, app.fetch))
    assert harness.observe(result, ours(control_shape)) == (expected_result, control_shape)
    # And both are what they should be, not merely equal.
    assert set(expected) <= set(control_shape)
    if scenario == "cancelled":
        assert expected_result[1][-1] == ("inner", "CancelledError", "customer.db")
    assert trace.get_current_span() is trace.INVALID_SPAN


def hand_driven(app, pipeline, call):
    """Stepped with `send`, with no task: the span stays current between steps."""
    log = []
    tracer = pipeline.traces.get_tracer("host")
    coroutine = call(7, log)
    try:
        while True:
            coroutine.send(None)
            with tracer.start_as_current_span("between"):
                pass
    except StopIteration as done:
        return done.value, log


def test_hand_driven_coroutine_matches_a_span_written_by_hand(app, pipeline, harness):
    expected, control_shape = control(
        pipeline, contextvars.copy_context().run, hand_driven, app, pipeline, by_hand(app, "manual")
    )
    harness.install("manual")
    result = contextvars.copy_context().run(hand_driven, app, pipeline, app.manual)
    assert harness.observe(result, ours(control_shape)) == (expected, control_shape)
    # A span the driver opens between steps nests under the held span, as with plain OTel.
    assert ("between", "observed") in control_shape
    assert [entry[2] for entry in expected[1]] == ["observed", "customer.db", "observed"]


def test_coroutine_finished_in_another_context_ends_once_and_logs_nothing(
    app, pipeline, harness
):
    harness.install("manual")
    coroutine = app.manual(7, [])
    first, second = contextvars.copy_context(), contextvars.copy_context()
    assert first.run(coroutine.send, None) == "paused"
    assert second.run(coroutine.send, None) == "paused"
    with pytest.raises(StopIteration):
        second.run(coroutine.send, None)
    # The set was in the first Context, so the reset is skipped, quietly, and counted. A
    # hand-written span logs "Failed to detach context" here.
    [observed] = harness.observed()
    assert observed["completion"] == "ended"
    assert harness.native.session.stats()["span_context_reset_failed"] == 2
    assert trace.get_current_span() is trace.INVALID_SPAN


def consumed(app, pipeline, call):
    log, seen = [], []
    with host(pipeline) as parent:
        for item in call(3, log):
            with pipeline.traces.get_tracer("host").start_as_current_span("consume"):
                seen.append(item)
        assert trace.get_current_span() is parent
    return seen, log


def broken_out(app, pipeline, call):
    log, seen = [], []
    with host(pipeline) as parent:
        for item in call(3, log):
            seen.append(item)
            break
        # `break` dropped the generator: CPython closed the inner one first.
        gc.collect()
        assert trace.get_current_span() is parent
    return seen, log


def thrown_into(app, pipeline, call):
    log = []
    with host(pipeline) as parent:
        generator = call(3, log)
        seen = [next(generator)]
        with pytest.raises(KeyError):
            generator.throw(KeyError("thrown"))
        assert trace.get_current_span() is parent
    return seen, log


@pytest.mark.parametrize("scenario", [consumed, broken_out, thrown_into])
def test_generator_with_yield_from_matches_a_span_written_by_hand(
    app, pipeline, harness, scenario
):
    expected, control_shape = control(pipeline, scenario, app, pipeline, by_hand(app, "outer"))
    harness.install("outer")
    result = scenario(app, pipeline, app.outer)
    assert harness.observe(result, ours(control_shape)) == (expected, control_shape)
    # The inner generator's cleanup ran under the span, whichever way it was reached.
    assert ("inner.cleanup", "observed") in control_shape
    assert expected[1] == [("closing", "cleanup", "inner.cleanup")]
    if scenario is consumed:
        # Held like a hand-written span: the consumer's spans nest under it.
        assert ("consume", "observed") in control_shape


def with_body(app, pipeline, call):
    log = []
    with host(pipeline) as parent:
        with call(3, log) as value:
            log.append(("body", value, app.current()))
            with pipeline.traces.get_tracer("host").start_as_current_span("body"):
                pass
        assert trace.get_current_span() is parent
    return value, log


def raising_body(app, pipeline, call):
    log, error = [], KeyError("body")
    with host(pipeline) as parent:
        with pytest.raises(KeyError) as caught:
            with call(3, log):
                log.append(("body", app.current()))
                raise error
        assert caught.value is error
        assert trace.get_current_span() is parent
    return None, log


def yields_twice(app, pipeline, call):
    log = []
    with host(pipeline) as parent:
        with pytest.raises(RuntimeError, match="generator didn't stop"):
            with call(3, log):
                log.append(("body", app.current()))
        # contextlib closed the generator, which ended the span and gave the context back.
        assert trace.get_current_span() is parent
    return None, log


@pytest.mark.parametrize(
    ("scenario", "symbol"),
    [(with_body, "scope"), (raising_body, "scope"), (yields_twice, "twice")],
)
def test_context_manager_matches_a_span_written_by_hand(
    app, pipeline, harness, scenario, symbol
):
    # Wrapping `twice` from outside would show its span contextlib's RuntimeError, not the close.
    twin = app.twice_by_hand if symbol == "twice" else by_hand(app, symbol)
    expected, control_shape = control(pipeline, scenario, app, pipeline, twin)
    harness.install(symbol)
    result = scenario(app, pipeline, getattr(app, symbol))
    assert harness.observe(result, ours(control_shape)) == (expected, control_shape)
    # Held across the yield: the `with` body runs inside the span, as do setup and cleanup.
    assert ("observed", "request") in control_shape
    assert {entry[-1] for entry in expected[1]} == {"observed"}
    if scenario is with_body:
        assert ("body", "observed") in control_shape
    [observed] = harness.observed()
    assert observed["attributes"].get("error.type") == (
        {raising_body: "KeyError", yields_twice: "GeneratorExit"}.get(scenario)
    )
    assert trace.get_current_span() is trace.INVALID_SPAN


async def async_with_body(app, pipeline, call, error=None):
    log = []
    with host(pipeline) as parent:
        try:
            async with call(6, log) as value:
                log.append(("body", value, app.current()))
                await asyncio.sleep(0)
                with pipeline.traces.get_tracer("host").start_as_current_span("body"):
                    await asyncio.sleep(0)
                if error is not None:
                    raise error
        except KeyError as caught:
            assert caught is error
        assert trace.get_current_span() is parent
    return value, log


@pytest.mark.parametrize("raises", [False, True])
def test_async_context_manager_matches_a_span_written_by_hand(
    app, pipeline, harness, raises
):
    error = KeyError("body") if raises else None
    expected, control_shape = control(
        pipeline, asyncio.run, async_with_body(app, pipeline, by_hand(app, "session"), error)
    )
    harness.install("session")
    result = asyncio.run(async_with_body(app, pipeline, app.session, error))
    assert harness.observe(result, ours(control_shape)) == (expected, control_shape)
    # The awaits in setup and cleanup, the yield and the body all ran inside the span.
    assert control_shape == [("body", "observed"), ("observed", "request"), ("request", None)]
    assert expected[1] == [
        ("session", "setup", "observed"),
        ("body", 6, "observed"),
        ("session", "cleanup", "observed"),
    ]
    [observed] = harness.observed()
    assert observed["attributes"].get("error.type") == ("KeyError" if raises else None)
    assert trace.get_current_span() is trace.INVALID_SPAN


def entered_by_a_function(app, pipeline, call, enter, leave):
    log = []
    with host(pipeline):
        manager = call(3, log)
        enter(0, manager)
        # The function's own span ended last, which put back what was current before it.
        log.append(("entered", app.current()))
        with pipeline.traces.get_tracer("host").start_as_current_span("body"):
            pass
        manager.__exit__(None, None, None)
        log.append(("exited", app.current()))
    log.append(("done", app.current()))
    return None, log


def exited_by_a_function(app, pipeline, call, enter, leave):
    log = []
    with host(pipeline):
        manager = call(3, log)
        manager.__enter__()
        log.append(("entered", app.current()))
        with pipeline.traces.get_tracer("host").start_as_current_span("body"):
            pass
        leave(0, manager)
        log.append(("exited", app.current()))
    log.append(("done", app.current()))
    return None, log


@pytest.mark.parametrize("scenario", [entered_by_a_function, exited_by_a_function])
def test_scope_entered_or_exited_inside_another_span_matches_spans_written_by_hand(
    app, pipeline, harness, scenario
):
    """Two spans whose attachments end out of order. Neither is repaired: both behave as OTel."""
    twins = [by_hand(app, "scope"), *(by_hand(app, s, "helper") for s in ("open_scope", "close_scope"))]
    expected, control_shape = control(pipeline, scenario, app, pipeline, *twins)
    harness.native.install(
        source(app, "scope"),
        *(source(app, symbol, name="helper") for symbol in ("open_scope", "close_scope")),
    )
    result = scenario(app, pipeline, app.scope, app.open_scope, app.close_scope)
    assert harness.observe(result, ours(control_shape)) == (expected, control_shape)
    states = dict(entry for entry in expected[1] if len(entry) == 2)
    if scenario is entered_by_a_function:
        assert ("observed", "helper") in control_shape and ("body", "request") in control_shape
        # Leaving the scope restores what was current when it was entered: the ended helper.
        assert states == {"entered": "request", "exited": "helper", "done": None}
    else:
        assert ("helper", "observed") in control_shape and ("body", "observed") in control_shape
        # The helper's span ended last and restores what it saw at its start: the ended scope.
        assert states == {"entered": "observed", "exited": "observed", "done": None}
    assert trace.get_current_span() is trace.INVALID_SPAN


def test_context_manager_exited_in_another_context_skips_the_detach_quietly(
    app, pipeline, harness
):
    errors = []
    handler = logging.Handler()
    handler.emit = lambda record: errors.append(record.getMessage())
    logger = logging.getLogger("opentelemetry.context")
    logger.addHandler(handler)
    logger.propagate = False

    def cross(call):
        """Enter in one Context, exit in another. Returns the detach errors logged."""
        del errors[:]
        log = []
        manager = call(1, log)
        entered = contextvars.copy_context()
        entered.run(manager.__enter__)
        assert entered.run(trace.get_current_span).get_span_context().is_valid
        contextvars.copy_context().run(manager.__exit__, None, None, None)
        return list(errors), log

    try:
        (control_errors, control_log), control_shape = control(pipeline, cross, by_hand(app, "scope"))
        harness.install("scope")
        logged, log = cross(app.scope)
    finally:
        logger.removeHandler(handler)
        logger.propagate = True
    # The span written by hand logs its failed detach. The Observation's reset is skipped and
    # counted, once for each variable.
    assert len(control_errors) == 1 and "detach" in control_errors[0]
    assert logged == []
    assert harness.observe(log, 1) == (control_log, control_shape)
    assert control_shape == [("observed", None)]
    assert harness.observed()[0]["completion"] == "ended"
    assert harness.native.session.stats()["span_context_reset_failed"] == 2
    assert trace.get_current_span() is trace.INVALID_SPAN


def test_context_manager_never_exited_and_collected(app, pipeline, harness):
    """Entered, dropped and collected while suspended at a yield outside any `try`."""
    exec(  # noqa: S102 - fixed synthetic host
        "@contextmanager\ndef bare(value, log):\n    yield value\n", app.__dict__
    )

    def abandoned(call):
        seen = []
        with host(pipeline):
            call(1, []).__enter__()
            gc.collect()
            seen.append(app.current())
        seen.append(app.current())
        return seen

    def run():
        expected = control(pipeline, abandoned, by_hand(app, "bare"))[0]
        harness.install("bare")
        seen = abandoned(app.bare)
        harness.runtime.drain()
        return expected, harness.observe(seen, 1)[0]

    # In a Context of its own: on the two silent releases the ended span stays set in it.
    expected, seen = contextvars.copy_context().run(run)
    assert expected == ["request", None]
    [observed] = harness.observed()
    if SILENT_CLOSE:
        # The accepted exception: CPython reported no close, so the ended span stays current
        # until the enclosing scope exits, and the span ends `stopped` at the next sweep.
        assert seen == ["observed", None]
        assert observed["completion"] == "stopped"
    else:
        assert seen == expected
        assert observed["attributes"]["error.type"] == "GeneratorExit"


def test_interleaved_tasks_keep_their_own_span_values_and_parents(
    app, pipeline, harness
):
    harness.install("fetch")
    logs = {1: [], 2: []}

    async def request(value):
        with host(pipeline, f"request-{value}") as parent:
            assert await app.fetch(value, logs[value]) == value
            assert trace.get_current_span() is parent
            return hex_id(parent)

    async def main():
        return await asyncio.gather(request(1), request(2))

    parents = asyncio.run(main())
    observed = sorted(harness.observed(2), key=lambda s: s["attributes"]["initial"])
    assert [s["attributes"]["initial"] for s in observed] == [1, 2]
    assert [s["parent_span_id"] for s in observed] == parents
    assert all(s["completion"] == "ended" for s in observed)
    database = harness.named("customer.db")
    assert sorted("%016x" % s.parent.span_id for s in database) == sorted(
        s["span_id"] for s in observed
    )
    # Two 10 ms waits each, interleaved: the span covers suspended time.
    assert all(s["duration_ns"] >= 15_000_000 for s in observed)
    known = names(pipeline, observed)
    for log in logs.values():
        assert resolve(log, known) == [
            ("outer", "start", "observed"),
            ("outer", "end", "observed"),
            ("inner", "start", "customer.db"),
            ("inner", "end", "customer.db"),
            ("fetch", "done", "observed"),
        ]
    assert harness.events() == ["returned", "returned"]


def test_cancellation_reaches_the_awaited_child_with_the_customer_span_current(
    app, pipeline, harness
):
    harness.install("fetch")
    log = []

    async def main():
        gate = asyncio.Event()
        with host(pipeline) as parent:
            task = asyncio.ensure_future(app.fetch(3, log, gate))
            while ("inner", "start", "customer.db") not in log:
                await asyncio.sleep(0)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            assert trace.get_current_span() is parent

    asyncio.run(main())
    # The child handled the cancellation before the observed frame resumed.
    assert log[-1] == ("inner", "CancelledError", "customer.db")
    [observed] = harness.observed()
    assert observed["attributes"]["error.type"] == "asyncio.exceptions.CancelledError"
    assert observed["completion"] == "ended"
    assert harness.events() == ["exception"]


def test_generator_span_covers_consumption_and_consumer_keeps_its_context(
    app, pipeline, harness
):
    harness.install("items")
    log = []
    with host(pipeline) as parent:
        seen = []
        for item in app.items(3, log):
            assert trace.get_current_span() is parent
            with pipeline.traces.get_tracer("host").start_as_current_span("consume"):
                seen.append(item)
        assert seen == [0, 1, 2]
        assert trace.get_current_span() is parent
    [observed] = harness.observed()
    assert observed["parent_span_id"] == hex_id(parent)
    assert {"%016x" % s.parent.span_id for s in harness.named("consume")} == {hex_id(parent)}
    assert [entry[2] for entry in resolve(log, names(pipeline, [observed]))] == ["observed"] * 3
    assert observed["attributes"]["initial"] == 3


@pytest.mark.parametrize("ending", ["close", "collected"])
def test_partly_consumed_generator_ends_its_span_once(app, pipeline, harness, ending):
    harness.install("items")
    with host(pipeline) as parent:
        generator = app.items(5, [])
        assert next(generator) == 0
        assert trace.get_current_span() is parent
        assert not harness.observed(0)
        if ending == "close":
            generator.close()
        else:
            del generator
            gc.collect()
        assert trace.get_current_span() is parent
    harness.runtime.drain()
    [observed] = harness.observed()
    if SILENT_CLOSE:
        assert observed["completion"] == "stopped"
    else:
        assert observed["attributes"]["error.type"] == "GeneratorExit"
        assert observed["completion"] == "ended"


def test_async_generator_closed_from_another_task(app, pipeline, harness):
    harness.install("stream")
    log = []

    async def main():
        with host(pipeline) as parent:
            generator = app.stream(5, log)
            assert await anext(generator) == 0
            assert trace.get_current_span() is parent
            await asyncio.ensure_future(generator.aclose())
            assert trace.get_current_span() is parent

    asyncio.run(main())
    [observed] = harness.observed()
    assert observed["attributes"]["error.type"] == "GeneratorExit"
    assert resolve(log, names(pipeline, [observed])) == [("stream", 0, "observed")]


def test_streaming_response_disconnect_ends_the_observed_stream_once(
    app, pipeline, harness
):
    """The serving model: a client goes away while a StreamingResponse is being sent."""
    fastapi = pytest.importorskip("fastapi")
    from fastapi.responses import StreamingResponse

    from .asgi_disconnect import stream_until_disconnect

    harness.native.install(source(app, "stream"), source(app, "fetch"))
    log = []
    api = fastapi.FastAPI()

    @api.get("/stream")
    async def endpoint():
        async def body():
            async for item in app.stream(10_000, log):
                yield f"{item}\n"
                # An observed coroutine awaited between chunks, where the disconnect lands.
                await app.fetch(item, log)

        return StreamingResponse(body(), media_type="text/plain")

    async def main():
        with host(pipeline) as parent:
            sent = await stream_until_disconnect(api, "/stream", 2)
            assert trace.get_current_span() is parent
            return sent

    assert asyncio.run(main()) >= 2
    gc.collect()
    harness.runtime.drain()
    observed = harness.observed(2)
    ended = {s["span_id"] for s in observed}
    # Every observed span ended exactly once, the interrupted ones through their unwind rule.
    assert len(ended) == len(observed) >= 2
    interrupted = [s for s in observed if "error.type" in s["attributes"]]
    assert interrupted, "the disconnect should have unwound at least one observed frame"
    assert trace.get_current_span() is trace.INVALID_SPAN


def test_streaming_response_disconnect_beside_another_tracer_leaves_its_context_alone(
    app, pipeline, harness_beside
):
    """The serving model with set-current off, as under ddtrace: the Observation spans end once,
    and neither OpenTelemetry's context nor Datadog's (when ddtrace is tracing) is left holding
    anything of Struct's."""
    fastapi = pytest.importorskip("fastapi")
    from fastapi.responses import StreamingResponse

    from .asgi_disconnect import stream_until_disconnect

    harness_beside.native.install(source(app, "stream"), source(app, "fetch"))
    log = []
    api = fastapi.FastAPI()

    @api.get("/stream")
    async def endpoint():
        async def body():
            async for item in app.stream(10_000, log):
                yield f"{item}\n"
                await app.fetch(item, log)

        return StreamingResponse(body(), media_type="text/plain")

    def datadog_current():
        ddtrace = sys.modules.get("ddtrace")
        tracer = getattr(sys.modules.get("ddtrace.trace"), "tracer", None) or getattr(
            ddtrace, "tracer", None
        )
        return tracer.current_span() if tracer is not None else None

    async def main():
        before = datadog_current()
        with host(pipeline) as parent:
            sent = await stream_until_disconnect(api, "/stream", 2)
            assert trace.get_current_span() is parent
        assert datadog_current() is before
        return sent

    assert asyncio.run(main()) >= 2
    gc.collect()
    harness_beside.runtime.drain()
    observed = harness_beside.observed(2)
    assert len({s["span_id"] for s in observed}) == len(observed) >= 2
    assert trace.get_current_span() is trace.INVALID_SPAN
    assert datadog_current() is None


def test_suspension_suite_under_ddtrace_run():
    """The same real-context checks with Datadog's own instrumentation loaded first."""
    pytest.importorskip("ddtrace")
    if "ddtrace.bootstrap.sitecustomize" in sys.modules:
        pytest.skip("already running under ddtrace-run")
    # With set-current on (parity with a hand-written span) and off, as production runs beside
    # ddtrace: the streaming disconnect, and an application span held across a yield.
    selection = (
        "interleaved or cancellation or streaming_response or generator_span_covers"
        " or nested_observed or written_by_hand or beside_another_tracer"
        " or application_span_across_a_yield"
    )
    result = subprocess.run(
        [
            sys.executable,
            "-m",
            "ddtrace.commands.ddtrace_run",
            sys.executable,
            "-m",
            "pytest",
            "-p",
            "no:cacheprovider",
            "-q",
            __file__,
            "-k",
            selection,
        ],
        env={
            **os.environ,
            "DD_TRACE_AGENT_URL": "http://127.0.0.1:9",
            "DD_REMOTE_CONFIGURATION_ENABLED": "false",
            "DD_INSTRUMENTATION_TELEMETRY_ENABLED": "false",
            "STRUCT_OBSERVATIONS_REQUIRE_NATIVE": "1",
        },
        cwd=Path(__file__).resolve().parents[1],
        capture_output=True,
        text=True,
        timeout=300,
        check=False,
    )
    assert result.returncode == 0, result.stdout[-4000:] + result.stderr[-2000:]
    assert " passed" in result.stdout and "failed" not in result.stdout


def test_async_with_and_async_for_inside_a_coroutine_see_its_span(app, pipeline, harness):
    async def run(log):
        with host(pipeline) as parent:
            result = await app.pipeline_step(3, log)
            assert trace.get_current_span() is parent
            return result

    control_log = []
    control_result = asyncio.run(run(control_log))
    control_log = resolve(control_log, names(pipeline))
    harness.install("pipeline_step")
    log = []
    assert asyncio.run(run(log)) == control_result == 5
    [observed] = harness.observed()
    log = resolve(log, names(pipeline, [observed]))
    assert [entry[:2] for entry in log] == [entry[:2] for entry in control_log]
    # Unobserved, everything ran under the request. Observed, under the span.
    assert {entry[2] for entry in control_log} == {"request"}
    assert {entry[2] for entry in log} == {"observed"}
    assert observed["attributes"]["initial"] == 3

    async def cancelled():
        with host(pipeline) as parent:
            task = asyncio.ensure_future(app.pipeline_step(50, []))
            for _ in range(6):
                await asyncio.sleep(0)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            assert trace.get_current_span() is parent

    asyncio.run(cancelled())
    assert len(harness.observed(2)) == 2


def leafmost(spans):
    """Span IDs that no other span in the list names as its parent."""
    parents = {s["parent_span_id"] for s in spans}
    return [s["span_id"] for s in spans if s["span_id"] not in parents]


def test_nested_observed_coroutines_chain_their_spans_and_unwind_together(
    app, pipeline, harness
):
    harness.install("nest")
    log = []

    async def main():
        with host(pipeline) as parent:
            assert await app.nest(2, log) == 2
            assert trace.get_current_span() is parent
            gate = asyncio.Event()
            task = asyncio.ensure_future(app.nest(12, log, gate))
            while log[-1][:2] != ("deep", "start") or len(log) < 3:
                await asyncio.sleep(0)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            assert trace.get_current_span() is parent
            return hex_id(parent)

    request = asyncio.run(main())
    spans = {s["span_id"]: s for s in harness.observed(16)}
    returned = sorted(
        (s for s in spans.values() if "error.type" not in s["attributes"]),
        key=lambda s: -s["attributes"]["initial"],
    )
    # Each level's span is the child of the level that awaited it.
    assert [s["attributes"]["initial"] for s in returned] == [2, 1, 0]
    assert [s["parent_span_id"] for s in returned] == [
        request,
        returned[0]["span_id"],
        returned[1]["span_id"],
    ]
    cancelled = [s for s in spans.values() if "error.type" in s["attributes"]]
    assert len(cancelled) == 13
    # One chain of thirteen under the request: every parent link is used exactly once.
    links = sorted(s["parent_span_id"] for s in cancelled)
    assert links == sorted({request} | {s["span_id"] for s in cancelled} - set(leafmost(cancelled)))
    assert [entry for entry in resolve(log, names(pipeline, spans.values())) if entry[0] == "deep"] == [
        ("deep", "start", "observed"),
        ("deep", "end", "observed"),
        ("deep", "start", "observed"),
        ("deep", "CancelledError", "observed"),
    ]


def test_stop_while_suspended_keeps_the_customer_context_until_exit(
    app, pipeline, harness
):
    artifact = harness.install("fetch")
    log = []

    async def main():
        gate = asyncio.Event()
        with host(pipeline) as parent:
            task = asyncio.ensure_future(app.fetch(8, log, gate))
            while ("inner", "start", "customer.db") not in log:
                await asyncio.sleep(0)
            assert harness.native.stop(artifact) == 1
            [stopped] = harness.observed()
            assert stopped["completion"] == "stopped"
            # Its context stays charged until the frame exits.
            assert harness.runtime.drain()["awaiting_cleanup"] == 1
            gate.set()
            assert await task == 8
            assert trace.get_current_span() is parent

    asyncio.run(main())
    # After the stop the application's own span is still current inside the function, and the
    # ended Observation span's context stays until the frame exits.
    [observed] = harness.observed()
    assert resolve(log[-2:], names(pipeline, [observed])) == [
        ("inner", "end", "customer.db"),
        ("fetch", "done", "observed"),
    ]
    assert not harness.events()


def test_generator_resumed_on_another_thread(app, pipeline, harness):
    harness.install("items")
    log = []
    generator = app.items(2, log)
    assert next(generator) == 0
    rest = []
    worker = Thread(target=lambda: rest.extend(generator))
    worker.start()
    worker.join(5)
    assert rest == [1]
    assert trace.get_current_span() is trace.INVALID_SPAN
    [observed] = harness.observed()
    assert observed["attributes"]["initial"] == 2
    assert [entry[2] for entry in resolve(log, names(pipeline, [observed]))] == ["observed", "observed"]


def test_pairs_without_a_span_need_no_code_change(app, pipeline, harness):
    original = app.fetch.__code__
    harness.install("fetch", span=False)
    assert app.fetch.__code__ is original
    log = []

    async def main():
        with host(pipeline) as parent:
            assert await app.fetch(12, log) == 12
            return parent

    parent = asyncio.run(main())
    assert not harness.observed(0)
    assert harness.events() == ["returned"]
    assert [entry[2] for entry in log] == ["request"] * 2 + ["customer.db"] * 2 + [
        "request"
    ]
    [record] = harness.native.logs()
    assert record["attributes"]["initial"] == ("int_value", 12)
    assert record["attributes"]["duration"][1] >= 15_000_000
    assert record["trace"][1].hex() == hex_id(parent)


def test_coroutine_created_before_installation_is_captured(app, pipeline, harness):
    older = app.fetch(1, [])
    original = app.fetch.__code__
    harness.install("fetch")
    assert app.fetch.__code__ is original

    async def main():
        with host(pipeline) as parent:
            assert await older == 1
            assert trace.get_current_span() is parent

    asyncio.run(main())
    [observed] = harness.observed()
    assert observed["attributes"]["initial"] == 1
    assert harness.events() == ["returned"]


@pytest.mark.parametrize("only_tracer", [True, False])
def test_an_application_span_across_a_yield(app, pipeline, start, only_tracer):
    """The application opens its own span inside a generator and holds it across a yield."""

    def consume(call, log):
        seen = []
        with host(pipeline) as parent:
            for item in call(3, log):
                seen.append((item, getattr(trace.get_current_span(), "name", None)))
            assert trace.get_current_span() is parent
        return seen

    # Unobserved, the application's span leaks into its consumer at the yield: its own doing.
    assert consume(app.spanning, []) == [(0, "customer"), (1, "request"), (2, "request")]
    pipeline.spans.clear()
    native = Native(start(trace_source="opentelemetry"), set_current=only_tracer)
    native.install(source(app, "spanning"))
    log = []
    seen = consume(app.spanning, log)
    [observed] = native.spans(1)
    known = names(pipeline, [observed])
    [customer] = [s for s in pipeline.spans.get_finished_spans() if s.name == "customer"]
    if only_tracer:
        # What was current inside is kept at the yield and set again at the resume; the
        # consumer gets its own context back.
        assert seen == [(0, "request"), (1, "request"), (2, "request")]
        assert resolve(log, known) == [("spanning", 0, "customer"), ("spanning", 1, "observed"),
                                       ("spanning", 2, "observed")]
        assert "%016x" % customer.parent.span_id == observed["span_id"]
    else:
        # Beside another tracer OpenTelemetry's context is not switched: the consumer sees what
        # it would without Struct.
        assert seen == [(0, "customer"), (1, "request"), (2, "request")]
        assert resolve(log, known) == [("spanning", 0, "customer"), ("spanning", 1, "request"),
                                       ("spanning", 2, "request")]
        assert customer.parent.span_id == next(
            s for s in pipeline.spans.get_finished_spans() if s.name == "request"
        ).context.span_id
    assert observed["parent_span_id"] == "%016x" % next(
        s for s in pipeline.spans.get_finished_spans() if s.name == "request"
    ).context.span_id
    assert native.settled()["span_context_reset_failed"] == 0
    assert trace.get_current_span() is trace.INVALID_SPAN


def test_generator_whose_span_never_started_switches_nothing(app, pipeline, harness):
    harness.install(
        "items",
        parent={
            "context": {
                "trace_id": "bad",
                "span_id": "2" * 16,
                "trace_flags": 1,
                "remote": True,
            }
        },
    )
    log = []
    with host(pipeline, "request-a"):
        generator = app.items(2, log)
        assert next(generator) == 0
    with host(pipeline, "request-b") as second:
        assert list(generator) == [1]
        assert trace.get_current_span() is second
    # No span was started, so there is no context of the Observation's to carry between
    # steps: each step runs in whatever its consumer has current.
    assert [entry[2] for entry in log] == ["request-a", "request-b"]
    assert not harness.observed(0)
    assert harness.native.session.stats()["span_refused_invalid_parent"] == 1
