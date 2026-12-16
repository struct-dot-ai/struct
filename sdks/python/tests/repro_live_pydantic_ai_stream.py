"""Live serving-model verification of the pydantic-ai integration.

Manual script (not collected by pytest). Usage, from sdks/python:

    uv run --with uvicorn python tests/repro_live_pydantic_ai_stream.py
    uv run --with uvicorn --with ddtrace ddtrace-run python tests/repro_live_pydantic_ai_stream.py   # ddtrace lane

A real uvicorn server serves a Starlette ``StreamingResponse`` that runs a pydantic-ai
agent with ``run_stream`` inside ``struct.agent()``. The model is pydantic-ai's
``OpenAIResponsesModel`` on an Azure-hosted ``AsyncOpenAI`` client whose transport is a
simulated provider streaming the Responses API slowly, so the Struct OpenAI patch is
installed and must be suppressed. A real HTTP client reads three chunks and disconnects
while the provider is still streaming.

Spans leave through the SDK's real BatchSpanProcessor + OTLP/HTTP exporter to a local
capture server that decodes the protobuf. Every check prints PASS/FAIL; the process exits
non-zero on any FAIL.
"""

from __future__ import annotations

import asyncio
import http.server
import json
import logging
import socket
import sys
import threading
import time
from typing import Any, AsyncIterator

import httpx
import openai
import uvicorn
from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import ExportTraceServiceRequest
from pydantic_ai import Agent
from starlette.applications import Starlette
from starlette.responses import StreamingResponse
from starlette.routing import Route

from struct_sdk import struct
from struct_sdk.core import ContentCaptureMode, is_genai_suppressed

RECEIVED: list[dict[str, Any]] = []
FAILS: list[str] = []
LOUD: list[str] = []
STATE: dict[str, Any] = {"finished": False, "suppressed_after": None, "provider_calls": 0, "provider_done": False}


def check(name: str, ok: bool, detail: str = "") -> None:
    print(f"{'PASS' if ok else 'FAIL'}  {name}{('  ' + detail) if detail else ''}")
    if not ok:
        FAILS.append(name)


def _value(v: Any) -> Any:
    kind = v.WhichOneof("value")
    return getattr(v, kind) if kind else None


class _Capture(http.server.BaseHTTPRequestHandler):
    def do_POST(self) -> None:  # noqa: N802
        body = self.rfile.read(int(self.headers["Content-Length"]))
        if self.path == "/v1/traces":
            req = ExportTraceServiceRequest()
            req.ParseFromString(body)
            for rs in req.resource_spans:
                for ss in rs.scope_spans:
                    for s in ss.spans:
                        RECEIVED.append({
                            "name": s.name, "scope": ss.scope.name, "span_id": s.span_id.hex(),
                            "attrs": {a.key: _value(a.value) for a in s.attributes},
                        })
        self.send_response(200)
        self.end_headers()

    def log_message(self, *args: Any) -> None:
        pass


class _Loud(logging.Handler):
    def emit(self, record: logging.LogRecord) -> None:
        if record.levelno >= logging.WARNING or "detach" in record.getMessage().lower():
            LOUD.append(f"{record.name}: {record.getMessage()}")


def _free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _response(output: list[dict[str, Any]], status: str) -> dict[str, Any]:
    return {
        "id": "resp_s", "object": "response", "created_at": 0, "status": status, "model": "gpt-5.5",
        "output": output, "parallel_tool_calls": True, "tool_choice": "auto", "tools": [],
        "usage": {"input_tokens": 100, "output_tokens": 10, "total_tokens": 110,
                  "input_tokens_details": {"cached_tokens": 0}, "output_tokens_details": {"reasoning_tokens": 0}},
    }


async def _slow_sse() -> AsyncIterator[bytes]:
    """The Responses API stream, one word every 50 ms, far longer than the client reads."""
    item = {"type": "message", "id": "msg_s", "status": "in_progress", "role": "assistant", "content": []}
    head = [
        {"type": "response.created", "response": _response([], "in_progress")},
        {"type": "response.output_item.added", "output_index": 0, "item": item},
        {"type": "response.content_part.added", "item_id": "msg_s", "output_index": 0, "content_index": 0,
         "part": {"type": "output_text", "text": "", "annotations": []}},
    ]
    seq = 0
    try:
        for event in head:
            yield f"event: {event['type']}\ndata: {json.dumps({**event, 'sequence_number': seq})}\n\n".encode()
            seq += 1
        for i in range(400):
            await asyncio.sleep(0.05)
            event = {"type": "response.output_text.delta", "item_id": "msg_s", "output_index": 0,
                     "content_index": 0, "delta": f"word{i} ", "logprobs": []}
            yield f"event: {event['type']}\ndata: {json.dumps({**event, 'sequence_number': seq})}\n\n".encode()
            seq += 1
        STATE["provider_done"] = True
    finally:
        pass


