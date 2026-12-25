"""Native Observation metrics end to end: public init -> snapshot
``encodings`` by output -> native adds on the caller's thread -> the controller's swap -> Rust
delivery of metric point batches -> the codec's OTLP metrics rebuild, as the consumer does it.
"""

import gzip
import hashlib
import json
import math
import os
import time

import pytest
from opentelemetry.proto.collector.metrics.v1.metrics_service_pb2 import ExportMetricsServiceRequest
from struct_sdk_native import sil

from struct_sdk._observations.native_events import SIGNAL_OBSERVATION_BATCHES
from struct_sdk._observations.self_metrics import _export_counts

from .test_observation_compact_events import encoding_block, one_int
from .test_observation_compact_events import live as live  # noqa: F401 - fixture
from .test_observation_compact_events import start as start  # noqa: F401 - fixture
from .test_observation_events_native import counting_consumer, event_items
from .test_observation_outputs_native import app as app  # noqa: F401 - fixture
from .test_observation_spans_native import span_items, span_on, spans

from struct_sdk_native import _native  # noqa: E402 - the compact tests skip without the module

INSTRUMENTS = {
    "counter": ("delta", True),
    "up_down_counter": ("cumulative", False),
    "gauge": ("cumulative", False),
    "histogram": ("delta", False),
}


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def metric_encoding(instrument, name, unit, fields, static=()):
    """The server's metric encoding for one output (``encoding/v1/metric-*``)."""
    temporality, monotonic = INSTRUMENTS[instrument]
    return {
        "version": 1, "kind": "metric", "instrument": instrument, "name": name.lower(), "unit": unit,
        "temporality": temporality, "monotonic": monotonic,
        "fields": [{"name": key, "type": kind} for key, kind in fields],
        "static": list(static),
    }


def compiled(definition):
    return json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)


def metrics_artifact(app, metrics):
    return compiled({
        "target": {"module": app.__name__, "symbol": "run"},
        "at": {"event": "return"},
        "capture": {"value": {"read": "result", "type": "int"}},
        "emit": {"metrics": metrics},
    })


def items_for(artifact, encodings):
    """The record's ``encodings`` list: one item per metric output, in output order."""
    paths = {output["action_path"]: output["output_id"] for output in artifact["outputs"]}
    return [
        {"output": paths[f"/emit/metrics/{index}"], "id": hashlib.sha256(canonical(e).encode()).hexdigest(), "definition": e}
        for index, e in enumerate(encodings)
    ]


def metric_points(session, known, timeout=10.0):
    """Every metric point delivered so far, rebuilt with the codec, as (name, kind, point)."""
    until = time.monotonic() + timeout
    while True:
        found = []
        for signal, body in list(session.sent):
            if signal != SIGNAL_OBSERVATION_BATCHES:
                continue
            raw = gzip.decompress(body)
            try:
                requests, count, _, _ = _native.decode_metric_batch(raw, known)
            except ValueError:
                continue  # An event batch.
            total = 0
            for encoded in requests:
                request = ExportMetricsServiceRequest.FromString(encoded)
                for resource in request.resource_metrics:
                    for scope in resource.scope_metrics:
                        for metric in scope.metrics:
                            kind = metric.WhichOneof("data")
                            for point in getattr(metric, kind).data_points:
                                total += 1
                                found.append((metric.name, kind, scope.scope.name, metric, point))
            assert total == count
        if found or time.monotonic() >= until:
            return found
        time.sleep(0.05)


def bucket_index(value, scale):
    """OpenTelemetry's base-2 exponential bucket of a positive value: bucket ``i`` holds
    ``(2^(i/2^scale), 2^((i+1)/2^scale)]``, so an exact power of two tops the bucket below."""
    mantissa, exponent = math.frexp(value)
    if mantissa == 0.5:
        return ((exponent - 1) << scale) - 1 if scale > 0 else ((exponent - 1) - 1) >> -scale
    if scale <= 0:
        return (exponent - 1) >> -scale
    return math.floor(math.log(value) * (2**scale) / math.log(2))


def finest_scale(values, size=160):
    """The scale OpenTelemetry settles at: the finest from 20 whose buckets for ``values`` fit ``size``."""
    scale = 20
    while bucket_index(max(values), scale) - bucket_index(min(values), scale) >= size:
        scale -= 1
    return scale


def attributes(point):
    return {item.key: getattr(item.value, item.value.WhichOneof("value")) for item in point.attributes}


def test_every_instrument_aggregates_natively_and_arrives_as_todays_otlp(start, app, monkeypatch):
    calls = counting_consumer(monkeypatch)
    session = start()
    metrics = [
        {"type": "counter", "name": "Calls", "unit": "{call}", "value": 1,
         "attributes": {"n": {"field": "value"}, "region": "eu"}},
        {"type": "up_down_counter", "name": "inflight", "unit": "{call}", "value": {"field": "value"}},
        {"type": "gauge", "name": "last.value", "unit": "1", "value": {"field": "value"}},
        {"type": "histogram", "name": "result.size", "unit": "By", "value": {"field": "value"}},
    ]
    artifact = metrics_artifact(app, metrics)
    encodings = [
        metric_encoding("counter", "Calls", "{call}", [("n", "int")], [{"name": "region", "type": "string", "value": "eu"}]),
        metric_encoding("up_down_counter", "inflight", "{call}", []),
        metric_encoding("gauge", "last.value", "1", []),
        metric_encoding("histogram", "result.size", "By", []),
    ]
    known = [canonical(e).encode() for e in encodings]
    session.install([artifact], compact=False)
    assert len(session.owner._installer.bindings()) == 1
    assert not session.owner._metric_keys
    assert app.run(42) == 42
    calls.clear()  # The unencoded point may reach the no-op consumer.
    session.install([artifact], revision=2, encodings={artifact["definition_id"]: items_for(artifact, encodings)})
    assert session.stats()["output_binding_aliases"] == 1
    values = (0, 1, 1, 2, 7, 12)
    for value in values:
        assert app.run(value) == value
    # Nothing reached Python: every action was a metric, added natively.
    assert calls == []
    assert session.native.collect_metrics(5)
    found = metric_points(session, known)
    by_name = {}
    for name, kind, scope, metric, point in found:
        by_name.setdefault(name, []).append((kind, scope, metric, point))

    counter = by_name["calls"]
    assert {kind for kind, *_ in counter} == {"sum"}
    sums = {attributes(point)["n"]: point.as_int for _, _, _, point in counter}
    assert sums == {0: 1, 1: 2, 2: 1, 7: 1, 12: 1}
    _, scope, metric, point = counter[0]
    assert scope == "struct.capture" and metric.unit == "{call}"
    assert metric.sum.is_monotonic and metric.sum.aggregation_temporality == 1  # delta
    assert attributes(point)["region"] == "eu"
    assert 0 < point.start_time_unix_nano <= point.time_unix_nano

    [(_, _, metric, point)] = by_name["inflight"]
    assert point.as_int == 23 and metric.sum.aggregation_temporality == 2 and not metric.sum.is_monotonic

    [(kind, _, _, point)] = by_name["last.value"]
    assert kind == "gauge" and point.as_int == 12 and point.start_time_unix_nano == 0

    # A histogram is OpenTelemetry's base-2 exponential histogram: no bucket edges, zeros apart.
    [(kind, _, metric, point)] = by_name["result.size"]
    assert kind == "exponential_histogram" and metric.unit == "By"
    assert metric.exponential_histogram.aggregation_temporality == 1  # delta
    assert (point.count, point.sum, point.min, point.max, point.zero_count) == (6, 23, 0, 12, 1)
    positive = [value for value in values if value > 0]
    assert point.scale == finest_scale(positive)
    expected = {}
    for value in positive:
        index = bucket_index(value, point.scale)
        expected[index] = expected.get(index, 0) + 1
    counts = point.positive.bucket_counts
    got = {point.positive.offset + i: count for i, count in enumerate(counts) if count}
    assert got == expected and sum(counts) == len(positive)
    assert not point.negative.bucket_counts
    assert 0 < point.start_time_unix_nano <= point.time_unix_nano


