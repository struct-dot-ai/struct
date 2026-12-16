"""LangGraph through the LangChain callback handler — real graphs.

Every test compiles a real ``StateGraph`` / ``create_agent`` graph with a
scripted chat model and runs it through LangGraph's own runner, so the callback
sequence (graph, nodes, sub-agents, tools, interrupts, resumes) is exactly what
a customer's graph produces.
"""

from __future__ import annotations

import asyncio
import contextlib
import logging
import sys
from collections import Counter
from typing import Annotated, Any, AsyncIterator, Optional, TypedDict

import pytest
from langchain.agents import create_agent
from langchain_core.language_models.chat_models import BaseChatModel
from langchain_core.messages import AIMessage, HumanMessage
from langchain_core.outputs import ChatGeneration, ChatResult
from langchain_core.tools import tool
from langgraph.checkpoint.memory import MemorySaver
from langgraph.config import get_stream_writer
from langgraph.graph import END, START, StateGraph
from langgraph.graph.message import add_messages
from langgraph.types import Command, interrupt
from opentelemetry import trace as otel_trace
from opentelemetry.sdk.trace import ReadableSpan, Span, SpanProcessor
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.trace import StatusCode

import struct_sdk.langchain as struct_langchain
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations

# Before Python 3.11 asyncio tasks take no context, so LangGraph cannot hand an
# async node its run config: LangChain reports a model called inside the node
# with no parent run, and LangGraph's own interrupt() raises under ainvoke.
# Both happen with Struct absent too; the docs' Known gaps say what Struct records.
_ASYNC_NODE_CONFIG = pytest.mark.skipif(
    sys.version_info < (3, 11),
    reason="LangGraph passes no run config into an async graph's nodes before Python 3.11",
)

ALL_MODES = [
    ContentCaptureMode.NONE,
    ContentCaptureMode.EVENT_ONLY,
    ContentCaptureMode.SPAN_ONLY,
    ContentCaptureMode.SPAN_AND_EVENT,
]


class _Lifecycle(SpanProcessor):
    """Every span started and every end, so a test can tell a span that never
    ended from one that was never started (exported spans show neither)."""

    def __init__(self) -> None:
        self.started: dict[int, str] = {}
        self.ended: Counter[int] = Counter()

    def on_start(self, span: Span, parent_context: Any = None) -> None:
        self.started[span.context.span_id] = span.name

    def on_end(self, span: ReadableSpan) -> None:
        self.ended[span.context.span_id] += 1

    def unended(self) -> list[str]:
        return [name for span_id, name in self.started.items() if self.ended[span_id] == 0]

    def ended_more_than_once(self) -> list[str]:
        return [self.started.get(span_id, "?") for span_id, count in self.ended.items() if count > 1]


@pytest.fixture()
def span_exporter() -> InMemorySpanExporter:
    return InMemorySpanExporter()


@pytest.fixture()
def lifecycle() -> _Lifecycle:
    return _Lifecycle()


@pytest.fixture(autouse=True)
def _restore() -> Any:
    yield
    struct_langchain.unpatch()
    _patched_integrations.clear()


@pytest.fixture()
def make_sdk(span_exporter: InMemorySpanExporter, lifecycle: _Lifecycle) -> Any:
    def make(mode: ContentCaptureMode = ContentCaptureMode.NONE) -> StructSDK:
        struct_langchain.unpatch()
        _patched_integrations.clear()
        sdk = StructSDK()
        sdk.init(
            ingest_key="pk-test-key",
            service_name="test-agent",
            endpoint="http://localhost:4318",
            content_capture=mode,
            auto_instrument=False,
        )
        sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))  # type: ignore[union-attr]
        sdk._tracer_provider.add_span_processor(lifecycle)  # type: ignore[union-attr]
        return sdk

    return make


