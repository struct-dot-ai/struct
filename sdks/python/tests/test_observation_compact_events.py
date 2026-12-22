"""Compact Observation batches: public init -> snapshot ``encoding`` -> native plan -> one delivery owner.

A definition record may carry an ``encoding`` block beside its artifact. An eligible event then
travels in a batch of the all-native delivery format on ``/v1/observations/batches``; everything else keeps the path
it had. Batches are decoded here with the shared codec, through the decoder the native module ships
(``decode_observation_batch``). The receiver in the lifecycle tests is a local stand-in for
ingest's route.
"""

import gzip
import hashlib
import contextlib
from dataclasses import replace
import json
import os
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from socketserver import TCPServer

import pytest
from opentelemetry import trace
from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest
from opentelemetry.sdk._logs import LogRecordProcessor
from opentelemetry.trace import NonRecordingSpan, SpanContext, TraceFlags
from opentelemetry.proto.collector.metrics.v1.metrics_service_pb2 import ExportMetricsServiceRequest
from struct_sdk_native import capability_report, sil

from struct_sdk import core
from struct_sdk._observations import native_events
from struct_sdk._observations.native_events import SIGNAL_LOGS, SIGNAL_OBSERVATION_BATCHES, NativeLimits
from struct_sdk._observations.poller import ObservationConfigClient
from struct_sdk._observations.runtime import ObservationRuntime
from struct_sdk._observations.self_metrics import _export_counts

from ._encodings import block_for, canonical, encoding_block, standalone
from .test_observation_config import build, serve, server as config_server
from .test_observation_outputs_native import app as app

if sys.version_info[:2] not in ((3, 12), (3, 13), (3, 14)) or not capability_report().available:
    if os.environ.get("STRUCT_OBSERVATIONS_REQUIRE_NATIVE"):
        raise RuntimeError("compact event tests require the compiled CPython 3.12, 3.13 or 3.14 runtime")
    pytest.skip("requires compiled runtime", allow_module_level=True)

from struct_sdk_native import _native  # noqa: E402 - only importable once the skip above has passed

from .test_observation_init_native import _wait_for_child, configuration  # noqa: E402

VECTORS = Path(__file__).parents[3] / "contracts/sil/encoding/v1"
INGEST_KEY = "rk-synthetic"


def decoder():
    """The codec's decoder, as the native module ships it for the benchmark harness."""
    return _native.decode_observation_batch


@pytest.mark.parametrize("name", ["event-one-int", "event-mixed-types", "event-static-unicode"])
def test_the_helper_derives_the_shared_vectors(name):
    vector = json.loads((VECTORS / f"{name}.json").read_text())
    assert standalone(vector["artifact"])
    block = encoding_block(vector["artifact"])
    assert block == {"id": vector["encoding_id"], "definition": vector["encoding"]}
    assert canonical(block["definition"]) == vector["canonical"]


def test_a_paired_definition_with_only_an_event_is_not_standalone(app):
    definition = {
        "target": {"module": app.__name__, "symbol": "run"},
        "start": {
            "at": {"event": "enter"},
            "capture": {"value": {"read": "args['value']", "type": "int"}},
        },
        "end": {"events": ["return", "unwind"]},
        "emit": {"event": {"name": "work.started", "attributes": {"value": {"field": "value"}}}},
    }
    artifact = json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)
    assert not standalone(artifact)


def point(app, attributes, capture, *, name="compact.point", severity=None):
    event = {"name": name, "attributes": attributes}
    if severity is not None:
        event["severity"] = severity
    definition = {
        "target": {"module": app.__name__, "symbol": "run"},
        "at": {"event": "return"},
        "capture": capture,
        "emit": {"event": event},
    }
    return json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)


def one_int(app, field="value", **kwargs):
    return point(app, {field: {"field": "value"}}, {"value": {"read": "result", "type": "int"}}, **kwargs)


def varint(raw, position):
    value = shift = 0
    while True:
        byte = raw[position]
        position += 1
        value |= (byte & 0x7F) << shift
        shift += 7
        if byte < 0x80:
            return value, position


def identity(body):
    """(stream ID, sequence, seed) of a compact batch body, read straight from the documented layout."""
    raw = gzip.decompress(body)
    assert raw[:4] == b"SOC2"
    sequence, position = varint(raw, 20)
    return raw[4:20], sequence, raw[position : position + 16]


def is_metric_batch(body):
    """Whether a batch holds metric points (the SDK's self-metrics, here) rather than events."""
    try:
        _native.decode_metric_batch(gzip.decompress(body), [])
    except ValueError:
        return False
    return True


def _plain(value):
    kind = value.WhichOneof("value")
    if kind == "array_value":
        return [_plain(item) for item in value.array_value.values]
    return (kind, getattr(value, kind)) if kind else None


def flat(request):
    """Each log record of an OTLP request as plain data, with its resource and scope."""
    for resource in request.resource_logs:
        for scope in resource.scope_logs:
            for record in scope.log_records:
                attributes = {item.key: _plain(item.value) for item in record.attributes}
                assert len(attributes) == len(record.attributes)
                yield dict(
                    # The native paths stamp one time for both; the Python path observes a little later.
                    one_time=record.time_unix_nano == record.observed_time_unix_nano > 0,
                    resource={item.key: _plain(item.value) for item in resource.resource.attributes},
                    schema_url=resource.schema_url,
                    scope=scope.scope.name,
                    name=record.event_name,
                    severity=(record.severity_number, record.severity_text),
                    trace=(bytes(record.trace_id), bytes(record.span_id), record.flags),
                    attributes=attributes,
                    # The Python path writes an empty body message and the native paths none:
                    # both mean "no body", and are the same here.
                    body=_plain(record.body),
                    dropped=record.dropped_attributes_count,
                )


class _LoopbackHTTPServer(ThreadingHTTPServer):
    """Bind a numeric loopback address without a reverse DNS query."""

    def server_bind(self) -> None:
        TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]


class Collector:
    """A local receiver that accepts every batch and keeps it, by route, in arrival order: Rust's
    senders deliver the native queue's compact batches to it over HTTP, and Python's workers
    anything they send."""

    ROUTES = {"/v1/logs": SIGNAL_LOGS, "/v1/traces": "traces", "/v1/observations/batches": SIGNAL_OBSERVATION_BATCHES}

    def __init__(self):
        self.sent = []
        collector = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                collector.sent.append((Collector.ROUTES.get(self.path, self.path), body))
                self.send_response(200)
                self.send_header("Content-Length", "0")
                self.end_headers()

        self.http = _LoopbackHTTPServer(("127.0.0.1", 0), Handler)
        self.http.daemon_threads = True
        self.endpoint = "http://127.0.0.1:%d" % self.http.server_address[1]
        threading.Thread(target=self.http.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True).start()

    def close(self):
        self.http.shutdown()
        self.http.server_close()


# How the native queue counts a record it refused at admission, or lost before export.
ADMISSION_CAUSES = frozenset({
    "queue_full", "queue_bytes_full", "snapshot_failed", "after_shutdown", "oversized",
    "queue_unprovisioned", "record_too_large", "queue_reentrant", "compact_off",
})


def outcomes(native):
    """Every record's one outcome, from the native queue's counts and Rust delivery's: refused at
    admission, lost before export, or delivery's answer."""
    stats = native.stats()
    found = {}
    for cause in ADMISSION_CAUSES | {"shutdown_abandoned", "encode_failed"}:
        if count := stats.get(cause, 0):
            found[cause] = found.get(cause, 0) + count
    if count := stats.get("abandoned_leases", 0):
        found["internal_error"] = found.get("internal_error", 0) + count
    for (outcome, _), count in native.delivery_stats().get("outcomes", {}).items():
        found[outcome] = found.get(outcome, 0) + count
    return found


def health_outcomes(native):
    """Each health record's outcome from the health lane, which delivers apart from the event ring."""
    found = {}
    for (outcome, _), count in native.delivery_stats().get("health", {}).get("outcomes", {}).items():
        found[outcome] = found.get(outcome, 0) + count
    return found


def drain(native, timeout):
    """The runtime shutdown's own drain of the native queue: no more records, delivery sends what
    it holds until the deadline, and the rest is abandoned."""
    native.close()
    native.close_delivery(timeout)
    native.finish_delivery()
    native.abandon()


