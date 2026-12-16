"""Process safety using real compiled SIL and CPython callbacks."""

import os
import subprocess
import sys
import textwrap
import threading
import time
import types
import weakref
from dataclasses import replace
from pathlib import Path
from threading import Event, Thread

import pytest
from struct_sdk_native import lifecycle
from test_lifecycle import activate, fields, observation, paired
from test_lifecycle import app as app  # noqa: PLC0414 — re-export the shared pytest fixture


def test_scoped_suppression_is_nested_and_thread_local(app):
    records = []
    runtime = lifecycle.Lifecycle(records.append)
    try:
        activate(runtime, [observation(paired(app))])
        with lifecycle.suppress_capture():
            assert app.run(1) == 1
            with lifecycle.suppress_capture():
                assert app.run(2) == 2
            worker = Thread(target=app.run, args=(3,))
            worker.start()
            worker.join(5)
            assert not worker.is_alive()
            assert app.run(4) == 4
        failure = KeyboardInterrupt()
        with pytest.raises(KeyboardInterrupt) as caught, lifecycle.suppress_capture():
            app.run(5, fail=failure)
        assert caught.value is failure
        app.run(6)
        assert [r.completion for r in records] == ["started", "complete"] * 2
        assert runtime.drain()["admitted"] == 2
    finally:
        runtime.close()


def test_repeated_initialize_preserves_active_generation(app):
    records = []
    runtime = lifecycle.Lifecycle(records.append)
    try:
        activate(runtime, [observation(paired(app))])
        identity = runtime.runtime_id
        assert runtime.initialize(records.append)
        assert runtime.runtime_id == identity
        app.run(1)
        assert len(records) == 2
        assert runtime.drain()["generation"] == 1
    finally:
        runtime.close()


def test_shutdown_still_disarms_when_deadline_cannot_be_encoded(app):
    records = []
    runtime = lifecycle.Lifecycle(records.append)
    try:
        activate(runtime, [observation(paired(app))])
        runtime.shutdown(1e300)
        assert app.run(1) == 1
        assert not records
        assert runtime.shutdown(time.monotonic() + 1).cleanup_complete
    finally:
        runtime.close()


@pytest.fixture
def policy():
    """Drive the capture policy's answer through the test surface. Published builds read the
    policy natively with no Python call; `test_policy_native.py` covers that read itself."""
    native = pytest.importorskip("struct_sdk_native._native")
    if not hasattr(native, "_policy_native_override"):
        pytest.skip("requires the adapter test surface")
    yield native._policy_native_override
    native._policy_native_override(None)


def test_context_policy_excludes_workflow_and_otel_suppression(app, policy):
    in_workflow, suppressed = False, False
    policy(lambda: not in_workflow and not suppressed)
    records = []
    runtime = lifecycle.Lifecycle(records.append)
    try:
        activate(runtime, [observation(paired(app))])
        in_workflow = True
        assert app.run(1) == 1
        in_workflow = False
        suppressed = True
        assert app.run(2) == 2
        suppressed = False
        assert app.run(3) == 3
        assert [r.completion for r in records] == ["started", "complete"]
    finally:
        runtime.close()


def test_return_only_observation_does_not_call_policy_on_unselected_entry(
    app, policy
):
    exec(  # noqa: S102 — real monitored function
        "body_started = False\ndef return_only():\n    global body_started\n    body_started = True\n    return 42\n",
        app.__dict__,
    )
    policy_checks = []

    def allowed():
        policy_checks.append(app.body_started)
        return True

    policy(allowed)
    records = []
    runtime = lifecycle.Lifecycle(records.append)
    try:
        activate(
            runtime,
            [
                observation(
                    {
                        "target": {"module": app.__name__, "symbol": "return_only"},
                        "at": {"event": "return"},
                        "capture": {"value": {"read": "result", "type": "int"}},
                        "emit": {
                            "event": {
                                "name": "returned",
                                "attributes": {"value": {"field": "value"}},
                            }
                        },
                    }
                )
            ],
        )
        policy_checks.clear()
        assert app.return_only() == 42
        assert policy_checks and all(policy_checks)
        assert len(records) == 1 and records[0].completion == "point"
    finally:
        runtime.close()


def test_entry_hook_is_armed_only_where_a_binding_needs_one(app):
    """A return-triggered event arms no PY_START; a pair, or a pending overlay, does.

    The entry hook of a return-only event did nothing but cost the caller a dispatch. While an
    overlay is installed every bound code keeps it, because the overlay's deadline can reveal a
    baseline that needs this entry (`test_lifecycle.py`'s expired-overlay regression).
    """
    from struct_sdk_native.lifecycle import Expiry

    events = sys.monitoring.events
    return_only = observation(
        {
            "target": {"module": app.__name__, "symbol": "run"},
            "at": {"event": "return"},
            "capture": {"value": {"read": "result", "type": "int"}},
            "emit": {"event": {"name": "returned", "attributes": {"value": {"field": "value"}}}},
        }
    )
    records = []
    runtime = lifecycle.Lifecycle(records.append)

    def mask():
        return sys.monitoring.get_local_events(runtime._installation.tool_id, app.run.__code__)

    try:
        activate(runtime, [return_only])
        assert mask() == events.PY_RETURN
        assert app.run(5) == 5
        assert [r.completion for r in records] == ["point"]
        activate(runtime, [observation(paired(app))], 2)
        assert mask() == events.PY_START | events.PY_RETURN
        assert app.run(6) == 6
        assert [r.completion for r in records[1:]] == ["started", "complete"]
        activate(runtime, [return_only], 3)
        assert mask() == events.PY_RETURN
        overlay = replace(return_only, overlay_id="overlay", membership_token="overlay-member")
        expiry = Expiry("overlay", 1, runtime.request_time_ns(), 10**18, 0)
        prepared = runtime.prepare(
            [overlay, return_only], generation=4, publication_revision=4, expiries=[expiry]
        )
        assert runtime.activate(prepared), runtime.reason
        assert mask() == events.PY_START | events.PY_RETURN
        assert app.run(7) == 7
        assert records[-1].completion == "point" and records[-1].overlay_id == "overlay"
    finally:
        runtime.close()


