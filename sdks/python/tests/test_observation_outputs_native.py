"""Opt-in real SIL -> release native hooks -> real outputs acceptance.

Run explicitly with CPython 3.12 and the built native module. No services/credentials.

Observation spans are native records: the span tests run a real SDK
(``native``), read the spans back with the codec, and read what is current from OpenTelemetry
with the Observation span set current there, as when Struct is the only tracer. A paired
definition's events are native records too, read back the same way.
"""

import json
import os
import sys
import time
import types
from threading import Event, Thread

import pytest
from opentelemetry import baggage, context, trace
from opentelemetry.sdk.trace.sampling import ALWAYS_OFF
from struct_sdk_native import sil
from struct_sdk_native import lifecycle as lifecycle_module
from struct_sdk_native.lifecycle import Expiry

from .test_observation_outputs import pipeline as pipeline


if not sil.compiler_status().available or sys.version_info[:2] not in ((3, 12), (3, 13), (3, 14)):
    if os.environ.get("STRUCT_OBSERVATIONS_REQUIRE_NATIVE"):
        raise RuntimeError("acceptance requires the release CPython 3.12, 3.13 or 3.14 native module")
    pytest.skip("requires CPython 3.12, 3.13 or 3.14 native hooks", allow_module_level=True)



@pytest.fixture
def app():
    mod = types.ModuleType("_observation_output_app")
    exec(
        compile(
            """
def run(value, body=None):
    if body is not None:
        body()
    return value
""",
            "/app/observation_sample.py",
            "exec",
        ),
        mod.__dict__,
    )
    sys.modules[mod.__name__] = mod
    yield mod
    del sys.modules[mod.__name__]


def source(app, *, parent="current"):
    return {
        "target": {"module": app.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}, "capture": {}},
        "end": {"events": ["return", "unwind"]},
        "emit": {
            "span": {"name": "observed.run", "kind": "internal", "parent": parent},
            "event": {"name": "started"},
        },
        "on": [
            {
                "at": {"event": "return"},
                "capture": {
                    "value": {"read": "result", "type": "int"},
                    "duration": {"read": "duration_s", "type": "float"},
                },
                "emit": {
                    "event": {
                        "name": "returned",
                        "attributes": {"value": {"field": "value"}},
                    },
                    "metrics": [
                        {
                            "name": "observed.duration",
                            "type": "histogram",
                            "unit": "s",
                            "value": {"field": "duration"},
                        }
                    ],
                    "span_update": {
                        "target": "observation",
                        "attributes": {"value": {"field": "value"}},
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
                    "span_update": {
                        "target": "observation",
                        "status": {"code": "error"},
                        "attributes": {"error.type": {"field": "error"}},
                    },
                },
            },
        ],
    }


@pytest.fixture
def start(monkeypatch):
    # Imported here: the compact event tests import this module at their top.
    from .test_observation_compact_events import starting

    yield from starting(monkeypatch)


@pytest.fixture
def native(start):
    """A real SDK whose Observation spans are read back with the codec (``_native_spans``). The
    application's spans here are OpenTelemetry's, so they are the trace source even where
    ddtrace is installed."""
    from ._native_spans import Native

    def begin(*, set_current=False, **init):
        return Native(start(**{"trace_source": "opentelemetry", **init}), set_current=set_current)

    return begin


def hex_span(span_context):
    return "%016x" % span_context.span_id


def hex_trace(span_context):
    return "%032x" % span_context.trace_id


def logged_span(record):
    """The span ID an event record names, as hex."""
    return record["trace"][1].hex()


def _link_attributes(link):
    """A decoded link's attribute bytes (``decode_observation_spans`` gives their debug form)."""
    return bytes(json.loads(link["attributes"].split("bytes: ", 1)[1].rstrip(" }")))


def warnings(caplog):
    return [r for r in caplog.records if r.levelno >= 30]