class _Scripted(BaseChatModel):
    """Chat model that returns the scripted replies in order."""

    replies: list[AIMessage]
    index: int = 0

    @property
    def _llm_type(self) -> str:
        return "scripted"

    def bind_tools(self, tools: Any, **kwargs: Any) -> "_Scripted":
        return self

    def _generate(self, messages: Any, stop: Any = None, run_manager: Any = None, **kwargs: Any) -> ChatResult:
        reply = self.replies[min(self.index, len(self.replies) - 1)]
        self.index += 1
        return ChatResult(generations=[ChatGeneration(message=reply)])


def _call(name: str, call_id: str, **args: Any) -> AIMessage:
    return AIMessage("", tool_calls=[{"name": name, "args": args, "id": call_id}])


class _State(TypedDict):
    messages: Annotated[list, add_messages]


# ---------------------------------------------------------------------------
# Span helpers
# ---------------------------------------------------------------------------


def _one(exporter: InMemorySpanExporter, name: str) -> ReadableSpan:
    spans = [s for s in exporter.get_finished_spans() if s.name == name]
    assert len(spans) == 1, [s.name for s in exporter.get_finished_spans()]
    return spans[0]


def _all(exporter: InMemorySpanExporter, name: str) -> list[ReadableSpan]:
    return [s for s in exporter.get_finished_spans() if s.name == name]


def _parent_of(span: ReadableSpan) -> Optional[int]:
    return span.parent.span_id if span.parent is not None else None


def _loud_records(caplog: pytest.LogCaptureFixture) -> list[str]:
    return [
        f"{r.name}: {r.getMessage()}"
        for r in caplog.records
        if r.levelno >= logging.WARNING
        or (r.name == "opentelemetry.context" and "detach" in r.getMessage().lower())
    ]


# ---------------------------------------------------------------------------
# What the handler already covers, on real graphs
# ---------------------------------------------------------------------------


@_ASYNC_NODE_CONFIG
@pytest.mark.asyncio
@pytest.mark.parametrize("mode", ALL_MODES)
async def test_graph_subgraph_tool_and_chat_spans(
    make_sdk: Any, span_exporter: InMemorySpanExporter, mode: ContentCaptureMode
) -> None:
    make_sdk(mode)

    @tool
    def get_weather(city: str) -> str:
        """Return the weather for a city."""
        return f"rainy in {city}"

    weather = create_agent(
        _Scripted(replies=[_call("get_weather", "call_w1", city="Paris"), AIMessage("Rainy.")]),
        tools=[get_weather],
        name="weather_agent",
    )

    def plan(state: _State) -> dict[str, Any]:
        return {}

    graph = StateGraph(_State)
    graph.add_node("plan", plan)
    graph.add_node("weather", weather)
    graph.add_edge(START, "plan")
    graph.add_edge("plan", "weather")
    graph.add_edge("weather", END)
    app = graph.compile(name="trip_planner")

    await app.ainvoke(
        {"messages": [HumanMessage("Weather in Paris?")]},
        {"configurable": {"thread_id": "t-1"}},
    )

    root = _one(span_exporter, "invoke_agent trip_planner")
    sub = _one(span_exporter, "invoke_agent weather_agent")
    tool_span = _one(span_exporter, "execute_tool get_weather")
    chats = [s for s in span_exporter.get_finished_spans() if s.name.startswith("chat ")]
    assert _parent_of(sub) == root.context.span_id
    assert _parent_of(tool_span) == sub.context.span_id
    assert len(chats) == 2 and {_parent_of(c) for c in chats} == {sub.context.span_id}
    assert {s.attributes.get("gen_ai.conversation.id") for s in span_exporter.get_finished_spans()} == {"t-1"}
    # Plain function nodes are not GenAI operations: no span of their own.
    assert not [s for s in span_exporter.get_finished_spans() if s.name.split(" ")[-1] == "plan"]
    # Tool arguments are recorded in every mode but none.
    assert ("gen_ai.tool.call.arguments" in tool_span.attributes) is (mode != ContentCaptureMode.NONE)
    assert all(s.status.status_code == StatusCode.OK for s in span_exporter.get_finished_spans())


