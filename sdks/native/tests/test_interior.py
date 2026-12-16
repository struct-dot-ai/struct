"""Compiled SIL -> actual installed native point calls -> A6 ownership and safe reads."""

import asyncio
import contextvars
import json
import sys
import types
from dataclasses import replace

import pytest
from struct_sdk_native import plans, sil
from struct_sdk_native.lifecycle import Lifecycle, Observation

if not sil.compiler_status().available:
    pytest.skip("needs the compiled module", allow_module_level=True)

from struct_sdk_native._native import Discovery

SOURCE = """\
def run(error):
    try:
        raise error
    except ValueError as caught:
        seen = caught
        return seen

async def fetch(request):
    try:
        body = await request.body()
    except ValueError:
        return "caught"
    return body
"""


@pytest.fixture
def app(tmp_path):
    path = tmp_path / "app.py"
    path.write_text(SOURCE)
    module = types.ModuleType("_struct_interior_fixture")
    exec(compile(SOURCE, str(path), "exec", dont_inherit=True), module.__dict__)  # noqa: S102 — fixed synthetic host
    sys.modules[module.__name__] = module
    yield module
    del sys.modules[module.__name__]


def definition(app, event="except"):
    at = (
        {"event": event, "handler": {"source": "ValueError"}}
        if event == "except"
        else {
            "event": event,
            "operation": {
                "kind": "await_assignment",
                "call": "request.body",
                "assign_to": "body",
            },
        }
    )
    capture = (
        {"type": {"read": "exception.type", "type": "string"}}
        if event == "except"
        else {
            "body": {"read": "locals['body']", "type": "string"},
        }
    )
    return {
        "target": {
            "module": app.__name__,
            "symbol": "run" if event == "except" else "fetch",
        },
        "at": at,
        "capture": capture,
        "emit": {
            "event": {
                "name": "test.point",
                "attributes": {k: {"field": k} for k in capture},
            }
        },
    }


def observation(source, name="work"):
    compiled = sil.compile_definition(json.dumps(source).encode())
    lowered = plans.lower(compiled)
    assert lowered.reason is None, lowered.reason
    selected = Discovery().run([(name, True, [source])])[0]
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
    prepared = runtime.prepare(
        items, generation=generation, publication_revision=generation
    )
    assert prepared is not None, runtime.reason
    assert runtime.activate(prepared), runtime.reason


def values(record):
    return {name: (value, state) for name, value, state, _ in record.capture.fields}


def test_native_handler_multiple_owners_stop_and_retirement(app):
    records = []
    original = app.run.__code__
    runtime = Lifecycle(records.append)
    try:
        first = observation(definition(app), "first")
        second = observation(definition(app), "second")
        activate(runtime, [first, second])
        assert app.run.__code__ is not original
        error = ValueError("host")
        assert app.run(error) is error
        assert [r.observation_id for r in records] == ["first", "second"]
        assert all(values(r) == {"type": ("ValueError", "valid")} for r in records)
        runtime.stop("first", "inc", 1)
        records.clear()
        assert app.run(error) is error
        assert [r.observation_id for r in records] == ["second"]
        activate(runtime, [], 2)
        assert app.run.__code__ is original
        records.clear()
        assert app.run(error) is error
        assert not records
    finally:
        assert runtime.close()
    assert app.run.__code__ is original


def test_native_await_points_preserve_results_exception_and_context(app):
    records = []
    runtime = Lifecycle(records.append)
    host = contextvars.ContextVar("host", default="request")
    error = ValueError("same")

    class Request:
        async def body(self):
            await asyncio.sleep(0)
            assert host.get() == "request"
            if failing:
                raise error
            return "value"

    try:
        activate(
            runtime,
            [
                observation(definition(app, event), event)
                for event in ("before", "after")
            ],
        )
        failing = False
        assert asyncio.run(app.fetch(Request())) == "value"
        assert [r.capture.event for r in records] == ["before", "after"]
        assert values(records[0]) == {"body": (None, "missing")}
        assert values(records[1]) == {"body": ("value", "valid")}
        records.clear()
        failing = True
        assert asyncio.run(app.fetch(Request())) == "caught"
        assert [r.capture.event for r in records] == ["before"]
        assert host.get() == "request"
    finally:
        assert runtime.close()


def test_release_and_staging_failure_restore_original_code(app, monkeypatch):
    original = app.run.__code__
    records = []
    runtime = Lifecycle(records.append)
    try:
        item = observation(definition(app))
        prepared = runtime.prepare([item], generation=1, publication_revision=1)
        prepared.release()
        assert app.run.__code__ is original
        prepared = runtime.prepare([item], generation=2, publication_revision=2)
        monkeypatch.setattr(runtime._installation, "_sync_lifecycle", lambda *a: False)
        assert not runtime.activate(prepared)
        assert app.run.__code__ is original
        error = ValueError("host")
        assert app.run(error) is error
        assert not records
    finally:
        assert runtime.close()


