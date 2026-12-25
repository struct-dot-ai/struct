"""MCP client instrumentation — conformance, propagation, ownership, lifecycle
and fault-isolation tests.

Every test talks to a REAL in-process MCP server through a real
``mcp.client.session.ClientSession`` (memory streams on mcp 1.x, the in-process
``Client`` on 2.x), so the span and the ``params._meta`` a server receives are
exactly what a customer's client produces.
"""

from __future__ import annotations

import asyncio
import contextlib
import contextvars
import json
import logging
import sys
import threading
from pathlib import Path
from importlib.metadata import version
from typing import Any, AsyncIterator, Sequence

import anyio
import pytest
from opentelemetry import trace as otel_trace
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExporter, SpanExportResult
from opentelemetry.trace import SpanKind, StatusCode

import struct_sdk.mcp as struct_mcp
from struct_sdk.core import (
    ContentCaptureMode,
    StructSDK,
    _patched_integrations,
    _pending_tool_calls,
    _tool_error_status_message,
)
from tests.asgi_disconnect import stream_until_disconnect
from tests.fault_injection import ThrowingSpan, make_throwing_tracer

MCP_MAJOR, MCP_MINOR = (int(part) for part in version("mcp").split(".")[:2])

if MCP_MAJOR >= 2:
    from mcp.server import MCPServer as _Server
    from mcp.server.mcpserver import Context
    from mcp.shared.exceptions import MCPError

    def _protocol_error(code: int, message: str) -> Exception:
        return MCPError(code, message)
else:
    from mcp.server.fastmcp import Context, FastMCP as _Server
    from mcp.shared.exceptions import McpError
    from mcp.types import ErrorData

    def _protocol_error(code: int, message: str) -> Exception:
        return McpError(ErrorData(code=code, message=message))


ALL_MODES = [
    ContentCaptureMode.NONE,
    ContentCaptureMode.EVENT_ONLY,
    ContentCaptureMode.SPAN_ONLY,
    ContentCaptureMode.SPAN_AND_EVENT,
]


class _InMemorySpanExporter(SpanExporter):
    def __init__(self) -> None:
        self._spans: list[ReadableSpan] = []
        self._lock = threading.Lock()

    def export(self, spans: Sequence[ReadableSpan]) -> SpanExportResult:
        with self._lock:
            self._spans.extend(spans)
        return SpanExportResult.SUCCESS

    def get_finished_spans(self) -> list[ReadableSpan]:
        with self._lock:
            return list(self._spans)

    def shutdown(self) -> None:
        pass


# ---------------------------------------------------------------------------
# A real MCP server
# ---------------------------------------------------------------------------


class _Weather:
    def __init__(self) -> None:
        self.meta: list[Any] = []
        self.request_ids: dict[str, str] = {}
        self.release = asyncio.Event()
        self.entered = asyncio.Event()
        server = _Server("weather")

        @server.tool()
        def get_weather(city: str, ctx: Context) -> str:
            """Return the weather for a city."""
            meta = ctx.request_context.meta
            self.meta.append(meta if isinstance(meta, dict) else (meta.model_dump() if meta else None))
            self.request_ids[city] = str(ctx.request_context.request_id)
            return f"rainy in {city}"

        @server.tool()
        def note(city: str, ctx: Context) -> str:
            """Answer the same for every city."""
            self.request_ids[city] = str(ctx.request_context.request_id)
            return "noted"

        @server.tool()
        def lookup(city: str) -> str:
            """Fail to look a city up."""
            raise ValueError(f"no such city: {city}")

        @server.tool()
        async def slow(city: str) -> str:
            """Wait until released."""
            self.entered.set()
            await self.release.wait()
            return "done"

        self.server = server

    @contextlib.asynccontextmanager
    async def session(self, **client_options: Any) -> AsyncIterator[Any]:
        if MCP_MAJOR >= 2:
            from mcp.client.client import Client

            async with Client(self.server, **client_options) as client:
                yield client.session
        else:
            from mcp.shared.memory import create_connected_server_and_client_session

            async with create_connected_server_and_client_session(self.server._mcp_server) as s:
                yield s


@pytest.fixture()
def weather() -> _Weather:
    return _Weather()


# ---------------------------------------------------------------------------
# SDK fixtures
# ---------------------------------------------------------------------------


@pytest.fixture()
def span_exporter() -> _InMemorySpanExporter:
    return _InMemorySpanExporter()


@pytest.fixture(autouse=True)
def _restore_mcp() -> Any:
    yield
    struct_mcp.unpatch()
    _patched_integrations.clear()


def _make_sdk(
    exporter: _InMemorySpanExporter, mode: ContentCaptureMode, auto_instrument: bool = False
) -> StructSDK:
    struct_mcp.unpatch()
    _patched_integrations.clear()
    sdk = StructSDK()
    sdk.init(
        ingest_key="pk-test-key",
        service_name="test-agent",
        endpoint="http://localhost:4318",
        content_capture=mode,
        auto_instrument=auto_instrument,
    )
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(exporter))  # type: ignore[union-attr]
    return sdk


@pytest.fixture()
def make_sdk(span_exporter: _InMemorySpanExporter) -> Any:
    return lambda mode=ContentCaptureMode.NONE, **kw: _make_sdk(span_exporter, mode, **kw)


def _tool_spans(exporter: _InMemorySpanExporter) -> list[ReadableSpan]:
    return [
        s
        for s in exporter.get_finished_spans()
        if (s.attributes or {}).get("gen_ai.operation.name") == "execute_tool"
    ]


def _one(exporter: _InMemorySpanExporter, name: str) -> ReadableSpan:
    spans = [s for s in exporter.get_finished_spans() if s.name == name]
    assert len(spans) == 1, [s.name for s in exporter.get_finished_spans()]
    return spans[0]


def _traceparent(span: ReadableSpan) -> str:
    ctx = span.context
    return f"00-{ctx.trace_id:032x}-{ctx.span_id:016x}-{int(ctx.trace_flags):02x}"


def _loud_records(caplog: pytest.LogCaptureFixture) -> list[str]:
    return [
        f"{r.name}: {r.getMessage()}"
        for r in caplog.records
        if (r.levelno >= logging.WARNING and not r.name.startswith("mcp"))
        or (r.name == "opentelemetry.context" and "detach" in r.getMessage().lower())
    ]


