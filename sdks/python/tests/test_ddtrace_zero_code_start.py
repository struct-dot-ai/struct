"""Struct beside a real ddtrace-run.

`opentelemetry-instrument ddtrace-run app` starts Struct inside ddtrace's bootstrap, before ddtrace
patches libraries. Struct waits for that step, so it leaves Flask and requests to ddtrace: Datadog
gets the same spans as without Struct (no spans for OpenTelemetry's Flask hooks) and the downstream
`traceparent` names ddtrace's span. The app's log records reach Struct with the IDs of the ddtrace
span they were written in, with that zero-code start and with `struct.init()` in the app. Skips
without ddtrace or Flask; `STRUCT_DDTRACE_REQUIRED=1` (CI,
with ddtrace 3.19.9, 4.15.0 and 4.17.2) turns the skip into a failure. Everything runs on local
ports; nothing leaves the machine.
"""

from __future__ import annotations

import collections
import importlib.util
import json
import os
import subprocess
import sys
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest
from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest

from ._loopback import LoopbackServer

APP = Path(__file__).with_name("ddtrace_zero_code_app.py")
DDTRACE_RUN = "import sys; from ddtrace.commands.ddtrace_run import main; sys.argv[0] = 'ddtrace-run'; main()"
OTEL_INSTRUMENT = (
    "import sys; from opentelemetry.instrumentation.auto_instrumentation import run; "
    "sys.argv[0] = 'opentelemetry-instrument'; run()"
)


@pytest.fixture
def servers() -> Iterator[dict[str, LoopbackServer]]:
    made = {"struct": LoopbackServer(), "agent": LoopbackServer(), "downstream": LoopbackServer()}
    yield made
    for server in made.values():
        server.close()


def _run(servers: dict[str, LoopbackServer], struct: str, tmp_path: Path) -> dict[str, Any]:
    """Run the app under ddtrace-run with Struct "off", "zero-code" or "in-code"."""
    for server in servers.values():
        server.clear()
    out = tmp_path / f"out-{struct}.json"
    env = {
        "PATH": os.environ.get("PATH", ""),
        "DD_TRACE_AGENT_URL": servers["agent"].url,
        "DD_SERVICE": "checkout",
        "DD_ENV": "test",
        "DD_INSTRUMENTATION_TELEMETRY_ENABLED": "false",
        "DD_REMOTE_CONFIGURATION_ENABLED": "false",
        "DD_TRACE_STARTUP_LOGS": "false",
        "DOWNSTREAM": servers["downstream"].url,
        "OUT": str(out),
    }
    command = [sys.executable, "-c", DDTRACE_RUN, sys.executable, str(APP)]
    if struct == "in-code":
        env.update(STRUCT_IN_CODE="1", STRUCT_INGEST_URL=servers["struct"].url)
    elif struct == "zero-code":
        env.update(
            OTEL_PYTHON_DISTRO="struct",
            OTEL_SERVICE_NAME="checkout",
            STRUCT_INGEST_KEY="pk-test",
            STRUCT_INGEST_URL=servers["struct"].url,
        )
        command = [sys.executable, "-c", OTEL_INSTRUMENT, *command]
    run = subprocess.run(command, env=env, capture_output=True, text=True, timeout=120)
    assert run.returncode == 0, run.stdout[-2000:] + run.stderr[-4000:]
    # Struct's deferred step ran inside ddtrace's bootstrap without breaking it.
    assert "error configuring Datadog tracing" not in run.stderr, run.stderr[-4000:]
    return json.loads(out.read_text())


def _datadog_view(spans: list[dict[str, Any]]) -> collections.Counter[tuple[Any, ...]]:
    return collections.Counter((s["name"], s["resource"], s["service"], s["root"]) for s in spans)


def _log_ids(servers: dict[str, LoopbackServer]) -> dict[str, list[tuple[str, str]]]:
    """The trace and span IDs of each app record Struct received, by body."""
    ids: dict[str, list[tuple[str, str]]] = collections.defaultdict(list)
    for path, body in servers["struct"].bodies:
        if path != "/v1/logs":
            continue
        for resource_logs in ExportLogsServiceRequest.FromString(body).resource_logs:
            for scope_logs in resource_logs.scope_logs:
                if scope_logs.scope.name != "app":
                    continue
                for record in scope_logs.log_records:
                    ids[record.body.string_value].append((record.trace_id.hex(), record.span_id.hex()))
    return dict(ids)


def _downstream_parents(servers: dict[str, LoopbackServer], spans: list[dict[str, Any]]) -> list[str]:
    """The name of the ddtrace span each downstream request's traceparent names, or "not ddtrace's"."""
    by_id = {(s["trace_id"], s["span_id"]): s["name"] for s in spans}
    named = []
    for _, headers in servers["downstream"].requests:
        _, trace_id, span_id, _ = headers["traceparent"].split("-")
        named.append(by_id.get((trace_id, span_id), "not ddtrace's"))
    return named


@pytest.mark.parametrize("start", ["zero-code", "in-code"])
def test_struct_leaves_datadogs_flask_and_requests_traces_as_without_it_and_links_logs_to_them(
    servers: dict[str, LoopbackServer], tmp_path: Path, start: str
) -> None:
    for module in ("ddtrace", "flask"):
        if importlib.util.find_spec(module) is None:
            if os.environ.get("STRUCT_DDTRACE_REQUIRED"):
                pytest.fail(f"STRUCT_DDTRACE_REQUIRED is set, but {module} is not installed")
            pytest.skip(f"{module} is not installed")

    alone = _run(servers, struct="off", tmp_path=tmp_path)
    assert servers["struct"].requests == []
    assert len([s for s in alone["spans"] if s["name"] == "flask.request"]) == 5
    assert _downstream_parents(servers, alone["spans"]) == ["requests.request"] * 5

    with_struct = _run(servers, struct=start, tmp_path=tmp_path)
    assert _datadog_view(with_struct["spans"]) == _datadog_view(alone["spans"])
    assert _downstream_parents(servers, with_struct["spans"]) == ["requests.request"] * 5
    # Struct turned on neither instrumentor ddtrace patches, and each of the app's log records names
    # the ddtrace span of the view that wrote it.
    assert with_struct["instrumented"] == {"flask": False, "requests": False}
    # Joined by request number, not export order: each record names its own request's view span,
    # and the record in a continued context names that context.
    views = {s["request"]: (s["trace_id"], s["span_id"]) for s in with_struct["spans"] if s["name"] == "__main__.work"}
    assert _log_ids(servers) == {
        **{f"work done {n}": [views[str(n)]] for n in range(5)},
        "continued": [tuple(with_struct["continued"])],
    }