def test_foreign_edit_is_never_undone(app):
    runtime = Lifecycle(lambda record: None)
    activate(runtime, [observation(definition(app))])
    foreign = app.run.__code__.replace()
    app.run.__code__ = foreign
    assert runtime.close()
    assert app.run.__code__ is foreign


def test_consumer_own_failure_is_contained_and_the_hosts_interrupt_reaches_the_host(app, capsys):
    """At an interior point, the consumer's own failure is contained and counted; a Ctrl-C raised
    while it runs is the host's and reaches the observed call."""

    def broken(record):
        raise RuntimeError("the consumer's own")

    runtime = Lifecycle(broken)
    try:
        activate(runtime, [observation(definition(app))])
        error = ValueError("host")
        assert app.run(error) is error
        assert runtime.faults > 0
        assert capsys.readouterr().err == ""
    finally:
        assert runtime.close()

    interrupt = KeyboardInterrupt()

    def interrupted(record):
        raise interrupt

    runtime = Lifecycle(interrupted)
    try:
        activate(runtime, [observation(definition(app))])
        with pytest.raises(KeyboardInterrupt) as caught:
            app.run(ValueError("host"))
        assert caught.value is interrupt
        assert runtime.faults == 0
    finally:
        assert runtime.close()


def test_reselection_uses_original_code_and_changed_source_refuses(app):
    runtime = Lifecycle(lambda record: None)
    try:
        original = observation(definition(app))
        activate(runtime, [original])
        selected = observation(definition(app))
        assert selected.code_generation == original.code_generation
        activate(
            runtime,
            [replace(selected, definition_id="edited", membership_token="edited")],
            2,
        )
        from pathlib import Path

        Path(app.run.__code__.co_filename).write_text(
            SOURCE.replace("seen = caught", "seen = None")
        )
        report = Discovery().run([("work", True, [definition(app)])])[
            0
        ]
        assert report.outcome == "unavailable"
        assert report.code == "source_code_mismatch"
    finally:
        assert runtime.close()


def test_staging_rechecks_exact_physical_code_before_publication(app, monkeypatch):
    runtime = Lifecycle(lambda record: None)
    try:
        before = observation(definition(app, "before"), "before")
        after = observation(definition(app, "after"), "after")
        activate(runtime, [before])
        old_code = app.fetch.__code__
        sync = runtime._installation._sync_lifecycle

        def replace_before_commit(*args, **kwargs):
            app.fetch.__code__ = old_code
            return sync(*args, **kwargs)

        monkeypatch.setattr(
            runtime._installation, "_sync_lifecycle", replace_before_commit
        )
        prepared = runtime.prepare(
            [before, after], generation=2, publication_revision=2
        )
        assert prepared is not None
        assert not runtime.activate(prepared)
        assert app.fetch.__code__ is old_code
    finally:
        assert runtime.close()


def test_a_function_that_cannot_be_rewritten_is_refused_alone_and_nothing_is_assigned(
    app, monkeypatch
):
    """One function's rewrite is refused (staging's reordered locals): every other function still
    assembles, but no code is assigned at all. Activation keeps no generic reason; it names each
    interior target of the refused function, with the refusal's reason, so the installer can
    install the rest without it. The next activation, without that membership, installs."""
    from struct_sdk_native import rewriter
    from struct_sdk_native.source_proof import Refusal

    run, fetch = app.run.__code__, app.fetch.__code__
    insert = rewriter.insert
    assembled = []

    def refuse_run(original, points, callback):
        assembled.append(original.co_name)
        if original is run:
            raise Refusal("source_unverifiable")
        return insert(original, points, callback)

    monkeypatch.setattr(rewriter, "insert", refuse_run)
    runtime = Lifecycle(lambda record: None)
    try:
        handler = observation(definition(app), "handler")
        after = observation(definition(app, "after"), "after")
        prepared = runtime.prepare(
            [handler, after], generation=1, publication_revision=1
        )
        assert prepared is not None
        assert not runtime.activate(prepared)
        assert sorted(assembled) == ["fetch", "run"]
        assert runtime.reason is None
        assert [
            (module, symbol, tuple(code), reason)
            for module, symbol, code, reason in runtime.refused_targets
        ] == [(app.__name__, "run", tuple(handler.code_generation), "source_unverifiable")]
        assert app.run.__code__ is run and app.fetch.__code__ is fetch
        activate(runtime, [after], 2)
        assert runtime.refused_targets == []
        assert app.fetch.__code__ is not fetch and app.run.__code__ is run
    finally:
        assert runtime.close()


