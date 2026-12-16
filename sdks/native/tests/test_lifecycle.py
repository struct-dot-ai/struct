"""SIL -> lowering -> actual CPython hooks -> owned paired lifecycle."""

import asyncio
import json
import sys
import types
import weakref
from dataclasses import replace
from threading import Event, Thread

import pytest
from struct_sdk_native import plans, sil
from struct_sdk_native.lifecycle import Expiry, Lifecycle, Observation

if not sil.compiler_status().available:
    pytest.skip("needs the compiled module", allow_module_level=True)

from struct_sdk_native._native import Discovery


@pytest.fixture
def app():
    module = types.ModuleType("_struct_lifecycle_fixture")
    exec(  # noqa: S102 — actual loaded ordinary functions
        """
def run(payload, entered=None, resume=None, fail=None):
    if entered is not None:
        entered.set()
        resume.wait(10)
    if fail is not None:
        raise fail
    return payload

def recurse(n):
    if n:
        recurse(n - 1)
    return n
""",
        module.__dict__,
    )
    sys.modules[module.__name__] = module
    yield module
    del sys.modules[module.__name__]


def paired(app, *, symbol="run", argument="payload", span=False):
    source = {
        "target": {"module": app.__name__, "symbol": symbol},
        "start": {
            "at": {"event": "enter"},
            "capture": {"initial": {"read": f"args['{argument}']", "type": "int"}},
        },
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": event},
                "capture": {
                    "saved": {"read": "start['initial']", "type": "int"},
                    "elapsed": {"read": "duration_ns", "type": "int"},
                    "terminal": {
                        "read": "result" if event == "return" else "exception.type",
                        "type": "int" if event == "return" else "string",
                    },
                },
                "emit": {
                    "event": {
                        "name": "finished",
                        "attributes": {
                            key: {"field": key}
                            for key in ("saved", "elapsed", "terminal")
                        },
                    }
                },
            }
            for event in ("return", "unwind")
        ],
    }
    if span:
        source["emit"] = {
            "span": {"name": "work", "kind": "internal", "parent": "current"}
        }
    return source


def observation(source, **kwargs):
    result = plans.lower(sil.compile_definition(json.dumps(source).encode()))
    assert result.reason is None
    selected = Discovery().run([("work", True, [source])])[0]
    assert selected.outcome == "selected"
    return Observation(
        "work",
        "inc-1",
        0,
        "member-1",
        "def-1",
        result.plan,
        selected.target.code_generation,
        **kwargs,
    )


def activate(runtime, observations, generation=1):
    prepared = runtime.prepare(
        observations, generation=generation, publication_revision=generation
    )
    assert prepared is not None, runtime.reason
    assert runtime.activate(prepared), runtime.reason


def fields(record):
    return {name: value for name, value, _, _ in record.capture.fields}


def test_span_stop_retains_charged_terminal_cleanup(app):
    records = []
    runtime = Lifecycle(records.append, max_entries=1)
    entered, resume = Event(), Event()
    worker = None
    try:
        activate(runtime, [observation(paired(app, span=True))])
        worker = Thread(target=app.run, args=(7, entered, resume))
        worker.start()
        assert entered.wait(5)
        assert runtime.stop("work", "inc-1", 1) == 1
        assert records[-1].completion == "incomplete"
        assert runtime.drain()["awaiting_cleanup"] == 1
        assert runtime.drain()["entries"] == 1
        # Physical removal must leave the terminal hook until its owning thread returns.
        assert not runtime.close()
        resume.set()
        worker.join(5)
        assert not worker.is_alive()
        assert records[-1].completion == "cleanup"
        assert records[-1].capture is None
        assert runtime.drain()["entries"] == 0
    finally:
        resume.set()
        if worker is not None:
            worker.join(5)
        assert runtime.close()


def test_real_paired_return_unwind_and_recursion(app):
    records = []
    runtime = Lifecycle(records.append)
    try:
        activate(runtime, [observation(paired(app, span=True))])
        assert app.run(7) == 7
        error = ValueError("unchanged")
        with pytest.raises(ValueError) as caught:
            app.run(9, fail=error)
        assert caught.value is error
        terminal = [r for r in records if r.completion == "complete"]
        assert [
            fields(r)[f"/on/{i}/capture/saved"] for i, r in enumerate(terminal)
        ] == [7, 9]
        assert fields(terminal[1])["/on/1/capture/terminal"] == "ValueError"
        assert all(
            fields(r)[f"/on/{i}/capture/elapsed"] >= 0 for i, r in enumerate(terminal)
        )
        assert len({r.invocation_id for r in terminal}) == 2
        assert runtime.drain()["active"] == 0
        records.clear()
        activate(runtime, [observation(paired(app, symbol="recurse", argument="n"))], 2)
        app.recurse(4)
        terminal = [r for r in records if r.completion == "complete"]
        assert [fields(r)["/on/0/capture/saved"] for r in terminal] == list(range(5))
        assert all(
            fields(r)["/on/0/capture/saved"] == fields(r)["/on/0/capture/terminal"]
            for r in terminal
        )
    finally:
        assert runtime.close()


def test_pydantic_method_live_return_and_validation_unwind(app):
    exec(  # noqa: S102 — real Pydantic declaration for native discovery
        """
from pydantic import BaseModel, Field, ValidationError

raised = []

class Stock(BaseModel):
    units: int = Field(ge=0)

    def adjust(self, delta):
        try:
            return Stock(units=self.units + delta).units
        except ValidationError as exc:
            raised.append(exc)
            raise
""",
        vars(app),
    )
    stock = app.Stock(units=7)
    records = []
    runtime = Lifecycle(records.append)
    try:
        source = paired(app, symbol="Stock.adjust", argument="delta", span=True)
        activate(runtime, [observation(source)])

        assert stock.adjust(3) == 10
        with pytest.raises(app.ValidationError) as caught:
            stock.adjust(-8)
        assert caught.value is app.raised[0]
        error = caught.value.errors()[0]
        assert error["loc"] == ("units",)
        assert error["type"] == "greater_than_equal"
        assert error["input"] == -1

        assert [r.completion for r in records] == [
            "started", "complete", "started", "complete"
        ]
        first, returned, second, unwound = records
        assert all(r.invocation_id is not None for r in records)
        assert first.invocation_id == returned.invocation_id
        assert second.invocation_id == unwound.invocation_id
        assert first.invocation_id != second.invocation_id

        assert fields(returned)["/on/0/capture/saved"] == 3
        assert fields(returned)["/on/0/capture/terminal"] == 10
        assert fields(unwound)["/on/1/capture/saved"] == -8
        error_type = type(caught.value)
        assert fields(unwound)["/on/1/capture/terminal"] == (
            f"{error_type.__module__}.{error_type.__qualname__}"
        )
        drained = runtime.drain()
        assert drained["entries"] == drained["bytes"] == 0
    finally:
        assert runtime.close()

    assert stock.adjust(1) == 8
    assert len(records) == 4


def test_edit_drains_original_definition_and_stop_wins_before_terminal(app):
    records = []
    runtime = Lifecycle(records.append)
    entered, resume = Event(), Event()
    old = observation(paired(app))
    thread = Thread(target=app.run, args=(41, entered, resume))
    try:
        activate(runtime, [old])
        thread.start()
        assert entered.wait(5)
        activate(
            runtime,
            [replace(old, definition_id="def-2", membership_token="member-2")],
            2,
        )
        app.run(42)
        resume.set()
        thread.join(5)
        assert not thread.is_alive()
        terminal = [r for r in records if r.completion == "complete"]
        assert [
            (r.definition_id, fields(r)["/on/0/capture/saved"]) for r in terminal
        ] == [("def-2", 42), ("def-1", 41)]
        assert all(r.publication_revision == 2 for r in terminal)
        entered.clear()
        resume.clear()
        thread = Thread(target=app.run, args=(43, entered, resume))
        thread.start()
        assert entered.wait(5)
        assert runtime.stop("work", "inc-1", 1) == 1
        resume.set()
        thread.join(5)
        app.run(44)
        assert len([r for r in records if r.completion == "complete"]) == 2
        assert records[-1].completion == "incomplete"
        assert records[-1].completion_reason == "stopped"
        assert records[-1].capture is None
        assert runtime.drain()["entries"] == 0
    finally:
        resume.set()
        if thread.ident is not None:
            thread.join(5)
        assert runtime.close()


def test_skipped_stop_fence_applies_before_failed_preparation(app):
    records = []
    runtime = Lifecycle(records.append)
    entered, resume = Event(), Event()
    old = observation(paired(app))
    thread = Thread(target=app.run, args=(11, entered, resume))
    try:
        activate(runtime, [old])
        thread.start()
        assert entered.wait(5)
        changed = replace(old, stop_serial=2, code_generation=(0, 0))
        assert runtime.prepare([changed], generation=2, publication_revision=4) is None
        assert runtime.reason == "code_changed"
        assert records[-1].completion_reason == "stopped"
        app.run(12)
        resume.set()
        thread.join(5)
        assert not [r for r in records if r.completion == "complete"]
        retry = runtime.prepare(
            [replace(old, stop_serial=2)], generation=3, publication_revision=4
        )
        assert runtime.activate(retry)
        app.run(13)
        assert records[-1].completion == "complete"
        assert runtime.prepare([old], generation=4, publication_revision=5) is None
        assert runtime.reason == "superseded"
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


def test_prepared_handles_are_single_use_and_stop_cannot_reactivate(app):
    runtime = Lifecycle(lambda _: None)
    item = observation(paired(app))
    try:
        first = runtime.prepare([item], generation=1, publication_revision=1)
        second = runtime.prepare([item], generation=2, publication_revision=2)
        assert first is not None and second is not None
        assert not runtime.activate(first)
        assert runtime.activate(second)
        assert not runtime.activate(second)
        third = runtime.prepare([item], generation=3, publication_revision=3)
        assert third is not None
        runtime.stop("work", "inc-1", 1)
        assert not runtime.activate(third)
        fourth = runtime.prepare(
            [replace(item, stop_serial=1)], generation=4, publication_revision=4
        )
        assert fourth is not None
        fourth.release()
        assert not runtime.activate(fourth)
    finally:
        assert runtime.close()


def test_terminal_commit_survives_concurrent_stop(app):
    records = []
    callback_entered, callback_resume = Event(), Event()

    def consumer(record):
        if record.completion == "complete":
            callback_entered.set()
            assert callback_resume.wait(5)
        records.append(record)

    runtime = Lifecycle(consumer)
    thread = Thread(target=app.run, args=(17,))
    try:
        activate(runtime, [observation(paired(app))])
        thread.start()
        assert callback_entered.wait(5)
        assert runtime.stop("work", "inc-1", 1) == 0
        callback_resume.set()
        thread.join(5)
        assert not thread.is_alive()
        assert records[-1].completion == "complete"
        assert not [r for r in records if r.completion == "incomplete"]
    finally:
        callback_resume.set()
        thread.join(5)
        assert runtime.close()


