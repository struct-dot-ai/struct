"""Real CPython hooks: no fake frame, no tracing fallback, and no OTel adapter."""

import importlib
import os
import sys
import threading
import types

import pytest


def _native_available():
    try:
        return importlib.import_module("struct_sdk_native._native")
    except ImportError:
        if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER") == "1":
            pytest.fail("compiled module is required")
        pytest.skip("needs the compiled CPython 3.12 module", allow_module_level=True)


native = _native_available()
from struct_sdk_native._native import Discovery
from struct_sdk_native.monitoring import BoundaryRead, BoundaryRequest, Installation


@pytest.fixture
def app():
    module = types.ModuleType("_struct_monitoring_fixture")
    exec(  # noqa: S102 — synthetic module, so discovery sees a real declaration
        """
def run(value, fail=None, entered=None, release=None):
    if entered is not None:
        entered.set()
        release.wait(5)
    total = value + 1
    if fail is not None:
        raise fail
    return {"total": total}
""",
        module.__dict__,
    )
    sys.modules[module.__name__] = module
    yield module
    del sys.modules[module.__name__]


def request(app, *, points=("enter", "return", "unwind")):
    definition = {
        "target": {"module": app.__name__, "symbol": "run"},
        "at": {"event": "enter"},
        "capture": {},
    }
    selected = Discovery().run([("demo", True, [definition])])[0]
    assert selected.outcome == "selected"
    reads = {
        "enter": (BoundaryRead("value", "args:value", (), "int"),),
        "return": (
            BoundaryRead("total", "result", (("key", "total"),), "int"),
            BoundaryRead("local", "locals:total", (), "int"),
        ),
        "unwind": (BoundaryRead("type", "exception.type", (), "str"),),
    }
    return BoundaryRequest(
        app.__name__,
        "run",
        selected.target.code_generation,
        {point: reads[point] for point in points},
    )


def values(record):
    return {name: (value, state) for name, value, state, presence in record.fields}


def test_entry_return_and_unwind_preserve_result_and_exception(app):
    records = []
    installation = Installation()
    try:
        assert installation.install([request(app)], records.append)
        result = app.run(41)
        assert result == {"total": 42}
        error = ValueError("unchanged")
        with pytest.raises(ValueError) as caught:
            app.run(1, error)
        assert caught.value is error
        assert [r.event for r in records] == ["enter", "return", "enter", "unwind"]
        assert values(records[0]) == {"value": (41, "valid")}
        assert values(records[1]) == {"total": (42, "valid"), "local": (42, "valid")}
        assert values(records[3]) == {"type": ("ValueError", "valid")}
    finally:
        assert installation.remove()
    before = len(records)
    app.run(5)
    assert len(records) == before


def test_removal_while_application_call_is_running(app):
    records, results = [], []
    entered, release = threading.Event(), threading.Event()
    installation = Installation()
    worker = threading.Thread(
        target=lambda: results.append(app.run(41, entered=entered, release=release))
    )
    try:
        assert installation.install([request(app)], records.append)
        tool = installation.tool_id
        worker.start()
        assert entered.wait(5)
        assert installation.remove()
        assert sys.monitoring.get_tool(tool) is None
        assert sys.monitoring.get_events(tool) == 0
        assert sys.monitoring.get_local_events(tool, app.run.__code__) == 0
        release.set()
        worker.join(5)
        assert not worker.is_alive()
        assert results == [{"total": 42}]
        assert [r.event for r in records] == ["enter"]
    finally:
        release.set()
        if worker.ident is not None:
            worker.join(5)
        installation.remove()


def test_capture_consumer_failure_is_silent_and_never_replaces_host_exception(
    app, capsys
):
    """The consumer's own failure (an `Exception`) is contained, counted and silent, and never
    replaces the host's own exception."""

    def broken(record):
        raise RuntimeError("instrumentation failure")

    installation = Installation()
    try:
        assert installation.install([request(app)], broken)
        assert app.run(41) == {"total": 42}
        error = SystemExit(17)
        with pytest.raises(SystemExit) as caught:
            app.run(0, error)
        assert caught.value is error
        assert installation.faults == 4
        assert capsys.readouterr() == ("", "")
    finally:
        installation.remove()