def test_a_native_registration_refusal_refuses_its_function_alone(app, monkeypatch):
    """Native refuses with a plain `ValueError` naming the reason (`register_rewrite`'s
    `capacity_rejected`): at that native call it is a refusal of that function, as before."""
    from struct_sdk_native import _native

    run = app.run.__code__
    register = _native.register_rewrite

    def full(original, rewritten, charge, budget):
        if original is run:
            raise ValueError("capacity_rejected")
        return register(original, rewritten, charge, budget)

    monkeypatch.setattr(_native, "register_rewrite", full)
    runtime = Lifecycle(lambda record: None)
    try:
        handler = observation(definition(app), "handler")
        after = observation(definition(app, "after"), "after")
        prepared = runtime.prepare(
            [handler, after], generation=1, publication_revision=1
        )
        assert prepared is not None and not runtime.activate(prepared)
        assert runtime.reason is None
        assert [(s, r) for _, s, _, r in runtime.refused_targets] == [
            ("run", "capacity_rejected")
        ]
        assert app.run.__code__ is run
    finally:
        assert runtime.close()


@pytest.mark.parametrize(
    ("raised", "reason"),
    [
        ("limit_exceeded", "limit_exceeded"),
        ("cleanup_pending", "cleanup_pending"),
        ("not a reason", "install_failed"),
        (RuntimeError("host detail"), "install_failed"),
        # A host's exception whose text is a refusal reason (an audit hook on the code setter,
        # say) is still not a refusal.
        (ValueError("capacity_rejected"), "install_failed"),
        (ValueError("cleanup_pending"), "install_failed"),
    ],
)
def test_a_failed_activation_keeps_the_refusals_own_reason(
    app, monkeypatch, raised, reason
):
    """A change that fails as a whole reports its refusal's own reason, not a bare
    `install_failed`; anything that isn't a refusal (a host's exception, whatever its text) never
    reaches it."""
    from struct_sdk_native import rewriter
    from struct_sdk_native.source_proof import Refusal

    def fail(self, observations, allowed=None):
        raise Refusal(raised) if isinstance(raised, str) else raised

    monkeypatch.setattr(rewriter.CodeOwner, "stage", fail)
    runtime = Lifecycle(lambda record: None)
    try:
        prepared = runtime.prepare(
            [observation(definition(app))], generation=1, publication_revision=1
        )
        assert prepared is not None
        assert not runtime.activate(prepared)
        assert runtime.reason == reason and runtime.refused_targets == []
    finally:
        assert runtime.close()


def test_standalone_boundary_primitive_refuses_interior_plan(app):
    from struct_sdk_native import _native

    item = observation(definition(app))
    with pytest.raises(ValueError, match="unsupported_capability"):
        _native.BoundaryMonitor(
            [(item.plan, item.code_generation)],
            lambda record: None,
            _native.BoundaryFaults(),
        )


@pytest.mark.parametrize("change", ["stop", "retire", "close", "replace"])
def test_suspended_frame_obeys_current_logical_owner(app, change):
    records = []
    runtime = Lifecycle(records.append)
    item = observation(definition(app, "after"))
    original = app.fetch.__code__
    activate(runtime, [item])

    async def scenario():
        entered = asyncio.Event()
        resume = asyncio.Event()

        class Request:
            async def body(self):
                entered.set()
                await resume.wait()
                return "value"

        task = asyncio.create_task(app.fetch(Request()))
        await entered.wait()
        if change == "stop":
            runtime.stop("work", "inc", 1)
        elif change == "retire":
            activate(runtime, [], 2)
            assert app.fetch.__code__ is original
        elif change == "close":
            assert runtime.close()
            assert app.fetch.__code__ is original
        else:
            activate(
                runtime, [replace(item, definition_id="new", membership_token="new")], 2
            )
        resume.set()
        assert await task == "value"

    try:
        asyncio.run(scenario())
        if change == "replace":
            assert [r.definition_id for r in records] == ["new"]
            assert values(records[0]) == {"body": ("value", "valid")}
        else:
            assert records == []
    finally:
        assert runtime.close()


def test_await_cancellation_preserves_exception_object_and_skips_after(app):
    records = []
    runtime = Lifecycle(records.append)
    error = asyncio.CancelledError("host cancellation")

    class Request:
        async def body(self):
            await asyncio.sleep(0)
            raise error

    try:
        activate(
            runtime,
            [
                observation(definition(app, event), event)
                for event in ("before", "after")
            ],
        )
        with pytest.raises(asyncio.CancelledError) as caught:
            asyncio.run(app.fetch(Request()))
        assert caught.value is error
        assert [r.capture.event for r in records] == ["before"]
    finally:
        assert runtime.close()


@pytest.mark.parametrize(
    "operation", ["release", "activate", "supersede", "failed-supersede", "close"]
)
def test_prepared_tokens_release_observation_ownership(app, operation):
    runtime = Lifecycle(lambda record: None)
    item = observation(definition(app))
    baseline = sys.getrefcount(item)
    try:
        pending = runtime.prepare([item], generation=1, publication_revision=1)
        if operation == "release":
            pending.release()
        elif operation == "activate":
            assert runtime.activate(pending)
        elif operation == "close":
            assert runtime.close()
        elif operation == "failed-supersede":
            assert (
                runtime.prepare(
                    [replace(item, code_generation=(0, 0))],
                    generation=2,
                    publication_revision=2,
                )
                is None
            )
        else:
            newer = runtime.prepare([], generation=2, publication_revision=2)
            assert newer is not None
        assert sys.getrefcount(item) == baseline
    finally:
        assert runtime.close()