def test_stop_in_start_consumer_releases_saved_values_without_terminal_read(app):
    records = []
    runtime = None

    def consumer(record):
        records.append(record)
        if record.completion == "started":
            assert runtime.stop("work", "inc-1", 1) == 1

    runtime = Lifecycle(consumer)
    try:
        activate(runtime, [observation(paired(app))])
        assert app.run(19) == 19
        assert [r.completion for r in records] == ["started", "incomplete"]
        assert runtime.drain()["bytes"] == 0
    finally:
        assert runtime.close()


def test_empty_update_drains_and_independent_point_uses_new_definition(app):
    records = []
    runtime = Lifecycle(records.append)
    entered, resume = Event(), Event()
    item = observation(paired(app))
    thread = Thread(target=app.run, args=(23, entered, resume))
    try:
        activate(runtime, [item])
        thread.start()
        assert entered.wait(5)
        activate(runtime, [], 2)
        app.run(24)
        assert runtime.drain()["active"] == 1
        resume.set()
        thread.join(5)
        assert records[-1].completion == "complete"
        assert fields(records[-1])["/on/0/capture/saved"] == 23
        assert runtime.drain()["active"] == 0
        source = {
            "target": paired(app)["target"],
            "at": {"event": "return"},
            "emit": {"event": {"name": "point"}},
        }
        item = observation(source)
        activate(runtime, [item], 3)
        entered.clear()
        resume.clear()
        thread = Thread(target=app.run, args=(25, entered, resume))
        thread.start()
        assert entered.wait(5)
        activate(
            runtime,
            [replace(item, definition_id="point-2", membership_token="point-m2")],
            4,
        )
        resume.set()
        thread.join(5)
        assert records[-1].completion == "point"
        assert records[-1].definition_id == "point-2"
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


def test_a_slice_spread_over_many_large_modules_is_proved_in_one_look():
    """Preparation and activation re-check every target of a slice in one look. Each target fits
    one discovery budget alone, so a slice whose namespaces together pass that budget (here 128
    modules of 1,000 names) is still proved, not refused as changed on every pass."""
    records = []
    runtime = Lifecycle(records.append)
    modules = []
    try:
        for index in range(128):
            module = types.ModuleType(f"_struct_lifecycle_wide_{index}")
            exec("def run(payload):\n    return payload\n", module.__dict__)  # noqa: S102
            module.__dict__.update({f"name_{n}": n for n in range(1_000)})
            sys.modules[module.__name__] = module
            modules.append(module)
        observations = []
        for index, module in enumerate(modules):
            source = paired(module)
            [selected] = Discovery().run([("work", True, [source])])
            assert selected.outcome == "selected"
            result = plans.lower(sil.compile_definition(json.dumps(source).encode()))
            observations.append(
                Observation(
                    f"work-{index}",
                    "inc-1",
                    0,
                    f"member-{index}",
                    f"def-{index}",
                    result.plan,
                    selected.target.code_generation,
                )
            )
        activate(runtime, observations)
        for index, module in enumerate(modules):
            assert module.run(index) == index
        finished = [r for r in records if r.completion == "complete"]
        assert sorted(fields(r)["/on/0/capture/saved"] for r in finished) == list(range(128))
    finally:
        for module in modules:
            del sys.modules[module.__name__]
        assert runtime.close()


def test_capacity_refuses_new_invocations_without_disturbing_admitted_calls(app):
    records = []
    runtime = Lifecycle(records.append, max_entries=1)
    entered, resume = Event(), Event()
    thread = Thread(target=app.run, args=(31, entered, resume))
    try:
        activate(runtime, [observation(paired(app))])
        thread.start()
        assert entered.wait(5)
        assert app.run(32) == 32
        assert runtime.drain()["refused_count"] == 1
        resume.set()
        thread.join(5)
        assert [
            fields(r)["/on/0/capture/saved"]
            for r in records
            if r.completion == "complete"
        ] == [31]
        app.run(33)
        assert records[-1].completion == "complete"
        assert runtime.drain()["bytes"] == 0
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


def test_expired_overlay_reveals_baseline_without_stopping_baseline_invocation(app):
    from struct_sdk_native.lifecycle import Expiry

    records = []
    runtime = Lifecycle(records.append)
    baseline = observation(paired(app))
    overlay = replace(baseline, overlay_id="overlay", membership_token="overlay-member")
    entered, resume = Event(), Event()
    old = Thread(target=app.run, args=(51, entered, resume))
    try:
        activate(runtime, [baseline])
        old.start()
        assert entered.wait(5)
        now = runtime.request_time_ns()
        expiry = Expiry("overlay", 1, now, 10**18, 0)
        prepared = runtime.prepare(
            [overlay, baseline], generation=2, publication_revision=2, expiries=[expiry]
        )
        assert runtime.activate(prepared)
        assert app.run(52) == 52
        assert records[-1].overlay_id == "overlay"
        assert runtime.stop_owner("overlay", 0) == 0  # stale owner generation
        runtime.stop_owner("overlay", 1)
        app.run(53)
        assert records[-1].overlay_id is None
        resume.set()
        old.join(5)
        assert records[-1].overlay_id is None
        assert fields(records[-1])["/on/0/capture/saved"] == 51
        # A new expiry generation can enable future work; same-generation polling cannot revive it.
        prepared = runtime.prepare(
            [overlay, baseline], generation=3, publication_revision=3, expiries=[expiry]
        )
        assert runtime.activate(prepared)
        app.run(54)
        assert records[-1].overlay_id is None
        expiry = replace(expiry, generation=2, expires_at_unix_ns=0)
        prepared = runtime.prepare(
            [overlay, baseline], generation=4, publication_revision=4, expiries=[expiry]
        )
        assert runtime.activate(prepared)
        app.run(55)
        assert records[-1].overlay_id is None
    finally:
        resume.set()
        old.join(5)
        assert runtime.close()


def test_expiry_clock_generation_and_inflight_ownership(app):
    from struct_sdk_native.lifecycle import Expiry

    records = []
    runtime = Lifecycle(records.append)
    if not hasattr(runtime._monitor, "_test_clock"):
        runtime.close()
        pytest.skip("deterministic clock is test-surface only")
    runtime._monitor._test_clock(100)
    baseline = observation(paired(app))
    overlay = replace(baseline, overlay_id="overlay", membership_token="overlay-member")
    expiry = Expiry("overlay", 1, 100, 100, 0)  # deadline 200
    entered, resume = Event(), Event()
    thread = Thread(target=app.run, args=(61, entered, resume))
    try:
        prepared = runtime.prepare(
            [overlay, baseline], generation=1, publication_revision=1, expiries=[expiry]
        )
        assert runtime.activate(prepared)
        thread.start()
        assert entered.wait(5)
        prepared = runtime.prepare(
            [overlay, baseline],
            generation=2,
            publication_revision=2,
            expiries=[replace(expiry, request_started_ns=150)],
        )
        assert runtime.activate(prepared)
        runtime._monitor._test_clock(201)
        assert runtime.expire() == 1
        assert records[-1].completion_reason == "expired"
        resume.set()
        thread.join(5)
        app.run(62)
        assert records[-1].overlay_id is None
        assert not [
            r
            for r in records
            if r.completion == "complete" and r.overlay_id == "overlay"
        ]
        assert runtime.drain()["entries"] == 0
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


def test_expired_return_only_overlay_reveals_paired_baseline_on_its_next_entry(app):
    """A pending overlay deadline keeps the entry hook relevant even when no current binding
    selects entry: the overlay that shadows a paired baseline may expire before this call."""
    from struct_sdk_native.lifecycle import Expiry

    records = []
    runtime = Lifecycle(records.append)
    if not hasattr(runtime._monitor, "_test_clock"):
        runtime.close()
        pytest.skip("deterministic clock is test-surface only")
    runtime._monitor._test_clock(100)
    baseline = observation(paired(app))
    point = {
        "target": {"module": app.__name__, "symbol": "run"},
        "at": {"event": "return"},
        "capture": {"value": {"read": "result", "type": "int"}},
        "emit": {"event": {"name": "returned", "attributes": {"value": {"field": "value"}}}},
    }
    overlay = replace(
        observation(point),
        overlay_id="overlay",
        membership_token="overlay-member",
        definition_id="def-overlay",
    )
    expiry = Expiry("overlay", 1, 100, 100, 0)  # deadline 200
    try:
        prepared = runtime.prepare(
            [overlay, baseline], generation=1, publication_revision=1, expiries=[expiry]
        )
        assert runtime.activate(prepared)
        assert app.run(71) == 71
        assert [(r.completion, r.overlay_id) for r in records] == [("point", "overlay")]
        records.clear()
        runtime._monitor._test_clock(201)
        # No explicit expire(): the first entry after the deadline must itself reveal the baseline
        # in time to start its pair.
        assert app.run(72) == 72
        assert [r.completion for r in records if r.overlay_id is None] == ["started", "complete"]
        assert not [r for r in records if r.overlay_id == "overlay" and r.completion == "point"]
        assert fields(records[-1])["/on/0/capture/saved"] == 72
    finally:
        assert runtime.close()


def test_consumer_faults_never_escape_or_leak(app, capsys):
    """The consumer's own failure (an `Exception`) is contained and counted, and nothing leaks."""

    def consumer(_):
        raise RuntimeError("contained")

    runtime = Lifecycle(consumer)
    try:
        activate(runtime, [observation(paired(app))])
        assert app.run(71) == 71
        error = RuntimeError("original")
        with pytest.raises(RuntimeError) as caught:
            app.run(72, fail=error)
        assert caught.value is error
        assert runtime.faults == 4
        assert runtime.drain()["entries"] == 0
        assert capsys.readouterr().err == ""
    finally:
        assert runtime.close()


@pytest.mark.parametrize("hosts", [KeyboardInterrupt, SystemExit, asyncio.CancelledError])
def test_the_hosts_exception_raised_in_the_consumer_reaches_the_host(app, capsys, hosts):
    """A `BaseException` that is not an `Exception` raised while the consumer runs (a Ctrl-C, a
    shutdown, a cancellation landing in Struct's own Python) is the host's: the observed call
    raises it, the same object, once the hook's work is done; nothing is counted as a fault, the
    invocation still ends, and later calls are captured as before."""
    raised = hosts("the host's")
    seen = []

    def consumer(record):
        seen.append(record.completion)
        if len(seen) == 1:
            raise raised

    runtime = Lifecycle(consumer)
    try:
        activate(runtime, [observation(paired(app))])
        with pytest.raises(hosts) as caught:
            app.run(73)
        assert caught.value is raised
        assert runtime.faults == 0
        assert app.run(74) == 74
        assert seen[0] == "started" and seen.count("started") == 2
        assert runtime.drain()["entries"] == 0
        assert capsys.readouterr().err == ""
    finally:
        assert runtime.close()