class Session:
    """One initialized SDK whose observation exports reach a local collector."""

    def __init__(self, instance, monkeypatch, *, collector=None):
        self.instance = instance
        self.owner = instance._observation_runtime
        assert self.owner is not None and self.owner.pid == os.getpid()
        assert self.owner._native_events is not None
        self.native = self.owner._native_events.native
        self.sent = collector.sent if collector is not None else []
        self.known = {}
        self.config = None

    def install(self, artifacts, *, compact=True, encodings=None, **changes):
        if encodings is None:
            encodings = {a["definition_id"]: encoding_block(a) for a in artifacts} if compact else {}
        for block in (encodings or {}).values():
            if isinstance(block, dict) and isinstance(block.get("definition"), dict):
                self.known[block["id"]] = canonical(block["definition"]).encode()
        self.config = configuration(artifacts, encodings=encodings, current=self.config, **changes)
        self.owner.client._current = self.config
        self.owner.tick()

    def flush(self, timeout=10):
        """Waits until everything the native queue took so far has its outcome."""
        assert self.native.wait(self.native.mark(), timeout)

    def stats(self):
        return self.native.stats()

    def routes(self):
        return [signal for signal, _ in self.sent]

    def records(self):
        """Every delivered log record as (route, plain record), compact batches decoded with the codec."""
        found = []
        for signal, body in list(self.sent):
            raw = gzip.decompress(body)
            if signal == SIGNAL_OBSERVATION_BATCHES:
                otlp, count, _, _ = decoder()(raw, list(self.known.values()))
                request = ExportLogsServiceRequest.FromString(otlp)
                assert count == sum(len(s.log_records) for r in request.resource_logs for s in r.scope_logs)
            else:
                assert signal == SIGNAL_LOGS
                request = ExportLogsServiceRequest.FromString(raw)
            found.extend((signal, record) for record in flat(request))
        return found

    def settled(self):
        """Nothing reserved, queued or in flight: every admitted record has had its one outcome."""
        assert self.owner._native_events.budget.outstanding() == (0, 0)
        native = self.stats()
        assert native["outstanding_records"] == 0 and native["outstanding_bytes"] == 0, native
        assert native.get("queued_records", 0) == 0 and native.get("in_flight_batches", 0) == 0, native
        assert native.get("health_queued_records", 0) == 0, native
        assert native.get("health_in_flight_records", 0) == 0, native
        return native

    def outcomes(self):
        return outcomes(self.native)


@pytest.fixture
def start(monkeypatch):
    """Start real SDK instances with background polling off, so every transition is explicit."""
    yield from starting(monkeypatch)


def starting(monkeypatch):
    """The ``start`` fixture's body, for a module that can't import this one at its top (it is
    imported from here, as ``test_observation_outputs_native`` is) to wrap in its own fixture."""
    from opentelemetry.exporter.otlp.proto.http.metric_exporter import OTLPMetricExporter
    from opentelemetry.sdk.metrics.export import MetricExportResult

    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *a: None)
    monkeypatch.setattr(ObservationConfigClient, "start", lambda self: None)
    monkeypatch.setattr(ObservationRuntime, "start", lambda self: None)
    monkeypatch.setattr(OTLPMetricExporter, "export", lambda *a, **k: MetricExportResult.SUCCESS)
    instances = []
    collectors = []

    def begin(*, limits=NativeLimits(), endpoint=None, collect=True, instance=None, **init):
        monkeypatch.setattr(native_events, "LIMITS", limits)
        collector = None
        if collect:
            collector = Collector()
            collectors.append(collector)
        if endpoint is None:
            endpoint = collector.endpoint if collector is not None else "http://127.0.0.1:1"
        if instance is None:
            instance = core.StructSDK()
            instances.append(instance)
            instance.init(INGEST_KEY, endpoint=endpoint, api_url="http://127.0.0.1:2", service_name="acme-api",
                          environment="production", auto_instrument=False, **init)
        else:
            instance.start()
        return Session(instance, monkeypatch, collector=collector)

    begin.instances = instances
    begin.collectors = collectors
    yield begin
    # Finish delivery while the fixture's HTTP receivers can still accept it.
    for instance in instances:
        instance.shutdown()
    for collector in collectors:
        collector.close()


def parent_span(trace_id=0x1234, span_id=0x56, flags=1):
    return trace.use_span(NonRecordingSpan(SpanContext(trace_id, span_id, False, TraceFlags(flags))))


def values_of(records, key="value"):
    return sorted(record["attributes"][key][1] for _, record in records)


class Blocked:
    """A custom mapping: the capture core never calls its ``__getitem__``, so a step into it is blocked."""

    def __getitem__(self, key):
        raise AssertionError("capture must not run customer code")


MIXED_CAPTURE = {
    "n": {"read": 'result["n"]', "type": "int"},
    "count": {"read": 'result["count"]', "type": "int"},
    "ratio": {"read": 'result["ratio"]', "type": "float"},
    "ok": {"read": 'result["ok"]', "type": "bool"},
    "label": {"read": 'result["meta"]["label"]', "type": "string"},
}
MIXED_ATTRIBUTES = {
    "call.n": {"field": "n"},
    "query.count": {"field": "count"},
    "query.ratio": {"field": "ratio"},
    "query.ok": {"field": "ok"},
    "query.label": {"field": "label"},
    "static.int": -3,
    "static.float": 2.0,
    "static.bool": False,
    "static.text": "São Paulo 東京 🚀",
}
# Each call's return value, and the reason each field that has no value reports.
MIXED_CALLS = [
    ({"count": 7, "ratio": 0.5, "ok": True, "meta": {"label": "seven"}}, {}),
    ({"count": -(1 << 63), "ratio": -1.5e300, "ok": False, "meta": {"label": "São Paulo 東京 🚀 \"q\"\n"}}, {}),
    ({"count": (1 << 63) - 1, "ratio": 5e-324, "ok": True, "meta": {"label": ""}}, {}),
    ({"count": 0, "ratio": 0.0, "ok": False, "meta": {"label": "x" * 4096}}, {}),
    ({}, dict.fromkeys(("query.count", "query.ratio", "query.ok", "query.label"), "missing")),
    ({"count": None, "ratio": None, "ok": None, "meta": {"label": None}},
     dict.fromkeys(("query.count", "query.ratio", "query.ok", "query.label"), "null")),
    ({"count": "text", "ratio": 1, "ok": 1, "meta": {"label": 5}},
     dict.fromkeys(("query.count", "query.ratio", "query.ok", "query.label"), "type_mismatch")),
    ({"count": 1, "ratio": float("nan"), "ok": True, "meta": Blocked()},
     {"query.ratio": "type_mismatch", "query.label": "blocked_read"}),
    ({"count": 1 << 70, "ratio": 1.0, "ok": True, "meta": {"label": "x" * 5000}},
     {"query.count": "limit_exceeded", "query.label": "truncated"}),
    # Cut at 4,096 bytes, not characters: 2,048 two-byte characters are kept.
    ({"count": 2, "ratio": 2.0, "ok": True, "meta": {"label": "é" * 3000}}, {"query.label": "truncated"}),
]


@pytest.mark.parametrize("parented", [True, False])
def test_compact_batches_rebuild_the_records_the_calls_made(start, app, parented):
    """The consumer's rebuild of each compact record holds exactly what the call produced: values,
    statics, absence reasons, code location, metadata and context, and a fresh event ID."""
    from contextlib import nullcontext

    artifact = point(app, MIXED_ATTRIBUTES, MIXED_CAPTURE, severity="warn")
    session = start()
    session.install([artifact])
    with parent_span() if parented else nullcontext():
        for n, (value, _) in enumerate(MIXED_CALLS):
            app.run({"n": n, **value})
    session.flush()
    native = session.settled()
    # The last calls' long labels are sent cut and marked truncated, which the all-native format
    # says itself: every event goes compact.
    assert native["admitted"] == len(MIXED_CALLS)
    assert native["truncated"] == 2
    assert set(session.routes()) == {SIGNAL_OBSERVATION_BATCHES}
    records = sorted((record for _, record in session.records()), key=lambda r: r["attributes"]["call.n"][1])
    assert len(records) == len(MIXED_CALLS)
    resource = core._with_identity(session.instance._logger_provider.resource)
    for record in records:
        # The process resource travels once per batch and comes back as this process's own.
        assert record.pop("resource") == {k: ("string_value", v) for k, v in resource.attributes.items()}
        uid = record["attributes"].pop("log.record.uid")[1]
        assert len(uid) == 32 and uid[12] == "4" and uid[16] in "89ab"
    session.instance.shutdown()
    for record, (value, states) in zip(records, MIXED_CALLS):
        attributes = record["attributes"]
        assert record["name"] == "compact.point" and record["severity"] == (13, "WARN")
        assert record["scope"] == "struct.capture" and record["body"] is None and record["dropped"] == 0
        assert record["trace"] == (((0x1234).to_bytes(16), (0x56).to_bytes(8), 1) if parented else (b"", b"", 0))
        assert record["one_time"]
        assert attributes["static.int"] == ("int_value", -3) and attributes["static.float"] == ("double_value", 2.0)
        assert attributes["static.bool"] == ("bool_value", False)
        assert attributes["static.text"] == ("string_value", "São Paulo 東京 🚀")
        assert attributes["code.function.name"] == ("string_value", app.__name__ + ".run")
        assert attributes["code.file.path"] == ("string_value", "/app/observation_sample.py")
        assert attributes["struct.capture.metadata_version"] == ("int_value", 1)
        assert json.loads(attributes.get("struct.capture.field_states", ("", "{}"))[1]) == states
        expected = {"query.count": ("int_value", value.get("count")), "query.ratio": ("double_value", value.get("ratio")),
                    "query.ok": ("bool_value", value.get("ok")),
                    "query.label": ("string_value", getattr(value.get("meta"), "get", lambda _: None)("label"))}
        for key, wanted in expected.items():
            # A truncated string is sent cut to Struct's 4,096 bytes; any other state, left out.
            assert (key in attributes) == (states.get(key) in (None, "truncated"))
            if states.get(key) == "truncated":
                kept = wanted[1].encode()[:4096].decode()
                assert attributes[key] == ("string_value", kept)
            elif key in attributes:
                assert attributes[key] == wanted
        reference = json.loads(attributes["struct.capture.refs"][1])
        assert reference == [dict(definition_id=artifact["definition_id"], observation_id="work",
                                  output_id=artifact["outputs"][0]["output_id"], owner={"kind": "baseline"},
                                  publication_revision=1)]