def test_a_second_interval_carries_cumulative_series_and_starts_deltas_at_the_previous_collection(start, app):
    session = start()
    artifact = metrics_artifact(app, [
        {"type": "counter", "name": "calls", "unit": "1", "value": 1},
        {"type": "up_down_counter", "name": "level", "unit": "1", "value": {"field": "value"}},
    ])
    encodings = [metric_encoding("counter", "calls", "1", []), metric_encoding("up_down_counter", "level", "1", [])]
    known = [canonical(e).encode() for e in encodings]
    session.install([artifact], encodings={artifact["definition_id"]: items_for(artifact, encodings)})
    app.run(3)
    assert session.native.collect_metrics(5)
    first = metric_points(session, known)
    assert {name for name, *_ in first} == {"calls", "level"}
    session.sent.clear()
    app.run(4)
    assert session.native.collect_metrics(5)
    second = {name: point for name, _, _, _, point in metric_points(session, known)}
    first_by = {name: point for name, _, _, _, point in first}
    assert second["calls"].as_int == 1
    # A delta point after the first starts where the previous collection ended.
    assert second["calls"].start_time_unix_nano == first_by["calls"].time_unix_nano
    # The up-down counter's total carries, from its first measurement.
    assert second["level"].as_int == 7
    assert second["level"].start_time_unix_nano == first_by["level"].start_time_unix_nano


def test_a_metric_with_another_kind_under_a_name_in_use_refuses_the_binding(start, app):
    session = start()
    first = metrics_artifact(app, [{"type": "counter", "name": "shared", "unit": "1", "value": 1}])
    second = metrics_artifact(app, [{"type": "gauge", "name": "shared", "unit": "1", "value": 1}])
    one = metric_encoding("counter", "shared", "1", [])
    other = metric_encoding("gauge", "shared", "1", [])
    native = session.native
    entry = lambda artifact, encoding: (  # noqa: E731
        1, "obs-" + artifact["definition_id"], "member",
        json.dumps({"kind": "definition", "artifact": artifact, "encodings": items_for(artifact, [encoding])}).encode(),
    )
    assert native.register_metrics([entry(first, one)]) == [(1, 0, 0)]
    assert native.register_metrics([entry(second, other)]) == [(0, 1, 0)]


def test_a_partially_refused_metric_rolls_back_its_span_and_event_and_retries(start, app):
    session = start()
    metrics = [{"type": "counter", "name": name, "unit": "1", "value": 1} for name in ("accepted", "shared")]
    artifact = span_on(app, "run", rules=[{
        "at": {"event": "return"}, "emit": {"event": {"name": "mixed.done"}, "metrics": metrics},
    }])
    encodings = [metric_encoding("counter", name, "1", []) for name in ("accepted", "shared")]
    paths = {output["action_path"]: output["output_id"] for output in artifact["outputs"]}
    events = event_items(artifact)
    items = span_items(artifact) + events + [
        {"output": paths[f"/on/0/emit/metrics/{i}"], "id": hashlib.sha256(canonical(e).encode()).hexdigest(),
         "definition": e}
        for i, e in enumerate(encodings)
    ]

    def reserve_gauge(name):
        # An independent holder of the same name but a different kind, outside the installer's
        # generation. Checking the other name after refusal proves its partial registration was removed.
        blocker = metrics_artifact(app, [{"type": "gauge", "name": name, "unit": "1", "value": 1}])
        encoding = metric_encoding("gauge", name, "1", [])
        record = {"kind": "definition", "artifact": blocker, "encodings": items_for(blocker, [encoding])}
        key = (1, "gauge-" + name, "member")
        assert session.native.register_metrics([(*key, json.dumps(record).encode())]) == [(1, 0, 0)]
        return key

    blocker = reserve_gauge("shared")
    session.known.update((item["id"], canonical(item["definition"]).encode()) for item in events)
    with pytest.raises(RuntimeError, match="output binding refused"):
        session.install([artifact], encodings={artifact["definition_id"]: items})
    assert session.native.layouts() == 0
    assert session.stats()["output_binding_aliases"] == 0
    assert not session.owner._span_members and not session.owner._metric_keys
    assert app.run(0) == 0 and session.stats()["spans_started"] == 0
    # The accepted metric was removed along with the refused one, including the name reservation.
    session.native.unregister_metrics(*reserve_gauge("accepted"))
    session.native.unregister_metrics(*blocker)
    session.owner.tick()  # Retry the same received configuration.
    assert app.run(7) == 7
    [span] = spans(session)
    assert span["contributions"][0]["fields"] == [7]
    assert session.native.collect_metrics(5)
    found = metric_points(session, [canonical(e).encode() for e in encodings])
    assert sorted((name, point.as_int) for name, *_, point in found) == [("accepted", 1), ("shared", 1)]
    session.flush()
    names = [record["name"] for _, record in session.records()]
    assert names.count("mixed.done") == 1


def test_retained_signal_bindings_count_against_capacity_until_capture_releases(start, app):
    from threading import Event, Thread

    from opentelemetry import trace

    session = start()
    owner = session.owner
    lower_limits = getattr(_native, "_installer_binding_limits", None)
    if lower_limits is None:
        if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER"):
            pytest.fail("native binding allowance test surface is missing")
        pytest.skip("needs the adapter test surface")
    lower_limits(session.native, 2, 64 * 1024 * 1024)
    metric = {"type": "counter", "name": "shared", "unit": "1", "value": 1}
    native = span_on(app, "run", rules=[{
        "at": {"event": "return"}, "emit": {"metrics": [metric]},
    }])
    mixed = span_on(app, "run", rules=[{
        "at": {"event": "return"}, "emit": {"event": {"name": "mixed.done"}, "metrics": [metric]},
    }])
    encoding = metric_encoding("counter", "shared", "1", [])
    encodings = {
        artifact["definition_id"]: [*span_items(artifact), *event_items(artifact), {
            "output": next(o["output_id"] for o in artifact["outputs"]
                           if o["action_path"] == "/on/0/emit/metrics/0"),
            "id": hashlib.sha256(canonical(encoding).encode()).hexdigest(), "definition": encoding,
        }]
        for artifact in (native, mixed)
    }
    entered, resume = Event(), Event()

    class SlowParent:
        @property
        def __class__(self):
            return trace.NonRecordingSpan

        def get_span_context(self):
            entered.set()
            assert resume.wait(10)
            return trace.SpanContext(0x1234, 0x56, False, trace.TraceFlags(1))

    def call():
        with trace.use_span(SlowParent()):
            assert app.run(1) == 1

    def replace(revision, artifact=native):
        session.install([artifact], revision=revision, encodings=encodings, memberships=[{
            "definitionId": artifact["definition_id"], "token": f"member-{revision}",
            "owner": {"kind": "baseline"}, "retirementGeneration": 0,
        }])

    replace(1)
    record_size = len(session.config.definitions[native["definition_id"]])
    worker = Thread(target=call)
    try:
        worker.start()
        assert entered.wait(5)
        assert owner.lifecycle.drain()["in_flight"] == 1
        replace(2, mixed)
        mixed_size = len(session.config.definitions[mixed["definition_id"]])
        assert session.native.layouts() == 1
        assert session.stats()["output_bindings"] == 2
        for revision in (3, 4, 5):
            with pytest.raises(RuntimeError, match="output binding refused"):
                replace(revision)
            stats = session.stats()
            assert stats["output_binding_aliases"] == 2
            assert stats["output_binding_bytes"] == record_size + mixed_size
        assert session.stats()["output_bindings"] == 2
    finally:
        resume.set()
        worker.join(10)
    assert not worker.is_alive()
    owner.tick()
    assert owner._installer.retired == 0
    assert session.stats()["output_binding_aliases"] == 1
    assert session.stats()["output_binding_bytes"] == record_size
    assert session.native.layouts() == 0
    assert app.run(7) == 7
    assert any(s["contributions"][0]["fields"] == [7] for s in spans(session, count=2))
    assert session.native.collect_metrics(5)
    assert any(name == "shared" and point.as_int >= 1
               for name, *_, point in metric_points(session, [canonical(encoding).encode()]))
    # A different kind can take the old instrument name once every counter alias is gone.
    gauge = metrics_artifact(app, [{"type": "gauge", "name": "shared", "unit": "1", "value": 7}])
    gauge_encoding = metric_encoding("gauge", "shared", "1", [])
    session.install([gauge], revision=6, encodings={gauge["definition_id"]: items_for(gauge, [gauge_encoding])})
    assert session.stats()["output_binding_aliases"] == 1


