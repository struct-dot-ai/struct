"""The app for `test_ddtrace_own_requests.py`, run under `ddtrace-run`: 20 traced requests, each
with two downstream calls and a log line. With STRUCT=1 Struct is initialized too and flushes its
providers inside 5 of the requests. ddtrace's finished spans are written to SPANS_OUT as JSON."""

from __future__ import annotations

import json
import logging
import os
from typing import Any

import requests
from ddtrace.trace import TraceFilter, tracer

spans: list[dict[str, Any]] = []


class Collect(TraceFilter):
    def process_trace(self, trace: Any) -> Any:
        for span in trace:
            spans.append(
                {
                    "name": span.name,
                    "resource": span.resource,
                    "service": span.service,
                    "url": span.get_tag("http.url") or "",
                    "trace_id": span.trace_id,
                    "span_id": span.span_id,
                    "parent_id": span.parent_id or 0,
                }
            )
        return trace


tracer.configure(trace_processors=[Collect()])
struct_on = os.environ.get("STRUCT") == "1"
if struct_on:
    from opentelemetry import _logs, trace

    from struct_sdk import struct

    # A signed key, so Struct also polls the local API for configuration.
    struct.init(
        ingest_key="pk-v2.t_demo123.k1.ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8.UR4PW8RH4Ue0e64RgngSor8CG-iIt3nzMyB7zNk6Ol0",
        service_name="checkout",
        environment="test",
        endpoint=os.environ["STRUCT_INGEST"],
        api_url=os.environ["STRUCT_INGEST"],
    )
    otel_tracer = trace.get_tracer("app")

downstream = os.environ["DOWNSTREAM"]
log = logging.getLogger("app")
for i in range(20):
    with tracer.trace("web.request", resource=f"GET /work/{i % 4}"):
        requests.get(f"{downstream}/work", timeout=5)
        log.warning("work done")
        if struct_on and i % 4 == 0:
            # Struct's exports start inside the app's request, as a flush in a handler does.
            with otel_tracer.start_as_current_span("checkout.step"):
                pass
            runtime = struct._observation_runtime
            if runtime is not None:
                runtime.client.poll_once()  # the configuration poll, also inside the request
            trace.get_tracer_provider().force_flush()  # type: ignore[attr-defined]
            _logs.get_logger_provider().force_flush()  # type: ignore[attr-defined]
        requests.get(f"{downstream}/after", timeout=5)
if struct_on:
    struct.shutdown()
tracer.flush()
with open(os.environ["SPANS_OUT"], "w") as out:
    json.dump(spans, out)