def test_the_hosts_interrupt_raised_in_the_capture_consumer_reaches_the_host(app, capsys):
    """A Ctrl-C raised while the consumer runs is the host's: the observed call raises it, the
    same object, and it is no fault."""
    interrupt = KeyboardInterrupt("the host's")

    def interrupted(record):
        raise interrupt

    installation = Installation()
    try:
        assert installation.install([request(app)], interrupted)
        with pytest.raises(KeyboardInterrupt) as caught:
            app.run(41)
        assert caught.value is interrupt
        assert installation.faults == 0
        assert capsys.readouterr() == ("", "")
    finally:
        installation.remove()


def test_stale_selected_code_is_not_activated(app):
    selected = request(app)
    app.run.__code__ = app.run.__code__.replace()
    installation = Installation()
    assert not installation.install([selected], lambda record: None)
    assert installation.reason == "code_changed"
    assert installation.tool_id is None


def test_coexistence_and_repeated_install_remove(app):
    other = next(i for i in (3, 4) if sys.monitoring.get_tool(i) is None)
    sys.monitoring.use_tool_id(other, "other test tool")
    calls = []
    callback = lambda code, offset: calls.append(code)
    sys.monitoring.register_callback(other, sys.monitoring.events.PY_START, callback)
    sys.monitoring.set_local_events(
        other, app.run.__code__, sys.monitoring.events.PY_START
    )
    try:
        for _ in range(10):
            records = []
            installation = Installation()
            assert installation.install([request(app)], records.append)
            assert installation.tool_id != other
            assert app.run(1) == {"total": 2}
            assert len(records) == 2
            assert installation.remove()
            assert installation.remove()
            assert sys.monitoring.get_tool(other) == "other test tool"
            assert (
                sys.monitoring.get_local_events(other, app.run.__code__)
                == sys.monitoring.events.PY_START
            )
        assert len(calls) == 10
    finally:
        sys.monitoring.set_local_events(other, app.run.__code__, 0)
        sys.monitoring.register_callback(other, sys.monitoring.events.PY_START, None)
        sys.monitoring.free_tool_id(other)


def test_partial_install_failure_rolls_back_masks_and_callbacks(app, monkeypatch):
    original = sys.monitoring.set_events
    observed_tools = []

    def fail_after_enabling(tool, mask):
        original(tool, mask)
        observed_tools.append(tool)
        if mask:
            raise RuntimeError("after global activation")

    monkeypatch.setattr(sys.monitoring, "set_events", fail_after_enabling)
    installation = Installation()
    records = []
    assert not installation.install([request(app)], records.append)
    tool = observed_tools[0]
    assert installation.tool_id is None
    assert sys.monitoring.get_tool(tool) is None
    assert sys.monitoring.get_events(tool) == 0
    assert sys.monitoring.get_local_events(tool, app.run.__code__) == 0
    for event in (
        sys.monitoring.events.PY_START,
        sys.monitoring.events.PY_RETURN,
        sys.monitoring.events.PY_UNWIND,
    ):
        assert sys.monitoring.register_callback(tool, event, None) is None
    assert app.run(1) == {"total": 2}
    assert records == []


def test_removal_requested_reentrantly_during_registration_cleans_up(app, monkeypatch):
    original = sys.monitoring.register_callback
    installation = Installation()
    interrupted = False
    tools = []

    def remove_while_registering(tool, event, callback):
        nonlocal interrupted
        previous = original(tool, event, callback)
        tools.append(tool)
        if callback is not None and not interrupted:
            interrupted = True
            assert not installation.remove()
        return previous

    monkeypatch.setattr(sys.monitoring, "register_callback", remove_while_registering)
    try:
        assert not installation.install([request(app)], lambda record: None)
        assert installation.tool_id is None
        assert sys.monitoring.get_tool(tools[0]) is None
        for event in (
            sys.monitoring.events.PY_START,
            sys.monitoring.events.PY_RETURN,
            sys.monitoring.events.PY_UNWIND,
        ):
            assert original(tools[0], event, None) is None
    finally:
        installation.remove()


def test_removal_after_final_owner_check_cannot_reactivate(app, monkeypatch):
    installation = Installation()
    checked, resume = threading.Event(), threading.Event()
    original = installation._check_owner
    results, records = [], []

    def pause_after_check(*, staging=True):
        original(staging=staging)
        if staging and installation._global:
            checked.set()
            assert resume.wait(5)

    monkeypatch.setattr(installation, "_check_owner", pause_after_check)
    selected = request(app)
    worker = threading.Thread(
        target=lambda: results.append(installation.install([selected], records.append))
    )
    try:
        worker.start()
        assert checked.wait(5)
        assert not installation.remove()
        resume.set()
        worker.join(5)
        assert not worker.is_alive()
        assert results == [False]
        assert installation.tool_id is None
        assert app.run(41) == {"total": 42}
        assert records == []
    finally:
        resume.set()
        worker.join(5)
        installation.remove()