def _wide_run(start, app, count, length, values):
    """One capture mapped to ``count`` attributes with ``length``-character names. Returns the
    artifact's attribute names, the delivered records in call order (as plain data, without the
    event ID and the stamping detail), their routes and the native counters."""
    names = [f"{index:02}" + "a" * (length - 2) for index in range(count)]
    artifact = point(app, {name: {"field": "value"} for name in names} | {"call.n": {"field": "n"}},
                     {"value": {"read": 'result["value"]', "type": "int"}, "n": {"read": 'result["n"]', "type": "int"}},
                     name="wide.event")
    session = start()
    session.install([artifact])
    for n, value in enumerate(values):
        app.run({"n": n, "value": value})
    session.flush()
    native = session.settled()
    records = sorted(session.records(), key=lambda item: item[1]["attributes"]["call.n"][1])
    for _, record in records:
        record["attributes"].pop("log.record.uid")
        record.pop("one_time")
        record.pop("resource")
    outcomes = session.outcomes()
    session.instance.shutdown()
    return names, [record for _, record in records], [signal for signal, _ in records], native, outcomes


def test_field_states_at_their_bound_go_compact_and_one_past_it_is_refused(start, app):
    """Three 1,355-character names: all ``null`` is exactly 4,096 bytes and is carried whole; all
    ``limit_exceeded`` is 4,126, which the format cannot hold, so that event is refused and
    counted, never sent another way."""
    decoder()
    names, records, routes, native, outcomes = _wide_run(start, app, 3, 1355, [7, None, 1 << 70])
    assert routes == [SIGNAL_OBSERVATION_BATCHES, SIGNAL_OBSERVATION_BATCHES]
    assert [record["attributes"]["call.n"][1] for record in records] == [0, 1]
    assert native["admitted"] == 2 and native["snapshot_failed"] == 1
    assert native["encode_failed"] == 0
    assert outcomes == {"accepted": 2, "snapshot_failed": 1}
    states = records[1]["attributes"]["struct.capture.field_states"][1]
    assert len(states.encode()) == 4096 and json.loads(states) == dict.fromkeys(names, "null")
    assert all(records[0]["attributes"][name] == ("int_value", 7) for name in names)


def test_one_batch_keeps_each_records_own_revision_owner_and_code_location(start, app):
    """Two publication revisions, a baseline and an overlay owner, and a reloaded function: one batch."""
    decoder()
    # Nothing leaves the queue until the flush, so every record below is in the same batch.
    session = start(limits=NativeLimits(schedule_delay_seconds=600.0))
    session.owner.client.clock = lambda: 0.0
    artifact = one_int(app)
    definition = artifact["definition_id"]
    # One definition offered twice: by the baseline of "work" and by a temporary overlay of "probe".
    def extra(revision):
        return [
            {"kind": "overlay", "overlayId": "temporary", "revision": 1,
             "expiresAt": "2026-11-05T06:45:00Z", "expiryGeneration": 1},
            {"kind": "observation", "observationId": "probe", "incarnation": "inc", "enabled": True, "stopSerial": 0,
             "baselineRevision": revision,
             "memberships": [{"definitionId": definition, "token": "member-overlay", "retirementGeneration": 0,
                              "owner": {"kind": "overlay", "overlayId": "temporary"}}]},
        ]

    session.install([artifact], overlays=extra(1))
    assert app.run(1) == 1
    session.install([artifact], overlays=extra(2), revision=2)
    assert app.run(2) == 2
    # The function is reloaded from another file and line. The publication revision does not change.
    exec(compile("\n\n\n\ndef run(value, body=None):\n    return value\n", "/app/reloaded.py", "exec"), app.__dict__)
    session.owner.tick()
    assert app.run(3) == 3
    session.flush()
    assert session.routes() == [SIGNAL_OBSERVATION_BATCHES]
    assert session.settled()["admitted"] == 6
    seen = set()
    for _, record in session.records():
        attributes = record["attributes"]
        (reference,) = json.loads(attributes["struct.capture.refs"][1])
        assert reference["definition_id"] == definition
        seen.add((attributes["value"][1], reference["observation_id"], reference["owner"].get("overlay_id", "baseline"),
                  reference["publication_revision"], attributes["code.file.path"][1],
                  attributes["code.line.number"][1]))
    old, new = ("/app/observation_sample.py", 2), ("/app/reloaded.py", 5)
    # A binding keeps the revision it was installed under: revision 2 changes nothing either
    # binding is selected from, so neither is installed again until the function is reloaded.
    assert seen == {
        (1, "work", "baseline", 1, *old), (1, "probe", "temporary", 1, *old),
        (2, "work", "baseline", 1, *old), (2, "probe", "temporary", 1, *old),
        (3, "work", "baseline", 2, *new), (3, "probe", "temporary", 2, *new),
    }


def _points(session):
    """The values of the delivered ``compact.point`` events, in delivery order."""
    return [r["attributes"]["value"][1] for _, r in session.records() if r["name"] == "compact.point"]


def _conditions(session, key):
    """(code, reason) of each delivered health condition record for ``key``, in order."""
    return [
        (r["attributes"]["struct.observations.code"][1], r["attributes"]["struct.observations.reason"][1])
        for _, r in session.records()
        if r["name"] == "struct.observations.health"
        and r["attributes"]["struct.observations.condition_key"][1] == key
    ]


@pytest.mark.parametrize("supported", [False, True])
def test_refused_python_targets_send_only_fixed_details_to_capable_servers(start, app, supported):
    from functools import lru_cache, wraps

    psycopg2 = pytest.importorskip("psycopg2")
    tracing = pytest.importorskip("opentelemetry.instrumentation.psycopg2").Psycopg2Instrumentor()

    def decorate(function):
        @wraps(function)
        def private_wrapper(*args):
            return function(*args)
        return private_wrapper

    app.private_cached = lru_cache()(app.run)
    app.private_decorated = decorate(app.run)
    app.private_alias = app.run
    cases = [
        ("psycopg2", "_connect", "builtin", "built-in C function"),
        ("psycopg2", "connect", "function_wrapper", "FunctionWrapper"),
        (app.__name__, "private_cached", "lru_cache", "functools.lru_cache"),
        (app.__name__, "private_decorated", "nested_function", "inner function"),
        (app.__name__, "private_alias", "ambiguous_declaration", "declaration"),
    ]
    assert _native.resolve_targets([("psycopg2", "connect")], 1_000_000)[0].state == "function"
    original = psycopg2.connect
    session = start()
    client = session.owner.client
    client._status = replace(client.status, supports_health_detail=supported)
    tracing.instrument()
    try:
        assert psycopg2.connect is not original
        for revision, (module, symbol, code, reason) in enumerate(cases, 1):
            found, = _native.resolve_targets([(module, symbol)], 1_000_000)
            assert reason in found.detail and found.detail.endswith("Watch the calling Python function instead.")
            definition = {
                "target": {"module": module, "symbol": symbol},
                "at": {"event": "return"},
                "emit": {"event": {"name": "example.finished"}},
            }
            artifact = json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)
            session.install([artifact], revision=revision, observation_id=f"test-{revision}")
            session.flush()
            assert not session.owner._bindings
            key = f"binding:test-{revision}:baseline"
            reports = {
                r["name"]: {k.removeprefix("struct.observations."): v[1] for k, v in r["attributes"].items()}
                for _, r in session.records()
                if r["attributes"].get("struct.observations.condition_key", (None, None))[1] == key
            }
            condition = reports["struct.observations.health"]
            assert condition["reason"] == "incompatible"
            assert condition["code"] == ("operation_ambiguous" if found.state == "ambiguous" else "unsupported_capability")
            detail = reports.get("struct.observations.health.detail")
            if not supported:
                assert detail is None
                continue
            assert detail["stream_id"] == condition["stream_id"]
            assert detail["process_sequence"] == condition["process_sequence"]
            assert detail["detail_code"] == code
            assert reason in detail["detail"] and "private_" not in detail["detail"]
            assert detail["detail"].endswith("Watch the calling Python function instead.")
    finally:
        tracing.uninstrument()