@pytest.mark.parametrize("terminal", ["return", "unwind"])
def test_mixed_pair_and_interior_suppressed_terminal_releases_invocation(app, terminal):
    import hashlib
    from pathlib import Path

    from struct_sdk_native.lifecycle import suppress_capture
    from test_lifecycle import paired

    source = (
        SOURCE
        + "\ndef mixed(payload, callback, error=None):\n    callback()\n    if error is not None:\n        raise error\n    return payload\n"
    )
    path = Path(app.run.__code__.co_filename)
    path.write_text(source)
    exec(compile(source, str(path), "exec", dont_inherit=True), app.__dict__)  # noqa: S102
    location = {
        "target": {"module": app.__name__, "symbol": "mixed"},
        "at": {
            "event": "location",
            "location": {
                "line": source.splitlines().index("    callback()") + 1,
                "column": 4,
                "source_digest": "sha256:"
                + hashlib.sha256(source.encode()).hexdigest(),
            },
        },
        "emit": {"event": {"name": "point"}},
    }
    records = []
    runtime = Lifecycle(records.append)
    guard = suppress_capture()
    try:
        activate(
            runtime,
            [
                observation(paired(app, symbol="mixed"), "pair"),
                observation(location, "point"),
            ],
        )
        error = ValueError("host") if terminal == "unwind" else None
        try:
            try:
                assert app.mixed(7, guard.__enter__, error) == 7
            except ValueError as caught:
                assert caught is error
        finally:
            guard.__exit__(None, None, None)
        assert runtime.drain()["entries"] == 0
        records.clear()
        assert app.mixed(99, lambda: None) == 99
        completed = [r for r in records if r.completion == "complete"]
        assert len(completed) == 1
        assert {name: value for name, value, _, _ in completed[0].capture.fields}[
            "/on/0/capture/saved"
        ] == 99
    finally:
        assert runtime.close()


def test_standalone_boundary_and_rewrite_refuse_mixed_ownership(app):
    from struct_sdk_native.monitoring import BoundaryRequest, Installation

    item = observation(definition(app))
    original = app.run.__code__
    boundary = Installation()
    captures = []
    request = BoundaryRequest(
        app.__name__, "run", item.code_generation, {"enter": (), "return": ()}
    )
    runtime = Lifecycle(lambda record: None)
    try:
        assert boundary.install([request], captures.append)
        pending = runtime.prepare([item], generation=1, publication_revision=1)
        assert not runtime.activate(pending)
        assert app.run.__code__ is original
        error = ValueError("host")
        assert app.run(error) is error
        assert [c.event for c in captures] == ["enter", "return"]
        assert boundary.remove()
        activate(runtime, [item], 2)
        assert not boundary.install([request], captures.append)
        assert app.run(error) is error
    finally:
        assert boundary.remove()
        assert runtime.close()


@pytest.mark.parametrize("failure", ["mask", "commit"])
def test_failed_replacement_preserves_committed_boundary_masks(
    app, monkeypatch, failure
):
    import hashlib

    from test_lifecycle import paired

    records = []
    runtime = Lifecycle(records.append)
    original = app.run.__code__
    pair = observation(paired(app, argument="error"), "pair")
    handler = observation(definition(app), "handler")
    extra = definition(app)
    extra["at"] = {
        "event": "location",
        "location": {
            "line": 5,
            "column": 8,
            "source_digest": "sha256:" + hashlib.sha256(SOURCE.encode()).hexdigest(),
        },
    }
    extra.pop("capture")
    extra["emit"] = {"event": {"name": "extra"}}
    try:
        activate(runtime, [pair, handler])
        committed = app.run.__code__
        api = sys.monitoring
        tool = runtime._installation.tool_id
        mask = api.get_local_events(tool, committed)
        assert mask
        pending = runtime.prepare(
            [pair, handler, observation(extra, "extra")],
            generation=2,
            publication_revision=2,
        )
        actual_set = api.set_local_events

        def fail_new_mask(tool_id, code, events):
            if code is not original and code is not committed and events:
                if failure == "mask":
                    raise RuntimeError("refuse replacement mask")
                runtime._monitor.release(pending.generation)
            actual_set(tool_id, code, events)

        with monkeypatch.context() as patch:
            patch.setattr(api, "set_local_events", fail_new_mask)
            assert not runtime.activate(pending)
        assert app.run.__code__ is committed
        assert api.get_local_events(tool, committed) == mask
        error = ValueError("host")
        assert app.run(error) is error
        assert any(
            r.observation_id == "pair" and r.completion == "complete" for r in records
        )
        assert any(r.observation_id == "handler" for r in records)
        assert not any(r.observation_id == "extra" for r in records)
        assert runtime.drain()["entries"] == 0
    finally:
        assert runtime.close()