def test_removal_before_monitor_is_published_cancels_preparation(app, monkeypatch):
    installation = Installation()
    original = native.BoundaryMonitor

    def prepare_then_remove(*args):
        monitor = original(*args)
        assert not installation.remove()
        return monitor

    monkeypatch.setattr(native, "BoundaryMonitor", prepare_then_remove)
    assert not installation.install([request(app)], lambda record: None)
    assert installation.tool_id is None


def test_removal_closes_install_that_finishes_before_cleanup_lock(app, monkeypatch):
    installation = Installation()
    selected = request(app)
    records = []
    original_lock = installation._operation
    original_register = sys.monitoring.register_callback

    class InterruptedLock:
        pending = True

        def acquire(self, *, blocking):
            if self.pending:
                self.pending = False
                assert installation.install([selected], records.append)
            return original_lock.acquire(blocking=blocking)

        def release(self):
            original_lock.release()

    def run_during_cleanup(tool, event, callback):
        if callback is None:
            assert app.run(41) == {"total": 42}
        return original_register(tool, event, callback)

    monkeypatch.setattr(installation, "_operation", InterruptedLock())
    monkeypatch.setattr(sys.monitoring, "register_callback", run_during_cleanup)
    assert installation.remove()
    assert installation.tool_id is None
    assert records == []


def test_concurrent_install_cannot_change_successful_finalization(app):
    installation = Installation()
    selected = request(app)
    probe, finished, stop = threading.Event(), threading.Event(), threading.Event()
    competing, records = [], []

    def contender():
        while probe.wait(5):
            probe.clear()
            if stop.is_set():
                return
            competing.append(installation.install([selected], records.append))
            finished.set()

    def trace(frame, event, arg):
        # Probe each scheduling boundary, including finalization, without selecting a line
        # number or assuming the installer's particular synchronization implementation.
        if (
            event == "line"
            and frame.f_locals.get("self") is installation
            and frame.f_code.co_name in {"install", "_install"}
            and installation.tool_id is not None
        ):
            finished.clear()
            probe.set()
            assert finished.wait(5)
        return trace

    worker = threading.Thread(target=contender)
    worker.start()
    previous_trace = sys.gettrace()
    try:
        sys.settrace(trace)
        installed = installation.install([selected], records.append)
        sys.settrace(previous_trace)
        assert installed
        assert competing and not any(competing)
        assert installation.tool_id is not None
        assert app.run(41) == {"total": 42}
        assert [record.event for record in records] == ["enter", "return"]
    finally:
        sys.settrace(previous_trace)
        stop.set()
        probe.set()
        worker.join(5)
        installation.remove()


@pytest.mark.parametrize("concurrent", [False, True])
def test_callback_fault_survives_removal_and_reinstallation(app, concurrent):
    installation = Installation()
    entered, resume = threading.Event(), threading.Event()
    results = []

    def consumer(record):
        if concurrent:
            entered.set()
            assert resume.wait(5)
        else:
            assert installation.remove()
        raise RuntimeError("late callback fault")

    selected = request(app, points=("return",))
    worker = threading.Thread(target=lambda: results.append(app.run(41)))
    try:
        assert installation.install([selected], consumer)
        if concurrent:
            worker.start()
            assert entered.wait(5)
            assert installation.remove()
            assert installation.install([selected], lambda record: None)
            resume.set()
            worker.join(5)
            assert not worker.is_alive()
            assert results == [{"total": 42}]
        else:
            assert app.run(41) == {"total": 42}
        assert installation.faults == 1
        assert installation.remove()
        assert installation.faults == 1
    finally:
        resume.set()
        if worker.ident is not None:
            worker.join(5)
        installation.remove()


def test_code_is_revalidated_after_hooks_are_staged(app, monkeypatch):
    original = sys.monitoring.set_local_events
    old_code = app.run.__code__
    tools = []

    def change_after_staging(tool, code, mask):
        original(tool, code, mask)
        tools.append(tool)
        if mask:
            app.run.__code__ = old_code.replace()

    monkeypatch.setattr(sys.monitoring, "set_local_events", change_after_staging)
    installation = Installation()
    assert not installation.install([request(app)], lambda record: None)
    assert installation.reason == "code_changed"
    assert sys.monitoring.get_tool(tools[0]) is None
    assert sys.monitoring.get_local_events(tools[0], old_code) == 0
    assert sys.monitoring.get_local_events(tools[0], app.run.__code__) == 0


