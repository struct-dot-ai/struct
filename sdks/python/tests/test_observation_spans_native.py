"""Native Observation spans end to end:
public init -> snapshot ``encodings`` by output -> the span starts, gathers its contributions and
ends natively -> its record goes through the compact ring and Rust delivery -> read back here with
the shared codec (``decode_observation_spans``). No Observation span is an OpenTelemetry span any
more, and none reaches a tracer provider.
"""

import gzip
import hashlib
import json
import sys
import time
import types

import pytest
from opentelemetry import trace
from struct_sdk_native import sil

from struct_sdk._observations.native_events import otel_span_current
from struct_sdk._observations.native_events import SIGNAL_OBSERVATION_BATCHES
from struct_sdk._observations.runtime import _span_reset

from .test_observation_compact_events import start as start  # noqa: F401 - fixture

from struct_sdk_native import _native  # noqa: E402 - the compact tests skip without the module


@pytest.fixture
def work():
    mod = types.ModuleType("_observation_span_app")
    exec(
        compile(
            """
def run(value, body=None):
    if body is not None:
        body()
    return value

def inner(value):
    return value

def echo(value, text):
    return value

def items(value):
    for index in range(value):
        yield inner(index)

async def stream(value):
    import asyncio
    for index in range(value):
        await asyncio.sleep(0)
        yield inner(index)
""",
            "/app/observation_spans.py",
            "exec",
        ),
        mod.__dict__,
    )
    sys.modules[mod.__name__] = mod
    yield mod
    del sys.modules[mod.__name__]


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def compiled(definition):
    return json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)


def _node(definition, path):
    node = definition
    for part in path.strip("/").split("/"):
        node = node[int(part)] if isinstance(node, list) else node[part]
    return node


def _capture_types(definition, path):
    """The capture declared where an output at ``path`` reads: a rule's, a pair's start, or a
    point's own."""
    prefix = path.split("/emit/")[0]
    parent = _node(definition, prefix) if prefix else definition
    capture = parent.get("capture") or parent.get("start", {}).get("capture", {})
    return {name: spec["type"] for name, spec in capture.items()}


def span_items(artifact):
    """The server's provisional span encodings, one per ``span`` and ``span_update`` output (the
    shape agreed with the codec's owners): fields are captured attributes (and an update's captured
    name), statics the literal ones."""
    definition = artifact["definition"]
    items = []
    for output in artifact["outputs"]:
        path = output["action_path"]
        creates = path.endswith("/emit/span")
        if not creates and not path.endswith("/emit/span_update"):
            continue
        node = _node(definition, path)
        types_ = _capture_types(definition, path)
        fields, static = [], []
        name = {"literal": node["name"]} if isinstance(node.get("name"), str) else None
        if not creates and isinstance(node.get("name"), dict):
            fields.append({"name": "struct.span.name", "type": "string"})
            name = {"field": "struct.span.name"}
        for key, operand in node.get("attributes", {}).items():
            if isinstance(operand, dict):
                fields.append({"name": key, "type": types_[operand["field"]]})
            else:
                kind = {bool: "bool", int: "int", float: "float", str: "string"}[type(operand)]
                static.append({"name": key, "type": kind, "value": operand})
        encoding = {
            "version": 1, "kind": "span", "definition_id": artifact["definition_id"],
            "output_id": output["output_id"], "span_kind": node["kind"] if creates else None,
            "span_name": name, "fields": fields, "static": static,
        }
        items.append({"output": output["output_id"], "id": hashlib.sha256(canonical(encoding).encode()).hexdigest(), "definition": encoding})
    return items


def span_on(work, symbol, *, name="work.run", attributes=None, parent="current", rules=()):
    definition = {
        "target": {"module": work.__name__, "symbol": symbol},
        "start": {"at": {"event": "enter"}, "capture": {"value": {"read": "args['value']", "type": "int"}}},
        "end": {"events": ["return", "unwind"]},
        "emit": {"span": {"name": name, "kind": "internal", "parent": parent,
                          "attributes": attributes if attributes is not None else {"value": {"field": "value"}}}},
    }
    if rules:
        definition["on"] = list(rules)
    return compiled(definition)


