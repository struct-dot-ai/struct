"""Compiled SIL -> real hooks on coroutines, generators, async generators and context managers.

These check native lifecycle outcomes. The SDK's ``test_observation_suspension_native.py``
checks the OTel context those outcomes drive.
"""

import asyncio
import contextlib
import dis
import functools
import gc
import json
import re
import subprocess
import sys
import time
import types
import weakref
from pathlib import Path

import pytest
from struct_sdk_native import plans, sil
from struct_sdk_native.lifecycle import Lifecycle, Observation
from struct_sdk_native.monitoring import Installation, PlannedBoundary

if not sil.compiler_status().available:
    pytest.skip("needs the compiled module", allow_module_level=True)

from struct_sdk_native._native import Discovery

# CPython 3.12.3, 3.12.4 and 3.13.0 to 3.13.11 close or collect a generator suspended outside any
# `try` with no return or unwind event. The lifecycle's sweep retires those on the next drain.
SILENT_CLOSE = sys.version_info[:3] in ((3, 12, 3), (3, 12, 4)) or (
    (3, 13, 0) <= sys.version_info[:3] < (3, 13, 12)
)

SOURCE = '''\
import asyncio
import contextlib
import functools
import types


class Steps:
    """An awaitable whose iterator has only ``__next__``: no send, throw or close."""

    def __init__(self, calls, count=2, result="done"):
        self.calls, self.left, self.result = calls, count, result

    def __await__(self):
        return self

    def __iter__(self):
        return self

    def __next__(self):
        self.calls.append("next")
        if not self.left:
            raise StopIteration(self.result)
        self.left -= 1
        return "paused"


async def wait(value, awaitable):
    try:
        result = await awaitable
    except LookupError as error:
        return ("caught", error)
    return (value, result)


async def fetch(value, request):
    try:
        body = await request.body()
    except ValueError:
        return "caught"
    return (value, body)


async def quick(value):
    return value


def items(value):
    for index in range(value):
        yield index
    return value


def relay(value, inner):
    result = yield from inner
    return (value, result)


def stubborn(value):
    while True:
        try:
            yield value
        except GeneratorExit:
            pass


async def stream(value):
    for index in range(value):
        await asyncio.sleep(0)
        yield index


@contextlib.contextmanager
def scope(value):
    yield value


@contextlib.asynccontextmanager
async def session(value):
    await asyncio.sleep(0)
    yield value
    await asyncio.sleep(0)


@contextlib.contextmanager
def twice(value):
    try:
        yield value
        yield value
    finally:
        pass


def lookalike(function):
    def helper(*args, **kwds):
        return contextlib._GeneratorContextManager(function, args, kwds)

    helper.__qualname__ = "contextmanager.<locals>.helper"
    helper.__code__ = helper.__code__.replace(co_qualname="contextmanager.<locals>.helper")
    return helper


@lookalike
def imitation(value):
    yield value


async def regroup(value, awaitable):
    """An `except*` handler that binds a name, followed by a later new local."""
    try:
        await awaitable
    except* KeyError as group:
        found = len(group.exceptions)
    else:
        found = "done"
    return (value, found)


@types.coroutine
def legacy(value):
    yield value


cached = functools.lru_cache(quick)
'''


@pytest.fixture
def app(tmp_path):
    path = tmp_path / "suspending.py"
    path.write_text(SOURCE)
    module = types.ModuleType("_struct_suspension_fixture")
    exec(compile(SOURCE, str(path), "exec", dont_inherit=True), module.__dict__)  # noqa: S102 — fixed synthetic host
    sys.modules[module.__name__] = module
    yield module
    del sys.modules[module.__name__]


