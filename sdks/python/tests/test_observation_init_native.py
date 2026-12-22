"""Public init -> authenticated-config contract -> native -> real OTel contracts.

The configuration transport is controlled here. The separate live walkthrough uses HTTP,
real publication/storage and built wheels; these tests are deterministic regressions.
"""

import gzip
from dataclasses import replace
from importlib import import_module
import hashlib
import json
import os
import signal
import sys
import threading
import time
import types
import select
from pathlib import Path

import pytest
from opentelemetry import _logs, metrics, trace
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from struct_sdk_native import capability_report, sil

from struct_sdk import core
from struct_sdk._observations.config import (
    ConfigLimits,
    apply_package,
    parse_descriptor,
)
from struct_sdk._observations.poller import ObservationConfigClient
from struct_sdk._observations.runtime import ObservationRuntime
from .test_observation_outputs import pipeline as pipeline
from .test_observation_outputs_native import app as app, source
from ._health_records import record_health, records
from ._encodings import encoding_block, standalone

_START_CONTROLLER = ObservationRuntime.start

if sys.version_info[:2] not in ((3, 12), (3, 13), (3, 14)) or not capability_report().available:
    if os.environ.get("STRUCT_OBSERVATIONS_REQUIRE_NATIVE"):
        raise RuntimeError("public init tests require compiled CPython 3.12, 3.13 or 3.14 runtime")
    pytest.skip("requires compiled runtime", allow_module_level=True)


def _encoding_items(artifact, block):
    """A list of items is passed on as given (each names its output); one block names the
    artifact's first output; anything else is passed on, malformed, as the only item."""
    if isinstance(block, list):
        return block
    return [{"output": artifact["outputs"][0]["output_id"], **block} if isinstance(block, dict) else block]


def configuration(
    artifacts,
    *,
    revision=1,
    enabled=True,
    serial=0,
    memberships=None,
    overlays=(),
    current=None,
    encodings=None,
    separate=False,
    observation_id="work",
    groups=None,
):
    """``groups``, when given, lists the Observations as ``(observation_id, memberships)`` in place
    of the ones the other arguments build. ``encodings`` maps a definition ID to its ``encodings`` beside the artifact: one block for its
    first output, or the list of per-output items itself. ``separate`` makes one Observation per
    artifact instead of one Observation with a membership per artifact (which dispatches through
    one of them)."""
    if encodings is None:
        encodings = {a["definition_id"]: encoding_block(a) for a in artifacts if standalone(a)}
    template = json.loads(
        (
            Path(__file__).parents[3] / "contracts/sil/config/full/descriptor.json"
        ).read_text()
    )
    members = (
        memberships
        if memberships is not None
        else [
            {
                "definitionId": a["definition_id"],
                "token": "member-" + a["definition_id"],
                "owner": {"kind": "baseline"},
                "retirementGeneration": 0,
            }
            for a in artifacts
        ]
    )
    records = [
        {"kind": "definition", "artifact": a}
        | (
            # An item names the output it encodes; a malformed one is passed on as given.
            {"encodings": _encoding_items(a, encodings[a["definition_id"]])}
            if a["definition_id"] in (encodings or {})
            else {}
        )
        for a in artifacts
    ]
    if groups is None:
        groups = (
            [(observation_id + "-" + m["definitionId"], [m]) for m in members]
            if separate
            else [(observation_id, members)]
        )
    for observation, grouped in groups:
        records.append(
            {
                "kind": "observation",
                "observationId": observation,
                "incarnation": "inc",
                "enabled": enabled,
                "stopSerial": serial,
                "baselineRevision": revision,
                "memberships": grouped,
            }
        )
    records.extend(overlays)
    raw = b"".join(json.dumps(r).encode() + b"\n" for r in records)
    compressed = gzip.compress(raw)
    template.update(
        compressedBytes=len(compressed),
        decodedBytes=len(raw),
        payloadSha256=hashlib.sha256(compressed).hexdigest(),
        result={"revision": revision, "artifactId": f"artifact_{revision}"},
        head={"revision": revision},
    )
    descriptor = parse_descriptor(
        json.dumps(template).encode(),
        service="acme-api",
        environment="production",
        limits=ConfigLimits(),
    )
    return apply_package(
        current, descriptor, compressed, request_started=1000.0, limits=ConfigLimits()
    )


def _native_encodings(*artifacts):
    """The span and event encodings of the artifacts that have those outputs, as ``configuration``
    takes them (``span_items`` and ``event_items``): without them a span output is not captured,
    and a binding's events are not native."""
    from .test_observation_events_native import event_items
    from .test_observation_spans_native import span_items

    return {a["definition_id"]: items for a in artifacts if (items := span_items(a) + event_items(a))}


def _spans_written(owner):
    """Observation spans captured natively and written for delivery so far."""
    return owner._native_events.native.stats()["spans_written"]


@pytest.fixture
def receiver():
    """A local HTTP receiver that accepts every request: Rust's senders deliver the native queue's
    compact batches to it, and Python's workers anything they send. Keep the receiver alive through SDK
    shutdown so successful captures and final metrics can drain without connection retries."""
    from .test_observation_compact_events import Collector

    collector = Collector()
    yield collector
    collector.close()


def delivered(receiver, artifacts):
    """The resource logs of every compact batch ``receiver`` got, rebuilt with the codec as the
    consumer does, given the encodings the server derived for ``artifacts``."""
    from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest
    from struct_sdk._observations.native_events import SIGNAL_OBSERVATION_BATCHES
    from struct_sdk_native import _native

    from ._encodings import canonical

    known = [canonical(encoding_block(a)["definition"]).encode() for a in artifacts if standalone(a)]
    found = []
    for route, body in list(receiver.sent):
        if route == SIGNAL_OBSERVATION_BATCHES:
            otlp, _, _, _ = _native.decode_observation_batch(gzip.decompress(body), known)
            found.extend(ExportLogsServiceRequest.FromString(otlp).resource_logs)
    return found


def _wait_for_child(child_pid, read_fd):
    ready = select.select([read_fd], [], [], 10)[0]
    if not ready:
        os.kill(child_pid, signal.SIGKILL)
    assert ready, "forked child missed its readiness deadline and was killed"


@pytest.mark.parametrize("phase", ["success", "duplicate", "failure"])
def test_public_init_contains_host_log_handler_failures(sdk, monkeypatch, phase):
    if phase == "duplicate":
        sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)

    def fail(*args, **kwargs):
        raise RuntimeError("host log handler failed")

    monkeypatch.setattr(
        core.logger,
        {"success": "info", "duplicate": "debug", "failure": "warning"}[phase],
        fail,
    )
    if phase == "failure":
        monkeypatch.setattr(core, "_span_processor", fail)
    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
    assert sdk._initialized is (phase != "failure")


@pytest.fixture
def sdk(monkeypatch):
    # Rust delivery sends Observation batches to the SDK's endpoint: only ever a local receiver
    # (the suite's own stub gives any other endpoint a closed local port).
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *a: None)
    monkeypatch.setattr(ObservationConfigClient, "start", lambda self: None)
    monkeypatch.setattr(ObservationRuntime, "start", lambda self: None)
    instance = core.StructSDK()
    yield instance
    instance.shutdown()


def test_public_init_sends_startup_health_only_to_struct_and_keeps_disabled_metrics_unset(
    receiver, monkeypatch, real_otlp_export,
):
    """Attach to the app's log provider. Only Struct's private exporter sends startup health."""
    from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest
    from opentelemetry.sdk._logs import LoggerProvider
    from opentelemetry.sdk._logs.export import InMemoryLogRecordExporter
    from struct_sdk._observations.native_events import NativeEvents

    host = LoggerProvider(shutdown_on_exit=False)
    host_export = InMemoryLogRecordExporter()
    host.add_log_record_processor(SimpleLogRecordProcessor(host_export))
    _logs.set_logger_provider(host)
    unset_meter = metrics.get_meter_provider()
    # Exercise a real configured runtime whose native delivery fails to start.
    monkeypatch.setattr(NativeEvents, "_start_rust_delivery", lambda *args: False)
    monkeypatch.setattr(ObservationConfigClient, "start", lambda self: None)
    monkeypatch.setattr(ObservationRuntime, "start", lambda self: None)
    instance = core.StructSDK()
    try:
        instance.init(
            "rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
            service_name="acme-api", environment="test", instrumentation_options={"metrics": {"enabled": False}},
            redact_attributes=["log.record.uid", "struct.observations.observation_id"],
        )
        owner = instance._observation_runtime
        assert owner.lifecycle is not None and owner._native_events is not None
        assert _logs.get_logger_provider() is host and metrics.get_meter_provider() is unset_meter
        host.get_logger("app.orders").emit(event_name="app.accepted", body="order")
        # App code can use the same provider, scope and event names as the reporter.
        health_names = ("struct.observations.health", "struct.observations.health.representative_id")
        app_logger = instance._logger_provider.get_logger("struct.capture")
        for name in health_names:
            app_logger.emit(
                event_name=name, body="app diagnostic",
                attributes={"log.record.uid": "app-id", "struct.observations.observation_id": "app-value"},
            )
        owner.health.report(
            "binding:checkout", code="parameter_not_found", observation_id="checkout",
            observation_ids=("checkout-target",),
        )
        owner.health.collect()
        assert host.force_flush() and instance._logger_provider.force_flush()
        assert [r.log_record.event_name for r in host_export.get_finished_logs()] == ["app.accepted"]
        exported = []
        for route, body in receiver.sent:
            assert route == "logs", route
            raw = gzip.decompress(body) if body.startswith(b"\x1f\x8b") else body
            request = ExportLogsServiceRequest.FromString(raw)
            exported.extend(row for resource in request.resource_logs for scope in resource.scope_logs
                            for row in scope.log_records)
        assert sum(row.event_name == "app.accepted" for row in exported) == 1
        app_records = {
            row.event_name: {a.key: a.value.string_value for a in row.attributes}
            for row in exported if row.body.string_value == "app diagnostic"
        }
        assert app_records == {
            name: {"log.record.uid": "[REDACTED]", "struct.observations.observation_id": "[REDACTED]"}
            for name in health_names
        }
        conditions = [
            {a.key: a.value for a in row.attributes}
            for row in exported if row.event_name == health_names[0] and row.body.string_value != "app diagnostic"
        ]
        checkout, = [a for a in conditions if a["struct.observations.condition_key"].string_value == "binding:checkout"]
        assert checkout["struct.observations.code"].string_value == "parameter_not_found"
        assert checkout["struct.observations.observation_id"].string_value == "checkout"
        assert len(checkout["log.record.uid"].string_value) == 32
        representative, = [row for row in exported
                           if row.event_name == health_names[1] and row.body.string_value != "app diagnostic"]
        attributes = {a.key: a.value.string_value for a in representative.attributes}
        assert attributes["struct.observations.observation_id"] == "checkout-target"
        assert len(attributes["log.record.uid"]) == 32
    finally:
        instance.shutdown()
        host.shutdown()


@pytest.fixture
def span_sdk(sdk, monkeypatch):
    """``sdk``, whose Rust delivery sends to a local receiver that accepts every batch, whatever
    endpoint the test initializes with, so Observation spans are captured (natively; they need
    the compact ring)."""
    from struct_sdk._observations import native_events

    from .test_observation_compact_events import Collector

    collector = Collector()
    deliver = native_events.NativeEvents.start_rust_delivery
    monkeypatch.setattr(
        native_events.NativeEvents,
        "start_rust_delivery",
        lambda self, endpoint, headers: deliver(self, collector.endpoint, headers),
    )
    yield sdk
    sdk.shutdown()
    collector.close()