def spans(session, *, count=1, timeout=10.0):
    """Every span record delivered so far, decoded with the codec, once at least ``count`` arrived."""
    until = time.monotonic() + timeout
    while True:
        session.flush()
        found = []
        for signal, body in list(session.sent):
            if signal == SIGNAL_OBSERVATION_BATCHES:
                found.extend(_native.decode_observation_spans(gzip.decompress(body)))
        if len(found) >= count or time.monotonic() >= until:
            return found
        time.sleep(0.05)


def install(session, artifacts):
    """Each artifact is its own Observation, so every one of them runs."""
    session.install(artifacts, encodings={a["definition_id"]: span_items(a) for a in artifacts}, separate=True)


def test_a_paired_span_is_captured_natively_with_its_contributions(start, work):
    session = start()
    update = {"at": {"event": "return"}, "capture": {"result": {"read": "result", "type": "int"}},
              "emit": {"span_update": {"target": "observation", "attributes": {"result": {"field": "result"}},
                                       "status": {"code": "ok"}}}}
    artifact = span_on(work, "run", rules=[update])
    install(session, [artifact])
    assert session.stats()["output_binding_aliases"] == 1
    assert work.run(7) == 7
    [span] = spans(session)
    assert span["parent_span_id"] is None and int(span["trace_id"], 16) and int(span["span_id"], 16)
    assert span["completion"] == "ended" and span["status_code"] == 1
    assert span["flags"] & 1, "always sampled"
    assert [c["fields"] for c in span["contributions"]] == [[7], [7]]
    assert [c["completion"] for c in span["contributions"]] == ["ended", "ended"]
    assert {c["code_function"] for c in span["contributions"]} == {work.__name__ + ".run"}
    assert {c["observation"] for c in span["contributions"]} == {"work-" + artifact["definition_id"]}
    assert {c["revision"] for c in span["contributions"]} == {1}
    # Nothing reached a tracer provider.
    assert "traces" not in session.routes()
    stats = session.stats()
    assert stats["spans_started"] == 1 and stats["spans_written"] == 1 and stats["spans_open"] == 0


def test_a_pair_whose_outputs_are_all_native_never_calls_the_python_consumer(start, work, monkeypatch):
    from .test_observation_events_native import counting_consumer

    calls = counting_consumer(monkeypatch)
    session = start()
    update = {"at": {"event": "return"}, "capture": {"result": {"read": "result", "type": "int"}},
              "emit": {"span_update": {"target": "observation", "attributes": {"result": {"field": "result"}}}}}
    native = span_on(work, "run", rules=[update])
    # The same pair with an event output too: with its event encoding beside its span ones, its
    # event is native as well, so it makes no consumer call either (the last Python outputs,
    # natively). Without one, native refuses the binding's event layouts.
    from .test_observation_events_native import install as install_with_events

    event = {"at": {"event": "return"}, "emit": {"event": {"name": "work.done", "severity": "info", "attributes": {}}}}
    mixed = span_on(work, "inner", name="inner", rules=[event])
    install_with_events(session, [native, mixed])
    for value in range(3):
        work.run(value)
    work.inner(1)
    found = spans(session, count=4)
    assert len(found) == 4
    assert not [c for c in calls if c[0] == native["definition_id"]], calls
    assert not [c for c in calls if c[0] == mixed["definition_id"]], calls


def test_an_update_inside_another_instances_span_is_refused_no_open_span(start, work):
    """Two SDK instances: B's `target: current` update fires inside A's open span. An instance
    writes only its own spans (decided 2026-11-18, "accept refusal"), so B refuses it and counts
    `no_open_span`, and A's span carries only its own contribution."""
    first, second = start(), start()
    install(first, [span_on(work, "run")])
    update = compiled({
        "target": {"module": work.__name__, "symbol": "inner"},
        "at": {"event": "enter"},
        "capture": {"value": {"read": "args['value']", "type": "int"}},
        "emit": {"span_update": {"target": "current", "attributes": {"inner": {"field": "value"}}}},
    })
    install(second, [update])
    before = second.stats()["span_refused_no_open_span"]
    assert work.run(1, lambda: work.inner(9)) == 1
    [span] = spans(first)
    assert [c["fields"] for c in span["contributions"]] == [[1]]
    assert second.stats()["span_refused_no_open_span"] == before + 1