def paired(app, symbol, *, span=True):
    source = {
        "target": {"module": app.__name__, "symbol": symbol},
        "start": {
            "at": {"event": "enter"},
            "capture": {"initial": {"read": "args['value']", "type": "int"}},
        },
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": event},
                "capture": {
                    "saved": {"read": "start['initial']", "type": "int"},
                    "elapsed": {"read": "duration_ns", "type": "int"},
                },
                "emit": {
                    "event": {
                        "name": "finished",
                        "attributes": {"saved": {"field": "saved"}},
                    }
                },
            }
            for event in ("return", "unwind")
        ],
    }
    if span:
        source["emit"] = {"span": {"name": "work", "kind": "internal", "parent": "current"}}
    return source


def point(app, symbol, event="enter"):
    return {
        "target": {"module": app.__name__, "symbol": symbol},
        "at": {"event": event},
        "capture": {"value": {"read": "args['value']", "type": "int"}},
        "emit": {"event": {"name": "seen", "attributes": {"value": {"field": "value"}}}},
    }


def select(source, name="work"):
    return Discovery().run([(name, True, [source])])[0]


def observation(source, name="work"):
    lowered = plans.lower(sil.compile_definition(json.dumps(source).encode()))
    assert lowered.reason is None, lowered.reason
    selected = select(source, name)
    assert selected.outcome == "selected", selected
    return Observation(
        name,
        "inc",
        0,
        name + "-member",
        name + "-def",
        lowered.plan,
        selected.target.code_generation,
    )


def activate(runtime, items, generation=1):
    prepared = runtime.prepare(items, generation=generation, publication_revision=generation)
    assert prepared is not None, runtime.reason
    assert runtime.activate(prepared), runtime.reason


@pytest.fixture
def engine():
    """A lifecycle whose records are kept as (completion, invocation, saved start value)."""
    records = []

    def consume(record):
        saved = None
        if record.capture is not None:
            # A name two rules share is reported under its rule's path.
            saved = {
                name.rsplit("/", 1)[-1]: value for name, value, _, _ in record.capture.fields
            }
        records.append((record.observation_id, record.completion, record.invocation_id, saved))

    runtime = Lifecycle(consume)
    state = types.SimpleNamespace(
        runtime=runtime,
        records=records,
        completions=lambda name="work": [r[1] for r in records if r[0] == name],
        install=lambda *sources: activate(
            runtime, [observation(s, f"work{i}" if i else "work") for i, s in enumerate(sources)]
        ),
    )
    try:
        yield state
        assert runtime.faults == 0
    finally:
        assert runtime.close()


def drive(coroutine):
    """Run a coroutine or generator by hand, returning what it yielded and its result."""
    yielded = []
    try:
        while True:
            yielded.append(coroutine.send(None))
    except StopIteration as done:
        return yielded, done.value


def test_opcode_numbers_match_this_interpreter():
    # The adapter compiles one version table, `native/src/cpython/v3NN.rs`, for this interpreter.
    table = (
        Path(__file__).resolve().parents[1]
        / "native"
        / "src"
        / "cpython"
        / f"v3{sys.version_info.minor}.rs"
    ).read_text()
    pinned = dict(re.findall(r"const OP_([A-Z_]+): u8 = (\d+);", table))
    assert {name: int(number) for name, number in pinned.items()} == {
        name: dis.opmap[name] for name in ("SEND", "YIELD_VALUE", "RESUME")
    }


@pytest.mark.parametrize("span", [False, True])
def test_creating_a_coroutine_is_not_execution_and_suspension_is_not_completion(
    app, engine, span
):
    engine.install(paired(app, "wait", span=span))
    calls = []
    coroutine = app.wait(7, app.Steps(calls))
    assert not engine.records
    assert coroutine.send(None) == "paused"
    assert engine.completions()[0] == "started"
    assert "complete" not in engine.completions()
    assert drive(coroutine) == (["paused"], (7, "done"))
    # A coroutine keeps its span's context across awaits: nothing is switched.
    assert engine.completions() == ["started", "complete"]
    assert engine.records[-1][3]["saved"] == 7
    assert engine.runtime.drain()["entries"] == 0