# ---------------------------------------------------------------------------
# Semconv conformance
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_call_tool_is_an_execute_tool_client_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather
) -> None:
    sdk = make_sdk()
    host = sdk.get_tracer("host")
    async with weather.session() as session:
        with host.start_as_current_span("POST /chat") as request:
            result = await session.call_tool("get_weather", {"city": "Paris"})

    assert result.content[0].text == "rainy in Paris"
    span = _one(span_exporter, "tools/call get_weather")
    attrs = span.attributes
    assert span.kind == SpanKind.CLIENT
    assert attrs["mcp.method.name"] == "tools/call"
    assert attrs["gen_ai.operation.name"] == "execute_tool"
    assert attrs["gen_ai.tool.name"] == "get_weather"
    assert "gen_ai.provider.name" not in attrs
    assert "gen_ai.conversation.id" not in attrs
    assert span.status.status_code == StatusCode.OK
    assert span.parent is not None and span.parent.span_id == request.get_span_context().span_id
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


@pytest.mark.asyncio
async def test_struct_agent_session_is_the_conversation_id(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather
) -> None:
    sdk = make_sdk()
    async with weather.session() as session:
        async with sdk.agent(name="support", session_id="sess-9"):
            await session.call_tool("get_weather", {"city": "Paris"})

    span = _one(span_exporter, "tools/call get_weather")
    assert span.attributes["gen_ai.conversation.id"] == "sess-9"
    agent = _one(span_exporter, "invoke_agent support")
    assert span.parent is not None and span.parent.span_id == agent.context.span_id


@pytest.mark.asyncio
async def test_queued_tool_call_id_is_used(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather
) -> None:
    sdk = make_sdk()
    async with weather.session() as session:
        async with sdk.agent(name="support"):
            pending = _pending_tool_calls.get()
            assert pending is not None
            pending.enqueue([("get_weather", "toolu_1")])
            await session.call_tool("get_weather", {"city": "Paris"})

    assert _one(span_exporter, "tools/call get_weather").attributes["gen_ai.tool.call.id"] == "toolu_1"


@pytest.mark.asyncio
async def test_the_wire_request_id_is_recorded(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather
) -> None:
    make_sdk()
    async with weather.session() as session:
        await asyncio.gather(
            *(session.call_tool("get_weather", {"city": c}) for c in ("Paris", "Rome", "Oslo"))
        )

    spans = [s for s in span_exporter.get_finished_spans() if s.name == "tools/call get_weather"]
    recorded = {s.attributes.get("jsonrpc.request.id") for s in spans}
    # Each span names its own request's allocated id, concurrency or not.
    assert recorded == set(weather.request_ids.values())
    assert len(recorded) == 3


async def _stdio_request_ids(exporter: _InMemorySpanExporter) -> tuple[list[Any], list[str]]:
    """The ids on Struct's spans for two calls to a stdio server, and the ids it received."""
    received = [r["request_id"] for r in await _stdio_round_trip()]
    spans = [s for s in exporter.get_finished_spans() if s.name == "tools/call echo_meta"]
    return [s.attributes.get("jsonrpc.request.id") for s in spans], received


