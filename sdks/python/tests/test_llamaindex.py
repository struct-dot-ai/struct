"""LlamaIndex instrumentation — conformance, ownership, content, lifecycle and
fault-isolation tests.

Exercises REAL LlamaIndex objects: ``FunctionAgent`` workflow runs, the OpenAI
and Anthropic LLM integrations and ``FunctionTool``, with HTTP mocked at the
transport boundary (an ``httpx.MockTransport`` under the OpenAI and Anthropic
SDK clients those LLMs use).

In event modes a chat's content arrives as ONE
``gen_ai.client.inference.operation.details`` log record linked to its
``chat`` span, never as per-message events.
"""

from __future__ import annotations

import asyncio
import gc
import json
import logging
import subprocess
import sys
import textwrap
import threading
from typing import Any, AsyncIterator, Optional, Sequence

import anthropic
import httpx
import pytest
from llama_index.core.agent.workflow import FunctionAgent
from llama_index.core.base.base_retriever import BaseRetriever
from llama_index.core.instrumentation import get_dispatcher
from llama_index.core.llms import ChatMessage
from llama_index.core.schema import NodeWithScore, QueryBundle, TextNode
from llama_index.core.tools import FunctionTool
from llama_index.llms.anthropic import Anthropic
from llama_index.llms.openai import OpenAI
from opentelemetry import trace as otel_trace
from opentelemetry._logs import SeverityNumber
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from ._exporters import GenAILogExporter as InMemoryLogExporter
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExporter, SpanExportResult
from opentelemetry.trace import SpanKind, StatusCode

import struct_sdk.anthropic as struct_anthropic
import struct_sdk.llamaindex as struct_llamaindex
import struct_sdk.openai as struct_openai
from struct_sdk.core import (
    ContentCaptureMode,
    StructSDK,
    _patched_integrations,
    _pending_tool_calls,
    genai_owner,
    is_genai_suppressed,
    reset_genai,
    suppress_genai_token,
)
from tests.asgi_disconnect import stream_until_disconnect
from tests.fault_injection import ThrowingSpan, make_throwing_tracer

ALL_MODES = [
    ContentCaptureMode.NONE,
    ContentCaptureMode.EVENT_ONLY,
    ContentCaptureMode.SPAN_ONLY,
    ContentCaptureMode.SPAN_AND_EVENT,
]
OPERATION_DETAILS = "gen_ai.client.inference.operation.details"
CONTENT_KEYS = (
    "gen_ai.input.messages",
    "gen_ai.output.messages",
    "gen_ai.system_instructions",
    "gen_ai.tool.definitions",
)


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


@pytest.fixture()
def span_exporter() -> _InMemorySpanExporter:
    return _InMemorySpanExporter()


@pytest.fixture()
def log_exporter() -> InMemoryLogExporter:
    return InMemoryLogExporter()


@pytest.fixture(autouse=True)
def _restore() -> Any:
    yield
    struct_llamaindex.unpatch()
    struct_anthropic.unpatch()
    # init() also patches the installed openai client; a later test's lazy
    # stream request must not reach a patch bound to an SDK already shut down.
    struct_openai.unpatch()
    _patched_integrations.clear()


@pytest.fixture(autouse=True)
def _no_network(monkeypatch: pytest.MonkeyPatch) -> None:
    """Every model call here goes through a mock transport."""

    def deny(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("test_llamaindex reached the real network")

    monkeypatch.setattr(httpx.HTTPTransport, "handle_request", deny)
    monkeypatch.setattr(httpx.AsyncHTTPTransport, "handle_async_request", deny)


@pytest.fixture()
def make_sdk(span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter) -> Any:
    def make(mode: ContentCaptureMode = ContentCaptureMode.NONE) -> StructSDK:
        struct_llamaindex.unpatch()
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
        sdk._logger_provider.add_log_record_processor(SimpleLogRecordProcessor(log_exporter))  # type: ignore[union-attr]
        struct_llamaindex.patch(sdk)
        return sdk

    return make


# ---------------------------------------------------------------------------
# Mocked providers
# ---------------------------------------------------------------------------

_TOOL_CALL = {"id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": '{"city": "Paris"}'}}


class _OpenAI:
    """A chat-completions endpoint. ``script`` holds one assistant message per
    request; the last one repeats."""

    def __init__(self, script: Optional[list[dict[str, Any]]] = None, status_code: int = 200) -> None:
        self.script = script or [{"role": "assistant", "content": "Rainy in Paris."}]
        self.status_code = status_code
        self.requests: list[dict[str, Any]] = []
        self.suppressed_during_call: list[bool] = []
        self.release: Optional[asyncio.Event] = None
        self.entered = asyncio.Event()

    def _message(self) -> dict[str, Any]:
        return self.script[min(len(self.requests) - 1, len(self.script) - 1)]

    def _respond(self, request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content)
        self.requests.append(body)
        self.suppressed_during_call.append(is_genai_suppressed())
        if self.status_code >= 400:
            return httpx.Response(self.status_code, json={"error": {"message": "boom", "type": "server_error"}})
        message = self._message()
        finish = "tool_calls" if message.get("tool_calls") else "stop"
        usage = {
            "prompt_tokens": 50,
            "completion_tokens": 5,
            "total_tokens": 55,
            "prompt_tokens_details": {"cached_tokens": 20},
        }
        if body.get("stream"):
            delta: dict[str, Any] = {"role": "assistant"}
            if message.get("tool_calls"):
                delta["tool_calls"] = [{"index": 0, **message["tool_calls"][0]}]
            else:
                delta["content"] = message["content"]
            chunks = [
                {"choices": [{"index": 0, "delta": delta, "finish_reason": None}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]},
            ]
            # Like the API: a stream reports usage only when asked to.
            if (body.get("stream_options") or {}).get("include_usage"):
                chunks.append({"choices": [], "usage": usage})
            text = "".join(
                "data: "
                + json.dumps({"id": "chatcmpl-s", "object": "chat.completion.chunk", "created": 1, "model": "gpt-4.1-mini-2025-04-14", **c})
                + "\n\n"
                for c in chunks
            )
            return httpx.Response(200, content=(text + "data: [DONE]\n\n").encode(), headers={"content-type": "text/event-stream"})
        return httpx.Response(
            200,
            json={
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-4.1-mini-2025-04-14",
                "choices": [{"index": 0, "message": message, "finish_reason": finish}],
                "usage": usage,
            },
        )

    async def _arespond(self, request: httpx.Request) -> httpx.Response:
        self.entered.set()
        if self.release is not None:
            await self.release.wait()
        return self._respond(request)

    def llm(self, *, llm_type: type[OpenAI] = OpenAI, **kwargs: Any) -> OpenAI:
        return llm_type(
            model="gpt-4.1-mini",
            api_key="test-not-real",
            max_retries=0,
            temperature=0.3,
            max_tokens=64,
            http_client=httpx.Client(transport=httpx.MockTransport(self._respond)),
            async_http_client=httpx.AsyncClient(transport=httpx.MockTransport(self._arespond)),
            **kwargs,
        )