def test_pairs_without_a_span_and_points_leave_the_code_alone(app, engine):
    originals = (app.wait.__code__, app.items.__code__, app.stream.__code__)
    engine.install(
        paired(app, "wait", span=False),
        point(app, "items"),
        point(app, "stream", "return"),
        paired(app, "stream", span=False),
    )
    assert (app.wait.__code__, app.items.__code__, app.stream.__code__) == originals
    assert drive(app.wait(1, app.Steps([])))[1] == (1, "done")
    assert list(app.items(2)) == [0, 1]

    async def consume():
        return [item async for item in app.stream(2)]

    assert asyncio.run(consume()) == [0, 1]
    assert engine.completions("work") == ["started", "complete"]
    assert engine.completions("work1") == ["point"]
    assert engine.completions("work2") == ["point"]
    assert engine.completions("work3") == ["started", "complete"]


def test_span_pair_leaves_the_code_alone_and_old_frames_finish_after_retirement(app, engine):
    originals = (app.wait.__code__, app.relay.__code__, app.stream.__code__, app.regroup.__code__)
    engine.install(
        paired(app, "wait"), paired(app, "relay"), paired(app, "stream"), paired(app, "regroup")
    )
    assert (
        app.wait.__code__,
        app.relay.__code__,
        app.stream.__code__,
        app.regroup.__code__,
    ) == originals
    coroutine = app.wait(3, app.Steps([]))
    assert coroutine.send(None) == "paused"
    # The awaited object is the application's own, not a wrapper.
    assert type(coroutine.cr_await) is app.Steps
    activate(engine.runtime, [], 2)
    # The admitted invocation drains under its own definition.
    assert drive(coroutine)[1] == (3, "done")
    assert engine.completions()[-1] == "complete"
    engine.records.clear()
    assert drive(app.wait(4, app.Steps([])))[1] == (4, "done")
    assert not engine.records


def test_function_with_a_named_except_star_handler_is_captured(app, engine):
    engine.install(paired(app, "regroup"))
    assert drive(app.regroup(1, app.Steps([])))[1] == (1, "done")
    assert engine.completions() == ["started", "complete"]


def test_generator_invocation_ends_at_exhaustion_close_or_collection(app, engine):
    original = app.items.__code__
    engine.install(paired(app, "items"))
    assert app.items.__code__ is original  # plain yields need no inserted code
    assert list(app.items(2)) == [0, 1]
    # Item yields switch the Observation span's context natively; the consumer gets no record
    # for them.
    assert engine.completions() == ["started", "complete"]
    engine.records.clear()
    closed, dropped = app.items(5), app.items(6)
    assert (next(closed), next(dropped)) == (0, 0)
    assert "complete" not in engine.completions()
    closed.close()
    del dropped
    gc.collect()
    assert engine.runtime.drain()["entries"] == 0
    if SILENT_CLOSE:
        assert engine.completions().count("cleanup") == 2
        assert "complete" not in engine.completions()
    else:
        finished = [r for r in engine.records if r[1] == "complete"]
        assert sorted(r[3]["saved"] for r in finished) == [5, 6]


def test_generator_with_yield_from_keeps_its_context_across_yields(app, engine):
    control = [list(app.relay(1, iter([1, 2]))), drive(app.relay(2, app.items(2)))]
    engine.install(paired(app, "relay"))
    assert [list(app.relay(1, iter([1, 2]))), drive(app.relay(2, app.items(2)))] == control
    # A throw or close reaches the inner generator before this frame, so nothing is switched.
    assert engine.completions() == ["started", "complete"] * 2


def test_async_generator_sends_the_consumer_no_record_at_its_yields(app, engine):
    engine.install(paired(app, "stream"))

    async def consume():
        seen = []
        async for item in app.stream(2):
            seen.append((item, list(engine.completions())))
        return seen

    seen = asyncio.run(consume())
    # Item yields switch the span's context natively, with no consumer record; an await switches
    # nothing either way (the SDK's span tests cover which of them switch).
    assert seen == [(0, ["started"]), (1, ["started"])]
    assert engine.completions() == ["started", "complete"]