@pytest.mark.asyncio
async def test_a_failing_node_marks_the_graph_and_re_raises(
    make_sdk: Any, span_exporter: InMemorySpanExporter
) -> None:
    make_sdk()
    error = ValueError("node failed")

    def boom(state: _State) -> dict[str, Any]:
        raise error

    graph = StateGraph(_State)
    graph.add_node("boom", boom)
    graph.add_edge(START, "boom")
    graph.add_edge("boom", END)

    with pytest.raises(ValueError) as raised:
        await graph.compile(name="failing").ainvoke({"messages": []})

    assert raised.value is error
    root = _one(span_exporter, "invoke_agent failing")
    assert root.status.status_code == StatusCode.ERROR
    assert root.attributes["error.type"] == "ValueError"


# ---------------------------------------------------------------------------
# Gap 1: interrupts and Command bubble-ups are control flow, not errors
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_an_interrupt_in_a_tool_is_not_an_error_and_resume_continues_the_session(
    make_sdk: Any, span_exporter: InMemorySpanExporter
) -> None:
    make_sdk()

    @tool
    def refund(order: str) -> str:
        """Refund an order once a human approves."""
        return "refunded" if interrupt(f"Refund order {order}?") else "declined"

    agent = create_agent(
        _Scripted(replies=[_call("refund", "call_r1", order="42"), AIMessage("Refunded.")]),
        tools=[refund],
        name="billing",
        checkpointer=MemorySaver(),
    )
    config = {"configurable": {"thread_id": "thread-7"}}

    first = await agent.ainvoke({"messages": [HumanMessage("Refund order 42")]}, config)
    assert "__interrupt__" in first
    paused = _one(span_exporter, "execute_tool refund")
    assert paused.status.status_code != StatusCode.ERROR
    assert "error.type" not in paused.attributes
    assert _one(span_exporter, "invoke_agent billing").status.status_code == StatusCode.OK

    await agent.ainvoke(Command(resume=True), config)

    runs = _all(span_exporter, "invoke_agent billing")
    tools = _all(span_exporter, "execute_tool refund")
    assert len(runs) == 2 and len(tools) == 2
    assert {s.attributes["gen_ai.conversation.id"] for s in runs + tools} == {"thread-7"}
    assert all(s.status.status_code != StatusCode.ERROR for s in span_exporter.get_finished_spans())


@_ASYNC_NODE_CONFIG
@pytest.mark.asyncio
async def test_an_interrupt_in_a_node_is_not_an_error(
    make_sdk: Any, span_exporter: InMemorySpanExporter
) -> None:
    make_sdk()

    def approve(state: _State) -> dict[str, Any]:
        interrupt("Approve?")
        return {}

    graph = StateGraph(_State)
    graph.add_node("approve", approve)
    graph.add_edge(START, "approve")
    graph.add_edge("approve", END)
    app = graph.compile(name="approvals", checkpointer=MemorySaver())

    await app.ainvoke({"messages": []}, {"configurable": {"thread_id": "t-9"}})

    assert all(s.status.status_code != StatusCode.ERROR for s in span_exporter.get_finished_spans())
    assert _one(span_exporter, "invoke_agent approvals")


@pytest.mark.asyncio
async def test_a_customer_exception_named_graph_bubble_up_is_still_an_error(
    make_sdk: Any, span_exporter: InMemorySpanExporter
) -> None:
    make_sdk()

    class GraphBubbleUp(Exception):  # the customer's own class, not LangGraph's
        pass

    error = GraphBubbleUp("upstream failed")

    @tool
    def sync_orders(order: str) -> str:
        """Sync orders."""
        raise error

    with pytest.raises(GraphBubbleUp) as raised:
        await sync_orders.ainvoke({"order": "42"})

    assert raised.value is error
    failed = _one(span_exporter, "execute_tool sync_orders")
    assert failed.status.status_code == StatusCode.ERROR
    assert failed.attributes["error.type"] == "GraphBubbleUp"


