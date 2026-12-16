"""Isolated SIL -> release hooks -> three outputs, every one native, to a loopback receiver:

- events -> native layouts under their encodings (Struct's redaction) -> the compact ring -> Rust
  delivery of format-2 Observation batches -> the codec's rebuild into OTLP logs
  (``decode_observation_batch``); never the host's log processors;
- the span and its update -> native capture -> the compact ring -> Rust delivery of format-2
  Observation batches -> read back with the codec (``decode_observation_spans``);
- metric outputs -> native tables -> Rust delivery of metric point batches -> the codec's rebuild.

Run with a built struct-sdk wheel and the release CPython 3.12, 3.13 or 3.14.5+ native wheel:
  python sdks/python/scripts/live_observation_outputs.py --revision <SHA> --mode host
Repeat with --mode owned and --mode fallback. Fallback runs under ddtrace's documented
OpenTelemetry setup, which installs ddtrace's tracer provider before OpenTelemetry is imported and
shares its context with ddtrace's, so Struct's ddtrace trace source sees the host's spans:
  DD_TRACE_OTEL_ENABLED=true ddtrace-run python .../live_observation_outputs.py --mode fallback ...
Use --terminal shutdown or --terminal shutdown-expired to exercise bounded shutdown cleanup.
This receiver acknowledges OTLP and Observation batches; it does not simulate ingest/storage
acceptance. No Observation output reaches a host tracer, logger or meter provider: the definition
record carries their ``encodings`` (one item per event, span, span update and metric output) and
native code captures them, as ``struct.init`` wires it. The host's own spans (its request
spans, through its tracer provider) are checked separately: they stay the host's.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import platform
import sys
import threading
import time
import types
from copy import deepcopy
from dataclasses import asdict
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from importlib.metadata import version

from opentelemetry import _logs, metrics, trace
from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import (
    ExportLogsServiceRequest,
)
from opentelemetry.proto.collector.metrics.v1.metrics_service_pb2 import (
    ExportMetricsServiceRequest,
)
from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import (
    ExportTraceServiceRequest,
)
from opentelemetry.sdk._logs import LoggerProvider, LogRecordProcessor
from opentelemetry.sdk._logs.export import (
    InMemoryLogRecordExporter,
    SimpleLogRecordProcessor,
)
from opentelemetry.sdk.metrics import MeterProvider
from opentelemetry.sdk.metrics.export import InMemoryMetricReader
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from struct_sdk_native import _native, plans, sil
from struct_sdk_native.lifecycle import Lifecycle, Observation
from struct_sdk_native._native import Discovery

import struct_sdk
from struct_sdk import core
from struct_sdk._observations import native_events
from struct_sdk._observations.outputs import CodeTarget, output_binding
from struct_sdk._observations.runtime import _no_python_output

# This folder's shared helpers (it is on the path when a script runs from here).
from _observation_spans import canonical, decorate, event_items, span_items

BATCHES = "/v1/observations/batches"


def layout_registration(owner, binding, items):
    encodings = {item["output"]: {"id": item["id"], "definition": canonical(item["definition"])}
                 for item in items}
    layout = owner.layout(binding)
    assert layout is not None
    return (*binding.key, layout, owner.encoding(binding, encodings))


def native_spans(wire, encodings, count, timeout=10.0):
    """Every Observation span record received so far in format-2 batches, decoded with the codec
    and decorated, once at least ``count`` arrived (or the timeout passed). Also returns the number
    of batches that carried span records."""
    until = time.monotonic() + timeout
    while True:
        found, batches = [], 0
        for path, _, body in list(wire):
            if path != BATCHES:
                continue
            raw = gzip.decompress(body) if body[:2] == b"\x1f\x8b" else body
            try:
                decoded = _native.decode_observation_spans(raw)
            except ValueError:
                continue  # Not a format-2 batch: metric points.
            if decoded:
                batches += 1
                found.extend(decorate(span, encodings) for span in decoded)
        if len(found) >= count or time.monotonic() >= until:
            return found, batches
        time.sleep(0.05)


def metric_points(wire, known, done, timeout=10.0):
    """Metric points of every metric point batch received so far, rebuilt with the codec as the
    consumer does, as (metric, point); polled until ``done(points)`` or the timeout. Also returns
    the number of metric point batches."""
    until = time.monotonic() + timeout
    while True:
        found, batches = [], 0
        for path, _, body in list(wire):
            if path != BATCHES:
                continue
            raw = gzip.decompress(body) if body[:2] == b"\x1f\x8b" else body
            try:
                requests, count, _, _ = _native.decode_metric_batch(raw, known)
            except ValueError:
                continue  # An event batch.
            batches += 1
            total = 0
            for encoded in requests:
                request = ExportMetricsServiceRequest.FromString(encoded)
                for resource in request.resource_metrics:
                    for scope in resource.scope_metrics:
                        for metric in scope.metrics:
                            kind = metric.WhichOneof("data")
                            for point in getattr(metric, kind).data_points:
                                total += 1
                                found.append((metric, point))
            assert total == count
        if done(found) or time.monotonic() >= until:
            return found, batches
        time.sleep(0.05)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--revision", required=True)
    parser.add_argument("--mode", choices=["host", "owned", "fallback"], required=True)
    parser.add_argument(
        "--terminal", choices=["stop", "shutdown", "shutdown-expired"], default="stop"
    )
    args = parser.parse_args()
    assert sys.version_info[:2] in ((3, 12), (3, 13)) or (3, 14, 5) <= sys.version_info < (3, 15)
    assert not hasattr(_native.LifecycleMonitor, "_test_clock"), "use a release wheel"
    wire = []

    class Receiver(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            encoding = self.headers.get("Content-Encoding")
            if encoding == "gzip":
                body = gzip.decompress(body)
            if self.path == BATCHES:
                # Rust delivery's Observation batches: kept as bytes, decoded by the codec below.
                wire.append((self.path, encoding, body))
            else:
                cls = {
                    "/v1/traces": ExportTraceServiceRequest,
                    "/v1/logs": ExportLogsServiceRequest,
                }[self.path]
                wire.append((self.path, encoding, cls.FromString(body)))
            self.send_response(200)
            self.send_header("Content-Type", "application/x-protobuf")
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, *_args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Receiver)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    endpoint = f"http://127.0.0.1:{server.server_port}"
    host_spans, host_logs = InMemorySpanExporter(), InMemoryLogRecordExporter()
    # No Observation metric may reach the host's meter provider: the mirror proves that below.
    metric_mirror = InMemoryMetricReader()
    tp = TracerProvider(shutdown_on_exit=False)
    lp = LoggerProvider(shutdown_on_exit=False)
    mp = MeterProvider(metric_readers=[metric_mirror], shutdown_on_exit=False)
    fail_log = [False]

    class Redact(LogRecordProcessor):
        def on_emit(self, record):
            if fail_log[0]:
                raise RuntimeError("synthetic provider callback failure")
            record.log_record.attributes.pop("secret", None)

        def force_flush(self, timeout_millis=30000):
            return True

        def shutdown(self):
            pass

    lp.add_log_record_processor(Redact())
    lp.add_log_record_processor(SimpleLogRecordProcessor(host_logs))
    tp.add_span_processor(SimpleSpanProcessor(host_spans))
    if args.mode in ("host", "owned"):
        # The application's providers are global: the host's own, or Struct's in full-app mode.
        trace.set_tracer_provider(tp)
        _logs.set_logger_provider(lp)
        metrics.set_meter_provider(mp)
    else:
        from ddtrace.opentelemetry import TracerProvider as DatadogProvider

        assert isinstance(trace.get_tracer_provider(), DatadogProvider), (
            "run --mode fallback with DD_TRACE_OTEL_ENABLED=true ddtrace-run"
        )
    # Struct's own redaction: the captured secret is omitted and marked redacted.
    core._redact_patterns = ("secret",)
    # The native owner, as init() makes it, from the SDK's resource, with Rust delivering
    # Observation batches to this receiver. Every output is added by it; nothing reaches Python.
    owner = native_events.configure(tp.resource)
    assert owner is not None, "the native event owner could not be configured"
    assert owner.start_rust_delivery(endpoint, {"x-struct-ingest-key": "local-synthetic"}), (
        "Rust delivery did not start"
    )
    runtime = Lifecycle(_no_python_output, native_events=owner.native)
    app = types.ModuleType("_s2_walkthrough")
    exec(
        compile(
            "def run(value, body=None, secret='remove-me'):\n    if body is not None:\n"
            "        body()\n    return value\n",
            "/app/s2_walkthrough.py",
            "exec",
        ),
        app.__dict__,
    )
    sys.modules[app.__name__] = app
    source = {
        "target": {"module": app.__name__, "symbol": "run"},
        "start": {"at": {"event": "enter"}, "capture": {}},
        "end": {"events": ["return", "unwind"]},
        "emit": {
            "span": {
                "name": "work",
                "kind": "internal",
                "parent": "current",
                "attributes": {"walkthrough": "outputs"},
            }
        },
        "on": [
            {
                "at": {"event": "return"},
                "capture": {"v": {"read": "result", "type": "int"},
                            "secret": {"read": "args['secret']", "type": "string"}},
                "emit": {
                    "event": {
                        "name": "work.done",
                        "attributes": {"value": {"field": "v"}, "secret": {"field": "secret"}},
                    },
                    "span_update": {
                        "target": "observation",
                        "attributes": {"value": {"field": "v"}},
                        "status": {"code": "ok"},
                    },
                    "metrics": [
                        {
                            "name": "work.count",
                            "type": "counter",
                            "unit": "{call}",
                            "value": 1,
                            "attributes": {"value": {"field": "v"}},
                        }
                    ],
                },
            }
        ],
    }
    # The server's metric encoding for the rule's one metric output (``encoding/v1/metric-*``).
    metric_encoding = {
        "version": 1,
        "kind": "metric",
        "instrument": "counter",
        "name": "work.count",
        "unit": "{call}",
        "temporality": "delta",
        "monotonic": True,
        "fields": [{"name": "value", "type": "int"}],
        "static": [],
    }
    try:
        compiled = sil.compile_definition(json.dumps(source).encode())
        artifact = json.loads(compiled.new_artifact().artifact_json)
        [metric_output] = [
            o["output_id"]
            for o in artifact["outputs"]
            if o["action_path"] == "/on/0/emit/metrics/0"
        ]
        # The span and its update's encodings: one item per span output.
        spans_encoded = span_items(artifact)
        assert len(spans_encoded) == 2, spans_encoded
        span_encodings = {item["id"]: item["definition"] for item in spans_encoded}
        # The rule's one event output's encoding.
        events_encoded = event_items(artifact)
        assert len(events_encoded) == 1, events_encoded
        known_events = [canonical(item["definition"]).encode() for item in events_encoded]
        # The definition record as the snapshot carries it: one ``encodings`` item per event,
        # span, span update and metric output.
        record = json.dumps(
            {
                "kind": "definition",
                "artifact": artifact,
                "encodings": [
                    *events_encoded,
                    *spans_encoded,
                    {
                        "output": metric_output,
                        "id": hashlib.sha256(
                            canonical(metric_encoding).encode()
                        ).hexdigest(),
                        "definition": metric_encoding,
                    },
                ],
            }
        ).encode()
        selected = Discovery().run([("work", True, [source])])[0]
        assert selected.outcome == "selected"
        target = selected.target
        facts = CodeTarget(target.qualname, target.filename, target.first_line)
        binding = output_binding(artifact, facts, (1, "work", "member"))

        literal_source = deepcopy(source)
        literal_rule = literal_source["on"][0]
        del literal_rule["capture"]["secret"]
        literal_rule["emit"]["event"]["attributes"]["secret"] = "remove-me"
        literal_artifact = json.loads(
            sil.compile_definition(json.dumps(literal_source).encode()).new_artifact().artifact_json
        )
        literal_binding = output_binding(literal_artifact, facts, (1, "literal", "member"))
        assert owner.native.register_many([
            layout_registration(owner, literal_binding, event_items(literal_artifact))
        ]) == [False], "redacted literal attribute registered"

        # Registered after the output binding and before activation, as the runtime does: the
        # event's layout under its encoding; both span outputs captured natively under their
        # encodings, with the binding's code facts; one metric registered, none refused, none
        # unavailable.
        assert owner.native.register_many(
            [layout_registration(owner, binding, events_encoded)]
        ) == [True], "native refused the event's layout"
        assert owner.native.register_spans(
            [(1, "work", "member", record, json.dumps(binding.code))],
            list(owner.patterns),
        ) == [2]
        assert owner.native.register_metrics([(1, "work", "member", record)]) == [
            (1, 0, 0)
        ]
        plan = plans.lower(compiled)
        assert plan.reason is None
        observation = Observation(
            "work",
            "inc",
            0,
            "member",
            artifact["definition_id"],
            plan.plan,
            selected.target.code_generation,
        )
        prepared = runtime.prepare([observation], generation=1, publication_revision=11)
        assert prepared is not None and runtime.activate(prepared)
        # In fallback this is a real ddtrace OTel parent, not a hand-built SpanContext.
        with (
            trace.get_tracer_provider()
            .get_tracer("host")
            .start_as_current_span("request") as parent
        ):
            for value in (1, 2, 3, 1):
                assert app.run(value) == value
            parent_context = parent.get_span_context()
        parent_hex = "%016x" % parent_context.span_id
        trace_hex = "%032x" % parent_context.trace_id
        assert owner.native.wait(owner.native.mark(), 5)
        # The interval is swapped out and handed to Rust delivery.
        assert owner.native.collect_metrics(5)
        # The host's own spans stay the host's: its request span reaches its own processors (not
        # in fallback, where ddtrace's provider holds it), and no Observation span reaches them.
        host_names = [s.name for s in host_spans.get_finished_spans()]
        assert "work" not in host_names, host_names
        assert host_names == ([] if args.mode == "fallback" else ["request"]), host_names
        # No event reaches the host's log processors.
        assert host_logs.get_finished_logs() == (), host_logs.get_finished_logs()
        records, otlp_spans = [], []
        for path, encoding, request in wire:
            if path == BATCHES:
                raw = gzip.decompress(request) if request[:2] == b"\x1f\x8b" else request
                try:
                    otlp, _, _, _ = _native.decode_observation_batch(raw, known_events)
                except ValueError:
                    continue  # Metric points.
                records.extend(
                    r
                    for resource in ExportLogsServiceRequest.FromString(otlp).resource_logs
                    for scope in resource.scope_logs
                    for r in scope.log_records
                    if r.event_name == "work.done"
                )
            elif path == "/v1/traces":
                otlp_spans.extend(
                    s
                    for resource in request.resource_spans
                    for scope in resource.scope_spans
                    for s in scope.spans
                )
        # No Observation output takes an OTLP route.
        assert len(records) == 4 and not otlp_spans, otlp_spans
        assert not [path for path, _, _ in wire if path == "/v1/logs"]
        observed, span_batches = native_spans(wire, span_encodings, 4)
        assert len(observed) == 4, observed
        for span in observed:
            assert span["name"] == "work" and span["completion"] == "ended", span
            assert span["parent_span_id"] == parent_hex and span["trace_id"] == trace_hex
            assert span["status_code"] == 1 and span["flags"] & 1, span
            assert [c["completion"] for c in span["contributions"]] == ["ended", "ended"]
            assert span["attributes"]["walkthrough"] == "outputs" and not span["states"]
        assert sorted(s["attributes"]["value"] for s in observed) == [1, 1, 2, 3]
        assert len({s["span_id"] for s in observed}) == 4
        ids = set()
        for record in records:
            attrs = {a.key: a.value for a in record.attributes}
            assert record.event_name == "work.done"
            assert "secret" not in attrs
            assert json.loads(attrs["struct.capture.field_states"].string_value) == {"secret": "redacted"}
            ids.add(attrs["log.record.uid"].string_value)
        assert len(ids) == 4
        # Every event is in the request's trace. A native event reads the live trace context:
        # beside the host's tracer (no set-current) that is the host's request span, not the
        # Observation span the event fired in. Reported, not assumed: ``events_name``.
        assert {r.trace_id.hex() for r in records} == {trace_hex}
        event_spans = {r.span_id.hex() for r in records}
        if event_spans == {s["span_id"] for s in observed}:
            events_name = "observation_span"
        else:
            assert event_spans == {parent_hex}, (event_spans, parent_hex)
            events_name = "host_request_span"

        def work_points(found):
            return [(m, p) for m, p in found if m.name == "work.count"]

        found, metric_batches = metric_points(
            wire,
            [canonical(metric_encoding).encode()],
            lambda found: sum(p.as_int for _, p in work_points(found)) >= 4,
        )
        counted = work_points(found)
        series = {
            {a.key: a.value for a in p.attributes}["value"].int_value: p.as_int
            for _, p in counted
        }
        # One series per captured value, no Python series limit: 1 twice, 2 and 3 once.
        assert series == {1: 2, 2: 1, 3: 1} and len(counted) == 3, series
        metric = counted[0][0]
        assert metric.unit == "{call}" and metric.sum.is_monotonic
        assert metric.sum.aggregation_temporality == 1  # delta
        mirrored = metric_mirror.get_metrics_data()
        assert mirrored is None or not any(
            m.name == "work.count"
            for rm in mirrored.resource_metrics
            for sm in rm.scope_metrics
            for m in sm.metrics
        ), "an Observation metric reached the host meter provider"
        # A host log processor that fails changes nothing: no Observation output reaches it. The
        # application's result and its own exception retain their identity.
        fail_log[0] = True
        assert app.run(1) == 1
        fail_log[0] = False
        original_error = ValueError("synthetic application failure")

        def fail_body():
            raise original_error

        try:
            app.run(1, fail_body)
        except ValueError as caught:
            assert caught is original_error
        else:
            raise AssertionError("application exception was lost")

        entered, resume = threading.Event(), threading.Event()
        restored, held_parent = [], []

        def held_call():
            with (
                trace.get_tracer_provider()
                .get_tracer("host")
                .start_as_current_span("held-parent") as parent
            ):
                held_parent.append("%016x" % parent.get_span_context().span_id)

                def body():
                    entered.set()
                    assert resume.wait(5)

                assert app.run(1, body) == 1
                # By ID: under ddtrace's shared context, each read is a new wrapper.
                restored.append(
                    trace.get_current_span().get_span_context().span_id
                    == parent.get_span_context().span_id
                )

        worker = threading.Thread(target=held_call)
        worker.start()
        shutdown = None
        try:
            assert entered.wait(5)
            if args.terminal == "stop":
                assert runtime.stop("work", "inc", 1) == 1
            else:
                runtime.shutdown(
                    time.monotonic()
                    + (-1 if args.terminal == "shutdown-expired" else 2)
                )
                shutdown = runtime.shutdown(time.monotonic() + 2)
                assert not shutdown.cleanup_complete and shutdown.closed == 1
                assert shutdown.abandoned == int(args.terminal == "shutdown-expired")
                assert shutdown.notified == int(args.terminal == "shutdown")
            assert not runtime.close()
            assert runtime.drain()["awaiting_cleanup"] == 1
            # The held span already ended (its record is written), while native code keeps its
            # context set until the frame exits on its own thread.
            during_hold = {"spans_open": owner.native.stats()["spans_open"]}
            assert during_hold == {"spans_open": 0}, during_hold
        finally:
            resume.set()
            worker.join(5)
        assert not worker.is_alive()
        assert restored == [True]
        assert runtime.drain()["entries"] == runtime.drain()["awaiting_cleanup"] == 0
        if shutdown is not None:
            assert runtime.shutdown(time.monotonic() + 2).cleanup_complete
        assert runtime.close()
        assert owner.native.wait(owner.native.mark(), 5)
        stats = owner.native.stats()
        assert stats["spans_open"] == 0, stats
        # Seven spans: the four above, the one beside the failing host log processor, the one the
        # application's exception unwound, and the held one the terminal closed.
        final_spans, span_batches = native_spans(wire, span_encodings, 7)
        completions = sorted(s["completion"] for s in final_spans)
        terminal = "stopped" if args.terminal == "stop" else "shutdown"
        assert len(final_spans) == 7 and completions == sorted(["ended"] * 6 + [terminal]), (
            completions
        )
        assert stats["spans_started"] == stats["spans_written"] == 7, stats
        assert not any(s.name == "work" for s in host_spans.get_finished_spans())
        assert not [
            path for path, _, request in wire if path == "/v1/traces" and request.resource_spans
        ]
        # The four above and the one beside the failing host log processor: each ended with its return
        # rule's update (value, status ok).
        returned = [s for s in final_spans if len(s["contributions"]) == 2]
        assert len(returned) == 5 and all(
            s["completion"] == "ended" and s["status_code"] == 1 for s in returned
        )
        # The application's exception unwound its span: ended, with no update (the definition
        # has no unwind rule) and so no authored status, as before.
        [unwound] = [
            s for s in final_spans if s["completion"] == "ended" and len(s["contributions"]) == 1
        ]
        assert unwound["status_code"] == 0 and "value" not in unwound["attributes"]
        [held] = [s for s in final_spans if s["completion"] == terminal]
        # The terminal closed the held span before its return: the return rule never added
        # its update, and the host's held-parent is its parent.
        assert len(held["contributions"]) == 1 and "value" not in held["attributes"]
        assert held["parent_span_id"] == held_parent[0]
        print(
            json.dumps(
                {
                    "revision": args.revision,
                    "python": platform.python_version(),
                    "platform": platform.platform(),
                    "sdk": version("struct-sdk"),
                    "sdk_module": struct_sdk.__file__,
                    "native": _native.native_version(),
                    "otel": version("opentelemetry-sdk"),
                    "mode": args.mode,
                    "trace_source": owner.trace_source,
                    "wire": {
                        "otlp_spans": 0,
                        "native_spans": len(observed),
                        "native_span_batches": span_batches,
                        "native_events": len(records),
                        "metric_series": len(series),
                        "native_metric_batches": metric_batches,
                    },
                    "unique_event_ids": len(ids),
                    "events_name": events_name,
                    "metric_measurements": sum(series.values()),
                    "host_spans": host_names,
                    "observation_spans_in_host_provider": 0,
                    "struct_redaction": True,
                    "redacted_static_refused": True,
                    "host_logger_events": 0,
                    "parent_span_preserved": True,
                    "native_span_stats": {
                        key: stats[key]
                        for key in ("spans_started", "spans_written", "spans_open")
                    },
                    "lifecycle": {
                        "terminal": args.terminal,
                        "shutdown_before_return": asdict(shutdown)
                        if shutdown
                        else None,
                        "total_native_spans": len(final_spans),
                        "native_span_completions": completions,
                        "unwound_span_status": unwound["status_code"],
                        "while_held": during_hold,
                        "deferred_close": True,
                        "original_thread_context_restored": restored[0],
                        "awaiting_cleanup_after_drain": runtime.drain()[
                            "awaiting_cleanup"
                        ],
                        "application_result_and_exception_preserved": True,
                    },
                    "limitations": "loopback OTLP and Observation batch receiver; no ingest/storage/staging/production; explicit wiring, not struct.init",
                },
                indent=2,
            )
        )
    finally:
        runtime.close()
        owner.native.close()
        owner.native.close_delivery(2)
        owner.native.finish_delivery()
        tp.shutdown()
        lp.shutdown()
        mp.shutdown()
        server.shutdown()
        server.server_close()
        thread.join(2)
        sys.modules.pop(app.__name__, None)


if __name__ == "__main__":
    main()
