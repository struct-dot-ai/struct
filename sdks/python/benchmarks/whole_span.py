"""Whole-span cost: an Observation span (native capture, Rust delivery) against an OpenTelemetry
Python span (the SDK's `BatchSpanProcessor` and OTLP HTTP exporter), both delivered to the same
loopback receiver.

One fresh process per run prints one JSON line. Run each mode in several processes and take the
median across them:

    python benchmarks/whole_span.py --mode baseline
    python benchmarks/whole_span.py --mode native
    python benchmarks/whole_span.py --mode otel

Each mode completes delivery of its warmup spans before measuring `calls` more calls with
`perf_counter_ns`. The function is a span with one captured integer attribute: in `native` an
Observation definition (paired `enter`/`return`, `emit.span` with the argument as an attribute),
in `otel` `tracer.start_as_current_span` around the call setting the same attribute, in
`baseline` neither. Reported per call: caller time (p50, p99, mean, in microseconds) and process
CPU time (user + system, every thread of the measured process, delivery included; the receiver runs
in its own process) from the first timed call until the receiver holds every span. Subtract `baseline` from the others for the added cost.

Run from `sdks/python` with the native module built as a release wheel (no test
surface) and `pytest` installed: the Observation configuration is built with the test suite's
snapshot and encoding helpers, as the configuration client would receive it.
"""

from __future__ import annotations

import argparse
import gc
import gzip
import json
import platform
import resource
import statistics
import sys
import time
import types
from collections.abc import Callable
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

APP = """
def run(value):
    return value
"""


def _serve(port: Any, otlp: Any, native: Any) -> None:
    """The receiver, in its own process so its decoding never counts as the measured process's
    CPU: accepts every POST and counts OTLP spans and Observation span records."""
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_POST(self) -> None:  # noqa: N802 - the stdlib's name
            body = self.rfile.read(int(self.headers["Content-Length"]))
            if self.headers.get("Content-Encoding") == "gzip" or body[:2] == b"\x1f\x8b":
                body = gzip.decompress(body)
            if self.path.endswith("/v1/traces"):
                from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import ExportTraceServiceRequest

                request = ExportTraceServiceRequest.FromString(body)
                with otlp.get_lock():
                    otlp.value += sum(len(s.spans) for r in request.resource_spans for s in r.scope_spans)
            elif self.path.endswith("/v1/observations/batches"):
                from struct_sdk_native import _native

                try:
                    spans = len(_native.decode_observation_spans(body))
                except ValueError:
                    spans = 0
                with native.get_lock():
                    native.value += spans
            self.send_response(200)
            self.send_header("Content-Type", "application/x-protobuf")
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, *_args: object) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port.value = server.server_port
    server.serve_forever()


class Receiver:
    """A loopback receiver in its own process (spawned before the SDK starts any thread)."""

    def __init__(self) -> None:
        import multiprocessing

        context = multiprocessing.get_context("spawn")
        self.port, self.otlp, self.native = context.Value("i", 0), context.Value("q", 0), context.Value("q", 0)
        self.process = context.Process(target=_serve, args=(self.port, self.otlp, self.native), daemon=True)
        self.process.start()
        until = time.monotonic() + 30
        while not self.port.value:
            assert time.monotonic() < until, "receiver did not start"
            time.sleep(0.01)
        self.endpoint = f"http://127.0.0.1:{self.port.value}"

    @property
    def otlp_spans(self) -> int:
        return int(self.otlp.value)

    @property
    def native_spans(self) -> int:
        return int(self.native.value)

    def wait(self, attribute: str, count: int, timeout: float) -> bool:
        until = time.monotonic() + timeout
        while time.monotonic() < until:
            if getattr(self, attribute) >= count:
                return True
            time.sleep(0.001)
        return False


def cpu() -> float:
    usage = resource.getrusage(resource.RUSAGE_SELF)
    return usage.ru_utime + usage.ru_stime


def application() -> types.ModuleType:
    module = types.ModuleType("_whole_span_app")
    exec(compile(APP, "/app/whole_span.py", "exec"), module.__dict__)
    sys.modules[module.__name__] = module
    return module


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--mode", choices=["baseline", "native", "otel"], required=True)
    parser.add_argument("--calls", type=int, default=20_000)
    parser.add_argument("--warmup", type=int, default=2_000)
    parser.add_argument("--revision", default="")
    parser.add_argument(
        "--otel-queue", type=int, default=0,
        help="otel mode: the BatchSpanProcessor's queue size; 0 sizes it to hold every span "
        "(the stock 2048 drops most spans in this tight loop)",
    )
    args = parser.parse_args()
    with ExitStack() as lifetime:
        receiver = Receiver()
        lifetime.callback(receiver.process.join, 5)
        lifetime.callback(receiver.process.terminate)
        producers = lifetime.enter_context(ExitStack())
        measure(args, receiver, producers)