@pytest.mark.asyncio
async def test_a_command_to_the_parent_graph_is_not_an_error(
    make_sdk: Any, span_exporter: InMemorySpanExporter
) -> None:
    make_sdk()

    def hand_back(state: _State) -> Command:
        return Command(goto="finish", graph=Command.PARENT)

    inner = StateGraph(_State)
    inner.add_node("hand_back", hand_back)
    inner.add_edge(START, "hand_back")
    worker = inner.compile(name="worker")

    def finish(state: _State) -> dict[str, Any]:
        return {}

    outer = StateGraph(_State)
    outer.add_node("worker", worker)
    outer.add_node("finish", finish)
    outer.add_edge(START, "worker")
    outer.add_edge("finish", END)

    await outer.compile(name="supervisor").ainvoke({"messages": []})

    assert _one(span_exporter, "invoke_agent supervisor").status.status_code == StatusCode.OK
    assert all(s.status.status_code != StatusCode.ERROR for s in span_exporter.get_finished_spans())


# ---------------------------------------------------------------------------
# Gap 2: work inside tools and nodes nests under the run
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
@pytest.mark.parametrize("asynchronous", [False, True])
async def test_spans_inside_a_tool_nest_under_its_execute_tool_span(
    make_sdk: Any, span_exporter: InMemorySpanExporter, asynchronous: bool
) -> None:
    sdk = make_sdk()
    host = sdk.get_tracer("host")

    if asynchronous:

        @tool
        async def lookup(order: str) -> str:
            """Look an order up."""
            with host.start_as_current_span("SELECT orders"):
                await asyncio.sleep(0)
            return "shipped"

    else:

        @tool
        def lookup(order: str) -> str:
            """Look an order up."""
            with host.start_as_current_span("SELECT orders"):
                pass
            return "shipped"

    agent = create_agent(
        _Scripted(replies=[_call("lookup", "call_l1", order="42"), AIMessage("Shipped.")]),
        tools=[lookup],
        name="orders",
    )
    await agent.ainvoke({"messages": [HumanMessage("Where is order 42?")]})

    tool_span = _one(span_exporter, "execute_tool lookup")
    query = _one(span_exporter, "SELECT orders")
    assert _parent_of(query) == tool_span.context.span_id
    assert query.context.trace_id == tool_span.context.trace_id
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


@pytest.mark.asyncio
async def test_no_span_stays_current_after_a_graph_with_function_nodes(
    make_sdk: Any, span_exporter: InMemorySpanExporter
) -> None:
    # LangChain starts a node's callbacks on the caller's task and ends them on
    # another, so a span held current by node callbacks would leak into the
    # caller. Node bodies therefore get no current span (Known gap).
    sdk = make_sdk()
    host = sdk.get_tracer("host")

    async def fetch(state: _State) -> dict[str, Any]:
        with host.start_as_current_span("GET /inventory"):
            await asyncio.sleep(0)
        return {}

    graph = StateGraph(_State)
    graph.add_node("fetch", fetch)
    graph.add_edge(START, "fetch")
    graph.add_edge("fetch", END)
    await graph.compile(name="inventory").ainvoke({"messages": []})

    assert _one(span_exporter, "invoke_agent inventory")
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


def test_sync_invoke_nests_tool_work(make_sdk: Any, span_exporter: InMemorySpanExporter) -> None:
    sdk = make_sdk()
    host = sdk.get_tracer("host")

    @tool
    def lookup(order: str) -> str:
        """Look an order up."""
        with host.start_as_current_span("SELECT orders"):
            return "shipped"

    agent = create_agent(
        _Scripted(replies=[_call("lookup", "call_l1", order="42"), AIMessage("Shipped.")]),
        tools=[lookup],
        name="orders",
    )
    agent.invoke({"messages": [HumanMessage("Where is order 42?")]})

    assert _parent_of(_one(span_exporter, "SELECT orders")) == _one(span_exporter, "execute_tool lookup").context.span_id
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


