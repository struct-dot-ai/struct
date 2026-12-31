"""What Struct holds is sent when a process ends without running ``atexit``: a Uvicorn server that a
signal stops, and a worker that ``multiprocessing`` forked before Python 3.13."""

from __future__ import annotations

import asyncio
import os
import signal
import socket
import subprocess
import sys
import threading
import time
import types
import urllib.request
from pathlib import Path
from typing import Any, Iterator

import pytest
from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest
from opentelemetry.proto.collector.metrics.v1.metrics_service_pb2 import ExportMetricsServiceRequest
from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import ExportTraceServiceRequest

from struct_sdk import _stop
from struct_sdk.core import StructSDK

from ._loopback import LoopbackServer

APP = '''
import logging, os, sys
from opentelemetry import _logs, metrics, trace
from struct_sdk import struct

def start():
    global count
    if "own-opentelemetry" in sys.argv:
        from opentelemetry.instrumentation.logging.handler import LoggingHandler
        from opentelemetry.sdk._logs import LoggerProvider
        from opentelemetry.sdk.metrics import MeterProvider
        from opentelemetry.sdk.trace import TracerProvider
        trace.set_tracer_provider(TracerProvider())
        metrics.set_meter_provider(MeterProvider())
        logs = LoggerProvider()
        _logs.set_logger_provider(logs)
        logging.getLogger("app").addHandler(LoggingHandler(logger_provider=logs))
    struct.init(ingest_key="pk-test", endpoint=os.environ["INGEST"], observations=False)
    count = metrics.get_meter("app").create_counter("work")

def work():
    with trace.get_tracer("app").start_as_current_span("work"):
        logging.getLogger("app").warning("work")
    count.add(1)

async def app(scope, receive, send):
    assert scope["type"] == "http"
    work()
    await send({"type": "http.response.start", "status": 200, "headers": [(b"content-length", b"0")]})
    await send({"type": "http.response.body"})
'''
SERVER = APP + '''
start()
if __name__ == "__main__":
    import uvicorn

    uvicorn.run(app, fd=int(sys.argv[1]))
'''
WORKER = APP + '''
def worker():
    start()
    work()

if __name__ == "__main__":
    import multiprocessing

    process = multiprocessing.get_context(sys.argv[1]).Process(target=worker)
    process.start()
    process.join()
    sys.exit(process.exitcode)
'''


@pytest.fixture
def ingest() -> Iterator[LoopbackServer]:
    server = LoopbackServer()
    yield server
    server.close()


def arrived(ingest: LoopbackServer) -> tuple[int, int, int]:
    """How many of the app's spans, log lines and counts reached Struct."""
    spans = lines = count = 0
    for path, body in list(ingest.bodies):
        if path == "/v1/traces":
            for sent in ExportTraceServiceRequest.FromString(body).resource_spans:
                spans += sum(span.name == "work" for scope in sent.scope_spans for span in scope.spans)
        elif path == "/v1/logs":
            for sent in ExportLogsServiceRequest.FromString(body).resource_logs:
                lines += sum(
                    line.body.string_value == "work" for scope in sent.scope_logs for line in scope.log_records
                )
        elif path == "/v1/metrics":
            for sent in ExportMetricsServiceRequest.FromString(body).resource_metrics:
                count += sum(
                    point.as_int
                    for scope in sent.scope_metrics for metric in scope.metrics if metric.name == "work"
                    for point in metric.sum.data_points
                )
    return spans, lines, count


@pytest.mark.skipif(os.name != "posix", reason="POSIX signals")
@pytest.mark.parametrize("start", [
    pytest.param(["-m", "uvicorn", "app:app", "--fd"], id="uvicorn-loads-the-app"),
    pytest.param(["app.py"], id="the-app-runs-uvicorn-beside-its-own-opentelemetry"),
])
def test_a_signal_that_stops_uvicorn_loses_none_of_the_last_requests(
    start: list[str], ingest: LoopbackServer, tmp_path: Path
) -> None:
    (tmp_path / "app.py").write_text(SERVER)
    with socket.create_server(("127.0.0.1", 0)) as listener:
        fd = listener.fileno()
        own = ["own-opentelemetry"] if start == ["app.py"] else []
        server = subprocess.Popen(
            [sys.executable, *start, str(fd), *own], cwd=tmp_path, env={**os.environ, "INGEST": ingest.url}, pass_fds=[fd]
        )
        try:
            for _ in range(3):
                urllib.request.urlopen(f"http://127.0.0.1:{listener.getsockname()[1]}/", timeout=30).close()
            server.send_signal(signal.SIGTERM)
            ended = server.wait(30)
        finally:
            server.kill()

    assert arrived(ingest) == (3, 3, 3)
    assert ended == -signal.SIGTERM  # Uvicorn still ends on the signal it got.


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs fork")
@pytest.mark.parametrize("method", ["fork", "forkserver"])
def test_a_forked_worker_sends_its_last_data(method: str, ingest: LoopbackServer, tmp_path: Path) -> None:
    script = tmp_path / "worker.py"
    script.write_text(WORKER)

    subprocess.run([sys.executable, script, method], env={**os.environ, "INGEST": ingest.url}, check=True, timeout=60)

    assert arrived(ingest) == (1, 1, 1)


def uvicorn_with(**members: Any) -> Any:
    """A server of a ``uvicorn.server`` whose ``Server`` has these members, once Struct has seen it."""
    server = type("Server", (), members)
    _stop._on_uvicorn(types.SimpleNamespace(Server=server))
    return server()


async def shutdown(self: Any, sockets: Any = None) -> Any:
    return sockets


def test_only_a_stop_that_skips_atexit_sends(monkeypatch: pytest.MonkeyPatch) -> None:
    sends: list[list[signal.Signals]] = []
    server = uvicorn_with(shutdown=shutdown)
    monkeypatch.setattr(_stop, "_start_flush", lambda: sends.append(server._captured_signals) or (lambda: False))
    for captured in [], [signal.SIGINT], [signal.SIGTERM], [signal.SIGINT, signal.SIGTERM]:
        server._captured_signals = captured
        assert asyncio.run(server.shutdown("sockets")) == "sockets"

    assert sends == [[signal.SIGTERM], [signal.SIGINT, signal.SIGTERM]]


def test_an_app_that_goes_on_after_the_stop_is_still_covered(real_otlp_export: None, ingest: LoopbackServer) -> None:
    sdk = StructSDK()
    sdk.init("pk-test", endpoint=ingest.url, auto_instrument=False, observations=False)
    tracer = sdk._tracer_provider.get_tracer("app")
    server = uvicorn_with(shutdown=shutdown, _captured_signals=[signal.SIGTERM])

    tracer.start_span("work").end()
    asyncio.run(server.shutdown())
    assert arrived(ingest)[0] == 1

    tracer.start_span("work").end()
    sdk.shutdown()
    assert arrived(ingest)[0] == 2


def test_an_ingest_that_never_answers_costs_one_timeout_and_never_blocks_the_loop(
    real_otlp_export: None, ingest: LoopbackServer, monkeypatch: pytest.MonkeyPatch
) -> None:
    measured = threading.Event()
    handler = ingest.http.RequestHandlerClass
    answer = handler.do_POST
    monkeypatch.setattr(handler, "do_POST", lambda request: measured.wait(30) and answer(request))
    sdk = StructSDK()
    sdk.init(
        "pk-test", endpoint=ingest.url, auto_instrument=False, observations=False, shutdown_timeout_seconds=1.0
    )
    sdk._tracer_provider.get_tracer("app").start_span("work").end()
    server = uvicorn_with(shutdown=shutdown, _captured_signals=[signal.SIGTERM])

    async def stop() -> int:
        turns = 0
        stopping = asyncio.ensure_future(server.shutdown())
        while not stopping.done():
            await asyncio.sleep(0.01)
            turns += 1
        return turns

    try:
        began = time.monotonic()
        turns = asyncio.run(stop())
        waited = time.monotonic() - began
        sdk.shutdown()  # As the app's own handler or ``atexit`` may do next.
        took = time.monotonic() - began
    finally:
        measured.set()
        for thread in threading.enumerate():
            if thread.name in ("struct-sdk-flush", "struct-sdk-shutdown"):
                thread.join(10)

    assert turns > 10
    assert 0.9 < waited <= took < 1.8


def test_another_release_of_uvicorn_stops_as_it_does_without_struct() -> None:
    def blocking(self: Any) -> str:
        return "stopped"

    assert not hasattr(uvicorn_with(), "shutdown")
    assert type(uvicorn_with(shutdown=blocking)).shutdown is blocking
    without_signals = uvicorn_with(shutdown=shutdown)
    assert asyncio.run(without_signals.shutdown("sockets")) == "sockets"


def test_uvicorn_is_wrapped_once_however_often_struct_starts(monkeypatch: pytest.MonkeyPatch) -> None:
    from uvicorn.server import Server

    monkeypatch.setattr(Server, "shutdown", getattr(Server.shutdown, "__wrapped__", Server.shutdown))
    original = Server.shutdown
    for _ in range(2):
        _stop.register()

    assert vars(Server.shutdown)["__wrapped__"] is original