@pytest.mark.parametrize("ending", ["return", "unwind"])
@pytest.mark.parametrize("kind", ["otel", "workflow", "raises", "sdk_scope"])
def test_suppressed_terminal_retires_pair_before_frame_reuse(
    app, policy, ending, kind
):
    denied = False

    def allowed():
        if denied and kind == "raises":
            raise KeyboardInterrupt()
        return not (denied and kind in ("otel", "workflow"))

    policy(allowed)
    exec(  # noqa: S102 — selected ordinary application frame
        "def finish(payload, deny=None, error=None):\n"
        "    if deny is not None: deny()\n"
        "    if error is not None: raise error\n"
        "    return payload\n",
        app.__dict__,
    )
    records = []
    runtime = lifecycle.Lifecycle(records.append, max_entries=2)
    try:
        activate(runtime, [observation(paired(app, symbol="finish"))])
        for value in range(3):
            scope = lifecycle.suppress_capture()

            def deny(scope=scope):
                nonlocal denied
                denied = True
                if kind == "sdk_scope":
                    scope.__enter__()

            error = ValueError("preserve") if ending == "unwind" else None
            try:
                if error is not None:
                    with pytest.raises(ValueError) as caught:
                        app.finish(value, deny, error)
                    assert caught.value is error
                else:
                    assert app.finish(value, deny) == value
            finally:
                denied = False
                if kind == "sdk_scope":
                    scope.__exit__(None, None, None)
            assert runtime.drain()["entries"] == runtime.drain()["bytes"] == 0
        assert [r.completion for r in records] == ["started", "cleanup"] * 3
        assert all(r.capture is None for r in records if r.completion == "cleanup")
        assert app.finish(99) == 99
        terminal = [r for r in records if r.completion == "complete"]
        assert len(terminal) == 1
        assert fields(terminal[0])["/on/0/capture/saved"] == 99
        assert fields(terminal[0])["/on/0/capture/terminal"] == 99
        assert runtime.drain()["refused_count"] == 0
    finally:
        runtime.close()


@pytest.mark.parametrize("phase", ["started", "complete"])
def test_each_contributor_rechecks_suppression_after_consumer(app, policy, phase):
    denied = False
    policy(lambda: not denied)
    records = []

    def consume(record):
        nonlocal denied
        records.append(record)
        if record.observation_id == "first" and record.completion == phase:
            denied = True

    runtime = lifecycle.Lifecycle(consume)
    try:
        item = observation(paired(app))
        activate(
            runtime,
            [
                replace(item, observation_id=name, membership_token=name)
                for name in ("first", "second")
            ],
        )
        assert app.run(7) == 7
        denied = False
        assert runtime.drain()["entries"] == runtime.drain()["bytes"] == 0
        assert [(r.observation_id, r.completion) for r in records] == (
            [("first", "started"), ("first", "cleanup")]
            if phase == "started"
            else [
                ("first", "started"),
                ("second", "started"),
                ("first", "complete"),
                ("second", "cleanup"),
            ]
        )
        assert records[-1].capture is None
    finally:
        runtime.close()


def test_expiry_consumer_suppression_prevents_the_next_admission(app, policy):
    denied = False
    policy(lambda: not denied)
    records = []

    def consume(record):
        nonlocal denied
        records.append(record)
        if record.completion == "started":
            runtime._monitor._test_clock(201)
        elif record.completion_reason == "expired":
            denied = True

    runtime = lifecycle.Lifecycle(consume)
    try:
        if not hasattr(runtime._monitor, "_test_clock"):
            pytest.skip("requires the adapter test clock")
        runtime._monitor._test_clock(100)
        item = observation(paired(app))
        prepared = runtime.prepare(
            [
                replace(item, overlay_id="temporary"),
                replace(item, observation_id="second", membership_token="second"),
            ],
            generation=1,
            publication_revision=1,
            expiries=[lifecycle.Expiry("temporary", 1, 100, 100, 0)],
        )
        assert prepared is not None
        assert runtime.activate(prepared)
        assert app.run(7) == 7
        denied = False
        assert [(r.observation_id, r.completion) for r in records] == [
            ("work", "started"),
            ("work", "incomplete"),
        ]
        assert records[-1].completion_reason == "expired"
        assert runtime.drain()["entries"] == runtime.drain()["bytes"] == 0
    finally:
        runtime.close()


