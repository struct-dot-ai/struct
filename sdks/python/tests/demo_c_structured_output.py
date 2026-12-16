"""C live validation (real model, in-memory capture).

Drives a real ChatAnthropic with_structured_output(include_raw=True) through the
SDK's global LangChain handler and inspects the captured spans:
  C1/C2 — RunnableParallel<raw> / RunnableAssign<parsed,parsing_error> must NOT
          become phantom invoke_agent spans.
  C3/C4 — the forced-tool extraction chat must be gen_ai.output.type=json, not a
          dangling execute_tool.

Captures in-memory (no ingester needed). Run:
  ANTHROPIC_API_KEY=.. uv run python tests/demo_c_structured_output.py
"""

from __future__ import annotations

import asyncio
import os
import sys
import threading
from typing import Sequence

import struct_sdk
from langchain_anthropic import ChatAnthropic
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import SpanExporter, SpanExportResult, SimpleSpanProcessor
from pydantic import BaseModel, Field


class _Mem(SpanExporter):
    def __init__(self) -> None:
        self.spans: list[ReadableSpan] = []
        self._l = threading.Lock()

    def export(self, spans: Sequence[ReadableSpan]) -> SpanExportResult:
        with self._l:
            self.spans.extend(spans)
        return SpanExportResult.SUCCESS

    def shutdown(self) -> None:
        pass


class AnalysisRequest(BaseModel):
    summary: str = Field(description="one-line summary")
    score: int = Field(description="0-100")


async def main() -> None:
    if not os.environ.get("ANTHROPIC_API_KEY"):
        print("Error: ANTHROPIC_API_KEY not set.", file=sys.stderr)
        sys.exit(1)
    from struct_sdk.core import ContentCaptureMode
    struct_sdk.struct.init(
        ingest_key=os.environ.get("STRUCT_INGEST_KEY", "pk-local"),
        service_name="c-structured-probe",
        endpoint=os.environ.get("STRUCT_ENDPOINT", "http://localhost:4318"),
        # Capture content so the gen_ai.choice event carries the structured
        # tool_call args — that's what the G3 frontend renders as the result.
        content_capture=ContentCaptureMode.SPAN_AND_EVENT,
    )
    mem = _Mem()
    struct_sdk.struct._tracer_provider.add_span_processor(SimpleSpanProcessor(mem))  # type: ignore[union-attr]

    llm = ChatAnthropic(model="claude-sonnet-4-5-20250929", max_tokens=256)
    structured = llm.with_structured_output(AnalysisRequest, include_raw=True)
    # Wrap in struct.agent so this renders as a viewable session in the UI (the
    # structured-output call must show as a result, NOT a dangling tool, and the
    # include_raw runnables must NOT appear as phantom invoke_agent spans).
    conv_id = "demo-c-structured-session"
    async with struct_sdk.struct.agent(name="structured-demo", session_id=conv_id):
        result = await structured.ainvoke("Analyze: revenue grew 12% last month.")
    await asyncio.sleep(4)  # flush to the ingester
    print(f"conversation_id = {conv_id}")
    print("structured result:", result)

    names = sorted(s.name for s in mem.spans)
    print("\nALL SPANS:", names)

    phantom = [
        s.name for s in mem.spans
        if s.name.startswith("invoke_agent")
        and any(k in s.name for k in ("Runnable", "Parser", "Assign", "Parallel"))
    ]
    chats = [s for s in mem.spans if s.attributes and s.attributes.get("gen_ai.operation.name") == "chat"]

    print(f"\nC1/C2  phantom invoke_agent (Runnable/Parser) spans: {phantom}  [expect: []]")
    for c in chats:
        ot = c.attributes.get("gen_ai.output.type") if c.attributes else None
        print(f"C3/C4  chat '{c.name}' gen_ai.output.type = {ot!r}  [expect: 'json']")

    ok = not phantom and any(
        (c.attributes or {}).get("gen_ai.output.type") == "json" for c in chats
    )
    print(f"\nRESULT: {'PASS' if ok else 'FAIL'}")


if __name__ == "__main__":
    asyncio.run(main())