def measure(args: argparse.Namespace, receiver: Receiver, producers: ExitStack) -> None:
    app = application()
    call = app.run
    expected = args.warmup + args.calls
    wait_for = None
    flush_warmup: Callable[[], bool] | None = None
    if args.mode == "native":
        import pytest

        from tests.test_observation_compact_events import starting
        from tests.test_observation_events_native import install
        from tests.test_observation_spans_native import compiled

        monkeypatch = pytest.MonkeyPatch()
        producers.callback(monkeypatch.undo)
        begin_gen = starting(monkeypatch)
        begin = next(begin_gen)
        producers.callback(next, begin_gen, None)
        session = begin(collect=False, endpoint=receiver.endpoint)
        artifact = compiled({
            "target": {"module": app.__name__, "symbol": "run"},
            "start": {"at": {"event": "enter"}, "capture": {"value": {"read": "args['value']", "type": "int"}}},
            "end": {"events": ["return", "unwind"]},
            "emit": {"span": {"name": "work.run", "kind": "internal", "parent": "current",
                              "attributes": {"value": {"field": "value"}}}},
        })
        install(session, [artifact])
        wait_for = "native_spans"

        def flush_native_warmup() -> bool:
            return session.native.wait(session.native.mark(), 60.0)

        flush_warmup = flush_native_warmup
    elif args.mode == "otel":
        from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
        from opentelemetry.sdk.trace import TracerProvider
        from opentelemetry.sdk.trace.export import BatchSpanProcessor

        provider = TracerProvider()
        producers.callback(provider.shutdown)
        queue = args.otel_queue or expected + 1024
        provider.add_span_processor(BatchSpanProcessor(
            OTLPSpanExporter(endpoint=receiver.endpoint + "/v1/traces"), max_queue_size=queue
        ))
        tracer = provider.get_tracer("whole_span")
        run = app.run

        def call(value: int) -> int:
            with tracer.start_as_current_span("work.run") as span:
                span.set_attribute("value", value)
                return run(value)

        wait_for = "otlp_spans"
        flush_warmup = provider.force_flush
    for value in range(args.warmup):
        call(value)
    gc.collect()
    if args.warmup and flush_warmup is not None and not flush_warmup():
        raise SystemExit("warmup span flush timed out")
    # Each sender's flush waits for its response. The receiver counts spans before replying.
    if wait_for is not None and getattr(receiver, wait_for) != args.warmup:
        raise SystemExit("incomplete or unexpected warmup span delivery")
    timings = []
    clock = time.perf_counter_ns
    started_cpu = cpu()
    started = time.monotonic()
    for value in range(args.calls):
        before = clock()
        call(value)
        timings.append(clock() - before)
    delivered = True
    if wait_for is not None:
        delivered = receiver.wait(wait_for, expected, 60.0)
    elapsed = time.monotonic() - started
    used_cpu = cpu() - started_cpu
    timings.sort()
    # Shutdown drains the producers before we check for extra or wrong-path spans.
    producers.close()
    received = receiver.native_spans if args.mode == "native" else receiver.otlp_spans
    other = receiver.otlp_spans if args.mode == "native" else receiver.native_spans
    delivered = delivered and received == (expected if wait_for else 0) and other == 0
    print(json.dumps({
        "mode": args.mode,
        "revision": args.revision,
        "python": platform.python_version(),
        "machine": platform.machine(),
        "calls": args.calls,
        "otel_queue": (args.otel_queue or expected + 1024) if args.mode == "otel" else None,
        "delivered": delivered,
        "received": received,
        "p50_us": timings[len(timings) // 2] / 1000,
        "p99_us": timings[int(len(timings) * 0.99)] / 1000,
        "mean_us": statistics.fmean(timings) / 1000,
        "cpu_per_call_us": used_cpu / args.calls * 1e6,
        "wall_s": elapsed,
    }))
    if not delivered:
        raise SystemExit("incomplete or unexpected span delivery")


if __name__ == "__main__":
    main()
