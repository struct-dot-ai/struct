"""The app for `test_ddtrace_zero_code_start.py`, run under `ddtrace-run`, with or without
`opentelemetry-instrument` and Struct's distro in front: 5 Flask requests, each with a log line and
a downstream call. ddtrace's finished spans and which OpenTelemetry instrumentors are on are written
to OUT as JSON."""

from __future__ import annotations

import json
import logging
import os
import sys
from typing import Any

import flask
import requests
from ddtrace.trace import TraceFilter, tracer
from opentelemetry.instrumentation.flask import FlaskInstrumentor
from opentelemetry.instrumentation.requests import RequestsInstrumentor

spans: list[dict[str, Any]] = []


class Collect(TraceFilter):
    def process_trace(self, trace: Any) -> Any:
        for span in trace:
            spans.append(
                {
                    "name": span.name,
                    "resource": span.resource,
                    "service": span.service,
                    "trace_id": f"{span.trace_id:032x}",
                    "span_id": f"{span.span_id:016x}",
                    "root": not span.parent_id,
                }
            )
        return trace


tracer.configure(trace_processors=[Collect()])
app = flask.Flask(__name__)
log = logging.getLogger("app")


@app.route("/work")
def work() -> str:
    log.warning("work done")
    requests.get(f"{os.environ['DOWNSTREAM']}/work", timeout=5)
    return "ok"


client = app.test_client()
for _ in range(5):
    # ddtrace ends a request's spans when the WSGI response is closed.
    with client.get("/work") as response:
        assert response.status_code == 200

instrumented = {
    "flask": FlaskInstrumentor().is_instrumented_by_opentelemetry,
    "requests": RequestsInstrumentor().is_instrumented_by_opentelemetry,
}
struct_on = os.environ.get("OTEL_PYTHON_DISTRO") == "struct"
if struct_on:
    from struct_sdk import struct

    assert struct._initialized
    struct.shutdown()
tracer.flush()
with open(os.environ["OUT"], "w") as out:
    json.dump(
        {
            "spans": spans,
            "instrumented": instrumented,
            # ddtrace sets this before its post-preload steps and clears it if one raises.
            "bootstrap_loaded": getattr(sys.modules.get("ddtrace.bootstrap.sitecustomize"), "loaded", None),
        },
        out,
    )