def test_refusal_heartbeat_tracks_server_support_and_delivery_ownership(start, app, config_server, real_otlp_export):
    session = start()
    client, health = session.owner.client, session.owner.health
    client._api_url = config_server.url
    client._status = replace(client.status, running=True)
    original, app.run = app.run, len
    artifact = one_int(app)
    member = {"definitionId": artifact["definition_id"], "token": "t", "owner": {"kind": "baseline"}, "retirementGeneration": 0}
    package = build("full", [
        json.dumps({"kind": "definition", "artifact": artifact,
                    "encodings": [{"output": artifact["outputs"][0]["output_id"], **encoding_block(artifact)}]}).encode(),
        json.dumps({"kind": "observation", "observationId": "work", "incarnation": "i", "enabled": True,
                    "stopSerial": 0, "baselineRevision": 1, "memberships": [member]}).encode(),
    ])
    advertised = {"X-Struct-Health-Detail": "1"}
    respond = serve(package)
    config_server.respond = lambda request: (
        (200, {"ETag": '"full"', **advertised}, package.descriptor)
        if request.path.endswith("/runtime/config") else respond(request)
    )
    health._sink = None
    health._clock = lambda: now
    for index, (status, headers) in enumerate([(200, advertised), (304, advertised), (304, {}), (503, {}), (304, advertised)]):
        now = index * 240
        if index:
            config_server.respond = lambda _, s=status, h=headers: (s, h, b"")
            health.attach((lambda *args: None) if index == 1 else session.native.offer_health)
        client.poll_once()
        session.owner.tick()
        session.flush()
        assert session.instance._logger_provider.force_flush()
        rows = [(route, r["attributes"]) for route, r in session.records()
                if r["attributes"].get("struct.observations.condition_key", (None, None))[1] == "binding:work:baseline"]
        assert len(rows) == (2, 4, 5, 6, 8)[index]
        route, condition = rows[-2 if headers else -1]
        assert route == (SIGNAL_LOGS if index < 2 else SIGNAL_OBSERVATION_BATCHES)
        assert condition["struct.observations.code"][1] == "unsupported_capability"
        if headers:
            detail = rows[-1][1]
            assert detail["struct.observations.detail_code"][1] == "builtin"
            assert detail["struct.observations.detail"][1].endswith("Watch the calling Python function instead.")
            for field in ("struct.observations.stream_id", "struct.observations.process_sequence"):
                assert condition[field] == detail[field]
    now += 240
    health.attach(lambda *args: None)
    health.collect()
    assert health.stats().emission_failures == 2
    assert session.instance._logger_provider.force_flush()
    assert sum(route == SIGNAL_LOGS for route, _ in session.records()) == 4
    health.attach(session.native.offer_health)
    app.run = original
    session.owner.tick()
    session.flush()
    assert _conditions(session, "binding:work:baseline")[-1][1] == "recovered"
    assert session.records()[-1][1]["name"] == "struct.observations.health"


def test_an_encoding_may_arrive_or_leave_over_a_held_snapshot(start, app):
    """The block sits beside the immutable artifact: adding or dropping it never rejects the
    snapshot. Without it a standalone event is not installed, and its binding condition says why;
    with it the event is installed and captured, and the condition recovers."""
    session = start()
    artifact = one_int(app)
    session.install([artifact], compact=False)
    assert session.owner.lifecycle.drain()["generation"] == 1
    assert app.run(1) == 1
    session.install([artifact], revision=2)
    assert session.owner.lifecycle.drain()["generation"] == 2
    # Native read the block from the record and registered it beside the layout: no Python
    # binding.
    assert session.stats()["compact_plans"] == 1
    assert app.run(2) == 2
    session.install([artifact], compact=False, revision=3)
    assert session.owner.lifecycle.drain()["generation"] == 3
    assert app.run(3) == 3
    session.owner.tick()
    session.flush()
    assert _points(session) == [2]
    assert _conditions(session, "binding:work:baseline") == [
        ("encoding_unavailable", "incompatible"),
        ("encoding_unavailable", "recovered"),
        ("encoding_unavailable", "incompatible"),
    ]
    native = session.settled()
    assert native["admitted"] >= 1 and native["snapshot_failed"] == 0


def test_a_redaction_pattern_native_cannot_take_installs_no_standalone_event(start, app):
    """A redaction pattern native can't take leaves native layouts off: a standalone event, which
    goes only through the native queue, is then not installed, encoding or not, and its binding
    condition says so. It is never bound in Python."""
    session = start(redact_attributes=["nomatch*", "\udcff"])
    artifact = one_int(app)
    session.install([artifact])
    assert app.run(1) == 1
    session.owner.tick()
    session.flush()
    assert _points(session) == []
    assert _conditions(session, "binding:work:baseline") == [("events_unavailable", "incompatible")]


def test_an_event_whose_layout_native_declined_is_not_captured(start, app):
    """A redaction pattern with `[` makes native decline to build the layout: the event is not
    registered, never bound in Python, and its Observation reports `encoding_unavailable`."""
    session = start(redact_attributes=["zz[0-9]"])
    artifact = one_int(app)
    session.install([artifact])
    assert app.run(1) == 1
    session.owner.tick()
    session.flush()
    assert _points(session) == []
    assert _conditions(session, "events:work") == [("encoding_unavailable", "incompatible")]


def test_removing_a_native_only_event_unregisters_its_layout_and_stops_capture(start, app):
    session = start()
    session.install([one_int(app)])
    assert len(session.owner._bindings) == 1
    assert app.run(1) == 1
    session.flush()
    session.install([], revision=2)
    assert session.owner._bindings == []
    assert app.run(2) == 2
    session.flush()
    # Only the first call was captured. The removal's health records were delivered too, from the
    # health lane, not the event ring.
    records = [r for _, r in session.records()]
    assert [r["attributes"]["value"][1] for r in records if r["name"] == "compact.point"] == [1]
    health = [r for r in records if r["name"].startswith("struct.observations.health")]
    native = session.settled()
    assert health and (native["admitted"], native["health_admitted"]) == (1, len(health))


def test_a_failed_slice_withdraws_its_native_only_layouts_and_a_later_pass_installs_them(
    start, app, monkeypatch
):
    session = start()
    owner = session.owner
    activate = owner.lifecycle.activate
    calls = []

    def refuse_once(prepared):
        calls.append(1)
        return False if len(calls) == 1 else activate(prepared)

    monkeypatch.setattr(owner.lifecycle, "activate", refuse_once)
    with contextlib.suppress(RuntimeError):
        session.install([one_int(app)])
    assert owner._bindings == []
    owner.tick()
    assert len(calls) == 2 and len(owner._bindings) == 1
    assert app.run(7) == 7
    session.flush()
    # Besides the failed installation's health report, the call's event, captured once.
    assert [r["attributes"]["value"][1] for _, r in session.records() if r["name"] == "compact.point"] == [7]


def test_a_replacement_snapshot_with_equal_definitions_owes_nothing(start, app):
    """Equal records, separately allocated, compare equal in native: nothing binds again."""
    session = start()
    artifact = one_int(app)
    session.install([artifact])
    before = session.config.definitions[artifact["definition_id"]]
    session.install([artifact], revision=2)
    after = session.config.definitions[artifact["definition_id"]]
    assert after is not before and after == before
    assert session.owner.lifecycle.drain()["generation"] == 1