def test_a_generator_span_gets_yield_and_resume_hooks_and_the_tools_throw_hook(app, engine):
    """Native sets the masks: a span pair on an async generator, which gives its context back at
    item yields, gets PY_RESUME and PY_YIELD on its code and PY_THROW for the tool (it has no
    per-code mask). Removing the pair clears the code's mask; PY_THROW stays until removal."""
    events = sys.monitoring.events
    suspension = events.PY_RESUME | events.PY_YIELD
    engine.install(paired(app, "stream"))
    tool = engine.runtime._installation.tool_id
    code = app.stream.__code__
    assert sys.monitoring.get_local_events(tool, code) & suspension == suspension
    assert sys.monitoring.get_events(tool) & events.PY_THROW
    activate(engine.runtime, [], 2)
    assert sys.monitoring.get_local_events(tool, code) == 0
    assert sys.monitoring.get_events(tool) & events.PY_THROW


@pytest.mark.parametrize("symbol", ["scope", "session"])
def test_context_manager_keeps_its_context_across_the_with_body(app, engine, symbol):
    engine.install(paired(app, symbol))
    if symbol == "scope":
        with app.scope(4) as value:
            assert value == 4
            assert engine.completions() == ["started"]
    else:

        async def main():
            async with app.session(4) as value:
                assert value == 4
                # Neither the await in setup nor the yield into the body switched anything.
                assert engine.completions() == ["started"]

        asyncio.run(main())
    assert engine.completions() == ["started", "complete"]
    assert [r[3]["saved"] for r in engine.records if r[1] == "complete"] == [4]


def test_context_manager_body_that_raises_ends_the_pair_by_unwind(app, engine):
    engine.install(paired(app, "scope"))
    error = KeyError("body")
    with pytest.raises(KeyError) as caught, app.scope(4):
        raise error
    assert caught.value is error
    assert engine.completions() == ["started", "complete"]


def test_wrapped_generator_driven_directly_also_holds(app, engine):
    engine.install(paired(app, "scope"))
    # A span written inside the generator is held however it is driven.
    bare = app.scope.__wrapped__(4)
    assert next(bare) == 4
    assert engine.completions() == ["started"]
    assert list(bare) == []
    assert engine.completions() == ["started", "complete"]


def test_context_manager_that_yields_twice_holds_until_contextlib_closes_it(app, engine):
    engine.install(paired(app, "twice"))
    with pytest.raises(RuntimeError, match="generator didn't stop"), app.twice(1):
        assert engine.completions() == ["started"]
    # contextlib closed the generator: the second yield gave nothing back either.
    assert engine.completions() == ["started", "complete"]


@pytest.mark.parametrize("patch", ["descriptor", "code"])
def test_patched_context_manager_driver_is_refused(app, monkeypatch, patch):
    driver = contextlib._GeneratorContextManager
    assert select(paired(app, "scope")).outcome == "selected"
    if patch == "descriptor":
        monkeypatch.setattr(driver, "__exit__", functools.partialmethod(driver.__exit__))
    else:
        # The same function object and globals, running other code.
        def __exit__(self, typ, value, traceback):
            return False

        monkeypatch.setattr(driver.__exit__, "__code__", __exit__.__code__)
    selected = select(paired(app, "scope"))
    assert selected.outcome != "selected"
    report = selected.candidates[0]
    assert (report.state, report.code) == ("incompatible", "unsupported_capability")
    assert "can't be verified" in report.detail