def test_metric_points_are_counted_apart_from_log_records(start, app):
    """Delivery counts metric points under their own outcomes: the log counts, and so the
    ``otel.sdk.*.log.*`` self-metrics, never include them."""
    session = start()
    artifact = metrics_artifact(app, [{"type": "counter", "name": "calls", "unit": "1", "value": 1,
                                       "attributes": {"n": {"field": "value"}}}])
    encodings = [metric_encoding("counter", "calls", "1", [("n", "int")])]
    session.install([artifact], encodings={artifact["definition_id"]: items_for(artifact, encodings)})
    for value in range(8):
        assert app.run(value) == value
    assert session.native.collect_metrics(5)
    assert len(metric_points(session, [canonical(encodings[0]).encode()])) == 8
    until = time.monotonic() + 10
    while not session.native.delivery_stats().get("point_outcomes") and time.monotonic() < until:
        time.sleep(0.05)
    delivered = session.native.delivery_stats()
    assert delivered["point_outcomes"].get(("accepted", ""), 0) >= 8
    processed, _ = _export_counts(session.native.stats(), delivered)
    # Only events delivered (none here) and health records count as processed logs.
    logs = sum(processed.values())
    health = sum(delivered.get("health", {}).get("outcomes", {}).values())
    assert logs == sum(delivered["outcomes"].values()) + health
    assert sum(delivered["outcomes"].values()) < 8


def test_metric_points_lost_are_never_counted_as_log_records():
    """Native counts metric points lost to `encode_failed` or `shutdown_abandoned` apart from
    events (the trailer adds them back): the log counts read only the event counters."""
    stats = {"encode_failed": 0, "metric_encode_failed": 8, "shutdown_abandoned": 2, "metric_shutdown_abandoned": 3}
    processed, exported = _export_counts(stats, {})
    assert processed == {"shutdown_abandoned": 2}
    assert exported == {}


def test_health_lane_records_count_as_log_records_with_their_own_outcomes():
    """The health lane's refusals and its sender's outcomes count as log records, beside the
    ring's: a refusal as a processor loss, an unencodable record as reaching export and failing
    there, and each delivered batch's records by its answer."""
    stats = {"queue_full": 1, "health_queue_full": 2, "health_after_shutdown": 1, "health_encode_failed": 1}
    delivered = {
        "outcomes": {("accepted", ""): 4},
        "health": {"outcomes": {("accepted", ""): 3, ("retry_exhausted", "503"): 2}},
    }
    processed, exported = _export_counts(stats, delivered)
    assert processed == {"queue_full": 3, "after_shutdown": 1, "": 10}
    assert exported == {"accepted": 7, "503": 2, "encode_failed": 1}


def test_metrics_that_cannot_run_keep_the_binding_and_report_on_their_observation(start, app):
    """A process whose compact ring cannot run keeps the binding for its other outputs, counts
    the metrics ``metrics_unavailable`` and reports that health condition on the Observation."""
    session = start()
    owner = session.owner
    session.native.disable_compact()
    artifact = metrics_artifact(app, [{"type": "counter", "name": "calls", "unit": "1", "value": 1}])
    encodings = [metric_encoding("counter", "calls", "1", [])]
    session.install([artifact], encodings={artifact["definition_id"]: items_for(artifact, encodings)})
    assert app.run(1) == 1
    conditions = {
        key: entry.condition for key, entry in owner.health._entries.items() if key.startswith("metrics:")
    }
    [(key, condition)] = conditions.items()
    assert (condition.code, condition.reason) == ("metrics_unavailable", "incompatible")
    assert key == "metrics:" + condition.observation_id and condition.observation_id
    assert session.stats()["metrics_unavailable"] == 1
    # The binding stands: the Observation is installed, not refused.
    assert owner.lifecycle.reason is None
    # Withdrawn, its condition no longer applies: recovered, so it neither repeats nor holds one
    # of the reporter's conditions.
    session.install([])
    left = owner.health._entries.get(key)
    # Recovered: still held as cleared, or already sent as recovered and dropped by the pass.
    assert left is None or left.condition.cleared
    assert not owner._metrics_reported


def test_a_failed_activation_after_metrics_register_raises_its_own_error(start, app, monkeypatch):
    """The rollback unbinds what the slice registered: the metric count never takes the place of
    that list, so the activation's own refusal is what surfaces."""
    from struct_sdk_native.lifecycle import Lifecycle

    session = start()
    monkeypatch.setattr(Lifecycle, "activate", lambda self, prepared: False)
    artifact = metrics_artifact(app, [{"type": "counter", "name": "calls", "unit": "1", "value": 1}])
    encodings = [metric_encoding("counter", "calls", "1", [])]
    # The pass raises the refusal itself (before the fix, the rollback raised a TypeError instead).
    with pytest.raises(RuntimeError, match="native installation refused"):
        session.install([artifact], encodings={artifact["definition_id"]: items_for(artifact, encodings)})
    assert session.stats()["output_binding_aliases"] == 0
    assert not session.owner._metric_keys


def test_metric_tracking_follows_the_memberships_left(start, app):
    """An Observation whose last metric membership is replaced by an event one stops being
    tracked for metrics, so its condition is recovered and a later tier stop names it no more."""
    session = start()
    owner = session.owner
    artifact = metrics_artifact(app, [{"type": "counter", "name": "calls", "unit": "1", "value": 1}])
    encodings = [metric_encoding("counter", "calls", "1", [])]
    session.install([artifact], encodings={artifact["definition_id"]: items_for(artifact, encodings)})
    assert owner._metric_observations == {"work"}
    owner._metrics_reported.add("work")  # As if its metrics had been unavailable before.
    owner.health.report("metrics:work", code="metrics_unavailable", reason="incompatible", observation_id="work")
    event = one_int(app)
    session.install([event], encodings={event["definition_id"]: encoding_block(event)})
    assert not owner._metric_observations and not owner._metrics_reported
    left = owner.health._entries.get("metrics:work")
    assert left is None or left.condition.cleared