def test_shutdown_does_not_start_threads_under_host_audit_hook():
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            textwrap.dedent("""
            import sys, time
            from struct_sdk_native.lifecycle import Lifecycle
            runtime = Lifecycle(lambda _: None)
            calls = []
            armed = True
            def audit(event, _):
                if armed and event == "_thread.start_new_thread":
                    calls.append(event)
                    time.sleep(0.3)
            sys.addaudithook(audit)
            runtime.shutdown(time.monotonic() + 0.01)
            armed = False
            assert not calls
            assert runtime.shutdown(time.monotonic() + 1).cleanup_complete
        """),
        ],
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    assert result.returncode == 0, result.stderr
    assert result.stderr == ""


def test_interrupted_executor_start_never_publishes_capture_or_loses_cleanup(
    app, monkeypatch
):
    created, records = [], []
    # The low-level start `Thread.start` calls: 3.13 renamed it and returns a handle.
    start = "_start_joinable_thread" if sys.version_info >= (3, 13) else "_start_new_thread"
    original = getattr(threading, start)

    def interrupt_after_start(*args, **kwargs):
        original(*args, **kwargs)
        # The thread is running now. The interrupt itself, not a SIGINT: `signal.raise_signal` first runs any collection
        # another allocation scheduled, and a finalizer there (an earlier test's garbage) runs
        # the handler and loses its KeyboardInterrupt, so Thread.start would return normally.
        raise KeyboardInterrupt

    def make_worker(**kwargs):
        worker = Thread(**kwargs)
        created.append(worker)
        return worker

    monkeypatch.setattr(lifecycle, "Thread", make_worker)
    with monkeypatch.context() as patch:
        patch.setattr(threading, start, interrupt_after_start)
        runtime = lifecycle.Lifecycle(records.append)
    try:
        assert runtime.reason == "install_failed"
        assert (
            runtime.prepare(
                [observation(paired(app))], generation=1, publication_revision=1
            )
            is None
        )
        assert len(created) == 1
        assert created[0]._started.wait(5)
        created[0].join(5)
        assert not created[0].is_alive()
        assert runtime.initialize(records.append)
        activate(runtime, [observation(paired(app))])
        assert app.run(1) == 1
        assert len(records) == 2
        assert runtime.shutdown(time.monotonic() + 1).cleanup_complete
        assert len(created) == 2
    finally:
        runtime.close()


def test_start_interrupted_after_the_worker_set_its_ident_stays_contained(app, monkeypatch):
    # Thread.join raises until the thread has started; the stop that revokes the executor must
    # still return within its time, and the worker must end once it is let go.
    created, records = [], []
    at_ident, release = Event(), Event()
    start = "_start_joinable_thread" if sys.version_info >= (3, 13) else "_start_new_thread"
    original = getattr(threading, start)

    def interrupt_after_ident(*args, **kwargs):
        original(*args, **kwargs)
        assert at_ident.wait(5)
        raise KeyboardInterrupt

    def make_worker(**kwargs):
        worker = Thread(**kwargs)

        def set_ident():
            Thread._set_ident(worker)
            at_ident.set()
            release.wait(5)

        worker._set_ident = set_ident
        created.append(worker)
        return worker

    monkeypatch.setattr(lifecycle, "_WORKER_EXIT_SECONDS", 0.2)
    monkeypatch.setattr(lifecycle, "Thread", make_worker)
    with monkeypatch.context() as patch:
        patch.setattr(threading, start, interrupt_after_ident)
        started = time.monotonic()
        runtime = lifecycle.Lifecycle(records.append)
        elapsed = time.monotonic() - started
    try:
        assert runtime.reason == "install_failed"
        assert elapsed < 2
        assert created[0].ident is not None and created[0].is_alive() is False
        release.set()
        assert created[0]._started.wait(5)
        created[0].join(5)
        assert not created[0].is_alive()
        assert (
            runtime.prepare(
                [observation(paired(app))], generation=1, publication_revision=1
            )
            is None
        )
        assert app.run(1) == 1
        assert records == []
    finally:
        release.set()
        runtime.close()


def test_sdk_functions_are_not_observation_targets(monkeypatch):
    internal = types.ModuleType("struct_sdk_native._observation_test")
    exec("def run(payload):\n    return payload\n", internal.__dict__)  # noqa: S102
    monkeypatch.setitem(sys.modules, internal.__name__, internal)
    records = []
    runtime = lifecycle.Lifecycle(records.append)
    try:
        assert (
            runtime.prepare(
                [observation(paired(internal))], generation=1, publication_revision=1
            )
            is None
        )
        assert runtime.reason == "unsupported_capability"
        assert internal.run(1) == 1
        assert not records
    finally:
        runtime.close()


