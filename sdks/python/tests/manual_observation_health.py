"""Local S1/A6 -> health + metrics -> real OTLP/HTTP walkthrough, with synthetic data.

Run with a release native wheel on Python 3.12 and this SDK on PYTHONPATH:
    python sdks/python/tests/manual_observation_health.py --revision <SHA>
No cloud services or credentials. Public SDK init composition remains S6's responsibility.
"""
import argparse
import copy
import gzip
import http.server
import json
import platform
import sys
import time
import types
from dataclasses import asdict, replace
from pathlib import Path
from threading import Event, Thread

from opentelemetry import _logs, metrics, trace
from opentelemetry.instrumentation.requests import RequestsInstrumentor
from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest
from opentelemetry.proto.collector.metrics.v1.metrics_service_pb2 import ExportMetricsServiceRequest
from opentelemetry.sdk._logs import LoggerProvider
from opentelemetry.sdk.metrics import MeterProvider
from opentelemetry.sdk.metrics.export import InMemoryMetricReader
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from struct_sdk_native import _native, plans, sil
from struct_sdk_native.lifecycle import Expiry, Lifecycle, Observation
from struct_sdk_native._native import Discovery

from struct_sdk import core
from struct_sdk._observations.health import ObservationHealth
from struct_sdk._observations.poller import ARTIFACT_PATH, CONFIG_PATH, ObservationConfigClient
from struct_sdk._observations.self_metrics import ObservationMetrics