def test_the_consumers_interrupt_at_an_unwind_replaces_the_exception_in_flight(app, capsys):
    """At an unwind, the host's exception the consumer raised replaces the one in flight, as
    CPython does when an exception is raised while another unwinds, and keeps it as its context:
    a `SystemExit` or a `ValueError` under way stays reachable from the host's interrupt."""
    interrupt = KeyboardInterrupt("the host's")

    def consumer(record):
        if record.completion != "started":
            raise interrupt

    runtime = Lifecycle(consumer)
    try:
        activate(runtime, [observation(paired(app))])
        for under_way in (SystemExit(3), ValueError("the host's own")):
            interrupt.__context__ = None
            with pytest.raises(KeyboardInterrupt) as caught:
                app.run(1, fail=under_way)
            assert caught.value is interrupt and caught.value.__context__ is under_way
        assert runtime.faults == 0
    finally:
        assert runtime.close()


def test_on_a_thread_of_structs_own_the_consumers_interrupt_is_let_go(app, capsys):
    """On a thread of Struct's own (the shutdown executor, the controller), what the consumer
    raised for the host is let go: a call there never raises it out of the thread, and no later
    hook on that thread raises it either."""
    from struct_sdk_native import lifecycle as native_lifecycle

    def consumer(record):
        if record.completion == "incomplete":
            raise KeyboardInterrupt("not the host's here")

    runtime = Lifecycle(consumer)
    entered, resume = Event(), Event()
    worker, seen = None, []

    def struct_owned():
        native_lifecycle.struct_thread()
        try:
            seen.append(runtime.stop("work", "inc-1", 1))
            seen.append(app.run(9))
        except KeyboardInterrupt as error:  # what must never surface on this thread
            seen.append(error)

    try:
        activate(runtime, [observation(paired(app))])
        worker = Thread(target=app.run, args=(7, entered, resume))
        worker.start()
        assert entered.wait(5)
        own = Thread(target=struct_owned)
        own.start()
        own.join(5)
        assert seen == [1, 9]
    finally:
        resume.set()
        if worker is not None:
            worker.join(5)
        runtime.close()


def test_the_hosts_interrupt_from_the_consumer_outside_a_hook_goes_to_that_call(app, capsys):
    """Raised while the consumer runs inside a call from Python that is no hook (`stop`, which
    sends an open invocation's `incomplete` record), the host's exception goes to that call's
    caller, the same object, and is never left for a later hook to raise in an unrelated frame."""
    interrupt = KeyboardInterrupt("the host's")

    def consumer(record):
        if record.completion == "incomplete":
            raise interrupt

    runtime = Lifecycle(consumer)
    entered, resume = Event(), Event()
    worker = None
    try:
        activate(runtime, [observation(paired(app))])
        worker = Thread(target=app.run, args=(7, entered, resume))
        worker.start()
        assert entered.wait(5)
        with pytest.raises(KeyboardInterrupt) as caught:
            runtime.stop("work", "inc-1", 1)
        assert caught.value is interrupt
        resume.set()
        worker.join(5)
        assert not worker.is_alive()
        assert app.run(8) == 8  # nothing was left to surface here
        assert runtime.faults == 0
    finally:
        resume.set()
        if worker is not None:
            worker.join(5)
        runtime.close()


def test_span_conflicts_block_all_conflicting_observations(app):
    records = []
    runtime = Lifecycle(records.append)
    one = observation(paired(app, span=True))
    two = replace(one, observation_id="other", membership_token="member-other")
    try:
        activate(runtime, [one, two])
        app.run(81)
        assert records == []
        assert runtime.drain()["conflicts"] == 2
        activate(runtime, [one], 2)
        app.run(82)
        assert records[-1].completion == "complete"
    finally:
        assert runtime.close()


def test_scope_retirement_and_stale_or_malformed_updates(app):
    records = []
    runtime = Lifecycle(records.append)
    item = observation(paired(app))
    entered, resume = Event(), Event()
    thread = Thread(target=app.run, args=(91, entered, resume))
    try:
        activate(runtime, [item], 5)
        assert runtime.prepare([item], generation=6, publication_revision=4) is None
        assert runtime.reason == "superseded"
        assert (
            runtime.prepare(
                [
                    item,
                    replace(item, membership_token="other", incarnation="conflicting"),
                ],
                generation=7,
                publication_revision=7,
            )
            is None
        )
        assert runtime.reason == "invalid_plan"
        app.run(92)
        assert records[-1].completion == "complete"
        thread.start()
        assert entered.wait(5)
        prepared = runtime.prepare(
            [item], generation=8, publication_revision=1, scope_incarnation="new-scope"
        )
        assert prepared is not None
        assert records[-1].completion == "incomplete"
        before = len(records)
        app.run(93)  # old scope is fenced while new physical hooks are staged
        assert len(records) == before
        assert runtime.activate(prepared)
        app.run(94)
        assert records[-1].scope_incarnation == "new-scope"
        assert records[-1].publication_revision == 1
        resume.set()
        thread.join(5)
        assert runtime.drain()["entries"] == 0
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


def test_stop_still_closes_an_invocation_after_membership_removal(app):
    records = []
    runtime = Lifecycle(records.append)
    entered, resume = Event(), Event()
    thread = Thread(target=app.run, args=(101, entered, resume))
    try:
        activate(runtime, [observation(paired(app))])
        thread.start()
        assert entered.wait(5)
        activate(runtime, [], 2)
        assert runtime.stop("work", "inc-1", 1) == 1
        resume.set()
        thread.join(5)
        assert records[-1].completion == "incomplete"
        assert runtime.drain()["entries"] == 0
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


def test_late_extension_closes_old_work_before_reopening_future_work(app):
    from struct_sdk_native.lifecycle import Expiry

    records = []
    runtime = Lifecycle(records.append)
    if not hasattr(runtime._monitor, "_test_clock"):
        runtime.close()
        pytest.skip("deterministic clock is test-surface only")
    runtime._monitor._test_clock(100)
    item = observation(paired(app), overlay_id="overlay")
    expiry = Expiry("overlay", 1, 100, 100, 0)
    entered, resume = Event(), Event()
    thread = Thread(target=app.run, args=(111, entered, resume))
    try:
        prepared = runtime.prepare(
            [item], generation=1, publication_revision=1, expiries=[expiry]
        )
        assert runtime.activate(prepared)
        thread.start()
        assert entered.wait(5)
        runtime._monitor._test_clock(201)
        prepared = runtime.prepare(
            [item],
            generation=2,
            publication_revision=2,
            expiries=[replace(expiry, generation=2, request_started_ns=201)],
        )
        assert records[-1].completion_reason == "expired"
        assert runtime.activate(prepared)
        app.run(112)
        resume.set()
        thread.join(5)
        terminal = [r for r in records if r.completion == "complete"]
        assert [fields(r)["/on/0/capture/saved"] for r in terminal] == [112]
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


@pytest.mark.parametrize("apply_before_failure", [False, True])
def test_physical_staging_fault_is_retryable_and_rechecks_replaced_code(
    app, monkeypatch, apply_before_failure
):
    records = []
    runtime = Lifecycle(records.append)
    item = observation(paired(app))
    original = sys.monitoring.set_local_events

    def fail_after_mask(*args):
        if apply_before_failure:
            original(*args)
        if args[2]:
            raise KeyboardInterrupt("host interrupted registration")
        if not apply_before_failure:
            original(*args)

    try:
        prepared = runtime.prepare([item], generation=1, publication_revision=1)
        monkeypatch.setattr(sys.monitoring, "set_local_events", fail_after_mask)
        assert not runtime.activate(prepared)
        app.run(121)
        assert records == []
        monkeypatch.setattr(sys.monitoring, "set_local_events", original)
        activate(runtime, [item], 2)
        tool = runtime._installation.tool_id
        app.run(122)
        assert records[-1].completion == "complete"
        prepared = runtime.prepare([item], generation=3, publication_revision=3)
        old_code = app.run.__code__
        app.run.__code__ = app.recurse.__code__
        assert not runtime.activate(prepared)
        assert runtime.drain()["generation"] == 2
        app.run.__code__ = old_code
        # A healthy retry keeps the same single tool slot and drops stale preparation.
        activate(runtime, [item], 4)
        assert runtime._installation.tool_id == tool
        app.run(123)
        assert records[-1].generation == 4
    finally:
        monkeypatch.setattr(sys.monitoring, "set_local_events", original)
        assert runtime.close()


def test_no_retrospective_start_and_start_gate_does_not_allocate(app):
    records = []
    runtime = Lifecycle(records.append)
    entered, resume = Event(), Event()
    thread = Thread(target=app.run, args=(131, entered, resume))
    try:
        thread.start()
        assert entered.wait(5)
        source = paired(app)
        source["start"]["when"] = {"gt": [{"field": "initial"}, 0]}
        activate(runtime, [observation(source)])
        resume.set()
        thread.join(5)
        assert records == []
        app.run(-1)
        assert runtime.drain()["admitted"] == 0
        app.run(132)
        assert runtime.drain()["admitted"] == 1
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


def test_lost_tool_ownership_disarms_existing_callbacks_before_update(app, monkeypatch):
    records = []
    runtime = Lifecycle(records.append)
    entered, resume = Event(), Event()
    item = observation(paired(app))
    thread = Thread(target=app.run, args=(161, entered, resume))
    original = sys.monitoring.get_tool
    try:
        activate(runtime, [item])
        tool = runtime._installation.tool_id
        thread.start()
        assert entered.wait(5)
        prepared = runtime.prepare([item], generation=2, publication_revision=2)
        monkeypatch.setattr(
            sys.monitoring,
            "get_tool",
            lambda slot: "foreign" if slot == tool else original(slot),
        )
        assert not runtime.activate(prepared)
        assert runtime.reason == "tool_ownership_lost"
        assert records[-1].completion == "incomplete"
        before = len(records)
        app.run(162)  # even an old callback left physically registered must be inert
        resume.set()
        thread.join(5)
        assert len(records) == before
        assert runtime.drain()["entries"] == 0
    finally:
        monkeypatch.setattr(sys.monitoring, "get_tool", original)
        resume.set()
        thread.join(5)
        assert runtime.close()