def providers(owner):
    """The tracer and logger providers the application's own telemetry uses: in AI-only mode
    Struct's private ones; in full-app mode the global ones when they are SDK providers (Struct's
    own, or a host's), else Struct's."""
    from opentelemetry.sdk._logs import LoggerProvider
    from opentelemetry.sdk.trace import TracerProvider

    sdk = owner._sdk()
    if not sdk._full_app_requested:
        return types.SimpleNamespace(traces=sdk._tracer_provider, logs=sdk._logger_provider)
    traces, logs = trace.get_tracer_provider(), _logs.get_logger_provider()
    return types.SimpleNamespace(
        traces=traces if isinstance(traces, TracerProvider) else sdk._tracer_provider,
        logs=logs if isinstance(logs, LoggerProvider) else sdk._logger_provider,
    )


def flush(owner, timeout=5):
    """Waits until everything the native queue took so far has its outcome."""
    native = owner._native_events.native
    return native.wait(native.mark(), timeout)


def outcomes(owner):
    from .test_observation_compact_events import outcomes as native_outcomes

    return native_outcomes(owner._native_events.native)


def health_outcomes(native):
    from .test_observation_compact_events import health_outcomes as lane_outcomes

    return lane_outcomes(native)


@pytest.mark.parametrize("mode", ["owned", "attach", "isolated"])
def test_public_init_captures_then_stops_without_duplicate_export(
    span_sdk, app, pipeline, monkeypatch, mode
):
    sdk = span_sdk
    ordinary = []
    from opentelemetry.sdk.trace.export import SpanExportResult

    monkeypatch.setattr(
        core.OTLPSpanExporter,
        "export",
        lambda self, spans: ordinary.extend(spans) or SpanExportResult.SUCCESS,
    )
    if mode == "attach":
        monkeypatch.setattr(trace, "get_tracer_provider", lambda: pipeline.traces)
        monkeypatch.setattr(_logs, "get_logger_provider", lambda: pipeline.logs)
        monkeypatch.setattr(metrics, "get_meter_provider", lambda: pipeline.metrics)
    sdk.init(
        "rk-synthetic",
        endpoint="http://127.0.0.1:1",
        api_url="http://127.0.0.1:2",
        service_name="acme-api",
        environment="production",
        auto_instrument=mode != "isolated",
    )
    owner = sdk._observation_runtime
    assert owner is not None and owner.lifecycle is not None
    if mode != "attach":
        providers(owner).traces.add_span_processor(SimpleSpanProcessor(pipeline.spans))
        providers(owner).logs.add_log_record_processor(
            SimpleLogRecordProcessor(pipeline.events)
        )
    artifact = json.loads(
        sil.compile_definition(json.dumps(source(app)).encode())
        .new_artifact()
        .artifact_json
    )
    config = configuration([artifact], encodings=_native_encodings(artifact))
    owner.client._current = config
    owner.tick()
    assert owner.lifecycle.drain()["generation"] == 1
    with providers(owner).traces.get_tracer("host").start_as_current_span(
        "request"
    ) as parent:
        assert app.run(42) == 42
        assert trace.get_current_span() is parent
    # Captured natively, once, and sent only to Struct: no tracer or logger provider sees the
    # span or the pair's event, which the native queue admits.
    assert _spans_written(owner) == 1
    assert not [s for s in pipeline.spans.get_finished_spans() if s.name == "observed.run"]
    assert not [
        r for r in pipeline.events.get_finished_logs() if r.log_record.event_name == "returned"
    ]
    assert owner._native_events.native.stats()["admitted"] >= 1
    owner.tick()
    assert owner.lifecycle.drain()["generation"] == 1
    owner.client._current = configuration(
        [artifact], revision=2, enabled=False, serial=1, current=config,
        encodings=_native_encodings(artifact),
    )
    owner.tick()
    before = len(pipeline.events.get_finished_logs())
    assert app.run(43) == 43
    assert len(pipeline.events.get_finished_logs()) == before
    written = _spans_written(owner)
    sdk.shutdown()
    assert written == 1
    assert owner.lifecycle.drain()["entries"] == 0
    assert not [
        span for span in ordinary if span.instrumentation_scope.name == "struct.capture"
    ]
    if mode == "attach":
        with pipeline.traces.get_tracer("host").start_as_current_span(
            "after shutdown"
        ) as span:
            assert span.is_recording()
        assert trace.get_tracer_provider() is pipeline.traces


def test_same_received_config_discovers_a_late_import(receiver, sdk, app):
    sdk.init(
        "rk-synthetic",
        endpoint=receiver.endpoint,
        api_url="http://127.0.0.1:2",
        service_name="acme-api",
        environment="production",
        auto_instrument=False,
    )
    owner = sdk._observation_runtime
    artifact = json.loads(
        sil.compile_definition(json.dumps(source(app)).encode())
        .new_artifact()
        .artifact_json
    )
    owner.client._current = configuration([artifact])
    del sys.modules[app.__name__]
    try:
        owner.tick()
        assert owner.lifecycle.drain()["admitted"] == 0
    finally:
        sys.modules[app.__name__] = app
    owner.tick()
    assert app.run(42) == 42
    assert owner.lifecycle.drain()["admitted"] == 1


@pytest.mark.parametrize("change", ["disabled", "expired", "removed", "repaired"])
def test_binding_retirement_is_not_recovery(sdk, app, change):
    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
    owner = sdk._observation_runtime
    health = record_health(owner)
    artifact = json.loads(
        sil.compile_definition(json.dumps(source(app)).encode()).new_artifact().artifact_json
    )
    clock = [0.0]
    owner.client.clock = lambda: clock[0]
    if change == "expired":
        members = [{"definitionId": artifact["definition_id"], "token": "temporary-member",
                    "owner": {"kind": "overlay", "overlayId": "temporary"}, "retirementGeneration": 0}]
        overlays = [{"kind": "overlay", "overlayId": "temporary", "revision": 1,
                     "expiresAt": "2026-11-05T06:45:00Z", "expiryGeneration": 1}]
        config = configuration([artifact], memberships=members, overlays=overlays)
    else:
        config = configuration([artifact])
    owner.client._current = config
    condition = "binding:work:" + ("temporary" if change == "expired" else "baseline")
    del sys.modules[app.__name__]
    try:
        owner.tick()
        assert not owner.health._entries[condition].condition.cleared
        if change == "disabled":
            owner.client._current = configuration([artifact], revision=2, enabled=False, serial=1)
        elif change == "expired":
            clock[0] = 1e12
        elif change == "removed":
            owner.client._current = replace(config, revision=2, observations={}, definitions={}, _definitions_used={})
        else:
            sys.modules[app.__name__] = app
        owner.tick()
        emitted = [r.attributes for r in records(health)
                   if r.attributes["struct.observations.condition_key"] == condition]
        assert [r["struct.observations.reason"] for r in emitted] == [
            "target_pending", "recovered" if change == "repaired" else "stopped",
        ]
        assert emitted[1]["struct.observations.process_sequence"] > emitted[0]["struct.observations.process_sequence"]
        assert condition not in owner.health._entries
    finally:
        sys.modules[app.__name__] = app


def test_explicit_child_init_declines_active_parent_lifetime(sdk, app):
    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
    parent = sdk._observation_runtime
    artifact = json.loads(sil.compile_definition(json.dumps(source(app)).encode()).new_artifact().artifact_json)
    parent.client._current = configuration([artifact])
    parent.tick()
    read_fd, write_fd = os.pipe()
    child_pid = os.fork()
    if child_pid == 0:
        os.close(read_fd)
        try:
            sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
            sdk.start()
            assert sdk._observation_runtime is parent
            assert not parent.accepting
            assert app.run(42) == 42
            assert parent.lifecycle._cleanup_complete
            assert sdk._shutdown_job is None
            sdk.shutdown()
            result = {"ok": True}
        except BaseException as error:
            result = {"error": repr(error)}
        os.write(write_fd, json.dumps(result).encode())
        os._exit(0)
    os.close(write_fd)
    try:
        _wait_for_child(child_pid, read_fd)
        assert json.loads(os.read(read_fd, 4096)) == {"ok": True}
        assert app.run(43) == 43
        assert parent.lifecycle.drain()["admitted"] == 1
    finally:
        os.close(read_fd)
        os.waitpid(child_pid, 0)


@pytest.mark.parametrize("real_controller", [False, "idle", "tick", "reconcile"])
def test_nested_child_init_does_not_allocate_replacement_services_and_a_live_parents_child_rearms(sdk, app, monkeypatch, real_controller):
    from threading import Event, current_thread, main_thread

    entered, release = Event(), Event()
    busy_method = "_reconcile" if real_controller == "reconcile" else "tick"
    original = getattr(ObservationRuntime, busy_method)

    def busy_work(self, *args):
        if current_thread() is not main_thread():
            entered.set()
            assert release.wait(20)
        return original(self, *args)

    if real_controller:
        monkeypatch.setattr(ObservationRuntime, "start", _START_CONTROLLER)
    if real_controller in ("tick", "reconcile"):
        monkeypatch.setattr(ObservationRuntime, busy_method, busy_work)
    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
    # Rust delivery sends to a closed port here, and each re-armed child queues its own
    # self-metrics, so its shutdown would retry until its whole deadline: three nested children
    # must each finish well inside their parent's wait.
    sdk._shutdown_timeout_seconds = 1.0
    owner = sdk._observation_runtime
    artifact = json.loads(sil.compile_definition(json.dumps(source(app)).encode()).new_artifact().artifact_json)
    # With its encodings, as a server with the switch on sends it: the pair's spans and events
    # are native, so a re-armed child never reaches a Python output path.
    owner.client._current = configuration([artifact], encodings=_native_encodings(artifact))
    owner.tick()
    if real_controller == "reconcile":
        # A settled configuration isn't reconciled again, so the controller gets a new revision
        # to be inside `_reconcile` with when the fork happens.
        owner.client._current = configuration([artifact], revision=2, encodings=_native_encodings(artifact))
    if real_controller in ("tick", "reconcile"):
        assert entered.wait(3)
    inherited = (owner._native_events, owner.client)

    def child_cycle(depth):
        read_fd, write_fd = os.pipe()
        child_pid = os.fork()
        if child_pid == 0:
            os.close(read_fd)
            try:
                sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
                sdk.start()
                if real_controller:
                    # A live parent's child re-arms on its own thread, even one forked while the
                    # parent's controller was mid-pass; init() and start() change nothing.
                    release.set()  # This child's own controller passes through the patch.
                    native = import_module("struct_sdk_native._native")
                    deadline = time.monotonic() + 10
                    while native.rearm_state() != "armed":
                        assert time.monotonic() < deadline, native.rearm_state()
                        time.sleep(0.01)
                    rearmed = sdk._observation_runtime
                    assert rearmed is not owner and rearmed.pid == os.getpid()
                    assert rearmed._native_events is not owner._native_events
                    assert sdk._shutdown_job is not None
                else:
                    assert sdk._observation_runtime is owner
                    assert sdk._shutdown_job is None
                assert not owner.accepting
                assert (owner._native_events, owner.client) == inherited
                assert app.run(depth) == depth
                if depth > 1:
                    child_cycle(depth - 1)
                sdk.shutdown()
                result = {"ok": True}
            except BaseException as error:
                result = {"error": repr(error)}
            os.write(write_fd, json.dumps(result).encode())
            os._exit(0)
        os.close(write_fd)
        try:
            _wait_for_child(child_pid, read_fd)
            assert json.loads(os.read(read_fd, 4096)) == {"ok": True}
        finally:
            os.close(read_fd)
            os.waitpid(child_pid, 0)
    try:
        child_cycle(3)
        assert app.run(42) == 42
    finally:
        release.set()


