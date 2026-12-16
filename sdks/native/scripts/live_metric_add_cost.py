"""Manual benchmark: what an Observation metric adds to the call it measures, on the caller's thread.

This script measures caller overhead. It runs the
public SDK (`struct_sdk.init`) with a local receiver, installs one point Observation on a function
that returns an int, and times calls in a tight loop: with no Observation, and with one emitting a
counter (attribute `n`, so `--series` series) and a histogram of the result. The definition record
carries its metric encodings, so a build with native metrics adds natively; an older build ignores
them and records through its OpenTelemetry instruments, so the same script measures both.

Needs a CPython 3.12 venv with the SDK and the compiled module (release build), and the SDK's test
helpers on the path. From the repository root:

    PYTHONPATH=sdks/python sdks/python/.venv/bin/python sdks/native/scripts/live_metric_add_cost.py

Prints JSON: per-call nanoseconds (median, p90, p99) above the no-Observation baseline, and the
native metric batches the receiver got.
"""

import argparse
import gc
import gzip
import hashlib
import json
import os
import platform
import sys
import threading
import time
import types
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Callable

from struct_sdk_native import sil

from struct_sdk import core
from struct_sdk._observations.poller import ObservationConfigClient
from struct_sdk._observations.runtime import ObservationRuntime
from tests.test_observation_init_native import configuration


def canonical(value: object) -> str:
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def encoding(instrument: str, name: str, unit: str, fields: list[tuple[str, str]]) -> dict[str, Any]:
    temporality, monotonic = {"counter": ("delta", True), "histogram": ("delta", False)}[instrument]
    return {
        "version": 1, "kind": "metric", "instrument": instrument, "name": name, "unit": unit,
        "temporality": temporality, "monotonic": monotonic,
        "fields": [{"name": key, "type": kind} for key, kind in fields], "static": [],
    }


class Receiver:
    def __init__(self) -> None:
        self.batches: list[tuple[str, bytes]] = []
        receiver = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args: object) -> None:
                pass

            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                receiver.batches.append((self.path, body))
                self.send_response(200)
                self.send_header("Content-Length", "0")
                self.end_headers()

        self.http = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.http.daemon_threads = True
        self.endpoint = "http://127.0.0.1:%d" % self.http.server_address[1]
        threading.Thread(target=self.http.serve_forever, daemon=True).start()


def timed(run: Callable[[int], int], calls: int, series: int) -> dict[str, int]:
    samples = []
    clock = time.perf_counter_ns
    for index in range(calls):
        value = index % series
        start = clock()
        run(value)
        samples.append(clock() - start)
    samples.sort()
    return {q: samples[int(len(samples) * f) - 1] for q, f in (("p50", 0.5), ("p90", 0.9), ("p99", 0.99))}


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--calls", type=int, default=200_000)
    parser.add_argument("--series", type=int, default=10)
    args = parser.parse_args()

    app = types.ModuleType("_struct_metric_cost")
    exec("def run(value):\n    return value\n", app.__dict__)
    sys.modules[app.__name__] = app

    ObservationConfigClient.start = lambda self: None
    ObservationRuntime.start = lambda self: None
    core.StructSDK._auto_instrument = lambda *a: None
    receiver = Receiver()
    sdk = core.StructSDK()
    sdk.init("rk-synthetic", endpoint=receiver.endpoint, api_url="http://127.0.0.1:2", service_name="acme-api",
             environment="production", auto_instrument=False)
    owner = sdk._observation_runtime

    gc.disable()
    for _ in range(3):
        timed(app.run, args.calls // 10, args.series)
    baseline = timed(app.run, args.calls, args.series)

    definition = {
        "target": {"module": app.__name__, "symbol": "run"},
        "at": {"event": "return"},
        "capture": {"value": {"read": "result", "type": "int"}},
        "emit": {"metrics": [
            {"type": "counter", "name": "calls", "unit": "{call}", "value": 1, "attributes": {"n": {"field": "value"}}},
            {"type": "histogram", "name": "result.size", "unit": "1", "value": {"field": "value"}},
        ]},
    }
    artifact = json.loads(sil.compile_definition(json.dumps(definition).encode()).new_artifact().artifact_json)
    paths = {o["action_path"]: o["output_id"] for o in artifact["outputs"]}
    encodings = [encoding("counter", "calls", "{call}", [("n", "int")]), encoding("histogram", "result.size", "1", [])]
    items = [
        {"output": paths[f"/emit/metrics/{i}"], "id": hashlib.sha256(canonical(e).encode()).hexdigest(), "definition": e}
        for i, e in enumerate(encodings)
    ]
    owner.client._current = configuration([artifact], encodings={artifact["definition_id"]: items})
    owner.tick()
    # Every series measured, and the controller given time to install the keeper's growth, before
    # timing: a large --series then measures a table provisioned for it, not its overflow series.
    native = owner._native_events.native if owner._native_events else None
    collect = getattr(native, "collect_metrics", None)
    # Two prefill intervals, as in steady state: the first grows the active tables; at its swap
    # the keeper sizes the next spare from it, so the set the second swap installs is provisioned
    # for every series. Both are delivered on their own; only the timed interval is checked below.
    for _ in range(2):
        for _ in range(20):
            for value in range(args.series):
                app.run(value)
            owner.tick()
            time.sleep(0.05)
        if collect is not None:
            collect(5)
            time.sleep(1)
    receiver.batches.clear()
    for _ in range(3):
        timed(app.run, args.calls // 10, args.series)
    observed = timed(app.run, args.calls, args.series)
    gc.enable()

    if collect is not None:
        started = time.perf_counter_ns()
        collect(5)
        swap_ns = time.perf_counter_ns() - started
        time.sleep(1)
    else:
        swap_ns = None
    # The delivered counter points: one per series, none in the overflow series, or this run
    # measured overflow rather than provisioned series.
    series_seen, overflow_points = set(), 0
    if collect is not None:
        from opentelemetry.proto.collector.metrics.v1.metrics_service_pb2 import ExportMetricsServiceRequest
        from struct_sdk_native import _native

        known = [canonical(e).encode() for e in encodings]
        for path, body in receiver.batches:
            try:
                requests, _, _, _ = _native.decode_metric_batch(gzip.decompress(body), known)
            except ValueError:
                continue
            for encoded in requests:
                for resource in ExportMetricsServiceRequest.FromString(encoded).resource_metrics:
                    for scope in resource.scope_metrics:
                        for metric in scope.metrics:
                            if metric.name != "calls":
                                continue
                            for point in metric.sum.data_points:
                                attrs = {a.key: a.value for a in point.attributes}
                                if "otel.metric.overflow" in attrs:
                                    overflow_points += 1
                                elif "n" in attrs:
                                    series_seen.add(attrs["n"].int_value)
    print(json.dumps({
        "python": platform.python_version(), "machine": platform.machine(), "cpu_count": os.cpu_count(),
        "native_metrics": collect is not None, "calls": args.calls, "series": args.series,
        "baseline_ns": baseline,
        "added_ns": {q: observed[q] - baseline[q] for q in baseline},
        "final_collection_ns": swap_ns,
        "series_delivered": len(series_seen), "overflow_points": overflow_points,
        "batches": sorted({path for path, _ in receiver.batches}),
    }, indent=1))
    sdk.shutdown()


if __name__ == "__main__":
    main()