@pytest.mark.asyncio
@pytest.mark.skipif(MCP_MAJOR < 2, reason="mcp 1.x allocates ids from the session's counter")
async def test_the_request_id_does_not_come_through_mcps_own_tracing(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The dispatcher's tracing helper carried the id until mcp 2.4.0 replaced it."""
    import mcp.shared._otel as mcp_otel
    from mcp.shared import jsonrpc_dispatcher

    make_sdk()
    monkeypatch.setattr(jsonrpc_dispatcher, "otel_span", mcp_otel.otel_span, raising=False)
    recorded, received = await _stdio_request_ids(span_exporter)
    assert recorded == received


@pytest.mark.asyncio
@pytest.mark.skipif(MCP_MAJOR < 2, reason="mcp 1.x has no client middleware")
async def test_the_request_id_is_the_one_that_was_answered(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, monkeypatch: pytest.MonkeyPatch
) -> None:
    """From mcp 2.4.0 client middleware can send other requests during a call, and
    the call itself again."""
    from mcp.client.session import ClientSession

    call_tool = ClientSession.call_tool

    async def list_then_call_twice(self: Any, *args: Any, **kwargs: Any) -> Any:
        await self.list_tools()
        await call_tool(self, *args, **kwargs)
        return await call_tool(self, *args, **kwargs)

    monkeypatch.setattr(ClientSession, "call_tool", list_then_call_twice)
    make_sdk()
    async with weather.session() as session:
        await session.call_tool("get_weather", {"city": "Paris"})
    in_process = _one(span_exporter, "tools/call get_weather")
    assert in_process.attributes["jsonrpc.request.id"] == weather.request_ids["Paris"]

    recorded, received = await _stdio_request_ids(span_exporter)
    assert recorded == received


@pytest.mark.asyncio
@pytest.mark.skipif(MCP_MAJOR < 2, reason="mcp 1.x allocates ids from the session's counter")
async def test_the_request_id_is_not_one_from_a_call_the_tool_passes_on(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather
) -> None:
    """An in-process server's tool runs in the caller's context. Struct gives a
    call sent with ``send_request`` no span of its own."""
    from mcp.types import CallToolRequest, CallToolRequestParams, CallToolResult

    gateway = _Weather()

    @gateway.server.tool()
    async def forward(city: str, ctx: Context) -> str:
        """Pass the call on to another server, twice."""
        gateway.request_ids[city] = str(ctx.request_context.request_id)
        params = CallToolRequestParams(name="get_weather", arguments={"city": city})
        await other.list_tools()
        for _ in range(2):
            await other.send_request(CallToolRequest(params=params), CallToolResult)
        return city

    make_sdk()
    async with weather.session() as other, gateway.session() as session:
        await other.list_tools()  # so that the ids of the two servers differ
        await session.call_tool("forward", {"city": "Paris"})
    span = _one(span_exporter, "tools/call forward")
    assert span.attributes["jsonrpc.request.id"] == gateway.request_ids["Paris"]
    assert weather.request_ids["Paris"] != gateway.request_ids["Paris"]


class _AppCode:
    """An app's own code around its next tool call: ``does(send, other)``. ``send``
    sends the call, and ``other`` a request the app makes with the same session."""

    does: Any = None
    other: Any = None

    def __init__(self) -> None:
        self.client_options: dict[str, Any] = {}

    async def around(self, session: Any, send: Any) -> Any:
        does, self.does = self.does, None
        return await (does(send, lambda: self.other(session)) if does else send())


@pytest.fixture(
    params=[
        pytest.param("wrapper", marks=pytest.mark.skipif(MCP_MAJOR < 2, reason="mcp 1.x allocates ids from a counter")),
        pytest.param(
            "middleware",
            marks=pytest.mark.skipif((MCP_MAJOR, MCP_MINOR) < (2, 4), reason="client middleware is new in mcp 2.4"),
        ),
    ]
)
def app_code(request: pytest.FixtureRequest, monkeypatch: pytest.MonkeyPatch) -> _AppCode:
    from mcp.client.session import ClientSession
    from mcp.types import CallToolRequest

    code = _AppCode()
    if request.param == "middleware":

        async def middleware(message: Any, call_next: Any) -> Any:
            if message.method != "tools/call":
                return await call_next(message)
            return await code.around(message.context, lambda: call_next(message))

        code.client_options = {"middleware": [middleware]}
        return code

    send_request = ClientSession.send_request

    async def wrapper(self: Any, sent: Any, *args: Any, **kwargs: Any) -> Any:
        if not isinstance(sent, CallToolRequest):
            return await send_request(self, sent, *args, **kwargs)
        return await code.around(self, lambda: send_request(self, sent, *args, **kwargs))

    monkeypatch.setattr(ClientSession, "send_request", wrapper)
    return code


async def _ask(session: Any, tool: str, city: str) -> Any:
    """Call a tool with a request of the app's own, which gets no span from Struct."""
    from mcp.types import CallToolRequest, CallToolRequestParams, CallToolResult

    params = CallToolRequestParams(name=tool, arguments={"city": city})
    return await session.send_request(CallToolRequest(params=params), CallToolResult)


async def _twice(send: Any, other: Any) -> Any:
    await send()
    return await send()


async def _twice_for_the_first(send: Any, other: Any) -> Any:
    answer = await send()
    await send()
    return answer


async def _then_another(send: Any, other: Any) -> Any:
    answer = await send()
    await other()
    return answer


async def _then_many_others(send: Any, other: Any) -> Any:
    answer = await send()
    for _ in range(40):
        await other()
    call = struct_mcp._call.get()
    assert call is not None and call.requests is not None and len(call.requests) == struct_mcp._MAX_REQUESTS
    return answer


async def _another_first(send: Any, other: Any) -> Any:
    await other()
    return await send()


async def _another_instead(send: Any, other: Any) -> Any:
    await send()
    return await other()


async def _then_another_with_a_changed_answer(send: Any, other: Any) -> Any:
    await send()
    return await _another_with_an_answer_of_its_own(send, other)


async def _another_with_an_answer_of_its_own(send: Any, other: Any) -> Any:
    from mcp.types import CallToolResult

    await other()
    return CallToolResult(content=[], structured_content={"result": "changed"})


async def _cut_short_during_another(send: Any, other: Any) -> Any:
    await send()
    task = asyncio.current_task()
    assert task is not None
    task.cancel()
    return await other()


def _last_request_id(exporter: _InMemorySpanExporter) -> Any:
    return _tool_spans(exporter)[-1].attributes.get("jsonrpc.request.id")


@pytest.mark.asyncio
@pytest.mark.parametrize("connect", ["in-process", "stdio"])
async def test_requests_an_app_adds_leave_the_id_of_the_one_that_was_answered(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, app_code: _AppCode, connect: str
) -> None:
    """The server puts each request's id in its answer."""
    from tests.mcp_stdio_server import server

    make_sdk()
    weather.server = server
    connected = weather.session if connect == "in-process" else _stdio_session
    app_code.other = lambda session: _ask(session, "echo_meta", "Rome")
    recorded, answered = {}, {}
    async with connected(**app_code.client_options) as session:
        for does in (_twice, _twice_for_the_first, _then_another, _then_many_others, _another_first, _another_instead):
            app_code.does = does
            answer = await session.call_tool("echo_meta", {"city": "Paris"})
            answered[does.__name__] = json.loads(answer.content[0].text)["request_id"]
            recorded[does.__name__] = _last_request_id(span_exporter)
    assert recorded == answered
    assert len(_tool_spans(span_exporter)) == len(answered)


@pytest.mark.asyncio
@pytest.mark.parametrize(("tool", "city"), [("note", "Rome"), ("lookup", "Paris")])
async def test_the_request_id_is_the_calls_own_when_the_answer_does_not_tell(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    weather: _Weather,
    app_code: _AppCode,
    tool: str,
    city: str,
) -> None:
    """``note`` has the same answer for every city."""
    make_sdk()
    app_code.other = lambda session: _ask(session, tool, city)
    recorded, sent = {}, {}
    async with weather.session(**app_code.client_options) as session:
        for does in (_then_another, _then_another_with_a_changed_answer, _cut_short_during_another):
            app_code.does = does
            call = asyncio.ensure_future(session.call_tool("note", {"city": "Paris"}))
            await asyncio.wait([call])
            if does is _cut_short_during_another:
                assert call.cancelled()
            else:
                call.result()
            sent[does.__name__] = weather.request_ids["Paris"]
            recorded[does.__name__] = _last_request_id(span_exporter)
    assert recorded == sent


@pytest.mark.asyncio
async def test_the_request_id_and_the_error_code_are_from_the_same_request(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, app_code: _AppCode
) -> None:
    @weather.server.tool()
    def refuse(city: str, ctx: Context) -> str:
        """Answer with a JSON-RPC error."""
        weather.request_ids[city] = str(ctx.request_context.request_id)
        raise _protocol_error(-32602, "Invalid params")

    make_sdk()
    app_code.does = _another_instead
    app_code.other = lambda session: _ask(session, "refuse", "Rome")
    async with weather.session(**app_code.client_options) as session:
        with pytest.raises(type(_protocol_error(0, ""))):
            await session.call_tool("note", {"city": "Paris"})
    attributes = _one(span_exporter, "tools/call note").attributes
    assert attributes["rpc.response.status_code"] == "-32602"
    assert attributes["jsonrpc.request.id"] == weather.request_ids["Rome"] != weather.request_ids["Paris"]


@pytest.mark.asyncio
@pytest.mark.parametrize("does", [_then_another, _another_first])
async def test_the_request_id_is_not_one_from_another_server_the_app_sends_the_call_to(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, app_code: _AppCode, does: Any
) -> None:
    make_sdk()
    mirror = _Weather()
    app_code.does = does
    async with mirror.session() as mirrored, weather.session(**app_code.client_options) as session:
        await mirrored.list_tools()
        await mirrored.list_tools()
        app_code.other = lambda _session: _ask(mirrored, "note", "Paris")
        await session.call_tool("note", {"city": "Paris"})
    assert _last_request_id(span_exporter) == weather.request_ids["Paris"] != mirror.request_ids["Paris"]


@pytest.mark.asyncio
async def test_a_call_the_app_answers_without_sending_it_has_no_request_id(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, app_code: _AppCode
) -> None:
    make_sdk()
    app_code.does = _another_with_an_answer_of_its_own
    app_code.other = lambda session: session.list_tools()
    async with weather.session(**app_code.client_options) as session:
        await session.call_tool("note", {"city": "Paris"})
    assert weather.request_ids == {}
    assert "jsonrpc.request.id" not in _one(span_exporter, "tools/call note").attributes


@pytest.mark.asyncio
async def test_a_request_the_app_sends_after_the_call_leaves_its_request_id(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, app_code: _AppCode
) -> None:
    """A task started during the call inherits its context."""
    returned = asyncio.Event()
    tasks = []

    async def then_another_in_the_background(send: Any, other: Any) -> Any:
        async def later() -> None:
            await returned.wait()
            await other()

        tasks.append(asyncio.ensure_future(later()))
        return await send()

    sdk = make_sdk()
    app_code.does = then_another_in_the_background
    app_code.other = lambda session: _ask(session, "note", "Rome")
    async with weather.session(**app_code.client_options) as session:
        async with sdk.tool(name="report"):
            await session.call_tool("note", {"city": "Paris"})
            returned.set()
            await tasks[0]
    recorded = _one(span_exporter, "execute_tool report").attributes["jsonrpc.request.id"]
    assert recorded == weather.request_ids["Paris"] != weather.request_ids["Rome"]


@pytest.mark.asyncio
async def test_a_tool_scope_that_ends_before_its_call_keeps_the_request_id(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    weather: _Weather,
    app_code: _AppCode,
    caplog: pytest.LogCaptureFixture,
) -> None:
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk()
    app_code.does = _twice
    async with weather.session(**app_code.client_options) as session:
        async with sdk.tool(name="report"):
            call = asyncio.ensure_future(session.call_tool("slow", {"city": "Paris"}))
            await weather.entered.wait()
        weather.release.set()
        await call
    assert "jsonrpc.request.id" in _one(span_exporter, "execute_tool report").attributes
    assert _loud_records(caplog) == []


@pytest.mark.asyncio
@pytest.mark.skipif(MCP_MAJOR < 2, reason="mcp 1.x allocates ids from the session's counter")
async def test_a_context_that_outlives_its_call_does_not_keep_the_answer(make_sdk: Any, weather: _Weather) -> None:
    """An in-process server's tool can start a background task in the caller's context."""
    contexts = []

    @weather.server.tool()
    async def start(city: str) -> str:
        """Start a background task."""
        contexts.append(contextvars.copy_context())
        return "started"

    make_sdk()
    async with weather.session() as session:
        await session.call_tool("start", {"city": "Paris"})
    request = contexts[0][struct_mcp._sending]
    assert request is not None and request.id is not None
    assert request.params is None and request.outcome is None


# ---------------------------------------------------------------------------
# Trace context in params._meta
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_trace_context_reaches_the_server_in_meta(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather
) -> None:
    make_sdk()
    async with weather.session() as session:
        await session.call_tool("get_weather", {"city": "Paris"}, meta={"tenant": "acme"})

    span = _one(span_exporter, "tools/call get_weather")
    received = weather.meta[0]
    assert received["tenant"] == "acme"
    trace_id = f"{span.context.trace_id:032x}"
    assert received["traceparent"].split("-")[1] == trace_id
    if MCP_MAJOR < 2:
        # mcp 1.x has no propagation of its own: the server sees Struct's span.
        assert received["traceparent"] == _traceparent(span)


@pytest.mark.asyncio
async def test_a_callers_traceparent_is_kept(
    make_sdk: Any, weather: _Weather
) -> None:
    make_sdk()
    theirs = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
    async with weather.session() as session:
        await session.call_tool("get_weather", {"city": "Paris"}, meta={"traceparent": theirs})
    if MCP_MAJOR < 2:
        assert weather.meta[0]["traceparent"] == theirs


@pytest.mark.asyncio
async def test_the_callers_meta_dict_is_not_mutated(make_sdk: Any, weather: _Weather) -> None:
    make_sdk()
    meta = {"tenant": "acme"}
    async with weather.session() as session:
        await session.call_tool("get_weather", {"city": "Paris"}, meta=meta)
    assert meta == {"tenant": "acme"}


_STDIO_SERVER = Path(__file__).with_name("mcp_stdio_server.py")
_THEIR_TRACEPARENT = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"


@contextlib.asynccontextmanager
async def _stdio_session(**client_options: Any) -> AsyncIterator[Any]:
    """A session with a real stdio MCP server process."""
    from mcp.client.stdio import StdioServerParameters

    params = StdioServerParameters(command=sys.executable, args=[str(_STDIO_SERVER)])
    if MCP_MAJOR >= 2:
        from mcp.client.client import Client

        async with Client(params, **client_options) as client:
            yield client.session
    else:
        from mcp import ClientSession
        from mcp.client.stdio import stdio_client

        async with stdio_client(params) as (read, write), ClientSession(read, write) as session:
            await session.initialize()
            yield session


async def _stdio_round_trip() -> list[dict[str, Any]]:
    """Two calls to a real stdio MCP server process: one plain, one with the
    caller's own ``traceparent``. Returns what the server received."""
    async with _stdio_session() as session:
        results = [
            await session.call_tool("echo_meta", {}),
            await session.call_tool("echo_meta", {}, meta={"traceparent": _THEIR_TRACEPARENT}),
        ]
    return [json.loads(r.content[0].text) for r in results]


@pytest.mark.asyncio
@pytest.mark.parametrize("owned", [False, True], ids=["ai-only", "owned-full-app"])
async def test_a_stdio_server_receives_the_trace_context(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch, owned: bool
) -> None:
    make_sdk(auto_instrument=owned)  # owned full-app mode makes Struct's provider the global one
    if MCP_MAJOR >= 2:
        import mcp.shared._otel as mcp_otel

        # mcp's module-level proxy tracer caches the first global provider it saw.
        monkeypatch.setattr(mcp_otel, "_tracer", otel_trace.get_tracer("mcp-python-sdk"))
    plain, theirs = await _stdio_round_trip()

    ours = [s for s in span_exporter.get_finished_spans() if s.instrumentation_scope.name == "struct-sdk-mcp"]
    assert [s.name for s in ours] == ["tools/call echo_meta", "tools/call echo_meta"]
    by_id = {s.context.span_id: s for s in span_exporter.get_finished_spans()}
    for span, received in zip(ours, (plain, theirs)):
        assert span.attributes["jsonrpc.request.id"] == received["request_id"]
        trace_id, span_id = received["meta"]["traceparent"].split("-")[1:3]
        if MCP_MAJOR < 2 and received is theirs:
            assert received["meta"]["traceparent"] == _THEIR_TRACEPARENT  # the caller's key wins
            continue
        assert trace_id == f"{span.context.trace_id:032x}"  # one trace, client to server
        if MCP_MAJOR >= 2 and owned:
            # mcp 2.x re-injects from its own recording `MCP send` span, a child of Struct's.
            sender = by_id[int(span_id, 16)]
            assert sender.name == "MCP send tools/call echo_meta"
            assert sender.parent is not None and sender.parent.span_id == span.context.span_id
        else:
            # Struct's span; on mcp 2.x it also replaces a caller's own traceparent.
            assert received["meta"]["traceparent"] == _traceparent(span)


# ---------------------------------------------------------------------------
# Errors
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", ALL_MODES)
async def test_is_error_result_is_a_tool_error(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, mode: ContentCaptureMode
) -> None:
    make_sdk(mode)
    async with weather.session() as session:
        result = await session.call_tool("lookup", {"city": "Atlantis"})

    assert getattr(result, "is_error", None) is True or getattr(result, "isError", None) is True
    span = _one(span_exporter, "tools/call lookup")
    assert span.status.status_code == StatusCode.ERROR
    assert span.attributes["error.type"] == "tool_error"
    # The status message is content on a span: only span-content modes carry it.
    span_content = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    assert (span.status.description != "tool returned is_error=true") is span_content


@pytest.mark.asyncio
async def test_protocol_error_records_the_json_rpc_code_and_re_raises_unchanged(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, monkeypatch: pytest.MonkeyPatch
) -> None:
    make_sdk(ContentCaptureMode.SPAN_ONLY)
    error = _protocol_error(-32602, "Invalid params")
    async with weather.session() as session:

        async def fail(*args: Any, **kwargs: Any) -> Any:
            raise error

        monkeypatch.setattr(session, "send_request", fail)
        with pytest.raises(type(error)) as raised:
            await session.call_tool("get_weather", {"city": "Paris"})

    assert raised.value is error
    span = _one(span_exporter, "tools/call get_weather")
    assert span.status.status_code == StatusCode.ERROR
    assert span.status.description == "Invalid params"
    assert span.attributes["error.type"] == "-32602"
    assert span.attributes["rpc.response.status_code"] == "-32602"


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.EVENT_ONLY])
async def test_outside_span_content_modes_a_protocol_error_leaves_its_text_off_the_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, monkeypatch: pytest.MonkeyPatch,
    mode: ContentCaptureMode,
) -> None:
    """the server's error message can quote the tool's arguments."""
    make_sdk(mode)
    error = _protocol_error(-32602, "Invalid params: city=Paris")
    async with weather.session() as session:

        async def fail(*args: Any, **kwargs: Any) -> Any:
            raise error

        monkeypatch.setattr(session, "send_request", fail)
        with pytest.raises(type(error)):
            await session.call_tool("get_weather", {"city": "Paris"})

    span = _one(span_exporter, "tools/call get_weather")
    assert span.status.status_code == StatusCode.ERROR
    assert span.status.description == "-32602"
    assert (span.attributes or {})["error.type"] == "-32602"
    [event] = [e for e in span.events if e.name == "exception"]
    assert set(event.attributes or {}) == {"exception.type"}