@pytest.mark.parametrize("host_meter", [False, True])
def test_child_init_never_touches_locked_inherited_meter(sdk, host_meter):
    from opentelemetry.sdk.metrics import MeterProvider
    from opentelemetry.sdk.metrics.export import InMemoryMetricReader
    from opentelemetry.sdk.resources import Resource
    from opentelemetry.sdk.trace import TracerProvider
    from threading import Event, Thread

    trace.set_tracer_provider(TracerProvider(resource=Resource.create({"service.name": "acme-api"}), shutdown_on_exit=False))
    if host_meter:
        metrics.set_meter_provider(MeterProvider(metric_readers=[InMemoryMetricReader()], shutdown_on_exit=False))
    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", instrumentation_options={"metrics": {"enabled": False}})
    provider = metrics.get_meter_provider()
    if not host_meter:
        # Observation metrics are native: with metrics off and no host meter provider, nothing
        # installs one, so there is no meter for a child to touch.
        assert not isinstance(provider, MeterProvider)
        return
    readers = tuple(provider._measurement_consumer._reader_storages)
    entered, release = Event(), Event()

    def hold():
        with provider._measurement_consumer._lock:
            entered.set()
            release.wait(20)

    worker = Thread(target=hold, daemon=True)
    worker.start()
    assert entered.wait(3)
    read_fd, write_fd = os.pipe()
    child_pid = os.fork()
    if child_pid == 0:
        os.close(read_fd)
        try:
            sdk.init("rk-synthetic", api_url="http://127.0.0.1:2")
            sdk.start()
            sdk.shutdown()
            assert metrics.get_meter_provider() is provider
            assert tuple(provider._measurement_consumer._reader_storages) == readers
            assert not sdk._observation_runtime.accepting
            result = {"ok": True}
        except BaseException as error:
            result = {"error": repr(error)}
        os.write(write_fd, json.dumps(result).encode())
        os._exit(0)
    os.close(write_fd)
    try:
        _wait_for_child(child_pid, read_fd)
        assert json.loads(os.read(read_fd, 4096)) == {"ok": True}
    finally:
        release.set()
        worker.join(3)
        os.close(read_fd)
        os.waitpid(child_pid, 0)


def test_repeated_public_shutdown_retries_refused_physical_cleanup(sdk, monkeypatch):
    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
    owner = sdk._observation_runtime
    lifecycle = owner.lifecycle
    remove = lifecycle._installation.remove
    attempts = []

    def refuse_once():
        attempts.append(True)
        return len(attempts) > 1 and remove()

    monkeypatch.setattr(lifecycle._installation, "remove", refuse_once)
    sdk.shutdown()
    assert sdk._shutdown_finished.wait(3)
    assert not lifecycle._cleanup_complete
    deadline = sdk._shutdown_deadline
    executor = lifecycle._shutdown_executor
    sdk.shutdown()
    assert lifecycle._cleanup_complete
    assert len(attempts) == 2
    assert sdk._shutdown_deadline == deadline
    assert lifecycle._shutdown_executor is executor


def test_first_init_in_preloaded_worker_owns_shutdown(sdk):
    read_fd, write_fd = os.pipe()
    child_pid = os.fork()
    if child_pid == 0:
        os.close(read_fd)
        try:
            sdk.init(
                "rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False
            )
            owner = sdk._observation_runtime
            sdk.shutdown()
            result = {
                "pid_owned": sdk._pid == os.getpid(),
                "accepting": owner.accepting,
            }
        except BaseException as error:
            result = {"error": repr(error)}
        os.write(write_fd, json.dumps(result).encode())
        os._exit(0)
    os.close(write_fd)
    try:
        _wait_for_child(child_pid, read_fd)
        assert json.loads(os.read(read_fd, 4096)) == {
            "pid_owned": True,
            "accepting": False,
        }
    finally:
        os.close(read_fd)
        os.waitpid(child_pid, 0)


def test_failed_output_replacement_fences_removed_definition(sdk, app, pipeline, monkeypatch):
    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
    owner = sdk._observation_runtime
    providers(owner).logs.add_log_record_processor(
        SimpleLogRecordProcessor(pipeline.events)
    )
    health = record_health(owner)
    definition = source(app)
    first = json.loads(
        sil.compile_definition(json.dumps(definition).encode())
        .new_artifact()
        .artifact_json
    )
    owner.client._current = configuration([first])
    owner.tick()
    assert app.run(1) == 1
    assert owner.lifecycle.drain()["admitted"] == 1
    definition["on"][0]["emit"]["metrics"][0]["unit"] = "ms"
    second = json.loads(
        sil.compile_definition(json.dumps(definition).encode())
        .new_artifact()
        .artifact_json
    )
    # The replacement's output binding fails.
    from struct_sdk._observations import runtime

    def refused(*args):
        raise RuntimeError("output binding refused")

    monkeypatch.setattr(runtime, "output_binding", refused)
    owner.client._current = configuration([second], revision=2)
    for _ in range(2):
        with pytest.raises(RuntimeError, match="output binding refused"):
            owner.tick()
        assert app.run(2) == 2
        assert owner.lifecycle.drain()["admitted"] == 1
        assert owner._bindings == []
    assert any(
        item.attributes["struct.observations.reason"] == "installation_failed"
        for item in records(health)
    )


def test_unchanged_revision_keeps_its_one_output_binding(receiver, sdk, app):
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2", auto_instrument=False)
    owner = sdk._observation_runtime
    artifact = json.loads(
        sil.compile_definition(json.dumps(source(app)).encode())
        .new_artifact()
        .artifact_json
    )
    owner.client._current = configuration([artifact])
    owner.tick()
    for revision in range(2, 5):
        owner.client._current = configuration([artifact], revision=revision)
        owner.tick()
        assert owner._signature[1] == revision
        assert app.run(revision) == revision
        assert len(owner._bindings) == 1


@pytest.mark.parametrize("context_kind", ["copied", "original", "host_child"])
def test_child_init_restores_copied_context_without_detach_error(
    span_sdk, app, context_kind
):
    sdk = span_sdk
    import contextvars
    import logging
    from opentelemetry import baggage, context

    from struct_sdk._observations.native_events import otel_span_current

    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
    owner = sdk._observation_runtime
    # The Observation span is native and made current in OpenTelemetry's context too, as when
    # Struct is the only tracer, so the fork happens inside it.
    found = otel_span_current()
    assert found is not None and owner._native_events.native.set_span_current(*found)
    artifact = json.loads(
        sil.compile_definition(json.dumps(source(app)).encode())
        .new_artifact()
        .artifact_json
    )
    owner.client._current = configuration([artifact], encodings=_native_encodings(artifact))
    owner.tick()
    read_fd, write_fd = os.pipe()
    errors = []
    expected_parent = []
    observed = []

    class Errors(logging.Handler):
        def emit(self, record):
            errors.append(record.getMessage())

    handler = Errors()
    logging.getLogger("opentelemetry.context").addHandler(handler)

    def fork_worker():
        child_pid = os.fork()
        if child_pid == 0:
            os.close(read_fd)
            try:
                context.attach(baggage.set_baggage("child-only", "preserve"))
                sdk.init(
                    "rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False
                )
                result = {
                    "parent": trace.get_current_span() is expected_parent[0],
                    "baggage": baggage.get_baggage("child-only"),
                    "errors": errors,
                }
                sdk.shutdown()
            except BaseException as error:
                result = {"error": repr(error)}
            os.write(write_fd, json.dumps(result).encode())
            os._exit(0)
        os.close(write_fd)
        try:
            _wait_for_child(child_pid, read_fd)
            assert json.loads(os.read(read_fd, 4096)) == {
                "parent": True,
                "baggage": "preserve",
                "errors": [],
            }
        finally:
            os.waitpid(child_pid, 0)

    try:
        with sdk.get_tracer().start_as_current_span("host") as parent:
            expected_parent.append(parent)

            def body():
                # The Observation span is current here, inside the host's.
                observed.append(trace.get_current_span())
                if context_kind == "copied":
                    contextvars.copy_context().run(fork_worker)
                elif context_kind == "original":
                    fork_worker()
                else:
                    with sdk.get_tracer().start_as_current_span(
                        "nested-host"
                    ) as nested:
                        expected_parent[0] = nested
                        fork_worker()

            assert app.run(42, body) == 42
            assert observed and observed[0] is not parent
            assert observed[0].get_span_context().is_valid
            assert observed[0].get_span_context().trace_id == parent.get_span_context().trace_id
            assert trace.get_current_span() is parent
    finally:
        os.close(read_fd)
        logging.getLogger("opentelemetry.context").removeHandler(handler)


def test_deferred_worker_start_failure_is_contained_and_retryable(sdk, monkeypatch):
    from threading import Thread

    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False, defer_start=True)
    original_start = Thread.start
    armed = [False]
    refused = []

    def start(thread):
        if armed[0] and not refused:
            refused.append(thread.name)
            raise RuntimeError("host denied worker")
        return original_start(thread)

    monkeypatch.setattr(Thread, "start", start)
    read_fd, write_fd = os.pipe()
    child_pid = os.fork()
    if child_pid == 0:
        os.close(read_fd)
        try:
            armed[0] = True
            sdk.start()
            assert refused and not sdk._initialized and sdk._observation_runtime is None
            sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
            assert sdk._pid == os.getpid() and sdk._observation_runtime.accepting
            sdk.shutdown()
            result = {"ok": True}
        except BaseException as error:
            result = {"error": repr(error)}
        os.write(write_fd, json.dumps(result).encode())
        os._exit(0)
    os.close(write_fd)
    try:
        _wait_for_child(child_pid, read_fd)
        assert json.loads(os.read(read_fd, 4096)) == {"ok": True}
        assert sdk._observation_runtime is None
    finally:
        os.close(read_fd)
        os.waitpid(child_pid, 0)


def test_a_rearmed_runtime_settles_through_the_controllers_weak_proxy(sdk, monkeypatch):
    """The controller holds its runtime as a weak proxy, which can't be hashed: settling a re-arm
    from there must still release its hold and finish the process's re-arm."""
    import weakref

    from struct_sdk._observations import runtime as runtime_module

    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
    owner = sdk._observation_runtime
    native = runtime_module._native_module()
    finished = []

    class Recording:
        def __getattr__(self, name):
            return getattr(native, name)

        def finish_rearm(self, generation):
            finished.append(generation)

    monkeypatch.setattr(runtime_module, "_native_module", Recording)
    monkeypatch.setattr(runtime_module, "_rearm_pending", {owner._rearm_token})
    monkeypatch.setattr(owner, "_rearm_generation", 7)
    monkeypatch.setattr(owner, "_settled", ("settled",))
    ObservationRuntime._finish_rearm(weakref.proxy(owner))
    assert finished == [7] and runtime_module._rearm_pending == set()
    assert owner._rearm_generation is None


def test_a_controller_that_cannot_start_clears_both_live_markers(sdk, monkeypatch):
    """Otherwise a child forked after the failed start would try to re-arm from it."""
    from threading import Thread

    from struct_sdk._observations import runtime as runtime_module

    # The fixture stubs the runtime's start; this test is about the real one.
    monkeypatch.setattr(ObservationRuntime, "start", _START_CONTROLLER)

    native = runtime_module._native_module()
    live = []

    class Recording:
        def __getattr__(self, name):
            return getattr(native, name)

        def set_process_live(self, value):
            live.append(value)
            native.set_process_live(value)

    monkeypatch.setattr(runtime_module, "_native_module", Recording)
    original_start = Thread.start

    def start(thread):
        if thread.name == "struct-observations":
            raise RuntimeError("host denied the controller")
        return original_start(thread)

    monkeypatch.setattr(Thread, "start", start)
    try:
        sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
    except RuntimeError:
        pass
    assert live[:1] == [True] and live[-1] is False
    assert runtime_module._live == []


def test_public_shutdown_does_not_wait_for_config_startup_lock(monkeypatch):
    import time
    from threading import Event, Thread

    entered, resume, stopped = Event(), Event(), Event()
    original_start = Thread.start

    def start(thread):
        if thread.name == "struct-sdk-observation-config":
            entered.set()
            assert resume.wait(3)
        return original_start(thread)

    monkeypatch.setattr(Thread, "start", start)
    monkeypatch.setattr(ObservationConfigClient, "_run", lambda self: None)
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    instance = core.StructSDK()
    initializer = Thread(
        target=lambda: instance.init(
            "rk-synthetic",
            api_url="http://127.0.0.1:2",
            auto_instrument=False,
            shutdown_timeout_seconds=0.01,
        )
    )
    closer = Thread(target=lambda: (instance.shutdown(), stopped.set()))
    try:
        initializer.start()
        assert entered.wait(3)
        started = time.monotonic()
        closer.start()
        assert stopped.wait(0.3), "shutdown blocked on the configuration startup lock"
        assert time.monotonic() - started < 0.3
    finally:
        resume.set()
        initializer.join(3)
        if closer.ident is not None:
            closer.join(3)
        instance.shutdown()
        assert instance._shutdown_finished.wait(3)