def test_real_span_parent_children_events_and_unwind(app, pipeline, native, caplog):
    observed = native(set_current=True)
    observed.install(source(app))
    tracer = pipeline.traces.get_tracer("host")
    inside = []
    with tracer.start_as_current_span("parent") as parent:

        def child():
            inside.append(trace.get_current_span().get_span_context())
            with tracer.start_as_current_span("child"):
                pass

        assert app.run(42, child) == 42
        assert trace.get_current_span() is parent
        error = ValueError("same exception")

        def fail():
            raise error

        with pytest.raises(ValueError) as caught:
            app.run(43, fail)
        assert caught.value is error
        assert trace.get_current_span() is parent
    returned, unwound = sorted(observed.spans(2), key=lambda s: "value" not in s["attributes"])
    assert returned["name"] == unwound["name"] == "observed.run"
    for span in (returned, unwound):
        assert span["trace_id"] == hex_trace(parent.get_span_context())
        assert span["parent_span_id"] == hex_span(parent.get_span_context())
        assert span["completion"] == "ended"
    # Inside, the Observation span was current: a span opened there is its child.
    assert hex_span(inside[0]) == returned["span_id"]
    [child_span] = [s for s in pipeline.spans.get_finished_spans() if s.name == "child"]
    assert hex_span(child_span.parent) == returned["span_id"]
    assert returned["attributes"]["value"] == 42 and returned["status_code"] == 0
    assert unwound["status_code"] == 2 and unwound["attributes"]["error.type"] == "ValueError"
    logs = observed.logs()
    assert [r["name"] for r in logs] == ["started", "returned", "started", "exception"]
    assert [logged_span(r) for r in logs] == [returned["span_id"]] * 2 + [unwound["span_id"]] * 2
    assert len({r["attributes"]["log.record.uid"] for r in logs}) == 4
    # Observation spans reach no tracer provider; metric outputs are added natively.
    assert [s.name for s in pipeline.spans.get_finished_spans()] == ["child", "parent"]
    assert pipeline.reader.get_metrics_data() is None
    observed.settled()
    assert not warnings(caplog)


@pytest.mark.parametrize("mode", ["stopped", "expired"])
def test_real_incomplete_closes_once_and_restores_on_owner_thread(app, pipeline, native, mode):
    observed = native(set_current=True)
    # The overlay expires at 2026-11-05T06:45:00Z: installed well before it.
    observed.owner.client.clock = lambda: 0.0
    entered, resume = Event(), Event()
    restored = []
    worker = None
    try:
        [artifact] = observed.install(source(app), overlay="temporary" if mode == "expired" else None)

        def body():
            entered.set()
            assert resume.wait(5)

        def work():
            with pipeline.traces.get_tracer("host").start_as_current_span("thread-parent") as parent:
                app.run(42, body)
                restored.append(trace.get_current_span() is parent)

        worker = Thread(target=work)
        worker.start()
        assert entered.wait(5)
        if mode == "stopped":
            assert observed.stop(artifact) == 1
        else:
            # The overlay's deadline, reached, as a later pass hands it to native: nothing else
            # in the installed set changes.
            runtime = observed.lifecycle
            prepared = runtime.prepare(
                [],
                generation=runtime.drain()["generation"] + 1,
                publication_revision=1,
                scope_incarnation=observed.owner.client._current.scope.incarnation,
                replace=False,
                expiries=[Expiry("temporary", 1, runtime.request_time_ns(), 0, 0)],
            )
            assert prepared is not None
            assert runtime.activate(prepared)
        # The span ended there, before the function returned.
        [span] = observed.spans(1)
        assert span["completion"] == mode
        assert span["status_code"] == 0 and "value" not in span["attributes"]
        assert observed.lifecycle.drain()["awaiting_cleanup"] == 1
        resume.set()
        worker.join(5)
        assert restored == [True]
        observed.settled()
        assert observed.events() == ["started"]
        assert [s["span_id"] for s in observed.spans(1)] == [span["span_id"]]
    finally:
        resume.set()
        if worker:
            worker.join(5)