def test_failed_mask_cleanup_reports_committed_generation_and_bounds_the_journal(
    app, monkeypatch
):
    records = []
    runtime = Lifecycle(records.append)
    original = sys.monitoring.set_local_events
    first = observation(paired(app))
    second = replace(
        observation(paired(app, symbol="recurse", argument="n")),
        definition_id="recursive",
        membership_token="recursive-member",
    )
    exec("def third(payload): return payload", app.__dict__)  # noqa: S102
    third = replace(
        observation(paired(app, symbol="third")),
        definition_id="third",
        membership_token="third-member",
    )

    def refuse_old_removal(tool, code, mask):
        if code is app.run.__code__ and mask == 0:
            raise RuntimeError("host refuses cleanup")
        original(tool, code, mask)

    try:
        activate(runtime, [first])
        monkeypatch.setattr(sys.monitoring, "set_local_events", refuse_old_removal)
        prepared = runtime.prepare([second], generation=2, publication_revision=2)
        assert runtime.activate(prepared)
        assert runtime.reason == "cleanup_pending"
        assert runtime.drain()["generation"] == 2
        app.recurse(0)
        assert records[-1].definition_id == "recursive"
        prepared = runtime.prepare([third], generation=3, publication_revision=3)
        assert not runtime.activate(prepared)
        assert len(runtime._installation._codes) == 2
        assert (
            sys.monitoring.get_local_events(
                runtime._installation.tool_id, app.third.__code__
            )
            == 0
        )
        monkeypatch.setattr(sys.monitoring, "set_local_events", original)
        activate(runtime, [third], 4)
        assert len(runtime._installation._codes) == 1
        app.third(1)
        assert records[-1].definition_id == "third"
    finally:
        monkeypatch.setattr(sys.monitoring, "set_local_events", original)
        assert runtime.close()


def test_plan_and_tracking_byte_limits_refuse_without_host_effects(app):
    item = observation(paired(app))
    runtime = Lifecycle(lambda _: None, max_plan_bytes=1)
    try:
        assert runtime.prepare([item], generation=1, publication_revision=1) is None
        assert runtime.reason == "capacity_rejected"
        assert runtime._installation.tool_id is None
    finally:
        assert runtime.close()
    records = []
    runtime = Lifecycle(records.append, max_bytes=1)
    try:
        activate(runtime, [item])
        assert app.run(141) == 141
        assert records == []
        stats = runtime.drain()
        assert stats["refused_bytes"] == 1
        assert stats["bytes"] == stats["entries"] == 0
    finally:
        assert runtime.close()


def test_native_fault_only_discards_one_contributor_and_releases_its_state(app, capsys):
    records = []
    runtime = Lifecycle(records.append)
    if not hasattr(runtime._monitor, "_test_fail_next"):
        runtime.close()
        pytest.skip("fault injection is test-surface only")
    item = observation(paired(app))
    other = replace(item, observation_id="other", membership_token="other-member")
    entered, resume = Event(), Event()
    thread = Thread(target=app.run, args=(151, entered, resume))
    try:
        activate(runtime, [item, other])
        runtime._monitor._test_fail_next()
        app.run(152)
        assert [r.observation_id for r in records if r.completion == "complete"] == [
            "other"
        ]
        assert runtime.drain()["entries"] == 0
        records.clear()
        thread.start()
        assert entered.wait(5)
        runtime._monitor._test_fail_next()
        resume.set()
        thread.join(5)
        assert [r.observation_id for r in records if r.completion == "complete"] == [
            "other"
        ]
        assert runtime.drain()["entries"] == 0
        assert runtime.faults == 2
        records.clear()
        app.run(153)
        assert len([r for r in records if r.completion == "complete"]) == 2
        assert capsys.readouterr().err == ""
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


def test_reselected_code_restores_mask_after_cleanup_applied_then_raised(
    app, monkeypatch
):
    records = []
    runtime = Lifecycle(records.append)
    item = observation(paired(app))
    original = sys.monitoring.set_local_events

    def clear_then_fail(tool, code, mask):
        original(tool, code, mask)
        if code is app.run.__code__ and mask == 0:
            raise RuntimeError("host interrupted cleanup after applying it")

    try:
        activate(runtime, [item])
        monkeypatch.setattr(sys.monitoring, "set_local_events", clear_then_fail)
        activate(runtime, [], 2)
        assert runtime.reason == "cleanup_pending"
        monkeypatch.setattr(sys.monitoring, "set_local_events", original)
        activate(runtime, [item], 3)
        app.run(171)
        assert records[-1].completion == "complete"
        assert records[-1].generation == 3
    finally:
        monkeypatch.setattr(sys.monitoring, "set_local_events", original)
        assert runtime.close()


def test_removed_membership_retains_stop_high_water_after_drain(app):
    records = []
    runtime = Lifecycle(records.append)
    item = observation(paired(app))
    entered, resume = Event(), Event()
    thread = Thread(target=app.run, args=(181, entered, resume))
    try:
        activate(runtime, [item])
        thread.start()
        assert entered.wait(5)
        activate(runtime, [], 2)
        assert runtime.stop(item.observation_id, item.incarnation, 1) == 1
        assert records[-1].completion_reason == "stopped"
        activate(runtime, [], 3)
        activate(runtime, [], 4)
        assert runtime.prepare([item], generation=5, publication_revision=5) is None
        assert runtime.reason == "superseded"
        app.run(182)
        resume.set()
        thread.join(5)
        assert [r.completion for r in records] == ["started", "incomplete"]
        activate(runtime, [replace(item, stop_serial=1)], 6)
        app.run(183)
        assert records[-1].completion == "complete"
        assert records[-1].stop_serial == 1
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


@pytest.mark.parametrize("closure", ["stop", "expiry"])
def test_removed_overlay_retains_closed_generation(app, closure):
    records = []
    runtime = Lifecycle(records.append)
    item = observation(paired(app), overlay_id="temporary")
    expiry = Expiry("temporary", 1, runtime.request_time_ns(), 60_000_000_000, 0)
    try:
        prepared = runtime.prepare(
            [item], generation=1, publication_revision=1, expiries=[expiry]
        )
        assert runtime.activate(prepared)
        if closure == "stop":
            runtime.stop_owner("temporary", 1)
        else:
            prepared = runtime.prepare(
                [item],
                generation=2,
                publication_revision=2,
                expiries=[replace(expiry, expires_at_unix_ns=0)],
            )
            assert runtime.activate(prepared)
        activate(runtime, [], 3)
        activate(runtime, [], 4)
        prepared = runtime.prepare(
            [item], generation=5, publication_revision=5, expiries=[expiry]
        )
        assert runtime.activate(prepared)
        app.run(191)
        assert records == []
        prepared = runtime.prepare(
            [item],
            generation=6,
            publication_revision=6,
            expiries=[
                replace(
                    expiry, generation=2, request_started_ns=runtime.request_time_ns()
                )
            ],
        )
        assert runtime.activate(prepared)
        app.run(192)
        assert records[-1].completion == "complete"
    finally:
        assert runtime.close()


def test_reentrant_close_during_prepare_cannot_retain_plans(app):
    records = []

    def consume(record):
        records.append(record)
        if record.completion_reason == "expired":
            assert runtime.close()

    runtime = Lifecycle(consume)
    item = observation(paired(app), overlay_id="temporary")
    expiry = Expiry("temporary", 1, runtime.request_time_ns(), 60_000_000_000, 0)
    entered, resume = Event(), Event()
    thread = Thread(target=app.run, args=(201, entered, resume))
    try:
        prepared = runtime.prepare(
            [item], generation=1, publication_revision=1, expiries=[expiry]
        )
        assert runtime.activate(prepared)
        tool = runtime._installation.tool_id
        thread.start()
        assert entered.wait(5)
        prepared = runtime.prepare(
            [item],
            generation=2,
            publication_revision=2,
            expiries=[replace(expiry, expires_at_unix_ns=0)],
        )
        assert prepared is None
        assert runtime.reason == "superseded"
        assert runtime.drain()["plan_bytes"] == 0
        assert runtime.drain()["entries"] == 0
        assert sys.monitoring.get_tool(tool) is None
        resume.set()
        thread.join(5)
        assert [r.completion for r in records] == ["started", "incomplete"]
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


def test_update_retries_mask_addition_that_failed_before_mutation(app, monkeypatch):
    records = []
    runtime = Lifecycle(records.append)
    item = observation(paired(app))
    original = sys.monitoring.set_local_events

    def refuse_addition(tool, code, mask):
        if mask:
            raise RuntimeError("host refuses before mutation")
        original(tool, code, mask)

    try:
        activate(runtime, [])
        prepared = runtime.prepare([item], generation=2, publication_revision=2)
        monkeypatch.setattr(sys.monitoring, "set_local_events", refuse_addition)
        assert not runtime.activate(prepared)
        monkeypatch.setattr(sys.monitoring, "set_local_events", original)
        activate(runtime, [item], 3)
        app.run(211)
        assert records[-1].completion == "complete"
    finally:
        monkeypatch.setattr(sys.monitoring, "set_local_events", original)
        assert runtime.close()


@pytest.mark.parametrize("identity", ["observation", "overlay"])
def test_fence_capacity_refuses_new_identity_without_evicting_old_fence(app, identity):
    records = []
    runtime = Lifecycle(records.append, max_observations=1)
    item = observation(paired(app), overlay_id="temporary")
    expiry = Expiry("temporary", 1, runtime.request_time_ns(), 60_000_000_000, 0)
    try:
        prepared = runtime.prepare(
            [item], generation=1, publication_revision=1, expiries=[expiry]
        )
        assert runtime.activate(prepared)
        runtime.stop(item.observation_id, item.incarnation, 1)
        runtime.stop_owner("temporary", 1)
        activate(runtime, [], 2)
        activate(runtime, [], 3)
        changed = replace(item, stop_serial=1)
        if identity == "observation":
            changed = replace(changed, incarnation="inc-2")
        else:
            changed = replace(changed, overlay_id="other")
            expiry = replace(expiry, overlay_id="other")
        assert (
            runtime.prepare(
                [changed], generation=4, publication_revision=4, expiries=[expiry]
            )
            is None
        )
        assert runtime.reason == "capacity_rejected"
        assert runtime.drain()["stop_fences"] == runtime.drain()["owner_fences"] == 1
        assert (
            runtime.prepare(
                [item],
                generation=5,
                publication_revision=5,
                expiries=[replace(expiry, overlay_id="temporary")],
            )
            is None
        )
        assert runtime.reason == "superseded"
        prepared = runtime.prepare(
            [changed],
            generation=6,
            publication_revision=6,
            scope_incarnation="replacement-scope",
            expiries=[expiry],
        )
        assert runtime.activate(prepared)
        app.run(221)
        assert records[-1].completion == "complete"
        assert runtime.drain()["stop_fences"] == runtime.drain()["owner_fences"] == 1
    finally:
        assert runtime.close()


