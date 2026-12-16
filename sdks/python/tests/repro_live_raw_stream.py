"""Live verification of struct-sdk raw Anthropic streams and agent metadata.

Manual, real-API script (not collected by pytest). Usage, from sdks/python:

    ANTHROPIC_API_KEY=... uv run python tests/repro_live_raw_stream.py
    ANTHROPIC_API_KEY=... uv run ddtrace-run python tests/repro_live_raw_stream.py   # ddtrace lane
    AWS_PROFILE=... VERIFY_BEDROCK=1 VERIFY_MODEL=us.anthropic.claude-opus-5-5 uv run python tests/repro_live_raw_stream.py

Cases: A sync stream, B async + prompt cache, C streamed tool_use, D early close,
E messages.stream()/non-streaming regression, F no metadata outside an agent,
G pydantic-ai AnthropicModel (when installed), H connection dropped mid-stream,
I SSE keepalive pump + client disconnect, J Starlette StreamingResponse + real HTTP
client disconnect (needs starlette + uvicorn), K deferred close via ExitStack.

Spans leave through the SDK's real BatchSpanProcessor + OTLP/HTTP exporter to a local
capture server that decodes the protobuf, so the checks see exactly what ingest would.
Every check prints PASS/FAIL; the process exits non-zero on any FAIL.
"""

from __future__ import annotations

import asyncio
import contextlib
import gc
import http.server
import json
import os
import sys
import threading
import time
from typing import Any

import anthropic
from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import ExportTraceServiceRequest

from struct_sdk import struct
from struct_sdk.core import ContentCaptureMode

MODEL = os.environ.get("VERIFY_MODEL", "claude-haiku-4-5")
BEDROCK = os.environ.get("VERIFY_BEDROCK") == "1"
PROVIDER = "aws.bedrock" if BEDROCK else "anthropic"
RECEIVED: list[dict[str, Any]] = []
FAILS: list[str] = []


def _value(v: Any) -> Any:
    kind = v.WhichOneof("value")
    if kind == "array_value":
        return [_value(x) for x in v.array_value.values]
    return getattr(v, kind) if kind else None


class _Capture(http.server.BaseHTTPRequestHandler):
    def do_POST(self) -> None:  # noqa: N802
        body = self.rfile.read(int(self.headers["Content-Length"]))
        if self.path == "/v1/traces":
            req = ExportTraceServiceRequest()
            req.ParseFromString(body)
            for rs in req.resource_spans:
                for ss in rs.scope_spans:
                    for sp in ss.spans:
                        RECEIVED.append({
                            "name": sp.name, "trace": sp.trace_id.hex(), "span": sp.span_id.hex(),
                            "parent": sp.parent_span_id.hex(), "status": sp.status.code,
                            "start": sp.start_time_unix_nano, "end": sp.end_time_unix_nano,
                            "attrs": {a.key: _value(a.value) for a in sp.attributes},
                        })
        self.send_response(200)
        self.send_header("Content-Type", "application/x-protobuf")
        self.end_headers()

    def log_message(self, *args: Any) -> None:
        pass


def check(label: str, ok: bool, detail: Any = "") -> None:
    print(f"{'PASS' if ok else 'FAIL'}  {label}  {detail}")
    if not ok:
        FAILS.append(label)


def flush() -> None:
    struct._tracer_provider.force_flush()  # type: ignore[union-attr]


def chats(marker: str) -> list[dict[str, Any]]:
    flush()
    return [s for s in RECEIVED if s["name"].startswith("chat ") and s["attrs"].get("struct.metadata.case") == marker]


def usage_from_events(events: list[Any]) -> tuple[int, int, str | None]:
    """What the caller itself saw on the wire: inclusive input, output, message id."""
    inp = out = 0
    msg_id = None
    for e in events:
        if e.type == "message_start":
            u = e.message.usage
            inp = (u.input_tokens or 0) + (getattr(u, "cache_read_input_tokens", 0) or 0) + (getattr(u, "cache_creation_input_tokens", 0) or 0)
            msg_id = e.message.id
        elif e.type == "message_delta":
            out = e.usage.output_tokens
    return inp, out, msg_id