def test_context_manager_rebound_to_its_generator_after_prepare_refuses_activation(app):
    runtime = Lifecycle(lambda record: None)
    try:
        item = observation(paired(app, "scope"))
        prepared = runtime.prepare([item], generation=1, publication_revision=1)
        assert prepared is not None
        # Same code generation, but now a plain generator: its yields hand out items.
        app.scope = app.scope.__wrapped__
        assert select(paired(app, "scope")).target.code_generation == item.code_generation
        assert not select(paired(app, "scope")).target.scope
        assert not runtime.activate(prepared)
        activate(runtime, [observation(paired(app, "scope"))], 2)
    finally:
        assert runtime.close()


def test_context_manager_is_verified_while_another_observation_rewrites_the_driver(app, engine):
    driver = {
        "target": {"module": "contextlib", "symbol": "_GeneratorContextManager.__enter__"},
        "at": {"event": "except", "handler": {"source": "StopIteration"}},
        "capture": {"type": {"read": "exception.type", "type": "string"}},
        "emit": {"event": {"name": "driver", "attributes": {"type": {"field": "type"}}}},
    }
    original = contextlib._GeneratorContextManager.__enter__.__code__
    activate(engine.runtime, [observation(paired(app, "scope")), observation(driver, "driver")])
    assert contextlib._GeneratorContextManager.__enter__.__code__ is not original
    # Prepared again while the driver's physical code is the rewrite.
    activate(
        engine.runtime,
        [observation(paired(app, "scope")), observation(driver, "driver")],
        2,
    )
    with app.scope(3):
        assert engine.completions() == ["started"]
    assert engine.completions() == ["started", "complete"]
    activate(engine.runtime, [], 3)
    assert contextlib._GeneratorContextManager.__enter__.__code__ is original


def test_cancelled_task_reaches_the_child_with_the_parents_context_still_held(app, engine):
    engine.install(paired(app, "wait"))
    order = []

    async def child():
        try:
            await asyncio.sleep(10)
        except asyncio.CancelledError:
            order.append(list(engine.completions()))
            raise

    async def main():
        task = asyncio.ensure_future(app.wait(1, child()))
        await asyncio.sleep(0)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task

    asyncio.run(main())
    assert order == [["started"]]
    assert engine.completions() == ["started", "complete"]


def test_abandoned_task_is_collected(app, engine):
    engine.install(paired(app, "wait"))
    loop = asyncio.new_event_loop()
    try:
        future = loop.create_future()
        task = loop.create_task(app.wait(1, future))
        loop.run_until_complete(asyncio.sleep(0))
        watched = weakref.ref(task.get_coro())
        task._log_destroy_pending = False
        del task, future
    finally:
        loop.close()
    gc.collect()
    assert watched() is None
    assert engine.completions()[-1] == "complete"
    assert engine.runtime.drain()["entries"] == 0


def test_objects_created_before_installation_are_captured_from_their_first_run(app, engine):
    older, plain, pending = app.wait(1, app.Steps([])), app.quick(2), app.items(3)
    engine.install(paired(app, "wait"), paired(app, "quick"), paired(app, "items"))
    assert drive(older)[1] == (1, "done")
    assert engine.completions("work") == ["started", "complete"]
    assert drive(plain)[1] == 2
    assert engine.completions("work1") == ["started", "complete"]
    assert list(pending) == [0, 1, 2]
    assert engine.completions("work2")[-1] == "complete"
    assert "refused_unprepared" not in engine.runtime.drain()


def test_coroutine_already_running_at_installation_gets_no_outcome(app, engine):
    running = app.wait(1, app.Steps([]))
    assert running.send(None) == "paused"
    engine.install(paired(app, "wait"))
    # Its start was never seen, so its end pairs with nothing.
    assert drive(running)[1] == (1, "done")
    assert not engine.records