@pytest.mark.parametrize("shape", ["pair", "point"])
def test_generation_retirement_preserves_delivery_before_output_lookup(
    sdk, app, pipeline, monkeypatch, shape
):
    from threading import Event, Thread

    from struct_sdk._observations import runtime

    # Retirement while a delivery is in flight is under test. Without event encodings, native
    # refuses these bindings' event layouts, so their records reach Python's consumer (which
    # emits nothing): the one delivery a callback can hold in flight.
    entered, resume = Event(), Event()

    def delayed(record):
        if record.generation == 1 and record.completion == (
            "started" if shape == "pair" else "point"
        ):
            entered.set()
            assert resume.wait(3)

    monkeypatch.setattr(runtime, "_no_python_output", delayed)
    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
    owner = sdk._observation_runtime
    unbound = []
    unbind = type(owner._native_events).unbind

    def unbinding(self, key):
        unbound.append(key)
        return unbind(self, key)

    monkeypatch.setattr(type(owner._native_events), "unbind", unbinding)
    definition = (
        source(app)
        if shape == "pair"
        else {
            "target": {"module": app.__name__, "symbol": "run"},
            "at": {"event": "return"},
            "capture": {},
            "emit": {
                "event": {"name": "late.point"},
                "metrics": [{"name": "late.count", "type": "counter", "unit": "{call}", "value": 1}],
            },
        }
    )
    artifact = json.loads(
        sil.compile_definition(json.dumps(definition).encode())
        .new_artifact()
        .artifact_json
    )
    owner.client._current = configuration([artifact])
    owner.tick()
    result = []
    worker = Thread(target=lambda: result.append(app.run(42)))
    try:
        worker.start()
        assert entered.wait(3)
        assert owner.lifecycle.drain()["in_flight"] == 1
        # Each revision replaces the membership, so each replaces the binding; a revision
        # that left it as it was would keep it.
        def member(revision):
            return [
                {
                    "definitionId": artifact["definition_id"],
                    "token": f"member-{revision}",
                    "owner": {"kind": "baseline"},
                    "retirementGeneration": 0,
                }
            ]

        owner.client._current = configuration([artifact], revision=2, memberships=member(2))
        owner.tick()
        # Replaced, and its native registrations ended only once the delivery already admitted
        # has finished.
        assert owner._signature[1] == 2
        assert owner._installer.retired == 1 and unbound == []
        owner.client._current = configuration([artifact], revision=3, memberships=member(3))
        owner.tick()
        assert owner._signature[1] == 3 and owner._installer.retired == 2 and unbound == []
    finally:
        resume.set()
        worker.join(3)
    assert result == [42]
    owner.tick()
    assert owner._installer.retired == 0
    assert sorted(key[0] for key in unbound) == [1, 2]
    assert len(owner._bindings) == 1


def test_observations_keep_no_private_metric_reader(sdk):
    """Observation metrics and the SDK's own counters are native metric points: no private meter
    provider, reader or thread exists to stop at shutdown or abandon in a forked child."""
    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False, shutdown_timeout_seconds=0)
    assert not [t for t in threading.enumerate() if "MetricReader" in type(t).__name__ or "metric" in t.name.lower()]
    sdk.shutdown()
    assert sdk._shutdown_finished.wait(3)


@pytest.mark.parametrize("auto_instrument", [False, True])
def test_deferred_workers_capture_with_fresh_process_owned_services(sdk, app, auto_instrument):
    from threading import enumerate as threads

    artifact = json.loads(sil.compile_definition(json.dumps(source(app)).encode()).new_artifact().artifact_json)
    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=auto_instrument, defer_start=True)
    before = tuple(threads())
    for _ in range(3):
        read_fd, write_fd = os.pipe()
        child_pid = os.fork()
        if child_pid == 0:
            os.close(read_fd)
            try:
                sdk.start()
                owner = sdk._observation_runtime
                assert owner.pid == sdk._shutdown_job.pid == os.getpid()
                owner.client._current = configuration([artifact])
                owner.tick()
                assert app.run(42) == 42
                assert owner.lifecycle.drain()["admitted"] == 1
                sdk.shutdown()
                assert not owner.accepting
                result = {"ok": True}
            except BaseException as error:
                result = {"error": repr(error)}
            os.write(write_fd, json.dumps(result).encode())
            os._exit(0)
        os.close(write_fd)
        try:
            _wait_for_child(child_pid, read_fd)
            assert json.loads(os.read(read_fd, 4096)) == {"ok": True}
        finally:
            os.close(read_fd)
            os.waitpid(child_pid, 0)
        assert sdk._observation_runtime is sdk._shutdown_job is None
        assert tuple(threads()) == before


@pytest.mark.parametrize("replace_declaration", [False, True])
@pytest.mark.parametrize("unwind", [False, True])
@pytest.mark.parametrize("initialize_thread", [False, True])
def test_child_init_under_host_span_restores_parent_after_original_return(
    span_sdk, app, replace_declaration, unwind, initialize_thread
):
    """A child forked inside the Observation span, under a newer host span that hides Struct's
    attachment, initializes again; once the original frame returns or unwinds in the child, the
    host's parent is current again (the deferred fork cleanup)."""
    sdk = span_sdk
    from threading import Thread

    from opentelemetry import baggage, context

    from struct_sdk._observations.native_events import otel_span_current

    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
    inherited = sdk._observation_runtime
    # The Observation span is native and made current in OpenTelemetry's context too, as when
    # Struct is the only tracer.
    found = otel_span_current()
    assert found is not None and inherited._native_events.native.set_span_current(*found)
    artifact = json.loads(
        sil.compile_definition(json.dumps(source(app)).encode())
        .new_artifact()
        .artifact_json
    )
    inherited.client._current = configuration([artifact], encodings=_native_encodings(artifact))
    inherited.tick()
    read_fd, write_fd = os.pipe()
    parent_pid = os.getpid()
    child_pid = None
    result = {}
    observed = []

    with sdk.get_tracer().start_as_current_span("host") as parent:

        def body():
            nonlocal child_pid
            # The Observation span is current here, inside the host's, before the newer host span.
            observed.append(trace.get_current_span())
            with sdk.get_tracer().start_as_current_span("nested-host") as nested:
                child_pid = os.fork()
                if child_pid == 0:
                    os.close(read_fd)
                    if replace_declaration:
                        app.run = lambda value, body=None: value
                    context.attach(baggage.set_baggage("host-key", "preserved"))

                    def initialize():
                        sdk.init(
                            "rk-synthetic",
                            api_url="http://127.0.0.1:2",
                            auto_instrument=False,
                        )

                    if initialize_thread:
                        worker = Thread(target=initialize)
                        worker.start()
                        worker.join(3)
                        assert not worker.is_alive()
                    else:
                        initialize()
                    result["active_host_preserved"] = trace.get_current_span() is nested
                    result["baggage"] = baggage.get_baggage("host-key")
            if unwind:
                raise ValueError("host exception unchanged")

        if unwind:
            with pytest.raises(ValueError, match="^host exception unchanged$"):
                app.run(42, body)
        else:
            assert app.run(42, body) == 42
        if os.getpid() != parent_pid:
            span_context = observed[0].get_span_context()
            result["observation_span"] = (
                observed[0] is not parent
                and span_context.is_valid
                and span_context.trace_id == parent.get_span_context().trace_id
            )
            result["parent_restored"] = trace.get_current_span() is parent
            with sdk.get_tracer().start_as_current_span("next-host-call") as next_span:
                result["next_parent"] = (
                    next_span.parent.span_id == parent.get_span_context().span_id
                )
            result["hooks_removed"] = inherited.lifecycle._cleanup_complete
            os.write(write_fd, json.dumps(result).encode())
            os._exit(0)
        # The parent's own invocation ended its Observation span and restored the host's.
        assert observed and observed[0] is not parent and observed[0].get_span_context().is_valid
        assert trace.get_current_span() is parent
    os.close(write_fd)
    try:
        _wait_for_child(child_pid, read_fd)
        assert json.loads(os.read(read_fd, 4096)) == {
            "observation_span": True,
            "active_host_preserved": True,
            "parent_restored": True,
            "next_parent": True,
            "hooks_removed": True,
            "baggage": "preserved",
        }
    finally:
        os.close(read_fd)
        os.waitpid(child_pid, 0)


@pytest.mark.parametrize("mode", ["owned", "attach", "isolated"])
def test_a_policy_withdrawal_retires_capture_and_a_later_full_descriptor_restores_it(
    span_sdk, app, pipeline, monkeypatch, mode
):
    """an authenticated ``disabled`` descriptor retires installed capture through the
    worker-owned lifecycle. In-flight calls finish normally; failures never retire anything."""
    sdk = span_sdk
    from threading import Event, Thread

    from struct_sdk._observations.config import Disabled
    from datetime import datetime, timezone

    if mode == "attach":
        monkeypatch.setattr(trace, "get_tracer_provider", lambda: pipeline.traces)
        monkeypatch.setattr(_logs, "get_logger_provider", lambda: pipeline.logs)
        monkeypatch.setattr(metrics, "get_meter_provider", lambda: pipeline.metrics)
    sdk.init(
        "rk-synthetic",
        endpoint="http://127.0.0.1:1",
        api_url="http://127.0.0.1:2",
        service_name="acme-api",
        environment="production",
        auto_instrument=mode != "isolated",
    )
    owner = sdk._observation_runtime
    assert owner is not None and owner.lifecycle is not None
    health_sent = record_health(owner)
    if mode != "attach":
        providers(owner).traces.add_span_processor(SimpleSpanProcessor(pipeline.spans))
        providers(owner).logs.add_log_record_processor(SimpleLogRecordProcessor(pipeline.events))
    artifact = json.loads(
        sil.compile_definition(json.dumps(source(app)).encode()).new_artifact().artifact_json
    )
    config = configuration([artifact], encodings=_native_encodings(artifact))
    owner.client._current = config
    owner.tick()
    assert owner.lifecycle.drain()["generation"] == 1

    def observed_spans():
        # Captured natively and sent only to Struct.
        assert not [s for s in pipeline.spans.get_finished_spans() if s.name == "observed.run"]
        return range(_spans_written(owner))

    assert app.run(1) == 1
    assert len(observed_spans()) == 1

    # A failure of any kind keeps the verified configuration: capture goes on.
    owner.client._status = replace(owner.client._status, reason="configuration_unavailable", code="http_503")
    owner.tick()
    assert app.run(2) == 2
    assert len(observed_spans()) == 2

    # An in-flight call is admitted when the withdrawal lands; it finishes with its result and context.
    entered, resume = Event(), Event()
    outcome = []

    def body():
        entered.set()
        assert resume.wait(5)

    def work():
        with pipeline.traces.get_tracer("host").start_as_current_span("thread-parent") as parent:
            outcome.append(app.run(3, body))
            outcome.append(trace.get_current_span() is parent)

    worker = Thread(target=work)
    worker.start()
    assert entered.wait(5)

    disabled = Disabled("tenant_1", "client_not_approved", "below minimum", datetime.now(timezone.utc))
    owner.client._current = None
    owner.client._disabled = disabled
    owner.client._status = replace(owner.client._status, reason=None, code=None, disabled=disabled.code)
    owner.tick()
    resume.set()
    worker.join(5)
    assert outcome == [3, True]
    spans_after_disable = len(observed_spans())
    assert spans_after_disable >= 2

    for _ in range(50):  # The bindings retire once the admitted call has left.
        owner.tick()
        if not owner._bindings:
            break
    assert owner._bindings == []
    assert owner.lifecycle.drain()["generation"] == 2
    assert app.run(4) == 4  # The function still works; it is simply no longer observed.
    assert len(observed_spans()) == spans_after_disable
    before_events = len(pipeline.events.get_finished_logs())
    assert app.run(5) == 5
    assert len(pipeline.events.get_finished_logs()) == before_events
    health = [
        r.attributes for r in records(health_sent)
        if r.attributes["struct.observations.condition_key"] == "client_policy"
    ]
    assert len(health) == 1
    assert health[0]["struct.observations.reason"] == "stopped"
    assert health[0]["struct.observations.code"] == "client_not_approved"
    owner.tick()  # Still disabled: nothing is re-reported, nothing changes.
    assert owner.lifecycle.drain()["generation"] == 2
    assert owner._disabled_reported == ("client_not_approved", "below minimum")

    # Re-enabled: the next full descriptor installs again from a fresh base.
    owner.client._disabled = None
    owner.client._status = replace(owner.client._status, disabled=None)
    owner.client._current = configuration([artifact], revision=3, encodings=_native_encodings(artifact))
    owner.tick()
    assert owner.lifecycle.drain()["generation"] == 3
    assert app.run(6) == 6
    assert len(observed_spans()) == spans_after_disable + 1
    assert owner._bindings
    sdk.shutdown()
    assert owner.lifecycle.drain()["entries"] == 0