LONG_SYSTEM = "You are a terse assistant. " + " ".join(f"Rule {i}: answer briefly and never elaborate." for i in range(700))
TOOLS = [{"name": "lookup", "description": "Look up a metric", "input_schema": {
    "type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]}}]


def main() -> None:
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Capture)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    struct.init(ingest_key="pk-local-verify", service_name="sdk-live-verify",
                endpoint=f"http://127.0.0.1:{server.server_port}",
                content_capture=ContentCaptureMode.SPAN_AND_EVENT)
    ddtrace_on = "ddtrace" in sys.modules
    print(f"anthropic {anthropic.__version__}; capture on :{server.server_port}; ddtrace loaded={ddtrace_on}")
    if BEDROCK:
        client: Any = anthropic.AnthropicBedrock(aws_region="us-east-2", max_retries=2)
        aclient: Any = anthropic.AsyncAnthropicBedrock(aws_region="us-east-2", max_retries=2)
    else:
        client = anthropic.Anthropic(max_retries=2)
        aclient = anthropic.AsyncAnthropic(max_retries=2)
    print(f"model {MODEL}; bedrock={BEDROCK}")
    msgs = [{"role": "user", "content": "Say hello in three words."}]

    # A. sync raw stream, consumed to the end, inside an agent with metadata.
    with struct.agent(name="verify-a", metadata={"case": "A", "tenant_id": "t_demo123"}):
        stream = client.messages.create(model=MODEL, max_tokens=32000, messages=msgs, stream=True)
        # Under ddtrace-run the host gets ddtrace's own TracedStream proxy, with or without Struct.
        expected_type = (anthropic.Stream, type(stream)) if ddtrace_on and type(stream).__name__ == "TracedStream" else (anthropic.Stream,)
        check("A stream is the provider's own type (or ddtrace's proxy)", isinstance(stream, expected_type), type(stream).__name__)
        check("A span still open before consumption", chats("A") == [])
        events = list(stream)
    inp, out, msg_id = usage_from_events(events)
    [a] = chats("A") or [{}]
    at = a.get("attrs", {})
    check("A usage.input == wire", at.get("gen_ai.usage.input_tokens") == inp, (at.get("gen_ai.usage.input_tokens"), inp))
    check("A usage.output == wire", at.get("gen_ai.usage.output_tokens") == out, (at.get("gen_ai.usage.output_tokens"), out))
    check("A response.id == wire", at.get("gen_ai.response.id") == msg_id, msg_id)
    check("A finish_reasons", at.get("gen_ai.response.finish_reasons") == ["end_turn"], at.get("gen_ai.response.finish_reasons"))
    check("A output.messages has the text", "hello" in json.dumps(at.get("gen_ai.output.messages", "")).lower())
    check("A tenant metadata on chat span", at.get("struct.metadata.tenant_id") == "t_demo123")
    check("A span duration covers the stream", a.get("end", 0) > a.get("start", 0))
    check("A provider name", at.get("gen_ai.provider.name") == PROVIDER, at.get("gen_ai.provider.name"))

    # B. async raw stream with prompt caching: inclusive input total and cache sub-counts.
    async def cached(n: int) -> list[Any]:
        stream = await aclient.messages.create(
            model=MODEL, max_tokens=32000, stream=True, messages=msgs,
            system=[{"type": "text", "text": LONG_SYSTEM, "cache_control": {"type": "ephemeral"}}])
        return [e async for e in stream]

    async def run_b() -> list[list[Any]]:
        async with struct.agent(name="verify-b", metadata={"case": "B"}):
            return [await cached(1), await cached(2)]

    runs = asyncio.run(run_b())
    spans_b = sorted(chats("B"), key=lambda s: s["start"])
    check("B two spans", len(spans_b) == 2, len(spans_b))
    for i, (sp, evs) in enumerate(zip(spans_b, runs)):
        w_in, w_out, w_id = usage_from_events(evs)
        st = sp["attrs"]
        check(f"B{i+1} usage.input == wire (inclusive)", st.get("gen_ai.usage.input_tokens") == w_in, (st.get("gen_ai.usage.input_tokens"), w_in))
        check(f"B{i+1} usage.output == wire", st.get("gen_ai.usage.output_tokens") == w_out)
        check(f"B{i+1} response.id == wire", st.get("gen_ai.response.id") == w_id)
    cache_attrs = [(s["attrs"].get("gen_ai.usage.cache_creation.input_tokens"), s["attrs"].get("gen_ai.usage.cache_read.input_tokens")) for s in spans_b]
    check("B cache write or read recorded", any(c or r for c, r in cache_attrs), cache_attrs)
    check("B second call reads the cache", bool(cache_attrs[-1][1]), cache_attrs)

    # C. streamed tool_use: arguments assembled, tool span linked by call id, metadata on both.
    with struct.agent(name="verify-c", metadata={"case": "C"}):
        evs = list(client.messages.create(
            model=MODEL, max_tokens=1024, stream=True, tools=TOOLS, tool_choice={"type": "auto"} if "opus-5" in MODEL else {"type": "tool", "name": "lookup"},
            messages=[{"role": "user", "content": "Call the lookup tool with q=cpu. Do not answer in text."}]))
        tool_id = next(e.content_block.id for e in evs if e.type == "content_block_start" and e.content_block.type == "tool_use")
        with struct.tool(name="lookup"):
            pass
    [c] = chats("C") or [{}]
    out_msgs = json.loads(c.get("attrs", {}).get("gen_ai.output.messages", "[]"))
    parts = out_msgs[0]["parts"] if out_msgs else []
    check("C tool_call part with parsed arguments", any(p.get("type") == "tool_call" and p.get("id") == tool_id and isinstance(p.get("arguments"), dict) for p in parts), parts)
    tool_spans = [s for s in RECEIVED if s["name"] == "execute_tool lookup"]
    check("C execute_tool linked to the streamed tool_use id", bool(tool_spans) and tool_spans[0]["attrs"].get("gen_ai.tool.call.id") == tool_id)
    check("C metadata on the tool span", bool(tool_spans) and tool_spans[0]["attrs"].get("struct.metadata.case") == "C")

    # D. early break then close: ends once, OK, with message_start usage.
    with struct.agent(name="verify-d", metadata={"case": "D"}):
        stream = client.messages.create(model=MODEL, max_tokens=32000, messages=msgs, stream=True)
        for e in stream:
            if e.type == "content_block_start":
                break
        stream.close()
    spans_d = chats("D")
    check("D exactly one span after early close", len(spans_d) == 1, len(spans_d))
    check("D status OK (1)", bool(spans_d) and spans_d[0]["status"] == 1)
    check("D input usage recorded", bool(spans_d) and spans_d[0]["attrs"].get("gen_ai.usage.input_tokens", 0) > 0)

    # K. deferred cleanup: an ExitStack keeps stream.close, the host drops the stream,
    # then the stack closes it. The response is closed once and the span ends once.
    with struct.agent(name="verify-k", metadata={"case": "K"}):
        stream = client.messages.create(model=MODEL, max_tokens=32000, messages=msgs, stream=True)
        response = stream.response
        stack = contextlib.ExitStack()
        stack.callback(stream.close)
        del stream
        gc.collect()
        open_before = not response.is_closed
        stack.close()
    spans_k = chats("K")
    check("K response still open before the deferred close", open_before)
    check("K the deferred close closed the response", response.is_closed)
    check("K exactly one span", len(spans_k) == 1, len(spans_k))

    # E. regression: messages.stream() helper and non-streaming create still carry usage.
    with struct.agent(name="verify-e", metadata={"case": "E"}):
        with client.messages.stream(model=MODEL, max_tokens=256, messages=msgs) as s:
            helper = s.get_final_message()
        plain = client.messages.create(model=MODEL, max_tokens=256, messages=msgs)
    spans_e = {s["attrs"].get("gen_ai.response.id"): s for s in chats("E")}
    check("E messages.stream() span carries usage", spans_e.get(helper.id, {}).get("attrs", {}).get("gen_ai.usage.output_tokens") == helper.usage.output_tokens)
    check("E non-streaming span carries usage", spans_e.get(plain.id, {}).get("attrs", {}).get("gen_ai.usage.output_tokens") == plain.usage.output_tokens)

    # F. outside any agent: no metadata leaks.
    list(client.messages.create(model=MODEL, max_tokens=64, messages=msgs, stream=True))
    flush()
    last = [s for s in RECEIVED if s["name"].startswith("chat ")][-1]
    check("F no struct.metadata outside an agent", not any(k.startswith("struct.metadata.") for k in last["attrs"]), last["attrs"].keys())

    # H. the connection drops mid-stream: ERROR span, the host's error unchanged.
    with struct.agent(name="verify-h", metadata={"case": "H"}):
        stream = client.messages.create(model=MODEL, max_tokens=32000, stream=True,
                                        messages=[{"role": "user", "content": "Count from 1 to 200."}])
        raised = None
        try:
            for e in stream:
                if e.type == "content_block_delta":
                    stream.response.close()  # drop the connection under the SDK
        except Exception as err:  # noqa: BLE001
            raised = err
    spans_h = chats("H")
    check("H the host sees the transport error", raised is not None, type(raised).__name__)
    check("H exactly one span, ERROR", len(spans_h) == 1 and spans_h[0]["status"] == 2, [(s["status"], s["attrs"].get("error.type")) for s in spans_h])
    check("H error.type matches the host's error", bool(spans_h) and spans_h[0]["attrs"].get("error.type") == type(raised).__name__)

    # I. serving model: SSE keepalive pump (one task per chunk), client disconnects mid-stream.
    async def run_i() -> None:
        async with struct.agent(name="verify-i", metadata={"case": "I"}):
            stream = await aclient.messages.create(model=MODEL, max_tokens=32000, stream=True,
                                                   messages=[{"role": "user", "content": "Count from 1 to 300."}])
            got_text = asyncio.Event()

            async def pump() -> None:
                try:
                    while True:
                        e = await asyncio.create_task(stream.__anext__())
                        if e.type == "content_block_delta":
                            got_text.set()
                finally:
                    await stream.close()

            task = asyncio.create_task(pump())
            await got_text.wait()
            task.cancel()  # client disconnect
            try:
                await task
            except asyncio.CancelledError:
                pass

    import logging
    detach_errors: list[str] = []

    class _Grab(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            if "detach" in record.getMessage().lower():
                detach_errors.append(record.getMessage())

    logging.getLogger("opentelemetry.context").addHandler(_Grab())
    asyncio.run(run_i())
    spans_i = chats("I")
    check("I exactly one span after disconnect", len(spans_i) == 1, [(s["status"], s["attrs"].get("error.type")) for s in spans_i])
    check("I no 'Failed to detach context'", not detach_errors, detach_errors)
    check("I input usage recorded before the disconnect", bool(spans_i) and spans_i[0]["attrs"].get("gen_ai.usage.input_tokens", 0) > 0)

    # J. serving model, for real: a Starlette StreamingResponse SSE endpoint relays a raw
    #    Anthropic stream; an HTTP client disconnects mid-stream while a provider pull is
    #    pending. Starlette cancels the response, and the span must end exactly once.
    try:
        import httpx
        import uvicorn
        from starlette.applications import Starlette
        from starlette.responses import StreamingResponse
        from starlette.routing import Route
    except ImportError:
        print("SKIP  J starlette/uvicorn not installed in this venv")
    else:
        detach_errors.clear()

        async def sse(request: Any) -> StreamingResponse:
            async def events() -> Any:
                async with struct.agent(name="verify-j", metadata={"case": "J"}):
                    stream = await aclient.messages.create(
                        model=MODEL, max_tokens=32000, stream=True,
                        messages=[{"role": "user", "content": "Count from 1 to 2000, one number per line."}])
                    async with stream:
                        async for e in stream:
                            yield f"data: {e.type}\n\n"
            return StreamingResponse(events(), media_type="text/event-stream")

        config = uvicorn.Config(Starlette(routes=[Route("/sse", sse)]), host="127.0.0.1", port=0,
                                log_level="warning", lifespan="off")
        web = uvicorn.Server(config)
        web_thread = threading.Thread(target=web.run, daemon=True)
        web_thread.start()
        while not web.started:
            time.sleep(0.05)
        port = web.servers[0].sockets[0].getsockname()[1]
        received = 0
        with httpx.Client(timeout=30) as web_client:
            with web_client.stream("GET", f"http://127.0.0.1:{port}/sse") as response:
                for line in response.iter_lines():
                    if line.startswith("data: content_block_delta"):
                        received += 1
                        if received == 3:
                            break  # client disconnects mid-stream
        deadline = time.time() + 15
        while time.time() < deadline and not chats("J"):
            time.sleep(0.2)
        time.sleep(1.0)  # let any (wrong) second end land
        web.should_exit = True
        web_thread.join(timeout=10)
        spans_j = chats("J")
        check("J client disconnected mid-stream", received == 3, received)
        check("J exactly one span after the ASGI disconnect", len(spans_j) == 1,
              [(s["status"], s["attrs"].get("error.type")) for s in spans_j])
        check("J input usage recorded before the disconnect",
              bool(spans_j) and spans_j[0]["attrs"].get("gen_ai.usage.input_tokens", 0) > 0)
        check("J no 'Failed to detach context'", not detach_errors, detach_errors)
        agent_j = [s for s in RECEIVED if s["name"] == "invoke_agent verify-j"]
        check("J the agent span ended too", len(agent_j) == 1, len(agent_j))

    # G. the server's real path: pydantic-ai AnthropicModel at the thinking budget.
    try:
        from pydantic_ai import Agent
        from pydantic_ai.models.anthropic import AnthropicModel
        from pydantic_ai.providers.anthropic import AnthropicProvider
    except ImportError:
        print("SKIP  G pydantic-ai not installed in this venv")
    else:
        async def run_g() -> Any:
            async with struct.agent(name="verify-g", metadata={"case": "G", "tenant_id": "t_demo123", "run_kind": "fork"}):
                model = AnthropicModel(MODEL, provider=AnthropicProvider(anthropic_client=aclient), settings={"max_tokens": 32000})
                return await Agent(model).run("Reply with one word: ok")

        result = asyncio.run(run_g())
        spans_g = chats("G")
        ok_spans = [s for s in spans_g if s["status"] != 2]
        check("G one successful chat span", len(ok_spans) == 1, [(s["status"], s["attrs"].get("error.type")) for s in spans_g])
        g = ok_spans[0]["attrs"] if ok_spans else {}
        check("G usage.input == pydantic-ai RunUsage", g.get("gen_ai.usage.input_tokens") == result.usage.input_tokens, (g.get("gen_ai.usage.input_tokens"), result.usage.input_tokens))
        check("G usage.output == pydantic-ai RunUsage", g.get("gen_ai.usage.output_tokens") == result.usage.output_tokens)
        check("G response.id == pydantic-ai provider_response_id", g.get("gen_ai.response.id") == result.all_messages()[-1].provider_response_id)
        check("G tenant + run_kind metadata on chat", (g.get("struct.metadata.tenant_id"), g.get("struct.metadata.run_kind")) == ("t_demo123", "fork"))

    print(f"\n{len(RECEIVED)} spans exported over OTLP/HTTP; {len(FAILS)} failures: {FAILS}")
    sys.stdout.flush()
    os._exit(1 if FAILS else 0)


main()