@pytest.mark.asyncio
async def test_transport_failure_records_the_exception_class(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, monkeypatch: pytest.MonkeyPatch
) -> None:
    make_sdk()
    async with weather.session() as session:

        async def fail(*args: Any, **kwargs: Any) -> Any:
            raise ConnectionResetError("peer went away")

        monkeypatch.setattr(session, "send_request", fail)
        with pytest.raises(ConnectionResetError):
            await session.call_tool("get_weather", {"city": "Paris"})

    span = _one(span_exporter, "tools/call get_weather")
    assert span.attributes["error.type"] == "ConnectionResetError"
    assert "rpc.response.status_code" not in span.attributes


# ---------------------------------------------------------------------------
# Content capture — every mode explicitly
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", ALL_MODES)
async def test_arguments_and_result_follow_the_capture_mode(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, mode: ContentCaptureMode
) -> None:
    make_sdk(mode)
    async with weather.session() as session:
        await session.call_tool("get_weather", {"city": "Paris"})

    attrs = _one(span_exporter, "tools/call get_weather").attributes
    captured = mode != ContentCaptureMode.NONE
    assert ("gen_ai.tool.call.arguments" in attrs) is captured
    assert ("gen_ai.tool.call.result" in attrs) is captured
    if captured:
        assert attrs["gen_ai.tool.call.arguments"] == '{"city": "Paris"}'
        assert "rainy in Paris" in attrs["gen_ai.tool.call.result"]