def test_reentrant_consumer_and_control_notifications_do_not_capture_sdk_work(app):
    records = []

    def consume(record):
        records.append(record)
        assert app.run(99) == 99
        if record.completion == "started":
            runtime.stop("work", "inc-1", 1)
        raise RuntimeError("the consumer's own failure")

    runtime = lifecycle.Lifecycle(consume)
    try:
        activate(runtime, [observation(paired(app))])
        assert app.run(1) == 1
        assert [r.completion for r in records] == ["started", "incomplete"]
        assert runtime.drain()["admitted"] == 1
        assert runtime.faults == 2
        # Guards unwind even through contained BaseException and reentrant stop.
        item = observation(paired(app))
        from dataclasses import replace

        activate(runtime, [replace(item, stop_serial=2)], 2)
        app.run(2)
        assert runtime.drain()["admitted"] == 2
    finally:
        runtime.close()


def test_shutdown_retries_physical_cleanup_after_audit_failure(app, monkeypatch):
    records = []
    runtime = lifecycle.Lifecycle(records.append)
    activate(runtime, [observation(paired(app))])
    api = runtime._installation._api
    original = api.register_callback

    def refuse(*_):
        raise RuntimeError("host rejects callback removal")

    monkeypatch.setattr(api, "register_callback", refuse)
    try:
        first = runtime.shutdown(time.monotonic() + 1)
        assert not first.cleanup_complete
        app.run(1)
        assert not records
        monkeypatch.setattr(api, "register_callback", original)
        assert runtime.shutdown(time.monotonic() + 1).cleanup_complete
    finally:
        monkeypatch.setattr(api, "register_callback", original)
        runtime.close()


def test_failed_close_keeps_executor_for_shutdown_retry(app, monkeypatch):
    runtime = lifecycle.Lifecycle(lambda _: None)
    activate(runtime, [observation(paired(app))])
    api = runtime._installation._api
    original = api.register_callback

    def refuse(*_):
        raise RuntimeError("host rejects callback removal")

    try:
        monkeypatch.setattr(api, "register_callback", refuse)
        assert not runtime.close()
        monkeypatch.setattr(api, "register_callback", original)
        assert runtime.shutdown(time.monotonic() + 1).cleanup_complete
    finally:
        monkeypatch.setattr(api, "register_callback", original)
        runtime.close()


def test_shutdown_fences_activation_before_installation_reservation(app, monkeypatch):
    runtime = lifecycle.Lifecycle(lambda _: None)
    prepared = runtime.prepare(
        [observation(paired(app))], generation=1, publication_revision=1
    )
    assert prepared is not None
    installation = runtime._installation
    install = installation._install_lifecycle
    register = sys.monitoring.register_callback
    paused, resume = Event(), Event()
    results, registrations = [], []

    def delayed_install(monitor):
        paused.set()
        assert resume.wait(5)
        return install(monitor)

    def reject_rollback(tool, event, callback):
        registrations.append(callback)
        if callback is None:
            raise RuntimeError("host rejects rollback")
        return register(tool, event, callback)

    monkeypatch.setattr(installation, "_install_lifecycle", delayed_install)
    caller = Thread(target=lambda: results.append(runtime.activate(prepared)))
    try:
        caller.start()
        assert paused.wait(5)
        assert runtime.shutdown(time.monotonic() + 1).cleanup_complete
        monkeypatch.setattr(sys.monitoring, "register_callback", reject_rollback)
        resume.set()
        caller.join(5)
        assert not caller.is_alive()
        assert results == [False]
        assert registrations == []
        assert installation.tool_id is None
        assert not installation._callbacks
        assert runtime.shutdown(time.monotonic()).cleanup_complete
    finally:
        resume.set()
        caller.join(5)
        monkeypatch.setattr(sys.monitoring, "register_callback", register)
        runtime.close()


@pytest.mark.parametrize("contender", ["close", "worker"])
def test_contended_removal_cannot_overwrite_completed_cleanup(
    app, monkeypatch, contender
):
    runtime = lifecycle.Lifecycle(lambda _: None)
    activate(runtime, [observation(paired(app))])
    installation = runtime._installation
    executor = runtime._shutdown_executor
    remove = installation.remove
    register = sys.monitoring.register_callback
    removing, finish_removal = Event(), Event()
    contended, finish_contender = Event(), Event()

    def block_removal(tool, event, callback):
        if callback is None and not removing.is_set():
            removing.set()
            assert finish_removal.wait(5)
        return register(tool, event, callback)

    def delay_contended_result():
        removed = remove()
        if not removed:
            contended.set()
            assert finish_contender.wait(5)
        return removed

    monkeypatch.setattr(sys.monitoring, "register_callback", block_removal)
    monkeypatch.setattr(installation, "remove", delay_contended_result)
    closer = Thread(target=runtime.close)
    try:
        if contender == "close":
            runtime.shutdown(time.monotonic())
            assert removing.wait(5)
            closer.start()
        else:
            closer.start()
            assert removing.wait(5)
            runtime.shutdown(time.monotonic())
        assert contended.wait(5)
        finish_removal.set()
        winner = executor.worker if contender == "close" else closer
        winner.join(5)
        assert not winner.is_alive()
        assert runtime._cleanup_complete
        finish_contender.set()
        closer.join(5)
        executor.worker.join(5)
        assert not closer.is_alive()
        assert not executor.worker.is_alive()
        assert runtime._cleanup_complete
        assert installation.tool_id is None
        assert runtime.shutdown(time.monotonic()).cleanup_complete
    finally:
        finish_removal.set()
        finish_contender.set()
        if closer.ident is not None:
            closer.join(5)
        monkeypatch.setattr(sys.monitoring, "register_callback", register)
        monkeypatch.setattr(installation, "remove", remove)
        runtime.close()