def test_fence_capacity_cannot_postpone_stop_of_existing_work(app):
    records = []
    runtime = Lifecycle(records.append, max_observations=1)
    item = observation(paired(app), overlay_id="temporary")
    expiry = Expiry("temporary", 1, runtime.request_time_ns(), 60_000_000_000, 0)
    entered, resume = Event(), Event()
    thread = Thread(target=app.run, args=(231, entered, resume))
    try:
        prepared = runtime.prepare(
            [item], generation=1, publication_revision=1, expiries=[expiry]
        )
        assert runtime.activate(prepared)
        thread.start()
        assert entered.wait(5)
        assert (
            runtime.prepare(
                [replace(item, stop_serial=1, overlay_id="unseen")],
                generation=2,
                publication_revision=2,
                expiries=[replace(expiry, overlay_id="unseen")],
            )
            is None
        )
        assert runtime.reason == "capacity_rejected"
        assert records[-1].completion_reason == "stopped"
        assert runtime.drain()["entries"] == 0
        assert runtime.drain()["stop_fences"] == runtime.drain()["owner_fences"] == 1
        assert (
            runtime.prepare(
                [item], generation=3, publication_revision=3, expiries=[expiry]
            )
            is None
        )
        assert runtime.reason == "superseded"
        resume.set()
        thread.join(5)
        assert [r.completion for r in records] == ["started", "incomplete"]
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


def test_each_terminal_commit_rechecks_expiry_after_previous_consumer(app):
    records = []

    def consume(record):
        records.append(record)
        if record.observation_id == "work" and record.completion == "complete":
            runtime._monitor._test_clock(201)

    runtime = Lifecycle(consume)
    if not hasattr(runtime._monitor, "_test_clock"):
        runtime.close()
        pytest.skip("deterministic expiry clock is test-surface only")
    baseline = observation(paired(app))
    overlay = replace(
        baseline,
        observation_id="other",
        membership_token="other-member",
        overlay_id="temporary",
    )
    try:
        runtime._monitor._test_clock(100)
        prepared = runtime.prepare(
            [baseline, overlay],
            generation=1,
            publication_revision=1,
            expiries=[Expiry("temporary", 1, 100, 100, 0)],
        )
        assert runtime.activate(prepared)
        assert app.run(241) == 241
        assert [
            (r.observation_id, r.completion, r.completion_reason) for r in records
        ] == [
            ("work", "started", None),
            ("other", "started", None),
            ("work", "complete", None),
            ("other", "incomplete", "expired"),
        ]
        assert fields(records[-2])["/on/0/capture/terminal"] == 241
        assert records[-1].capture is None
        assert runtime.drain()["entries"] == runtime.drain()["bytes"] == 0
    finally:
        assert runtime.close()


@pytest.mark.parametrize("value,first_action", [(5, "run"), (-5, "filtered")])
def test_grouped_return_rules_keep_alias_offsets_and_independent_gates(
    app, value, first_action
):
    exec("def plus(payload): return payload + 10", app.__dict__)  # noqa: S102
    source = paired(app, symbol="plus")
    source["on"] = [
        {
            "at": {"event": "return"},
            "capture": {"shared": {"read": read, "type": "int"}},
            "when": {compare: [{"field": "shared"}, 10]},
            "emit": {
                "event": {
                    "name": name,
                    "attributes": {
                        "current": {"field": "shared"},
                        "original": {"field": "initial"},
                    },
                }
            },
        }
        for read, compare, name in [
            ("result", "gt", "first"),
            ("start['initial']", "lt", "second"),
        ]
    ]
    records = []
    runtime = Lifecycle(records.append)
    try:
        activate(runtime, [observation(source)])
        assert app.plus(value) == value + 10
        record = records[-1]
        assert record.completion == "complete"
        assert record.capture.actions == [
            ("/on/0/emit/event", first_action, None, None),
            ("/on/1/emit/event", "run", None, None),
        ]
        captured = fields(record)
        assert captured["/on/0/capture/shared"] == value + 10
        assert captured["/on/1/capture/shared"] == value
        assert captured["/on/1/capture/initial"] == value
        if first_action == "run":
            assert captured["/on/0/capture/initial"] == value
        assert runtime.drain()["entries"] == 0
    finally:
        assert runtime.close()


@pytest.mark.parametrize("trigger", ["started", "complete"])
def test_expiry_notification_cannot_move_another_owner_past_its_gate(app, trigger):
    records = []
    armed = False

    def consume(record):
        records.append(record)
        if armed and record.observation_id == "work" and record.completion == trigger:
            runtime._monitor._test_clock(201)
        if (
            armed
            and record.observation_id == "early"
            and record.completion_reason == "expired"
        ):
            runtime._monitor._test_clock(301)

    runtime = Lifecycle(consume)
    if not hasattr(runtime._monitor, "_test_clock"):
        runtime.close()
        pytest.skip("deterministic expiry clock is test-surface only")
    baseline = observation(paired(app))
    later = replace(
        baseline,
        observation_id="later",
        membership_token="later-member",
        overlay_id="later-owner",
    )
    early = replace(
        baseline,
        observation_id="early",
        membership_token="early-member",
        overlay_id="early-owner",
    )
    entered, resume = Event(), Event()
    thread = None
    try:
        runtime._monitor._test_clock(100)
        prepared = runtime.prepare(
            [baseline, later, early],
            generation=1,
            publication_revision=1,
            expiries=[
                Expiry("later-owner", 1, 100, 200, 0),
                Expiry("early-owner", 1, 100, 100, 0),
            ],
        )
        assert runtime.activate(prepared)
        if trigger == "started":
            # Existing early work supplies an expiry notification during a later admission.
            thread = Thread(target=app.run, args=(251, entered, resume))
            thread.start()
            assert entered.wait(5)
        armed = True
        assert app.run(252) == 252
        resume.set()
        if thread is not None:
            thread.join(5)
        assert [r.observation_id for r in records if r.completion == "started"].count(
            "later"
        ) == 1
        assert [r.observation_id for r in records if r.completion == "complete"] == [
            "work"
        ] * (2 if thread is not None else 1)
        expired = [r for r in records if r.completion == "incomplete"]
        assert {r.observation_id for r in expired} == {"early", "later"}
        assert all(
            r.capture is None and r.completion_reason == "expired" for r in expired
        )
        assert runtime.drain()["entries"] == runtime.drain()["bytes"] == 0
    finally:
        resume.set()
        if thread is not None:
            thread.join(5)
        assert runtime.close()


@pytest.mark.parametrize("supersede", [False, True])
def test_extension_rechecks_old_deadlines_after_expiry_consumers(app, supersede):
    records = []
    replacement = None

    def consume(record):
        nonlocal replacement
        records.append(record)
        if record.observation_id == "early" and record.completion_reason == "expired":
            runtime._monitor._test_clock(301)
            if supersede:
                replacement = runtime.prepare(
                    [early, later],
                    generation=3,
                    publication_revision=3,
                    expiries=[replace(e, generation=3) for e in extensions],
                )

    runtime = Lifecycle(consume)
    if not hasattr(runtime._monitor, "_test_clock"):
        runtime.close()
        pytest.skip("deterministic expiry clock is test-surface only")
    early = replace(
        observation(paired(app), overlay_id="early-owner"), observation_id="early"
    )
    later = replace(
        early,
        observation_id="later",
        membership_token="later-member",
        overlay_id="later-owner",
    )
    expiries = [
        Expiry("early-owner", 1, 100, 100, 0),
        Expiry("later-owner", 1, 100, 200, 0),
    ]
    extensions = [replace(e, generation=2, request_started_ns=1000) for e in expiries]
    entered, resume = Event(), Event()
    thread = Thread(target=app.run, args=(271, entered, resume))
    try:
        runtime._monitor._test_clock(100)
        prepared = runtime.prepare(
            [early, later], generation=1, publication_revision=1, expiries=expiries
        )
        assert runtime.activate(prepared)
        thread.start()
        assert entered.wait(5)
        runtime._monitor._test_clock(201)
        prepared = runtime.prepare(
            [early, later], generation=2, publication_revision=2, expiries=extensions
        )
        if supersede:
            assert prepared is None
            assert runtime.reason == "superseded"
            prepared = replacement
        assert prepared is not None
        expired = [r for r in records if r.completion == "incomplete"]
        assert {r.observation_id for r in expired} == {"early", "later"}
        assert all(
            r.completion_reason == "expired" and r.capture is None for r in expired
        )
        assert runtime.activate(prepared)
        assert app.run(272) == 272
        resume.set()
        thread.join(5)
        completed = [r for r in records if r.completion == "complete"]
        assert {r.observation_id for r in completed} == {"early", "later"}
        assert [fields(r)["/on/0/capture/saved"] for r in completed] == [272, 272]
        assert runtime.drain()["entries"] == runtime.drain()["bytes"] == 0
        assert runtime.faults == 0
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


@pytest.mark.parametrize("replacement", ["new-incarnation", "omitted"])
def test_pending_code_finalizer_cannot_apply_an_old_stop_to_new_work(app, replacement):
    records = []
    runtime = Lifecycle(records.append)
    source = paired(app)
    original_code = app.run.__code__
    old = observation(source)
    entered, resume = Event(), Event()
    new_entered, new_resume = Event(), Event()
    old_thread = Thread(target=app.run, args=(291, entered, resume))
    new_thread = Thread(target=app.run, args=(292, new_entered, new_resume))
    finalizer_results = []

    class Reenter:
        def __del__(self):
            try:
                items = (
                    [replace(old, incarnation="inc-3")]
                    if replacement == "new-incarnation"
                    else []
                )
                activate(runtime, items, generation=4)
                if items:
                    new_thread.start()
                    assert new_entered.wait(5)
                finalizer_results.append("activated")
            except BaseException as error:  # noqa: BLE001 — report finalizer failures to the test
                finalizer_results.append(error)

    try:
        activate(runtime, [old])
        old_thread.start()
        assert entered.wait(5)
        app.run.__code__ = original_code.replace(
            co_consts=(*original_code.co_consts, Reenter())
        )
        pending = runtime.prepare(
            [observation(source)], generation=2, publication_revision=2
        )
        assert pending is not None
        app.run.__code__ = original_code
        assert (
            finalizer_results == []
        )  # The pending binding owns the last code reference.
        assert (
            runtime.prepare(
                [replace(old, incarnation="inc-2")],
                generation=3,
                publication_revision=3,
            )
            is None
        )
        assert finalizer_results == ["activated"]
        assert runtime.reason == "superseded"
        stopped = [r for r in records if r.completion == "incomplete"]
        assert [r.incarnation for r in stopped] == ["inc-1"]
        assert stopped[0].completion_reason == "stopped"
        assert stopped[0].capture is None
        resume.set()
        new_resume.set()
        old_thread.join(5)
        if new_thread.ident is not None:
            new_thread.join(5)
        completed = [r for r in records if r.completion == "complete"]
        assert [r.incarnation for r in completed] == (
            ["inc-3"] if replacement == "new-incarnation" else []
        )
        if completed:
            assert fields(completed[0])["/on/0/capture/saved"] == 292
        assert runtime.drain()["entries"] == runtime.drain()["bytes"] == 0
        assert runtime.faults == 0
    finally:
        app.run.__code__ = original_code
        resume.set()
        new_resume.set()
        if old_thread.ident is not None:
            old_thread.join(5)
        if new_thread.ident is not None:
            new_thread.join(5)
        assert runtime.close()