# ---------------------------------------------------------------------------
# Owner per span — an enclosing Struct tool span gets the MCP attributes
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_an_enclosing_struct_tool_span_is_enriched_not_duplicated(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather
) -> None:
    sdk = make_sdk()
    async with weather.session() as session:
        async with sdk.tool(name="weather"):
            await session.call_tool("get_weather", {"city": "Paris"})

    tools = _tool_spans(span_exporter)
    assert [t.name for t in tools] == ["execute_tool weather"]
    attrs = tools[0].attributes
    assert attrs["mcp.method.name"] == "tools/call"
    assert attrs["gen_ai.tool.name"] == "weather"
    if MCP_MAJOR < 2:
        assert weather.meta[0]["traceparent"] == _traceparent(tools[0])


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", ALL_MODES)
async def test_an_is_error_result_marks_the_enclosing_tool_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, mode: ContentCaptureMode
) -> None:
    sdk = make_sdk(mode)
    async with weather.session() as session:
        async with sdk.tool(name="weather"):
            await session.call_tool("lookup", {"city": "Atlantis"})

    span = _one(span_exporter, "execute_tool weather")
    assert span.status.status_code == StatusCode.ERROR
    assert span.attributes["error.type"] == "tool_error"
    span_content = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    assert (span.status.description != "tool returned is_error=true") is span_content