def test_successful_replacement_releases_obsolete_rollback_code(app):
    import hashlib
    import weakref

    runtime = Lifecycle(lambda record: None)
    item = observation(definition(app))
    extra = definition(app)
    extra["at"] = {
        "event": "location",
        "location": {
            "line": 5,
            "column": 8,
            "source_digest": "sha256:" + hashlib.sha256(SOURCE.encode()).hexdigest(),
        },
    }
    extra.pop("capture")
    extra["emit"] = {"event": {"name": "extra"}}
    try:
        activate(runtime, [item])
        previous = weakref.ref(app.run.__code__)
        activate(runtime, [item, observation(extra, "extra")], 2)
        assert previous() is None
    finally:
        assert runtime.close()


def test_closed_handle_releases_its_final_target(app):
    import gc
    import weakref

    runtime = Lifecycle(lambda record: None)
    try:
        activate(runtime, [observation(definition(app))])
        target = weakref.ref(app.run)
        del app.run
        assert runtime.close()
        gc.collect()
        assert target() is None
    finally:
        assert runtime.close()


def test_rewrite_by_another_lifecycle_keeps_this_lifecycles_masks_on_the_live_code(app):
    """Lifecycle A pairs calls of a function; lifecycle B then adds an interior point to it,
    which puts rewritten code on the function. A's masks must follow at its next drain, though
    nothing about A changed."""
    pair = {
        "target": {"module": app.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}},
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": "return"},
                "capture": {},
                "emit": {"event": {"name": "pair.returned"}},
            }
        ],
    }
    paired, interior = [], []
    first, second = Lifecycle(paired.append), Lifecycle(interior.append)
    original = app.run.__code__
    error = ValueError("host")

    def completed():
        return [r for r in paired if r.completion == "complete"]

    try:
        activate(first, [observation(pair, "pair")])
        first.drain()
        first.drain()  # Settled: nothing tracked, nothing to do.
        assert app.run(error) is error
        assert len(completed()) == 1

        activate(second, [observation(definition(app), "point")])
        rewritten = app.run.__code__
        assert rewritten is not original
        first.drain()
        assert sys.monitoring.get_local_events(first._installation.tool_id, rewritten)
        assert app.run(error) is error
        assert len(completed()) == 2
        assert [r.observation_id for r in interior] == ["point"]

        activate(second, [], 2)
        assert app.run.__code__ is original
        first.drain()
        assert app.run(error) is error
        assert len(completed()) == 3
        assert not sys.monitoring.get_local_events(first._installation.tool_id, rewritten)
    finally:
        assert second.close()
        assert first.close()


@pytest.mark.parametrize(
    "case",
    [
        "both_removed",
        "pair_kept",
        "pair_stopped",
        "pair_kept_then_other_activated",
        "pair_kept_ends_during_activation",
    ],
)
def test_rewritten_code_a_running_call_holds_loses_its_mask_when_the_call_ends(app, case):
    """An interior point on `run` is removed while a paired call runs the rewritten code: with
    the pair (both removed), without it (the pair stays installed, so the original code's hook
    need doesn't change), or after the pair was stopped (its call waits for terminal cleanup),
    or with the pair kept and an unrelated change activated (not a drain) before the call ends,
    or ending while that activation synchronizes.
    The undo puts the original code back; once the call ends, nothing needs the rewritten code,
    and the next drain clears its mask."""
    from threading import Event, Thread

    pair = {
        "target": {"module": app.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}},
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": "return"},
                "capture": {},
                "emit": {"event": {"name": "pair.returned"}},
            }
        ],
    }
    entered, resume = Event(), Event()

    class Blocking(ValueError):
        def __init__(self):
            entered.set()
            resume.wait(5)

    runtime = Lifecycle(lambda record: None)
    thread = Thread(target=app.run, args=(Blocking,))
    try:
        activate(runtime, [observation(definition(app), "point"), observation(pair, "pair")])
        runtime.drain()
        rewritten = app.run.__code__
        tool = runtime._installation.tool_id
        assert sys.monitoring.get_local_events(tool, rewritten)
        thread.start()
        assert entered.wait(5)
        if case == "pair_stopped":
            runtime.stop("pair", "inc", 1)
        removed = ["point"] if case.startswith("pair_kept") else ["point", "pair"]
        removal = runtime.prepare(
            [], generation=2, publication_revision=2, replace=False, removed=removed
        )
        assert removal is not None and runtime.activate(removal), runtime.reason
        assert app.run.__code__ is not rewritten
        if case.startswith("pair_kept_"):
            installation = runtime._installation
            sync = installation._sync_lifecycle

            def ending(*args, **kwargs):
                result = sync(*args, **kwargs)
                if case == "pair_kept_ends_during_activation":
                    resume.set()
                    thread.join(5)
                return result

            installation._sync_lifecycle = ending
            other = runtime.prepare(
                [_fetch_pair(app, "other")], generation=3, publication_revision=3, replace=False
            )
            try:
                assert other is not None and runtime.activate(other), runtime.reason
            finally:
                installation._sync_lifecycle = sync
        else:
            runtime.drain()
        resume.set()
        thread.join(5)
        runtime.drain()
        runtime.drain()
        assert not sys.monitoring.get_local_events(tool, rewritten)
    finally:
        resume.set()
        thread.join(5)
        assert runtime.close()


