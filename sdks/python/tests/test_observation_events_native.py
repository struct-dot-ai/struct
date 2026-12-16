"""Native event outputs.
A paired definition's event rules (start, `on` points and end) and
point definitions with more than one output write their events natively, each output under its
own encoding, through the compact ring and Rust delivery. Native registration requires a usable
encoding for each event output.
"""

import hashlib

import pytest

from struct_sdk._observations.native_events import SIGNAL_LOGS, SIGNAL_OBSERVATION_BATCHES

from .test_observation_compact_events import _conditions
from .test_observation_compact_events import start as start  # noqa: F401 - fixture
from .test_observation_spans_native import (
    _capture_types,
    _node,
    canonical,
    compiled,
    span_items,
    spans,
    work as work,  # noqa: F401 - fixture
)


def event_items(artifact):
    """The server's encodings for every event output of an artifact, as for a single event: its
    captured attributes are fields, its literal ones statics."""
    definition = artifact["definition"]
    items = []
    for output in artifact["outputs"]:
        path = output["action_path"]
        if not path.endswith("/emit/event"):
            continue
        node = _node(definition, path)
        types_ = _capture_types(definition, path)
        fields, static = [], []
        for key, operand in node.get("attributes", {}).items():
            if isinstance(operand, dict):
                fields.append({"name": key, "type": types_[operand["field"]]})
            else:
                kind = {bool: "bool", int: "int", float: "float", str: "string"}[type(operand)]
                static.append({"name": key, "type": kind, "value": operand})
        encoding = {
            "version": 1, "kind": "event", "definition_id": artifact["definition_id"],
            "output_id": output["output_id"], "event_name": node["name"],
            "severity": node.get("severity", "info").upper(), "fields": fields, "static": static,
        }
        items.append({"output": output["output_id"], "id": hashlib.sha256(canonical(encoding).encode()).hexdigest(),
                      "definition": encoding})
    return items


def install(session, artifacts, *, events=True, extra=(), **changes):
    """Each artifact its own Observation, with its span encodings and (``events``) its event ones,
    then any ``extra`` items as given."""
    encodings = {}
    for artifact in artifacts:
        items = span_items(artifact) + (event_items(artifact) if events else []) + list(extra)
        encodings[artifact["definition_id"]] = items
        for item in items:
            if isinstance(item.get("definition"), dict) and item["definition"].get("kind") == "event":
                session.known[item["id"]] = canonical(item["definition"]).encode()
    session.install(artifacts, encodings=encodings, separate=True, **changes)


def counting_consumer(monkeypatch):
    """The lifecycle records that reach Python, by definition and completion: none should, for an
    Observation whose outputs native all took. Python emits nothing for any of them."""
    from struct_sdk._observations import runtime

    calls = []
    original = runtime._no_python_output

    def counted(record):
        calls.append((record.definition_id, record.completion))
        return original(record)

    monkeypatch.setattr(runtime, "_no_python_output", counted)
    return calls


def events(session, count, timeout=10.0):
    """The Observation events delivered so far, once at least ``count`` arrived, by name."""
    import time

    until = time.monotonic() + timeout
    while True:
        session.flush()
        found = [record for _, record in session.records() if record["name"].startswith("work.")]
        if len(found) >= count or time.monotonic() >= until:
            return found
        time.sleep(0.05)


def paired(work, *, rules):
    return compiled({
        "target": {"module": work.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}, "capture": {"value": {"read": "args['value']", "type": "int"}}},
        "end": {"events": ["return", "unwind"]},
        # A pair's own outputs run at its start: its span, and here an event beside it.
        "emit": {"span": {"name": "work.run", "kind": "internal", "parent": "current",
                          "attributes": {"value": {"field": "value"}}},
                 "event": {"name": "work.started", "attributes": {"value": {"field": "value"}}}},
        "on": rules,
    })


ENDED = {"at": {"event": "return"}, "capture": {"result": {"read": "result", "type": "int"}},
         "emit": {"event": {"name": "work.ended", "severity": "warn", "attributes": {"result": {"field": "result"}}}}}