@pytest.mark.parametrize("expired_deadline", [False, True])
@pytest.mark.parametrize("span", [False, True])
def test_shutdown_retains_original_thread_cleanup(app, pipeline, native, expired_deadline, span):
    observed = native(set_current=True)
    runtime = observed.lifecycle
    entered, resume = Event(), Event()
    restored = []

    def body():
        entered.set()
        assert resume.wait(5)

    def work():
        with pipeline.traces.get_tracer("host").start_as_current_span("parent") as parent:
            assert app.run(42, body) == 42
            restored.append(trace.get_current_span() is parent)

    worker = Thread(target=work)
    try:
        definition = source(app)
        if not span:
            del definition["emit"]["span"]
            for terminal in definition["on"]:
                del terminal["emit"]["span_update"]
        observed.install(definition)
        worker.start()
        assert entered.wait(5)
        runtime.shutdown(time.monotonic() + (-1 if expired_deadline else 1))
        assert runtime._shutdown_executor.completed.wait(5)
        assert runtime.shutdown(time.monotonic() + 1).cleanup_complete is (not span)
        assert runtime.drain()["awaiting_cleanup"] == int(span)
        resume.set()
        worker.join(5)
        assert not worker.is_alive()
        assert restored == [True]
        assert observed.session.stats()["open_invocation_keys"] == runtime.drain()["entries"] == 0
        assert runtime.shutdown(time.monotonic() + 1).cleanup_complete
        spans = observed.spans(int(span), timeout=10.0 if span else 0.5)
        assert len(spans) == int(span)
        for ended in spans:
            assert ended["completion"] == "shutdown"
            assert "value" not in ended["attributes"]
        assert observed.events() == ["started"]
    finally:
        resume.set()
        if worker.ident is not None:
            worker.join(5)


@pytest.mark.parametrize("span", [False, True])
@pytest.mark.parametrize("suppression", ["otel", "sdk"])
def test_suppressed_terminal_releases_output_state(app, pipeline, native, span, suppression):
    observed = native()
    definition = source(app)
    if not span:
        del definition["emit"]["span"]
        for terminal in definition["on"]:
            del terminal["emit"]["span_update"]
    token = None
    scope = lifecycle_module.suppress_capture()

    def body():
        nonlocal token
        if suppression == "otel":
            token = context.attach(
                context.set_value(context._SUPPRESS_INSTRUMENTATION_KEY, True)
            )
        else:
            scope.__enter__()

    observed.install(definition)
    with pipeline.traces.get_tracer("host").start_as_current_span("parent") as parent:
        try:
            assert app.run(42, body) == 42
            assert trace.get_current_span() is parent
            assert observed.session.stats()["open_invocation_keys"] == observed.lifecycle.drain()["entries"] == 0
        finally:
            if token is not None:
                context.detach(token)
            elif suppression == "sdk":
                scope.__exit__(None, None, None)
    spans = observed.spans(int(span), timeout=10.0 if span else 0.5)
    assert len(spans) == int(span)
    # The span still ends, with its start's contribution alone: no terminal output ran.
    assert all(s["completion"] == "ended" and len(s["contributions"]) == 1 for s in spans)
    assert observed.events() == ["started"]
    assert pipeline.reader.get_metrics_data() is None
    observed.settled()


def test_terminal_after_disarm_before_shutdown_worker_restores_context(
    app, pipeline, native, monkeypatch
):
    release = Event()
    run = lifecycle_module._ShutdownExecutor._run

    def delayed(executor):
        assert release.wait(5)
        run(executor)

    monkeypatch.setattr(lifecycle_module._ShutdownExecutor, "_run", delayed)
    observed = native(set_current=True)
    runtime = observed.lifecycle
    try:
        observed.install(source(app))
        with pipeline.traces.get_tracer("host").start_as_current_span("parent") as parent:
            assert app.run(42, lambda: runtime.shutdown(time.monotonic() - 1)) == 42
            assert trace.get_current_span() is parent
            assert observed.session.stats()["open_invocation_keys"] == runtime.drain()["entries"] == 0
        [span] = observed.spans(1)
        assert span["completion"] == "shutdown"
        release.set()
        assert runtime.shutdown(time.monotonic() + 1).cleanup_complete
    finally:
        release.set()