def test_executor_start_failure_is_silent_and_retryable(app, monkeypatch):
    records = []
    original = lifecycle.Thread.start

    def fail(_):
        raise RuntimeError("thread unavailable")

    with monkeypatch.context() as patch:
        patch.setattr(lifecycle.Thread, "start", fail)
        runtime = lifecycle.Lifecycle(records.append)
    try:
        assert runtime.reason == "install_failed"
        assert (
            runtime.prepare(
                [observation(paired(app))], generation=1, publication_revision=1
            )
            is None
        )
        app.run(1)
        assert not records
        assert runtime.initialize(records.append)
        activate(runtime, [observation(paired(app))])
        assert runtime.shutdown(time.monotonic() + 1).cleanup_complete
    finally:
        monkeypatch.setattr(lifecycle.Thread, "start", original)
        runtime.close()


def test_concurrent_shutdown_uses_one_initialized_worker(app, monkeypatch):
    blocked, release = Event(), Event()
    entered, resume = Event(), Event()
    created, records = [], []

    def consume(record):
        records.append(record)
        if record.completion_reason == "shutdown":
            blocked.set()
            release.wait(5)

    def make_worker(**kwargs):
        created.append(kwargs["name"])
        return Thread(**kwargs)

    monkeypatch.setattr(lifecycle, "Thread", make_worker)
    runtime = lifecycle.Lifecycle(consume)
    application = Thread(target=app.run, args=(7, entered, resume))
    caller = Thread(target=lambda: runtime.shutdown(time.monotonic() + 3))
    try:
        activate(runtime, [observation(paired(app))])
        application.start()
        assert entered.wait(5)
        assert len(created) == 1
        caller.start()
        assert blocked.wait(5)
        assert runtime.shutdown(time.monotonic()).in_flight == 1
        assert len(created) == 1
        release.set()
        caller.join(5)
        assert not caller.is_alive()
        assert runtime.shutdown(time.monotonic() + 1).cleanup_complete
        assert len(created) == 1
    finally:
        release.set()
        resume.set()
        caller.join(5)
        application.join(5)
        runtime.close()


def test_idle_executor_does_not_retain_runtime():
    import gc

    runtime = lifecycle.Lifecycle(lambda _: None)
    worker = runtime._shutdown_executor.worker
    owner = weakref.ref(runtime)
    del runtime
    gc.collect()
    assert owner() is None
    worker.join(5)
    assert not worker.is_alive()


# CPython before 3.14 can crash at exit when a daemon thread wakes while the interpreter
# finalizes (gh-124878): these cases check worker exit when the join has enough time.
def test_close_returns_after_the_shutdown_worker_ends():
    runtime = lifecycle.Lifecycle(lambda _: None)
    worker = runtime._shutdown_executor.worker
    assert worker.is_alive()
    assert runtime.close()
    assert not worker.is_alive()


def test_completed_shutdown_returns_after_the_shutdown_worker_ends(app):
    runtime = lifecycle.Lifecycle(lambda _: None)
    worker = runtime._shutdown_executor.worker
    activate(runtime, [observation(paired(app))])
    assert app.run(1) == 1
    assert runtime.shutdown(time.monotonic() + 5).cleanup_complete
    assert not worker.is_alive()


class _PausedCompletion(Event):
    """The worker's completion event: on the worker, it pauses right after cleanup completed."""

    def __init__(self, worker):
        super().__init__()
        self.worker, self.paused, self.release = worker, Event(), Event()

    def set(self):
        super().set()
        if threading.current_thread() is self.worker:
            self.paused.set()
            self.release.wait(5)


@pytest.mark.parametrize("budget", [5.0, 0.0])
def test_shutdown_after_completed_cleanup_waits_for_the_worker_within_its_deadline(app, budget):
    runtime = lifecycle.Lifecycle(lambda _: None)
    executor = runtime._shutdown_executor
    worker = executor.worker
    completion = executor.completed = _PausedCompletion(worker)
    activate(runtime, [observation(paired(app))])
    assert app.run(1) == 1
    first = Thread(target=runtime.shutdown, args=(time.monotonic() + 5,))
    first.start()
    try:
        assert completion.paused.wait(5)
        assert runtime._cleanup_complete
        if budget:
            released = []
            release = threading.Timer(
                0.2, lambda: (released.append(time.monotonic()), completion.release.set())
            )
            release.start()
            assert runtime.shutdown(time.monotonic() + budget).cleanup_complete
            returned = time.monotonic()
            release.join(5)
            assert released and returned >= released[0]
            assert not worker.is_alive()
        else:
            started = time.monotonic()
            assert runtime.shutdown(time.monotonic() + budget).cleanup_complete
            assert time.monotonic() - started < 0.5
            assert worker.is_alive()
    finally:
        completion.release.set()
        first.join(5)
        worker.join(5)
    assert not first.is_alive()
    assert not worker.is_alive()