def test_an_open_paired_invocation_keeps_its_metrics_through_a_definition_edit(start, app):
    """A paired invocation admitted under the old definition ends after an edit retired that
    binding: its return metric still adds, under the key it was admitted with."""
    import threading

    session = start()

    def paired(name):
        artifact = compiled({
            "target": {"module": app.__name__, "symbol": "run"},
            "start": {"at": {"event": "enter"}, "capture": {"v": {"read": "args['value']", "type": "int"}}},
            "end": {"events": ["return", "unwind"]},
            "on": [{"at": {"event": "return"}, "capture": {},
                    "emit": {"metrics": [{"type": "counter", "name": name, "unit": "1", "value": 1,
                                          "attributes": {"v": {"field": "v"}}}]}}],
        })
        encoding = metric_encoding("counter", name, "1", [("v", "int")])
        [output] = [o["output_id"] for o in artifact["outputs"] if o["action_path"] == "/on/0/emit/metrics/0"]
        item = {"output": output, "id": hashlib.sha256(canonical(encoding).encode()).hexdigest(), "definition": encoding}
        return artifact, encoding, item

    first, first_encoding, first_item = paired("paired.calls")
    session.install([first], encodings={first["definition_id"]: [first_item]})
    entered, release = threading.Event(), threading.Event()

    def body():
        entered.set()
        assert release.wait(10)

    worker = threading.Thread(target=lambda: app.run(7, body))
    worker.start()
    assert entered.wait(10)
    # The edit replaces the membership; the old binding retires while the call is still open.
    second, second_encoding, second_item = paired("other.calls")
    session.install([second], encodings={second["definition_id"]: [second_item]})
    session.owner.tick()
    release.set()
    worker.join(10)
    assert session.native.collect_metrics(5)
    known = [canonical(first_encoding).encode(), canonical(second_encoding).encode()]
    found = [(name, attributes(point), point.as_int) for name, *_, point in metric_points(session, known)]
    assert ("paired.calls", {"v": 7}, 1) in found, found


def test_republishing_around_an_open_paired_call_holds_back_only_its_own_key(start, app, monkeypatch):
    """Only the key a still-open call was admitted under keeps its native metrics past its unbind;
    the keys of later publications, which admitted nothing, are released at once. Its outputs are
    all native, so the call never reaches the Python consumer: native code keeps the key."""
    import threading

    calls = counting_consumer(monkeypatch)
    session = start()
    artifact = compiled({
        "target": {"module": app.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}, "capture": {"v": {"read": "args['value']", "type": "int"}}},
        "end": {"events": ["return", "unwind"]},
        "on": [{"at": {"event": "return"}, "capture": {},
                "emit": {"metrics": [{"type": "counter", "name": "paired.calls", "unit": "1", "value": 1,
                                      "attributes": {"v": {"field": "v"}}}]}}],
    })
    encoding = metric_encoding("counter", "paired.calls", "1", [("v", "int")])
    [output] = [o["output_id"] for o in artifact["outputs"] if o["action_path"] == "/on/0/emit/metrics/0"]
    items = {artifact["definition_id"]: [
        {"output": output, "id": hashlib.sha256(canonical(encoding).encode()).hexdigest(), "definition": encoding}
    ]}
    session.install([artifact], encodings=items)
    entered, release = threading.Event(), threading.Event()

    def body():
        entered.set()
        assert release.wait(20)

    worker = threading.Thread(target=lambda: app.run(3, body))
    worker.start()
    assert entered.wait(10)
    native = session.native
    assert native.stats()["open_invocation_keys"] == 1
    assert calls == [], "an all-native pair makes no Python call"
    definition = artifact["definition_id"]

    def overlay(revision):
        # A temporary overlay of the same definition on the same function: adding or removing it
        # republishes the target, so the baseline binding comes back under a new key each time.
        return [
            {"kind": "overlay", "overlayId": "temporary", "revision": revision,
             "expiresAt": "2099-01-01T00:00:00Z", "expiryGeneration": 1},
            {"kind": "observation", "observationId": "probe", "incarnation": "inc", "enabled": True,
             "stopSerial": 0, "baselineRevision": revision,
             "memberships": [{"definitionId": definition, "token": "member-overlay", "retirementGeneration": 0,
                              "owner": {"kind": "overlay", "overlayId": "temporary"}}]},
        ]

    for revision in range(2, 12):
        session.install([artifact], encodings=items, revision=revision,
                        overlays=overlay(revision) if revision % 2 else [])
        session.owner.tick()
    # Only the open call's key is held back; every later key was released at once.
    stats = native.stats()
    assert stats["open_invocation_keys"] == 1 and stats["deferred_unregistrations"] <= 1
    release.set()
    worker.join(10)
    stats = native.stats()
    assert stats["open_invocation_keys"] == 0 and stats["deferred_unregistrations"] == 0
    assert session.native.collect_metrics(5)
    found = [(name, attributes(point), point.as_int)
             for name, *_, point in metric_points(session, [canonical(encoding).encode()])]
    assert ("paired.calls", {"v": 3}, 1) in found, found


def test_an_exit_with_the_handoff_still_full_returns_on_time_and_counts_each_loss_once(live, app):
    """The data sender hangs on an unanswered request, so the next interval stays in the handoff
    slot and the last one can't be swapped in: shutdown gives up at its deadline. The batch in
    flight is counted by delivery (`point_outcomes`), the set left in the handoff and the interval
    never swapped by the queue (`metric_shutdown_abandoned`), each once."""
    begin, receiver = live
    session = begin()
    session.instance._shutdown_timeout_seconds = 2.0
    artifact = metrics_artifact(app, [{"type": "counter", "name": "calls", "unit": "1", "value": 1}])
    encodings = [metric_encoding("counter", "calls", "1", [])]
    session.install([artifact], encodings={artifact["definition_id"]: items_for(artifact, encodings)})
    native = session.native
    receiver.stall = True
    try:
        # One interval, taken by the data sender, which then hangs in its request.
        assert app.run(1) == 1
        assert native.collect_metrics(5)
        until = time.monotonic() + 10
        while native.delivery_stats()["attempts"] < 1:
            assert time.monotonic() < until, "no sender took the interval"
            time.sleep(0.02)
        # A second interval goes into the handoff slot, which no sender is free to take.
        assert app.run(2) == 2
        assert native.collect_metrics(5)
        # The last is measured, but the slot is still full at exit.
        assert app.run(3) == 3
        began = time.monotonic()
        session.instance.shutdown()
        # The caller's wait is bounded by the deadline; the runtime finishes its own shutdown on
        # its executor and settles delivery's accounting there.
        assert time.monotonic() - began < 4.0
        until = time.monotonic() + 10
        while not native.delivery_stats().get("point_outcomes") and time.monotonic() < until:
            time.sleep(0.05)
        stats, delivered = native.stats(), native.delivery_stats()
        assert stats["metric_shutdown_abandoned"] == 2
        assert delivered["point_outcomes"] == {("shutdown_abandoned", ""): 1}
    finally:
        receiver.release.set()