@pytest.mark.parametrize(
    "parent",
    [
        "root",
        {
            "context": {
                "trace_id": "1" * 32,
                "span_id": "2" * 16,
                "trace_flags": 1,
                "remote": True,
            }
        },
    ],
)
def test_explicit_parent_and_root_keep_baggage(app, pipeline, native, parent):
    observed = native(set_current=True)
    token = context.attach(baggage.set_baggage("account", "demo"))
    seen = []
    try:
        observed.install(source(app, parent=parent))
        with pipeline.traces.get_tracer("host").start_as_current_span("host") as host:

            def check_baggage():
                seen.append(trace.get_current_span().get_span_context())
                assert baggage.get_baggage("account") == "demo"

            app.run(1, check_baggage)
            assert baggage.get_baggage("account") == "demo"
            assert trace.get_current_span() is host
        [span] = observed.spans(1)
        # The Observation span was current inside, with the baggage kept beside it.
        assert hex_span(seen[0]) == span["span_id"]
        if parent == "root":
            assert span["parent_span_id"] is None
            assert span["trace_id"] != hex_trace(host.get_span_context())
        else:
            assert span["parent_span_id"] == "2" * 16 and span["trace_id"] == "1" * 32
            # OTLP's span flags: the parent's remote bit is known, and it is remote.
            assert span["flags"] & 0x300 == 0x300
    finally:
        context.detach(token)


def test_an_unsampled_parent_suppresses_neither_the_span_nor_its_events(app, pipeline, native):
    pipeline.traces.sampler = ALWAYS_OFF
    observed = native(set_current=True)
    observed.install(source(app))
    with pipeline.traces.get_tracer("host").start_as_current_span("host") as host:
        assert not host.get_span_context().trace_flags.sampled
        app.run(1)
    assert not pipeline.spans.get_finished_spans()
    [span] = observed.spans(1)
    # Sent whatever the host sampled, in the host's trace, always sampled.
    assert span["parent_span_id"] == hex_span(host.get_span_context())
    assert span["flags"] & 1
    logs = observed.logs()
    assert [r["name"] for r in logs] == ["started", "returned"]
    assert [logged_span(r) for r in logs] == [span["span_id"]] * 2
    # Metrics are added natively, never by this adapter: the native suite checks a sampled-out
    # span's metric (`test_an_unsampled_span_leaves_its_definitions_metrics_counted`).
    assert pipeline.reader.get_metrics_data() is None


@pytest.mark.parametrize("initial_missing", [True, False])
def test_field_states_only_describe_absent_attributes_after_updates(app, native, initial_missing):
    observed = native()
    definition = source(app)
    definition["start"]["capture"]["initial"] = {
        "read": "args['body']" if initial_missing else "args['value']",
        "type": "string",
    }
    definition["emit"]["span"]["attributes"] = {"shared": {"field": "initial"}}
    definition["on"][0]["capture"]["later"] = {
        "read": "result" if initial_missing else "args['body']",
        "type": "string",
    }
    definition["on"][0]["emit"]["span_update"]["attributes"] = {"shared": {"field": "later"}}
    observed.install(definition)
    app.run("value")
    [span] = observed.spans(1)
    # Each contribution sends its own value or state, in write order.
    missing = {"state": "null"}
    assert [c["fields"] for c in span["contributions"]] == (
        [[missing], ["value"]] if initial_missing else [["value"], [missing]]
    )
    # Rebuilt as today: a state describes only an attribute absent after every update.
    assert span["attributes"]["shared"] == "value" and "shared" not in span["states"]


def test_stop_ends_every_running_span_once_and_each_thread_gets_its_context_back(
    app, pipeline, native
):
    observed = native(set_current=True)
    entered = [Event(), Event()]
    resume = [Event(), Event()]
    restored = []

    def work(index):
        def body():
            entered[index].set()
            assert resume[index].wait(5)

        app.run(index, body)
        restored.append(trace.get_current_span() is trace.INVALID_SPAN)

    workers = [Thread(target=work, args=(i,)) for i in range(2)]
    try:
        [artifact] = observed.install(source(app))
        for i, worker in enumerate(workers):
            worker.start()
            assert entered[i].wait(5)
        stopper = Thread(target=lambda: observed.stop(artifact))
        stopper.start()
        stopper.join(5)
        assert not stopper.is_alive()
        stopped = observed.spans(2)
        for event in resume:
            event.set()
        for worker in workers:
            worker.join(5)
            assert not worker.is_alive()
        spans = observed.spans(2)
        assert [s["span_id"] for s in spans] == [s["span_id"] for s in stopped]
        assert len({s["span_id"] for s in spans}) == 2
        assert all(s["completion"] == "stopped" for s in spans)
        assert restored == [True, True]
        observed.settled()
    finally:
        for event in resume:
            event.set()
        for worker in workers:
            if worker.ident:
                worker.join(5)