# ---------------------------------------------------------------------------
# Context / asyncio lifecycle and serving model
# ---------------------------------------------------------------------------


async def _until_runs_settle(timeout: float = 2.0) -> None:
    """LangGraph cancels a graph's node tasks after the consumer goes away;
    they unwind (and LangChain's callbacks fire) a few loop turns later."""
    handler = struct_langchain.get_langchain_handler()
    deadline = asyncio.get_running_loop().time() + timeout
    while handler is not None and handler._runs and asyncio.get_running_loop().time() < deadline:
        await asyncio.sleep(0.01)


async def _pumped(source: AsyncIterator[Any]) -> AsyncIterator[Any]:
    """Keepalive pattern. Run each ``__anext__`` on a new task, teardown on
    the consuming task."""
    pending: Optional["asyncio.Task[Any]"] = None
    try:
        while True:
            pending = asyncio.create_task(source.__anext__())  # type: ignore[arg-type]
            try:
                item = await pending
            except StopAsyncIteration:
                return
            pending = None
            yield item
    finally:
        if pending is not None:
            pending.cancel()
            with contextlib.suppress(BaseException):
                await pending
        await source.aclose()  # type: ignore[attr-defined]


@pytest.mark.asyncio
async def test_a_stream_pumped_across_tasks_and_abandoned_during_a_tool_logs_nothing(
    make_sdk: Any,
    span_exporter: InMemorySpanExporter,
    lifecycle: _Lifecycle,
    caplog: pytest.LogCaptureFixture,
) -> None:
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    host = sdk.get_tracer("host")
    tool_running = asyncio.Event()

    @tool
    async def lookup(order: str) -> str:
        """Look an order up."""
        with host.start_as_current_span("SELECT orders"):
            tool_running.set()
            await asyncio.Event().wait()  # still running when the stream is abandoned
        return "shipped"

    agent = create_agent(
        _Scripted(replies=[_call("lookup", "call_l1", order="42"), AIMessage("Shipped.")]),
        tools=[lookup],
        name="orders",
    )
    stream = _pumped(agent.astream({"messages": [HumanMessage("Where is order 42?")]}, stream_mode="updates"))
    async for _ in stream:  # the model's update; the tool starts next
        break
    consumer = asyncio.create_task(stream.__anext__())
    await asyncio.wait_for(tool_running.wait(), timeout=5)
    consumer.cancel()
    with contextlib.suppress(BaseException):
        await consumer
    await stream.aclose()
    await _until_runs_settle()

    assert _loud_records(caplog) == []
    assert "execute_tool lookup" in lifecycle.started.values()
    assert lifecycle.unended() == []
    assert lifecycle.ended_more_than_once() == []
    assert struct_langchain.get_langchain_handler()._runs == {}  # type: ignore[union-attr]
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


@pytest.mark.asyncio
async def test_sse_endpoint_disconnect_while_a_tool_runs(
    make_sdk: Any, lifecycle: _Lifecycle, caplog: pytest.LogCaptureFixture
) -> None:
    from fastapi import FastAPI
    from fastapi.responses import StreamingResponse

    from tests.asgi_disconnect import stream_until_disconnect

    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.EVENT_ONLY)
    host = sdk.get_tracer("host")
    tools_started = 0
    graph_finished = False

    @tool
    async def lookup(order: str) -> str:
        """Look an order up."""
        nonlocal tools_started
        tools_started += 1
        get_stream_writer()({"progress": f"looking up {order}"})
        with host.start_as_current_span("SELECT orders"):
            await asyncio.sleep(0.05)
        return "shipped"

    replies = [_call("lookup", f"call_{i}", order=str(i)) for i in range(50)] + [AIMessage("Done.")]
    agent = create_agent(_Scripted(replies=replies), tools=[lookup], name="orders")
    app = FastAPI()

    @app.get("/chat")
    async def chat() -> StreamingResponse:
        async def events() -> AsyncIterator[str]:
            nonlocal graph_finished
            async with sdk.agent(name="support", session_id="sse-1"):
                async for mode, chunk in agent.astream(
                    {"messages": [HumanMessage("go")]}, stream_mode=["updates", "custom"]
                ):
                    yield f"event: {mode}\ndata: {chunk!r}\n\n"
            graph_finished = True

        return StreamingResponse(events(), media_type="text/event-stream")

    # The first event is the model's update, the second the first tool's
    # progress: the client goes away while that tool is sleeping.
    sent = await stream_until_disconnect(app, "/chat", chunks_before_disconnect=2)
    await _until_runs_settle()

    assert sent < 100 and not graph_finished and 1 <= tools_started < 50
    assert _loud_records(caplog) == []
    assert lifecycle.unended() == []
    assert lifecycle.ended_more_than_once() == []
    assert struct_langchain.get_langchain_handler()._runs == {}  # type: ignore[union-attr]