def test_later_start_alias_replays_from_compact_slot_without_reading_unused_field(app):
    source = paired(app)
    source["start"]["capture"] = {
        "a_unused": {"read": "args['payload']['unused']", "type": "int"},
        "z_saved": {"read": "args['payload']['saved']", "type": "int"},
    }
    source["on"] = [
        {
            "at": {"event": "return"},
            "capture": {"replayed": {"read": "start['z_saved']", "type": "int"}},
            "emit": {
                "event": {
                    "name": "finished",
                    "attributes": {"value": {"field": "replayed"}},
                }
            },
        }
    ]
    records = []
    runtime = Lifecycle(records.append)
    entered, resume = Event(), Event()
    payload = {"unused": object(), "saved": 281}
    thread = Thread(target=app.run, args=(payload, entered, resume))
    try:
        activate(runtime, [observation(source)])
        thread.start()
        assert entered.wait(5)
        assert records[0].completion == "started"
        assert fields(records[0]) == {"z_saved": 281}
        payload["saved"] = 282
        resume.set()
        thread.join(5)
        assert records[-1].completion == "complete"
        assert fields(records[-1]) == {"/on/0/capture/replayed": 281}
        assert runtime.drain()["entries"] == runtime.drain()["bytes"] == 0
    finally:
        resume.set()
        if thread.ident is not None:
            thread.join(5)
        assert runtime.close()


def test_ownership_loss_during_commit_disarms_without_clearing_foreign_masks(app):
    records = []
    tool = None
    masks = {}

    def consume(record):
        records.append(record)
        if record.completion_reason == "expired":
            sys.monitoring.free_tool_id(tool)
            sys.monitoring.use_tool_id(tool, "lifecycle-test-foreign")
            # The new owner sets its own masks: 3.14's free_tool_id clears the old ones.
            sys.monitoring.set_local_events(tool, app.run.__code__, masks["local"])
            sys.monitoring.set_events(tool, masks["global"])

    runtime = Lifecycle(consume)
    if not hasattr(runtime._monitor, "_test_clock"):
        runtime.close()
        pytest.skip("deterministic expiry clock is test-surface only")
    baseline = observation(paired(app))
    overlay = replace(
        baseline,
        observation_id="other",
        membership_token="other-member",
        overlay_id="temporary",
    )
    expiry = Expiry("temporary", 1, 100, 100, 0)
    entered, resume = Event(), Event()
    thread = Thread(target=app.run, args=(261, entered, resume))
    try:
        runtime._monitor._test_clock(100)
        prepared = runtime.prepare(
            [baseline, overlay], generation=1, publication_revision=1, expiries=[expiry]
        )
        assert runtime.activate(prepared)
        tool = runtime._installation.tool_id
        mask = sys.monitoring.get_local_events(tool, app.run.__code__)
        global_mask = sys.monitoring.get_events(tool)
        masks.update({"local": mask, "global": global_mask})
        thread.start()
        assert entered.wait(5)
        prepared = runtime.prepare(
            [baseline, overlay], generation=2, publication_revision=2, expiries=[expiry]
        )
        runtime._monitor._test_clock(201)
        assert not runtime.activate(prepared)
        assert runtime.reason == "tool_ownership_lost"
        assert sys.monitoring.get_tool(tool) == "lifecycle-test-foreign"
        assert sys.monitoring.get_local_events(tool, app.run.__code__) == mask
        assert sys.monitoring.get_events(tool) == global_mask
        before = len(records)
        assert app.run(262) == 262
        resume.set()
        thread.join(5)
        assert len(records) == before
        assert runtime.drain()["entries"] == runtime.drain()["plan_bytes"] == 0
        assert not runtime.close()
        assert sys.monitoring.get_tool(tool) == "lifecycle-test-foreign"
        assert sys.monitoring.get_local_events(tool, app.run.__code__) == mask
    finally:
        resume.set()
        thread.join(5)
        # Return only this test's fake foreign slot to the installer for journal cleanup.
        if (
            tool is not None
            and sys.monitoring.get_tool(tool) == "lifecycle-test-foreign"
        ):
            sys.monitoring.free_tool_id(tool)
            sys.monitoring.use_tool_id(tool, runtime._installation._name)
        assert runtime.close()


@pytest.mark.parametrize("remask", [False, True])
def test_a_wrapped_mask_setter_that_loses_the_slot_stops_before_the_next_code(
    app, monkeypatch, remask
):
    """Native sets every code's mask in one loop. A wrapped mask function can run any Python code
    in between, so the installer's ownership check runs before each code: a slot taken during the
    first mask leaves the next code untouched. If the new owner also changes that mask, the
    read-back refuses it, and the check before the refusal still reports the slot as lost."""
    runtime = Lifecycle([].append)
    first = observation(paired(app))
    second = replace(
        observation(paired(app, symbol="recurse", argument="n")),
        observation_id="second",
        membership_token="second-member",
    )
    original = sys.monitoring.set_local_events
    tool = None
    masked = []

    def take_the_slot(tool_id, code, mask):
        masked.append(code)
        original(tool_id, code, mask)
        if len(masked) == 1:
            sys.monitoring.free_tool_id(tool_id)
            sys.monitoring.use_tool_id(tool_id, "lifecycle-test-foreign")
            if remask:
                original(tool_id, code, sys.monitoring.events.CALL)

    try:
        activate(runtime, [])
        tool = runtime._installation.tool_id
        prepared = runtime.prepare([first, second], generation=2, publication_revision=2)
        monkeypatch.setattr(sys.monitoring, "set_local_events", take_the_slot)
        assert not runtime.activate(prepared)
        assert runtime.reason == "tool_ownership_lost"
        assert len(masked) == 1
        assert sys.monitoring.get_tool(tool) == "lifecycle-test-foreign"
    finally:
        monkeypatch.setattr(sys.monitoring, "set_local_events", original)
        if tool is not None and sys.monitoring.get_tool(tool) == "lifecycle-test-foreign":
            sys.monitoring.free_tool_id(tool)
            sys.monitoring.use_tool_id(tool, runtime._installation._name)
        runtime.close()


def test_a_code_released_during_synchronization_runs_nothing_before_the_last_check(
    app, monkeypatch
):
    """Clearing a code the journal alone holds drops its last reference, which runs its weak
    reference callbacks, with CPython's own mask functions in place. The ownership check before
    each code stops the loop once such a callback hands the slot to someone else: no mask is
    written after it."""
    records = []
    runtime = Lifecycle(records.append)
    exec("def gone(n):\n    return n\n", app.__dict__)  # noqa: S102 — a function to drop
    removed = replace(
        observation(paired(app, symbol="gone", argument="n")),
        observation_id="gone",
        membership_token="gone-member",
    )
    kept = observation(paired(app))
    original = sys.monitoring.set_local_events
    gone = [app.gone.__code__]  # In a list, so the test can drop its reference.
    tool = None
    handed = []
    sentinel = sys.monitoring.events.CALL

    def refuse_clearing_gone(tool_id, code, mask):
        if gone and code is gone[0] and not mask:
            raise RuntimeError("host refuses the removal")
        original(tool_id, code, mask)

    def hand_the_slot_over(_):
        handed.append(True)
        sys.monitoring.free_tool_id(tool)
        sys.monitoring.use_tool_id(tool, "lifecycle-test-foreign")
        sys.monitoring.set_local_events(tool, app.run.__code__, sentinel)

    try:
        activate(runtime, [kept, removed])
        tool = runtime._installation.tool_id
        # A refused removal leaves the code journaled after its binding is gone.
        prepared = runtime.prepare([kept], generation=2, publication_revision=2)
        monkeypatch.setattr(sys.monitoring, "set_local_events", refuse_clearing_gone)
        assert runtime.activate(prepared)
        assert runtime.reason == "cleanup_pending"
        monkeypatch.setattr(sys.monitoring, "set_local_events", original)
        assert id(gone[0]) in runtime._installation._codes
        released = weakref.ref(gone[0], hand_the_slot_over)
        gone.clear()
        del app.gone, removed
        assert released() is not None  # The journal's reference is the last.
        # A full synchronization: it clears the stale code first, then checks the kept one.
        prepared = runtime.prepare([kept], generation=3, publication_revision=3)
        assert not runtime.activate(prepared)
        assert handed == [True]
        assert runtime.reason == "tool_ownership_lost"
        assert sys.monitoring.get_tool(tool) == "lifecycle-test-foreign"
        assert sys.monitoring.get_local_events(tool, app.run.__code__) == sentinel
    finally:
        monkeypatch.setattr(sys.monitoring, "set_local_events", original)
        if tool is not None and sys.monitoring.get_tool(tool) == "lifecycle-test-foreign":
            sys.monitoring.set_local_events(tool, app.run.__code__, 0)
            sys.monitoring.free_tool_id(tool)
            sys.monitoring.use_tool_id(tool, runtime._installation._name)
        runtime.close()


def test_a_slot_handed_over_while_turning_on_the_throw_hook_disarms(app, monkeypatch):
    """A queued synchronization can hook a yielding code, then refuse another. Turning on the
    tool's PY_THROW for the first runs `set_events`, which a host can wrap; a slot handed over
    there is reported as lost and disarms, instead of the refusal leaving dispatch active."""
    runtime = Lifecycle([].append)
    tool = None

    class Refusing:
        """The native monitor, with one queued synchronization that hooked a yielding code and
        then refused another."""

        def __init__(self, inner):
            self.inner = inner

        def apply_mask_changes(self, *_):
            return "tool_not_clean", True

        def __getattr__(self, name):
            return getattr(self.inner, name)

    original = sys.monitoring.set_events

    def hand_over(tool_id, events):
        original(tool_id, events)
        sys.monitoring.free_tool_id(tool_id)
        sys.monitoring.use_tool_id(tool_id, "lifecycle-test-foreign")

    try:
        activate(runtime, [observation(paired(app))])
        installation = runtime._installation
        tool = installation.tool_id
        mask = sys.monitoring.get_local_events(tool, app.run.__code__)
        monitor = installation._monitor
        installation._monitor = Refusing(monitor)
        monkeypatch.setattr(sys.monitoring, "set_events", hand_over)
        try:
            assert not installation._sync_lifecycle(full=False)
        finally:
            monkeypatch.setattr(sys.monitoring, "set_events", original)
            installation._monitor = monitor
        assert installation.reason == "tool_ownership_lost"
        assert not installation._lifecycle_ready
        assert sys.monitoring.get_tool(tool) == "lifecycle-test-foreign"
        assert sys.monitoring.get_local_events(tool, app.run.__code__) == mask
        assert not monitor.activate()  # Disarmed.
    finally:
        if tool is not None and sys.monitoring.get_tool(tool) == "lifecycle-test-foreign":
            sys.monitoring.free_tool_id(tool)
            sys.monitoring.use_tool_id(tool, runtime._installation._name)
        runtime.close()


