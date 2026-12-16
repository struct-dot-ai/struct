"""ddtrace's OpenTelemetry logs and metrics under a real ddtrace-run.

With `DD_LOGS_OTEL_ENABLED` and `DD_METRICS_OTEL_ENABLED`, ddtrace installs the global OpenTelemetry
logger and meter providers and sends the app's Python logs and OpenTelemetry metrics to Datadog.
Struct sends no copy of them unless the app passes `copy_ddtrace_otel=True` or sets
`STRUCT_COPY_DDTRACE_OTEL=true`. The test skips without ddtrace; `STRUCT_DDTRACE_REQUIRED=1` turns
that skip into a failure. Everything runs on local ports; nothing leaves the machine.
"""

from __future__ import annotations

import gzip
import importlib.util
import os
import subprocess
import sys
import textwrap
import threading
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest
from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import (
    ExportLogsServiceRequest,
)
from opentelemetry.proto.collector.metrics.v1.metrics_service_pb2 import (
    ExportMetricsServiceRequest,
)

SRC = Path(__file__).resolve().parents[1] / "src"
CALLS = 20

APP = textwrap.dedent(
    """
    import logging, os
    from opentelemetry import metrics
    from struct_sdk import _otel_logs
    from struct_sdk import struct

    copy = {"argument": {"copy_ddtrace_otel": True}, "argument-off": {"copy_ddtrace_otel": False}}
    struct.init(
        "pk-test",
        service_name="checkout",
        environment="test",
        endpoint=os.environ["STRUCT_INGEST"],
        api_url=os.environ["STRUCT_INGEST"],
        **copy.get(os.environ["COPY"], {}),
    )
    log = logging.getLogger("app")
    counter = metrics.get_meter("app").create_counter("work.calls")
    for _ in range(%d):
        log.warning("work done")
        counter.add(1)
    _otel_logs.api.get_logger_provider().force_flush()
    metrics.get_meter_provider().force_flush()
    struct.shutdown()
    """
    % CALLS
)


class _Otlp:
    """A local OTLP/HTTP endpoint that counts the app's `work done` logs and its `work.calls` total."""

    def __init__(self) -> None:
        self.logs = 0
        self.calls = 0
        lock = threading.Lock()
        server = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                if self.headers.get("Content-Encoding") == "gzip":
                    body = gzip.decompress(body)
                with lock:
                    if self.path.endswith("/v1/logs"):
                        logs = ExportLogsServiceRequest.FromString(body)
                        server.logs += sum(
                            record.body.string_value == "work done"
                            for resource in logs.resource_logs
                            for scope in resource.scope_logs
                            for record in scope.log_records
                        )
                    elif self.path.endswith("/v1/metrics"):
                        series = ExportMetricsServiceRequest.FromString(body)
                        server.calls += sum(
                            point.as_int
                            for resource in series.resource_metrics
                            for scope in resource.scope_metrics
                            for metric in scope.metrics
                            if metric.name == "work.calls"
                            for point in metric.sum.data_points
                        )
                answer = (
                    b'{"rate_by_service":{}}' if self.path.startswith("/v0.") else b"{}"
                )
                self.send_response(200)
                self.send_header("Content-Length", str(len(answer)))
                self.end_headers()
                self.wfile.write(answer)

            do_PUT = do_POST

            def do_GET(self) -> None:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def log_message(self, *args: Any) -> None:
                pass

        self.http = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.http.server_address[1]}"


@pytest.fixture
def endpoints() -> Iterator[dict[str, _Otlp]]:
    made = {"datadog": _Otlp(), "struct": _Otlp()}
    yield made
    for server in made.values():
        server.http.shutdown()
        server.http.server_close()


@pytest.mark.parametrize(
    ("copy", "env", "copied"),
    [
        ("default", {}, False),
        ("argument", {}, True),
        ("default", {"STRUCT_COPY_DDTRACE_OTEL": "true"}, True),
        ("argument-off", {"STRUCT_COPY_DDTRACE_OTEL": "true"}, False),
    ],
    ids=["default", "argument", "env", "argument-wins"],
)
def test_struct_copies_ddtraces_otel_logs_and_metrics_only_when_asked(
    endpoints: dict[str, _Otlp], copy: str, env: dict[str, str], copied: bool
) -> None:
    if importlib.util.find_spec("ddtrace") is None:
        if os.environ.get("STRUCT_DDTRACE_REQUIRED"):
            pytest.fail("STRUCT_DDTRACE_REQUIRED is set, but ddtrace is not installed")
        pytest.skip("ddtrace is not installed")
    datadog = endpoints["datadog"].url
    run = subprocess.run(
        [
            sys.executable,
            "-c",
            "import sys; from ddtrace.commands.ddtrace_run import main; sys.argv[0] = 'ddtrace-run'; main()",
            sys.executable,
            "-c",
            APP,
        ],
        env={
            "PATH": os.environ.get("PATH", ""),
            "PYTHONPATH": os.pathsep.join(
                [
                    str(SRC),
                    *[
                        p
                        for p in os.environ.get("PYTHONPATH", "").split(os.pathsep)
                        if p
                    ],
                ]
            ),
            "DD_TRACE_AGENT_URL": datadog,
            "DD_SERVICE": "checkout",
            "DD_ENV": "test",
            "DD_INSTRUMENTATION_TELEMETRY_ENABLED": "false",
            "DD_REMOTE_CONFIGURATION_ENABLED": "false",
            "DD_TRACE_STARTUP_LOGS": "false",
            "DD_LOGS_OTEL_ENABLED": "true",
            "DD_METRICS_OTEL_ENABLED": "true",
            "OTEL_EXPORTER_OTLP_PROTOCOL": "http/protobuf",
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT": f"{datadog}/v1/logs",
            "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT": f"{datadog}/v1/metrics",
            "STRUCT_INGEST": endpoints["struct"].url,
            "COPY": copy,
            **env,
        },
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert run.returncode == 0, run.stdout[-2000:] + run.stderr[-4000:]

    # ddtrace's own pipeline is the premise: Datadog gets every log and the counter total.
    assert (endpoints["datadog"].logs, endpoints["datadog"].calls) == (CALLS, CALLS), (
        run.stderr[-4000:]
    )
    expected = CALLS if copied else 0
    assert (endpoints["struct"].logs, endpoints["struct"].calls) == (expected, expected)