def wait_for(predicate):
    deadline = time.monotonic() + 5
    while not predicate():
        assert time.monotonic() < deadline, "local integration did not progress"
        time.sleep(.01)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--revision", required=True)
    revision = parser.parse_args().revision
    assert not hasattr(_native.LifecycleMonitor, "_test_clock"), "release native build required"
    fixture = Path(__file__).resolve().parents[3] / "contracts/sil/config/full"
    state = {"forbidden": False, "reject_logs": False, "hold_config": False, "rejected": 0}
    config_arrived, config_release = Event(), Event()
    logs, metric_requests, captures = [], [], []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args): pass

        def do_GET(self):
            if state["hold_config"]:
                config_arrived.set()
                assert config_release.wait(5)
            if state["forbidden"]:
                status, body = 403, b"{}"
            elif self.path.startswith(CONFIG_PATH):
                status, body = ((304, b"") if self.headers.get("If-None-Match") == '"artifact_104"'
                                else (200, (fixture / "descriptor.json").read_bytes()))
            elif self.path.startswith(ARTIFACT_PATH):
                status, body = 200, (fixture / "payload.jsonl.gz").read_bytes()
            else:
                status, body = 404, b""
            self.send_response(status)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("ETag", '"artifact_104"')
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            if self.headers.get("Content-Encoding") == "gzip":
                body = gzip.decompress(body)
            if self.path == "/v1/logs":
                request = ExportLogsServiceRequest.FromString(body)
                for resource in request.resource_logs:
                    for scope in resource.scope_logs:
                        assert scope.scope.name == "struct.capture"
                        logs.extend(scope.log_records)
            else:
                assert self.path == "/v1/metrics"
                metric_requests.append(ExportMetricsServiceRequest.FromString(body))
            rejecting = state["reject_logs"] and self.path == "/v1/logs"
            if rejecting:
                state["rejected"] += sum(len(s.log_records) for r in request.resource_logs for s in r.scope_logs)
            self.send_response(400 if rejecting else 200)
            self.send_header("Content-Length", "0")
            self.end_headers()

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    serving = Thread(target=server.serve_forever, daemon=True)
    serving.start()
    endpoint = f"http://127.0.0.1:{server.server_port}"
    resource = Resource.create({"service.name": "acme-api", "deployment.environment.name": "local-test", "service.instance.id": "health-walkthrough-1"})
    host_traces = TracerProvider(shutdown_on_exit=False)
    host_spans = InMemorySpanExporter()
    host_traces.add_span_processor(SimpleSpanProcessor(host_spans))
    trace.set_tracer_provider(host_traces)
    host_reader = InMemoryMetricReader()
    host_meter = MeterProvider(metric_readers=[host_reader], shutdown_on_exit=False)
    metrics.set_meter_provider(host_meter)
    host_logger = LoggerProvider(shutdown_on_exit=False)
    _logs.set_logger_provider(host_logger)
    RequestsInstrumentor().instrument(tracer_provider=host_traces)

    # With no native queue, health records take the SDK's own logs path: Struct's private logger
    # provider and its own OTLP log processor, as `init()` builds them.
    provider = LoggerProvider(resource=resource, shutdown_on_exit=False)
    provider.add_log_record_processor(core._log_processor(endpoint, {"x-struct-ingest-key": "pk-local-test"}))
    # Self-metrics are reported to the native owner each controller pass; recorded here. With no
    # native owner there is no queue or delivery to count.
    reports = []
    self_metrics = ObservationMetrics(None, reports.append)
    client = ObservationConfigClient(api_url=endpoint, api_key="sk-local-test", service="acme-api", environment="production", interval_seconds=.05)
    reporter = ObservationHealth(provider, config_client=client)
    app = types.ModuleType("_struct_health_walkthrough")
    exec("def work(value, entered=None, resume=None):\n    if entered is not None:\n        entered.set()\n        resume.wait(5)\n    return value\n", app.__dict__)
    sys.modules[app.__name__] = app
    source = {
        "target": {"module": app.__name__, "symbol": "work"},
        "start": {"at": {"event": "enter"}, "capture": {"value": {"read": "args['value']", "type": "int"}}},
        "end": {"events": ["return", "unwind"]},
        "on": [{"at": {"event": "return"}, "emit": {"event": {"name": "finished", "attributes": {"value": {"field": "value"}}}}}],
    }
    runtime = Lifecycle(captures.append, max_entries=1)
    entered, resume = Event(), Event()
    worker = None

    def install(item, generation, expiries=()):
        prepared = runtime.prepare([item], generation=generation, publication_revision=client.current.revision, expiries=expiries)
        assert prepared is not None, runtime.reason
        assert runtime.activate(prepared), runtime.reason
        reporter.record_installation(runtime.drain(), code=runtime.reason, observation_ids=("work",))

    def flush():
        reporter.collect()
        assert provider.force_flush(3000)

    try:
        client.start()
        wait_for(lambda: client.current is not None)
        assert client.current.revision == 104
        state["forbidden"] = True
        wait_for(lambda: client.status.reason == "configuration_forbidden")
        flush()
        assert client.current.revision == 104
        client.shutdown()
        last_success = client.status.successful_poll_sequence
        state["forbidden"] = False
        state["hold_config"] = True
        before_restart = len(logs)
        client.start()
        assert config_arrived.wait(3)
        flush()
        assert len(logs) == before_restart  # still refused until a successful restarted poll
        state["hold_config"] = False
        config_release.set()
        wait_for(lambda: client.status.successful_poll_sequence > last_success)
        flush()

        bad = copy.deepcopy(source)
        bad["start"]["capture"]["value"]["read"] = "args['missing']"
        bad_normalized = json.loads(sil.compile_definition(json.dumps(bad).encode()).normalized_json)["definition"]
        refused = Discovery().run([("work", True, [bad_normalized])])[0]
        assert refused.code == "parameter_not_found", refused
        reporter.report("binding:work", code=refused.code, observation_id="work")
        flush()
        before = len(logs)
        for _ in range(1000):
            reporter.report("binding:work", code=refused.code, observation_id="work")
        flush()
        assert len(logs) == before
        compiled = sil.compile_definition(json.dumps(source).encode())
        normalized = json.loads(compiled.normalized_json)["definition"]
        selected = Discovery().run([("work", True, [normalized])])[0]
        assert selected.outcome == "selected", selected
        lowered = plans.lower(compiled)
        assert lowered.reason is None
        item = Observation("work", "inc-1", 0, "member-1", "def-1", lowered.plan, selected.target.code_generation)
        install(item, 1)
        reporter.recover("binding:work")
        flush()
        reporter.report("binding:transient", code=refused.code, observation_id="work")
        reporter.recover("binding:transient")
        reporter.recover("binding:transient")
        flush()
        assert reporter.stats().overflow == 1  # one pending failure was superseded
        assert app.work(7) == 7
        worker = Thread(target=app.work, args=(8, entered, resume))
        worker.start()
        assert entered.wait(3)
        assert app.work(9) == 9  # real max_entries refusal while the first is in flight
        assert runtime.stop("work", "inc-1", 1) == 1
        reporter.report("stop:work", code="stopped", observation_id="work")
        resume.set()
        worker.join(3)
        assert not worker.is_alive()
        assert captures[-1].completion_reason == "stopped"
        assert captures[-1].capture is None
        flush()

        overlay = replace(item, stop_serial=1, overlay_id="temporary", membership_token="overlay-member")
        expiry = Expiry("temporary", 1, runtime.request_time_ns(), 10**18, 0)
        install(overlay, 2, [expiry])
        entered.clear()
        resume.clear()
        worker = Thread(target=app.work, args=(10, entered, resume))
        worker.start()
        assert entered.wait(3)
        install(overlay, 3, [replace(expiry, expires_at_unix_ns=0)])
        assert captures[-1].completion_reason == "expired"
        reporter.report("expiry:temporary", code="expired", observation_ids=("work",))
        resume.set()
        worker.join(3)
        flush()
        snapshot = runtime.drain()
        self_metrics.record_capture(snapshot)
        assert snapshot["admitted"] >= 3 and snapshot["refused_count"] >= 1

        for i in range(1000):
            reporter.report(f"bounded:{i}", code="pending_import")
        assert reporter.stats().conditions == 128
        assert reporter.stats().state_bytes <= 256 * 1024
        assert reporter.stats().overflow >= 872
        state["reject_logs"] = True
        flush()
        rejected = state["rejected"]
        assert rejected > 0
        before = len(logs)
        flush()
        assert len(logs) == before  # no condition emitted about health export failure
        state["reject_logs"] = False
        assert reports
        metric_names = {name for name, _, _ in self_metrics.entries()}
        assert {"struct.capture.admitted", "struct.capture.refused"} <= metric_names
        assert "struct.capture.eligible" not in metric_names  # A6 does not measure this stage
        assert host_reader.get_metrics_data() is None
        assert trace.get_tracer_provider() is host_traces and metrics.get_meter_provider() is host_meter and _logs.get_logger_provider() is host_logger
        assert host_spans.get_finished_spans() == ()

        facts = [{a.key.removeprefix("struct.observations."): a.value.string_value or a.value.int_value or a.value.bool_value for a in record.attributes} for record in logs]
        assert all(record.event_name in {"struct.observations.health", "struct.observations.health.representative_id"} and not record.trace_id for record in logs)
        assert all(not a.key.startswith("struct.sdk.") for record in logs for a in record.attributes)
        assert any(f.get("code") == "parameter_not_found" and f.get("reason") == "incompatible" for f in facts)
        assert any(f.get("condition_key") == "binding:work" and f.get("reason") == "recovered" for f in facts)
        assert any(f.get("condition_key") == "configuration" and f.get("reason") == "configuration_forbidden" for f in facts)
        assert any(f.get("condition_key") == "configuration" and f.get("reason") == "recovered" for f in facts)
        transient = [f for f in facts if f.get("condition_key") == "binding:transient"]
        assert len(transient) == 1 and transient[0]["reason"] == "recovered" and transient[0]["overflow_count"] == 1
        print(json.dumps({"revision": revision, "environment": platform.platform(), "python": platform.python_version(), "release_native": _native.__file__, "health_records_received": len(logs), "rejected_export_records": rejected, "health_stats": asdict(reporter.stats()), "native_snapshot": snapshot, "native_faults": runtime.faults, "metric_names": sorted(metric_names), "host_trace_count": 0, "global_providers_preserved": True, "scope": "isolated local S1 + A6 + S3; S6 init and staging/production not exercised"}, indent=2))
    finally:
        config_release.set()
        resume.set()
        if worker is not None:
            worker.join(3)
        runtime.close()
        client.shutdown()
        reporter.shutdown()
        provider.shutdown()
        RequestsInstrumentor().uninstrument()
        host_logger.shutdown()
        host_meter.shutdown()
        host_traces.shutdown()
        sys.modules.pop(app.__name__, None)
        server.shutdown()
        server.server_close()
        serving.join(3)


if __name__ == "__main__":
    main()