def test_an_unsampled_span_leaves_its_definitions_metrics_counted(start, app):
    """A tracer's sampling never decides Observation outputs: with Struct's own tracer sampling
    nothing, a paired definition's return metric still adds natively and arrives."""
    from opentelemetry.sdk.trace.sampling import ALWAYS_OFF

    session = start()
    session.instance._tracer_provider.sampler = ALWAYS_OFF
    artifact = compiled({
        "target": {"module": app.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}, "capture": {}},
        "end": {"events": ["return", "unwind"]},
        "emit": {"span": {"name": "observed.run", "kind": "internal", "parent": "current"}},
        "on": [{"at": {"event": "return"}, "capture": {"value": {"read": "result", "type": "int"}},
                "emit": {"metrics": [{"type": "histogram", "name": "observed.value", "unit": "1",
                                      "value": {"field": "value"}}]}}],
    })
    encoding = metric_encoding("histogram", "observed.value", "1", [])
    [output] = [o["output_id"] for o in artifact["outputs"] if o["action_path"] == "/on/0/emit/metrics/0"]
    items = [{"output": output, "id": hashlib.sha256(canonical(encoding).encode()).hexdigest(), "definition": encoding}]
    session.install([artifact], encodings={artifact["definition_id"]: items})
    for value in (2, 5):
        assert app.run(value) == value
    assert session.native.collect_metrics(5)
    [(name, kind, _, _, point)] = metric_points(session, [canonical(encoding).encode()])
    assert (name, kind, point.count, point.sum) == ("observed.value", "exponential_histogram", 2, 7)


def test_metrics_stop_with_the_compact_tier_and_their_observation_reports_it(live, app):
    """A receiver with no batch route (a final 404) stops the compact tier for the process: after
    the batch already handed over, nothing more is added or swapped, each further measurement is
    counted `metrics_unavailable`, and the Observation reports that condition on the next pass."""
    begin, receiver = live
    session = begin()
    artifact = metrics_artifact(app, [{"type": "counter", "name": "calls", "unit": "1", "value": 1}])
    encodings = [metric_encoding("counter", "calls", "1", [])]
    session.install([artifact], encodings={artifact["definition_id"]: items_for(artifact, encodings)})
    receiver.batch_route_answer = (404,)
    assert app.run(1) == 1
    assert session.native.collect_metrics(5)
    until = time.monotonic() + 10
    while not session.native.stats().get("disabled") and time.monotonic() < until:
        time.sleep(0.05)
    native = session.native
    assert native.stats()["disabled"] == 1
    before = native.stats()["metrics_unavailable"]
    for value in (2, 3):
        assert app.run(value) == value
    assert native.stats()["metrics_unavailable"] == before + 2
    # Nothing measured, so no swap: carried series are not sent to the missing route again.
    assert not native.collect_metrics(0.2)
    session.owner.tick()
    [condition] = [
        entry.condition for key, entry in session.owner.health._entries.items() if key.startswith("metrics:")
    ]
    assert condition.code == "metrics_unavailable" and condition.observation_id


@pytest.mark.parametrize("value", [-1])
def test_a_negative_counter_amount_adds_nothing_and_is_counted(start, app, value):
    session = start()
    artifact = compiled({
        "target": {"module": app.__name__, "symbol": "run"},
        "at": {"event": "return"},
        "capture": {"value": {"read": "result", "type": "int"}},
        "emit": {"metrics": [{"type": "counter", "name": "amount", "unit": "1", "value": {"field": "value"}}]},
    })
    encodings = [metric_encoding("counter", "amount", "1", [])]
    session.install([artifact], encodings={artifact["definition_id"]: items_for(artifact, encodings)})
    app.run(value)
    app.run(5)
    assert session.native.collect_metrics(5)
    [(_, _, _, _, point)] = metric_points(session, [canonical(encodings[0]).encode()])
    assert point.as_int == 5
    assert session.native.stats()["invalid_measurement"] >= 1


def test_self_metrics_travel_as_built_in_metric_points_under_todays_names(start, app):
    """The SDK's own counters, with no private reader: each controller pass reports them, and
    they arrive under the codec's built-in definitions and today's private meter's scope."""
    session = start()
    artifact = metrics_artifact(app, [{"type": "counter", "name": "calls", "unit": "1", "value": 1}])
    encodings = [metric_encoding("counter", "calls", "1", [])]
    session.install([artifact], encodings={artifact["definition_id"]: items_for(artifact, encodings)})
    for value in range(3):
        app.run(value)
    # What a controller pass reports: the lifecycle's cumulative counts. Reported twice, only the
    # growth is added.
    session.owner.metrics.record_capture({"admitted": 2, "refused_count": 1})
    session.owner.metrics.record_capture({"admitted": 3, "refused_count": 1})
    assert session.native.collect_metrics(5)
    found = metric_points(session, [canonical(encodings[0]).encode()])
    builtin = {name: (scope, point) for name, _, scope, _, point in found if name.startswith("struct.capture.")}
    scope, admitted = builtin["struct.capture.admitted"]
    assert scope == "struct.observations" and admitted.as_int == 3
    assert not attributes(admitted)
    _, refused = builtin["struct.capture.refused"]
    assert refused.as_int == 1 and attributes(refused) == {"error.type": "tracking_count"}
    # The Observation's own metric keeps the batch's scope.
    assert {scope for name, _, scope, _, _ in found if name == "calls"} == {"struct.capture"}


def test_shutdown_sends_the_interval_nobody_collected(start, app):
    """At exit, with no collection asked for, the last interval is swapped out and delivered,
    within the one deadline."""
    session = start()
    artifact = metrics_artifact(app, [{"type": "counter", "name": "calls", "unit": "1", "value": 1}])
    encodings = [metric_encoding("counter", "calls", "1", [])]
    session.install([artifact], encodings={artifact["definition_id"]: items_for(artifact, encodings)})
    for value in range(3):
        app.run(value)
    began = time.monotonic()
    session.instance.shutdown()
    assert time.monotonic() - began < 5.5
    found = metric_points(session, [canonical(encodings[0]).encode()])
    assert sum(point.as_int for name, *_, point in found if name == "calls") == 3


def test_a_flush_sends_everything_captured_so_far_and_capturing_goes_on(start, app):
    """For a process that may end without its exit hooks: once it returns, the events and the
    metrics have their answers. It takes the interval early, so no collection is skipped for it."""
    session = start()
    event = one_int(app)
    metric = metrics_artifact(app, [{"type": "counter", "name": "calls", "unit": "1", "value": 1}])
    encodings = [metric_encoding("counter", "calls", "1", [])]
    session.install([event, metric], separate=True, encodings={
        event["definition_id"]: encoding_block(event), metric["definition_id"]: items_for(metric, encodings),
    })
    known = [canonical(encodings[0]).encode()]
    for total in (3, 6):
        for value in range(3):
            app.run(value)
        session.owner.flush(5)
        assert session.outcomes() == {"accepted": total}
        found = metric_points(session, known, timeout=0)
        assert sum(point.as_int for name, *_, point in found if name == "calls") == total
    assert not session.stats().get("metric_collection_skipped")


@pytest.mark.parametrize("stop", ["flush", "shutdown"])
def test_a_stop_after_the_batch_route_went_missing_waits_for_nothing(live, app, stop):
    begin, receiver = live
    session = begin()
    artifact = metrics_artifact(app, [{"type": "counter", "name": "calls", "unit": "1", "value": 1}])
    encodings = [metric_encoding("counter", "calls", "1", [])]
    session.install([artifact], encodings={artifact["definition_id"]: items_for(artifact, encodings)})
    receiver.batch_route_answer = (404,)
    app.run(1)
    session.owner.flush(5)
    assert session.native.compact_off_reason() == "route_missing"

    began = time.monotonic()
    session.owner.flush(5) if stop == "flush" else session.instance.shutdown()
    assert time.monotonic() - began < 1