def test_an_update_under_another_instances_inner_span_skips_its_own_outer_span(start, work):
    """A's span is open outside B's (a generator's, current while it runs). A's `target: current`
    update fired inside B's span is refused `no_open_span`: the current span isn't A's, and A's own
    outer span is not searched for."""
    first, second = start(), start()
    update = compiled({
        "target": {"module": work.__name__, "symbol": "inner"},
        "at": {"event": "enter"},
        "capture": {"value": {"read": "args['value']", "type": "int"}},
        "emit": {"span_update": {"target": "current", "attributes": {"inner": {"field": "value"}}}},
    })
    install(first, [span_on(work, "run"), update])
    install(second, [span_on(work, "items", name="work.items")])
    before = first.stats()["span_refused_no_open_span"]
    assert work.run(1, lambda: list(work.items(1))) == 1
    [outer] = spans(first)
    assert [c["fields"] for c in outer["contributions"]] == [[1]]
    assert first.stats()["span_refused_no_open_span"] == before + 1


def test_a_slow_parent_read_never_moves_the_exported_end_past_the_return(start, work):
    """The customer parent's read at a span's start can take time (a wrapper span's own
    `get_span_context()`); the span's wall-clock start is taken for the same instant as its
    monotonic start, so start plus duration is never after the function returned."""
    from opentelemetry import context, trace
    from opentelemetry.trace import NonRecordingSpan, SpanContext, TraceFlags

    class Slow:
        def __init__(self, wrapped):
            self.__wrapped__ = wrapped

        @property
        def __class__(self):
            return type(self.__wrapped__)

        def get_span_context(self):
            time.sleep(0.2)
            return self.__wrapped__.get_span_context()

    session = start()
    install(session, [span_on(work, "run")])
    token = context.attach(trace.set_span_in_context(Slow(NonRecordingSpan(SpanContext(0x1234, 0x56, False, TraceFlags(1))))))
    try:
        assert work.run(3) == 3
        returned = time.time_ns()
    finally:
        context.detach(token)
    [span] = spans(session)
    assert span["duration_ns"] >= 150_000_000  # The read is inside the span.
    assert span["start_unix_nano"] + span["duration_ns"] <= returned + 5_000_000


def test_a_child_observation_span_stays_in_its_parents_trace(start, work):
    session = start()
    install(session, [span_on(work, "run", name="outer"), span_on(work, "inner", name="inner")])
    work.run(1, lambda: work.inner(2))
    found = spans(session, count=2)
    by_value = {s["contributions"][0]["fields"][0]: s for s in found}
    outer, inner = by_value[1], by_value[2]
    assert inner["trace_id"] == outer["trace_id"]
    assert inner["parent_span_id"] == outer["span_id"]


def test_an_ended_span_is_never_a_parent(start, work):
    session = start()
    install(session, [span_on(work, "inner", name="inner")])
    work.inner(1)
    work.inner(2)
    first, second = spans(session, count=2)
    assert first["parent_span_id"] is None and second["parent_span_id"] is None
    assert first["trace_id"] != second["trace_id"]


def test_a_generator_gives_the_span_back_at_each_item_yield(start, work):
    session = start()
    # The generator's span carries no attribute, so its creator contribution has no fields.
    install(session, [span_on(work, "items", name="items", attributes={}), span_on(work, "inner", name="inner")])
    produced = work.items(2)
    next(produced)
    # The consumer runs between items: a span started here has no Observation span open.
    work.inner(10)
    # Run to the end (CPython 3.12.3 and 3.12.4 report no exit for a generator closed while
    # suspended; its span then ends at the next sweep).
    assert list(produced) == [1]
    found = spans(session, count=4)
    [items] = [s for s in found if s["contributions"][0]["fields"] == []]
    children = [s for s in found if s["contributions"][0]["fields"] in ([0], [1])]
    consumer = [s for s in found if s["contributions"][0]["fields"] == [10]]
    assert {c["parent_span_id"] for c in children} == {items["span_id"]}
    assert consumer and consumer[0]["parent_span_id"] is None