def test_a_replaced_encoding_keeps_its_room_until_its_queued_records_are_delivered(start, app):
    """Delivery is slow while the snapshot is replaced again and again. A replaced binding's plan is
    still held by its queued records, so it keeps its share of the encodings' bound (8 MiB) until
    they leave. With the bound full a new binding gets no plan: its registration is refused, its
    Observation reports `encoding_unavailable`, and its events are not captured."""
    # Nothing leaves the queue until the flush.
    session = start(limits=NativeLimits(schedule_delay_seconds=600.0))

    def large(index):
        # About 28 kB of static attributes, different in every publication: nearly as large as
        # a definition the compiler accepts (32 KiB).
        statics = {f"s{i:02}": f"{index:04}" + "v" * 3900 for i in range(7)}
        return point(app, {"value": {"field": "value"}, **statics}, {"value": {"read": "result", "type": "int"}})

    total = 330
    held, plans, sizes = [], [], set()
    for index in range(total):
        session.install([large(index)], revision=index + 1)
        assert app.run(index) == index
        native = session.stats()
        if native["compact_plans"] > len(plans):
            sizes.add(native["compact_encoding_bytes"] - (held[-1] if held else 0))
        held.append(native["compact_encoding_bytes"])
        plans.append(native["compact_plans"])
    (size,) = sizes
    assert 24 * 1024 < size < 40 * 1024, size
    limit = 8 * 1024 * 1024
    fit = limit // size
    assert fit < total - 10, fit
    # One binding is registered at any time, yet every replaced plan is still counted, once.
    assert held[:fit] == [size * (n + 1) for n in range(fit)]
    # Past the bound nothing more is prepared and the count stays inside it. Those registrations
    # are refused: their events are not captured, by this path or any other.
    assert set(held[fit:]) == {size * fit} and size * fit <= limit
    assert plans[fit - 1:] == [fit] * (total - fit + 1)
    native = session.stats()
    # The ring holds the events that had a plan. The health condition the first refusal reported
    # waits in the health lane.
    assert (native["admitted"], native["queued_records"]) == (fit, fit)
    assert native["health_admitted"] == 1
    assert session.owner.health._entries["events:work"].condition.code == "encoding_unavailable"
    session.flush()
    native = session.settled()
    assert session.outcomes() == {"accepted": fit} and native["encode_failed"] == 0
    assert health_outcomes(session.native) == {"accepted": 1}
    assert sorted(_points(session)) == list(range(fit))
    assert SIGNAL_LOGS not in session.routes()
    # Delivered: the retired plans are gone. The last binding has none, so nothing is held, and
    # the next publication registers again, and its condition is recovered.
    assert native["compact_encoding_bytes"] == 0
    session.install([large(total)], revision=total + 1)
    assert app.run(total) == total
    native = session.stats()
    assert (native["compact_plans"], native["compact_encoding_bytes"]) == (fit + 1, size)
    # Recovered: cleared, or already sent as recovered and gone from the table.
    entry = session.owner.health._entries.get("events:work")
    assert entry is None or entry.condition.cleared
    session.flush()
    assert sorted(_points(session)) == [*range(fit), total]


def _invalid_blocks(app):
    artifact = one_int(app)
    good = encoding_block(artifact)
    other = encoding_block(one_int(app, name="another.event"))
    renamed = block_for({**good["definition"], "fields": [{"name": "other", "type": "int"}]})
    retyped = block_for({**good["definition"], "fields": [{"name": "value", "type": "string"}]})
    extra = block_for({**good["definition"], "unknown": 1})
    return artifact, {
        "wrong_id": {**good, "id": "0" * 64},
        "another_definition": other,
        "not_an_object": "nope",
        "definition_is_text": {"id": good["id"], "definition": canonical(good["definition"])},
        "no_definition": {"id": good["id"]},
        "another_field": renamed,
        "unknown_member": extra,
        "another_type": retyped,
    }


@pytest.mark.parametrize("case", ["wrong_id", "another_definition", "not_an_object", "definition_is_text",
                                  "no_definition", "another_field", "unknown_member", "another_type"])
def test_an_invalid_encoding_captures_nothing_and_says_why(start, app, case):
    artifact, blocks = _invalid_blocks(app)
    session = start()
    session.install([artifact], encodings={artifact["definition_id"]: blocks[case]})
    # The snapshot is installed whatever the block holds.
    assert session.owner.lifecycle.drain()["generation"] == 1
    for value in range(8):
        assert app.run(value) == value
    session.owner.tick()
    session.flush()
    native = session.settled()
    # No record names the block, so the decoder isn't given it (it refuses one that isn't a v1
    # encoding, as the consumer would).
    if isinstance(blocks[case], dict):
        session.known.pop(blocks[case].get("id"), None)
    assert _points(session) == []
    if case == "another_type":
        # The block is a valid encoding of this definition in every respect but a field's type,
        # which only a captured value can show: each event is then refused and counted.
        assert native["compact_plans"] == 1 and native["snapshot_failed"] == 8
    else:
        # A block that isn't an encoding at all leaves the event uninstalled (its binding
        # condition); one native can't use for this definition is refused at registration (its
        # Observation's condition). Either way one condition says why.
        assert native["compact_plans"] == 0
        conditions = _conditions(session, "binding:work:baseline") + _conditions(session, "events:work")
        assert conditions == [("encoding_unavailable", "incompatible")]


def test_a_refused_event_whose_observation_is_withdrawn_is_reported_stopped_and_forgotten(start, app):
    """A registration native refused leaves `events:<id>` reported. Withdrawing the Observation
    settles it as stopped (not recovered: nothing was repaired), and the runtime forgets it."""
    artifact, blocks = _invalid_blocks(app)
    session = start()
    session.install([artifact], encodings={artifact["definition_id"]: blocks["another_field"]})
    session.flush()
    assert _conditions(session, "events:work") == [("encoding_unavailable", "incompatible")]
    assert session.owner._refused_events == {"work"}
    session.install([], encodings={})
    session.flush()
    assert _conditions(session, "events:work") == [
        ("encoding_unavailable", "incompatible"),
        ("encoding_unavailable", "stopped"),
    ]
    assert session.owner._refused_events == set()
    assert "events:work" not in session.owner.health._entries

def test_withdrawing_delivery_observation_keeps_process_delivery_condition(live, app, monkeypatch):
    from dataclasses import replace

    begin, receiver = live
    session = begin()
    artifact, blocks = _invalid_blocks(app)
    session.install(
        [artifact],
        observation_id="delivery",
        encodings={artifact["definition_id"]: blocks["another_field"]},
    )
    session.flush()
    health = session.owner.health
    refusal = health._entries["events:delivery"].condition
    assert (refusal.observation_id, refusal.code) == ("delivery", "encoding_unavailable")
    assert not receiver.values()

    events = session.owner._native_events
    resolver = events._routing
    supported_route = resolver.resolve()
    unsupported_route = replace(supported_route, proxy="socks5://127.0.0.1:1")
    with monkeypatch.context() as patch:
        patch.setattr(resolver, "resolve", lambda: unsupported_route)
        events.refresh_routing()
        session.owner.tick()
        assert events.compact_off_code() == "proxy_unsupported"

        session.install([], revision=2, separate=True)
        session.owner.tick()
        assert not session.owner._refused_events
        process_errors = [
            entry.condition for entry in health._entries.values()
            if entry.condition.code == "proxy_unsupported"
        ]
        assert [(error.key, error.observation_id, error.reason) for error in process_errors] == [
            ("process:events_delivery", "", "incompatible"),
        ]
        assert "events:delivery" not in health._entries

    # An owner disabled by a proxy cannot resume. A fresh SDK owner can deliver on the supported route.
    events.refresh_routing()
    session.owner.tick()
    assert health._entries["process:events_delivery"].condition == process_errors[0]
    session.instance.shutdown()
    recovered = begin()
    recovered.install([artifact], observation_id="delivery")
    assert app.run(7) == 7
    recovered.flush()
    assert receiver.values() == [7]
    assert "process:events_delivery" not in recovered.owner.health._entries


def test_one_refused_membership_keeps_its_observation_reported_until_every_one_registers(start, app):
    """One Observation, a baseline membership whose event registers and an overlay membership
    whose encoding native refuses: `events:<id>` stays reported until both register."""
    session = start()
    session.owner.client.clock = lambda: 0.0
    base, other = one_int(app), one_int(app, name="another.event")
    good = encoding_block(other)
    renamed = block_for({**good["definition"], "fields": [{"name": "other", "type": "int"}]})
    members = [
        {"definitionId": base["definition_id"], "token": "member-base", "owner": {"kind": "baseline"},
         "retirementGeneration": 0},
        {"definitionId": other["definition_id"], "token": "member-overlay",
         "owner": {"kind": "overlay", "overlayId": "temporary"}, "retirementGeneration": 0},
    ]
    overlay = [{"kind": "overlay", "overlayId": "temporary", "revision": 1,
                "expiresAt": "2026-11-05T06:45:00Z", "expiryGeneration": 1}]
    session.install([base, other], memberships=members, overlays=overlay,
                    encodings={base["definition_id"]: encoding_block(base), other["definition_id"]: renamed})
    assert session.stats()["compact_plans"] == 1
    assert session.owner._refused_events == {"work"}
    assert not session.owner.health._entries["events:work"].condition.cleared
    session.install([base, other], memberships=members, overlays=overlay, revision=2,
                    encodings={base["definition_id"]: encoding_block(base), other["definition_id"]: good})
    assert session.owner._refused_events == set()
    entry = session.owner.health._entries.get("events:work")
    assert entry is None or entry.condition.cleared


def test_a_refused_event_recovers_only_once_its_slice_activates(start, app, monkeypatch):
    """A registration that succeeds in a slice that then fails to activate is rolled back, so the
    Observation's refusal stands; the next slice that activates recovers it."""
    artifact, blocks = _invalid_blocks(app)
    session = start()
    session.install([artifact], encodings={artifact["definition_id"]: blocks["another_field"]})
    assert session.owner._refused_events == {"work"}
    activate = session.owner.lifecycle.activate
    monkeypatch.setattr(session.owner.lifecycle, "activate", lambda prepared: False)
    with pytest.raises(RuntimeError, match="native installation refused"):
        session.install([artifact])
    assert session.owner._refused_events == {"work"}
    assert not session.owner.health._entries["events:work"].condition.cleared
    monkeypatch.setattr(session.owner.lifecycle, "activate", activate)
    session.owner.tick()
    assert session.owner._refused_events == set()
    entry = session.owner.health._entries.get("events:work")
    assert entry is None or entry.condition.cleared