def test_shutdown_delivers_queued_events_before_the_final_self_metrics(start, app):
    """Queued events are delivered at exit with delivery still open, then the counters are
    reported once more: the final self-metrics count those events as exported."""
    session = start()
    event = one_int(app)
    session.install([event], encodings={event["definition_id"]: encoding_block(event)})
    for value in range(3):
        app.run(value)
    session.instance.shutdown()
    found = metric_points(session, [])
    exported = sum(
        point.as_int for name, *_, point in found
        if name == "otel.sdk.exporter.log.exported" and "error.type" not in attributes(point)
    )
    assert exported == 3


def test_a_paired_rule_metric_tagged_with_a_start_capture_adds_natively(start, app):
    """A rule's metric reads a field captured at entry; added natively, no Python call."""
    session = start()
    artifact = compiled({
        "target": {"module": app.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}, "capture": {"v": {"read": "args['value']", "type": "int"}}},
        "end": {"events": ["return", "unwind"]},
        "on": [{"at": {"event": "return"}, "capture": {},
                "emit": {"metrics": [{"type": "counter", "name": "paired.calls", "unit": "1", "value": 1,
                                      "attributes": {"v": {"field": "v"}}}]}}],
    })
    encoding = metric_encoding("counter", "paired.calls", "1", [("v", "int")])
    [output] = [o["output_id"] for o in artifact["outputs"] if o["action_path"] == "/on/0/emit/metrics/0"]
    items = [{"output": output, "id": hashlib.sha256(canonical(encoding).encode()).hexdigest(), "definition": encoding}]
    session.install([artifact], encodings={artifact["definition_id"]: items})
    for value in (1, 1, 2):
        assert app.run(value) == value
    assert session.native.collect_metrics(5)
    found = metric_points(session, [canonical(encoding).encode()])
    sums = {attributes(point)["v"]: point.as_int for name, _, _, _, point in found if name == "paired.calls"}
    assert sums == {1: 2, 2: 1}


def test_redacted_metric_labels_merge_series_omit_secret_and_skip_reading_masked_field(start, app):
    """Matched metric labels leave the series key and requires list at bind time: distinct values
    collapse into one series, missing masked fields do not suppress measurements, and the wire
    batch never carries the raw values."""
    session = start(redact_attributes=["PASSWORD", "*.Pa?sword"])
    artifact = compiled({
        "target": {"module": app.__name__, "symbol": "run"},
        "at": {"event": "enter"},
        "capture": {
            "secret": {"read": "args['value']['secret']", "type": "string"},
            "nested": {"read": "args['value']['nested']", "type": "string"},
            "route": {"read": "args['value']['route']", "type": "string"},
        },
        "emit": {"metrics": [{
            "type": "counter", "name": "privacy.calls", "unit": "1", "value": 1,
            "attributes": {
                "password": {"field": "secret"},
                "profile.password": {"field": "nested"},
                "route": {"field": "route"},
            },
        }]},
    })
    encoding = metric_encoding(
        "counter", "privacy.calls", "1",
        [("password", "string"), ("profile.password", "string"), ("route", "string")],
    )
    session.install([artifact], encodings={artifact["definition_id"]: items_for(artifact, [encoding])})
    app.run({"secret": "alice-secret", "nested": "nested-one", "route": "/pay"})
    app.run({"secret": "bob-secret", "nested": "nested-two", "route": "/pay"})
    # Masked fields missing completely: dropped from requires, so the measurement still counts.
    app.run({"route": "/pay"})
    app.run({"secret": "carol-secret", "nested": "nested-three", "route": "/refund"})
    assert session.native.collect_metrics(5)
    found = [
        (attributes(point), point.as_int)
        for name, _, _, _, point in metric_points(session, [canonical(encoding).encode()])
        if name == "privacy.calls"
    ]
    assert sorted(found, key=lambda item: item[0]["route"]) == [
        ({"route": "/pay"}, 3),
        ({"route": "/refund"}, 1),
    ]
    wire = b"".join(gzip.decompress(body) for signal, body in session.sent if signal == SIGNAL_OBSERVATION_BATCHES)
    for forbidden in (b"alice-secret", b"bob-secret", b"carol-secret", b"nested-one", b"nested-two", b"nested-three"):
        assert forbidden not in wire


def test_redacted_static_metric_attribute_refuses_metric(start, app):
    """A static metric attribute has no per-point slot, so matching redaction refuses the metric."""
    session = start(redact_attributes=["password"])
    artifact = metrics_artifact(app, [{
        "type": "counter", "name": "privacy.static", "unit": "1", "value": 1,
        "attributes": {"password": "static-secret"},
    }])
    encoding = metric_encoding(
        "counter", "privacy.static", "1", [],
        [{"name": "password", "type": "string", "value": "static-secret"}],
    )
    session.install([artifact], encodings={artifact["definition_id"]: items_for(artifact, [encoding])})
    app.run(1)
    session.native.collect_metrics(5)
    found = [
        name for name, *_ in metric_points(session, [canonical(encoding).encode()], timeout=0.5)
        if name == "privacy.static"
    ]
    assert found == []
    conditions = {
        key: (entry.condition.code, entry.condition.reason)
        for key, entry in session.owner.health._entries.items()
        if key.startswith("metrics:")
    }
    assert list(conditions.values()) == [("metrics_unavailable", "incompatible")]
    wire = b"".join(gzip.decompress(body) for signal, body in session.sent if signal == SIGNAL_OBSERVATION_BATCHES)
    assert b"static-secret" not in wire


def test_paired_metric_with_masked_start_label_merges_and_never_reads_secret(start, app):
    """A paired metric whose masked label comes from start never saves or reads the secret at
    entry, merges distinct and missing secrets under the unmasked route, and omits secret bytes."""
    session = start(redact_attributes=["password"])
    artifact = compiled({
        "target": {"module": app.__name__, "symbol": "run"},
        "start": {
            "at": {"event": "enter"},
            "capture": {
                "secret": {"read": "args['value']['secret']", "type": "string"},
                "route": {"read": "args['value']['route']", "type": "string"},
            },
        },
        "end": {"events": ["return", "unwind"]},
        "on": [{
            "at": {"event": "return"},
            "capture": {},
            "emit": {"metrics": [{
                "type": "counter", "name": "paired.privacy.calls", "unit": "1", "value": 1,
                "attributes": {"password": {"field": "secret"}, "route": {"field": "route"}},
            }]},
        }],
    })
    encoding = metric_encoding(
        "counter", "paired.privacy.calls", "1", [("password", "string"), ("route", "string")],
    )
    [output] = [o["output_id"] for o in artifact["outputs"] if o["action_path"] == "/on/0/emit/metrics/0"]
    items = [{"output": output, "id": hashlib.sha256(canonical(encoding).encode()).hexdigest(), "definition": encoding}]
    session.install([artifact], encodings={artifact["definition_id"]: items})
    app.run({"secret": "paired-secret-one", "route": "/pay"})
    app.run({"secret": "paired-secret-two", "route": "/pay"})
    app.run({"route": "/pay"})
    app.run({"secret": "paired-secret-three", "route": "/refund"})
    assert session.native.collect_metrics(5)
    found = [
        (attributes(point), point.as_int)
        for name, _, _, _, point in metric_points(session, [canonical(encoding).encode()])
        if name == "paired.privacy.calls"
    ]
    assert sorted(found, key=lambda item: item[0]["route"]) == [
        ({"route": "/pay"}, 3),
        ({"route": "/refund"}, 1),
    ]
    wire = b"".join(gzip.decompress(body) for signal, body in session.sent if signal == SIGNAL_OBSERVATION_BATCHES)
    for forbidden in (b"paired-secret-one", b"paired-secret-two", b"paired-secret-three"):
        assert forbidden not in wire