def test_an_async_generator_keeps_its_span_across_awaits_and_gives_it_back_at_item_yields(start, work):
    import asyncio

    session = start()
    install(session, [span_on(work, "stream", name="stream", attributes={}), span_on(work, "inner", name="inner")])

    async def consume():
        async for _ in work.stream(2):
            # The consumer runs between items: a span started here has no Observation span open.
            work.inner(10)

    asyncio.run(consume())
    found = spans(session, count=5)
    [stream] = [s for s in found if s["contributions"][0]["fields"] == []]
    # Each child started after an await inside the generator: the await switched nothing.
    children = [s for s in found if s["contributions"][0]["fields"] in ([0], [1])]
    consumer = [s for s in found if s["contributions"][0]["fields"] == [10]]
    assert len(children) == 2 and {c["parent_span_id"] for c in children} == {stream["span_id"]}
    assert len(consumer) == 2 and all(c["parent_span_id"] is None for c in consumer)


def test_an_explicit_root_parent_starts_a_new_trace_inside_an_open_span(start, work):
    session = start()
    install(session, [span_on(work, "run", name="outer"), span_on(work, "inner", name="inner", parent="root")])
    work.run(1, lambda: work.inner(2))
    by_value = {s["contributions"][0]["fields"][0]: s for s in spans(session, count=2)}
    assert by_value[2]["parent_span_id"] is None
    assert by_value[2]["trace_id"] != by_value[1]["trace_id"]


def test_a_customer_span_parents_an_observation_span_and_is_never_its_child(start, work):
    session = start()
    install(session, [span_on(work, "run")])
    customer = trace.NonRecordingSpan(trace.SpanContext(0x1234, 0x56, False, trace.TraceFlags(1)))
    with trace.use_span(customer):
        work.run(3)
        # Our span never entered OpenTelemetry's context (Struct is not the only tracer here).
        assert trace.get_current_span() is customer
    [span] = spans(session)
    assert span["trace_id"] == "%032x" % 0x1234
    assert span["parent_span_id"] == "%016x" % 0x56


def test_set_current_when_struct_is_the_only_tracer(start, work):
    found = otel_span_current()
    assert found is not None, "the startup check holds for the pinned OpenTelemetry"
    session = start()
    assert session.native.set_span_current(*found)
    seen = []
    install(session, [span_on(work, "run")])
    work.run(5, lambda: seen.append(trace.get_current_span().get_span_context()))
    [span] = spans(session)
    assert seen and "%016x" % seen[0].span_id == span["span_id"]
    assert "%032x" % seen[0].trace_id == span["trace_id"]
    assert seen[0].trace_flags.sampled
    # Reset on exit: nothing of ours is current afterwards.
    assert not trace.get_current_span().get_span_context().is_valid


def test_set_current_carries_the_parents_trace_state_into_opentelemetry(start, work):
    found = otel_span_current()
    assert found is not None
    session = start()
    assert session.native.set_span_current(*found)
    assert session.owner._native_events.arm_context()
    seen = []
    install(session, [span_on(work, "run")])
    state = trace.TraceState([("vendor", "value")])
    customer = trace.NonRecordingSpan(trace.SpanContext(0x1234, 0x56, False, trace.TraceFlags(1), state))
    with trace.use_span(customer):
        work.run(5, lambda: seen.append(trace.get_current_span().get_span_context()))
    [span] = spans(session)
    # Instrumentation inside the Observation span sees its IDs and its parent's trace state.
    assert "%016x" % seen[0].span_id == span["span_id"]
    assert seen[0].trace_state.to_header() == "vendor=value" == span["trace_state"]


