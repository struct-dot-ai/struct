"""Cross-language parity harness -- Vercel AI SDK topology, Python side.

The Python reference for ``topology-vercel-ai.ts``: the same agent turn through
Struct's OpenAI Responses patch and ``struct.tool()`` inside ``struct.agent()``
(Python has no Vercel AI SDK). Both sides must produce Struct's shape::

  invoke_agent "omni" (session S)
    -> chat model "m"                returns a read_file call (toolu_1)
    -> execute_tool read_file (toolu_1)
    -> chat model "m"                final answer

Compared on the contract attribute keys only (``CONTRACT_ATTR_KEYS``, the same
list as normalize.ts).
"""

from __future__ import annotations

import json
import sys
from pathlib import Path
from typing import Any

import httpx
import openai
from opentelemetry.sdk.trace.export import SimpleSpanProcessor

import struct_sdk
import struct_sdk.openai as struct_openai

sys.path.insert(0, str(Path(__file__).parent))
from topology import _Mem, _normalize_spans  # noqa: E402

SESSION = "S"
MODEL = "m"
TOOLU_1 = "toolu_1"

CONTRACT_ATTR_KEYS = {
    "gen_ai.operation.name",
    "gen_ai.agent.name",
    "gen_ai.conversation.id",
    "gen_ai.provider.name",
    "gen_ai.request.model",
    "gen_ai.response.model",
    "gen_ai.response.id",
    "gen_ai.response.finish_reasons",
    "gen_ai.usage.input_tokens",
    "gen_ai.usage.output_tokens",
    "gen_ai.tool.name",
    "gen_ai.tool.call.id",
}


def _response(n: int, output: list[dict[str, Any]], input_tokens: int, output_tokens: int) -> dict[str, Any]:
    return {
        "id": f"resp_{n}",
        "object": "response",
        "created_at": 0,
        "status": "completed",
        "model": MODEL,
        "output": output,
        "usage": {"input_tokens": input_tokens, "output_tokens": output_tokens, "total_tokens": input_tokens + output_tokens},
        "parallel_tool_calls": True,
        "tool_choice": "auto",
        "tools": [],
    }


def main() -> None:
    struct_sdk.struct.init(
        ingest_key="pk-test",
        service_name="parity-harness",
        endpoint="http://localhost:4318",
        auto_instrument=False,
        content_capture=struct_sdk.ContentCaptureMode.EVENT_ONLY,
    )
    mem = _Mem()
    assert struct_sdk.struct._tracer_provider is not None
    struct_sdk.struct._tracer_provider.add_span_processor(SimpleSpanProcessor(mem))
    struct_openai.patch(struct_sdk.struct)

    calls = {"n": 0}

    def respond(request: httpx.Request) -> httpx.Response:
        calls["n"] += 1
        if calls["n"] == 1:
            call = {"type": "function_call", "id": "fc_1", "call_id": TOOLU_1, "name": "read_file", "arguments": json.dumps({"path": "a.txt"}), "status": "completed"}
            return httpx.Response(200, json=_response(1, [call], 10, 5))
        message = {"type": "message", "id": "msg_2", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": "Done.", "annotations": []}]}
        return httpx.Response(200, json=_response(2, [message], 12, 4))

    client = openai.OpenAI(api_key="sk-test-not-real", max_retries=0, http_client=httpx.Client(transport=httpx.MockTransport(respond)))
    with struct_sdk.struct.agent(name="omni", session_id=SESSION):
        client.responses.create(model=MODEL, input="please read a file")
        with struct_sdk.struct.tool(name="read_file"):
            pass
        client.responses.create(model=MODEL, input="please read a file")

    records = _normalize_spans(mem.spans)
    for record in records:
        record["attr_keys"] = [k for k in record["attr_keys"] if k in CONTRACT_ATTR_KEYS]
    print(json.dumps(records, indent=2))


if __name__ == "__main__":
    main()