@pytest.mark.parametrize("parented", [True, False])
def test_public_init_native_event_goes_only_to_struct_whatever_the_host_policy(receiver, sdk, app, pipeline, monkeypatch, parented):
    from contextlib import nullcontext

    def returned(receiver, artifact):
        return [r for resource in delivered(receiver, [artifact]) for scope in resource.scope_logs
                for r in scope.log_records if r.event_name == "native.returned"]

    _logs.set_logger_provider(pipeline.logs)
    unset_meter = metrics.get_meter_provider()
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=True,
             redact_attributes=["secret*"], instrumentation_options={"metrics": {"enabled": False}})
    owner = sdk._observation_runtime
    assert owner is not None and owner._native_events is not None
    definition = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
                  "capture": {"value": {"read": "result", "type": "int"}},
                  "emit": {"event": {"name": "native.returned", "attributes": {"value": {"field": "value"}, "secret.key": {"field": "value"}}}}}
    artifact = json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)
    owner.client._current = configuration([artifact])
    owner.tick()
    # Installed with a native layout alone, built in native.
    assert len(owner._bindings) == 1
    scope = (providers(owner).traces.get_tracer("host").start_as_current_span("request")
             if parented else nullcontext(trace.get_current_span()))
    with scope as parent:
        assert app.run(42) == 42
        expected = parent.get_span_context()
        assert trace.get_current_span() is parent
    assert flush(owner)
    stats = owner._native_events.native.stats()
    assert stats["admitted"] == 1
    assert stats["queued_records"] == 0
    [record] = returned(receiver, artifact)
    attrs = {item.key: item.value for item in record.attributes}
    assert record.event_name == "native.returned"
    assert attrs["value"].int_value == 42
    # A redacted attribute is left out, and its field state says why.
    assert "secret.key" not in attrs
    assert json.loads(attrs["struct.capture.field_states"].string_value) == {"secret.key": "redacted"}
    assert attrs["code.function.name"].string_value == app.__name__ + ".run"
    # The selected target's file and line, handed from native selection as plain values.
    code = app.run.__code__
    assert attrs["code.file.path"].string_value == code.co_filename
    assert attrs["code.line.number"].int_value == code.co_firstlineno
    assert json.loads(attrs["struct.capture.refs"].string_value)[0]["publication_revision"] == 1
    assert int.from_bytes(record.trace_id) == expected.trace_id
    assert int.from_bytes(record.span_id) == expected.span_id
    assert record.flags == int(expected.trace_flags)
    if not parented:
        assert not record.trace_id and not record.span_id
    assert outcomes(owner)["accepted"] == 1
    # The host's logger policy never applies to an Observation event: a processor added at
    # runtime, a disabled logger, tighter OTel limits or new redaction patterns change nothing.
    providers(owner).logs.add_log_record_processor(SimpleLogRecordProcessor(pipeline.events))
    logger = owner._sdk()._logger_provider.get_logger("struct.capture")
    limit = logger._log_record_limits.max_log_record_attributes
    logger._logger_config.is_enabled = False
    logger._log_record_limits.max_log_record_attributes = 1
    monkeypatch.setattr(core, "_redact_patterns", ("value",))
    try:
        assert app.run(43) == 43
    finally:
        logger._logger_config.is_enabled = True
        logger._log_record_limits.max_log_record_attributes = limit
    assert flush(owner)
    assert owner._native_events.native.stats()["admitted"] == 2
    assert [r for r in pipeline.events.get_finished_logs() if r.log_record.event_name == "native.returned"] == []
    [_, record] = returned(receiver, artifact)
    attrs = {item.key: item.value for item in record.attributes}
    assert attrs["value"].int_value == 43
    # The code location comes from the plain tuple native selection handed over.
    assert attrs["code.function.name"].string_value == app.__name__ + ".run"
    assert (attrs["code.file.path"].string_value, attrs["code.line.number"].int_value) == (
        code.co_filename,
        code.co_firstlineno,
    )
    assert outcomes(owner)["accepted"] == 2
    assert _logs.get_logger_provider() is pipeline.logs
    assert metrics.get_meter_provider() is unset_meter
    assert owner._native_events.budget.outstanding() == (0, 0)


def test_a_redaction_pattern_native_cannot_take_installs_no_event_and_startup_goes_on(sdk, app):
    """A lone surrogate kept from `STRUCT_REDACT_ATTRIBUTES` can't cross to native. Startup goes on,
    but no native owner took the layout policy, so a standalone event is not installed and never
    bound in Python: its binding condition says why."""
    sdk.init("rk-synthetic", endpoint="http://127.0.0.1:1", api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False,
             redact_attributes=["secret*", "\udcff"])
    owner = sdk._observation_runtime
    assert owner is not None and owner.lifecycle is not None and owner.lifecycle.reason is None
    definition = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
                  "capture": {"value": {"read": "result", "type": "int"}},
                  "emit": {"event": {"name": "python.returned", "attributes": {"value": {"field": "value"}, "secret.key": "hidden"}}}}
    artifact = json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)
    owner.client._current = configuration([artifact])
    owner.tick()
    assert app.run(42) == 42
    conditions = {key: entry.condition.code for key, entry in owner.health._entries.items()}
    assert "events_unavailable" in conditions.values(), conditions


def test_an_unproven_trace_context_sends_the_event_without_context_and_counts_it(receiver, sdk, app, monkeypatch):
    from struct_sdk._observations import native_events
    calls = []

    def current_trace():
        calls.append(1)
        raise RuntimeError("never called on an event")

    # A callable the proof cannot accept: the trace context is unproven, so no event calls it.
    monkeypatch.setattr(native_events, "current_trace", current_trace)
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    assert owner._native_events is not None
    definition = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
                  "capture": {"value": {"read": "result", "type": "int"}},
                  "emit": {"event": {"name": "point", "attributes": {"value": {"field": "value"}}}}}
    artifact = json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)
    owner.client._current = configuration([artifact])
    owner.tick()
    with providers(owner).traces.get_tracer("host").start_as_current_span("request") as parent:
        assert app.run(42) == 42
        assert trace.get_current_span() is parent
    assert calls == []
    assert flush(owner)
    stats = owner._native_events.native.stats()
    # Sent natively, without trace context, and counted; never sent through the provider. The
    # health lane took the `trace_context` health condition the failed proof reported.
    assert (stats["admitted"], stats["health_admitted"]) == (1, 1)
    assert stats["context_unproven"] == 1
    assert owner._native_events.native.stats()["context_unproven"] == 1
    [record] = [
        record
        for resource in delivered(receiver, [artifact])
        for scope in resource.scope_logs
        for record in scope.log_records
        if record.event_name == "point"
    ]
    # Without trace context: not the host's span, and no stale or partial IDs.
    assert record.trace_id == b"" and record.span_id == b"" and record.flags == 0
    assert {a.key: a.value for a in record.attributes}["value"].int_value == 42
    # The event, and the `trace_context` health condition the failed proof reported.
    assert outcomes(owner)["accepted"] == 1
    assert health_outcomes(owner._native_events.native) == {"accepted": 1}
    assert owner.lifecycle.drain()["entries"] == 0
    assert owner._native_events.budget.outstanding() == (0, 0)


def test_a_faulted_native_event_is_refused_and_counted_never_sent_another_way(receiver, sdk, app):
    """A contained panic in the native event write refuses that event, counted `snapshot_failed`;
    nothing sends it another way, and the next event is native again."""
    from struct_sdk_native import _native

    if not hasattr(_native, "_adapter_events_panic"):
        if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER") == "1":
            pytest.fail("needs the compiled module built with the adapter-test-surface feature")
        pytest.skip("needs the compiled module built with the adapter-test-surface feature")
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    definition = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
                  "capture": {"value": {"read": "result", "type": "int"}},
                  "emit": {"event": {"name": "point", "attributes": {"value": {"field": "value"}}}}}
    artifact = json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)
    owner.client._current = configuration([artifact])
    owner.tick()
    _native._adapter_events_panic(True)
    try:
        assert app.run(41) == 41
    finally:
        _native._adapter_events_panic(False)
    assert flush(owner)
    assert owner._native_events.native.stats()["snapshot_failed"] == 1
    assert outcomes(owner)["snapshot_failed"] == 1
    assert app.run(43) == 43
    assert flush(owner)
    assert owner._native_events.native.stats()["admitted"] == 1
    values = [
        {a.key: a.value for a in record.attributes}["value"].int_value
        for resource in delivered(receiver, [artifact])
        for scope in resource.scope_logs
        for record in scope.log_records
        if record.event_name == "point"
    ]
    assert values == [43]
    assert owner._native_events.budget.outstanding() == (0, 0)


def test_every_fork_moves_the_generation_even_with_no_owner_alive():
    """Each fork moves the native fork generation, with no SDK instance or lifecycle owner alive.

    The process ID alone cannot tell a worker from an exited ancestor whose number it was given.
    The generation differs in every descendant, whatever the number.
    """
    import struct_sdk_native._native as native

    if not hasattr(native, "_adapter_fork_generation"):
        if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER") == "1":
            pytest.fail("needs the compiled module built with the adapter-test-surface feature")
        pytest.skip("needs the compiled module built with the adapter-test-surface feature")
    start = native._adapter_fork_generation()
    read_fd, write_fd = os.pipe()
    child_pid = os.fork()
    if child_pid == 0:
        os.close(read_fd)
        counts = [native._adapter_fork_generation()]
        inner_read, inner_write = os.pipe()
        worker = os.fork()
        if worker == 0:
            os.write(inner_write, str(native._adapter_fork_generation()).encode())
            os._exit(0)
        os.waitpid(worker, 0)
        counts += [int(os.read(inner_read, 64)), native._adapter_fork_generation()]
        os.write(write_fd, json.dumps(counts).encode())
        os._exit(0)
    os.close(write_fd)
    try:
        _wait_for_child(child_pid, read_fd)
        child, worker, child_after = json.loads(os.read(read_fd, 4096))
    finally:
        os.close(read_fd)
        os.waitpid(child_pid, 0)
    assert (child, worker, child_after) == (start + 1, start + 2, start + 1)
    assert native._adapter_fork_generation() == start  # A fork changes nothing in the parent.