def test_stop_during_finalization_leaves_the_worker_asleep():
    script = textwrap.dedent("""
        import sys
        from struct_sdk_native.lifecycle import Lifecycle
        runtime = Lifecycle(lambda _: None)
        executor = runtime._shutdown_executor
        class AtExit:
            def __del__(self):
                executor.stop()
                print(sys.is_finalizing(), executor.requested.is_set(), flush=True)
        at_exit = AtExit()
    """)
    result = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        timeout=20,
        check=False,
    )
    assert (result.returncode, result.stdout, result.stderr) == (0, "True False\n", "")


@pytest.mark.parametrize("interruption", ["initialize", "shutdown"])
def test_executor_initialization_is_reserved_and_can_be_cancelled(
    monkeypatch, interruption
):
    def unavailable(_):
        raise ImportError("fallback")

    with monkeypatch.context() as patch:
        patch.setattr(lifecycle, "import_module", unavailable)
        runtime = lifecycle.Lifecycle(lambda _: None)
    constructing, release = Event(), Event()
    created, results = [], []

    def make_worker(**kwargs):
        created.append(kwargs["name"])
        if len(created) == 1:
            constructing.set()
            assert release.wait(5)
        return Thread(**kwargs)

    monkeypatch.setattr(lifecycle, "Thread", make_worker)
    caller = Thread(target=lambda: results.append(runtime.initialize(lambda _: None)))
    try:
        caller.start()
        assert constructing.wait(5)
        if interruption == "initialize":
            assert not runtime.initialize(lambda _: None)
        else:
            runtime.shutdown(time.monotonic())
        release.set()
        caller.join(5)
        assert not caller.is_alive()
        assert len(created) == 1
        assert results == [interruption == "initialize"]
        if interruption == "shutdown":
            assert not runtime.initialize(lambda _: None)
    finally:
        release.set()
        caller.join(5)
        runtime.close()


@pytest.mark.parametrize("window", ["pid_check", "publication"])
def test_shutdown_fences_final_initialization_publication(monkeypatch, window):
    def unavailable(_):
        raise ImportError("fallback")

    with monkeypatch.context() as patch:
        patch.setattr(lifecycle, "import_module", unavailable)
        runtime = lifecycle.Lifecycle(lambda _: None)
    paused, resume = Event(), Event()
    results, monitors = [], []
    original_pid = os.getpid

    def pause():
        paused.set()
        assert resume.wait(5)

    def getpid():
        if sys._getframe(1).f_code.co_name == "_initialize":
            pause()
        return original_pid()

    def publish(instance, name, value):
        if instance is runtime and name == "_monitor" and value is not None:
            monitors.append(value)
            pause()
        object.__setattr__(instance, name, value)

    if window == "pid_check":
        monkeypatch.setattr(os, "getpid", getpid)
    else:
        monkeypatch.setattr(lifecycle.Lifecycle, "__setattr__", publish)
    caller = Thread(target=lambda: results.append(runtime.initialize(lambda _: None)))
    try:
        caller.start()
        assert paused.wait(5)
        result = runtime.shutdown(time.monotonic())
        assert not result.cleanup_complete
        resume.set()
        caller.join(5)
        assert not caller.is_alive()
        assert results == [False]
        assert runtime._monitor is None
        assert all(not monitor.activate() for monitor in monitors)
        assert not runtime.initialize(lambda _: None)
        assert runtime.shutdown(time.monotonic() + 1).cleanup_complete
    finally:
        resume.set()
        caller.join(5)
        runtime.close()


def test_expired_shutdown_deadline_discards_notifications_but_releases_slots(app):
    records = []
    runtime = lifecycle.Lifecycle(records.append)
    entered, resume = Event(), Event()
    worker = Thread(target=app.run, args=(7, entered, resume))
    try:
        activate(runtime, [observation(paired(app))])
        worker.start()
        assert entered.wait(5)
        runtime.shutdown(time.monotonic() - 1)
        final = runtime.shutdown(time.monotonic() + 1)
        assert final.cleanup_complete
        assert final.closed == final.abandoned == 1
        assert final.notified == 0
        assert runtime.drain()["entries"] == runtime.drain()["bytes"] == 0
        assert [r.completion for r in records] == ["started", "cleanup"]
        assert records[-1].capture is None
    finally:
        resume.set()
        worker.join(5)
        runtime.close()


def test_shutdown_consumer_failure_reports_unknown_handoff(app):
    records = []

    def consume(record):
        records.append(record)
        if record.completion_reason == "shutdown":
            raise RuntimeError("failed after accepting the record")

    runtime = lifecycle.Lifecycle(consume)
    entered, resume = Event(), Event()
    worker = Thread(target=app.run, args=(7, entered, resume))
    try:
        activate(runtime, [observation(paired(app))])
        worker.start()
        assert entered.wait(5)
        result = runtime.shutdown(time.monotonic() + 2)
        assert result.cleanup_complete
        assert result.closed == result.outcome_unknown == 1
        assert result.abandoned == result.notified == result.in_flight == 0
        assert records[-1].completion_reason == "shutdown"
        assert runtime.faults == 1
    finally:
        resume.set()
        worker.join(5)
        runtime.close()