def test_set_current_refuses_a_variable_that_is_not_a_context_var(start):
    session = start()
    assert not session.native.set_span_current(object(), lambda t, s, state: None)


def test_the_fork_restore_leaves_a_host_span_with_our_span_id_in_another_trace():
    """In a forked child, our span is taken out of OpenTelemetry's context only when both its trace
    and span IDs are current: a host span that shares the span ID in another trace stays."""
    import contextvars

    from opentelemetry import context
    from opentelemetry.trace import NonRecordingSpan, SpanContext, TraceFlags

    from struct_sdk._observations.native_events import otel_span_current

    _, _, restore = otel_span_current()
    host = NonRecordingSpan(SpanContext(0x2222, 0x1234, False, TraceFlags(1)))
    token = context.attach(trace.set_span_in_context(host))
    try:
        assert restore(contextvars.Token.MISSING, 0x1111, 0x1234) is None
        restored = restore(contextvars.Token.MISSING, 0x2222, 0x1234)
        assert restored is not None
        assert not trace.get_current_span(restored).get_span_context().is_valid
    finally:
        context.detach(token)


def test_shutdown_ends_open_spans_shutdown(start, work):
    import threading

    session = start()
    install(session, [span_on(work, "run")])
    entered, release = threading.Event(), threading.Event()
    thread = threading.Thread(target=lambda: work.run(4, lambda: (entered.set(), release.wait(10))))
    thread.start()
    assert entered.wait(10)
    assert session.native.end_spans() == 1
    release.set()
    thread.join(10)
    [span] = spans(session)
    assert span["completion"] == "shutdown"


def test_a_customer_parents_trace_state_is_carried(start, work):
    session = start()
    # The controller proves the native trace-context read; its loop is off in these tests.
    assert session.owner._native_events.arm_context()
    install(session, [span_on(work, "run")])
    state = trace.TraceState([("vendor", "value")])
    customer = trace.NonRecordingSpan(trace.SpanContext(0x1234, 0x56, False, trace.TraceFlags(1), state))
    with trace.use_span(customer):
        work.run(3)
    [span] = spans(session)
    assert span["parent_span_id"] == "%016x" % 0x56
    # Read natively under the context proof.
    assert span["trace_state"] == "vendor=value"


def test_an_oversized_parent_trace_state_is_left_empty_and_never_rendered_whole(start, work):
    session = start()
    assert session.owner._native_events.arm_context()
    install(session, [span_on(work, "run")])
    state = trace.TraceState([("vendor", "value")])
    # An exact TraceState whose value is far past the span's 512-byte bound.
    state._dict["vendor"] = "\u00e9" * 1_000_000
    customer = trace.NonRecordingSpan(trace.SpanContext(0x1234, 0x56, False, trace.TraceFlags(1), state))
    with trace.use_span(customer):
        work.run(3)
    [span] = spans(session)
    assert span["parent_span_id"] == "%016x" % 0x56
    assert span["trace_state"] == ""


def test_a_remote_customer_parent_keeps_its_remote_flag(start, work):
    session = start()
    assert session.owner._native_events.arm_context()
    install(session, [span_on(work, "run")])
    remote = trace.NonRecordingSpan(trace.SpanContext(0x1234, 0x56, True, trace.TraceFlags(1)))
    with trace.use_span(remote):
        work.run(3)
    local = trace.NonRecordingSpan(trace.SpanContext(0x1234, 0x57, False, trace.TraceFlags(1)))
    with trace.use_span(local):
        work.run(4)
    by_value = {s["contributions"][0]["fields"][0]: s for s in spans(session, count=2)}
    # OTLP's bits: 0x100 the remote state is known, 0x200 the parent is remote.
    assert by_value[3]["flags"] & 0x300 == 0x300
    assert by_value[4]["flags"] & 0x300 == 0x100


def test_a_redacted_attribute_is_sent_redacted_with_no_value(start, work):
    session = start(redact_attributes=["secret*"])
    install(session, [span_on(work, "run", attributes={"secret.value": {"field": "value"}})])
    work.run(9)
    [span] = spans(session)
    assert span["contributions"][0]["fields"] == [{"state": "redacted"}]