def _pair(module):
    """A start/end pair on ``module.run`` that emits one event at return."""
    return {
        "target": {"module": module.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}},
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": "return"},
                "capture": {},
                "emit": {"event": {"name": "pair.returned"}},
            }
        ],
    }


def test_functions_sharing_one_original_code_keep_their_own_rewrite_hooked(tmp_path):
    """One module's code run into two namespaces gives two `run` functions with one original
    code object. Another lifecycle rewrites only the second; pairs on both hook the code each
    runs: the original on the first, the rewritten code on the second."""
    path = tmp_path / "shared.py"
    path.write_text(SOURCE)
    compiled = compile(SOURCE, str(path), "exec", dont_inherit=True)
    modules = []
    paired, interior = [], []
    first, second = Lifecycle(paired.append), Lifecycle(interior.append)
    try:
        for index in range(2):
            module = types.ModuleType(f"_struct_interior_shared_{index}")
            exec(compiled, module.__dict__)  # noqa: S102 — fixed synthetic host
            sys.modules[module.__name__] = module
            modules.append(module)
        original = modules[0].run.__code__
        assert modules[1].run.__code__ is original
        activate(second, [observation(definition(modules[1]), "point")])
        assert modules[0].run.__code__ is original
        assert modules[1].run.__code__ is not original
        activate(first, [observation(_pair(module), f"pair-{i}") for i, module in enumerate(modules)])
        first.drain()
        tool = first._installation.tool_id
        assert all(sys.monitoring.get_local_events(tool, m.run.__code__) for m in modules)
        # The rewritten function's own hooks run the pairs. (Both pairs bind the one original
        # code, so a call of either function runs both of them.)
        error = ValueError("host")
        assert modules[1].run(error) is error
        assert len([r for r in paired if r.completion == "complete"]) == 2
        assert len(interior) == 1
    finally:
        for module in modules:
            sys.modules.pop(module.__name__, None)
        assert second.close()
        assert first.close()


def test_rewritten_code_across_many_large_modules_is_hooked(tmp_path):
    """Another lifecycle's interior points put rewritten code on `run` in 64 of 128 modules of
    2,000 names each. Pairs then activated on all 128 hook the code that runs in every module:
    the rewritten code in the 64 (found by one look whose namespaces together pass one discovery
    budget, `discovery_state.rs:DEFAULT_BUDGET`, 100,000 entries) and the original in the rest."""
    modules = []
    paired, interior = [], []
    first, second = Lifecycle(paired.append), Lifecycle(interior.append)
    try:
        for index in range(128):
            path = tmp_path / f"wide_{index}.py"
            path.write_text(SOURCE)
            module = types.ModuleType(f"_struct_interior_wide_{index}")
            exec(compile(SOURCE, str(path), "exec", dont_inherit=True), module.__dict__)  # noqa: S102 — fixed synthetic host
            module.__dict__.update({f"name_{n}": n for n in range(2_000)})
            sys.modules[module.__name__] = module
            modules.append(module)
        rewritten_modules = modules[::2]
        # The look reaches only the rewritten targets, and their namespaces alone pass one budget.
        assert sum(len(module.__dict__) for module in rewritten_modules) > 100_000
        originals = [module.run.__code__ for module in modules]
        activate(
            second,
            [
                observation(definition(module), f"point-{i}")
                for i, module in enumerate(rewritten_modules)
            ],
        )
        for index, module in enumerate(modules):
            assert (module.run.__code__ is originals[index]) == (index % 2 == 1)
        activate(first, [observation(_pair(module), f"pair-{i}") for i, module in enumerate(modules)])
        first.drain()
        tool = first._installation.tool_id
        running = [module.run.__code__ for module in modules]
        assert [
            i for i, code in enumerate(running) if not sys.monitoring.get_local_events(tool, code)
        ] == []
        error = ValueError("host")
        for module in modules:
            assert module.run(error) is error
        assert len([r for r in paired if r.completion == "complete"]) == 128
        assert len(interior) == 64
    finally:
        for module in modules:
            sys.modules.pop(module.__name__, None)
        assert second.close()
        assert first.close()


