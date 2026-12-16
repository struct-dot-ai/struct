"""Thread CPU per 100-item batch: OpenTelemetry Python's OTLP encoder against the native one.

Run with the release extension built into an interpreter that has opentelemetry-sdk==1.45.1 and
opentelemetry-exporter-otlp-proto-http==1.45.1, from this package directory:
    python scripts/otlp_encode_bench.py [--rounds N]
Spans: 50 ASGI requests (a SERVER span with 13 HTTP/network attributes and one child span with one
attribute). Logs: 100 INFO records through LoggingHandler inside a span (code.* attributes).
"Struct today" wraps each item in a proxy that adds the export identity to the resource, as
the SDK's exporter does whenever host identity was detected."""

from __future__ import annotations

import argparse
import logging
import statistics
import time
from collections.abc import Callable
from typing import Any

from opentelemetry.exporter.otlp.proto.common._log_encoder import encode_logs
from opentelemetry.exporter.otlp.proto.common.trace_encoder import encode_spans
from opentelemetry.sdk._logs import LoggerProvider, LoggingHandler
from opentelemetry.sdk._logs.export import (
    InMemoryLogRecordExporter,
    SimpleLogRecordProcessor,
)
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.trace import SpanKind
from struct_sdk_native import _native

IDENTITY = {
    "host.name": "web-1",
    "host.arch": "amd64",
    "os.type": "linux",
    "process.runtime.name": "cpython",
    "process.runtime.version": "3.12.8",
    "process.runtime.description": "3.12.8 (main) [GCC 13]",
}
RESOURCE = Resource.create({"service.name": "api", "deployment.environment": "prod"})


def with_identity(resource: Resource) -> Resource:
    missing = {k: v for k, v in IDENTITY.items() if k not in resource.attributes}
    return Resource({**missing, **resource.attributes}, resource.schema_url)


CACHED = with_identity(RESOURCE)


class SpanProxy:
    __slots__ = ("_w",)

    def __init__(self, wrapped: Any) -> None:
        self._w = wrapped

    def __getattr__(self, name: str) -> Any:
        return getattr(self._w, name)

    @property
    def attributes(self) -> Any:
        return self._w.attributes

    @property
    def events(self) -> Any:
        return tuple(self._w.events)

    @property
    def resource(self) -> Any:
        return CACHED


class LogProxy:
    __slots__ = ("_w",)

    def __init__(self, wrapped: Any) -> None:
        self._w = wrapped

    def __getattr__(self, name: str) -> Any:
        return getattr(self._w, name)

    @property
    def resource(self) -> Any:
        return CACHED


def spans() -> list[Any]:
    exporter = InMemorySpanExporter()
    provider = TracerProvider(resource=RESOURCE)
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    tracer = provider.get_tracer("opentelemetry.instrumentation.asgi", "0.66b2")
    for i in range(50):
        with tracer.start_as_current_span(
            "GET /items/{item_id}", kind=SpanKind.SERVER
        ) as span:
            span.set_attributes(
                {
                    "http.method": "GET",
                    "http.scheme": "http",
                    "http.host": "127.0.0.1:8000",
                    "net.host.port": 8000,
                    "http.flavor": "1.1",
                    "http.target": f"/items/{i}",
                    "http.url": f"http://127.0.0.1:8000/items/{i}",
                    "net.peer.ip": "127.0.0.1",
                    "net.peer.port": 51234,
                    "http.user_agent": "bench/1.0",
                    "http.server_name": "127.0.0.1:8000",
                    "http.route": "/items/{item_id}",
                    "http.status_code": 200,
                }
            )
            with tracer.start_as_current_span(
                "GET /items/{item_id} http send"
            ) as child:
                child.set_attribute("asgi.event.type", "http.response.start")
    return list(exporter.get_finished_spans())


def logs() -> list[Any]:
    exporter = InMemoryLogRecordExporter()
    provider = LoggerProvider(resource=RESOURCE)
    provider.add_log_record_processor(SimpleLogRecordProcessor(exporter))
    tracer = TracerProvider(resource=RESOURCE).get_tracer("app")
    log = logging.getLogger("bench.app")
    log.propagate = False
    log.setLevel(logging.INFO)
    log.addHandler(LoggingHandler(level=logging.INFO, logger_provider=provider))
    for i in range(100):
        with tracer.start_as_current_span("req"):
            log.info("handled request %s", f"/items/{i}")
    return list(exporter.get_finished_logs())


def measure(run: Callable[[], Any], rounds: int) -> tuple[float, float, float]:
    for _ in range(20):
        run()
    samples = []
    for _ in range(rounds):
        start = time.thread_time_ns()
        run()
        samples.append((time.thread_time_ns() - start) / 1000)
    samples.sort()
    return (
        statistics.median(samples),
        statistics.fmean(samples),
        samples[(99 * len(samples) + 99) // 100 - 1],
    )


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--rounds", type=int, default=500)
    rounds = parser.parse_args().rounds
    if rounds <= 0:
        parser.error("--rounds must be greater than 0")
    span_batch, log_batch = spans(), logs()
    assert len(span_batch) == 100 and len(log_batch) == 100
    assert (
        _native.encode_otlp_spans(span_batch)
        == encode_spans(span_batch).SerializeToString()
    )
    assert (
        _native.encode_otlp_logs(log_batch)
        == encode_logs(log_batch).SerializeToString()
    )
    assert (
        _native.encode_otlp_spans(span_batch, extra_resource_attributes=IDENTITY)
        == encode_spans([SpanProxy(s) for s in span_batch]).SerializeToString()
    )
    cases = {
        "spans: python encode_spans": lambda: encode_spans(
            span_batch
        ).SerializeToString(),
        "spans: Struct today (proxy + encode_spans)": lambda: encode_spans(
            [SpanProxy(s) for s in span_batch]
        ).SerializeToString(),
        "spans: native": lambda: _native.encode_otlp_spans(span_batch),
        "spans: native + identity": lambda: _native.encode_otlp_spans(
            span_batch, extra_resource_attributes=IDENTITY
        ),
        "logs: python encode_logs": lambda: encode_logs(log_batch).SerializeToString(),
        "logs: Struct today (proxy + encode_logs)": lambda: encode_logs(
            [LogProxy(r) for r in log_batch]
        ).SerializeToString(),
        "logs: native": lambda: _native.encode_otlp_logs(log_batch),
        "logs: native + identity": lambda: _native.encode_otlp_logs(
            log_batch, extra_resource_attributes=IDENTITY
        ),
    }
    print(f"{'case':46} {'median us/batch':>16} {'mean':>9} {'p99':>9} {'us/item':>8}")
    for name, run in cases.items():
        median, mean, p99 = measure(run, rounds)
        print(f"{name:46} {median:16.1f} {mean:9.1f} {p99:9.1f} {median / 100:8.2f}")


if __name__ == "__main__":
    main()