@pytest.mark.skipif(sys.version_info < (3, 11), reason="asyncio.timeout is new in Python 3.11")
@pytest.mark.asyncio
async def test_a_tool_cancelled_under_its_caller_ends_its_span_and_restores_the_callers_context(
    make_sdk: Any, span_exporter: InMemorySpanExporter, lifecycle: _Lifecycle, caplog: pytest.LogCaptureFixture
) -> None:
    # LangChain's BaseTool.arun reports Exception and KeyboardInterrupt to the
    # callbacks, not asyncio.CancelledError: a timeout around tool.ainvoke()
    # fires neither on_tool_end nor on_tool_error.
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk()
    host = sdk.get_tracer("host")
    tool_running = asyncio.Event()

    @tool
    async def slow(order: str) -> str:
        """Takes too long."""
        tool_running.set()
        await asyncio.Event().wait()
        return "never"

    seen: dict[str, Any] = {}

    async def request() -> None:
        with host.start_as_current_span("request") as request_span:
            try:
                async with asyncio.timeout(None) as timeout:
                    seen["timeout"] = timeout
                    await slow.ainvoke({"order": "42"})
            except TimeoutError:
                seen["current"] = otel_trace.get_current_span()
                seen["request"] = request_span
                with host.start_as_current_span("fallback"):
                    pass

    task = asyncio.create_task(request())
    await asyncio.wait_for(tool_running.wait(), timeout=5)
    # Expire only after the tool entered: no wall-clock scheduling assumption.
    seen["timeout"].reschedule(asyncio.get_running_loop().time())
    await task

    assert seen["current"] is seen["request"]
    assert _parent_of(_one(span_exporter, "fallback")) == _one(span_exporter, "request").context.span_id
    cancelled = _one(span_exporter, "execute_tool slow")
    assert cancelled.status.status_code == StatusCode.ERROR
    assert cancelled.attributes["error.type"] == "CancelledError"
    assert lifecycle.unended() == []
    assert lifecycle.ended_more_than_once() == []
    assert struct_langchain.get_langchain_handler()._runs == {}  # type: ignore[union-attr]
    assert _loud_records(caplog) == []


def test_a_sync_tool_exiting_without_callbacks_restores_the_context(
    make_sdk: Any, span_exporter: InMemorySpanExporter, lifecycle: _Lifecycle
) -> None:
    # The sync path: a BaseException LangChain does not report (here
    # GeneratorExit-like SystemExit) still ends the span and restores context.
    make_sdk()

    @tool
    def stop(order: str) -> str:
        """Exits."""
        raise SystemExit(3)

    with pytest.raises(SystemExit):
        stop.invoke({"order": "42"})

    assert lifecycle.unended() == []
    assert _one(span_exporter, "execute_tool stop").attributes["error.type"] == "SystemExit"
    assert struct_langchain.get_langchain_handler()._runs == {}  # type: ignore[union-attr]
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