def _synchronizations(runtime, monkeypatch):
    """Record each physical mask synchronization and each mask read `drain` causes."""
    syncs, reads = [], []
    sync = runtime._installation._sync_lifecycle
    read = sys.monitoring.get_local_events
    monkeypatch.setattr(
        runtime._installation,
        "_sync_lifecycle",
        lambda *args, **kwargs: syncs.append(args) or sync(*args, **kwargs),
    )
    monkeypatch.setattr(
        sys.monitoring,
        "get_local_events",
        lambda tool, code: reads.append(code) or read(tool, code),
    )
    return syncs, reads


@pytest.mark.parametrize("count", [1, 40])
def test_idle_drain_reads_no_mask_and_admissions_need_no_mask_work(
    app, monkeypatch, count
):
    records = []
    runtime = Lifecycle(records.append)
    names = ["run"] + [f"extra{index}" for index in range(count - 1)]
    exec(  # noqa: S102
        "".join(f"def {name}(payload): return payload\n" for name in names[1:]),
        app.__dict__,
    )
    items = [
        replace(
            observation(paired(app, symbol=name)),
            observation_id=name,
            definition_id="def-" + name,
            membership_token="member-" + name,
        )
        for name in names
    ]
    try:
        activate(runtime, items)
        assert runtime.drain()["generation"] == 1
        assert len(runtime._installation._codes) == count
        syncs, reads = _synchronizations(runtime, monkeypatch)
        for _ in range(3):
            assert runtime.drain()["generation"] == 1
        # Nothing was tracked at the last synchronization, so calls admitted through the
        # masks it confirmed add no code and retire none.
        assert app.run(7) == 7
        assert runtime.drain()["admitted"] == 1
        assert (syncs, reads) == ([], [])
        assert records[-1].completion == "complete"
    finally:
        monkeypatch.undo()
        assert runtime.close()


def test_replaced_binding_mask_is_retired_by_the_first_drain_after_its_call_ends(
    app, monkeypatch
):
    records = []
    runtime = Lifecycle(records.append)
    entered, resume = Event(), Event()
    first = observation(paired(app))
    second = replace(
        observation(paired(app, symbol="recurse", argument="n")),
        definition_id="recursive",
        membership_token="recursive-member",
    )
    thread = Thread(target=app.run, args=(41, entered, resume))
    try:
        activate(runtime, [first])
        tool = runtime._installation.tool_id
        thread.start()
        assert entered.wait(5)
        activate(runtime, [second], 2)
        assert runtime.drain()["entries"] == 1
        assert len(runtime._installation._codes) == 2
        syncs, _ = _synchronizations(runtime, monkeypatch)
        # Still admitted, nothing moved: no work. Then its call ends.
        assert runtime.drain()["entries"] == 1
        assert syncs == []
        resume.set()
        thread.join(5)
        assert runtime.drain()["entries"] == 0
        assert len(syncs) == 1
        assert list(runtime._installation._codes.values()) == [app.recurse.__code__]
        assert sys.monitoring.get_local_events(tool, app.run.__code__) == 0
        assert records[-1].definition_id == "def-1"
        assert runtime.drain()["entries"] == 0
        assert len(syncs) == 1
    finally:
        monkeypatch.undo()
        resume.set()
        thread.join(5)
        assert runtime.close()


def test_refused_mask_cleanup_is_retried_by_every_drain_until_it_succeeds(
    app, monkeypatch
):
    runtime = Lifecycle(lambda record: None)
    original = sys.monitoring.set_local_events
    first = observation(paired(app))
    second = replace(
        observation(paired(app, symbol="recurse", argument="n")),
        definition_id="recursive",
        membership_token="recursive-member",
    )
    refused = []

    def refuse_old_removal(tool, code, mask):
        if code is app.run.__code__ and mask == 0:
            refused.append(code)
            raise RuntimeError("host refuses cleanup")
        original(tool, code, mask)

    try:
        activate(runtime, [first])
        monkeypatch.setattr(sys.monitoring, "set_local_events", refuse_old_removal)
        prepared = runtime.prepare([second], generation=2, publication_revision=2)
        assert runtime.activate(prepared)
        assert runtime.reason == "cleanup_pending"
        attempts = len(refused)
        for expected in (attempts + 1, attempts + 2):
            assert runtime.drain()["generation"] == 2
            assert len(refused) == expected
            assert len(runtime._installation._codes) == 2
        monkeypatch.setattr(sys.monitoring, "set_local_events", original)
        assert runtime.drain()["generation"] == 2
        assert list(runtime._installation._codes.values()) == [app.recurse.__code__]
        syncs, _ = _synchronizations(runtime, monkeypatch)
        runtime.drain()
        assert syncs == []
    finally:
        monkeypatch.undo()
        assert runtime.close()


def test_losing_the_tool_slot_is_noticed_by_an_idle_drain(app, monkeypatch):
    records = []
    runtime = Lifecycle(records.append)
    original = sys.monitoring.get_tool
    try:
        activate(runtime, [observation(paired(app))])
        tool = runtime._installation.tool_id
        runtime.drain()
        runtime.drain()
        assert runtime._installation.reason is None
        monkeypatch.setattr(
            sys.monitoring,
            "get_tool",
            lambda slot: "foreign" if slot == tool else original(slot),
        )
        runtime.drain()
        assert runtime._installation.reason == "tool_ownership_lost"
        before = len(records)
        app.run(1)
        assert len(records) == before
    finally:
        monkeypatch.setattr(sys.monitoring, "get_tool", original)
        assert runtime.close()


def test_equal_code_objects_are_hooked_and_unhooked_separately(monkeypatch):
    """Two functions compiled from the same text have equal, distinct code objects."""
    text = "def run(payload):\n    return payload\n"
    modules = []
    for name in ("_struct_lifecycle_twin_a", "_struct_lifecycle_twin_b"):
        module = types.ModuleType(name)
        exec(compile(text, "/app/twin.py", "exec"), module.__dict__)  # noqa: S102
        monkeypatch.setitem(sys.modules, name, module)
        modules.append(module)
    first, second = (module.run.__code__ for module in modules)
    assert first == second and first is not second
    records = []
    runtime = Lifecycle(records.append)
    items = [
        replace(
            observation(paired(module)),
            observation_id=module.__name__,
            definition_id="def-" + module.__name__,
            membership_token="member-" + module.__name__,
        )
        for module in modules
    ]
    try:
        activate(runtime, items)
        tool = runtime._installation.tool_id
        runtime.drain()
        assert all(sys.monitoring.get_local_events(tool, code) for code in (first, second))
        assert [module.run(index) for index, module in enumerate(modules)] == [0, 1]
        assert sorted(r.observation_id for r in records if r.completion == "complete") == [
            module.__name__ for module in modules
        ]
        # Dropping one leaves the other hooked, though the two compare equal.
        activate(runtime, items[1:], 2)
        runtime.drain()
        assert sys.monitoring.get_local_events(tool, first) == 0
        assert sys.monitoring.get_local_events(tool, second) != 0
    finally:
        assert runtime.close()
    assert sys.monitoring.get_local_events(tool, second) == 0


def _second(app):
    return replace(
        observation(paired(app, symbol="recurse", argument="n")),
        definition_id="recursive",
        membership_token="recursive-member",
    )


def test_settled_drain_then_refused_cleanup_is_still_retried(app, monkeypatch):
    runtime = Lifecycle(lambda record: None)
    original = sys.monitoring.set_local_events

    def refuse(tool, code, mask):
        if code is app.run.__code__ and mask == 0:
            raise RuntimeError("host refuses cleanup")
        original(tool, code, mask)

    try:
        activate(runtime, [observation(paired(app))])
        runtime.drain()
        runtime.drain()  # Settled before the change.
        tool = runtime._installation.tool_id
        monkeypatch.setattr(sys.monitoring, "set_local_events", refuse)
        prepared = runtime.prepare([_second(app)], generation=2, publication_revision=2)
        assert runtime.activate(prepared)
        monkeypatch.setattr(sys.monitoring, "set_local_events", original)
        runtime.drain()
        assert sys.monitoring.get_local_events(tool, app.run.__code__) == 0
        assert list(runtime._installation._codes.values()) == [app.recurse.__code__]
    finally:
        monkeypatch.undo()
        assert runtime.close()


@pytest.mark.parametrize("dropped_by", ["release", "stop"])
def test_settled_drain_then_dropped_preparation_is_unhooked(app, dropped_by):
    runtime = Lifecycle(lambda record: None)
    try:
        activate(runtime, [observation(paired(app))])
        runtime.drain()
        runtime.drain()
        tool = runtime._installation.tool_id
        prepared = runtime.prepare(
            [observation(paired(app)), _second(app)],
            generation=2,
            publication_revision=2,
        )
        runtime.drain()  # Stages the prepared code's mask.
        assert sys.monitoring.get_local_events(tool, app.recurse.__code__) != 0
        runtime.drain()
        if dropped_by == "release":
            prepared.release()
        else:
            # A stop takes the pending preparation with it, with no release call.
            runtime.stop("work", "inc-1", 1)
        runtime.drain()
        assert sys.monitoring.get_local_events(tool, app.recurse.__code__) == 0
    finally:
        assert runtime.close()


@pytest.mark.parametrize("scenario", ["long_lived_call", "replacement_during_call"])
def test_traffic_beside_a_running_call_needs_no_mask_work(app, monkeypatch, scenario):
    """A synchronization that lands while a call is tracked must not make every later drain,
    with ordinary calls in between, read every mask again."""
    records = []
    runtime = Lifecycle(records.append)
    entered, resume = Event(), Event()
    first = observation(paired(app))
    thread = Thread(target=app.run, args=(41, entered, resume))
    try:
        activate(runtime, [first])
        thread.start()
        assert entered.wait(5)
        if scenario == "replacement_during_call":
            activate(
                runtime,
                [replace(first, definition_id="def-2", membership_token="member-2")],
                2,
            )
        else:
            runtime.prepare([first], generation=2, publication_revision=2).release()
        assert runtime.drain()["entries"] == 1  # Synchronized with the call tracked.
        syncs, reads = _synchronizations(runtime, monkeypatch)
        for value in range(5):
            assert app.run(value) == value
            assert runtime.drain()["entries"] == 1
        assert runtime.drain()["admitted"] == 6
        assert (syncs, reads) == ([], [])
        resume.set()
        thread.join(5)
        assert runtime.drain()["entries"] == 0
        # The replacement runs on the same code, so the call that outlived its binding leaves
        # no mask to retire: native counts the code's users, not its bindings.
        runtime.drain()
        assert syncs == []
        tool = runtime._installation.tool_id
        assert sys.monitoring.get_local_events(tool, app.run.__code__) != 0
    finally:
        monkeypatch.undo()
        resume.set()
        thread.join(5)
        assert runtime.close()