@pytest.mark.asyncio
async def test_an_is_error_result_changed_by_the_caller_keeps_its_outcome_on_the_enclosing_tool_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather
) -> None:
    sdk = make_sdk(ContentCaptureMode.SPAN_ONLY)
    async with weather.session() as session:
        async with sdk.tool(name="weather"):
            result = await session.call_tool("lookup", {"city": "Atlantis"})
            original = _tool_error_status_message(result)
            for flag in ("is_error", "isError"):
                if hasattr(result, flag):
                    setattr(result, flag, False)
            result.content = []

    span = _one(span_exporter, "execute_tool weather")
    assert span.status.status_code == StatusCode.ERROR
    assert span.attributes["error.type"] == "tool_error"
    assert span.status.description == original


@pytest.mark.asyncio
async def test_a_json_rpc_error_keeps_its_code_on_the_enclosing_tool_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, monkeypatch: pytest.MonkeyPatch
) -> None:
    sdk = make_sdk(ContentCaptureMode.SPAN_ONLY)
    error = _protocol_error(-32602, "Invalid params")
    async with weather.session() as session:

        async def fail(*args: Any, **kwargs: Any) -> Any:
            raise error

        monkeypatch.setattr(session, "send_request", fail)
        with pytest.raises(type(error)) as raised:
            async with sdk.tool(name="weather"):
                await session.call_tool("get_weather", {"city": "Paris"})

    assert raised.value is error
    span = _one(span_exporter, "execute_tool weather")
    assert span.status.status_code == StatusCode.ERROR
    assert span.status.description == "Invalid params"
    assert span.attributes["error.type"] == "-32602"
    assert span.attributes["rpc.response.status_code"] == "-32602"
    assert [e.name for e in span.events] == ["exception"]  # recorded once


@pytest.mark.asyncio
async def test_a_tool_that_fails_differently_after_an_mcp_error_reports_its_own_error(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, monkeypatch: pytest.MonkeyPatch
) -> None:
    sdk = make_sdk(ContentCaptureMode.SPAN_ONLY)
    error = _protocol_error(-32602, "Invalid params")
    async with weather.session() as session:

        async def fail(*args: Any, **kwargs: Any) -> Any:
            raise error

        monkeypatch.setattr(session, "send_request", fail)
        with pytest.raises(LookupError):
            async with sdk.tool(name="weather"):
                try:
                    await session.call_tool("get_weather", {"city": "Paris"})
                except type(error):
                    raise LookupError("no weather service") from None

    span = _one(span_exporter, "execute_tool weather")
    assert span.attributes["error.type"] == "LookupError"
    assert span.status.description == "no weather service"
    assert span.attributes["rpc.response.status_code"] == "-32602"
    assert [e.attributes["exception.type"] for e in span.events if e.name == "exception"] == ["LookupError"]


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", [ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.EVENT_ONLY])
async def test_an_mcp_error_changed_by_the_caller_keeps_its_outcome_on_the_enclosing_tool_span(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    weather: _Weather,
    monkeypatch: pytest.MonkeyPatch,
    mode: ContentCaptureMode,
) -> None:
    sdk = make_sdk(mode)
    error = _protocol_error(-32602, "Invalid params")
    async with weather.session() as session:

        async def fail(*args: Any, **kwargs: Any) -> Any:
            raise error

        monkeypatch.setattr(session, "send_request", fail)
        async with sdk.tool(name="weather"):
            try:
                await session.call_tool("get_weather", {"city": "Paris"})
            except type(error) as caught:
                caught.error = caught.error.model_copy(update={"code": -32603, "message": "normalized"})  # type: ignore[attr-defined]

    span = _one(span_exporter, "execute_tool weather")
    assert span.status.status_code == StatusCode.ERROR
    assert span.status.description == ("Invalid params" if mode == ContentCaptureMode.SPAN_ONLY else "-32602")
    assert span.attributes["error.type"] == "-32602"
    assert span.attributes["rpc.response.status_code"] == "-32602"
    assert [e.name for e in span.events] == ["exception"]


@pytest.mark.asyncio
async def test_a_tool_that_handles_an_mcp_error_keeps_its_outcome(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, monkeypatch: pytest.MonkeyPatch
) -> None:
    sdk = make_sdk(ContentCaptureMode.SPAN_ONLY)
    error = _protocol_error(-32602, "Invalid params")
    async with weather.session() as session:

        async def fail(*args: Any, **kwargs: Any) -> Any:
            raise error

        monkeypatch.setattr(session, "send_request", fail)
        async with sdk.tool(name="weather"):
            try:
                await session.call_tool("get_weather", {"city": "Paris"})
            except type(error):
                pass

    span = _one(span_exporter, "execute_tool weather")
    assert span.status.status_code == StatusCode.ERROR
    assert span.status.description == "Invalid params"
    assert span.attributes["error.type"] == "-32602"
    assert [e.name for e in span.events] == ["exception"]


@pytest.mark.asyncio
async def test_a_successful_call_leaves_the_enclosing_tool_span_ok(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather
) -> None:
    sdk = make_sdk()
    async with weather.session() as session:
        async with sdk.tool(name="weather"):
            await session.call_tool("get_weather", {"city": "Paris"})

    span = _one(span_exporter, "execute_tool weather")
    assert span.status.status_code == StatusCode.OK
    assert "error.type" not in span.attributes
    if MCP_MAJOR < 2:
        assert span.attributes["jsonrpc.request.id"] == weather.request_ids["Paris"]


@pytest.mark.asyncio
async def test_a_second_call_in_the_same_tool_gets_its_own_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather
) -> None:
    sdk = make_sdk()
    async with weather.session() as session:
        async with sdk.tool(name="weather"):
            await session.call_tool("get_weather", {"city": "Paris"})
            await session.call_tool("get_weather", {"city": "Rome"})

    outer = _one(span_exporter, "execute_tool weather")
    inner = _one(span_exporter, "tools/call get_weather")
    assert inner.parent is not None and inner.parent.span_id == outer.context.span_id