def test_paired_metric_with_explicit_end_alias_of_masked_start_label_saves_no_secret(start, app):
    """Explicit end capture aliases (`start['secret']`) that feed only masked metric labels are
    pruned from saved start slots, merge across distinct/missing secrets, and never emit secrets."""
    session = start(redact_attributes=["password"])
    artifact = compiled({
        "target": {"module": app.__name__, "symbol": "run"},
        "start": {
            "at": {"event": "enter"},
            "capture": {
                "secret": {"read": "args['value']['secret']", "type": "string"},
                "route": {"read": "args['value']['route']", "type": "string"},
            },
        },
        "end": {"events": ["return", "unwind"]},
        "on": [{
            "at": {"event": "return"},
            "capture": {
                "saved_secret": {"read": "start['secret']", "type": "string"},
                "saved_route": {"read": "start['route']", "type": "string"},
            },
            "emit": {"metrics": [{
                "type": "counter", "name": "paired.explicit.calls", "unit": "1", "value": 1,
                "attributes": {"password": {"field": "saved_secret"}, "route": {"field": "saved_route"}},
            }]},
        }],
    })
    encoding = metric_encoding(
        "counter", "paired.explicit.calls", "1", [("password", "string"), ("route", "string")],
    )
    [output] = [o["output_id"] for o in artifact["outputs"] if o["action_path"] == "/on/0/emit/metrics/0"]
    items = [{"output": output, "id": hashlib.sha256(canonical(encoding).encode()).hexdigest(), "definition": encoding}]
    session.install([artifact], encodings={artifact["definition_id"]: items})
    app.run({"secret": "explicit-secret-one", "route": "/pay"})
    app.run({"secret": "explicit-secret-two", "route": "/pay"})
    app.run({"route": "/pay"})
    app.run({"secret": "explicit-secret-three", "route": "/refund"})
    assert session.native.collect_metrics(5)
    found = [
        (attributes(point), point.as_int)
        for name, _, _, _, point in metric_points(session, [canonical(encoding).encode()])
        if name == "paired.explicit.calls"
    ]
    assert sorted(found, key=lambda item: item[0]["route"]) == [
        ({"route": "/pay"}, 3),
        ({"route": "/refund"}, 1),
    ]
    wire = b"".join(gzip.decompress(body) for signal, body in session.sent if signal == SIGNAL_OBSERVATION_BATCHES)
    for forbidden in (b"explicit-secret-one", b"explicit-secret-two", b"explicit-secret-three"):
        assert forbidden not in wire


@pytest.mark.parametrize("order", ["refused_first", "allowed_first"])
def test_metric_availability_aggregates_across_live_owners_in_both_orders(start, app, order):
    """When one owner of an Observation has a refused static-redacted metric and another owner
    has an allowed metric, `metrics:<ID>` stays `metrics_unavailable` regardless of owner order
    and recovers only once the refused owner retires or is replaced."""
    session = start(redact_attributes=["password"])
    session.owner.client.clock = lambda: 0.0
    exec(compile("def other(value):\n    return value\n", "/app/observation_other.py", "exec"), app.__dict__)
    refused_art = compiled({
        "target": {"module": app.__name__, "symbol": "other"},
        "at": {"event": "return"},
        "capture": {"value": {"read": "result", "type": "int"}},
        "emit": {"metrics": [{
            "type": "counter", "name": "owner.refused", "unit": "1", "value": 1,
            "attributes": {"password": "static-owner-secret"},
        }]},
    })
    refused_enc = metric_encoding(
        "counter", "owner.refused", "1", [],
        [{"name": "password", "type": "string", "value": "static-owner-secret"}],
    )
    allowed_art = compiled({
        "target": {"module": app.__name__, "symbol": "run"},
        "at": {"event": "return"},
        "capture": {"value": {"read": "result", "type": "int"}},
        "emit": {"metrics": [{
            "type": "counter", "name": "owner.allowed", "unit": "1", "value": 1,
            "attributes": {"n": {"field": "value"}},
        }]},
    })
    allowed_enc = metric_encoding("counter", "owner.allowed", "1", [("n", "int")])

    if order == "refused_first":
        # Refused baseline first, allowed overlay second: published() sees False then True.
        ordered = [
            (refused_art, {"kind": "baseline"}),
            (allowed_art, {"kind": "overlay", "overlayId": "temporary"}),
        ]
    else:
        # Allowed overlay first, refused baseline second: published() sees True then False,
        # and the overlay is the active owner on app.run while baseline stays shadowed.
        ordered = [
            (allowed_art, {"kind": "overlay", "overlayId": "temporary"}),
            (refused_art, {"kind": "baseline"}),
        ]

    artifacts = [art for art, _ in ordered]
    encodings = {
        refused_art["definition_id"]: items_for(refused_art, [refused_enc]),
        allowed_art["definition_id"]: items_for(allowed_art, [allowed_enc]),
    }
    memberships = [
        {"definitionId": art["definition_id"], "token": "member-" + art["definition_id"],
         "owner": owner, "retirementGeneration": 0}
        for art, owner in ordered
    ]
    overlays = [{"kind": "overlay", "overlayId": "temporary", "revision": 1,
                 "expiresAt": "2026-11-05T06:45:00Z", "expiryGeneration": 1}]
    key = "metrics:work"

    session.install(artifacts, encodings=encodings, memberships=memberships, overlays=overlays)
    assert set(session.owner._metric_keys["work"].values()) == {True, False}
    assert session.owner.health._entries[key].condition.code == "metrics_unavailable"
    assert not session.owner.health._entries[key].condition.cleared

    # Active owner runs: allowed overlay emits points in allowed_first; refused static metric
    # never emits points or secrets in either order.
    session.sent.clear()
    app.run(7)
    app.other(7)
    if order == "allowed_first":
        assert session.native.collect_metrics(5)
        found = metric_points(session, [canonical(allowed_enc).encode(), canonical(refused_enc).encode()])
        assert [point.as_int for name, *_, point in found if name == "owner.allowed"] == [1]
        assert [name for name, *_ in found if name == "owner.refused"] == []
    else:
        session.native.collect_metrics(1)
    wire = b"".join(gzip.decompress(body) for signal, body in session.sent if signal == SIGNAL_OBSERVATION_BATCHES)
    assert b"static-owner-secret" not in wire

    # Removing the refused baseline recovers `metrics:work` and ensures allowed_art emits.
    session.install(
        [allowed_art],
        encodings={allowed_art["definition_id"]: encodings[allowed_art["definition_id"]]},
        memberships=[{
            "definitionId": allowed_art["definition_id"],
            "token": "member-clean-baseline",
            "owner": {"kind": "baseline"},
            "retirementGeneration": 0,
        }],
        revision=2,
    )
    assert list(session.owner._metric_keys["work"].values()) == [True]
    recovered = session.owner.health._entries.get(key)
    assert recovered is None or recovered.condition.cleared
    session.sent.clear()
    app.run(8)
    assert session.native.collect_metrics(5)
    found = metric_points(session, [canonical(allowed_enc).encode()])
    assert [point.as_int for name, *_, point in found if name == "owner.allowed"] == [1]