def test_interrupted_registration_withdraws_every_layout_before_a_retry(start, app, monkeypatch):
    session = start()
    artifacts = [one_int(app, name="compact.first"), one_int(app, name="compact.second")]
    lifecycle = session.owner.lifecycle
    activate = lifecycle.activate
    interrupted = False

    def interrupt_after_registration(prepared):
        nonlocal interrupted
        if not interrupted:
            assert session.native.layouts() == 2
            interrupted = True
            raise KeyboardInterrupt
        return activate(prepared)

    monkeypatch.setattr(lifecycle, "activate", interrupt_after_registration)
    with pytest.raises(KeyboardInterrupt):
        session.install(artifacts, separate=True)
    assert interrupted
    assert not session.owner._bindings
    assert session.native.layouts() == 0
    # Retiring a plan does not wake an idle sender. A flush mark wakes it to recheck the
    # ring's read position. Repeat until it collects both slots, since the empty ring
    # already satisfies wait(mark) and a notification can precede the sender's wait.
    deadline = time.monotonic() + 5
    while session.stats()["compact_encoding_bytes"] and time.monotonic() < deadline:
        session.native.mark()
        time.sleep(0.01)
    assert session.stats()["compact_encoding_bytes"] == 0

    session.owner.tick()
    assert len(session.owner._bindings) == 2
    assert app.run(9) == 9
    session.flush()
    names = sorted(record["name"] for _, record in session.records() if record["name"].startswith("compact."))
    assert names == ["compact.first", "compact.second"]


@pytest.mark.parametrize(
    "policy_changes_at_startup", [False, True], ids=["stable-policy", "changed-global-policy"],
)
def test_a_redacted_field_goes_compact_marked_redacted_and_left_out(
    start, app, monkeypatch, policy_changes_at_startup,
):
    artifact = point(app, {"value": {"field": "value"}, "secret.value": {"field": "value"}, "region": "us"},
                     {"value": {"read": "result", "type": "int"}})
    with monkeypatch.context() as startup:
        if policy_changes_at_startup:
            start_delivery = native_events.NativeEvents.start_rust_delivery

            def start_with_policy_change(owner, endpoint, headers):
                started = start_delivery(owner, endpoint, headers)
                # The native owner has already taken its startup snapshot.
                startup.setattr(core, "_redact_patterns", ())
                return started

            startup.setattr(native_events.NativeEvents, "start_rust_delivery", start_with_policy_change)
        session = start(redact_attributes=["secret*"])
    session.install([artifact])
    for value in range(5):
        assert app.run(value) == value
    session.flush()
    native = session.settled()
    assert native["admitted"] == 5
    assert set(session.routes()) == {SIGNAL_OBSERVATION_BATCHES}
    records = [record for _, record in sorted(session.records(), key=lambda item: item[1]["attributes"]["value"][1])]
    assert len(records) == 5
    for value, record in enumerate(records):
        assert "secret.value" not in record["attributes"]
        assert record["attributes"]["value"] == ("int_value", value)
        assert record["attributes"]["region"] == ("string_value", "us")
        assert json.loads(record["attributes"]["struct.capture.field_states"][1]) == {"secret.value": "redacted"}


def test_a_host_log_processor_changes_nothing_and_never_sees_an_event(start, app):
    class HostPolicy(LogRecordProcessor):
        seen = []

        def on_emit(self, record):
            self.seen.append(record.log_record.attributes.get("value"))

        def force_flush(self, timeout_millis=30000):
            return True

        def shutdown(self, timeout_millis=30000):
            pass

    decoder()
    session = start()
    session.install([one_int(app)])
    assert app.run(1) == 1
    session.instance._logger_provider.add_log_record_processor(HostPolicy())
    for value in (2, 3):
        assert app.run(value) == value
    session.flush()
    native = session.settled()
    assert native["admitted"] == 3
    assert [value for value in HostPolicy.seen if value is not None] == []
    records = session.records()
    assert values_of(records) == [1, 2, 3]
    assert {signal for signal, _ in records} == {SIGNAL_OBSERVATION_BATCHES}
    assert session.outcomes() == {"accepted": 3}


def test_a_host_attribute_length_limit_changes_nothing_for_native_events(start, app, monkeypatch):
    """Native events are held to Struct's limits only: a host's lower attribute length limit
    leaves the compact plan in place and the string whole."""
    monkeypatch.setenv("OTEL_ATTRIBUTE_VALUE_LENGTH_LIMIT", "8")
    artifact = point(app, {"label": {"field": "label"}}, {"label": {"read": "result", "type": "string"}})
    session = start()
    session.install([artifact])
    for label in ("short", "much longer than eight"):
        assert app.run(label) == label
    session.flush()
    native = session.settled()
    assert (native["compact_plans"], native["admitted"]) == (1, 2)
    assert set(session.routes()) == {SIGNAL_OBSERVATION_BATCHES}
    assert values_of(session.records(), "label") == ["much longer than eight", "short"]
    assert session.outcomes() == {"accepted": 2}


def test_a_one_type_array_resource_attribute_goes_compact_and_decodes_as_today(start, app, monkeypatch):
    """The all-native delivery format carries arrays whose elements share one type, as
    OpenTelemetry's do (`process.command_args`)."""
    monkeypatch.setattr(core, "_detected_attributes", lambda: {"process.command_args": ("python", "app.py")})
    session = start()
    assert session.instance._logger_provider.resource.attributes["process.command_args"] == ("python", "app.py")
    session.install([one_int(app)])
    for value in range(5):
        assert app.run(value) == value
    session.flush()
    native = session.settled()
    assert (native["admitted"], native["compact_plans"]) == (5, 1)
    assert set(session.routes()) == {SIGNAL_OBSERVATION_BATCHES}
    records = session.records()
    assert values_of(records) == list(range(5))
    assert records[0][1]["resource"]["process.command_args"] == [("string_value", "python"), ("string_value", "app.py")]