def test_a_change_on_a_function_another_lifecycle_rewrote_hooks_the_code_it_runs(app):
    """Lifecycle B's interior point puts rewritten code on `run` before lifecycle A settles. A
    change A then makes on `run` names only its original code, so A synchronizes every mask:
    a removal clears the rewritten code's mask too, and an addition hooks the code that runs."""
    pair = {
        "target": {"module": app.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}},
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": "return"},
                "capture": {},
                "emit": {"event": {"name": "pair.returned"}},
            }
        ],
    }
    paired, interior = [], []
    first, second = Lifecycle(paired.append), Lifecycle(interior.append)
    error = ValueError("host")

    def completed():
        return [r for r in paired if r.completion == "complete"]

    try:
        activate(second, [observation(definition(app), "point")])
        rewritten = app.run.__code__
        activate(first, [observation(pair, "pair")])
        first.drain()
        tool = first._installation.tool_id
        assert sys.monitoring.get_local_events(tool, rewritten)
        assert app.run(error) is error
        assert len(completed()) == 1

        removal = first.prepare(
            [], generation=2, publication_revision=2, replace=False, removed=["pair"]
        )
        assert removal is not None and first.activate(removal), first.reason
        assert not sys.monitoring.get_local_events(tool, rewritten)
        assert app.run(error) is error
        assert len(completed()) == 1

        addition = first.prepare(
            [replace(observation(pair, "pair"), membership_token="again")],
            generation=3,
            publication_revision=3,
            replace=False,
        )
        assert addition is not None and first.activate(addition), first.reason
        assert app.run.__code__ is rewritten
        assert sys.monitoring.get_local_events(tool, rewritten)
        assert app.run(error) is error
        assert len(completed()) == 2
    finally:
        assert second.close()
        assert first.close()


def test_a_change_in_a_new_scope_drops_the_old_scopes_interior_points(app):
    """Native replaces the whole desired set when the scope changes, even for a change that
    doesn't say ``replace``; the code owner must not keep rewriting for the old scope."""
    records = []
    runtime = Lifecycle(records.append)
    original = app.run.__code__
    try:
        prepared = runtime.prepare(
            [observation(definition(app), "point")],
            generation=1,
            publication_revision=1,
            scope_incarnation="old",
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        assert app.run.__code__ is not original
        prepared = runtime.prepare(
            [],
            generation=2,
            publication_revision=1,
            scope_incarnation="new",
            replace=False,
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        assert app.run.__code__ is original
        assert runtime._monitor.desired_interiors() == []
    finally:
        assert runtime.close()


def test_cleanup_undoes_the_rewrites_of_what_native_still_desires(app):
    runtime = Lifecycle(lambda record: None)
    original = app.run.__code__
    activate(runtime, [observation(definition(app), "point")])
    assert runtime._monitor.desired_interiors()
    assert app.run.__code__ is not original
    assert runtime.close()
    assert app.run.__code__ is original


def test_a_released_preparation_keeps_what_native_still_desires(app):
    """Native's desired set takes a change at `prepare`, whether or not it is activated. A full
    set with interior point A is prepared and released; an unrelated change then activated must
    still rewrite for A, which native keeps selected, or its capture silently stops."""
    pair = {
        "target": {"module": app.__name__, "symbol": "fetch"},
        "start": {"at": {"event": "enter"}},
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": "return"},
                "capture": {},
                "emit": {"event": {"name": "pair.returned"}},
            }
        ],
    }
    records = []
    runtime = Lifecycle(records.append)
    original = app.run.__code__
    error = ValueError("host")
    point = observation(definition(app), "point")
    try:
        activate(runtime, [point])
        rewritten = app.run.__code__
        assert rewritten is not original
        prepared = runtime.prepare([point], generation=2, publication_revision=2)
        assert prepared is not None
        prepared.release()
        other = replace(observation(pair, "other"), membership_token="other-member")
        prepared = runtime.prepare(
            [other], generation=3, publication_revision=3, replace=False
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        assert app.run.__code__ is rewritten
        records.clear()
        assert app.run(error) is error
        assert [r.observation_id for r in records] == ["point"]
    finally:
        assert runtime.close()


def _fetch_pair(app, name):
    pair = {
        "target": {"module": app.__name__, "symbol": "fetch"},
        "start": {"at": {"event": "enter"}},
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": "return"},
                "capture": {},
                "emit": {"event": {"name": "pair.returned"}},
            }
        ],
    }
    return replace(observation(pair, name), membership_token=name + "-member")


def _reload_run(app):
    namespace = {}
    exec(compile(SOURCE, app.__file__ if hasattr(app, "__file__") else "<app>", "exec"), namespace)  # noqa: S102 — fixed synthetic host
    app.run.__code__ = namespace["run"].__code__