def test_context_manager_rebound_to_its_generator_is_installed_again(span_sdk):
    """The code generation is unchanged by the rebinding; only what the name holds differs."""
    sdk = span_sdk
    mod = types.ModuleType("_observation_rebind_app")
    exec(  # noqa: S102 - fixed synthetic host
        compile(
            "from contextlib import contextmanager\n\n\n"
            "@contextmanager\ndef scope(value):\n    yield value\n",
            "/app/observation_rebind.py",
            "exec",
        ),
        mod.__dict__,
    )
    sys.modules[mod.__name__] = mod
    try:
        sdk.init(
            "rk-synthetic",
            endpoint="http://127.0.0.1:1",
            api_url="http://127.0.0.1:2",
            service_name="acme-api",
            environment="production",
            auto_instrument=False,
            # The span below is OpenTelemetry's, so it is the trace source where ddtrace is installed.
            trace_source="opentelemetry",
        )
        owner = sdk._observation_runtime
        definition = {
            "target": {"module": mod.__name__, "symbol": "scope"},
            "start": {"at": {"event": "enter"}, "capture": {}},
            "end": {"events": ["return", "unwind"]},
            "emit": {
                "span": {"name": "observed.scope", "kind": "internal", "parent": "current"}
            },
            "on": [
                {
                    "at": {"event": "return"},
                    "capture": {},
                    "emit": {"event": {"name": "returned"}},
                }
            ],
        }
        artifact = json.loads(
            sil.compile_definition(json.dumps(definition).encode())
            .new_artifact()
            .artifact_json
        )
        from struct_sdk._observations.native_events import otel_span_current

        # Struct's span is set current in OpenTelemetry's context too, as when it is the only
        # tracer, so the body can see it.
        assert owner._native_events.native.set_span_current(*otel_span_current())
        owner.client._current = configuration([artifact], encodings=_native_encodings(artifact))
        owner.tick()
        installed = owner.lifecycle.drain()["generation"]
        tracer = providers(owner).traces.get_tracer("host")
        with tracer.start_as_current_span("request") as parent:
            with mod.scope(1):
                # Held across the yield: the body runs inside the Observation's span.
                inside = trace.get_current_span().get_span_context()
                assert inside.is_valid and inside.trace_id == parent.get_span_context().trace_id
                assert inside.span_id != parent.get_span_context().span_id
            assert trace.get_current_span() is parent
        assert _spans_written(owner) == 1
        code = mod.scope.__wrapped__.__code__
        mod.scope = mod.scope.__wrapped__
        owner.tick()
        assert mod.scope.__code__ is code
        assert owner.lifecycle.drain()["generation"] == installed + 1
        with tracer.start_as_current_span("request") as parent:
            items = mod.scope(2)
            assert next(items) == 2
            # A plain generator now: its yield gives the consumer its own context back.
            assert trace.get_current_span() is parent
            assert list(items) == []
        assert _spans_written(owner) == 2
        assert owner.lifecycle.drain()["entries"] == 0
    finally:
        del sys.modules[mod.__name__]


def test_shutdown_closes_the_native_event_owner_even_when_no_event_ever_bound(sdk):
    """The native owner (and its ring keeper) exists from init(), before any binding hands it to
    the branch; shutdown with no Observations at all must still close it."""
    sdk.init("rk-synthetic", endpoint="http://127.0.0.1:1", api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    configured = owner._native_events
    assert configured is not None
    assert configured.native.stats()["closed"] == 0
    sdk.shutdown()
    assert configured.native.stats()["closed"] == 1


@pytest.mark.parametrize("raised", [RuntimeError, KeyboardInterrupt])
def test_a_native_owner_that_fails_to_finish_is_closed_and_never_attached(sdk, monkeypatch, raised):
    """A failure while the owner is built closes the half-built owner, so no ring keeper is left
    behind, and the runtime holds none."""
    from struct_sdk._observations import native_events

    built = []
    real = native_events.NativeEvents.__init__

    def record(self, events, *args):
        built.append(events)
        real(self, events, *args)

    def fail(self):
        # A fault, or the host's own Ctrl-C landing in the init-time proof: init() never raises
        # so both are contained.
        raise raised("context proof fault")

    monkeypatch.setattr(native_events.NativeEvents, "__init__", record)
    monkeypatch.setattr(native_events.NativeEvents, "arm_context", fail)
    sdk.init("rk-synthetic", endpoint="http://127.0.0.1:1", api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    assert owner._native_events is None
    assert len(built) == 1 and built[0].stats()["closed"] == 1


def test_events_read_ddtrace_on_every_event_when_detected_at_init(receiver, sdk, app, monkeypatch):
    from struct_sdk_native import sil

    from .test_observation_ddtrace_source import SPAN_ID, TRACE_ID, Span, install

    tracer = install(monkeypatch, "3.x and 4.x")
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    events = owner._native_events
    assert events is not None and events.trace_source == "ddtrace"
    definition = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
                  "capture": {"value": {"read": "result", "type": "int"}},
                  "emit": {"event": {"name": "point", "attributes": {"value": {"field": "value"}}}}}
    artifact = json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)
    owner.client._current = configuration([artifact])
    owner.tick()
    tracer.span = Span(TRACE_ID, SPAN_ID)
    assert app.run(1) == 1
    tracer.span = Span(TRACE_ID, 9)
    assert app.run(2) == 2
    tracer.fail = True
    assert app.run(3) == 3
    tracer.fail = False

    # What the host's own signal handler raises inside the call (Ctrl-C, or a SIGTERM handler
    # calling `sys.exit`) is the host's: raised again on the main thread, never swallowed.
    for raised in (KeyboardInterrupt, SystemExit):
        tracer.interrupt = raised
        try:
            with pytest.raises(raised):
                app.run(4)
                for _ in range(10_000):
                    pass
        finally:
            tracer.interrupt = None
    # On a worker thread it is that thread's own (a `BaseException` a job runner injects there):
    # given back on that thread, and nothing reaches the main thread.
    tracer.interrupt = KeyboardInterrupt
    seen = []

    def job() -> None:
        try:
            app.run(5)
            for _ in range(10_000):
                pass
            seen.append("finished")
        except (KeyboardInterrupt, SystemExit) as error:
            seen.append(type(error).__name__)

    try:
        worker = threading.Thread(target=job)
        worker.start()
        worker.join(10)
        for _ in range(10_000):
            pass  # nor on the main thread
    finally:
        tracer.interrupt = None
    assert not worker.is_alive() and seen == ["KeyboardInterrupt"]
    assert flush(owner)
    records = {
        {a.key: a.value for a in record.attributes}["value"].int_value: record
        for resource in delivered(receiver, [artifact])
        for scope in resource.scope_logs
        for record in scope.log_records
        if record.event_name == "point"
    }
    # Each event reads the span current when it fires.
    assert int.from_bytes(records[1].trace_id) == TRACE_ID and int.from_bytes(records[1].span_id) == SPAN_ID
    assert int.from_bytes(records[2].span_id) == 9 and records[2].flags == 1
    # A tracer fault sends the event without trace context; the host never sees it.
    assert records[3].trace_id == b"" and records[3].span_id == b""
    assert records[4].trace_id == b"" and records[5].trace_id == b""
    stats = owner._native_events.native.stats()
    assert stats["admitted"] == 6 and stats["context_unproven"] == 4
    # A failed read is unproven only, never also counted as a read with no span.
    assert stats["context_traced"] == 2 and stats["context_empty"] == 0



@pytest.mark.parametrize(
    ("when", "sent"),
    [({"ne": [{"field": "value"}, "short"]}, True), ({"eq": [{"field": "value"}, "short"]}, False)],
    ids=["ne is true", "eq is false"],
)
def test_a_string_over_the_limit_is_sent_cut_and_compares_unequal_to_a_shorter_one(
    receiver, sdk, app, monkeypatch, when, sent
):
    """A captured string over the 4 KB read limit is sent cut to it at a character, with field
    state `truncated`, and `==` or `!=` against a shorter literal is decided, not skipped."""
    from struct_sdk_native import sil

    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    definition = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
                  "capture": {"value": {"read": "result", "type": "string"}}, "when": when,
                  "emit": {"event": {"name": "point", "attributes": {"value": {"field": "value"}}}}}
    artifact = json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)
    owner.client._current = configuration([artifact])
    owner.tick()
    assert owner._native_events is not None
    long = "a" + "é" * 5000  # 10,001 bytes of UTF-8; the cut at 4,096 falls inside a character
    assert app.run(long) == long
    assert flush(owner)
    records = [
        record
        for resource in delivered(receiver, [artifact])
        for scope in resource.scope_logs
        for record in scope.log_records
        if record.event_name == "point"
    ]
    if not sent:
        assert records == []
        return
    (record,) = records
    attributes = {a.key: a.value for a in record.attributes}
    value = attributes["value"].string_value
    assert long.startswith(value) and len(value.encode()) == 4095
    assert json.loads(attributes["struct.capture.field_states"].string_value) == {"value": "truncated"}
    assert owner._native_events.native.stats()["truncated"] == 1



def test_an_exception_over_the_limit_keeps_its_message_start_and_its_innermost_frames(receiver, sdk, app, monkeypatch):
    """At `unwind`, a message over the 4 KB read limit is sent as its start, and a stack trace
    over it as its innermost frames that fit (where it was raised), with a line saying how many
    outer frames it left out; both marked `truncated`."""
    from struct_sdk_native import sil

    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    definition = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "unwind"},
                  "capture": {"message": {"read": "exception.message", "type": "string"},
                              "trace": {"read": "exception.stacktrace", "type": "string"}},
                  "emit": {"event": {"name": "failed", "attributes": {"message": {"field": "message"},
                                                                      "trace": {"field": "trace"}}}}}
    artifact = json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)
    owner.client._current = configuration([artifact])
    owner.tick()
    assert owner._native_events is not None
    # A recursive function in a file with a long name: 20 frames of about 360 bytes each.
    namespace: dict = {}
    exec(compile("def dive(n):\n    if n == 0:\n        raise ValueError('x' * 5000)\n    dive(n - 1)\n",
                 "/app/" + "d" * 300 + ".py", "exec"), namespace)
    with pytest.raises(ValueError):
        app.run(1, lambda: namespace["dive"](20))
    assert flush(owner)
    (record,) = [
        record
        for resource in delivered(receiver, [artifact])
        for scope in resource.scope_logs
        for record in scope.log_records
        if record.event_name == "failed"
    ]
    attributes = {a.key: a.value for a in record.attributes}
    assert attributes["message"].string_value == "x" * 4096
    trace = attributes["trace"].string_value
    lines = trace.splitlines()
    assert len(trace.encode()) <= 4096 and lines[0] == "Traceback (most recent call last):"
    omitted = int(lines[1].split("[")[1].split()[0])
    assert len(lines) - 2 < 16 and omitted > 16 - (len(lines) - 2)  # fewer than the 16-frame cap kept
    assert lines[-1].endswith(" in dive") and all(" in dive" in line for line in lines[2:])
    states = json.loads(attributes["struct.capture.field_states"].string_value)
    assert states == {"message": "truncated", "trace": "truncated"}


class SoftTimeLimit(Exception):
    """A plain `Exception` a job runner's `SIGALRM` handler raises, as Celery's
    `SoftTimeLimitExceeded` is."""


@pytest.mark.skipif(not hasattr(signal, "setitimer"), reason="no interval timers")
def test_what_the_hosts_signal_handler_raises_inside_the_ddtrace_call_goes_back_to_the_host(
    receiver, sdk, app, monkeypatch
):
    """An `Exception` the host's own Python signal handler raises while ddtrace's `current_span()`
    runs (Celery's soft time limit) is the host's: raised again, the same object, on the main
    thread. A failure with no handler frame stays the read's own: no trace context, counted."""
    from struct_sdk_native import sil

    from .test_observation_ddtrace_source import install

    tracer = install(monkeypatch, "3.x and 4.x")
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    events = owner._native_events
    assert events is not None and events.trace_source == "ddtrace"
    definition = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
                  "capture": {"value": {"read": "result", "type": "int"}},
                  "emit": {"event": {"name": "point", "attributes": {"value": {"field": "value"}}}}}
    artifact = json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)
    owner.client._current = configuration([artifact])
    owner.tick()

    def on_alarm(signum, frame):
        raise SoftTimeLimit("soft time limit")

    def slow_current_span():
        signal.setitimer(signal.ITIMER_REAL, 0.001)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            pass  # the handler runs here, inside ddtrace's call, and raises
        raise AssertionError("the alarm never fired")

    previous = signal.signal(signal.SIGALRM, on_alarm)
    try:
        tracer.fail = True  # ddtrace's own fault, no handler frame: swallowed, counted
        assert app.run(1) == 1
        tracer.fail = False
        tracer.during = slow_current_span
        with pytest.raises(SoftTimeLimit, match="soft time limit"):
            app.run(2)
            for _ in range(10_000):
                pass  # given back here, on the main thread
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)
    assert events.native.stats()["context_unproven"] == 2