def test_eight_threads_get_unique_event_ids_and_every_batch_a_fresh_seed(start, app):
    decoder()
    session = start(limits=NativeLimits(batch_records=64, schedule_delay_seconds=0.005))
    session.install([one_int(app)])
    per_thread = 250

    def work(base):
        with parent_span(trace_id=base + 1):
            for value in range(base, base + per_thread):
                assert app.run(value) == value

    threads = [threading.Thread(target=work, args=(index * 1000,)) for index in range(8)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    session.flush()
    native = session.settled()
    records = session.records()
    assert values_of(records) == sorted(base * 1000 + n for base in range(8) for n in range(per_thread))
    assert native["admitted"] == sum(signal == SIGNAL_OBSERVATION_BATCHES for signal, _ in records) == 8 * per_thread
    uids = [record["attributes"]["log.record.uid"][1] for _, record in records]
    assert len(set(uids)) == len(uids) == 8 * per_thread
    assert all(len(uid) == 32 and uid[12] == "4" and uid[16] in "89ab" for uid in uids)
    assert {record["trace"][0] for _, record in records} == {(base * 1000 + 1).to_bytes(16) for base in range(8)}
    batches = [identity(body) for signal, body in session.sent if signal == SIGNAL_OBSERVATION_BATCHES]
    assert len(batches) >= native["admitted"] / 64
    assert len({stream for stream, _, _ in batches}) == 1
    assert len({seed for _, _, seed in batches}) == len(batches)
    assert sorted(sequence for _, sequence, _ in batches) == list(range(len(batches)))


def test_a_forked_worker_sends_under_its_own_stream_and_never_the_parents_seeds(start, app, monkeypatch):
    """The parent has sent batches. A worker forked afterwards starts a fresh owner with its own identity."""
    # The receiver is on loopback. Naming it here keeps the child's proxy lookup off macOS's system
    # configuration framework, which can crash a forked child (a macOS limit, not the SDK's).
    monkeypatch.setenv("NO_PROXY", "127.0.0.1")

    def emit(session, values):
        session.install([one_int(app)])
        for value in values:
            assert app.run(value) == value
            session.flush()  # One batch per event, so several seeds and sequences on each side.
        native = session.settled()
        assert native["admitted"] == len(values)
        sent = [body for signal, body in session.sent if signal == SIGNAL_OBSERVATION_BATCHES]
        # Self-metric batches share the stream and its sequence; only event batches are counted.
        batches = [identity(body) for body in sent if not is_metric_batch(body)]
        assert len(batches) == len(values)
        return [(stream.hex(), sequence, seed.hex()) for stream, sequence, seed in batches]

    earlier = emit(start(), [1, 2, 3])
    start.instances[-1].shutdown()
    # The child sends to a receiver in this process, which keeps what it gets.
    collector = Collector()
    deferred = core.StructSDK()
    start.instances.append(deferred)
    deferred.init(INGEST_KEY, endpoint=collector.endpoint, api_url="http://127.0.0.1:2", service_name="acme-api",
                  environment="production", auto_instrument=False, defer_start=True)
    read_fd, write_fd = os.pipe()
    child_pid = os.fork()
    if child_pid == 0:
        os.close(read_fd)
        try:
            session = start(instance=deferred, collect=False)
            session.install([one_int(app)])
            for value in [10, 11, 12, 13]:
                assert app.run(value) == value
                session.flush()
            assert session.settled()["admitted"] == 4
            deferred.shutdown()
            result = {"ok": True}
        except BaseException as error:  # noqa: BLE001 - report any child fault to the parent
            result = {"error": repr(error)}
        os.write(write_fd, json.dumps(result).encode())
        os._exit(0)
    os.close(write_fd)
    try:
        _wait_for_child(child_pid, read_fd)
        child = json.loads(os.read(read_fd, 65536))
    finally:
        os.close(read_fd)
        os.waitpid(child_pid, 0)
        collector.close()
    assert child.get("ok"), child
    child["batches"] = [
        (stream.hex(), sequence, seed.hex())
        for stream, sequence, seed in sorted(
            (
                identity(body)
                for signal, body in collector.sent
                if signal == SIGNAL_OBSERVATION_BATCHES and not is_metric_batch(body)
            ),
            key=lambda batch: batch[1],
        )
    ]
    assert len(child["batches"]) == 4, child
    # The child's own self-metrics, on its own stream: its four exported events, none of the
    # parent's three.
    exported = []
    for signal, body in collector.sent:
        if signal != SIGNAL_OBSERVATION_BATCHES or not is_metric_batch(body):
            continue
        requests, _, stream, _ = _native.decode_metric_batch(gzip.decompress(body), [])
        assert stream.hex() == child["batches"][0][0]
        for encoded in requests:
            for resource in ExportMetricsServiceRequest.FromString(encoded).resource_metrics:
                for scope in resource.scope_metrics:
                    exported += [
                        point.as_int for metric in scope.metrics if metric.name == "otel.sdk.exporter.log.exported"
                        for point in metric.sum.data_points
                        if not any(item.key == "error.type" for item in point.attributes)
                    ]
    assert sum(exported) == 4
    later = emit(start(), [20, 21, 22])
    parent, forked = earlier + later, [tuple(batch) for batch in child["batches"]]
    # One stream per owner; the child's is its own, and its sequence starts again under it.
    assert len({stream for stream, _, _ in forked}) == 1
    assert {stream for stream, _, _ in forked}.isdisjoint(stream for stream, _, _ in parent)
    assert [sequence for _, sequence, _ in forked] == [0, 1, 2, 3]
    assert len({(stream, sequence) for stream, sequence, _ in parent + forked}) == 10
    seeds = [seed for _, _, seed in parent + forked]
    assert len(set(seeds)) == 10 and not set(seeds) & {stream for stream, _, _ in parent + forked}


class Receiver:
    """A local stand-in for ingest's compact route: checks the request, then decodes with the codec."""

    def __init__(self, decode):
        self.decode = decode
        self.lock = threading.Lock()
        self.known = {}
        self.requests = []
        self.attempts = []
        self.batches = {}
        self.duplicates = 0
        self.records = []
        self.otlp_log_posts = 0
        self.log_records = []
        self.batch_route_answer = None
        # The answer to a batch that holds health records only, when set.
        self.health_answer = None
        self.unknown_once = False
        self.fail_after_store_once = False
        self.unavailable = False
        # Stalling: a batch request waits for ``release`` instead of being answered. ``stalled`` is
        # set once one is waiting, ``late`` once a stalled request has finally been answered.
        self.stall = False
        self.stalled, self.release, self.late = threading.Event(), threading.Event(), threading.Event()
        receiver = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def answer(self, status, headers=()):
                self.send_response(status)
                for name, value in headers:
                    self.send_header(name, value)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                return self.answer(*receiver.handle(self.path, self.headers, body))

        self.http = _LoopbackHTTPServer(("127.0.0.1", 0), Handler)
        self.http.daemon_threads = True
        self.endpoint = "http://127.0.0.1:%d" % self.http.server_address[1]
        threading.Thread(target=self.http.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True).start()

    def close(self):
        self.http.shutdown()
        self.http.server_close()

    def handle(self, path, headers, body):
        with self.lock:
            self.requests.append((path, headers.get("Content-Type"), headers.get("Content-Encoding")))
            unavailable, stall, answer = self.unavailable, self.stall, self.batch_route_answer
            health_answer = self.health_answer
        if headers.get("x-struct-ingest-key") != INGEST_KEY:
            return (401,)
        if unavailable:
            return (503,)
        if path != "/v1/observations/batches":
            if path == "/v1/logs":
                records = list(flat(ExportLogsServiceRequest.FromString(gzip.decompress(body))))
                with self.lock:
                    self.otlp_log_posts += 1
                    self.log_records.extend(records)
            return (200,)
        if answer is not None:
            return answer
        if health_answer is not None:
            otlp, *_ = self.decode(gzip.decompress(body), list(self.known.values()))
            names = [r["name"] for r in flat(ExportLogsServiceRequest.FromString(otlp))]
            if names and all(name.startswith("struct.observations.health") for name in names):
                return health_answer
        if headers.get("Content-Type") != "application/octet-stream" or headers.get("Content-Encoding") != "gzip":
            return (415,)
        if stall:
            self.stalled.set()
            assert self.release.wait(60), "the test never released the stalled request"
            self.late.set()
        raw = gzip.decompress(body)
        with self.lock:
            self.attempts.append(hashlib.sha256(body).hexdigest())
            if self.unknown_once:
                # Ingest could not read a definition yet: retryable, nothing stored.
                self.unknown_once = False
                return 503, [("x-struct-observation-error", "unknown-definition")]
            otlp, count, stream, sequence = self.decode(raw, list(self.known.values()))
            key = (stream, sequence)
            if key in self.batches:
                # The same identity must carry the same bytes on every attempt.
                assert self.batches[key] == hashlib.sha256(raw).digest()
                self.duplicates += 1
            else:
                self.batches[key] = hashlib.sha256(raw).digest()
                records = list(flat(ExportLogsServiceRequest.FromString(otlp)))
                assert len(records) == count
                self.records.extend(records)
            if self.fail_after_store_once:
                self.fail_after_store_once = False
                return (503,)
        return (200,)

    def values(self, key="value"):
        return sorted(record["attributes"][key][1] for record in self.records if key in record["attributes"])


LIVE = dict(max_records=8192, max_bytes=32 * 1024 * 1024, batch_records=256,
            schedule_delay_seconds=0.005, initial_backoff_seconds=0.02, retry_budget_seconds=10.0,
            attempt_timeout_seconds=5.0)


@pytest.fixture
def live(start):
    """A real SDK sending over HTTP to the stand-in receiver, through the real sender."""
    receiver = Receiver(decoder())
    start.collectors.append(receiver)

    def begin(**limits):
        session = start(limits=NativeLimits(**{**LIVE, **limits}), endpoint=receiver.endpoint, collect=False)
        # Rust delivery sends to the stand-in receiver itself.
        assert session.owner._native_events._routing is not None
        install = session.install

        def publish(artifacts, **changes):
            install(artifacts, **changes)
            receiver.known.update(session.known)  # The server stored them before the snapshot was visible.

        session.install = publish
        return session

    return begin, receiver


def test_delivery_continues_across_a_snapshot_change(live, app):
    begin, receiver = live
    session = begin()
    first, second = one_int(app, "value"), one_int(app, "status")
    session.install([first])
    with parent_span(101, 201):
        for value in range(1000, 1300):
            assert app.run(value) == value
    session.flush()
    native = session.settled()
    assert native["admitted"] == 300 and session.outcomes() == {"accepted": 300}
    assert len(receiver.batches) >= 2  # 256 records at most in one batch here.
    # A new publication renames the field: a new definition and a new encoding.
    session.install([second], revision=2)
    with parent_span(102, 202):
        for value in range(2000, 2064):
            assert app.run(value) == value
    session.flush()
    session.settled()
    assert session.outcomes() == {"accepted": 364}
    assert receiver.duplicates == 0 and receiver.otlp_log_posts == 0
    assert {r for r in receiver.requests if r[0] == "/v1/observations/batches"} == {
        ("/v1/observations/batches", "application/octet-stream", "gzip")}
    assert receiver.values("value") == list(range(1000, 1300))
    assert sorted(r["attributes"]["status"][1] for r in receiver.records if "status" in r["attributes"]) == list(range(2000, 2064))
    for record in receiver.records:
        (reference,) = json.loads(record["attributes"]["struct.capture.refs"][1])
        renamed = "status" in record["attributes"]
        assert reference["publication_revision"] == (2 if renamed else 1)
        assert reference["definition_id"] == (second if renamed else first)["definition_id"]
        assert record["trace"] == ((102 if renamed else 101).to_bytes(16), (202 if renamed else 201).to_bytes(8), 1)
    assert len({r["attributes"]["log.record.uid"][1] for r in receiver.records}) == 364
    # Public shutdown owns the path: later captures are refused, and the host call is untouched.
    session.instance.shutdown()
    assert app.run(5) == 5
    assert len(receiver.records) == 364


def test_an_unknown_definition_answer_is_retried_with_the_same_bytes(live, app):
    begin, receiver = live
    session = begin()
    session.install([one_int(app)])
    for value in range(10):
        assert app.run(value) == value
    session.flush()
    assert len(receiver.attempts) == 1
    # Ingest cannot read the definition yet, then accepts exactly what it was sent before.
    receiver.unknown_once = True
    for value in range(10, 30):
        assert app.run(value) == value
    session.flush()
    assert len(receiver.attempts) == 3 and receiver.attempts[1] == receiver.attempts[2]
    assert receiver.duplicates == 0
    # Ingest stores a batch but its answer is lost: the retry is the same batch with the same event IDs.
    receiver.fail_after_store_once = True
    for value in range(30, 40):
        assert app.run(value) == value
    session.flush()
    assert len(receiver.attempts) == 5 and receiver.attempts[3] == receiver.attempts[4]
    assert receiver.duplicates == 1
    session.settled()
    assert session.outcomes() == {"accepted": 40}
    assert receiver.values() == list(range(40))
    assert len({r["attributes"]["log.record.uid"][1] for r in receiver.records}) == 40


def test_shutdown_against_a_stalled_receiver_ends_inside_its_deadline(live, app):
    begin, receiver = live
    session = begin()
    session.install([one_int(app)])
    for value in range(4):
        assert app.run(value) == value
    session.flush()
    # From here the receiver holds every batch request without answering, until released.
    receiver.stall = True
    for value in range(100, 400):
        assert app.run(value) == value
    session.native.mark()
    assert receiver.stalled.wait(30), "no batch request reached the receiver"
    # The first request is on the wire and unanswered; the rest is queued behind it.
    started = time.monotonic()
    drain(session.native, 0.3)
    elapsed = time.monotonic() - started
    # The receiver would hold the request for a minute and the sender's own attempt would give up
    # after five seconds. Shutdown waited for neither: it asked for 0.3 seconds, and the rest is
    # a scheduling allowance.
    assert elapsed < 1, elapsed
    assert not receiver.late.is_set()
    native = session.settled()
    before = session.outcomes()
    assert before == {"accepted": 4, "shutdown_abandoned": 300}, before
    delivered = session.native.delivery_stats()
    # The batches on the wire may have been stored; that is reported, not hidden. Each of the
    # two Rust senders can have one there (256 records at most each here).
    assert 0 < delivered.get("acceptance_unknown", 0) <= 300, delivered
    receiver.release.set()
    assert receiver.late.wait(30)
    # A response that arrives after shutdown changes nothing and releases nothing twice.
    assert session.outcomes() == before and session.settled() == native


@pytest.mark.parametrize("status", [404, 405, 415])
def test_a_receiver_without_the_batch_route_ends_event_capture_for_the_process(live, app, status):
    """A final answer that means "no such route" loses that batch, as any final refusal does, and
    then every later event is refused and counted `compact_off`, with one health condition saying
    why. Nothing turns the native queue back on. (Records already queued when the answer comes are
    refused the same way: here they all fit in the one batch.)"""
    begin, receiver = live
    session = begin()
    session.install([one_int(app)])
    receiver.batch_route_answer = (status,)
    for value in range(5):
        assert app.run(value) == value
    session.flush()
    assert session.outcomes() == {"rejected": 5}
    native = session.settled()
    assert (native["admitted"], native["disabled"]) == (5, 1)
    assert session.native.compact_off_reason() == "route_missing"
    # Even if the route appears later, this process does not go back to it.
    receiver.batch_route_answer = None
    for value in range(5, 25):
        assert app.run(value) == value
    session.owner.tick()
    session.flush()
    native = session.settled()
    assert (native["admitted"], native["compact_off"]) == (5, 20)
    # The events' outcomes (a health record may also have been accepted on the logs route).
    outcomes = session.outcomes()
    assert (outcomes.get("rejected"), outcomes.get("compact_off")) == (5, 20)
    assert not [r for r in receiver.log_records if r["name"] == "compact.point"]
    # The refusal is reported where every export refusal is: by outcome, with the status as its cause.
    _, exported = _export_counts(session.native.stats(), session.native.delivery_stats())
    assert exported[f"{status}"] == 5
    # The condition that says why is reported. Health never changes path once the native queue
    # has taken a pass, so with that queue off it can't be sent: it is retained.
    entry = session.owner.health._entries["process:events_delivery"]
    assert entry.condition.code == "batch_route_missing"


@pytest.mark.parametrize("status", [404, 405, 415])
def test_a_health_batch_without_the_batch_route_ends_event_capture_while_data_is_held(live, app, status):
    """The health sender meets the missing route first, while the data sender holds a batch the
    receiver has not answered. Compact delivery stops for the process just as when a data batch
    meets it: later events are refused and counted `compact_off`, and health is not sent another
    way. The held batch still gets its own outcome, and shutdown leaves nothing queued."""
    begin, receiver = live
    session = begin()
    session.install([one_int(app)])
    receiver.stall = True
    receiver.health_answer = (status,)
    assert app.run(1) == 1
    assert receiver.stalled.wait(10)
    session.owner.health.report("binding:held", code="parameter_not_found", observation_id="held")
    session.owner.tick()
    until = time.monotonic() + 10
    while session.native.compact_off_reason() != "route_missing":
        assert time.monotonic() < until, "the health batch's answer did not stop compact delivery"
        time.sleep(0.02)
    for value in range(2, 6):
        assert app.run(value) == value
    session.owner.tick()
    receiver.release.set()
    assert receiver.late.wait(10)
    session.flush()
    session.instance.shutdown()
    native = session.settled()
    assert (native["admitted"], native["compact_off"]) == (1, 4)
    assert session.outcomes() == {"accepted": 1, "compact_off": 4}
    assert receiver.values() == [1]
    lane = health_outcomes(session.native)
    assert set(lane) == {"rejected"} and lane["rejected"] == native["health_admitted"]
    assert receiver.otlp_log_posts == 0 and not receiver.log_records


def test_a_health_batch_refused_after_accepted_data_is_the_latest_delivery_answer(live, app):
    """The configuration request's delivery status counts the health sender's answers with the
    data sender's: a health batch refused after data was accepted reports `latest=failure`."""
    begin, receiver = live
    session = begin()
    session.install([one_int(app)])
    assert app.run(1) == 1
    session.flush()
    assert session.outcomes() == {"accepted": 1}
    receiver.health_answer = (400,)
    session.owner.health.report("binding:held", code="parameter_not_found", observation_id="held")
    session.owner.tick()
    session.flush()
    assert health_outcomes(session.native).get("rejected", 0) >= 1
    header = session.owner._native_events.delivery_header()
    assert "failure=http_400" in header and "latest=failure" in header, header


def test_a_refused_batch_is_only_that_batch(live, app):
    """A 400 or 413 from the route is about one batch's content. The next batch is still compact."""
    begin, receiver = live
    session = begin()
    session.install([one_int(app)])
    for status, error in ((400, "malformed-batch"), (413, "limit-exceeded")):
        receiver.batch_route_answer = (status, [("x-struct-observation-error", error)])
        assert app.run(status) == status
        session.flush()
    receiver.batch_route_answer = None
    for value in range(3):
        assert app.run(value) == value
    session.flush()
    native = session.settled()
    assert (native["admitted"], native["disabled"]) == (5, 0)
    assert session.outcomes() == {"rejected": 2, "accepted": 3}
    assert receiver.values() == [0, 1, 2] and receiver.otlp_log_posts == 0


def test_an_outage_ends_as_retry_exhausted_and_later_records_deliver(live, app):
    begin, receiver = live
    session = begin(retry_budget_seconds=0.6)
    session.install([one_int(app)])
    receiver.unavailable = True
    for value in range(20):
        assert app.run(value) == value
    # A flush that cannot finish says so, within its deadline, and keeps the records owned.
    started = time.monotonic()
    assert not session.native.wait(session.native.mark(), 0.2)
    assert time.monotonic() - started < 0.6
    assert session.owner._native_events.budget.outstanding()[0] == 20
    # The retry budget then ends the batch with a truthful outcome; nothing stays reserved.
    session.flush()
    session.settled()
    assert session.outcomes() == {"retry_exhausted": 20}
    receiver.unavailable = False
    for value in range(20, 40):
        assert app.run(value) == value
    session.flush()
    session.settled()
    assert session.outcomes() == {"retry_exhausted": 20, "accepted": 20}
    assert receiver.values() == list(range(20, 40))