def test_a_forked_child_drops_spans_of_threads_it_does_not_have(start, work):
    """A span open on a worker thread when another thread forks can never be current in the child
    (that thread is gone): the child's fork release drops it with no reset, so the inherited
    hooks' cleanup completes instead of waiting for a return that never comes."""
    import json
    import os
    import select
    import signal
    import threading

    session = start()
    install(session, [span_on(work, "run")])
    entered, release = threading.Event(), threading.Event()
    worker = threading.Thread(target=lambda: work.run(1, lambda: (entered.set(), release.wait(10))))
    worker.start()
    try:
        assert entered.wait(10)
        assert session.stats()["spans_open"] == 1
        read_fd, write_fd = os.pipe()
        pid = os.fork()
        if pid == 0:
            result = {}
            try:
                os.close(read_fd)
                result["done"] = _span_reset(session.owner._native_events)(threading.get_ident())
            except BaseException as error:  # the child reports, never raises
                result["error"] = repr(error)
            os.write(write_fd, json.dumps(result).encode())
            os._exit(0)
        os.close(write_fd)
        status = None
        try:
            # A child stuck in its cleanup is killed at the deadline instead of hanging the run.
            ready = select.select([read_fd], [], [], 10)[0]
            if not ready:
                os.kill(pid, signal.SIGKILL)
            assert ready, "forked child missed its deadline and was killed"
            assert json.loads(os.read(read_fd, 4096)) == {"done": True}
        finally:
            os.close(read_fd)
            # Reaped whatever happened above, so a failed run leaves no child behind.
            _, status = os.waitpid(pid, 0)
        assert status == 0
    finally:
        release.set()
        worker.join(10)


def test_a_long_captured_string_on_a_span_is_sent_limit_exceeded_for_now(start, work):
    """The encoder sends a long string's kept start marked `truncated`; until the
    codec's span definition carries that state, it arrives as `limit_exceeded`, and the rest of
    the span is sent."""
    session = start()
    definition = compiled({
        "target": {"module": work.__name__, "symbol": "echo"},
        "start": {"at": {"event": "enter"}, "capture": {
            "value": {"read": "args['value']", "type": "int"},
            "text": {"read": "args['text']", "type": "string"},
        }},
        "end": {"events": ["return", "unwind"]},
        "emit": {"span": {"name": "work.echo", "kind": "internal", "parent": "current",
                          "attributes": {"value": {"field": "value"}, "text": {"field": "text"}}}},
    })
    install(session, [definition])
    assert work.echo(7, "x" * 5000) == 7
    [span] = spans(session)
    assert span["completion"] == "ended"
    fields = span["contributions"][0]["fields"]
    assert 7 in fields and {"state": "limit_exceeded"} in fields


@pytest.mark.parametrize("resource", ["plain", "large"])
def test_a_span_whose_entries_would_pass_a_batchs_bytes_refuses_only_the_updates_past_them(
    start, monkeypatch, resource
):
    """Each update output names its own entry in the span's batch, with its code location. With
    roughly 8 KiB of location per entry, 130 updates would pass one batch's 1 MiB: the updates
    past it are refused `record_too_large`, and the span still arrives with the rest, delivered by
    a real receiver. A large resource (about 100 KB of header) leaves room for fewer."""
    if resource == "large":
        monkeypatch.setenv(
            "OTEL_RESOURCE_ATTRIBUTES",
            ",".join(f"big.{index}={'r' * 4000}" for index in range(25)),
        )
    count, long = 130, "x" * 3900
    module = types.ModuleType("_observation_span_budget")
    source = "def run(value, body=None):\n    body()\n    return value\n"
    source += "".join(f"def f{index}_{long}(value):\n    return value\n" for index in range(count))
    exec(compile(source, "/app/" + "p" * 3990 + ".py", "exec"), module.__dict__)
    sys.modules[module.__name__] = module
    try:
        session = start()
        creator = span_on(module, "run")
        updates = [
            compiled({
                "target": {"module": module.__name__, "symbol": f"f{index}_{long}"},
                "at": {"event": "enter"},
                "emit": {"span_update": {"target": "current", "attributes": {"step": index}}},
            })
            for index in range(count)
        ]
        install(session, [creator, *updates])
        functions = [getattr(module, f"f{index}_{long}") for index in range(count)]
        assert module.run(1, lambda: [function(index) for index, function in enumerate(functions)]) == 1
        [span] = spans(session)
        assert span["completion"] == "ended"
        kept = len(span["contributions"]) - 1
        refused = session.stats()["span_refused_record_too_large"]
        assert kept + refused == count
        assert (100 < kept < count) if resource == "plain" else (60 < kept < 110)
    finally:
        del sys.modules[module.__name__]