def test_cleanup_failure_keeps_inert_claim_for_retry(app, monkeypatch):
    original = sys.monitoring.register_callback
    installation = Installation()
    records = []
    assert installation.install([request(app)], records.append)
    tool = installation.tool_id

    def refuse_unregister(tool, event, callback):
        if callback is None:
            raise RuntimeError("temporary audit refusal")
        return original(tool, event, callback)

    monkeypatch.setattr(sys.monitoring, "register_callback", refuse_unregister)
    try:
        assert not installation.remove()
        assert sys.monitoring.get_tool(tool) is not None
        app.run(1)
        assert records == []
    finally:
        monkeypatch.setattr(sys.monitoring, "register_callback", original)
        assert installation.remove()
    assert sys.monitoring.get_tool(tool) is None


def test_full_tool_slots_are_refused_without_touching_their_owners(app):
    claimed = []
    try:
        for tool in (3, 4):
            if sys.monitoring.get_tool(tool) is None:
                sys.monitoring.use_tool_id(tool, "occupied")
                claimed.append(tool)
        before = [sys.monitoring.get_tool(tool) for tool in range(6)]
        installation = Installation()
        assert not installation.install([request(app)], lambda record: None)
        assert installation.reason == "tool_unavailable"
        assert [sys.monitoring.get_tool(tool) for tool in range(6)] == before
        assert installation.tool_id is None
    finally:
        for tool in claimed:
            sys.monitoring.free_tool_id(tool)


def test_consumer_can_remove_its_own_installation(app):
    installation = Installation()
    records = []

    def remove_from_consumer(record):
        records.append(record.event)
        assert installation.remove()

    assert installation.install([request(app)], remove_from_consumer)
    assert app.run(1) == {"total": 2}
    assert records == ["enter"]
    assert installation.tool_id is None


def test_reentrant_install_cannot_change_outer_install_result(app, monkeypatch):
    original = sys.monitoring.register_callback
    installation = Installation()
    records = []
    tried = False

    def try_another_install(tool, event, callback):
        nonlocal tried
        if callback is not None and not tried:
            tried = True
            assert not installation.install([request(app)], records.append)
        return original(tool, event, callback)

    monkeypatch.setattr(sys.monitoring, "register_callback", try_another_install)
    try:
        assert installation.install([request(app)], records.append)
        assert installation.tool_id is not None
        assert app.run(0) == {"total": 1}
        assert [record.event for record in records] == ["enter", "return"]
    finally:
        installation.remove()


def test_unselected_unwind_and_consumer_calls_are_not_captured(app):
    records = []
    installation = Installation()

    def consumer(record):
        records.append(record)
        assert app.run(2) == {"total": 3}

    def unrelated():
        raise ValueError("unselected")

    try:
        assert installation.install([request(app)], consumer)
        for _ in range(3):
            with pytest.raises(ValueError):
                unrelated()
        assert records == []
        assert app.run(1) == {"total": 2}
        assert [record.event for record in records] == ["enter", "return"]
        assert installation.faults == 0
    finally:
        installation.remove()


def test_selected_code_and_consumer_are_released_after_removal(app):
    import gc
    import weakref

    class Consumer:
        def __call__(self, record):
            pass

    consumer = Consumer()
    consumer_ref = weakref.ref(consumer)
    original_code = weakref.ref(app.run.__code__)
    installation = Installation()
    assert installation.install([request(app)], consumer)
    app.run.__code__ = app.run.__code__.replace()
    del consumer
    assert installation.remove()
    gc.collect()
    assert consumer_ref() is None
    assert original_code() is None