def test_a_failed_preparation_leaves_what_native_took_into_its_desired_set(app):
    """Native takes a change into its desired set before it resolves the change's targets. A
    change removing interior point A that then fails must still drop A here, or a later change
    has the code owner look at A's target, which may have been reloaded meanwhile."""
    runtime = Lifecycle(lambda record: None)
    try:
        activate(runtime, [observation(definition(app), "point")])
        stale = _fetch_pair(app, "stale")
        namespace = {}
        exec(compile(SOURCE, "<moved>", "exec"), namespace)  # noqa: S102 — fixed synthetic host
        app.fetch.__code__ = namespace["fetch"].__code__
        assert (
            runtime.prepare(
                [stale], generation=2, publication_revision=2, replace=False, removed=["point"]
            )
            is None
        )
        _reload_run(app)
        prepared = runtime.prepare(
            [_fetch_pair(app, "other")], generation=3, publication_revision=3, replace=False
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        assert runtime._monitor.desired_interiors() == []
    finally:
        assert runtime.close()


def test_a_stopped_interior_point_is_not_rewritten_for_again(app):
    """A stop disables the observation in native's desired set; the code owner must stop
    rewriting for it, or a reload of its target makes an unrelated change fail."""
    runtime = Lifecycle(lambda record: None)
    try:
        activate(runtime, [observation(definition(app), "point")])
        runtime.stop("point", "inc", 1)
        _reload_run(app)
        prepared = runtime.prepare(
            [_fetch_pair(app, "other")], generation=2, publication_revision=2, replace=False
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        assert [p[4] for p in runtime._monitor.desired_interiors()] == [False]
    finally:
        assert runtime.close()


def test_a_closed_overlays_interior_point_is_not_rewritten_for_again(app):
    """An overlay closed by its owner keeps its interior point in native's desired set, so a
    later expiry generation can reopen it, but reports it closed: the code owner must stop
    rewriting for it, or a reload of its target makes an unrelated change fail."""
    from struct_sdk_native.lifecycle import Expiry

    runtime = Lifecycle(lambda record: None)
    try:
        point = replace(
            observation(definition(app), "point"),
            overlay_id="overlay",
            membership_token="overlay-member",
        )
        expiry = Expiry("overlay", 1, runtime.request_time_ns(), 10**18, 0)
        prepared = runtime.prepare([point], generation=1, publication_revision=1, expiries=[expiry])
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        runtime.stop_owner("overlay", 1)
        assert [p[4] for p in runtime._monitor.desired_interiors()] == [False]
        _reload_run(app)
        prepared = runtime.prepare(
            [_fetch_pair(app, "other")], generation=2, publication_revision=2, replace=False
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
    finally:
        assert runtime.close()


def test_an_overlay_past_its_deadline_is_not_rewritten_for_before_it_is_expired(app):
    """An overlay whose deadline passed but which nothing has closed yet (expiry runs in the
    commit, after the code owner stages) reports its interior point disabled, or a reload of its
    target makes an unrelated change fail."""
    from struct_sdk_native.lifecycle import Expiry

    runtime = Lifecycle(lambda record: None)
    if not hasattr(runtime._monitor, "_test_clock"):
        runtime.close()
        pytest.skip("deterministic clock is test-surface only")
    runtime._monitor._test_clock(100)
    try:
        point = replace(
            observation(definition(app), "point"),
            overlay_id="overlay",
            membership_token="overlay-member",
        )
        expiry = Expiry("overlay", 1, 100, 100, 0)  # deadline 200
        prepared = runtime.prepare([point], generation=1, publication_revision=1, expiries=[expiry])
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        runtime._monitor._test_clock(201)
        assert [p[4] for p in runtime._monitor.desired_interiors()] == [False]
        _reload_run(app)
        prepared = runtime.prepare(
            [_fetch_pair(app, "other")], generation=2, publication_revision=2, replace=False
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
    finally:
        assert runtime.close()


class _PrepareThen:
    """The native monitor, with a callback run right after its `prepare` takes a change in, as
    a consumer of that preparation's notifications would."""

    def __init__(self, real, then):
        self._real, self._then = real, then

    def prepare(self, *args):
        token = self._real.prepare(*args)
        self._then()
        return token

    def __getattr__(self, name):
        return getattr(self._real, name)


def test_a_stop_during_preparation_holds(app):
    runtime = Lifecycle(lambda record: None)
    point = observation(definition(app), "point")
    try:
        activate(runtime, [point])
        real = runtime._monitor
        runtime._monitor = _PrepareThen(real, lambda: runtime.stop("point", "inc", 0))
        try:
            prepared = runtime.prepare(
                [point, _fetch_pair(app, "other")],
                generation=2,
                publication_revision=2,
            )
        finally:
            runtime._monitor = real
        assert prepared is not None
        assert [p[4] for p in runtime._monitor.desired_interiors()] == [False]
        prepared.release()
        _reload_run(app)
        prepared = runtime.prepare(
            [_fetch_pair(app, "third")], generation=3, publication_revision=3, replace=False
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
    finally:
        assert runtime.close()