@pytest.mark.parametrize("position", ["parent", "link"])
def test_span_context_ids_require_hex_digits(start, work, position):
    session = start()
    context = {
        "trace_id": {"field": "trace_id"},
        "span_id": {"field": "span_id"},
        "trace_flags": 1,
        "remote": False,
    }
    output = {"name": "work.context", "kind": "internal", "parent": "root"}
    if position == "parent":
        output["parent"] = {"context": context}
    else:
        output["links"] = [{"context": context}]
    artifact = compiled({
        "target": {"module": work.__name__, "symbol": "echo"},
        "start": {"at": {"event": "enter"}, "capture": {
            "trace_id": {"read": "args['value']", "type": "string"},
            "span_id": {"read": "args['text']", "type": "string"},
        }},
        "end": {"events": ["return", "unwind"]},
        "emit": {"span": output},
    })
    install(session, [artifact])

    trace_id, span_id = "0" * 30 + "AB", "0" * 14 + "CD"
    for trace_text, span_text in (
        (trace_id, span_id),
        ("+" + trace_id[1:], span_id),
        (trace_id, "+" + span_id[1:]),
    ):
        assert work.echo(trace_text, span_text) == trace_text

    assert session.stats()[f"span_refused_invalid_{position}"] == 2
    if position == "parent":
        [span] = spans(session)
        assert (span["trace_id"], span["parent_span_id"]) == (trace_id.lower(), span_id.lower())
    else:
        valid, *refused = spans(session, count=3)
        [link] = valid["links"]
        assert (link["trace_id"], link["span_id"]) == (trace_id.lower(), span_id.lower())
        assert len(refused) == 2 and all(not span["links"] for span in refused)


def test_span_availability_remains_until_the_unavailable_membership_is_withdrawn(start, work):
    session = start()
    available = span_on(work, "run")
    unavailable = span_on(work, "inner")
    encodings = {available["definition_id"]: span_items(available)}
    artifacts = [available, unavailable]
    memberships = [
        {"definitionId": artifact["definition_id"], "token": "member-" + artifact["definition_id"],
         "owner": owner, "retirementGeneration": 0}
        for artifact, owner in zip(
            artifacts,
            [{"kind": "baseline"}, {"kind": "overlay", "overlayId": "temporary"}],
            strict=True,
        )
    ]
    overlays = [{"kind": "overlay", "overlayId": "temporary", "revision": 1,
                 "expiresAt": "2099-01-01T00:00:00Z", "expiryGeneration": 1}]
    key = "spans:work"

    session.install(artifacts, encodings=encodings, memberships=memberships, overlays=overlays)
    assert session.stats()["output_binding_aliases"] == 2
    assert set(session.owner._span_members["work"].values()) == {True, False}
    assert session.owner.health._entries[key].condition.code == "spans_unavailable"
    assert work.run(7) == 7
    assert len(spans(session)) == 1

    session.install(artifacts, encodings=encodings, memberships=memberships, overlays=overlays, revision=2)
    assert not session.owner.health._entries[key].condition.cleared
    session.install([available], encodings=encodings, revision=3)
    assert list(session.owner._span_members["work"].values()) == [True]
    recovered = session.owner.health._entries.get(key)
    assert recovered is None or recovered.condition.cleared