def test_removal_does_not_touch_a_new_owner_of_the_same_slot(app):
    installation = Installation()
    assert installation.install([request(app)], lambda record: None)
    tool = installation.tool_id
    sys.monitoring.set_events(tool, 0)
    sys.monitoring.set_local_events(tool, app.run.__code__, 0)
    for event in (
        sys.monitoring.events.PY_START,
        sys.monitoring.events.PY_RETURN,
        sys.monitoring.events.PY_UNWIND,
    ):
        sys.monitoring.register_callback(tool, event, None)
    sys.monitoring.free_tool_id(tool)
    sys.monitoring.use_tool_id(tool, "new owner")
    callback = lambda code, offset: None
    sys.monitoring.register_callback(tool, sys.monitoring.events.PY_START, callback)
    sys.monitoring.set_local_events(
        tool, app.run.__code__, sys.monitoring.events.PY_START
    )
    try:
        assert not installation.remove()
        assert installation.reason == "tool_ownership_lost"
        assert sys.monitoring.get_tool(tool) == "new owner"
        assert (
            sys.monitoring.get_local_events(tool, app.run.__code__)
            == sys.monitoring.events.PY_START
        )
        assert (
            sys.monitoring.register_callback(tool, sys.monitoring.events.PY_START, None)
            is callback
        )
    finally:
        sys.monitoring.set_local_events(tool, app.run.__code__, 0)
        sys.monitoring.free_tool_id(tool)


def test_native_panic_does_not_escape_or_print_and_guard_recovers(app, capsys):
    installation = Installation()
    records = []
    try:
        assert installation.install([request(app)], records.append)
        if not hasattr(installation._monitor, "_test_fail_next_callback"):
            if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER") == "1":
                pytest.fail("adapter test surface is required")
            pytest.skip("needs the adapter test surface")
        installation._monitor._test_fail_next_callback()
        assert app.run(41) == {"total": 42}
        assert [record.event for record in records] == ["return"]
        assert installation.faults == 1
        error = ValueError("host exception")
        installation._monitor._test_fail_next_callback()
        with pytest.raises(ValueError) as caught:
            app.run(0, error)
        assert caught.value is error
        assert [record.event for record in records] == ["return", "unwind"]
        assert installation.faults == 2
        assert capsys.readouterr() == ("", "")
    finally:
        installation.remove()


def test_field_aliases_share_one_prepared_read(app):
    original = request(app)
    aliases = tuple(
        BoundaryRead(f"alias_{i}", "args:value", (), "int") for i in range(12)
    )
    selected = BoundaryRequest(
        original.module, original.symbol, original.code_generation, {"enter": aliases}
    )
    records = []
    installation = Installation()
    try:
        assert installation.install([selected], records.append)
        app.run(41)
        assert len(records) == 1
        assert values(records[0]) == {f"alias_{i}": (41, "valid") for i in range(12)}
    finally:
        installation.remove()