def test_stop_during_span_start_never_leaves_an_ended_span_current(app, pipeline, native):
    """The one Python call a span start makes (building OpenTelemetry's Context, when Struct is
    the only tracer) lets another thread stop the invocation mid-start."""
    from struct_sdk._observations.native_events import otel_span_current

    observed = native()
    variable, build, _restore = otel_span_current()
    building, stopped = Event(), Event()
    first = [True]

    def slow_build(trace_id, span_id, trace_state):
        if first[0]:
            first[0] = False
            building.set()
            assert stopped.wait(5)
        return build(trace_id, span_id, trace_state)

    assert observed.session.native.set_span_current(variable, slow_build)
    [artifact] = observed.install(source(app))

    def stop():
        assert building.wait(5)
        assert observed.stop(artifact) == 1
        stopped.set()

    stopper = Thread(target=stop)
    stopper.start()
    inside = []
    with pipeline.traces.get_tracer("host").start_as_current_span("host") as host:
        app.run(1, lambda: inside.append(trace.get_current_span()))
        assert trace.get_current_span() is host
    stopper.join(5)
    assert stopped.is_set()
    # The start re-checks the stop before it claims a slot: no span, and nothing of the
    # Observation's was set current; the stop fenced the start's other outputs too.
    assert inside == [host]
    assert not observed.spans(1, timeout=0.5)
    assert observed.events() == []
    observed.settled()


def test_invalid_explicit_parent_keeps_independent_outputs_and_original_context(
    app, pipeline, native, caplog
):
    observed = native(set_current=True)
    observed.install(
        source(
            app,
            parent={
                "context": {
                    "trace_id": "bad",
                    "span_id": "2" * 16,
                    "trace_flags": 1,
                    "remote": True,
                }
            },
        ),
    )
    inside = []
    with pipeline.traces.get_tracer("host").start_as_current_span("host") as host:
        app.run(1, lambda: inside.append(trace.get_current_span()))
        assert trace.get_current_span() is host
    # No span started, so nothing of the Observation's was ever current.
    assert inside == [host]
    assert not observed.spans(1, timeout=0.5)
    assert [s.name for s in pipeline.spans.get_finished_spans()] == ["host"]
    logs = observed.logs()
    assert [r["name"] for r in logs] == ["started", "returned"]
    assert {logged_span(r) for r in logs} == {hex_span(host.get_span_context())}
    assert pipeline.reader.get_metrics_data() is None  # Metrics are added natively.
    assert observed.settled()["span_refused_invalid_parent"] == 1
    assert not warnings(caplog)


def test_recursive_calls_restore_each_span(app, native, caplog):
    observed = native(set_current=True)
    observed.install(source(app))
    seen = []

    def recurse():
        parent = trace.get_current_span()
        app.run(2, lambda: seen.append(trace.get_current_span().get_span_context()))
        assert trace.get_current_span() is parent
        seen.append(parent.get_span_context())

    app.run(1, recurse)
    assert trace.get_current_span() is trace.INVALID_SPAN
    by_value = {s["attributes"]["value"]: s for s in observed.spans(2)}
    outer, inner = by_value[1], by_value[2]
    assert inner["parent_span_id"] == outer["span_id"] and inner["trace_id"] == outer["trace_id"]
    assert [hex_span(s) for s in seen] == [inner["span_id"], outer["span_id"]]
    observed.settled()
    assert not warnings(caplog)