def test_a_paired_definitions_events_are_native_and_inside_its_span(start, work, monkeypatch):
    calls = counting_consumer(monkeypatch)
    session = start()
    artifact = paired(work, rules=[ENDED])
    install(session, [artifact])
    assert work.run(4) == 4
    [span] = spans(session)
    found = {record["name"]: record for record in events(session, 2)}
    assert set(found) == {"work.started", "work.ended"}
    assert found["work.started"]["attributes"]["value"][1] == 4
    assert found["work.ended"]["attributes"]["result"][1] == 4
    assert found["work.ended"]["severity"][1] == "WARN"
    for record in found.values():
        # Both written as compact records, each enclosed by the definition's own span.
        assert record["attributes"]["struct.capture.enclosing_span_id"][1] in (span["span_id"], bytes.fromhex(span["span_id"]))
    assert all(signal == SIGNAL_OBSERVATION_BATCHES for signal, record in session.records() if record["name"].startswith("work."))
    assert not [c for c in calls if c[0] == artifact["definition_id"]], calls


def test_a_point_with_several_outputs_writes_its_event_natively(start, work, monkeypatch):
    calls = counting_consumer(monkeypatch)
    session = start()
    span = compiled({
        "target": {"module": work.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}, "capture": {}}, "end": {"events": ["return", "unwind"]},
        "emit": {"span": {"name": "work.run", "kind": "internal", "parent": "current"}},
    })
    point = compiled({
        "target": {"module": work.__name__, "symbol": "inner"},
        "at": {"event": "enter"},
        "capture": {"value": {"read": "args['value']", "type": "int"}},
        "emit": {"event": {"name": "work.inner", "attributes": {"value": {"field": "value"}}},
                 "span_update": {"target": "current", "attributes": {"inner": {"field": "value"}}}},
    })
    install(session, [span, point])
    assert work.run(1, lambda: work.inner(9)) == 1
    [record] = events(session, 1)
    assert record["name"] == "work.inner" and record["attributes"]["value"][1] == 9
    [observed] = spans(session)
    assert [c["fields"] for c in observed["contributions"]][1] == [9]
    assert not [c for c in calls if c[0] == point["definition_id"]], calls


def test_paired_events_without_encodings_are_refused_natively_and_not_captured(start, work, monkeypatch):
    """A paired definition with span encodings but none for its events: native refuses the
    binding's event layouts (there is no native OTLP tier any more), so none of its events is
    captured: every output is native, and there is no other path for them. Its span is still
    native, and its Observation reports why its events are missing."""
    calls = counting_consumer(monkeypatch)
    session = start()
    artifact = paired(work, rules=[ENDED])
    install(session, [artifact], events=False)
    assert session.stats()["compact_plans"] == 0
    assert work.run(5) == 5
    [span] = spans(session)
    assert [c["fields"] for c in span["contributions"]] == [[5]]
    assert events(session, 2, timeout=1.0) == []
    # Nothing reached a tracer or logger provider.
    assert "traces" not in session.routes() and SIGNAL_LOGS not in session.routes()
    stats = session.stats()
    assert stats["spans_started"] == 1 and stats["spans_written"] == 1 and stats["spans_open"] == 0
    # The pair's records reach Python, which has nothing to emit for them.
    assert sorted(c for c in calls if c[0] == artifact["definition_id"]) == [
        (artifact["definition_id"], "complete"),
        (artifact["definition_id"], "started"),
    ], calls
    session.owner.tick()
    session.flush()
    observation = "work-" + artifact["definition_id"]
    assert _conditions(session, "events:" + observation) == [("encoding_unavailable", "incompatible")]


def test_an_open_pair_keeps_its_event_layouts_across_a_configuration_change(start, work, monkeypatch):
    """The pair's start and end events are native even when its Observation is removed while it
    is open: its layouts stay until its last invocation under that binding ends."""
    calls = counting_consumer(monkeypatch)
    session = start()
    artifact = paired(work, rules=[ENDED])
    install(session, [artifact])
    assert work.run(3, lambda: install(session, [])) == 3
    found = {record["name"]: record for record in events(session, 2)}
    assert set(found) == {"work.started", "work.ended"}
    assert found["work.ended"]["attributes"]["result"][1] == 3
    assert all(signal == SIGNAL_OBSERVATION_BATCHES for signal, record in session.records() if record["name"].startswith("work."))
    assert not [c for c in calls if c[0] == artifact["definition_id"]], calls
    stats = session.stats()
    assert stats["open_invocation_keys"] == 0 and stats["deferred_unregistrations"] == 0, stats