def test_frame_restarting_under_a_stale_entry_closes_it_first(app, engine, monkeypatch):
    monkeypatch.setattr(sys, "unraisablehook", lambda _: None)
    engine.install(paired(app, "stubborn", span=False))
    # Garbage earlier tests left is freed now, not with the stale generator below: freed then, it
    # would put other allocator pools of its size ahead of the one holding the freed frame, and the
    # entry table (1,000 entries) could fill before a new generator reuses that address.
    gc.collect()
    ignored = app.stubborn(99)
    assert next(ignored) == 99
    # CPython frees a generator that ignores GeneratorExit without a return or unwind event.
    del ignored
    gc.collect()
    # No drain here: its sweep would retire the entry before a frame can reuse the address.
    stale = engine.records[0][2]
    # Frame objects are reused once freed. Keep new generators alive until one gets the address.
    alive = []
    for value in range(5000):
        alive.append(app.stubborn(value))
        next(alive[-1])
        if any(r[2] == stale and r[1] == "cleanup" for r in engine.records):
            break
    assert any(r[2] == stale and r[1] == "cleanup" for r in engine.records)
    assert engine.runtime.drain()["entries"] == len(alive)
    # No terminal ever reported the stale invocation's saved value as its own.
    assert not [r for r in engine.records if r[1] == "complete"]


def test_start_inside_suppressed_work_also_closes_a_stale_entry(app, engine, monkeypatch):
    from struct_sdk_native.lifecycle import suppress_capture

    monkeypatch.setattr(sys, "unraisablehook", lambda _: None)
    engine.install(paired(app, "stubborn", span=False))
    # As in the test above: garbage earlier tests left is freed now, not with the stale generator.
    # On 3.14 a generator and its frame object share an allocator size class (208 bytes), so
    # blocks freed with that garbage go to new generators and the frame's own block can stay
    # behind them for every new frame.
    gc.collect()
    ignored = app.stubborn(99)
    assert next(ignored) == 99
    del ignored
    gc.collect()
    stale = engine.records[0][2]
    alive = []
    # As a generator started from a consumer callback would be: nothing is captured for it.
    with suppress_capture():
        for value in range(5000):
            alive.append(app.stubborn(value))
            next(alive[-1])
            if any(r[2] == stale and r[1] == "cleanup" for r in engine.records):
                break
    assert any(r[2] == stale and r[1] == "cleanup" for r in engine.records)
    # The frame that reused the address ends later, outside the suppressed work.
    with pytest.raises(KeyError):
        alive[-1].throw(KeyError("ends"))
    assert not [r for r in engine.records if r[1] == "complete"]
    assert engine.runtime.drain()["entries"] == 0


def test_frames_freed_without_a_terminal_are_retired_by_the_next_drain(app, monkeypatch):
    """CPython reports no return or unwind here, so a sweep finds the freed frames."""
    monkeypatch.setattr(sys, "unraisablehook", lambda _: None)
    records = []
    runtime = Lifecycle(lambda r: records.append((r.observation_id, r.completion)))
    try:
        activate(
            runtime,
            [
                observation(paired(app, "stubborn"), "ignores"),
                observation(paired(app, "stream"), "orphan"),
            ],
        )
        ignored = app.stubborn(1)
        next(ignored)
        del ignored
        # First iterated in a loop that is closed without shutdown_asyncgens().
        loop = asyncio.new_event_loop()
        orphan = app.stream(3)

        async def first(generator):
            return await generator.__anext__()

        assert loop.run_until_complete(first(orphan)) == 0
        loop.close()
        del orphan
        gc.collect()
        assert [r for r in records if r[1] in ("complete", "cleanup", "incomplete")] == []
        assert runtime.drain()["entries"] == 0
        assert sorted(r for r in records if r[1] == "cleanup") == [
            ("ignores", "cleanup"),
            ("orphan", "cleanup"),
        ]
        # A live suspended generator is left alone.
        waiting = app.items(2)
        activate(runtime, [observation(paired(app, "items"), "live")], 2)
        waiting = app.items(2)
        assert next(waiting) == 0
        assert runtime.drain()["entries"] == 1
        assert list(waiting) == [1]
        assert ("live", "complete") in records
    finally:
        assert runtime.close()