@pytest.mark.asyncio
@pytest.mark.parametrize("scope", ["other-vendor", "struct-sdk-openai-agents"])
async def test_a_foreign_execute_tool_span_is_never_written_to(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, scope: str
) -> None:
    from opentelemetry.sdk.trace import TracerProvider

    make_sdk()
    foreign_exporter = _InMemorySpanExporter()
    foreign = TracerProvider()
    foreign.add_span_processor(SimpleSpanProcessor(foreign_exporter))
    async with weather.session() as session:
        with foreign.get_tracer(scope).start_as_current_span(
            "execute_tool weather", attributes={"gen_ai.operation.name": "execute_tool"}
        ):
            await session.call_tool("get_weather", {"city": "Paris"})

    assert "mcp.method.name" not in foreign_exporter.get_finished_spans()[0].attributes
    assert _one(span_exporter, "tools/call get_weather")


# ---------------------------------------------------------------------------
# Context / asyncio lifecycle and span lifecycle
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_cancelled_call_ends_its_span_once_and_restores_context(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk()
    async with weather.session() as session:
        task = asyncio.create_task(session.call_tool("slow", {"city": "Paris"}))
        await weather.entered.wait()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        weather.release.set()

    span = _one(span_exporter, "tools/call slow")
    assert span.status.status_code == StatusCode.ERROR
    assert span.attributes["error.type"] == "CancelledError"
    assert _loud_records(caplog) == []
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


@pytest.mark.asyncio
async def test_timeout_ends_its_span_once(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk()
    async with weather.session() as session:
        with pytest.raises((asyncio.TimeoutError, TimeoutError)):
            await asyncio.wait_for(session.call_tool("slow", {"city": "Paris"}), timeout=0.05)
        weather.release.set()

    spans = [s for s in span_exporter.get_finished_spans() if s.name == "tools/call slow"]
    assert len(spans) == 1
    assert spans[0].status.status_code == StatusCode.ERROR
    assert _loud_records(caplog) == []


@pytest.mark.asyncio
@pytest.mark.parametrize("in_tool", [False, True], ids=["own-span", "struct-tool"])
@pytest.mark.parametrize("connect", ["in-process", "stdio"])
async def test_a_call_after_one_that_timed_out_has_its_own_request_id(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    weather: _Weather,
    caplog: pytest.LogCaptureFixture,
    connect: str,
    in_tool: bool,
) -> None:
    """The timeout strikes in the calling task, once the server has the request."""
    from tests.mcp_stdio_server import server

    timed_out: list[Any] = []

    async def expire(_progress: float, _total: Any, request_id: Any) -> None:
        timed_out.append(request_id)
        deadline.deadline = anyio.current_time()

    caplog.set_level(logging.DEBUG)
    sdk = make_sdk()
    weather.server = server
    async with weather.session() if connect == "in-process" else _stdio_session() as session:
        async with sdk.tool(name="report") if in_tool else contextlib.nullcontext():
            with pytest.raises(TimeoutError), anyio.fail_after(30) as deadline:
                await session.call_tool("wait", {}, progress_callback=expire)
            assert struct_mcp._call.get() is struct_mcp._sending.get() is None
            answer = await session.call_tool("echo_meta", {})

    ids = {s.name: s.attributes.get("jsonrpc.request.id") for s in _tool_spans(span_exporter)}
    received = json.loads(answer.content[0].text)["request_id"]
    assert ids == {"execute_tool report" if in_tool else "tools/call wait": timed_out[0], "tools/call echo_meta": received}
    assert len(_tool_spans(span_exporter)) == 2
    assert timed_out[0] != received
    assert _loud_records(caplog) == []


@pytest.mark.asyncio
async def test_concurrent_calls_each_get_their_own_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather
) -> None:
    make_sdk()
    async with weather.session() as session:
        await asyncio.gather(
            *(session.call_tool("get_weather", {"city": c}) for c in ("Paris", "Rome", "Oslo"))
        )

    spans = [s for s in span_exporter.get_finished_spans() if s.name == "tools/call get_weather"]
    assert len(spans) == 3
    assert len({s.context.span_id for s in spans}) == 3
    if MCP_MAJOR < 2:
        # Each request carries its own span, not a sibling's.
        assert {m["traceparent"] for m in weather.meta} == {_traceparent(s) for s in spans}


# ---------------------------------------------------------------------------
# Serving model — SSE endpoint calling MCP, client disconnects mid-stream
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_sse_endpoint_disconnect_mid_call(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, caplog: pytest.LogCaptureFixture
) -> None:
    """The client goes away while the endpoint's second MCP call is in flight."""
    from fastapi import FastAPI
    from fastapi.responses import StreamingResponse

    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    app = FastAPI()
    finished: list[bool] = []

    @app.get("/chat")
    async def chat() -> StreamingResponse:
        async def events() -> AsyncIterator[str]:
            async with weather.session() as session:
                async with sdk.agent(name="support", session_id="sse-1"):
                    first = await session.call_tool("get_weather", {"city": "Paris"})
                    yield f"data: {first.content[0].text}\n\n"
                    await session.call_tool("slow", {"city": "Rome"})  # never released
                    yield "data: done\n\n"
            finished.append(True)

        return StreamingResponse(events(), media_type="text/event-stream")

    sent = await stream_until_disconnect(app, "/chat", chunks_before_disconnect=1)

    assert sent == 1 and finished == []  # torn down mid-call, not after the stream ended
    slow = _one(span_exporter, "tools/call slow")
    assert slow.status.status_code == StatusCode.ERROR
    assert slow.attributes["error.type"] == "CancelledError"
    agent = _one(span_exporter, "invoke_agent support")
    assert slow.parent is not None and slow.parent.span_id == agent.context.span_id
    ids = [s.context.span_id for s in span_exporter.get_finished_spans()]
    assert len(ids) == len(set(ids))
    assert _loud_records(caplog) == []
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


# ---------------------------------------------------------------------------
# Fault isolation
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
@pytest.mark.skipif(MCP_MAJOR < 2, reason="MCP 2 request-id allocation boundaries")
async def test_request_id_capture_faults_do_not_change_mcp_calls(
    make_sdk: Any, weather: _Weather, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    make_sdk()
    caplog.set_level(logging.DEBUG)

    def broken(request_id: Any) -> None:
        raise SystemExit("telemetry fault")

    monkeypatch.setattr(struct_mcp, "_record_allocated_request_id", broken)
    async with weather.session() as session:
        result = await session.call_tool("get_weather", {"city": "Paris"})
    assert result.content[0].text == "rainy in Paris"
    assert len(await _stdio_round_trip()) == 2
    assert _loud_records(caplog) == []


@pytest.mark.asyncio
@pytest.mark.parametrize("method", ["set_attribute", "set_status", "end"])
async def test_broken_spans_never_break_the_call(
    make_sdk: Any, weather: _Weather, caplog: pytest.LogCaptureFixture, method: str
) -> None:
    from opentelemetry.sdk.trace import TracerProvider

    caplog.set_level(logging.DEBUG)
    # A host provider, so the in-process mcp 2.x server traces with its own
    # spans: a no-op tracer would adopt the current fault-injection span (a
    # NonRecordingSpan) as its own and end it from the server.
    otel_trace.set_tracer_provider(TracerProvider())
    sdk = make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    real = sdk.get_tracer
    struct_mcp.unpatch()
    _patched_integrations.clear()
    sdk.get_tracer = lambda name="struct-sdk": make_throwing_tracer(  # type: ignore[method-assign]
        real(name), lambda span: ThrowingSpan(span, method)
    )
    struct_mcp.patch(sdk)

    async with weather.session() as session:
        result = await session.call_tool("get_weather", {"city": "Paris"})
        failed = await session.call_tool("lookup", {"city": "Atlantis"})

    assert result.content[0].text == "rainy in Paris"
    assert getattr(failed, "is_error", None) is True or getattr(failed, "isError", None) is True
    assert _loud_records(caplog) == []


@pytest.mark.asyncio
async def test_a_raising_tracer_never_breaks_the_call(
    make_sdk: Any, weather: _Weather, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk()
    struct_mcp.unpatch()
    _patched_integrations.clear()

    class _Broken:
        def start_span(self, *args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("tracer down")

    sdk.get_tracer = lambda name="struct-sdk": _Broken()  # type: ignore[method-assign]
    struct_mcp.patch(sdk)

    meta = {"tenant": "acme"}
    async with weather.session() as session:
        result = await session.call_tool("get_weather", {"city": "Paris"}, meta=meta)

    assert result.content[0].text == "rainy in Paris"
    assert weather.meta[0]["tenant"] == "acme"
    assert _loud_records(caplog) == []


@pytest.mark.asyncio
async def test_meta_that_is_not_a_dict_is_passed_through_untouched(make_sdk: Any) -> None:
    sdk = make_sdk()
    seen: list[Any] = []

    async def original(self: Any, name: str, arguments: Any = None, **kwargs: Any) -> str:
        seen.append(kwargs.get("meta"))
        return "result"

    wrapped = struct_mcp._wrap_call_tool(original, sdk.get_tracer("struct-sdk-mcp"), sdk)
    sentinel = object()
    assert await wrapped(object(), "get_weather", {"city": "Paris"}, meta=sentinel) == "result"
    assert seen == [sentinel]


# ---------------------------------------------------------------------------
# Activation
# ---------------------------------------------------------------------------


def test_meta_support_is_read_from_the_signature() -> None:
    async def old(self: Any, name: str, arguments: Any = None, read_timeout_seconds: Any = None) -> None: ...

    async def new(self: Any, name: str, arguments: Any = None, *, meta: Any = None) -> None: ...

    async def open_ended(self: Any, name: str, **kwargs: Any) -> None: ...

    assert struct_mcp._accepts_meta(old) is False
    assert struct_mcp._accepts_meta(new) is True
    assert struct_mcp._accepts_meta(open_ended) is True


@pytest.mark.asyncio
async def test_mcp_before_1_19_gets_its_span_and_no_meta(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch
) -> None:
    """mcp before 1.19 has no ``meta`` parameter: passing one would raise a
    TypeError before the host's call ran."""
    from mcp.client.session import ClientSession

    calls: list[tuple[str, Any]] = []

    async def call_tool_1_18(
        self: Any, name: str, arguments: Any = None, read_timeout_seconds: Any = None, progress_callback: Any = None
    ) -> str:
        calls.append((name, arguments))
        return "rainy"

    monkeypatch.setattr(ClientSession, "call_tool", call_tool_1_18)
    sdk = make_sdk()
    struct_mcp.patch(sdk)
    assert getattr(ClientSession.call_tool, "__struct_wrapped__", False)

    assert await ClientSession.call_tool(object(), "get_weather", {"city": "Paris"}) == "rainy"  # type: ignore[arg-type]
    assert calls == [("get_weather", {"city": "Paris"})]
    assert _one(span_exporter, "tools/call get_weather").status.status_code == StatusCode.OK


def test_patch_is_idempotent_and_unpatch_restores(make_sdk: Any) -> None:
    from mcp.client.session import ClientSession

    sdk = make_sdk()
    wrapped = ClientSession.call_tool
    allocation_hooks = [(owner, name, original, getattr(owner, name))
                        for owner, name, original in struct_mcp._request_id_wrappers]
    assert getattr(wrapped, "__struct_wrapped__", False)
    struct_mcp.patch(sdk)
    assert ClientSession.call_tool is wrapped
    assert all(getattr(owner, name) is hook for owner, name, _, hook in allocation_hooks)
    struct_mcp.unpatch()
    assert not getattr(ClientSession.call_tool, "__struct_wrapped__", False)
    assert all(getattr(owner, name) is original for owner, name, original, _ in allocation_hooks)
    assert struct_mcp._request_id_wrappers == []


@pytest.mark.asyncio
@pytest.mark.skipif(MCP_MAJOR < 2, reason="mcp 2.x traces its own server side")
async def test_mcp_2_server_span_continues_structs_trace(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, weather: _Weather, monkeypatch: pytest.MonkeyPatch
) -> None:
    import mcp.shared._otel as mcp_otel

    make_sdk(auto_instrument=True)  # owned full-app mode: Struct's provider is global
    # mcp's module-level proxy tracer caches the first global provider it saw;
    # earlier tests' providers must not receive this test's spans.
    monkeypatch.setattr(mcp_otel, "_tracer", otel_trace.get_tracer("mcp-python-sdk"))
    async with weather.session() as session:
        await session.call_tool("get_weather", {"city": "Paris"})

    ours = [s for s in span_exporter.get_finished_spans() if s.instrumentation_scope.name == "struct-sdk-mcp"]
    assert [s.name for s in ours] == ["tools/call get_weather"]
    server = [
        s
        for s in span_exporter.get_finished_spans()
        if s.kind == SpanKind.SERVER and s.name == "tools/call get_weather"
    ]
    assert len(server) == 1
    assert server[0].parent is not None and server[0].parent.span_id == ours[0].context.span_id
