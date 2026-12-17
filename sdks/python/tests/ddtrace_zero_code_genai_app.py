"""The app for `test_ddtrace_zero_code_start.py`'s GenAI case, run under
`opentelemetry-instrument ddtrace-run` with Struct's distro: it imports openai after ddtrace's
bootstrap and makes one chat call to a loopback stand-in inside an app span. What Struct recorded
and patched is written to OUT as JSON."""

from __future__ import annotations

import json
import os

import openai
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter

from struct_sdk import struct
from struct_sdk.core import _patched_integrations

assert struct._initialized and struct._tracer_provider is not None
exporter = InMemorySpanExporter()
struct._tracer_provider.add_span_processor(SimpleSpanProcessor(exporter))

client = openai.OpenAI(base_url=os.environ["OPENAI_BASE_URL"], api_key="sk-test", max_retries=0)
with struct._tracer_provider.get_tracer("app").start_as_current_span("app.work"):
    reply = client.chat.completions.create(
        model="gpt-4o-mini", messages=[{"role": "user", "content": "synthetic ping"}]
    )

finished = exporter.get_finished_spans()
names = {span.context.span_id: span.name for span in finished}
spans = [
    {
        "name": span.name,
        "parent": names.get(span.parent.span_id) if span.parent else None,
        "attributes": dict(span.attributes or {}),
    }
    for span in finished
    if span.name != "app.work"
]
result = {
    "reply": reply.choices[0].message.content,
    "patched": "openai" in _patched_integrations,
    "wrapped": bool(getattr(openai.resources.chat.completions.Completions.create, "__struct_wrapped__", False)),
    "spans": spans,
}
struct.shutdown()
with open(os.environ["OUT"], "w") as out:
    json.dump(result, out, default=str)