@pytest.mark.parametrize(
    ("source", "detail"),
    [
        (lambda app: paired(app, "legacy"), "generator-based coroutine"),
        (lambda app: paired(app, "cached"), "lru_cache_wrapper"),
        (lambda app: paired(app, "imitation"), "only the standard library's own wrapper"),
        (
            lambda app: {
                **point(app, "relay"),
                "at": {
                    "event": "location",
                    "source": {
                        "line": SOURCE.splitlines().index("    result = yield from inner") + 1,
                        "column": 4,
                    },
                },
            },
            "interior points inside generators",
        ),
    ],
)
def test_shapes_that_stay_unsupported_refuse_at_selection(app, source, detail):
    selected = select(source(app))
    assert selected.outcome != "selected"
    report = selected.candidates[0]
    assert (report.state, report.code) == ("incompatible", "unsupported_capability")
    assert detail in report.detail


def test_shutdown_retires_a_frame_freed_without_a_terminal(app, monkeypatch):
    monkeypatch.setattr(sys, "unraisablehook", lambda _: None)
    records = []
    runtime = Lifecycle(lambda record: records.append(record.completion))
    activate(runtime, [observation(paired(app, "stubborn"))])
    ignored = app.stubborn(1)
    next(ignored)
    del ignored
    gc.collect()
    result = runtime.shutdown(time.monotonic() + 5)
    # No drain ran: the shutdown worker itself finds the freed frame and removes the hooks.
    assert result.cleanup_complete
    assert runtime.drain()["awaiting_cleanup"] == 0
    assert "cleanup" in records


@pytest.mark.skipif(not SILENT_CLOSE, reason="only CPython 3.12.3, 3.12.4 and 3.13.0 to 3.13.11 close silently")
def test_sweep_reads_no_audited_getter(tmp_path):
    """A host audit hook that refuses frame introspection can't stop a closed generator retiring."""
    script = tmp_path / "audited.py"
    script.write_text(
        "import json, sys, types\n"
        "sys.path.insert(0, sys.argv[1])\n"
        "import test_suspension as t\n"
        "from struct_sdk_native.lifecycle import Lifecycle\n"
        "app = types.ModuleType('_audited_app')\n"
        "exec('def items(value):\\n    for i in range(value):\\n        yield i\\n', app.__dict__)\n"
        "sys.modules[app.__name__] = app\n"
        "runtime = Lifecycle(lambda record: None)\n"
        "t.activate(runtime, [t.observation(t.paired(app, 'items'))])\n"
        "def refuse(event, args):\n"
        "    if event == 'object.__getattr__' and args[1].endswith('_frame'):\n"
        "        raise RuntimeError('no frame introspection')\n"
        "sys.addaudithook(refuse)\n"
        "kept = app.items(5)\n"
        "next(kept)\n"
        "kept.close()\n"
        "live = app.items(5)\n"
        "next(live)\n"
        "entries = runtime.drain()['entries']\n"
        "rest = list(live)\n"
        "print(json.dumps([entries, rest, runtime.close()]))\n"
    )
    result = subprocess.run(
        [sys.executable, str(script), str(Path(__file__).parent)],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    assert result.returncode == 0, result.stderr
    # The closed generator retired; the live one stayed tracked and finished normally.
    assert json.loads(result.stdout) == [1, [1, 2, 3, 4], True]
    assert not result.stderr


def test_standalone_monitor_refuses_suspending_code(app):
    source = point(app, "quick")
    lowered = plans.lower(sil.compile_definition(json.dumps(source).encode()))
    selected = select(source)
    assert selected.outcome == "selected"
    installation = Installation()
    try:
        assert not installation.install(
            [PlannedBoundary(lowered.plan, selected.target.code_generation)], lambda _: None
        )
        assert installation.reason == "unsupported_capability"
    finally:
        installation.remove()
    assert asyncio.run(app.quick(1)) == 1