def test_a_wrapper_span_gives_a_real_event_its_ids_and_nothing_it_runs_is_captured(receiver, sdk, app, monkeypatch):
    """A wrapper span that forwards `__class__` is read through its own
    `get_span_context()`, under capture suppression: the event carries the wrapped span's IDs,
    and an instrumented call the wrapper makes while it is read is not captured."""
    from opentelemetry import context
    from struct_sdk_native import sil

    class Proxy:
        def __init__(self, wrapped, body):
            self.__wrapped__, self.body = wrapped, body

        @property
        def __class__(self):
            return type(self.__wrapped__)

        def get_span_context(self):
            self.body()
            return self.__wrapped__.get_span_context()

    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False,
             trace_source="opentelemetry")
    owner = sdk._observation_runtime
    definition = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
                  "capture": {"value": {"read": "result", "type": "int"}},
                  "emit": {"event": {"name": "point", "attributes": {"value": {"field": "value"}}}}}
    artifact = json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)
    owner.client._current = configuration([artifact])
    owner.tick()
    nested = []
    with providers(owner).traces.get_tracer("host").start_as_current_span("request") as parent:
        token = context.attach(trace.set_span_in_context(Proxy(parent, lambda: nested.append(app.run(7)))))
        try:
            assert app.run(42) == 42
        finally:
            context.detach(token)
    assert flush(owner)
    sent = [
        (record.trace_id, record.span_id, {a.key: a.value for a in record.attributes}["value"].int_value)
        for resource in delivered(receiver, [artifact])
        for scope in resource.scope_logs
        for record in scope.log_records
        if record.event_name == "point"
    ]
    ids = parent.get_span_context()
    assert sent == [(ids.trace_id.to_bytes(16, "big"), ids.span_id.to_bytes(8, "big"), 42)]
    assert nested == [7]  # it ran, and was not captured


@pytest.mark.skipif(not hasattr(signal, "setitimer"), reason="no interval timers")
@pytest.mark.parametrize("order", ["event first", "span first"])
@pytest.mark.parametrize("raised", ["soft time limit", "ctrl-c"])
def test_what_the_host_raised_waits_for_structs_own_work_in_the_hook(receiver, sdk, app, monkeypatch, order, raised):
    """A span and a native event on one function: what the host's signal handler raised inside
    the ddtrace call goes back only once the hook has also run the span's own work, so the host
    sees it, the span is no longer current, and it is not counted as Struct's fault."""
    from opentelemetry import trace
    from struct_sdk_native import sil

    from .test_observation_ddtrace_source import install

    tracer = install(monkeypatch, "3.x and 4.x")
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    assert owner._native_events.trace_source == "ddtrace"
    point = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
             "capture": {"value": {"read": "result", "type": "int"}},
             "emit": {"event": {"name": "point", "attributes": {"value": {"field": "value"}}}}}
    span = {"target": {"module": app.__name__, "symbol": "run"},
            "start": {"at": {"event": "enter"}, "capture": {}}, "end": {"events": ["return", "unwind"]},
            "emit": {"span": {"name": "observed.run", "kind": "internal", "parent": "current"}}}
    definitions = [point, span] if order == "event first" else [span, point]
    artifacts = [
        json.loads(sil.compile_definition(json.dumps(d).encode()).new_artifact().artifact_json)
        for d in definitions
    ]
    # Two observations, one definition each, so both bind to the function.
    owner.client._current = configuration(
        artifacts,
        encodings=_native_encodings(*artifacts),
        memberships=[],
        overlays=[{"kind": "observation", "observationId": f"work{n}", "incarnation": "inc",
                   "enabled": True, "stopSerial": 0, "baselineRevision": 1,
                   "memberships": [{"definitionId": a["definition_id"], "token": f"member-{n}",
                                    "owner": {"kind": "baseline"}, "retirementGeneration": 0}]}
                  for n, a in enumerate(artifacts)],
    )
    owner.tick()
    assert owner._native_events.native.stats()["admitted"] == 0
    faults = owner.lifecycle.faults

    def on_alarm(signum, frame):
        raise SoftTimeLimit("soft time limit")

    def slow_current_span():
        signal.setitimer(signal.ITIMER_REAL, 0.001)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            pass
        raise AssertionError("the alarm never fired")

    expected = SoftTimeLimit if raised == "soft time limit" else KeyboardInterrupt
    previous = signal.signal(signal.SIGALRM, on_alarm)
    try:
        if raised == "soft time limit":
            tracer.during = slow_current_span
        else:
            tracer.interrupt = KeyboardInterrupt
        with pytest.raises(expected):
            app.run(2)
            for _ in range(10_000):
                pass  # given back here, in the host's code, after the hook
    finally:
        tracer.during, tracer.interrupt = None, None
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)
    assert getattr(trace.get_current_span(), "name", None) != "observed.run"  # the span ended
    assert owner.lifecycle.faults == faults



@pytest.mark.skipif(not hasattr(signal, "setitimer"), reason="no interval timers")
@pytest.mark.parametrize("raised", ["soft time limit", "ctrl-c"])
@pytest.mark.parametrize(
    "caller",
    [
        "def outer(v):\n    return run(v)\n",
        "def outer(v):\n    x = run(v)\n    return x\n",
        "def outer(v):\n    run(v)\n    return run(v + 1)\n",
    ],
    ids=["return inner()", "x = inner(); return x", "inner(); return inner()"],
)
def test_what_the_host_raised_never_surfaces_in_a_later_hook(receiver, sdk, app, monkeypatch, caller, raised):
    """A span on a caller and a native event on the function it calls: what the host's signal
    handler raised inside the event's ddtrace call waits through the caller's own hooks too (CPython
    may make no check between them), so the host sees it, the caller's span is no longer current,
    and it is not counted as Struct's fault."""
    from opentelemetry import trace
    from struct_sdk_native import sil

    from .test_observation_ddtrace_source import install

    exec(caller, app.__dict__)
    tracer = install(monkeypatch, "3.x and 4.x")
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    assert owner._native_events.trace_source == "ddtrace"
    point = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
             "capture": {"value": {"read": "result", "type": "int"}},
             "emit": {"event": {"name": "point", "attributes": {"value": {"field": "value"}}}}}
    span = {"target": {"module": app.__name__, "symbol": "outer"},
            "start": {"at": {"event": "enter"}, "capture": {}}, "end": {"events": ["return", "unwind"]},
            "emit": {"span": {"name": "observed.outer", "kind": "internal", "parent": "current"}}}
    artifacts = [
        json.loads(sil.compile_definition(json.dumps(d).encode()).new_artifact().artifact_json)
        for d in (point, span)
    ]
    owner.client._current = configuration(
        artifacts,
        encodings=_native_encodings(*artifacts),
        memberships=[],
        overlays=[{"kind": "observation", "observationId": f"work{n}", "incarnation": "inc",
                   "enabled": True, "stopSerial": 0, "baselineRevision": 1,
                   "memberships": [{"definitionId": a["definition_id"], "token": f"member-{n}",
                                    "owner": {"kind": "baseline"}, "retirementGeneration": 0}]}
                  for n, a in enumerate(artifacts)],
    )
    owner.tick()
    faults = owner.lifecycle.faults

    def on_alarm(signum, frame):
        raise SoftTimeLimit("soft time limit")

    def slow_current_span():
        tracer.during = None  # once: the next read is ordinary
        signal.setitimer(signal.ITIMER_REAL, 0.001)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            pass
        raise AssertionError("the alarm never fired")

    def interrupted():
        tracer.during = None
        raise KeyboardInterrupt

    expected = SoftTimeLimit if raised == "soft time limit" else KeyboardInterrupt
    previous = signal.signal(signal.SIGALRM, on_alarm)
    try:
        tracer.during = slow_current_span if raised == "soft time limit" else interrupted
        with pytest.raises(expected):
            app.outer(2)
            for _ in range(10_000):
                pass  # given back here, in the host's code, after every hook
    finally:
        tracer.during = None
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)
    assert getattr(trace.get_current_span(), "name", None) != "observed.outer"
    app.run(5)
    assert getattr(trace.get_current_span(), "name", None) != "observed.outer"
    assert owner.lifecycle.faults == faults



def _install_observations(owner, app, definitions):
    """Installs each definition as its own Observation, as the config client would."""
    from struct_sdk_native import sil

    artifacts = [
        json.loads(sil.compile_definition(json.dumps(d).encode()).new_artifact().artifact_json)
        for d in definitions
    ]
    owner.client._current = configuration(
        artifacts,
        encodings=_native_encodings(*artifacts),
        memberships=[],
        overlays=[{"kind": "observation", "observationId": f"work{n}", "incarnation": "inc",
                   "enabled": True, "stopSerial": 0, "baselineRevision": 1,
                   "memberships": [{"definitionId": a["definition_id"], "token": f"member-{n}",
                                    "owner": {"kind": "baseline"}, "retirementGeneration": 0}]}
                  for n, a in enumerate(artifacts)],
    )
    owner.tick()


@pytest.mark.parametrize("shape", ["def gen(v):\n    yield run(v)\n",
                                   "def gen(v):\n    x = run(v)\n    yield x\n"],
                         ids=["yield inner()", "x = inner(); yield x"])
def test_what_the_host_raised_inside_a_generators_call_reaches_the_host(receiver, sdk, app, monkeypatch, shape):
    """A span on a generator and a native event on the function it calls: a Ctrl-C raised inside
    the event's ddtrace call is raised from that hook into the called function's own frame, so it
    reaches the host through the generator, the generator's span is no longer current between
    items, and no fault is counted."""
    from opentelemetry import trace

    from .test_observation_ddtrace_source import install

    exec(shape, app.__dict__)
    tracer = install(monkeypatch, "3.x and 4.x")
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    _install_observations(owner, app, [
        {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
         "capture": {}, "emit": {"event": {"name": "point"}}},
        {"target": {"module": app.__name__, "symbol": "gen"},
         "start": {"at": {"event": "enter"}, "capture": {}}, "end": {"events": ["return", "unwind"]},
         "emit": {"span": {"name": "observed.gen", "kind": "internal", "parent": "current"}}},
    ])
    faults = owner.lifecycle.faults

    def interrupted():
        tracer.during = None
        raise KeyboardInterrupt

    tracer.during = interrupted
    generator = app.gen(2)
    try:
        with pytest.raises(KeyboardInterrupt):
            next(generator)
            for _ in range(10_000):
                pass  # given back here, between items, in the host's code
        assert getattr(trace.get_current_span(), "name", None) != "observed.gen"
        assert owner.lifecycle.faults == faults
    finally:
        tracer.during = None
        generator.close()



@pytest.mark.skipif(not hasattr(signal, "setitimer"), reason="no interval timers")
def test_a_soft_time_limit_inside_a_read_fails_the_asyncio_task_that_made_it(receiver, sdk, app, monkeypatch):
    """A plain `Exception` the host's `SIGALRM` handler raises inside the ddtrace call, in the last
    hook of an asyncio task step: it is raised from the hook into the task's own frame, so the task
    fails with it, as with the handler's own raise, and nothing waits forever."""
    import asyncio

    from .test_observation_ddtrace_source import install

    exec("async def step(v):\n    return run(v)\n", app.__dict__)
    tracer = install(monkeypatch, "3.x and 4.x")
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    _install_observations(owner, app, [
        {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
         "capture": {}, "emit": {"event": {"name": "point"}}},
    ])

    def on_alarm(signum, frame):
        raise SoftTimeLimit("soft time limit")

    def slow_current_span():
        tracer.during = None
        signal.setitimer(signal.ITIMER_REAL, 0.001)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            pass
        raise AssertionError("the alarm never fired")

    async def main():
        return await asyncio.wait_for(asyncio.ensure_future(app.step(2)), 5)

    previous = signal.signal(signal.SIGALRM, on_alarm)
    try:
        tracer.during = slow_current_span
        with pytest.raises(SoftTimeLimit):
            asyncio.run(main())
    finally:
        tracer.during = None
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)