@pytest.mark.parametrize("takeover", [False, True])
def test_real_audit_hook_cannot_make_rollback_erase_displaced_callback(takeover):
    import subprocess
    import textwrap

    script = textwrap.dedent("""
        import sys, types
        from struct_sdk_native import _native
        from struct_sdk_native.monitoring import BoundaryRead, BoundaryRequest, Installation
        app = types.ModuleType('_audit_app')
        exec('def run(value): return value', app.__dict__)
        sys.modules[app.__name__] = app
        generation = _native.resolve_targets([(app.__name__, 'run')], 100000)[0].code_generation
        request = BoundaryRequest(app.__name__, 'run', generation, {'enter': (BoundaryRead('v', 'args:value', (), 'int'),)})
        m = sys.monitoring
        tool = 3
        seen = []
        def previous(code, offset): seen.append(code)
        if not TAKEOVER:
            # A callback left on a free tool ID. 3.14's free_tool_id clears the tool's callbacks,
            # so it is registered after the free, which every version allows.
            m.use_tool_id(tool, 'old')
            m.free_tool_id(tool)
            m.register_callback(tool, m.events.PY_START, previous)
        installation = Installation()
        armed = True
        def audit(event, args):
            global armed
            if event == 'sys.monitoring.register_callback' and armed:
                armed = False
                if TAKEOVER:
                    m.free_tool_id(tool)
                    m.use_tool_id(tool, 'new owner')
                    m.register_callback(tool, m.events.PY_START, previous)
                    m.set_local_events(tool, app.run.__code__, m.events.PY_START)
                else:
                    raise RuntimeError('audit refusal before callback replacement')
        sys.addaudithook(audit)
        assert not installation.install([request], lambda record: None)
        assert installation.tool_id is None
        if TAKEOVER:
            assert m.get_tool(tool) == 'new owner'
            app.run(1)
            assert seen == [app.run.__code__]
        else:
            assert m.get_tool(tool) is None
        assert m.register_callback(tool, m.events.PY_START, None) is previous
        assert m.register_callback(tool, m.events.PY_RETURN, None) is None
        assert m.register_callback(tool, m.events.PY_UNWIND, None) is None
        print('preserved')
    """).replace("TAKEOVER", repr(takeover))
    result = subprocess.run(
        [sys.executable, "-c", script],
        check=False,
        text=True,
        capture_output=True,
        timeout=15,
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == "preserved"


@pytest.mark.skipif(
    sys.version_info < (3, 14), reason="3.14's free_tool_id clears the tool's callbacks"
)
@pytest.mark.parametrize("claimed_before_retry", [False, True])
def test_a_refused_restore_after_free_is_retried_by_the_next_remove(claimed_before_retry):
    import subprocess
    import textwrap

    script = textwrap.dedent("""
        import sys, types
        from struct_sdk_native import _native
        from struct_sdk_native.monitoring import BoundaryRead, BoundaryRequest, Installation
        app = types.ModuleType('_audit_app')
        exec('def run(value): return value', app.__dict__)
        sys.modules[app.__name__] = app
        generation = _native.resolve_targets([(app.__name__, 'run')], 100000)[0].code_generation
        request = BoundaryRequest(app.__name__, 'run', generation, {'enter': (BoundaryRead('v', 'args:value', (), 'int'),)})
        m = sys.monitoring
        tool = 3
        def previous(code, offset): pass
        m.use_tool_id(tool, 'old')
        m.free_tool_id(tool)
        m.register_callback(tool, m.events.PY_START, previous)
        installation = Installation()
        armed = True
        def audit(event, args):
            global armed
            # Refuse the first registration on the freed ID: the rollback's restore after
            # free_tool_id. The install finds `previous` on the claimed ID and rolls back.
            if event == 'sys.monitoring.register_callback' and armed and m.get_tool(tool) is None:
                armed = False
                raise RuntimeError('audit refusal after free')
        sys.addaudithook(audit)
        assert not installation.install([request], lambda record: None)
        assert not armed and installation.tool_id == tool and m.get_tool(tool) is None
        assert m.register_callback(tool, m.events.PY_START, None) is None
        if CLAIMED:
            # Another tool claims the free ID before the retry: Struct must leave it alone.
            seen = []
            def started(code, offset): seen.append(('start', code))
            def returned(code, offset, value): seen.append(('return', code))
            m.use_tool_id(tool, 'foreign')
            m.register_callback(tool, m.events.PY_START, started)
            m.register_callback(tool, m.events.PY_RETURN, returned)
            m.set_events(tool, m.events.PY_RETURN)
            m.set_local_events(tool, app.run.__code__, m.events.PY_START)
            assert installation.remove()
            assert installation.tool_id is None and m.get_tool(tool) == 'foreign'
            assert m.get_events(tool) == m.events.PY_RETURN
            assert m.get_local_events(tool, app.run.__code__) == m.events.PY_START
            assert app.run(1) == 1
            # The global PY_RETURN also reports Struct's own removal code: keep app.run's events.
            ran = [event for event in seen if event[1] is app.run.__code__]
            assert ran == [('start', app.run.__code__), ('return', app.run.__code__)]
            assert m.register_callback(tool, m.events.PY_START, None) is started
            assert m.register_callback(tool, m.events.PY_RETURN, None) is returned
            print('left alone')
        else:
            assert installation.remove()
            assert installation.tool_id is None and m.get_tool(tool) is None
            assert m.get_events(tool) == 0 and m.get_local_events(tool, app.run.__code__) == 0
            assert m.register_callback(tool, m.events.PY_START, None) is previous
            print('restored')
    """).replace("CLAIMED", repr(claimed_before_retry))
    result = subprocess.run(
        [sys.executable, "-c", script],
        check=False,
        text=True,
        capture_output=True,
        timeout=15,
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == ("left alone" if claimed_before_retry else "restored")


@pytest.mark.parametrize("remove_first", [False, True])
def test_independent_requests_share_physical_hook_and_obey_removal(app, remove_first):
    records = []
    installation = Installation()

    def receive(record):
        records.append(record)
        if remove_first:
            assert installation.remove()

    selected = request(app, points=("return",))
    try:
        assert installation.install([selected, selected], receive)
        assert app.run(41) == {"total": 42}
        assert [record.request_index for record in records] == (
            [0] if remove_first else [0, 1]
        )
        assert all(
            record.actions == [("/capture", "run", None, None)] for record in records
        )
    finally:
        assert installation.remove()