def test_paired_condition_remapping_after_masked_start_alias_matches_control(start, app):
    """Removing an earlier masked-only `start['secret']` read shifts later `ReadId`s cleanly inside
    conditional captures, direct-path `present`/`is_null` gates, and sibling events across both
    `return` and `unwind` — producing identical behavior to a control definition without the alias."""
    def make_def(include_masked: bool, prefix: str):
        start_capture = {"route": {"read": "args['value']['route']", "type": "string"},
                         "tier": {"read": "args['value']['tier']", "type": "string"}}
        ret_capture = {
            "saved_route": {"read": "start['route']", "type": "string"},
            "chosen": {
                "read": {
                    "if": {"is_null": {"path": "args['value']['override']"}},
                    "then": "start['tier']",
                    "else": "args['value']['override']",
                },
                "type": "string",
            },
        }
        ret_attrs = {"route": {"field": "saved_route"}, "chosen": {"field": "chosen"}}
        err_capture = {"saved_route": {"read": "start['route']", "type": "string"}}
        err_attrs = {"route": {"field": "saved_route"}}
        if include_masked:
            # Put masked-only `secret` FIRST so removing it shifts subsequent ReadIds.
            start_capture = {"secret": {"read": "args['value']['secret']", "type": "string"}, **start_capture}
            ret_capture = {"saved_secret": {"read": "start['secret']", "type": "string"}, **ret_capture}
            ret_attrs = {"password": {"field": "saved_secret"}, **ret_attrs}
            err_capture = {"saved_secret": {"read": "start['secret']", "type": "string"}, **err_capture}
            err_attrs = {"password": {"field": "saved_secret"}, **err_attrs}
        return compiled({
            "target": {"module": app.__name__, "symbol": "run"},
            "start": {"at": {"event": "enter"}, "capture": start_capture},
            "end": {"events": ["return", "unwind"]},
            "on": [
                {
                    "at": {"event": "return"},
                    "when": {"present": {"path": "args['value']['flag']"}},
                    "capture": ret_capture,
                    "emit": {
                        "event": {
                            "name": f"{prefix}.event",
                            "attributes": {"route": {"field": "saved_route"}, "chosen": {"field": "chosen"}},
                        },
                        "metrics": [{
                            "type": "counter", "name": f"{prefix}.ret", "unit": "1", "value": 1,
                            "when": {"not": {"is_null": {"path": "args['value']['opt']"}}},
                            "attributes": ret_attrs,
                        }],
                    },
                },
                {
                    "at": {"event": "unwind"},
                    "when": {"present": {"path": "args['value']['flag']"}},
                    "capture": err_capture,
                    "emit": {
                        "metrics": [{
                            "type": "counter", "name": f"{prefix}.err", "unit": "1", "value": 1,
                            "attributes": err_attrs,
                        }],
                    },
                },
            ],
        })

    def run_case(include_masked: bool, prefix: str):
        session = start(redact_attributes=["password"])
        art = make_def(include_masked, prefix)
        fields_ret = ([("password", "string")] if include_masked else []) + [("route", "string"), ("chosen", "string")]
        fields_err = ([("password", "string")] if include_masked else []) + [("route", "string")]
        ret_enc = metric_encoding("counter", f"{prefix}.ret", "1", fields_ret)
        err_enc = metric_encoding("counter", f"{prefix}.err", "1", fields_err)
        by_path = {o["action_path"]: o["output_id"] for o in art["outputs"]}
        items = [
            *event_items(art),
            {"output": by_path["/on/0/emit/metrics/0"], "id": hashlib.sha256(canonical(ret_enc).encode()).hexdigest(), "definition": ret_enc},
            {"output": by_path["/on/1/emit/metrics/0"], "id": hashlib.sha256(canonical(err_enc).encode()).hexdigest(), "definition": err_enc},
        ]
        session.install([art], encodings={art["definition_id"]: items})

        class Blocked:
            @property
            def flag(self):
                raise RuntimeError("never called")

        # 1. override=None -> takes `then` branch (start['tier']); opt present -> metric runs
        app.run({"secret": "remap-sec-1", "route": "/a", "tier": "gold", "flag": 1, "override": None, "opt": "ok"})
        # 2. override="silver" -> takes `else` branch; missing secret -> still counts
        app.run({"route": "/a", "tier": "gold", "flag": 1, "override": "silver", "opt": "ok"})
        # 3. opt=None -> metric `when` is false, sibling event still emits
        app.run({"secret": "remap-sec-2", "route": "/b", "tier": "bronze", "flag": 1, "override": None, "opt": None})
        # 4. flag missing -> rule `when` is false (neither event nor metric)
        app.run({"secret": "remap-sec-3", "route": "/c", "tier": "gold", "override": None, "opt": "ok"})
        # 5. blocked object -> rule `when` unavailable (no event/metric, no raise)
        app.run(Blocked())
        # 6. unwind with flag present + distinct/missing secrets -> merges into /err
        for payload in ({"secret": "remap-sec-4", "route": "/err", "tier": "t", "flag": 1},
                        {"route": "/err", "tier": "t", "flag": 1}):
            with pytest.raises(RuntimeError, match="boom"):
                app.run(payload, lambda: (_ for _ in ()).throw(RuntimeError("boom")))

        assert session.native.collect_metrics(5)
        session.flush()
        pts = metric_points(session, [canonical(ret_enc).encode(), canonical(err_enc).encode()])
        ret_pts = sorted([(tuple(sorted(attributes(p).items())), p.as_int) for n, *_, p in pts if n == f"{prefix}.ret"])
        err_pts = sorted([(tuple(sorted(attributes(p).items())), p.as_int) for n, *_, p in pts if n == f"{prefix}.err"])
        from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest

        ev_recs = []
        known_events = [canonical(item["definition"]).encode() for item in event_items(art)]
        for signal, body in list(session.sent):
            if signal != SIGNAL_OBSERVATION_BATCHES:
                continue
            raw = gzip.decompress(body)
            try:
                otlp_bytes, _, _, _ = _native.decode_observation_batch(raw, known_events)
            except ValueError:
                continue  # Metric or health batch.
            req = ExportLogsServiceRequest.FromString(otlp_bytes)
            for rl in req.resource_logs:
                for sl in rl.scope_logs:
                    for rec in sl.log_records:
                        if rec.event_name == f"{prefix}.event":
                            a = {kv.key: kv.value.string_value for kv in rec.attributes}
                            ev_recs.append((a["route"], a["chosen"]))
        ev_recs.sort()
        wire = b"".join(gzip.decompress(body) for signal, body in session.sent if signal == SIGNAL_OBSERVATION_BATCHES)
        return ret_pts, err_pts, ev_recs, wire

    masked_ret, masked_err, masked_ev, masked_wire = run_case(True, "remap.masked")
    ctrl_ret, ctrl_err, ctrl_ev, _ = run_case(False, "remap.ctrl")

    assert masked_ret == ctrl_ret == [
        ((("chosen", "gold"), ("route", "/a")), 1),
        ((("chosen", "silver"), ("route", "/a")), 1),
    ]
    assert masked_err == ctrl_err == [((("route", "/err"),), 2)]
    assert masked_ev == ctrl_ev == [("/a", "gold"), ("/a", "silver"), ("/b", "bronze")]
    for forbidden in (b"remap-sec-1", b"remap-sec-2", b"remap-sec-3", b"remap-sec-4"):
        assert forbidden not in masked_wire