def test_shutdown_inside_consumer_is_reentrant_and_does_not_wait_for_itself(app):
    records = []

    def consume(record):
        records.append(record)
        runtime.shutdown(time.monotonic() + 1)

    runtime = lifecycle.Lifecycle(consume)
    try:
        activate(runtime, [observation(paired(app))])
        assert app.run(1) == 1
        result = runtime.shutdown(time.monotonic() + 1)
        assert result.cleanup_complete
        assert result.in_flight == result.outcome_unknown == 0
        assert [r.completion for r in records] == ["started", "incomplete"]
    finally:
        runtime.close()


def test_shutdown_closes_active_pairs_without_cancelling_application(app):
    records, results = [], []
    runtime = lifecycle.Lifecycle(records.append)
    entered, resume = Event(), Event()
    worker = Thread(target=lambda: results.append(app.run(7, entered, resume)))
    try:
        activate(runtime, [observation(paired(app))])
        worker.start()
        assert entered.wait(5)
        result = runtime.shutdown(time.monotonic() + 2)
        assert result.cleanup_complete
        assert result.notified == 1
        assert result.abandoned == result.in_flight == 0
        assert worker.is_alive()
        assert records[-1].completion == "incomplete"
        assert records[-1].completion_reason == "shutdown"
        assert records[-1].capture is None
        assert runtime.drain()["entries"] == 0
        resume.set()
        worker.join(5)
        assert results == [7]
        app.run(8)
        assert len(records) == 2
        assert runtime.shutdown(time.monotonic() + 1).cleanup_complete
        assert not runtime.initialize(records.append)
    finally:
        resume.set()
        worker.join(5)
        runtime.close()


def test_shutdown_deadline_bounds_blocked_consumer_and_abandons_unsent(app):
    blocked, release = Event(), Event()
    records = []

    def consume(record):
        records.append(record)
        if record.completion_reason == "shutdown":
            blocked.set()
            release.wait(10)

    runtime = lifecycle.Lifecycle(consume)
    resume = Event()
    entered = [Event(), Event()]
    workers = [
        Thread(target=app.run, args=(i, e, resume)) for i, e in enumerate(entered)
    ]
    try:
        activate(runtime, [observation(paired(app))])
        for worker in workers:
            worker.start()
        assert all(e.wait(5) for e in entered)
        start = time.monotonic()
        result = runtime.shutdown(start + 0.1)
        assert time.monotonic() - start < 1
        assert blocked.is_set()
        assert not result.cleanup_complete
        assert result.in_flight == 1
        assert runtime.drain()["entries"] == 0
        resume.set()
        for worker in workers:
            worker.join(5)
            assert not worker.is_alive()
        release.set()
        result = runtime.shutdown(time.monotonic() + 2)
        assert result.cleanup_complete
        assert result.notified == result.abandoned == 1
        assert len([r for r in records if r.completion_reason == "shutdown"]) == 1
    finally:
        release.set()
        resume.set()
        for worker in workers:
            worker.join(5)
        runtime.close()


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
def test_real_fork_disarms_and_reinitializes_without_parent_state():
    # A subprocess deadline detects inherited-lock deadlocks without hanging pytest.
    script = textwrap.dedent("""
        import json, os, sys, time, types, warnings
        app = types.ModuleType("_struct_fork_app")
        exec("def run(payload):\\n    return payload\\n", app.__dict__)
        sys.modules[app.__name__] = app
        records = []
        def earlier_child_hook():
            app.run(9)
            assert not records
        os.register_at_fork(after_in_child=earlier_child_hook)
        from struct_sdk_native.lifecycle import Lifecycle, suppress_capture
        from test_lifecycle import activate, observation, paired
        runtime = Lifecycle(records.append)
        item = observation(paired(app))
        activate(runtime, [item])
        old_id = runtime.runtime_id
        stale = runtime.prepare([item], generation=2, publication_revision=2)
        # Simulate an installer owned by a vanished parent thread.
        runtime._installation._operation.acquire()
        executor_condition = runtime._shutdown_executor.requested._cond
        executor_condition.acquire()
        runtime._initialization_lock.acquire()
        with suppress_capture():
            with warnings.catch_warnings(record=True) as notices:
                warnings.simplefilter("always", DeprecationWarning)
                pid = os.fork()
            assert all(issubclass(w.category, DeprecationWarning) and "multi-threaded" in str(w.message) for w in notices)
            if pid == 0:
                try:
                    assert runtime.reason == "started_before_fork"
                    assert runtime._monitor.snapshot() == {}
                    assert not runtime._monitor.activate()
                    app.run(11)
                    assert not records
                    fresh = []
                    assert runtime.initialize(fresh.append), runtime.reason
                    assert runtime.runtime_id != old_id
                    assert runtime.initialize(fresh.append)
                    assert not runtime.activate(stale)
                    # Native suppression inherited at fork must not silence the new worker.
                    activate(runtime, [observation(paired(app))])
                    app.run(12)
                    assert [r.completion for r in fresh] == ["started", "complete"]
                    assert not records
                    assert runtime.drain()["admitted"] == 1
                    assert runtime.shutdown(time.monotonic() + 2).cleanup_complete
                except BaseException:
                    import traceback
                    traceback.print_exc()
                    os._exit(1)
                os._exit(0)
        runtime._installation._operation.release()
        executor_condition.release()
        runtime._initialization_lock.release()
        _, status = os.waitpid(pid, 0)
        assert os.waitstatus_to_exitcode(status) == 0
        assert runtime.runtime_id == old_id
        app.run(13)
        assert len(records) == 2
        assert runtime.close()
    """)
    env = os.environ.copy()
    env["PYTHONPATH"] = str(Path(__file__).parent)
    result = subprocess.run(
        [sys.executable, "-c", script],
        env=env,
        capture_output=True,
        text=True,
        timeout=20,
        check=False,
    )
    assert result.returncode == 0, result.stderr
    assert result.stderr == ""


