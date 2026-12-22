"""The app for `test_ddtrace_zero_code_start.py`, run under `ddtrace-run`, alone, with
`opentelemetry-instrument` and Struct's distro in front, or calling `struct.init()` itself
(STRUCT_IN_CODE=1): 5 Flask requests, each with a log line and a downstream call. ddtrace's finished
spans (each view span tagged with its request's number) and which OpenTelemetry instrumentors are
on are written to OUT as JSON. Then one more line is logged in a ddtrace context continued from
synthetic IDs, with no local span."""

from __future__ import annotations

import json
import logging
import os
import sys
from typing import Any

import flask
import requests
from ddtrace.trace import Context, TraceFilter, tracer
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
                    "request": span.get_tag("request.n"),
                }
            )
        return trace


tracer.configure(trace_processors=[Collect()])
struct_in_code = os.environ.get("STRUCT_IN_CODE") == "1"
if struct_in_code:
    from struct_sdk import struct

    struct.init(ingest_key="pk-test", service_name="checkout", endpoint=os.environ["STRUCT_INGEST_URL"])
app = flask.Flask(__name__)
log = logging.getLogger("app")


@app.route("/work")
def work() -> str:
    n = flask.request.args["n"]
    tracer.current_span().set_tag("request.n", n)
    log.warning("work done %s", n)
    requests.get(f"{os.environ['DOWNSTREAM']}/work", timeout=5)
    return "ok"


client = app.test_client()
for n in range(5):
    # ddtrace ends a request's spans when the WSGI response is closed.
    with client.get(f"/work?n={n}") as response:
        assert response.status_code == 200

# A context ddtrace continued from another service, with no local span yet.
continued = {"trace_id": 0x6B20DAE600000000A7DB7471379BCDE3, "span_id": 0x90FAE540317F426A}
tracer.context_provider.activate(Context(**continued))
log.warning("continued")
tracer.context_provider.activate(None)

instrumented = {
    "flask": FlaskInstrumentor().is_instrumented_by_opentelemetry,
    "requests": RequestsInstrumentor().is_instrumented_by_opentelemetry,
}
if struct_in_code or os.environ.get("OTEL_PYTHON_DISTRO") == "struct":
    from struct_sdk import struct

    assert struct._initialized
    struct.shutdown()
tracer.flush()
with open(os.environ["OUT"], "w") as out:
    json.dump(
        {
            "spans": spans,
            "instrumented": instrumented,
            "continued": [f"{continued['trace_id']:032x}", f"{continued['span_id']:016x}"],
            # ddtrace sets this before its post-preload steps and clears it if one raises.
            "bootstrap_loaded": getattr(sys.modules.get("ddtrace.bootstrap.sitecustomize"), "loaded", None),
        },
        out,
    )