@pytest.mark.parametrize("stop_kind", ["binding", "compact_delivery"])
def test_a_stop_while_the_context_is_read_fences_the_pairs_start_event(start, work, monkeypatch, stop_kind):
    """A wrapper's context read lets another thread stop the pair or disable compact delivery."""
    import threading
    from dataclasses import replace

    from opentelemetry import context, trace
    from opentelemetry.trace import NonRecordingSpan, SpanContext, TraceFlags

    calls = counting_consumer(monkeypatch)
    session = start()
    entered, release = threading.Event(), threading.Event()

    class Proxy:
        def __init__(self, wrapped):
            self.__wrapped__ = wrapped

        @property
        def __class__(self):
            return type(self.__wrapped__)

        def get_span_context(self):
            entered.set()
            assert release.wait(10)
            return self.__wrapped__.get_span_context()

    artifact = compiled({
        "target": {"module": work.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}, "capture": {"value": {"read": "args['value']", "type": "int"}}},
        "end": {"events": ["return", "unwind"]},
        "emit": {"event": {"name": "work.started", "attributes": {"value": {"field": "value"}}}},
    })
    install(session, [artifact])
    wrapped = NonRecordingSpan(SpanContext(0x1234, 0x56, False, TraceFlags(1)))

    def call():
        token = context.attach(trace.set_span_in_context(Proxy(wrapped)))
        try:
            work.run(6)
        finally:
            context.detach(token)

    worker = threading.Thread(target=call)
    worker.start()
    try:
        assert entered.wait(10)
        if stop_kind == "binding":
            install(session, [artifact], revision=2, enabled=False, serial=1)
        else:
            native_events = session.owner._native_events
            resolver = native_events._routing
            socks_route = replace(resolver.resolve(), proxy="socks5://127.0.0.1:1")
            monkeypatch.setattr(resolver, "resolve", lambda: socks_route)
            native_events._refresh_routing()
            assert native_events.native.compact_off_reason() == "disabled"
    finally:
        release.set()
        worker.join(10)
    assert not worker.is_alive()
    if stop_kind == "compact_delivery":
        assert session.stats()["compact_off"] == 1
    assert events(session, 1, timeout=1.0) == []
    assert not [c for c in calls if c[0] == artifact["definition_id"]], calls


def test_a_malformed_encoding_item_leaves_the_other_outputs_their_encodings(start, work, monkeypatch):
    calls = counting_consumer(monkeypatch)
    session = start()
    artifact = paired(work, rules=[ENDED])
    install(session, [artifact], extra=[{"output": [], "id": "x", "definition": {}}])
    assert work.run(2) == 2
    found = events(session, 2)
    assert {record["name"] for record in found} == {"work.started", "work.ended"}
    assert all(signal == SIGNAL_OBSERVATION_BATCHES for signal, record in session.records() if record["name"].startswith("work."))
    assert not [c for c in calls if c[0] == artifact["definition_id"]], calls


def test_events_of_one_capture_share_one_context_read_and_count_each(start, work):
    """Two `on` rules matching one return make one capture with two events: the trace context is
    read once (one call to a wrapper span's `get_span_context()`), and a failed read counts
    `context_unproven` for each event."""
    from opentelemetry import context, trace
    from opentelemetry.trace import NonRecordingSpan, SpanContext, TraceFlags

    reads = []

    class Failing:
        def __init__(self, wrapped):
            self.__wrapped__ = wrapped

        @property
        def __class__(self):
            return type(self.__wrapped__)

        def get_span_context(self):
            reads.append(1)
            raise RuntimeError("wrapper read failed")

    session = start()
    second = {"at": {"event": "return"}, "capture": {"result": {"read": "result", "type": "int"}},
              "emit": {"event": {"name": "work.ended.again", "attributes": {"result": {"field": "result"}}}}}
    artifact = compiled({
        "target": {"module": work.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}, "capture": {"value": {"read": "args['value']", "type": "int"}}},
        "end": {"events": ["return", "unwind"]},
        "emit": {"event": {"name": "work.started", "attributes": {"value": {"field": "value"}}}},
        "on": [ENDED, second],
    })
    install(session, [artifact])
    before = session.stats()["context_unproven"]
    wrapped = NonRecordingSpan(SpanContext(0x1234, 0x56, False, TraceFlags(1)))
    token = context.attach(trace.set_span_in_context(Failing(wrapped)))
    try:
        assert work.run(7) == 7
    finally:
        context.detach(token)
    found = events(session, 3)
    assert sorted(record["name"] for record in found) == ["work.ended", "work.ended.again", "work.started"]
    assert len(reads) == 2  # One read at the start, one for both events at the return.
    assert session.stats()["context_unproven"] - before == 3