async def _provider(request: httpx.Request) -> httpx.Response:
    STATE["provider_calls"] += 1
    return httpx.Response(200, headers={"content-type": "text/event-stream"}, content=_slow_sse())


def _agent() -> Agent:
    from pydantic_ai.models.openai import OpenAIResponsesModel
    from pydantic_ai.providers.openai import OpenAIProvider

    client = openai.AsyncOpenAI(
        api_key="sk-test-not-real", base_url="https://struct-live.openai.azure.com/openai/v1/", max_retries=0,
        http_client=httpx.AsyncClient(transport=httpx.MockTransport(_provider)),
    )
    return Agent(OpenAIResponsesModel("gpt-5.5", provider=OpenAIProvider(openai_client=client)), name="talker")


AGENT: Agent | None = None


async def chat(request: Any) -> StreamingResponse:
    async def events() -> AsyncIterator[str]:
        try:
            async with struct.agent(name="support", session_id="live-sse-1"):
                assert AGENT is not None
                async with AGENT.run_stream("Tell me a long story") as result:
                    async for text in result.stream_text(delta=True):
                        yield f"data: {text}\n\n"
            STATE["finished"] = True
        finally:
            STATE["suppressed_after"] = is_genai_suppressed()

    return StreamingResponse(events(), media_type="text/event-stream")


def main() -> int:
    global AGENT
    capture_port = _free_port()
    capture = http.server.ThreadingHTTPServer(("127.0.0.1", capture_port), _Capture)
    threading.Thread(target=capture.serve_forever, daemon=True).start()
    logging.getLogger().addHandler(_Loud())
    logging.getLogger().setLevel(logging.DEBUG)

    struct.init(ingest_key="pk-live-check", service_name="pydantic-ai-live", environment="development",
                endpoint=f"http://127.0.0.1:{capture_port}", content_capture=ContentCaptureMode.EVENT_ONLY)
    AGENT = _agent()

    app_port = _free_port()
    server = uvicorn.Server(uvicorn.Config(Starlette(routes=[Route("/chat", chat)]), host="127.0.0.1",
                                           port=app_port, log_level="warning", lifespan="off"))
    threading.Thread(target=server.run, daemon=True).start()
    deadline = time.monotonic() + 15
    while not server.started:
        if time.monotonic() > deadline:
            check("uvicorn started", False)
            return 1
        time.sleep(0.05)

    chunks = 0
    with httpx.Client(timeout=10) as client, client.stream("GET", f"http://127.0.0.1:{app_port}/chat") as response:
        for line in response.iter_lines():
            if line.startswith("data: "):
                chunks += 1
                if chunks >= 3:
                    break  # leaving the with block closes the connection mid-stream
    time.sleep(1.0)  # let the server notice the disconnect and tear down
    struct._tracer_provider.force_flush()  # type: ignore[union-attr]
    time.sleep(0.5)
    server.should_exit = True

    names = [r["name"] for r in RECEIVED]
    ids = [r["span_id"] for r in RECEIVED]
    chats = [r for r in RECEIVED if r["name"].startswith("chat")]
    check("client disconnected mid-stream", chunks == 3 and not STATE["provider_done"] and not STATE["finished"],
          f"chunks={chunks} provider_done={STATE['provider_done']} finished={STATE['finished']}")
    check("spans received by the local ingester", {"invoke_agent support", "invoke_agent talker"} <= set(names), str(names))
    check("one chat span, owned by pydantic-ai (OpenAI patch suppressed)",
          len(chats) == 1 and chats[0]["scope"] == "pydantic-ai", str([(c["name"], c["scope"]) for c in chats]))
    check("chat span names the Azure platform",
          bool(chats) and chats[0]["attrs"].get("gen_ai.provider.name") == "azure.ai.openai",
          str(chats[0]["attrs"].get("gen_ai.provider.name") if chats else None))
    check("every span exported exactly once", len(ids) == len(set(ids)), f"{len(ids)} spans")
    check("session stamped on pydantic-ai spans",
          all(r["attrs"].get("gen_ai.conversation.id") == "live-sse-1" for r in RECEIVED if r["scope"] == "pydantic-ai"))
    check("suppression cleared after the stream", STATE["suppressed_after"] is False, str(STATE["suppressed_after"]))
    detach = [line for line in LOUD if "detach" in line.lower() or line.startswith("struct_sdk")]
    check("no detach errors or struct_sdk warnings", not detach, str(detach[:3]))
    print("ddtrace loaded:", "ddtrace" in sys.modules)
    return 1 if FAILS else 0


if __name__ == "__main__":
    sys.exit(main())