def test_consumer_draining_during_preparation_does_not_hide_the_prepared_code(app):
    """An expiry delivered while native is still preparing reaches the consumer before the new
    bindings are published. A drain from there sees only the old code; the masks for the
    prepared code must still be staged by the next drain."""
    records = []

    def consume(record):
        records.append(record)
        if record.completion_reason == "expired":
            runtime.drain()

    runtime = Lifecycle(consume)
    item = observation(paired(app), overlay_id="temporary")
    expiry = Expiry("temporary", 1, runtime.request_time_ns(), 60_000_000_000, 0)
    entered, resume = Event(), Event()
    thread = Thread(target=app.run, args=(201, entered, resume))
    try:
        prepared = runtime.prepare([item], generation=1, publication_revision=1, expiries=[expiry])
        assert runtime.activate(prepared)
        tool = runtime._installation.tool_id
        thread.start()
        assert entered.wait(5)
        runtime.drain()
        runtime.drain()
        prepared = runtime.prepare(
            [item, _second(app)],
            generation=2,
            publication_revision=2,
            expiries=[replace(expiry, expires_at_unix_ns=0)],
        )
        assert prepared is not None, runtime.reason
        assert [r.completion_reason for r in records if r.completion == "incomplete"] == ["expired"]
        runtime.drain()
        assert sys.monitoring.get_local_events(tool, app.recurse.__code__) != 0
        prepared.release()
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


def _other(app):
    """An observation of its own on `recurse`, beside `work` on `run`."""
    return replace(
        observation(paired(app, symbol="recurse", argument="n")),
        observation_id="other",
        definition_id="recursive",
        membership_token="other-member",
    )


def test_a_change_names_only_what_it_changes_and_the_rest_keeps_its_binding(app):
    records = []
    runtime = Lifecycle(records.append)
    work, other = observation(paired(app)), _other(app)
    try:
        activate(runtime, [work, other])
        tool = runtime._installation.tool_id
        reads = []
        read = sys.monitoring.get_local_events
        sys.monitoring.get_local_events = lambda t, code: reads.append(code) or read(t, code)
        try:
            # Only `work` changes: a new membership. `other` is not named, so it stays.
            prepared = runtime.prepare(
                [replace(work, membership_token="member-2", definition_id="def-2")],
                generation=2,
                publication_revision=2,
                replace=False,
            )
            assert prepared is not None and runtime.activate(prepared), runtime.reason
        finally:
            sys.monitoring.get_local_events = read
        # Its code keeps its hook, so no mask was read or set for a code nothing changed.
        assert app.recurse.__code__ not in reads
        assert app.run(1) == 1 and app.recurse(0) == 0
        by_observation = {r.observation_id: r for r in records if r.completion == "complete"}
        assert by_observation["work"].membership_token == "member-2"
        assert by_observation["work"].generation == 2
        # Prepared by generation 1 and never named since: still generation 1's binding.
        assert by_observation["other"].generation == 1

        # Removing it drops its binding and the mask nothing else needs.
        prepared = runtime.prepare(
            [], generation=3, publication_revision=3, replace=False, removed=["other"]
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        before = len(records)
        assert app.recurse(0) == 0
        assert len(records) == before
        assert sys.monitoring.get_local_events(tool, app.recurse.__code__) == 0
        assert sys.monitoring.get_local_events(tool, app.run.__code__) != 0
    finally:
        assert runtime.close()


def test_a_change_fences_what_it_replaces_before_it_is_activated(app):
    """Preparing a change stops dispatch through the memberships it replaces at once; one
    superseded before activation leaves its observation without a binding until it is sent
    again, and the others untouched."""
    records = []
    runtime = Lifecycle(records.append)
    work, other = observation(paired(app)), _other(app)
    try:
        activate(runtime, [work, other])
        changed = replace(work, membership_token="member-2", definition_id="def-2")
        prepared = runtime.prepare(
            [changed], generation=2, publication_revision=2, replace=False
        )
        assert prepared is not None
        prepared.release()
        before = len(records)
        assert app.run(1) == 1
        assert len(records) == before  # Fenced, and its replacement not active.
        assert app.recurse(0) == 0
        assert len(records) > before  # Untouched.
        activate_change = runtime.prepare(
            [changed], generation=3, publication_revision=3, replace=False
        )
        assert activate_change is not None and runtime.activate(activate_change)
        assert app.run(1) == 1
        assert records[-1].membership_token == "member-2"
    finally:
        assert runtime.close()


def test_a_change_that_names_another_observations_membership_is_refused(app):
    runtime = Lifecycle(lambda record: None)
    work, other = observation(paired(app)), _other(app)
    try:
        activate(runtime, [work, other])
        stolen = replace(other, observation_id="work", incarnation="inc-1")
        assert (
            runtime.prepare([stolen], generation=2, publication_revision=2, replace=False)
            is None
        )
        assert runtime.reason == "invalid_plan"
    finally:
        assert runtime.close()


def test_a_change_whose_commit_fails_gives_back_its_hooks(app):
    """A change prepared, then refused at commit because its target was rebound meanwhile:
    native must not keep counting its bindings as users of the code, or a later re-add of the
    observation is never hooked (capture silently lost)."""
    records = []
    runtime = Lifecycle(records.append)
    work = observation(paired(app))
    try:
        activate(runtime, [work])
        tool = runtime._installation.tool_id
        assert app.run(1) == 1 and records[-1].completion == "complete"

        # A change prepared, then its commit fails: the code was rebound in between.
        prepared = runtime.prepare(
            [replace(work, membership_token="m2", definition_id="d2")],
            generation=2, publication_revision=2, replace=False,
        )
        assert prepared is not None, runtime.reason
        old_code = app.run.__code__
        app.run.__code__ = app.recurse.__code__
        assert not runtime.activate(prepared)
        app.run.__code__ = old_code
        # (no drain here: the next activation synchronizes in full)

        # Remove it: masks fully resynchronized (the failed activation unsettled them).
        prepared = runtime.prepare(
            [], generation=3, publication_revision=3, replace=False, removed=["work"]
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason

        # Add it back: a delta synchronization this time.
        prepared = runtime.prepare(
            [replace(work, membership_token="m3", definition_id="d3")],
            generation=4, publication_revision=4, replace=False,
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        events = sys.monitoring.get_local_events(tool, app.run.__code__)
        before = len(records)
        assert app.run(5) == 5
        for _ in range(3):
            runtime.drain()
        assert app.run(6) == 6
        assert events != 0
        assert len(records) > before
    finally:
        assert runtime.close()


def test_a_failed_commit_leaves_no_stale_hook_once_nothing_is_desired(app):
    """The same accounting, seen from the other side: after failed commits and a removal,
    nothing desired keeps the code hooked."""
    runtime = Lifecycle(lambda r: None)
    work = observation(paired(app))
    try:
        activate(runtime, [work])
        tool = runtime._installation.tool_id
        for generation in (2, 3):
            prepared = runtime.prepare(
                [replace(work, membership_token=f"m{generation}")],
                generation=generation, publication_revision=generation, replace=False,
            )
            old_code = app.run.__code__
            app.run.__code__ = app.recurse.__code__
            assert not runtime.activate(prepared)
            app.run.__code__ = old_code
        # Activation with delta sync after the masks settle again.
        prepared = runtime.prepare([work], generation=4, publication_revision=4, replace=False)
        assert prepared is not None and runtime.activate(prepared)
        runtime.drain()
        prepared = runtime.prepare(
            [], generation=5, publication_revision=5, replace=False, removed=["work"]
        )
        assert prepared is not None and runtime.activate(prepared)
        runtime.drain()
        assert sys.monitoring.get_local_events(tool, app.run.__code__) == 0
    finally:
        assert runtime.close()


def test_a_released_change_leaves_no_binding_nothing_desires(app):
    """A full set without `other` is prepared and released: native no longer desires `other`,
    though its binding is still active. The next activated change, which doesn't name it,
    retires it: no hook, no plan bytes, no capture."""
    records = []
    runtime = Lifecycle(records.append)
    work, other = observation(paired(app)), _other(app)
    try:
        activate(runtime, [work, other])
        tool = runtime._installation.tool_id
        both = runtime.drain()["plan_bytes"]
        prepared = runtime.prepare([work], generation=2, publication_revision=2)
        assert prepared is not None
        prepared.release()
        prepared = runtime.prepare(
            [replace(work, membership_token="member-3", definition_id="def-3")],
            generation=3,
            publication_revision=3,
            replace=False,
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        assert sys.monitoring.get_local_events(tool, app.recurse.__code__) == 0
        assert runtime.drain()["plan_bytes"] < both
        records.clear()
        assert app.recurse(0) == 0
        assert records == []
        assert app.run(1) == 1
        assert records[-1].membership_token == "member-3"
    finally:
        assert runtime.close()


def test_a_released_change_retires_only_the_memberships_it_left_undesired(app):
    """`work` has a baseline membership on `run` and an overlay one on `recurse`. A change
    naming it with the baseline only is released; the next activated change retires the overlay
    binding and keeps the baseline one."""
    from struct_sdk_native.lifecycle import Expiry

    records = []
    runtime = Lifecycle(records.append)
    work = observation(paired(app))
    overlay = replace(
        _other(app),
        observation_id="work",
        membership_token="overlay-member",
        definition_id="overlay-def",
        overlay_id="ov",
    )
    try:
        expiry = Expiry("ov", 1, runtime.request_time_ns(), 10**18, 0)
        prepared = runtime.prepare(
            [work, overlay], generation=1, publication_revision=1, expiries=[expiry]
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        # The overlay and `third` have the same plan: retiring one for the other keeps this.
        before = runtime.drain()["plan_bytes"]
        prepared = runtime.prepare([work], generation=2, publication_revision=2, replace=False)
        assert prepared is not None
        prepared.release()
        third = replace(
            _other(app), observation_id="third", membership_token="third-member", definition_id="third-def"
        )
        prepared = runtime.prepare([third], generation=3, publication_revision=3, replace=False)
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        assert runtime.drain()["plan_bytes"] < before * 5 // 4
        records.clear()
        assert app.recurse(0) == 0
        assert {r.membership_token for r in records} == {"third-member"}
        assert app.run(1) == 1
        assert records[-1].membership_token == work.membership_token
    finally:
        assert runtime.close()