# ---------------------------------------------------------------------------
# Fault isolation
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_a_failing_attach_never_breaks_the_graph(
    make_sdk: Any, caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk()

    def broken(span: Any) -> Any:
        raise RuntimeError("context unavailable")

    monkeypatch.setattr("struct_sdk.core._attach_current_span", broken)

    @tool
    def lookup(order: str) -> str:
        """Look an order up."""
        return "shipped"

    def fetch(state: Any) -> dict[str, Any]:
        return {}

    agent = create_agent(
        _Scripted(replies=[_call("lookup", "call_l1", order="42"), AIMessage("Shipped.")]),
        tools=[lookup],
        name="orders",
    )
    result = await agent.ainvoke({"messages": [HumanMessage("Where is order 42?")]})

    assert result["messages"][-1].content == "Shipped."
    assert [r for r in _loud_records(caplog) if r.startswith("struct_sdk")] == []


@pytest.mark.asyncio
@pytest.mark.parametrize("cleanup_error", [RuntimeError, SystemExit])
async def test_a_failing_tool_cleanup_never_changes_the_tool_call(
    make_sdk: Any,
    caplog: pytest.LogCaptureFixture,
    monkeypatch: pytest.MonkeyPatch,
    cleanup_error: type[BaseException],
) -> None:
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk()

    def broken(*args: Any, **kwargs: Any) -> None:
        raise cleanup_error("cleanup failed")

    monkeypatch.setattr(struct_langchain.StructCallbackHandler, "_close_unreported_tool", broken)
    tool_running = asyncio.Event()

    @tool
    async def slow(order: str) -> str:
        """Takes too long."""
        tool_running.set()
        await asyncio.Event().wait()
        return "never"

    @tool
    def lookup(order: str) -> str:
        """Look an order up."""
        return "shipped"

    assert lookup.invoke({"order": "42"}) == "shipped"
    assert await lookup.ainvoke({"order": "42"}) == "shipped"

    async def caller() -> None:
        with sdk.get_tracer("host").start_as_current_span("request") as request_span:
            try:
                await slow.ainvoke({"order": "42"})
            except asyncio.CancelledError:
                assert otel_trace.get_current_span() is request_span
                raise

    task = asyncio.create_task(caller())
    await asyncio.wait_for(tool_running.wait(), timeout=5)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task

    assert [r for r in _loud_records(caplog) if r.startswith("struct_sdk")] == []


def test_unpatch_restores_the_tool_runs(make_sdk: Any) -> None:
    from langchain_core.tools import BaseTool

    make_sdk()
    assert getattr(BaseTool.__dict__["arun"], struct_langchain._STRUCT_WRAPPED, False)
    assert getattr(BaseTool.__dict__["run"], struct_langchain._STRUCT_WRAPPED, False)

    struct_langchain.unpatch()

    assert not getattr(BaseTool.__dict__["arun"], struct_langchain._STRUCT_WRAPPED, False)
    assert not getattr(BaseTool.__dict__["run"], struct_langchain._STRUCT_WRAPPED, False)


@pytest.mark.asyncio
async def test_a_tool_exception_reaches_the_caller_unchanged(
    make_sdk: Any, span_exporter: InMemorySpanExporter
) -> None:
    make_sdk()

    class PaymentDeclined(Exception):
        pass

    error = PaymentDeclined("card declined")

    @tool
    def charge(amount: int) -> str:
        """Charge the card."""
        raise error

    def run_tool(state: _State) -> dict[str, Any]:
        charge.invoke({"amount": 5})
        return {}

    graph = StateGraph(_State)
    graph.add_node("charge", run_tool)
    graph.add_edge(START, "charge")
    graph.add_edge("charge", END)

    with pytest.raises(PaymentDeclined) as raised:
        await graph.compile(name="cashier").ainvoke({"messages": []})

    assert raised.value is error
    failed = _one(span_exporter, "execute_tool charge")
    assert failed.status.status_code == StatusCode.ERROR
    assert failed.attributes["error.type"] == "PaymentDeclined"
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN
