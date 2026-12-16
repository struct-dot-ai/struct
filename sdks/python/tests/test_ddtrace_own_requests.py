"""Struct's own requests under a real ddtrace.

ddtrace's `requests` integration traces every `Session.send` and injects its trace headers, and it
ignores OpenTelemetry's suppression. Struct's sessions bypass `Session.send`, so the default
integrations record no span and add no trace headers for Struct's requests, and the app's own traces
are what they are without Struct. Every Python HTTP request Struct sends also carries
`dd-otlp-export: true`, which the opt-in urllib3 integration honours from ddtrace 4.17.0. The
real-ddtrace test skips without ddtrace; `STRUCT_DDTRACE_REQUIRED=1` (CI, with ddtrace 3.19.9, 4.15.0
and 4.17.2) turns that skip into a failure. Everything runs on local ports; nothing leaves the machine.
"""

from __future__ import annotations

import collections
import importlib
import importlib.util
import json
import os
import subprocess
import sys
import threading
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest
import requests

from struct_sdk._fork_safe_http import fork_safe_session
from struct_sdk._observations.poller import ObservationConfigClient

TRACE_HEADERS = {
    "traceparent",
    "tracestate",
    "x-datadog-trace-id",
    "x-datadog-parent-id",
    "x-datadog-sampling-priority",
    "x-datadog-tags",
}
APP = Path(__file__).with_name("ddtrace_app.py")
SRC = Path(__file__).resolve().parents[1] / "src"


def test_every_struct_session_asks_ddtrace_to_leave_its_requests_alone() -> None:
    assert fork_safe_session().headers["dd-otlp-export"] == "true"


def test_struct_sessions_never_pass_through_requests_session_send(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # Where every ddtrace release, and OpenTelemetry's requests instrumentation, wrap requests.
    wrapped: list[str] = []
    original = requests.Session.send

    def traced_send(
        self: requests.Session, request: requests.PreparedRequest, **kwargs: Any
    ) -> requests.Response:
        wrapped.append(request.url or "")
        return original(self, request, **kwargs)

    monkeypatch.setattr(requests.Session, "send", traced_send)
    ingest = _Server(record=True)
    try:
        response = fork_safe_session().post(
            f"{ingest.url}/v1/logs", data=b"batch", timeout=5
        )
        requests.Session().get(f"{ingest.url}/app", timeout=5)
    finally:
        ingest.http.shutdown()
        ingest.http.server_close()
    assert response.status_code == 200 and response.content == b"{}"
    assert [path for path, _ in ingest.requests] == ["/v1/logs", "/app"]
    assert wrapped == [f"{ingest.url}/app"]


class _Server:
    """A local HTTP endpoint that answers 200 and, if asked, records each request's path and headers."""

    def __init__(self, record: bool) -> None:
        self.requests: list[tuple[str, dict[str, str]]] = []
        server = self

        class Handler(BaseHTTPRequestHandler):
            def _answer(self) -> None:
                self.rfile.read(int(self.headers.get("Content-Length") or 0))
                if record:
                    server.requests.append(
                        (self.path, {k.lower(): v for k, v in self.headers.items()})
                    )
                body = (
                    b'{"rate_by_service":{}}' if self.path.startswith("/v0.") else b"{}"
                )
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            do_GET = do_POST = do_PUT = _answer

            def log_message(self, *args: Any) -> None:
                pass

        self.http = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.http.server_address[1]}"


def test_the_configuration_poll_asks_ddtrace_to_leave_it_alone_too() -> None:
    # The poll skips `Session.send`, so it carries the header itself: ddtrace's urllib3 integration,
    # when an app turns it on, reads it from the request.
    api = _Server(record=True)
    try:
        ObservationConfigClient(
            api_url=api.url, api_key="sk-test", service="checkout", environment="test"
        ).poll_once()
    finally:
        api.http.shutdown()
        api.http.server_close()
    assert [headers["dd-otlp-export"] for _, headers in api.requests] == ["true"]


@pytest.fixture
def servers() -> Iterator[dict[str, _Server]]:
    made = {
        "struct": _Server(record=True),
        "agent": _Server(record=False),
        "downstream": _Server(record=False),
    }
    yield made
    for server in made.values():
        server.http.shutdown()
        server.http.server_close()


def _run(
    servers: dict[str, _Server], struct: bool, tmp_path: Path, **extra: str
) -> list[dict[str, Any]]:
    servers["struct"].requests.clear()
    spans_out = tmp_path / f"spans-{struct}-{len(extra)}.json"
    env = {
        "PATH": os.environ.get("PATH", ""),
        "PYTHONPATH": os.pathsep.join(
            [
                str(SRC),
                *[p for p in os.environ.get("PYTHONPATH", "").split(os.pathsep) if p],
            ]
        ),
        "DD_TRACE_AGENT_URL": servers["agent"].url,
        "DD_SERVICE": "checkout",
        "DD_ENV": "test",
        "DD_INSTRUMENTATION_TELEMETRY_ENABLED": "false",
        "DD_REMOTE_CONFIGURATION_ENABLED": "false",
        "DD_TRACE_STARTUP_LOGS": "false",
        "STRUCT_INGEST": servers["struct"].url,
        "DOWNSTREAM": servers["downstream"].url,
        "SPANS_OUT": str(spans_out),
        "STRUCT": "1" if struct else "0",
        **extra,
    }
    run = subprocess.run(
        [
            sys.executable,
            "-c",
            "import sys; from ddtrace.commands.ddtrace_run import main; sys.argv[0] = 'ddtrace-run'; main()",
            sys.executable,
            str(APP),
        ],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert run.returncode == 0, run.stdout[-2000:] + run.stderr[-4000:]
    return json.loads(spans_out.read_text())


def _signatures(
    spans: list[dict[str, Any]], downstream: str
) -> collections.Counter[tuple[str, ...]]:
    return collections.Counter(
        (
            s["name"],
            s["resource"],
            s["service"],
            s["url"].replace(downstream, "DOWNSTREAM"),
            "child" if s["parent_id"] else "root",
        )
        for s in spans
    )


@pytest.mark.parametrize("urllib3", [False, True], ids=["default", "urllib3-on"])
def test_real_ddtrace_traces_the_app_as_without_struct_and_none_of_structs_requests(
    servers: dict[str, _Server], tmp_path: Path, urllib3: bool
) -> None:
    if importlib.util.find_spec("ddtrace") is None:
        if os.environ.get("STRUCT_DDTRACE_REQUIRED"):
            pytest.fail("STRUCT_DDTRACE_REQUIRED is set, but ddtrace is not installed")
        pytest.skip("ddtrace is not installed")
    # From 4.17.0 ddtrace's requests and urllib3 integrations leave alone a request with this header.
    constants = importlib.import_module("ddtrace.internal.constants")
    if hasattr(constants, "OTLP_HTTP_EXPORT_HEADER"):
        assert (
            constants.OTLP_HTTP_EXPORT_HEADER,
            constants.OTLP_HTTP_EXPORT_HEADER_VALUE,
        ) == ("dd-otlp-export", "true")
    elif urllib3:
        pytest.skip(
            "before 4.17.0, ddtrace's urllib3 integration traces every request, Struct's too"
        )
    extra = {"DD_PATCH_MODULES": "urllib3:true"} if urllib3 else {}

    alone = _run(servers, struct=False, tmp_path=tmp_path, **extra)
    assert servers["struct"].requests == []
    assert len([s for s in alone if s["name"] == "web.request"]) == 20

    with_struct = _run(servers, struct=True, tmp_path=tmp_path, **extra)
    received = servers["struct"].requests
    # The configuration poll runs with the compiled native module; metric exports carry
    # the process metrics of OpenTelemetry's system-metrics instrumentation, when it is installed.
    native = importlib.util.find_spec("struct_sdk_native._native") is not None
    process_metrics = (
        importlib.util.find_spec("opentelemetry.instrumentation.system_metrics")
        is not None
    )
    expected = {"/v1/traces", "/v1/logs"}
    expected |= {"/api/observations/runtime/config"} if native else set()
    expected |= {"/v1/metrics"} if process_metrics else set()
    assert {path.split("?")[0] for path, _ in received} >= expected
    struct_port = servers["struct"].url.rsplit(":", 1)[1]
    assert [s for s in with_struct if f":{struct_port}" in s["url"]] == []
    assert _signatures(with_struct, servers["downstream"].url) == _signatures(
        alone, servers["downstream"].url
    )
    for path, headers in received:
        assert TRACE_HEADERS.isdisjoint(headers), path
        # Rust delivery's Observation batches never pass through Python's HTTP stack.
        if not path.startswith("/v1/observations/batches"):
            assert headers["dd-otlp-export"] == "true", path

    # Each request that flushed keeps its downstream calls as its children, in its trace.
    roots = {s["span_id"]: s for s in with_struct if s["name"] == "web.request"}
    children = [s for s in with_struct if s["parent_id"] in roots]
    assert len(children) == 40
    assert all(s["trace_id"] == roots[s["parent_id"]]["trace_id"] for s in children)