def test_a_change_beside_a_return_only_event_arms_entry_only_while_it_needs_it(app):
    """With masks settled, changes naming only what they change (`replace=False`) set the entry
    hook when a pair arrives on the code and clear it when the pair is removed, as a full
    synchronization would."""
    events = sys.monitoring.events
    return_only = observation(
        {
            "target": {"module": app.__name__, "symbol": "run"},
            "at": {"event": "return"},
            "capture": {"value": {"read": "result", "type": "int"}},
            "emit": {"event": {"name": "returned", "attributes": {"value": {"field": "value"}}}},
        }
    )
    pair = replace(
        observation(paired(app)),
        observation_id="pair",
        membership_token="pair-member",
        definition_id="pair-def",
    )
    records = []
    runtime = lifecycle.Lifecycle(records.append)

    def mask():
        return sys.monitoring.get_local_events(runtime._installation.tool_id, app.run.__code__)

    try:
        activate(runtime, [return_only])
        runtime.drain()
        assert mask() == events.PY_RETURN
        prepared = runtime.prepare([pair], generation=2, publication_revision=2, replace=False)
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        assert mask() == events.PY_START | events.PY_RETURN
        assert app.run(6) == 6
        assert {r.completion for r in records} >= {"point", "started", "complete"}
        prepared = runtime.prepare(
            [], generation=3, publication_revision=3, replace=False, removed=["pair"]
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        assert mask() == events.PY_RETURN
        records.clear()
        assert app.run(7) == 7
        assert [r.completion for r in records] == ["point"]
    finally:
        runtime.close()


def test_retiring_the_last_overlay_drops_entry_from_its_return_only_replacement(app):
    """An overlay keeps the entry hook on every bound code. When a queued change replaces the
    last overlay binding with a return-only baseline one, the entry hook goes too, though the
    commit holds the replacement apart from the active set while it retires the overlay."""
    from struct_sdk_native.lifecycle import Expiry

    events = sys.monitoring.events
    return_only = observation(
        {
            "target": {"module": app.__name__, "symbol": "run"},
            "at": {"event": "return"},
            "capture": {"value": {"read": "result", "type": "int"}},
            "emit": {"event": {"name": "returned", "attributes": {"value": {"field": "value"}}}},
        }
    )
    overlay = replace(return_only, overlay_id="overlay", membership_token="overlay-member")
    records = []
    runtime = lifecycle.Lifecycle(records.append)

    def mask():
        return sys.monitoring.get_local_events(runtime._installation.tool_id, app.run.__code__)

    try:
        expiry = Expiry("overlay", 1, runtime.request_time_ns(), 10**18, 0)
        prepared = runtime.prepare([overlay], generation=1, publication_revision=1, expiries=[expiry])
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        runtime.drain()
        assert mask() == events.PY_START | events.PY_RETURN
        prepared = runtime.prepare(
            [replace(return_only, membership_token="baseline-member")],
            generation=2,
            publication_revision=2,
            replace=False,
        )
        assert prepared is not None and runtime.activate(prepared), runtime.reason
        assert mask() == events.PY_RETURN
        runtime.drain()
        assert mask() == events.PY_RETURN
        records.clear()
        assert app.run(7) == 7
        assert [(r.completion, r.overlay_id) for r in records] == [("point", None)]
    finally:
        runtime.close()


def test_a_pending_overlay_wide_mask_change_counts_as_queued(app):
    """Preparing the first overlay binding makes every hooked code's entry hook change, which
    `mask_changes` expands only when asked: the snapshot must still count it, or a drain takes
    the masks as settled and never applies it."""
    from struct_sdk_native.lifecycle import Expiry

    return_only = observation(
        {
            "target": {"module": app.__name__, "symbol": "run"},
            "at": {"event": "return"},
            "capture": {"value": {"read": "result", "type": "int"}},
            "emit": {"event": {"name": "returned", "attributes": {"value": {"field": "value"}}}},
        }
    )
    overlay = replace(return_only, overlay_id="overlay", membership_token="overlay-member")
    runtime = lifecycle.Lifecycle(lambda record: None)
    try:
        activate(runtime, [return_only])
        runtime.drain()
        assert runtime._monitor.snapshot()["mask_changes"] == 0
        expiry = Expiry("overlay", 1, runtime.request_time_ns(), 10**18, 0)
        prepared = runtime.prepare(
            [overlay, return_only],
            generation=2,
            publication_revision=2,
            expiries=[expiry],
            replace=False,
        )
        assert prepared is not None
        assert runtime._monitor.snapshot()["mask_changes"] >= 1
        prepared.release()
    finally:
        runtime.close()