def test_sibling_outputs_share_context_until_creator_terminal(app, native):
    observed = native(set_current=True)
    definitions = [
        {
            "target": {"module": app.__name__, "symbol": "run"},
            "at": {"event": event},
            "capture": {},
            "emit": {
                "event": {"name": "sibling-" + event},
                "span_update": {"target": "current", "attributes": {event: True}},
            },
        }
        for event in ("enter", "return")
    ] + [source(app)]
    artifacts = observed.install(*definitions, revision=3)
    with trace.use_span(trace.NonRecordingSpan(trace.SpanContext(0x1234, 0x56, False, trace.TraceFlags(1)))):
        app.run(1)
    [span] = observed.spans(1)
    assert span["name"] == "observed.run"
    assert span["attributes"]["enter"] and span["attributes"]["return"]
    assert {c["observation"] for c in span["contributions"]} == {
        observed.observation(a) for a in artifacts
    }
    assert {c["revision"] for c in span["contributions"]} == {3}
    logs = observed.logs()
    assert [r["name"] for r in logs] == [
        "started",
        "sibling-enter",
        "sibling-return",
        "returned",
    ]
    assert {logged_span(r) for r in logs} == {span["span_id"]}
    observed.settled()


def test_start_fields_and_terminal_span_name_status_links(app, native, caplog):
    observed = native()
    definition = source(app)
    definition["start"]["capture"]["label"] = {
        "read": "args['value']",
        "type": "string",
    }
    definition["emit"]["event"]["attributes"] = {"label": {"field": "label"}}
    link = {
        "context": {
            "trace_id": "3" * 32,
            "span_id": "4" * 16,
            "trace_flags": 1,
            "remote": True,
            "tracestate": "tenant=demo",
        },
        "attributes": {"label": {"field": "label"}},
    }
    definition["emit"]["span"]["links"] = [
        link,
        {"context": {**link["context"], "trace_id": "invalid"}},
    ]
    returned = definition["on"][0]
    returned["capture"]["renamed"] = {"read": "result", "type": "string"}
    returned["capture"]["absent"] = {"read": "args['body']", "type": "string"}
    returned["emit"]["span_update"].update(
        {
            "name": {"field": "renamed"},
            "links": [{**link, "attributes": {"label": {"field": "renamed"}}}],
            "status": {"code": "error", "description": {"field": "absent"}},
            "attributes": {"missing": {"field": "absent"}},
        }
    )
    observed.install(definition)
    assert app.run("renamed") == "renamed"
    [span] = observed.spans(1)
    assert span["name"] == "renamed" and span["status_code"] == 2
    assert span["status_message"] == "" and "missing" not in span["attributes"]
    assert span["states"] == {"missing": "null"}
    assert len(span["links"]) == 2
    assert all(link["trace_id"] == "3" * 32 and link["span_id"] == "4" * 16 for link in span["links"])
    assert all(link["trace_state"] == "tenant=demo" for link in span["links"])
    # Each link's attribute, as the codec reads its bytes: `label` = "renamed".
    assert all(_link_attributes(link) == b"\x05label\x03\x07renamed" for link in span["links"])
    logs = observed.logs()
    assert logs[0]["attributes"]["label"] == ("string_value", "renamed")
    assert observed.settled()["span_refused_invalid_link"] == 1
    assert not warnings(caplog)


@pytest.mark.parametrize("creates_span", [True, False])
def test_terminal_read_fault_still_drains_and_restores_context(
    app, pipeline, native, caplog, creates_span
):
    observed = native(set_current=True)
    runtime = observed.lifecycle
    if not hasattr(runtime._monitor, "_test_fail_next"):
        pytest.skip("fault injection is test-surface only")
    definition = source(app)
    if not creates_span:
        definition["emit"].pop("span")
        for trigger in definition["on"]:
            trigger["emit"].pop("span_update")
    observed.install(definition)
    with pipeline.traces.get_tracer("host").start_as_current_span("host") as host:
        app.run(1, runtime._monitor._test_fail_next)
        assert trace.get_current_span() is host
    spans = observed.spans(int(creates_span), timeout=10.0 if creates_span else 0.5)
    assert len(spans) == int(creates_span)
    if creates_span:
        # It ends at the return without the terminal's contribution.
        assert spans[0]["completion"] == "ended" and len(spans[0]["contributions"]) == 1
    assert observed.events() == ["started"]
    assert runtime.faults == 1
    observed.settled()
    assert not warnings(caplog)