def test_an_interrupt_at_an_unwind_keeps_the_exception_in_flight_as_its_context(receiver, sdk, app, monkeypatch):
    """A Ctrl-C raised inside the read of an event at `unwind` replaces the exception the function
    was raising, as a handler's raise in an `except` block would: that exception is its context."""
    from .test_observation_ddtrace_source import install

    exec("def boom(v):\n    raise ValueError(v)\n", app.__dict__)
    tracer = install(monkeypatch, "3.x and 4.x")
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    _install_observations(owner, app, [
        {"target": {"module": app.__name__, "symbol": "boom"}, "at": {"event": "unwind"},
         "capture": {}, "emit": {"event": {"name": "failed"}}},
    ])

    def interrupted():
        tracer.during = None
        raise KeyboardInterrupt

    tracer.during = interrupted
    try:
        with pytest.raises(KeyboardInterrupt) as seen:
            app.boom(1)
    finally:
        tracer.during = None
    assert isinstance(seen.value.__context__, ValueError)


@pytest.mark.parametrize("handling", [False, True])
def test_an_interrupt_reaches_the_host_on_the_main_thread_whatever_threading_records(
        receiver, sdk, app, monkeypatch, handling):
    """A Ctrl-C raised inside a read goes back on the main OS thread even when `threading`'s
    record of the main thread names something else (gevent rewrites it to its main greenlet's
    id). Raised while a caller handles an exception, that exception stays its context."""
    import threading

    from .test_observation_ddtrace_source import install

    tracer = install(monkeypatch, "3.x and 4.x")
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    _install_observations(owner, app, [
        {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
         "capture": {}, "emit": {"event": {"name": "point"}}},
    ])
    monkeypatch.setattr(threading.main_thread(), "_ident", 1)

    def interrupted():
        tracer.during = None
        raise KeyboardInterrupt

    tracer.during = interrupted
    handled = ValueError("handled")
    try:
        with pytest.raises(KeyboardInterrupt) as seen:
            if handling:
                try:
                    raise handled
                except ValueError:
                    app.run(3)
            else:
                app.run(3)
    finally:
        tracer.during = None
    assert seen.value.__context__ is (handled if handling else None)


@pytest.mark.parametrize(("first", "second", "expected"), [
    (KeyboardInterrupt, SystemExit, SystemExit),
    (SystemExit, KeyboardInterrupt, SystemExit),
    (KeyboardInterrupt, KeyboardInterrupt, "first"),
])
def test_of_two_interrupts_in_one_hook_the_shutdown_goes_back(receiver, sdk, app, monkeypatch, first, second, expected):
    """Two native events in one hook, each read interrupted: a `SystemExit` (SIGTERM's shutdown)
    goes back over a `KeyboardInterrupt`, and of two of the same kind, the first."""
    from .test_observation_ddtrace_source import install

    tracer = install(monkeypatch, "3.x and 4.x")
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    _install_observations(owner, app, [
        {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
         "capture": {}, "emit": {"event": {"name": f"point{n}"}}}
        for n in range(2)
    ])
    raised = [first("first"), second("second")]

    def interrupted():
        if not raised:
            return None
        raise raised.pop(0)

    tracer.during = interrupted
    try:
        with pytest.raises((KeyboardInterrupt, SystemExit)) as seen:
            app.run(2)
            for _ in range(10_000):
                pass
    finally:
        tracer.during = None
    assert raised == []
    if expected == "first":
        assert str(seen.value) == "first"
    else:
        assert type(seen.value) is expected


def test_events_the_ddtrace_source_sends_without_a_span_are_counted(receiver, sdk, app, monkeypatch):
    """Events the ddtrace source sends with no ddtrace span current are counted `context_empty`
    (a note and the self-metric), and ones that carry IDs `context_traced`; health reports
    nothing, since events outside any span are normal."""
    from struct_sdk_native import sil

    from .test_observation_ddtrace_source import SPAN_ID, TRACE_ID, Span, install

    tracer = install(monkeypatch, "3.x and 4.x")
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    events = owner._native_events
    assert events is not None and events.trace_source == "ddtrace"
    reported = []
    report = owner.health.report

    def reporting(key, **fields):
        reported.append(key)
        report(key, **fields)

    monkeypatch.setattr(owner.health, "report", reporting)
    definition = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
                  "capture": {"value": {"read": "result", "type": "int"}},
                  "emit": {"event": {"name": "point", "attributes": {"value": {"field": "value"}}}}}
    artifact = json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)
    owner.client._current = configuration([artifact])
    owner.tick()
    for value in range(200):
        app.run(value)
    owner.tick()
    tracer.span = Span(TRACE_ID, SPAN_ID)
    app.run(-1)
    owner.tick()
    assert "trace_source" not in reported
    stats = events.native.stats()
    assert stats["context_empty"] == 200 and stats["context_traced"] == 1
    # The SDK's own self-metric counts them, from the native queue's notes.
    points = {name: value for name, _, value in owner.metrics.entries()}
    assert points["struct.capture.context_empty"] == 200
    sdk.shutdown()
    contexts = [
        (record.trace_id, record.span_id)
        for resource in delivered(receiver, [artifact])
        for scope in resource.scope_logs
        for record in scope.log_records
        if record.event_name == "point"
    ]
    assert len(contexts) == 201
    assert contexts.count((b"", b"")) == 200
    assert contexts.count((TRACE_ID.to_bytes(16, "big"), SPAN_ID.to_bytes(8, "big"))) == 1


@pytest.mark.parametrize("trace_source", ["opentelemetry", "a typo"])
def test_init_trace_source_turns_the_ddtrace_source_off_and_an_unknown_value_keeps_auto(
    sdk, monkeypatch, trace_source
):
    from .test_observation_ddtrace_source import install

    install(monkeypatch, "3.x and 4.x")
    sdk.init("rk-synthetic", endpoint="http://127.0.0.1:1", api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False,
             trace_source=trace_source)
    events = sdk._observation_runtime._native_events
    assert events is not None
    assert events.trace_source == ("opentelemetry" if trace_source == "opentelemetry" else "ddtrace")


def test_a_ctrl_c_inside_a_proof_during_init_is_raised_once_setup_is_done(sdk, app, monkeypatch):
    """A Ctrl-C that lands inside the native capture-policy proof during `init()` is the host's.
    `init()` finishes its setup and then raises it, the same object; the
    SDK is initialized, and a controller tick proves the policy again so Observations capture."""
    from opentelemetry import context as otel_context
    from struct_sdk_native import _policy_proof

    real, interrupt, calls = _policy_proof.prove, KeyboardInterrupt("during setup"), []

    def prove(policy):
        calls.append(policy)
        if len(calls) == 1:
            raise interrupt
        return real(policy)

    monkeypatch.setattr(_policy_proof, "prove", prove)
    # Plans are process-wide: end the one an earlier test proved, so setup proves again.
    original = otel_context.get_value
    otel_context.get_value = lambda key, context=None: original(key, context)
    otel_context.get_value = original
    with pytest.raises(KeyboardInterrupt) as raised:
        sdk.init("rk-synthetic", endpoint="http://127.0.0.1:1", api_url="http://127.0.0.1:2",
                 service_name="acme-api", environment="production", auto_instrument=False)
    assert raised.value is interrupt
    owner = sdk._observation_runtime
    assert sdk._initialized and owner is not None and owner.lifecycle is not None
    owner.tick()  # the failed proof is retried after its backoff
    assert owner.lifecycle.arm_policy()
    assert len(calls) >= 2


def test_the_hosts_interrupt_inside_structs_own_span_work_reaches_the_observed_call(span_sdk, app):
    """A Ctrl-C raised while Struct's own span work runs Python (here the one call a span start
    makes, building OpenTelemetry's Context when Struct is the only tracer) is the host's: the
    observed call raises it, the same object, once the hook's work is done; the span is still
    captured, and it is no lifecycle fault."""
    sdk = span_sdk
    from struct_sdk._observations.native_events import otel_span_current

    sdk.init("rk-synthetic", endpoint="http://127.0.0.1:1", api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    interrupt, built = KeyboardInterrupt("the host's"), []
    variable, build, _restore = otel_span_current()

    def interrupting(trace_id, span_id, trace_state):
        built.append(span_id)
        if len(built) == 1:
            raise interrupt
        return build(trace_id, span_id, trace_state)

    assert owner._native_events.native.set_span_current(variable, interrupting)
    _install_observations(owner, app, [
        {"target": {"module": app.__name__, "symbol": "run"},
         "start": {"at": {"event": "enter"}, "capture": {}}, "end": {"events": ["return", "unwind"]},
         "emit": {"span": {"name": "observed.run", "kind": "internal", "parent": "current"}}},
    ])
    faults = owner.lifecycle.faults
    with pytest.raises(KeyboardInterrupt) as raised:
        app.run(5)
    assert raised.value is interrupt
    assert owner.lifecycle.faults == faults
    assert app.run(6) == 6
    assert len(built) == 2 and _spans_written(owner) == 2


class _SoftLimit(Exception):
    """A plain `Exception` a job runner's `SIGALRM` handler raises, as Celery's soft limit is."""


def _soft_limit_handler(signum, frame):
    raise _SoftLimit("soft time limit")


@pytest.mark.skipif(not hasattr(signal, "setitimer"), reason="no interval timers")
@pytest.mark.parametrize("case", ["a signal handler's exception", "raised from a Ctrl-C"])
def test_the_hosts_exception_found_by_its_frame_or_chain_inside_structs_span_work_reaches_the_call(
    span_sdk, app, monkeypatch, case
):
    """Inside Struct's own span work (as Struct's span starts), an `Exception` whose traceback
    holds an installed signal handler's frame, and an `Exception` raised from a Ctrl-C, are the
    host's: the observed call raises the host's own one, the same object, and it is no lifecycle
    fault. The SDK classifies it after its `except` block, where the exception the thread is
    handling is the host's own again."""
    sdk = span_sdk
    from struct_sdk._observations.native_events import otel_span_current

    sdk.init("rk-synthetic", endpoint="http://127.0.0.1:1", api_url="http://127.0.0.1:2",
             service_name="acme-api", environment="production", auto_instrument=False)
    owner = sdk._observation_runtime
    interrupt = KeyboardInterrupt("the host's")
    raised: list[BaseException] = []
    variable, build, _restore = otel_span_current()

    def landing(trace_id, span_id, trace_state):
        # Where the signal lands: inside Struct's own Python step as the span starts.
        if not raised:
            if case == "a signal handler's exception":
                try:
                    _soft_limit_handler(signal.SIGALRM, None)
                except _SoftLimit as limit:
                    raised.append(limit)
                    raise
            try:
                raise interrupt
            except KeyboardInterrupt as error:
                raised.append(error)
                raise RuntimeError("Struct's own, raised from the host's") from error
        return build(trace_id, span_id, trace_state)

    assert owner._native_events.native.set_span_current(variable, landing)
    _install_observations(owner, app, [
        {"target": {"module": app.__name__, "symbol": "run"},
         "start": {"at": {"event": "enter"}, "capture": {}}, "end": {"events": ["return", "unwind"]},
         "emit": {"span": {"name": "observed.run", "kind": "internal", "parent": "current"}}},
    ])
    previous = signal.signal(signal.SIGALRM, _soft_limit_handler)
    faults = owner.lifecycle.faults
    try:
        with pytest.raises((_SoftLimit, KeyboardInterrupt)) as caught:
            app.run(5)
    finally:
        signal.signal(signal.SIGALRM, previous)
    assert raised and caught.value is raised[0]
    assert owner.lifecycle.faults == faults
    assert app.run(6) == 6