class _Anthropic:
    """An Anthropic Messages endpoint under the anthropic SDK (which Struct also patches)."""

    def __init__(self, thinking: Optional[str] = None) -> None:
        self.requests: list[dict[str, Any]] = []
        self.suppressed_during_call: list[bool] = []
        self.thinking = thinking

    def _respond(self, request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content)
        self.requests.append(body)
        self.suppressed_during_call.append(is_genai_suppressed())
        usage = {"input_tokens": 10, "output_tokens": 7, "cache_read_input_tokens": 30, "cache_creation_input_tokens": 5}
        message = {
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-5-20261001",
            "content": (
                [{"type": "thinking", "thinking": self.thinking, "signature": "sig"}] if self.thinking else []
            )
            + [{"type": "text", "text": "Rainy."}],
            "stop_reason": "end_turn",
            "stop_sequence": None,
            "usage": usage,
        }
        if not body.get("stream"):
            return httpx.Response(200, json=message)
        events = [
            ("message_start", {"type": "message_start", "message": {**message, "content": [], "stop_reason": None, "usage": {**usage, "output_tokens": 1}}}),
            ("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            ("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Rainy."}}),
            ("content_block_stop", {"type": "content_block_stop", "index": 0}),
            # The API's message_delta carries the cumulative usage, cache counts included.
            ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": usage}),
            ("message_stop", {"type": "message_stop"}),
        ]
        text = "".join(f"event: {name}\ndata: {json.dumps(data)}\n\n" for name, data in events)
        return httpx.Response(200, content=text.encode(), headers={"content-type": "text/event-stream"})

    def llm(self, **kwargs: Any) -> Anthropic:
        llm = Anthropic(model="claude-sonnet-5", api_key="test-not-real", max_tokens=50, temperature=0.2, **kwargs)
        llm._client = anthropic.Anthropic(
            api_key="test-not-real", max_retries=0, http_client=httpx.Client(transport=httpx.MockTransport(self._respond))
        )

        async def arespond(request: httpx.Request) -> httpx.Response:
            return self._respond(request)

        llm._aclient = anthropic.AsyncAnthropic(
            api_key="test-not-real",
            max_retries=0,
            http_client=httpx.AsyncClient(transport=httpx.MockTransport(arespond)),
        )
        return llm


def get_weather(city: str) -> str:
    """Current weather for a city."""
    return f"14C and raining in {city}"


# LlamaIndex drops stream_options from non-streamed requests itself.
_STREAM_USAGE = {"stream_options": {"include_usage": True}}


def _agent(api: _OpenAI, streaming: bool = True, tools: Optional[list[Any]] = None) -> FunctionAgent:
    return FunctionAgent(
        name="weather",
        description="Answers weather questions.",
        system_prompt="Be brief.",
        tools=tools if tools is not None else [FunctionTool.from_defaults(get_weather)],
        llm=api.llm(additional_kwargs=_STREAM_USAGE),
        streaming=streaming,
    )


def _tool_then_answer() -> _OpenAI:
    return _OpenAI(
        script=[
            {"role": "assistant", "content": None, "tool_calls": [_TOOL_CALL]},
            {"role": "assistant", "content": "Rainy in Paris."},
        ]
    )


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def _spans(exporter: _InMemorySpanExporter, prefix: str) -> list[ReadableSpan]:
    return [s for s in exporter.get_finished_spans() if s.name.startswith(prefix)]


def _one(exporter: _InMemorySpanExporter, prefix: str) -> ReadableSpan:
    spans = _spans(exporter, prefix)
    assert len(spans) == 1, [s.name for s in exporter.get_finished_spans()]
    return spans[0]


def _plain(value: Any) -> Any:
    """OTel stores sequence attribute values as tuples; compare them as lists."""
    if isinstance(value, (list, tuple)):
        return [_plain(v) for v in value]
    if isinstance(value, dict):
        return {k: _plain(v) for k, v in value.items()}
    return value


def _call_detail(log_exporter: InMemoryLogExporter, span: ReadableSpan) -> dict[str, Any]:
    """The ONE ``operation.details`` record of the call ``span`` records.

    Asserts every log record is an operation.details record (no per-message
    ``gen_ai.*.message`` / ``gen_ai.choice`` events), exactly one is linked to
    ``span``, it was written when the span ended, and its content is
    structured. Returns its attributes, sequences as lists.
    """
    records = [r.log_record for r in log_exporter.get_finished_logs()]
    assert all(r.body == OPERATION_DETAILS for r in records), [r.body for r in records]
    linked = [r for r in records if r.span_id == span.context.span_id]
    assert len(linked) == 1, f"expected one operation.details record for the call, got {len(linked)}"
    record = linked[0]
    assert record.trace_id == span.context.trace_id
    assert record.timestamp == span.end_time
    assert record.severity_number == SeverityNumber.DEBUG
    raw = dict(record.attributes or {})
    assert raw["event.name"] == OPERATION_DETAILS
    for key in CONTENT_KEYS:
        if key in raw:
            assert isinstance(raw[key], (list, tuple)), f"{key} is not structured"
    return {k: _plain(v) for k, v in raw.items()}


def _one_record_per_chat(log_exporter: InMemoryLogExporter, span_exporter: _InMemorySpanExporter) -> None:
    """Every log record belongs to a LlamaIndex ``chat`` span, one per chat span."""
    chats = _spans(span_exporter, "chat")
    records = log_exporter.get_finished_logs()
    assert len(records) == len(chats), ([r.log_record.body for r in records], [c.name for c in chats])
    for chat in chats:
        _call_detail(log_exporter, chat)


def _loud_records(caplog: pytest.LogCaptureFixture) -> list[str]:
    return [
        f"{r.name}: {r.getMessage()}"
        for r in caplog.records
        if (r.levelno >= logging.WARNING and r.name.startswith(("struct_sdk", "opentelemetry")))
        or (r.name == "opentelemetry.context" and "detach" in r.getMessage().lower())
    ]


def _version(package: str) -> tuple[int, ...]:
    from importlib.metadata import version

    return tuple(int(p) for p in version(package).split(".")[:2] if p.isdigit())


def _assert_no_state() -> None:
    assert struct_llamaindex._open_state() == {}


# ---------------------------------------------------------------------------
# Semconv conformance
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
@pytest.mark.parametrize("streaming", [True, False])
async def test_function_agent_run_is_an_agent_tree(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, streaming: bool
) -> None:
    make_sdk()
    api = _tool_then_answer()
    result = await _agent(api, streaming=streaming).run(user_msg="Weather in Paris?")

    assert "Rainy in Paris." in str(result)
    agent = _one(span_exporter, "invoke_agent")
    chats = sorted(_spans(span_exporter, "chat"), key=lambda s: s.start_time or 0)
    tool = _one(span_exporter, "execute_tool")
    assert agent.name == "invoke_agent weather"
    assert agent.kind == SpanKind.INTERNAL
    assert agent.attributes["gen_ai.operation.name"] == "invoke_agent"
    assert agent.attributes["gen_ai.agent.name"] == "weather"
    assert agent.attributes["gen_ai.provider.name"] == "openai"
    assert len(chats) == 2
    for chat in chats:
        assert chat.name == "chat gpt-4.1-mini"
        assert chat.kind == SpanKind.CLIENT
        assert chat.parent is not None and chat.parent.span_id == agent.context.span_id
        assert chat.context.trace_id == agent.context.trace_id
        attrs = chat.attributes
        assert attrs["gen_ai.operation.name"] == "chat"
        assert attrs["gen_ai.provider.name"] == "openai"
        assert attrs["gen_ai.request.model"] == "gpt-4.1-mini"
        assert attrs["gen_ai.request.temperature"] == 0.3
        assert attrs["gen_ai.request.max_tokens"] == 64
        assert attrs["gen_ai.usage.input_tokens"] == 50
        assert attrs["gen_ai.usage.cache_read.input_tokens"] == 20
        assert attrs["gen_ai.usage.output_tokens"] == 5
    assert chats[0].attributes["gen_ai.response.finish_reasons"] == ("tool_calls",)
    assert chats[1].attributes["gen_ai.response.finish_reasons"] == ("stop",)
    assert tool.name == "execute_tool get_weather"
    assert tool.parent is not None and tool.parent.span_id == agent.context.span_id
    assert tool.attributes["gen_ai.operation.name"] == "execute_tool"
    assert tool.attributes["gen_ai.tool.name"] == "get_weather"
    assert tool.attributes["gen_ai.tool.call.id"] == "call_1"
    assert all(s.status.status_code != StatusCode.ERROR for s in span_exporter.get_finished_spans())
    _assert_no_state()


def test_an_openai_stream_has_usage_only_when_the_request_asks_for_it(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    messages = [ChatMessage(role="user", content="hi")]
    list(_OpenAI().llm().stream_chat(messages))
    list(_OpenAI().llm(additional_kwargs=_STREAM_USAGE).stream_chat(messages))

    plain, asked = sorted(_spans(span_exporter, "chat"), key=lambda s: s.start_time or 0)
    assert "gen_ai.usage.input_tokens" not in plain.attributes
    assert plain.attributes["gen_ai.response.finish_reasons"] == ("stop",)
    assert asked.attributes["gen_ai.usage.input_tokens"] == 50
    assert asked.attributes["gen_ai.usage.output_tokens"] == 5
    _assert_no_state()


@pytest.mark.asyncio
async def test_an_agent_workflow_run_is_one_agent_named_by_its_root(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    from llama_index.core.agent.workflow import AgentWorkflow

    make_sdk()
    workflow = AgentWorkflow(agents=[_agent(_tool_then_answer())], root_agent="weather")
    result = await workflow.run(user_msg="Weather in Paris?")

    assert "Rainy in Paris." in str(result)
    agent = _one(span_exporter, "invoke_agent")
    assert agent.name == "invoke_agent weather"
    children = _spans(span_exporter, "chat") + _spans(span_exporter, "execute_tool")
    assert len(children) == 3
    assert all(s.parent is not None and s.parent.span_id == agent.context.span_id for s in children)
    assert _one(span_exporter, "execute_tool").attributes["gen_ai.tool.call.id"] == "call_1"
    _assert_no_state()


@pytest.mark.asyncio
async def test_run_inside_struct_agent_nests_and_takes_the_session(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    sdk = make_sdk()
    async with sdk.agent(name="support", session_id="sess-li"):
        await _agent(_tool_then_answer()).run(user_msg="Weather in Paris?")

    support = _one(span_exporter, "invoke_agent support")
    weather = _one(span_exporter, "invoke_agent weather")
    assert weather.parent is not None and weather.parent.span_id == support.context.span_id
    for span in _spans(span_exporter, ""):
        assert span.attributes.get("gen_ai.conversation.id") == "sess-li", span.name


@pytest.mark.parametrize("asynchronous", [False, True])
def test_a_direct_llm_chat_is_one_chat_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, asynchronous: bool
) -> None:
    sdk = make_sdk()
    llm = _OpenAI().llm()
    messages = [ChatMessage(role="user", content="hi")]
    with sdk.get_tracer("host").start_as_current_span("host") as host:
        if asynchronous:
            response = asyncio.run(llm.achat(messages))
        else:
            response = llm.chat(messages)

    assert response.message.content == "Rainy in Paris."
    chat = _one(span_exporter, "chat")
    assert chat.parent is not None and chat.parent.span_id == host.get_span_context().span_id
    assert chat.attributes["gen_ai.response.id"] == "chatcmpl-1"
    assert chat.attributes["gen_ai.response.model"] == "gpt-4.1-mini-2025-04-14"
    _assert_no_state()


@pytest.mark.parametrize("streaming", [False, True])
def test_anthropic_llm_owns_its_call_and_counts_cache_tokens(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, streaming: bool
) -> None:
    sdk = make_sdk()
    struct_anthropic.patch(sdk)
    api = _Anthropic()
    llm = api.llm()
    messages = [ChatMessage(role="system", content="Be brief."), ChatMessage(role="user", content="hi")]
    if streaming:
        text = "".join(chunk.delta or "" for chunk in llm.stream_chat(messages))
    else:
        text = llm.chat(messages).message.content or ""

    assert text == "Rainy."
    # The anthropic SDK call ran with the key held: Struct's Anthropic patch
    # added no second chat span.
    assert api.suppressed_during_call == [True]
    chat = _one(span_exporter, "chat")
    assert chat.instrumentation_scope is not None and chat.instrumentation_scope.name == "struct-sdk-llamaindex"
    attrs = chat.attributes
    if streaming and _version("llama-index-llms-anthropic") < (0, 9):
        # Before 0.9 its stream hands LlamaIndex no usage at all.
        assert "gen_ai.usage.input_tokens" not in attrs
        return
    assert attrs["gen_ai.provider.name"] == "anthropic"
    assert attrs["gen_ai.request.model"] == "claude-sonnet-5"
    assert attrs["gen_ai.request.temperature"] == 0.2
    # Anthropic's input_tokens excludes the cache: 10 + 30 + 5.
    assert attrs["gen_ai.usage.input_tokens"] == 45
    assert attrs["gen_ai.usage.cache_read.input_tokens"] == 30
    assert attrs["gen_ai.usage.cache_creation.input_tokens"] == 5
    assert attrs["gen_ai.usage.output_tokens"] == 7
    assert attrs["gen_ai.response.finish_reasons"] == ("end_turn",)
    assert not is_genai_suppressed()
    _assert_no_state()


def test_a_retriever_is_a_retrieval_span(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    class Docs(BaseRetriever):
        similarity_top_k = 2

        def _retrieve(self, query_bundle: QueryBundle) -> list[NodeWithScore]:
            return [
                NodeWithScore(node=TextNode(text="a", id_="doc-a"), score=1.0),
                NodeWithScore(node=TextNode(text="b", id_="doc-b"), score=0.5),
            ]

    make_sdk(ContentCaptureMode.SPAN_ONLY)
    assert len(Docs().retrieve("rain in Paris")) == 2

    span = _one(span_exporter, "retrieval")
    assert span.name == "retrieval Docs"
    assert span.kind == SpanKind.CLIENT
    assert span.attributes["gen_ai.operation.name"] == "retrieval"
    assert span.attributes["gen_ai.data_source.id"] == "Docs"
    assert span.attributes["gen_ai.retrieval.top_k"] == 2
    assert span.attributes["struct.retrieval.document_count"] == 2
    assert json.loads(span.attributes["gen_ai.retrieval.documents"]) == [
        {"id": "doc-a", "score": 1.0},
        {"id": "doc-b", "score": 0.5},
    ]
    assert span.attributes["gen_ai.retrieval.query.text"] == "rain in Paris"
    _assert_no_state()


def test_retrieval_documents_and_query_are_content(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    class Docs(BaseRetriever):
        def _retrieve(self, query_bundle: QueryBundle) -> list[NodeWithScore]:
            return [NodeWithScore(node=TextNode(text="a", id_="doc-a"), score=1.0)]

    make_sdk(ContentCaptureMode.NONE)
    Docs().retrieve("rain in Paris")

    span = _one(span_exporter, "retrieval")
    assert span.attributes["struct.retrieval.document_count"] == 1
    assert "gen_ai.retrieval.documents" not in span.attributes
    assert "gen_ai.retrieval.query.text" not in span.attributes


# ---------------------------------------------------------------------------
# Content capture — every mode explicitly
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", ALL_MODES)
async def test_content_follows_the_capture_mode(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    make_sdk(mode)
    await _agent(_tool_then_answer(), streaming=False).run(user_msg="Weather in Paris?")

    events_on = mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    span_on = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    agent = _one(span_exporter, "invoke_agent")
    first, second = sorted(_spans(span_exporter, "chat"), key=lambda s: s.start_time or 0)
    tool = _one(span_exporter, "execute_tool")

    # Usage and structure are never content.
    assert first.attributes["gen_ai.usage.input_tokens"] == 50
    assert tool.attributes["gen_ai.tool.call.id"] == "call_1"

    def check(content: dict[str, Any], follow_up: dict[str, Any]) -> None:
        """The two calls' content, as span JSON or as the call's record."""
        inputs = content["gen_ai.input.messages"]
        # System messages are chat history: they stay in the input messages.
        assert [m["role"] for m in inputs] == ["system", "user"]
        assert inputs[1]["parts"] == [{"type": "text", "content": "Weather in Paris?"}]
        assert content["gen_ai.output.messages"] == [
            {
                "role": "assistant",
                "parts": [{"type": "tool_call", "id": "call_1", "name": "get_weather", "arguments": {"city": "Paris"}}],
                "finish_reason": "tool_calls",
            }
        ]
        definitions = content["gen_ai.tool.definitions"]
        assert [(d["type"], d["name"]) for d in definitions] == [("function", "get_weather")]
        assert "function" not in definitions[0]
        assert definitions[0]["parameters"]["properties"]["city"]["type"] == "string"
        roles = [m["role"] for m in follow_up["gen_ai.input.messages"]]
        assert roles == ["system", "user", "assistant", "tool"]
        response = follow_up["gen_ai.input.messages"][3]["parts"][0]
        assert (response["type"], response["id"]) == ("tool_call_response", "call_1")
        assert follow_up["gen_ai.output.messages"] == [
            {"role": "assistant", "parts": [{"type": "text", "content": "Rainy in Paris."}], "finish_reason": "stop"}
        ]
        for call in (content, follow_up):
            assert "gen_ai.system_instructions" not in call

    def span_content(span: ReadableSpan) -> dict[str, Any]:
        return {k: json.loads(v) for k, v in span.attributes.items() if k in CONTENT_KEYS}

    if span_on:
        check(span_content(first), span_content(second))
    else:
        for span in (first, second):
            for key in CONTENT_KEYS:
                assert key not in span.attributes

    if events_on:
        # One operation.details record per model call, linked to its chat span
        # and written when it ends; the skeleton comes from the span.
        records = [_call_detail(log_exporter, first), _call_detail(log_exporter, second)]
        assert len(log_exporter.get_finished_logs()) == 2
        check(*records)
        assert "gen_ai.tool.definitions" in records[1]
        for record, span in zip(records, (first, second)):
            assert record["gen_ai.operation.name"] == "chat"
            assert record["gen_ai.provider.name"] == "openai"
            assert record["gen_ai.request.model"] == "gpt-4.1-mini"
            assert record["gen_ai.response.model"] == "gpt-4.1-mini-2025-04-14"
            assert record["gen_ai.response.finish_reasons"] == list(span.attributes["gen_ai.response.finish_reasons"])
            assert record["gen_ai.usage.input_tokens"] == 50
            assert record["gen_ai.usage.cache_read.input_tokens"] == 20
    else:
        assert log_exporter.get_finished_logs() == ()

    captured = events_on or span_on
    assert ("gen_ai.tool.call.arguments" in tool.attributes) == captured
    assert ("gen_ai.tool.call.result" in tool.attributes) == captured
    if captured:
        assert json.loads(tool.attributes["gen_ai.tool.call.arguments"]) == {"city": "Paris"}
        assert json.loads(tool.attributes["gen_ai.tool.call.result"]) == "14C and raining in Paris"
    # The prompt preview on the agent span is content too.
    assert ("gen_ai.input.messages" in agent.attributes) == captured


@pytest.mark.parametrize("mode", ALL_MODES)
def test_images_map_and_thinking_never_leaves(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    types_module = pytest.importorskip("llama_index.core.base.llms.types")
    if not hasattr(types_module, "ThinkingBlock"):
        pytest.skip("this llama-index-core has no ThinkingBlock")
    from llama_index.core.base.llms.types import ImageBlock, TextBlock, ThinkingBlock

    sdk = make_sdk(mode)
    struct_anthropic.patch(sdk)
    history = [
        ChatMessage(role="user", blocks=[TextBlock(text="What is this?"), ImageBlock(url="https://example.com/cat.png")]),
        ChatMessage(role="assistant", blocks=[ThinkingBlock(content="secret plan A"), TextBlock(text="A cat.")]),
        ChatMessage(role="user", content="And the weather?"),
    ]
    # OpenAI sends the image URL as is; Anthropic answers with a thinking block.
    _OpenAI().llm().chat(history)
    assert _Anthropic(thinking="secret plan B").llm().chat([ChatMessage(role="user", content="hi")]).message.content == "Rainy."

    chats = {c.attributes["gen_ai.provider.name"]: c for c in _spans(span_exporter, "chat")}
    exported = json.dumps([dict(c.attributes) for c in chats.values()]) + json.dumps(
        [dict(r.log_record.attributes or {}) for r in log_exporter.get_finished_logs()]
    )
    assert "secret plan" not in exported
    span_on = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    events_on = mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    image = {"type": "uri", "modality": "image", "uri": "https://example.com/cat.png"}
    if span_on:
        inputs = json.loads(chats["openai"].attributes["gen_ai.input.messages"])
        assert inputs[0]["parts"] == [{"type": "text", "content": "What is this?"}, image]
        assert inputs[1]["parts"] == [{"type": "text", "content": "A cat."}]
        output = json.loads(chats["anthropic"].attributes["gen_ai.output.messages"])
        assert output[0]["parts"] == [{"type": "text", "content": "Rainy."}]
    else:
        assert all("gen_ai.input.messages" not in c.attributes for c in chats.values())
    if events_on:
        assert _call_detail(log_exporter, chats["openai"])["gen_ai.input.messages"][0]["parts"][1] == image
        assert _call_detail(log_exporter, chats["anthropic"])["gen_ai.output.messages"] == [
            {"role": "assistant", "parts": [{"type": "text", "content": "Rainy."}], "finish_reason": "stop"}
        ]
        # Struct's Anthropic patch underneath wrote nothing of its own.
        assert len(log_exporter.get_finished_logs()) == 2
    else:
        assert log_exporter.get_finished_logs() == ()


@pytest.mark.asyncio
@pytest.mark.parametrize("asynchronous", [False, True])
async def test_a_streamed_chat_writes_its_one_record_when_the_stream_ends(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, asynchronous: bool
) -> None:
    """A stream's answer comes from LlamaIndex's end event and is recorded before
    its chat span ends: one record per call, with the streamed output. Struct's
    Anthropic patch underneath adds no record of its own."""
    sdk = make_sdk(ContentCaptureMode.EVENT_ONLY)
    struct_anthropic.patch(sdk)
    messages = [ChatMessage(role="system", content="Be brief."), ChatMessage(role="user", content="hi")]
    for llm in (_OpenAI().llm(additional_kwargs=_STREAM_USAGE), _Anthropic().llm()):
        if asynchronous:
            stream = await llm.astream_chat(messages)
            async for _ in stream:
                pass
        else:
            for _ in llm.stream_chat(messages):
                pass

    chats = {c.attributes["gen_ai.provider.name"]: c for c in _spans(span_exporter, "chat")}
    assert set(chats) == {"openai", "anthropic"}
    assert len(log_exporter.get_finished_logs()) == 2
    for provider, answer in (("openai", "Rainy in Paris."), ("anthropic", "Rainy.")):
        detail = _call_detail(log_exporter, chats[provider])
        assert detail["gen_ai.provider.name"] == provider
        assert detail["gen_ai.input.messages"] == [
            {"role": "system", "parts": [{"type": "text", "content": "Be brief."}]},
            {"role": "user", "parts": [{"type": "text", "content": "hi"}]},
        ]
        assert detail["gen_ai.output.messages"] == [
            {"role": "assistant", "parts": [{"type": "text", "content": answer}], "finish_reason": "stop"}
        ]
    assert not is_genai_suppressed()
    _assert_no_state()


def test_no_content_work_without_capture_and_tool_ids_still_link(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch
) -> None:
    parsed: list[Any] = []
    serialized: list[Any] = []
    real = struct_llamaindex._arguments_value
    monkeypatch.setattr(struct_llamaindex, "_arguments_value", lambda raw: parsed.append(raw) or real(raw))
    monkeypatch.setattr(struct_llamaindex, "truncate_and_serialize", lambda value: serialized.append(value) or "[]")

    sdk = make_sdk(ContentCaptureMode.NONE)
    history = [
        ChatMessage(role="user", content="Weather in Paris?"),
        ChatMessage(role="assistant", content=None, additional_kwargs={"tool_calls": [_TOOL_CALL]}),
        ChatMessage(role="tool", content="14C and raining", additional_kwargs={"tool_call_id": "call_1"}),
    ]
    with sdk.agent(name="planner"):
        _OpenAI(script=[{"role": "assistant", "content": None, "tool_calls": [_TOOL_CALL]}]).llm().chat(history)
        # The answer's tool-call name and id are structural: queued for struct.tool().
        assert _pending_tool_calls.get() == {"get_weather": ["call_1"]}

    assert parsed == []  # neither the history's nor the answer's arguments
    assert serialized == []  # no message content built
    chat = _one(span_exporter, "chat")
    assert chat.attributes["struct.input.message_count"] == 3
    assert chat.attributes["gen_ai.response.finish_reasons"] == ("tool_calls",)


def test_structured_tool_results_are_json(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    def lookup(city: str) -> dict[str, Any]:
        """Lookup."""
        return {"answer": 42, "city": city}

    make_sdk(ContentCaptureMode.SPAN_ONLY)
    FunctionTool.from_defaults(lookup).call(city="Paris")
    tool = _one(span_exporter, "execute_tool lookup")
    assert json.loads(tool.attributes["gen_ai.tool.call.result"]) == {"answer": 42, "city": "Paris"}


def test_the_recorded_settings_are_the_ones_sent(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk()
    hi = [ChatMessage(role="user", content="hi")]
    # OpenAI: additional_kwargs win over everything.
    openai_api = _OpenAI()
    openai_api.llm(additional_kwargs={"temperature": 0.8, "max_tokens": 33, "top_p": 0.2}).chat(hi)
    # OpenAI: the call's temperature wins over the instance's, the instance's max_tokens over the call's.
    openai_call = _OpenAI()
    openai_call.llm(additional_kwargs={"top_p": 0.4}).chat(hi, temperature=0.9, max_tokens=10)
    # Anthropic: the call's kwargs win over additional_kwargs, which win over the instance.
    anthropic_api = _Anthropic()
    anthropic_api.llm(additional_kwargs={"temperature": 0.5, "top_p": 0.9, "top_k": 7}).chat(hi, temperature=0.7)

    bodies = [openai_api.requests[0], openai_call.requests[0], anthropic_api.requests[0]]
    assert [(b["temperature"], b["max_tokens"], b["top_p"]) for b in bodies] == [(0.8, 33, 0.2), (0.9, 64, 0.4), (0.7, 50, 0.9)]
    assert bodies[2]["top_k"] == 7
    chats = sorted(_spans(span_exporter, "chat"), key=lambda s: s.start_time or 0)
    assert len(chats) == 3
    for chat, body in zip(chats, bodies):
        assert chat.attributes["gen_ai.request.temperature"] == body["temperature"]
        assert chat.attributes["gen_ai.request.max_tokens"] == body["max_tokens"]
        assert chat.attributes["gen_ai.request.top_p"] == body["top_p"]
        if "top_k" in body:
            assert chat.attributes["gen_ai.request.top_k"] == body["top_k"]


@pytest.mark.asyncio
async def test_an_apps_llm_subclass_keeps_its_provider(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    class CustomOpenAI(OpenAI):
        pass

    make_sdk()
    api = _tool_then_answer()
    base = api.llm(additional_kwargs=_STREAM_USAGE)
    llm = CustomOpenAI(**{k: getattr(base, k) for k in ("model", "api_key", "max_retries", "temperature", "max_tokens")},
                       additional_kwargs=_STREAM_USAGE, http_client=base._http_client, async_http_client=base._async_http_client)
    agent = FunctionAgent(name="weather", tools=[FunctionTool.from_defaults(get_weather)], llm=llm, streaming=False)
    await agent.run(user_msg="Weather in Paris?")

    assert {s.attributes["gen_ai.provider.name"] for s in _spans(span_exporter, "chat")} == {"openai"}
    assert _one(span_exporter, "invoke_agent").attributes["gen_ai.provider.name"] == "openai"


@pytest.mark.asyncio
async def test_executed_tool_calls_leave_no_queued_ids(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    """The run executes the model's tool calls itself: their ids are spent, and a
    later manual ``struct.tool()`` with the same name links to nothing."""
    sdk = make_sdk()
    async with sdk.agent(name="support"):
        for _ in range(3):
            await _agent(_tool_then_answer()).run(user_msg="Weather in Paris?")
        assert not any((_pending_tool_calls.get() or {}).values())
        with sdk.tool(name="get_weather"):
            pass

    tools = _spans(span_exporter, "execute_tool get_weather")
    assert len(tools) == 4
    manual = [t for t in tools if t.instrumentation_scope.name != "struct-sdk-llamaindex"]
    assert len(manual) == 1 and "gen_ai.tool.call.id" not in manual[0].attributes
    assert [t.attributes["gen_ai.tool.call.id"] for t in tools if t not in manual] == ["call_1"] * 3


# ---------------------------------------------------------------------------
# Owner per span
# ---------------------------------------------------------------------------


def test_a_framework_that_owns_the_call_suppresses_the_chat_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    api = _OpenAI()
    pair = suppress_genai_token()
    try:
        response = api.llm().chat([ChatMessage(role="user", content="hi")])
    finally:
        reset_genai(pair)
    assert response.message.content == "Rainy in Paris."
    assert len(api.requests) == 1
    assert _spans(span_exporter, "chat") == []
    _assert_no_state()


def test_the_key_is_held_only_while_the_llm_call_runs(make_sdk: Any) -> None:
    make_sdk()
    api = _OpenAI()
    llm = api.llm()
    llm.chat([ChatMessage(role="user", content="hi")])
    assert api.suppressed_during_call == [True]
    # LlamaIndex's OpenAI stream opens its request lazily, while the caller
    # iterates: after the LLM method returned and the window closed. The key is
    # held again for each step of the stream, so that request sees it too.
    chunks = list(llm.stream_chat([ChatMessage(role="user", content="hi")]))
    assert chunks[-1].message.content == "Rainy in Paris."
    assert api.suppressed_during_call == [True, True]
    assert not is_genai_suppressed()
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


# ---------------------------------------------------------------------------
# Errors, control flow and fault isolation
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_a_failing_tool_marks_its_span_and_the_run_goes_on(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    def get_weather(city: str) -> str:
        """Current weather for a city."""
        raise ValueError("weather service down")

    make_sdk()
    result = await _agent(_tool_then_answer(), tools=[FunctionTool.from_defaults(get_weather)]).run(
        user_msg="Weather in Paris?"
    )
    assert "Rainy in Paris." in str(result)
    tool = _one(span_exporter, "execute_tool")
    assert tool.status.status_code == StatusCode.ERROR
    assert tool.attributes["error.type"] == "ValueError"
    assert _one(span_exporter, "invoke_agent").status.status_code != StatusCode.ERROR
    _assert_no_state()


def test_a_direct_tool_call_raises_the_same_exception(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    boom = RuntimeError("down")

    def lookup(city: str) -> str:
        """Lookup."""
        raise boom

    make_sdk()
    with pytest.raises(RuntimeError) as caught:
        FunctionTool.from_defaults(lookup).call(city="Paris")
    assert caught.value is boom
    assert _one(span_exporter, "execute_tool lookup").status.status_code == StatusCode.ERROR
    _assert_no_state()


def test_an_llm_error_re_raises_and_marks_the_chat(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter
) -> None:
    make_sdk(ContentCaptureMode.EVENT_ONLY)
    with pytest.raises(openai_error()):
        _OpenAI(status_code=500).llm().chat([ChatMessage(role="user", content="hi")])
    chat = _one(span_exporter, "chat")
    assert chat.status.status_code == StatusCode.ERROR
    assert chat.attributes["error.type"] == "InternalServerError"
    # The call's record still carries what was sent, and the error; no output.
    detail = _call_detail(log_exporter, chat)
    assert detail["error.type"] == "InternalServerError"
    assert detail["gen_ai.input.messages"] == [{"role": "user", "parts": [{"type": "text", "content": "hi"}]}]
    assert "gen_ai.output.messages" not in detail
    assert not is_genai_suppressed()
    _assert_no_state()


def openai_error() -> type[BaseException]:
    import openai

    return openai.InternalServerError


@pytest.mark.parametrize("method", ["set_attribute", "set_status", "end"])
def test_broken_spans_never_break_the_run(
    make_sdk: Any, caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch, method: str
) -> None:
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    struct_llamaindex.unpatch()
    real = sdk.get_tracer
    monkeypatch.setattr(
        sdk, "get_tracer", lambda name="struct-sdk": make_throwing_tracer(real(name), lambda s: ThrowingSpan(s, method))
    )
    struct_llamaindex.patch(sdk)

    async def run() -> Any:
        return await _agent(_tool_then_answer()).run(user_msg="Weather in Paris?")

    assert "Rainy in Paris." in str(asyncio.run(run()))
    assert _loud_records(caplog) == []
    assert not is_genai_suppressed()
    _assert_no_state()


def test_unexpected_events_and_hostile_payloads_never_break_anything(
    make_sdk: Any, caplog: pytest.LogCaptureFixture
) -> None:
    from llama_index.core.instrumentation.events.llm import LLMChatEndEvent, LLMChatStartEvent

    caplog.set_level(logging.DEBUG)
    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    dispatcher = get_dispatcher()
    # Events for spans Struct never saw, with payloads that do not parse.
    dispatcher.event(LLMChatStartEvent(messages=[], additional_kwargs={"tools": object()}, model_dict={}, span_id="Nope.chat-1"))
    dispatcher.event(LLMChatEndEvent(messages=[], response=None, span_id="Nope.chat-1"))
    dispatcher.event(LLMChatEndEvent(messages=[], response=None, span_id=None))

    message = ChatMessage(role="user", content="hi")
    message.additional_kwargs["tool_call_id"] = 12345
    response = _OpenAI().llm().chat([message, ChatMessage(role="tool", content=None)])
    assert response.message.content == "Rainy in Paris."
    assert _loud_records(caplog) == []
    assert not is_genai_suppressed()
    _assert_no_state()


# ---------------------------------------------------------------------------
# Activation
# ---------------------------------------------------------------------------


def test_patch_registers_one_handler_and_unpatch_removes_it(make_sdk: Any) -> None:
    dispatcher = get_dispatcher()
    sdk = make_sdk()
    struct_llamaindex.patch(sdk)
    ours = [h for h in dispatcher.span_handlers if isinstance(h, struct_llamaindex.StructSpanHandler)]
    assert len(ours) == 1
    assert sum(isinstance(h, struct_llamaindex.StructEventHandler) for h in dispatcher.event_handlers) == 1

    struct_llamaindex.unpatch()
    assert not any(isinstance(h, struct_llamaindex.StructSpanHandler) for h in dispatcher.span_handlers)
    assert not any(isinstance(h, struct_llamaindex.StructEventHandler) for h in dispatcher.event_handlers)


def test_struct_init_auto_instruments_llamaindex() -> None:
    _patched_integrations.clear()
    struct_llamaindex.unpatch()
    sdk = StructSDK()
    sdk.init(ingest_key="pk-test-key", endpoint="http://localhost:4318", content_capture=ContentCaptureMode.NONE)
    assert "llama_index" in _patched_integrations
    assert any(isinstance(h, struct_llamaindex.StructSpanHandler) for h in get_dispatcher().span_handlers)


# ---------------------------------------------------------------------------
# Context / asyncio lifecycle and serving model
# ---------------------------------------------------------------------------


def test_spans_inside_a_tool_nest_under_execute_tool(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    sdk = make_sdk()
    tracer = sdk.get_tracer("host")

    def lookup(city: str) -> str:
        """Lookup."""
        with tracer.start_as_current_span("db query"):
            return "rainy"

    FunctionTool.from_defaults(lookup).call(city="Paris")
    tool = _one(span_exporter, "execute_tool lookup")
    inner = _one(span_exporter, "db query")
    assert inner.parent is not None and inner.parent.span_id == tool.context.span_id
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


def test_an_abandoned_stream_ends_its_span_once(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk()
    llm = _OpenAI(script=[{"role": "assistant", "content": "Rainy in Paris."}]).llm()
    stream = llm.stream_chat([ChatMessage(role="user", content="hi")])
    next(stream)
    del stream
    gc.collect()

    chat = _one(span_exporter, "chat")
    assert chat.status.status_code != StatusCode.ERROR
    assert not is_genai_suppressed()
    _assert_no_state()


class _FailingStream:
    """A chat-completions stream that sends one chunk, then the connection drops."""

    def __init__(self) -> None:
        self.error = httpx.ReadError("connection lost")

    def _respond(self, request: httpx.Request) -> httpx.Response:
        chunk = {
            "id": "chatcmpl-f", "object": "chat.completion.chunk", "created": 1, "model": "gpt-4.1-mini-2025-04-14",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Rai"}, "finish_reason": None}],
        }
        error = self.error

        def body() -> Any:
            yield f"data: {json.dumps(chunk)}\n\n".encode()
            raise error

        return httpx.Response(200, content=body(), headers={"content-type": "text/event-stream"})

    def llm(self) -> OpenAI:
        return OpenAI(model="gpt-4.1-mini", api_key="test-not-real", max_retries=0,
                      http_client=httpx.Client(transport=httpx.MockTransport(self._respond)))


def test_a_stream_that_fails_midway_marks_its_chat_and_raises_the_same_error(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter,
    caplog: pytest.LogCaptureFixture,
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk(ContentCaptureMode.EVENT_ONLY)
    api = _FailingStream()
    stream = api.llm().stream_chat([ChatMessage(role="user", content="hi")])
    with pytest.raises(httpx.ReadError) as caught:
        for _ in stream:
            pass
    assert caught.value is api.error

    chat = _one(span_exporter, "chat")  # ended at once, although the stream is still referenced
    assert chat.status.status_code == StatusCode.ERROR
    assert chat.attributes["error.type"] == "ReadError"
    assert chat.attributes["gen_ai.response.id"] == "chatcmpl-f"
    # The stream ended without LlamaIndex's end event: its one record has the
    # input and the error, no output.
    detail = _call_detail(log_exporter, chat)
    assert detail["error.type"] == "ReadError"
    assert detail["gen_ai.response.id"] == "chatcmpl-f"
    assert detail["gen_ai.input.messages"] == [{"role": "user", "parts": [{"type": "text", "content": "hi"}]}]
    assert "gen_ai.output.messages" not in detail
    assert _loud_records(caplog) == []
    assert stream is not None
    _assert_no_state()


def test_a_closed_stream_ends_its_chat_once_while_still_referenced(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    stream = _OpenAI().llm().stream_chat([ChatMessage(role="user", content="hi")])
    next(stream)
    stream.close()
    stream.close()

    chat = _one(span_exporter, "chat")
    assert chat.status.status_code != StatusCode.ERROR  # closing is teardown
    assert "error.type" not in chat.attributes
    assert stream is not None
    _assert_no_state()


@pytest.mark.asyncio
async def test_an_async_stream_closed_on_another_task_ends_its_chat_once(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk()
    stream = await _OpenAI().llm().astream_chat([ChatMessage(role="user", content="hi")])
    await stream.__anext__()
    await asyncio.create_task(stream.aclose())  # type: ignore[attr-defined]

    chat = _one(span_exporter, "chat")
    assert chat.status.status_code != StatusCode.ERROR
    assert _loud_records(caplog) == []
    assert not is_genai_suppressed()
    _assert_no_state()


@pytest.mark.asyncio
@pytest.mark.parametrize("asynchronous", [False, True])
async def test_a_retained_unstarted_stream_ends_when_explicitly_closed(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, asynchronous: bool
) -> None:
    make_sdk()
    llm = _OpenAI().llm()
    if asynchronous:
        stream = await llm.astream_chat([ChatMessage(role="user", content="hi")])
        await stream.aclose()
    else:
        stream = llm.stream_chat([ChatMessage(role="user", content="hi")])
        stream.close()
    assert len(_spans(span_exporter, "chat")) == 1
    assert stream is not None
    _assert_no_state()


def test_mistral_uses_the_published_provider_name_on_chat_and_agent(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    from llama_index.core.llms.mock import MockLLM

    class MistralFixture(MockLLM):
        __module__ = "llama_index.llms.mistralai.fixture"

    sdk = make_sdk()
    with sdk.agent(name="mistral-agent"):
        MistralFixture().chat([ChatMessage(role="user", content="hi")])
    assert _one(span_exporter, "chat").attributes["gen_ai.provider.name"] == "mistral"
    assert _one(span_exporter, "invoke_agent mistral-agent").attributes["gen_ai.provider.name"] == "mistral"


def test_sync_stream_facade_preserves_generator_protocol_and_values(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    import inspect
    import types

    sdk = make_sdk()
    first, sent, recovered, returned = object(), object(), object(), object()
    error = ValueError("host throw")

    def host() -> Any:
        value = yield first
        try:
            yield value
        except ValueError as caught:
            assert caught is error
            yield recovered
        return returned

    raw = host()
    chat = struct_llamaindex._Chat(sdk.get_tracer().start_span("chat protocol"), "openai", None)
    stream = struct_llamaindex._ChatStream(raw, "protocol", chat)
    assert isinstance(stream, types.GeneratorType)
    assert inspect.getgeneratorstate(stream) == inspect.GEN_CREATED
    with pytest.raises(TypeError):
        stream.send(sent)  # an invalid send must not end an otherwise usable generator
    assert not span_exporter.get_finished_spans()
    assert next(stream) is first
    assert stream.send(sent) is sent
    assert stream.throw(error) is recovered
    with pytest.raises(StopIteration) as ended:
        next(stream)
    assert ended.value.value is returned
    stream.close()
    assert len(span_exporter.get_finished_spans()) == 1


@pytest.mark.asyncio
async def test_async_stream_facade_preserves_generator_protocol_and_values(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    import types

    sdk = make_sdk()
    first, sent, recovered = object(), object(), object()
    error = ValueError("host throw")

    async def host() -> Any:
        value = yield first
        try:
            yield value
        except ValueError as caught:
            assert caught is error
            yield recovered

    raw = host()
    chat = struct_llamaindex._Chat(sdk.get_tracer().start_span("chat protocol"), "openai", None)
    stream = struct_llamaindex._AsyncChatStream(raw, "protocol", chat)
    assert isinstance(stream, types.AsyncGeneratorType)
    assert stream.__aiter__() is stream
    with pytest.raises(TypeError):
        await stream.asend(sent)
    assert not span_exporter.get_finished_spans()
    assert await stream.__anext__() is first
    assert await stream.asend(sent) is sent
    assert await stream.athrow(error) is recovered
    with pytest.raises(StopAsyncIteration):
        await stream.__anext__()
    await stream.aclose()
    assert len(span_exporter.get_finished_spans()) == 1


@pytest.mark.asyncio
async def test_only_async_stream_steps_own_the_lazy_provider_request(make_sdk: Any) -> None:
    sdk = make_sdk()
    span = sdk.get_tracer().start_span("chat bedrock")
    stream_owners: list[Any] = []

    async def answer() -> AsyncIterator[str]:
        stream_owners.append(genai_owner())
        try:
            yield "first"
        finally:
            stream_owners.append(genai_owner())

    stream = struct_llamaindex._AsyncChatStream(answer(), "returned stream", struct_llamaindex._Chat(span, "aws.bedrock", None))
    assert await stream.__anext__() == "first"
    assert not genai_owner()
    await stream.aclose()
    assert not genai_owner()
    assert stream_owners == [span, span]


def test_cached_stream_reference_keeps_native_event_tracing(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    llm = _OpenAI().llm()
    cached = llm.stream_chat  # captured before Struct changes the class binding
    make_sdk()
    assert list(cached([ChatMessage(role="user", content="hi")]))
    # A binding cached before init() has no return facade, so the stream's lazy
    # request is not suppressed and Struct's OpenAI patch may record it too
    # (Known gaps); LlamaIndex's own native-event chat span is still exactly one.
    assert len([
        span for span in _spans(span_exporter, "chat")
        if span.instrumentation_scope is not None and span.instrumentation_scope.name == "struct-sdk-llamaindex"
    ]) == 1
    _assert_no_state()


@pytest.mark.parametrize("consume", [True, False])
def test_a_stream_facade_fault_preserves_the_original_returned_generator(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture, consume: bool,
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk()
    returned: list[Any] = []
    original = struct_llamaindex._close_chat_window

    def observe(sid: Any, chat: Any, result: Any, error: Any) -> None:
        returned.append(result)
        original(sid, chat, result, error)

    def broken(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("facade unavailable")

    monkeypatch.setattr(struct_llamaindex, "_close_chat_window", observe)
    monkeypatch.setattr(struct_llamaindex, "_ChatStream", broken)
    stream = _OpenAI().llm().stream_chat([ChatMessage(role="user", content="hi")])
    assert stream is returned[-1]
    if consume:
        assert list(stream)
    else:
        stream.close()
        _OpenAI().llm().chat([ChatMessage(role="user", content="next")])
    # Without the facade nothing holds the key for the stream's lazy request, so
    # Struct's OpenAI patch may record that request itself; LlamaIndex's own
    # chat spans are unaffected.
    llamaindex_chats = [
        span for span in _spans(span_exporter, "chat")
        if span.instrumentation_scope is not None and span.instrumentation_scope.name == "struct-sdk-llamaindex"
    ]
    assert len(llamaindex_chats) == (1 if consume else 2)
    assert _loud_records(caplog) == []
    _assert_no_state()


@pytest.mark.asyncio
@pytest.mark.parametrize("asynchronous", [False, True])
async def test_stream_overrides_created_after_init_get_close_aware_bindings(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, asynchronous: bool
) -> None:
    from llama_index.core.llms.callbacks import llm_chat_callback

    make_sdk()

    class LaterOpenAI(OpenAI):
        @llm_chat_callback()
        def stream_chat(self, messages: Any, **kwargs: Any) -> Any:
            return super().stream_chat(messages, **kwargs)

        @llm_chat_callback()
        async def astream_chat(self, messages: Any, **kwargs: Any) -> Any:
            return await super().astream_chat(messages, **kwargs)

    llm = _OpenAI().llm(llm_type=LaterOpenAI)
    if asynchronous:
        stream = await llm.astream_chat([ChatMessage(role="user", content="hi")])
        await stream.aclose()
    else:
        stream = llm.stream_chat([ChatMessage(role="user", content="hi")])
        stream.close()
    assert len(_spans(span_exporter, "chat")) == 1
    _assert_no_state()


def test_unpatch_restores_stream_bindings_and_dispatcher_factory(make_sdk: Any) -> None:
    from llama_index.core.instrumentation import get_dispatcher

    dispatcher_type = type(get_dispatcher())
    original_factory = dispatcher_type.__dict__["span"]
    original_sync = OpenAI.__dict__["stream_chat"]
    original_async = OpenAI.__dict__["astream_chat"]
    make_sdk()
    assert OpenAI.__dict__["stream_chat"] is not original_sync
    struct_llamaindex.unpatch()
    assert OpenAI.__dict__["stream_chat"] is original_sync
    assert OpenAI.__dict__["astream_chat"] is original_async
    assert dispatcher_type.__dict__["span"] is original_factory


def test_a_cached_unstarted_stream_is_cleaned_by_later_activity(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    """Closing a stream that never started sends no LlamaIndex event at all."""
    llm = _OpenAI().llm()
    cached = llm.stream_chat
    make_sdk()
    stream = cached([ChatMessage(role="user", content="hi")])
    stream.close()
    llm.chat([ChatMessage(role="user", content="again")])

    chats = _spans(span_exporter, "chat")
    assert len(chats) == 2
    assert all(c.status.status_code != StatusCode.ERROR for c in chats)
    assert stream is not None
    _assert_no_state()


def test_a_run_that_ends_first_ends_its_unfinished_stream(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    """A run can finish (or fail) while a stream it opened is still referenced
    and unfinished; the run's end ends that chat span."""
    import inspect

    from llama_index.core.instrumentation.events.llm import LLMChatStartEvent

    make_sdk()
    dispatcher = get_dispatcher()
    no_args = inspect.signature(lambda: None).bind()
    agent, llm = _agent(_OpenAI()), _OpenAI().llm()

    async def pending() -> AsyncIterator[str]:
        yield "never consumed"

    stream = pending()
    dispatcher.span_enter(id_="FunctionAgent.run-r1", bound_args=no_args, instance=agent)
    dispatcher.span_enter(id_="OpenAI.astream_chat-c1", bound_args=no_args, instance=llm, parent_id="FunctionAgent.run-r1")
    dispatcher.event(LLMChatStartEvent(messages=[], additional_kwargs={}, model_dict={}, span_id="OpenAI.astream_chat-c1"))
    dispatcher.span_exit(id_="OpenAI.astream_chat-c1", bound_args=no_args, instance=llm, result=stream)
    assert _spans(span_exporter, "chat") == []
    dispatcher.span_exit(id_="FunctionAgent.run-r1", bound_args=no_args, instance=agent, result=None)

    chat = _one(span_exporter, "chat")
    run = _one(span_exporter, "invoke_agent")
    assert chat.parent is not None and chat.parent.span_id == run.context.span_id
    assert stream is not None  # still referenced: the run's end ended it, not the collector
    assert not is_genai_suppressed()
    _assert_no_state()


@pytest.mark.asyncio
async def test_a_cancelled_run_ends_every_span_once(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk()
    api = _tool_then_answer()
    api.release = asyncio.Event()
    handler = _agent(api, streaming=False).run(user_msg="Weather in Paris?")
    await asyncio.wait_for(api.entered.wait(), timeout=5)
    await handler.cancel_run()
    with pytest.raises(BaseException):
        await handler
    await asyncio.sleep(0.05)

    ids = [s.context.span_id for s in span_exporter.get_finished_spans()]
    assert len(ids) == len(set(ids))
    assert _one(span_exporter, "invoke_agent")
    assert _loud_records(caplog) == []
    assert not is_genai_suppressed()
    _assert_no_state()


@pytest.mark.asyncio
async def test_concurrent_runs_keep_their_own_trees(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    sdk = make_sdk()

    async def one(session: str) -> None:
        async with sdk.agent(name=f"outer-{session}", session_id=session):
            await _agent(_tool_then_answer()).run(user_msg="Weather in Paris?")

    await asyncio.gather(*(one(f"s{i}") for i in range(3)))

    agents = {s.context.span_id: s for s in _spans(span_exporter, "invoke_agent weather")}
    assert len(agents) == 3
    for span in _spans(span_exporter, "chat") + _spans(span_exporter, "execute_tool"):
        assert span.parent is not None
        parent = agents[span.parent.span_id]
        assert span.attributes["gen_ai.conversation.id"] == parent.attributes["gen_ai.conversation.id"]
    _assert_no_state()


@pytest.mark.asyncio
async def test_sse_endpoint_disconnect_mid_run(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """The client goes away while the second run's model call is still open: the
    endpoint is cancelled mid-run. Whatever LlamaIndex then does with that run (it
    may keep running its steps, or finish it, in the background), every span ends
    exactly once in the request's trace, with its session and nothing left behind."""
    from fastapi import FastAPI
    from fastapi.responses import StreamingResponse

    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.EVENT_ONLY)
    app = FastAPI()
    finished: list[bool] = []
    blocked = _tool_then_answer()
    blocked.release = asyncio.Event()  # the second run's first request hangs until released
    pending: list[Any] = []

    @app.get("/chat")
    async def chat() -> StreamingResponse:
        async def events() -> AsyncIterator[str]:
            async with sdk.agent(name="support", session_id="sse-1"):
                result = await _agent(_tool_then_answer(), streaming=False).run(user_msg="Weather in Paris?")
                yield f"data: {result}\n\n"
                handler = _agent(blocked, streaming=False).run(user_msg="And tomorrow?")
                pending.append(handler)
                await blocked.entered.wait()
                yield ": keep-alive\n\n"  # the client disconnects here, the model call still open
                result = await asyncio.shield(handler)
                yield f"data: {result}\n\n"
            finished.append(True)

        return StreamingResponse(events(), media_type="text/event-stream")

    assert await stream_until_disconnect(app, "/chat", chunks_before_disconnect=2) == 2
    assert finished == []  # torn down mid-run
    assert blocked.requests == []  # the second run's model call was still open
    # LlamaIndex's step worker still owns that request; let it return and drain.
    blocked.release.set()
    await asyncio.wait_for(pending[0], timeout=10)

    assert _loud_records(caplog) == []
    spans = span_exporter.get_finished_spans()
    ids = [s.context.span_id for s in spans]
    assert len(ids) == len(set(ids))
    support = _one(span_exporter, "invoke_agent support")
    assert len(_spans(span_exporter, "invoke_agent weather")) == 2
    for span in spans:
        assert span.context.trace_id == support.context.trace_id, span.name
        assert span.attributes.get("gen_ai.conversation.id") == "sse-1", span.name
    _one_record_per_chat(log_exporter, span_exporter)
    assert not is_genai_suppressed()
    _assert_no_state()


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.EVENT_ONLY])
async def test_a_streaming_agent_run_with_the_openai_patch_makes_one_chat_span_per_request(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, mode: ContentCaptureMode
) -> None:
    """With Struct's OpenAI patch installed, a streaming FunctionAgent's lazily
    opened Chat Completions requests are owned by LlamaIndex's chat span: the
    provider patch adds no second span or record and queues no tool-call id."""
    make_sdk(mode)
    assert "openai" in _patched_integrations  # init() patches the installed openai client
    # Calls outside an agent queue ids in the ambient context, so earlier tests can leave some.
    queued_before = {name: list(ids) for name, ids in (_pending_tool_calls.get() or {}).items()}
    api = _tool_then_answer()
    await _agent(api, streaming=True).run(user_msg="Weather in Paris?")
    assert api.suppressed_during_call == [True, True]
    chats = _spans(span_exporter, "chat")
    assert len(chats) == 2
    assert {span.instrumentation_scope.name for span in chats if span.instrumentation_scope} == {"struct-sdk-llamaindex"}
    assert {name: ids for name, ids in (_pending_tool_calls.get() or {}).items() if ids} == {
        name: ids for name, ids in queued_before.items() if ids
    }
    if mode == ContentCaptureMode.NONE:
        assert log_exporter.get_finished_logs() == ()
        return
    # One operation.details record per model request, each on LlamaIndex's chat span.
    _one_record_per_chat(log_exporter, span_exporter)
    first, second = sorted(chats, key=lambda s: s.start_time or 0)
    assert _call_detail(log_exporter, first)["gen_ai.output.messages"][0]["finish_reason"] == "tool_calls"
    assert _call_detail(log_exporter, second)["gen_ai.output.messages"] == [
        {"role": "assistant", "parts": [{"type": "text", "content": "Rainy in Paris."}], "finish_reason": "stop"}
    ]


def test_init_leaves_llama_index_unloaded_and_patches_it_once_when_the_app_imports_it() -> None:
    script = textwrap.dedent("""
    import json, sys
    from struct_sdk import struct
    from struct_sdk.core import StructSDK, _patched_integrations

    calls = []
    original = StructSDK._patch_integration
    def counting(self, lib_name, module_path):
        if lib_name not in _patched_integrations:
            calls.append(lib_name)
        original(self, lib_name, module_path)
    StructSDK._patch_integration = counting

    struct.init(ingest_key="pk-test", endpoint="http://127.0.0.1:9", shutdown_timeout_seconds=0.2)
    imported_by_init = [m for m in ("llama_index.core", "openai", "anthropic") if m in sys.modules]
    calls.clear()
    from llama_index.llms.openai import OpenAI
    from llama_index.llms.openai import OpenAI
    print(json.dumps({"imported_by_init": imported_by_init, "calls": sorted(calls), "patched": sorted(name for name in calls if name in _patched_integrations)}))
    struct.shutdown()
""")
    result = subprocess.run([sys.executable, "-c", script], capture_output=True, text=True, timeout=120)
    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout) == {
        "imported_by_init": [], "calls": ["llama_index", "openai"], "patched": ["llama_index", "openai"],
    }