def test_empty_runtime_name_keeps_the_existing_span_name(app, native):
    observed = native()
    definition = source(app)
    definition["on"][0]["capture"]["name"] = {"read": "result", "type": "string"}
    definition["on"][0]["emit"]["span_update"]["name"] = {"field": "name"}
    definition["on"][0]["emit"]["span_update"]["attributes"] = {}
    observed.install(definition)
    assert app.run("") == ""
    [span] = observed.spans(1)
    # The empty name is sent as the update's value; the rebuild keeps the creator's name.
    assert [c["fields"] for c in span["contributions"]] == [[], [""]]
    assert span["name"] == "observed.run"


def test_a_span_outlives_its_binding_and_is_written_with_the_plans_it_names(app, native):
    observed = native()
    entered, resume = Event(), Event()

    def body():
        entered.set()
        assert resume.wait(5)

    worker = Thread(target=lambda: app.run(1, body))
    try:
        observed.install(source(app))
        worker.start()
        assert entered.wait(5)
        # The Observation is withdrawn while its call runs: its span outputs are unregistered.
        observed.session.install([])
        resume.set()
        worker.join(5)
        assert not worker.is_alive()
        [span] = observed.spans(1)
        assert span["completion"] == "ended" and span["name"] == "observed.run"
        assert all(c["encoding_id"] in observed.encodings for c in span["contributions"])
        assert observed.owner._bindings == []
        stats = observed.settled()
        assert stats["deferred_unregistrations"] == 0, stats
    finally:
        resume.set()
        if worker.ident:
            worker.join(5)


def test_stop_then_a_nested_current_update_writes_no_ended_span_and_warns_nothing(
    app, native, caplog
):
    exec(
        compile("def mark(value):\n    return value\n", "/app/annotation.py", "exec"),
        app.__dict__,
    )
    observed = native()
    annotated, stopped = Event(), Event()

    def body():
        app.mark("annotated")
        annotated.set()
        assert stopped.wait(5)
        # The span ended at the stop: this update finds no open Observation span.
        app.mark("late")

    worker = Thread(target=lambda: app.run(1, body))
    try:
        work, _ = observed.install(
            source(app),
            {
                "target": {"module": app.__name__, "symbol": "mark"},
                "at": {"event": "return"},
                "capture": {"name": {"read": "result", "type": "string"}},
                "emit": {
                    "span_update": {
                        "target": "current",
                        "name": {"field": "name"},
                        "attributes": {"annotation": {"field": "name"}},
                    }
                },
            },
        )
        worker.start()
        assert annotated.wait(5)
        assert observed.stop(work) == 1
        stopped.set()
        worker.join(5)
        assert not worker.is_alive()
        [span] = observed.spans(1)
        assert span["completion"] == "stopped"
        assert span["name"] == "annotated" and span["attributes"]["annotation"] == "annotated"
        assert len(span["contributions"]) == 2
        assert observed.settled()["span_refused_no_open_span"] == 1
        assert not warnings(caplog)
    finally:
        stopped.set()
        if worker.ident:
            worker.join(5)


def test_a_current_update_never_writes_a_customer_span(app, pipeline, native, caplog, recwarn):
    observed = native()
    observed.install(
        {
            "target": {"module": app.__name__, "symbol": "run"},
            "at": {"event": "return"},
            "capture": {"name": {"read": "result", "type": "string"}},
            "emit": {
                "span_update": {
                    "target": "current",
                    "name": {"field": "name"},
                    "attributes": {"result": {"field": "name"}},
                    "status": {"code": "error", "description": "authored status"},
                    "links": [
                        {
                            "context": {
                                "trace_id": "1" * 32,
                                "span_id": "2" * 16,
                                "trace_flags": 1,
                                "remote": True,
                            }
                        }
                    ],
                }
            },
        }
    )
    with pipeline.traces.get_tracer("host").start_as_current_span("host") as host:
        for name in ("first", "second"):
            assert app.run(name) == name
            assert trace.get_current_span() is host and host.is_recording()
    [finished] = pipeline.spans.get_finished_spans()
    assert finished.name == "host" and not finished.attributes and not finished.links
    assert finished.status.status_code.name == "UNSET"
    assert not observed.spans(1, timeout=0.5)
    assert observed.settled()["span_refused_no_open_span"] == 2
    assert not warnings(caplog)
    assert not [w for w in recwarn if "add_link" in str(w.message)]
