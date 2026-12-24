"""OpenAI Agents SDK instrumentation — conformance, ownership, lifecycle and
fault-isolation tests.

Drives the REAL ``agents.Runner`` with the real ``OpenAIResponsesModel`` /
``OpenAIChatCompletionsModel`` over an ``openai.AsyncOpenAI`` client whose HTTP
is mocked at the httpx transport boundary, so every span here comes from the
Agents SDK's own tracing lifecycle (trace -> task -> agent -> turn -> response /
function / handoff) reaching Struct's ``TracingProcessor``, with the Struct
OpenAI patch also installed — the shape a customer runs. In event modes a model
call's content arrives as ONE ``gen_ai.client.inference.operation.details`` log
record linked to its ``chat`` span, never as per-message events.
"""

from __future__ import annotations

import abc
import asyncio
import contextlib
import json
import logging
import sys
import threading
from typing import Any, AsyncIterator, Callable, Optional, Sequence

import httpx
import openai
import pytest
from agents import (
    Agent,
    ModelSettings,
    RunConfig,
    Runner,
    function_tool,
    set_trace_processors,
    trace,
)
from agents.models.openai_chatcompletions import OpenAIChatCompletionsModel
from agents.models.openai_responses import OpenAIResponsesModel
from agents.exceptions import ModelRefusalError
from agents.tracing import (
    TracingProcessor,
    agent_span,
    function_span,
    generation_span,
    get_trace_provider,
    response_span,
)
from opentelemetry import trace as otel_trace
from opentelemetry._logs import SeverityNumber
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from ._exporters import GenAILogExporter as InMemoryLogExporter
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExporter, SpanExportResult
from opentelemetry.trace import SpanKind, StatusCode

import struct_sdk.openai as struct_openai
import struct_sdk.openai_agents as struct_agents
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations, is_genai_suppressed
from tests.asgi_disconnect import stream_until_disconnect
from tests.fault_injection import ThrowingSpan, make_throwing_tracer
from tests.test_openai_conformance import _OPERATION_DETAILS, _plain

# openai 3 moved from httpx to its httpx2 fork; mock at whichever transport the
# installed client uses.
if int(openai.__version__.split(".", 1)[0]) >= 3:
    import httpx2 as openai_http
else:
    openai_http = httpx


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


ALL_MODES = [
    ContentCaptureMode.NONE,
    ContentCaptureMode.EVENT_ONLY,
    ContentCaptureMode.SPAN_ONLY,
    ContentCaptureMode.SPAN_AND_EVENT,
]


# ---------------------------------------------------------------------------
# Fixtures
# ---------------------------------------------------------------------------


@pytest.fixture()
def span_exporter() -> _InMemorySpanExporter:
    return _InMemorySpanExporter()


@pytest.fixture()
def log_exporter() -> InMemoryLogExporter:
    return InMemoryLogExporter()


@pytest.fixture(autouse=True)
def _no_openai_backend_export() -> Any:
    # The Agents SDK registers a processor that uploads traces to OpenAI; drop
    # it so tests never try. Struct's processor is added on top by init().
    set_trace_processors([])
    yield
    struct_agents.unpatch()
    struct_openai.unpatch()
    _patched_integrations.clear()
    set_trace_processors([])


def _make_sdk(
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    content_capture: ContentCaptureMode,
) -> StructSDK:
    struct_agents.unpatch()
    struct_openai.unpatch()
    _patched_integrations.clear()
    s = StructSDK()
    s.init(
        ingest_key="pk-test-key",
        service_name="test-agent",
        endpoint="http://localhost:4318",
        content_capture=content_capture,
        auto_instrument=False,
    )
    s._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))  # type: ignore[union-attr]
    s._logger_provider.add_log_record_processor(SimpleLogRecordProcessor(log_exporter))  # type: ignore[union-attr]
    return s


@pytest.fixture()
def make_sdk(
    span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter
) -> Callable[[ContentCaptureMode], StructSDK]:
    return lambda mode: _make_sdk(span_exporter, log_exporter, mode)


# ---------------------------------------------------------------------------
# Mocked Responses / Chat Completions APIs
# ---------------------------------------------------------------------------


def _response(output: list[dict[str, Any]], response_id: str) -> dict[str, Any]:
    return {
        "id": response_id,
        "object": "response",
        "created_at": 1_700_000_000,
        "status": "completed",
        "model": "gpt-5.5-2026-08-01",
        "output": output,
        "usage": {
            "input_tokens": 100,
            "input_tokens_details": {"cached_tokens": 40},
            "output_tokens": 10,
            "output_tokens_details": {"reasoning_tokens": 3},
            "total_tokens": 110,
        },
        "parallel_tool_calls": True,
        "tool_choice": "auto",
        "tools": [],
        "incomplete_details": None,
        "instructions": "Be brief.",
        "metadata": {},
        "temperature": 0.2,
        "top_p": 0.9,
        "max_output_tokens": 256,
    }


def _function_call(name: str, call_id: str, arguments: dict[str, Any]) -> dict[str, Any]:
    return {
        "type": "function_call",
        "id": f"fc_{call_id}",
        "call_id": call_id,
        "name": name,
        "arguments": json.dumps(arguments),
        "status": "completed",
    }


def _message(text: str) -> dict[str, Any]:
    return {
        "type": "message",
        "id": "msg_1",
        "status": "completed",
        "role": "assistant",
        "content": [{"type": "output_text", "text": text, "annotations": []}],
    }


def _sse(body: dict[str, Any]) -> bytes:
    events: list[dict[str, Any]] = [
        {
            "type": "response.created",
            "sequence_number": 0,
            "response": {**body, "status": "in_progress", "output": [], "usage": None},
        }
    ]
    for index, item in enumerate(body["output"]):
        events.append(
            {
                "type": "response.output_item.done",
                "sequence_number": len(events),
                "output_index": index,
                "item": item,
            }
        )
    events.append({"type": "response.completed", "sequence_number": len(events), "response": body})
    return "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events).encode()


class _ResponsesAPI:
    """Scripted Responses API: one output list per model call."""

    def __init__(self, *outputs: list[dict[str, Any]], status_code: int = 200) -> None:
        self._outputs = list(outputs)
        self.status_code = status_code
        self.requests: list[dict[str, Any]] = []
        self.release: Optional[asyncio.Event] = None
        self.entered = asyncio.Event()

    async def handler(self, request: Any) -> Any:
        payload = json.loads(request.content)
        self.requests.append(payload)
        self.entered.set()
        if self.release is not None:
            await self.release.wait()
        if self.status_code >= 400:
            return openai_http.Response(self.status_code, json={"error": {"message": "boom"}})
        index = min(len(self.requests), len(self._outputs)) - 1
        body = _response(self._outputs[index], f"resp_{len(self.requests)}")
        # The API echoes the request's tools on the response.
        body["tools"] = payload.get("tools") or []
        if payload.get("stream"):
            return openai_http.Response(
                200, content=_sse(body), headers={"content-type": "text/event-stream"}
            )
        return openai_http.Response(200, json=body)

    def client(self) -> openai.AsyncOpenAI:
        return openai.AsyncOpenAI(
            api_key="sk-test-not-real",
            http_client=openai_http.AsyncClient(transport=openai_http.MockTransport(self.handler)),
            max_retries=0,
        )

    def model(self) -> OpenAIResponsesModel:
        return OpenAIResponsesModel(model="gpt-5.5", openai_client=self.client())


class _ChatCompletionsAPI:
    def __init__(
        self,
        base_url: str = "https://api.groq.com/openai/v1",
        message: Optional[dict[str, Any]] = None,
    ) -> None:
        self.base_url = base_url
        self.message = message or {"role": "assistant", "content": "Hola."}
        self.requests: list[dict[str, Any]] = []

    async def handler(self, request: Any) -> Any:
        self.requests.append(json.loads(request.content))
        return openai_http.Response(
            200,
            json={
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "created": 1_700_000_000,
                "model": "llama-4-scout",
                "choices": [
                    {
                        "index": 0,
                        "finish_reason": "stop",
                        "message": self.message,
                    }
                ],
                "usage": {
                    "prompt_tokens": 30,
                    "completion_tokens": 4,
                    "total_tokens": 34,
                    "prompt_tokens_details": {"cached_tokens": 10},
                },
            },
        )

    def model(self) -> OpenAIChatCompletionsModel:
        client = openai.AsyncOpenAI(
            api_key="sk-test-not-real",
            base_url=self.base_url,
            http_client=openai_http.AsyncClient(transport=openai_http.MockTransport(self.handler)),
            max_retries=0,
        )
        return OpenAIChatCompletionsModel(model="llama-4-scout", openai_client=client)


@function_tool
def get_weather(city: str) -> str:
    """Return the weather for a city."""
    return f"rainy in {city}"


def _weather_agent(api: _ResponsesAPI, **kwargs: Any) -> Agent:
    return Agent(
        name="Assistant",
        instructions="Be brief.",
        model=api.model(),
        tools=[get_weather],
        **kwargs,
    )


def _weather_api() -> _ResponsesAPI:
    return _ResponsesAPI(
        [_function_call("get_weather", "call_w1", {"city": "Paris"})],
        [_message("Rainy in Paris.")],
    )


# ---------------------------------------------------------------------------
# Span helpers
# ---------------------------------------------------------------------------


def _named(exporter: _InMemorySpanExporter, prefix: str) -> list[ReadableSpan]:
    return [s for s in exporter.get_finished_spans() if s.name.startswith(prefix)]


def _one(exporter: _InMemorySpanExporter, name: str) -> ReadableSpan:
    spans = [s for s in exporter.get_finished_spans() if s.name == name]
    assert len(spans) == 1, f"expected one {name!r}, got {[s.name for s in exporter.get_finished_spans()]}"
    return spans[0]


def _parent_id(span: ReadableSpan) -> Optional[int]:
    return span.parent.span_id if span.parent is not None else None


_CONTENT_KEYS = (
    "gen_ai.input.messages",
    "gen_ai.output.messages",
    "gen_ai.system_instructions",
    "gen_ai.tool.definitions",
)


def _call_detail(log_exporter: InMemoryLogExporter, span: ReadableSpan) -> dict[str, Any]:
    """The ONE ``operation.details`` record of the model call ``span`` records.

    Asserts every log record is an operation.details record (no per-message
    ``gen_ai.*.message`` / ``gen_ai.choice`` events), exactly one is linked to
    ``span``, it was written when the span ended, and its content is
    structured. Returns its attributes, sequences as lists.
    """
    records = [r.log_record for r in log_exporter.get_finished_logs()]
    assert all(r.body == _OPERATION_DETAILS for r in records), [r.body for r in records]
    linked = [r for r in records if r.span_id == span.context.span_id]
    assert len(linked) == 1, f"expected one operation.details record for {span.name}, got {len(linked)}"
    record = linked[0]
    assert record.trace_id == span.context.trace_id
    assert record.timestamp == span.end_time
    assert record.severity_number == SeverityNumber.DEBUG
    raw = dict(record.attributes or {})
    assert raw["event.name"] == _OPERATION_DETAILS
    for key in _CONTENT_KEYS:
        if key in raw:
            assert isinstance(raw[key], (list, tuple)), f"{key} is not structured"
    return {k: _plain(v) for k, v in raw.items()}


def _loud_records(caplog: pytest.LogCaptureFixture) -> list[str]:
    return [
        f"{r.name}: {r.getMessage()}"
        for r in caplog.records
        if r.levelno >= logging.WARNING
        or (r.name == "opentelemetry.context" and "detach" in r.getMessage().lower())
    ]


# ---------------------------------------------------------------------------
# Semconv conformance — span tree and attributes
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", ALL_MODES)
async def test_run_emits_agent_chat_and_tool_spans(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, mode: ContentCaptureMode
) -> None:
    make_sdk(mode)
    api = _weather_api()

    result = await Runner.run(_weather_agent(api), "Weather in Paris?")

    assert result.final_output == "Rainy in Paris."
    root = _one(span_exporter, "invoke_agent Agent workflow")
    agent = _one(span_exporter, "invoke_agent Assistant")
    chats = _named(span_exporter, "chat ")
    tool = _one(span_exporter, "execute_tool get_weather")

    assert root.kind == agent.kind == tool.kind == SpanKind.INTERNAL
    assert root.attributes["gen_ai.operation.name"] == "invoke_agent"
    assert root.attributes["gen_ai.agent.name"] == "Agent workflow"
    assert agent.attributes["gen_ai.operation.name"] == "invoke_agent"
    assert agent.attributes["gen_ai.agent.name"] == "Assistant"
    # Provider stamped once from the first model call.
    assert root.attributes["gen_ai.provider.name"] == "openai"
    assert agent.attributes["gen_ai.provider.name"] == "openai"
    assert _parent_id(agent) == root.context.span_id

    # Named by the requested model; the resolved version is the response model.
    assert [c.name for c in chats] == ["chat gpt-5.5"] * 2
    for chat in chats:
        attrs = chat.attributes
        assert chat.kind == SpanKind.CLIENT
        assert attrs["gen_ai.operation.name"] == "chat"
        assert attrs["gen_ai.provider.name"] == "openai"
        assert attrs["gen_ai.request.model"] == "gpt-5.5"
        assert attrs["gen_ai.response.model"] == "gpt-5.5-2026-08-01"
        # Inclusive input count; cached is a sub-count.
        assert attrs["gen_ai.usage.input_tokens"] == 100
        assert attrs["gen_ai.usage.cache_read.input_tokens"] == 40
        assert attrs["gen_ai.usage.output_tokens"] == 10
        assert attrs["gen_ai.usage.reasoning.output_tokens"] == 3
        assert attrs["gen_ai.request.temperature"] == 0.2
        assert attrs["gen_ai.request.top_p"] == 0.9
        assert attrs["gen_ai.request.max_tokens"] == 256
        assert _parent_id(chat) == agent.context.span_id
        assert chat.status.status_code == StatusCode.OK
    assert {c.attributes["gen_ai.response.id"] for c in chats} == {"resp_1", "resp_2"}

    assert tool.attributes["gen_ai.operation.name"] == "execute_tool"
    assert tool.attributes["gen_ai.tool.name"] == "get_weather"
    assert tool.attributes["gen_ai.tool.call.id"] == "call_w1"
    assert "gen_ai.provider.name" not in tool.attributes
    assert _parent_id(tool) == agent.context.span_id

    for span in (root, agent, tool):
        assert span.status.status_code == StatusCode.OK
    # Same trace for the whole run.
    assert len({s.context.trace_id for s in span_exporter.get_finished_spans()}) == 1


@pytest.mark.asyncio
async def test_run_nests_under_the_hosts_active_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    sdk = make_sdk(ContentCaptureMode.NONE)
    tracer = sdk.get_tracer("host")
    with tracer.start_as_current_span("POST /chat") as host:
        await Runner.run(_weather_agent(_weather_api()), "Weather in Paris?")

    root = _one(span_exporter, "invoke_agent Agent workflow")
    assert _parent_id(root) == host.get_span_context().span_id


@pytest.mark.asyncio
async def test_spans_made_inside_tools_and_model_calls_nest_under_them(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    sdk = make_sdk(ContentCaptureMode.NONE)
    host = sdk.get_tracer("host")

    @function_tool
    def lookup_order(order_id: str) -> str:
        """Look up an order."""
        with host.start_as_current_span("SELECT orders"):
            return "shipped"

    api = _ResponsesAPI(
        [_function_call("lookup_order", "call_o1", {"order_id": "42"})], [_message("Shipped.")]
    )
    original = api.handler

    async def handler(request: Any) -> Any:
        with host.start_as_current_span("POST /v1/responses"):
            return await original(request)

    api.handler = handler  # type: ignore[method-assign]
    agent = Agent(name="Assistant", instructions="x", model=api.model(), tools=[lookup_order])

    await Runner.run(agent, "Where is order 42?")

    tool = _one(span_exporter, "execute_tool lookup_order")
    assert _parent_id(_one(span_exporter, "SELECT orders")) == tool.context.span_id
    chat_ids = {c.context.span_id for c in _named(span_exporter, "chat ")}
    http = _named(span_exporter, "POST /v1/responses")
    assert len(http) == 2
    assert {_parent_id(h) for h in http} == chat_ids
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


@pytest.mark.asyncio
async def test_exactly_one_chat_span_per_model_call_with_openai_patch_installed(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.EVENT_ONLY)
    assert getattr(openai, "__struct_patched", False), "the OpenAI patch must be active"
    api = _weather_api()

    await Runner.run(_weather_agent(api), "Weather in Paris?")

    chats = _named(span_exporter, "chat")
    assert len(api.requests) == 2
    assert len(chats) == 2, [c.name for c in chats]
    assert all(c.instrumentation_scope.name == "struct-sdk-openai-agents" for c in chats)
    assert not is_genai_suppressed()


@pytest.mark.asyncio
@pytest.mark.parametrize("stream", [False, True])
async def test_model_forwarding_never_modifies_a_host_owned_chat_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, stream: bool
) -> None:
    from struct_sdk.core import reset_genai, suppress_genai_token

    sdk = make_sdk(ContentCaptureMode.NONE)
    api = _ResponsesAPI([_message("Hello.")])
    with sdk.get_tracer("host.app").start_as_current_span("host model call") as host:
        host.set_attribute("gen_ai.operation.name", "chat")
        token = suppress_genai_token()
        try:
            result = await api.client().responses.create(model="gpt-5.5", input="Hello", stream=stream)
            if stream:
                async for _ in result:
                    pass
        finally:
            reset_genai(token)

    assert len(api.requests) == 1
    spans = span_exporter.get_finished_spans()
    assert len(spans) == 1
    assert spans[0].name == "host model call"
    assert "gen_ai.request.model" not in spans[0].attributes


@pytest.mark.asyncio
async def test_streamed_run_gets_chat_spans_with_usage(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.NONE)
    api = _weather_api()

    result = Runner.run_streamed(_weather_agent(api), "Weather in Paris?")
    async for _ in result.stream_events():
        pass

    assert result.final_output == "Rainy in Paris."
    assert all(r.get("stream") for r in api.requests)
    chats = _named(span_exporter, "chat ")
    assert len(chats) == 2
    assert all(c.attributes["gen_ai.usage.input_tokens"] == 100 for c in chats)
    assert all(c.attributes["gen_ai.request.model"] == "gpt-5.5" for c in chats)
    assert _one(span_exporter, "execute_tool get_weather").attributes["gen_ai.tool.call.id"] == "call_w1"


@pytest.mark.asyncio
async def test_handoff_is_a_tool_call_and_both_agents_nest_under_the_run(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.NONE)
    api = _ResponsesAPI(
        [_function_call("transfer_to_billing", "call_h1", {})],
        [_message("Refund issued.")],
    )
    billing = Agent(name="Billing", instructions="Refunds.", model=api.model())
    triage = Agent(name="Triage", instructions="Route.", model=api.model(), handoffs=[billing])

    result = await Runner.run(triage, "Refund my order")

    assert result.final_output == "Refund issued."
    root = _one(span_exporter, "invoke_agent Agent workflow")
    triage_span = _one(span_exporter, "invoke_agent Triage")
    billing_span = _one(span_exporter, "invoke_agent Billing")
    handoff = _one(span_exporter, "execute_tool transfer_to_billing")
    assert _parent_id(triage_span) == root.context.span_id
    assert _parent_id(billing_span) == root.context.span_id
    assert _parent_id(handoff) == triage_span.context.span_id
    assert handoff.attributes["gen_ai.operation.name"] == "execute_tool"
    assert handoff.attributes["gen_ai.tool.call.id"] == "call_h1"
    assert billing_span.attributes["gen_ai.provider.name"] == "openai"


@pytest.mark.asyncio
async def test_chat_completions_model_reports_its_provider_and_usage(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter
) -> None:
    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    api = _ChatCompletionsAPI()
    agent = Agent(
        name="Translator",
        instructions="Translate to Spanish.",
        model=api.model(),
        model_settings=ModelSettings(temperature=0.1, max_tokens=64),
    )

    await Runner.run(agent, "Hello.")

    chat = _one(span_exporter, "chat llama-4-scout")
    attrs = chat.attributes
    assert chat.kind == SpanKind.CLIENT
    assert attrs["gen_ai.provider.name"] == "groq"
    assert attrs["gen_ai.request.model"] == "llama-4-scout"
    assert attrs["gen_ai.request.temperature"] == 0.1
    assert attrs["gen_ai.request.max_tokens"] == 64
    assert attrs["gen_ai.usage.input_tokens"] == 30
    assert attrs["gen_ai.usage.cache_read.input_tokens"] == 10
    assert attrs["gen_ai.usage.output_tokens"] == 4
    inputs = json.loads(attrs["gen_ai.input.messages"])
    assert {"role": "user", "parts": [{"type": "text", "content": "Hello."}]} in inputs
    outputs = json.loads(attrs["gen_ai.output.messages"])
    assert outputs[0]["parts"] == [{"type": "text", "content": "Hola."}]
    # The call's one operation.details record holds the same content, and the
    # span's provider and usage.
    detail = _call_detail(log_exporter, chat)
    assert detail["gen_ai.input.messages"] == inputs
    assert detail["gen_ai.output.messages"] == outputs
    # Chat Completions system turns are chat history, not system instructions.
    assert "gen_ai.system_instructions" not in detail
    assert detail["gen_ai.provider.name"] == "groq"
    assert detail["gen_ai.usage.input_tokens"] == 30
    # A non-streamed Chat Completions generation span holds only the message:
    # no response id or model to record (documented gap).
    assert "gen_ai.response.id" not in attrs
    assert "gen_ai.response.model" not in attrs


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", ALL_MODES)
async def test_chat_completions_refusal_is_the_captured_answer(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    make_sdk(mode)
    api = _ChatCompletionsAPI(
        message={"role": "assistant", "content": None, "refusal": "I can't help with that."}
    )
    agent = Agent(name="Translator", instructions="Translate.", model=api.model())

    with pytest.raises(ModelRefusalError):
        await Runner.run(agent, "Hello.")

    chat = _one(span_exporter, "chat llama-4-scout")
    span_content = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    event_content = mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    refusal = [{"type": "text", "content": "I can't help with that."}]
    assert ("gen_ai.output.messages" in chat.attributes) is span_content
    if span_content:
        assert json.loads(chat.attributes["gen_ai.output.messages"])[0]["parts"] == refusal
    if event_content:
        [answer] = _call_detail(log_exporter, chat)["gen_ai.output.messages"]
        assert answer["parts"] == refusal
    else:
        assert not log_exporter.get_finished_logs()


# ---------------------------------------------------------------------------
# Sessions and ownership
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_group_id_is_the_conversation_id(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.NONE)
    await Runner.run(
        _weather_agent(_weather_api()), "Weather?", run_config=RunConfig(group_id="thread-42")
    )
    spans = span_exporter.get_finished_spans()
    assert spans
    assert {s.attributes.get("gen_ai.conversation.id") for s in spans} == {"thread-42"}


@pytest.mark.asyncio
async def test_no_conversation_id_is_fabricated(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.NONE)
    await Runner.run(_weather_agent(_weather_api()), "Weather?")
    assert all("gen_ai.conversation.id" not in s.attributes for s in span_exporter.get_finished_spans())


@pytest.mark.asyncio
async def test_struct_agent_owns_the_run_and_its_session(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    sdk = make_sdk(ContentCaptureMode.NONE)
    async with sdk.agent(name="support", session_id="sess-7"):
        await Runner.run(
            _weather_agent(_weather_api()), "Weather?", run_config=RunConfig(group_id="other")
        )

    manual = _one(span_exporter, "invoke_agent support")
    assert not _named(span_exporter, "invoke_agent Agent workflow")
    agent = _one(span_exporter, "invoke_agent Assistant")
    assert _parent_id(agent) == manual.context.span_id
    assert manual.attributes["gen_ai.provider.name"] == "openai"
    others = [s for s in span_exporter.get_finished_spans() if s is not manual]
    assert {s.attributes.get("gen_ai.conversation.id") for s in others} == {"sess-7"}


# ---------------------------------------------------------------------------
# Content capture — every mode explicitly, plus the Agents SDK's own gate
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
    await Runner.run(_weather_agent(_weather_api()), "Weather in Paris?")

    chats = sorted(_named(span_exporter, "chat "), key=lambda s: s.start_time or 0)
    first_chat = chats[0]
    tool = _one(span_exporter, "execute_tool get_weather")
    agent = _one(span_exporter, "invoke_agent Assistant")
    root = _one(span_exporter, "invoke_agent Agent workflow")

    span_content = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    event_content = mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    any_content = mode != ContentCaptureMode.NONE

    for key in _CONTENT_KEYS:
        assert (key in first_chat.attributes) is span_content, key
    if event_content:
        # One record per model call, each linked to its own chat span.
        details = [_call_detail(log_exporter, chat) for chat in chats]
        assert len(log_exporter.get_finished_logs()) == len(chats) == 2
        first = details[0]
        assert first["gen_ai.input.messages"] == [
            {"role": "user", "parts": [{"type": "text", "content": "Weather in Paris?"}]}
        ]
        assert first["gen_ai.system_instructions"] == [{"type": "text", "content": "Be brief."}]
        assert [t["name"] for t in first["gen_ai.tool.definitions"]] == ["get_weather"]
        [choice] = first["gen_ai.output.messages"]
        assert choice["role"] == "assistant"
        assert choice["parts"][0]["type"] == "tool_call"
        assert choice["parts"][0]["id"] == "call_w1"
        assert first["gen_ai.provider.name"] == "openai"
        assert first["gen_ai.response.id"] == first_chat.attributes["gen_ai.response.id"]
        assert first["gen_ai.usage.input_tokens"] == 100
        [answer] = details[1]["gen_ai.output.messages"]
        assert answer["parts"] == [{"type": "text", "content": "Rainy in Paris."}]
        if span_content:
            for key in _CONTENT_KEYS:
                assert first[key] == json.loads(first_chat.attributes[key]), key
    else:
        assert not log_exporter.get_finished_logs()
    assert ("gen_ai.tool.call.arguments" in tool.attributes) is any_content
    assert ("gen_ai.tool.call.result" in tool.attributes) is any_content
    # The prompt preview is content on a span: never written in none.
    assert ("gen_ai.input.messages" in agent.attributes) is any_content
    assert ("gen_ai.input.messages" in root.attributes) is any_content
    if span_content:
        inputs = json.loads(first_chat.attributes["gen_ai.input.messages"])
        assert inputs == [
            {"role": "user", "parts": [{"type": "text", "content": "Weather in Paris?"}]}
        ]
        outputs = json.loads(first_chat.attributes["gen_ai.output.messages"])
        assert outputs[0]["parts"][0]["type"] == "tool_call"
        assert outputs[0]["parts"][0]["id"] == "call_w1"
    if any_content:
        assert json.loads(tool.attributes["gen_ai.tool.call.arguments"]) == '{"city": "Paris"}'
        assert json.loads(tool.attributes["gen_ai.tool.call.result"]) == "rainy in Paris"
        preview = json.loads(agent.attributes["gen_ai.input.messages"])
        assert preview == [{"role": "user", "parts": [{"type": "text", "content": "Weather in Paris?"}]}]
    # Usage never depends on the mode.
    assert first_chat.attributes["gen_ai.usage.input_tokens"] == 100


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", ALL_MODES)
async def test_agents_sensitive_data_off_means_no_content_in_any_mode(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    make_sdk(mode)
    await Runner.run(
        _weather_agent(_weather_api()),
        "Weather in Paris?",
        run_config=RunConfig(trace_include_sensitive_data=False),
    )

    content_keys = {
        "gen_ai.input.messages",
        "gen_ai.output.messages",
        "gen_ai.system_instructions",
        "gen_ai.tool.call.arguments",
        "gen_ai.tool.call.result",
    }
    for span in span_exporter.get_finished_spans():
        assert not content_keys & set(span.attributes), span.name
    assert not log_exporter.get_finished_logs()
    chats = _named(span_exporter, "chat")
    assert len(chats) == 2
    assert all(c.attributes["gen_ai.usage.input_tokens"] == 100 for c in chats)
    assert all(c.attributes["gen_ai.usage.cache_read.input_tokens"] == 40 for c in chats)
    # The requested model is not sensitive data: it is still recorded.
    assert all(c.attributes["gen_ai.request.model"] == "gpt-5.5" for c in chats)


# ---------------------------------------------------------------------------
# Errors
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_model_failure_re_raises_unchanged_and_marks_spans(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.NONE)
    api = _ResponsesAPI([_message("unused")], status_code=500)

    with pytest.raises(openai.InternalServerError):
        await Runner.run(_weather_agent(api), "Weather?")

    chat = _named(span_exporter, "chat")
    assert len(chat) == 1
    assert chat[0].status.status_code == StatusCode.ERROR
    assert chat[0].attributes["error.type"] == "_OTHER"
    agent = _one(span_exporter, "invoke_agent Assistant")
    root = _one(span_exporter, "invoke_agent Agent workflow")
    assert agent.status.status_code == StatusCode.ERROR
    assert root.status.status_code == StatusCode.ERROR


@pytest.mark.asyncio
async def test_failing_tool_marks_its_span_and_the_run_continues(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.NONE)

    @function_tool
    def get_weather(city: str) -> str:
        """Return the weather for a city."""
        raise RuntimeError("weather service down")

    api = _weather_api()
    agent = Agent(name="Assistant", instructions="x", model=api.model(), tools=[get_weather])

    result = await Runner.run(agent, "Weather?")

    assert result.final_output == "Rainy in Paris."
    tool = _one(span_exporter, "execute_tool get_weather")
    assert tool.status.status_code == StatusCode.ERROR
    assert tool.attributes["error.type"] == "_OTHER"
    assert _one(span_exporter, "invoke_agent Assistant").status.status_code == StatusCode.OK


@pytest.mark.asyncio
async def test_tool_exception_reaches_the_caller_as_without_struct(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    class PaymentDeclined(Exception):
        pass

    @function_tool(failure_error_function=None)
    def charge(amount: int) -> str:
        """Charge the card."""
        raise PaymentDeclined("card declined")

    def build() -> Agent:
        api = _ResponsesAPI([_function_call("charge", "call_c1", {"amount": 5})])
        return Agent(name="Cashier", instructions="x", model=api.model(), tools=[charge])

    with pytest.raises(Exception) as without_struct:
        await Runner.run(build(), "Charge me")

    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    with pytest.raises(Exception) as with_struct:
        await Runner.run(build(), "Charge me")

    assert type(with_struct.value) is type(without_struct.value)
    assert str(with_struct.value) == str(without_struct.value)
    assert _one(span_exporter, "execute_tool charge").status.status_code == StatusCode.ERROR


# ---------------------------------------------------------------------------
# Context / asyncio lifecycle and span lifecycle
# ---------------------------------------------------------------------------


def _assert_all_ended_once(exporter: _InMemorySpanExporter) -> None:
    ids = [s.context.span_id for s in exporter.get_finished_spans()]
    assert len(ids) == len(set(ids)), "a span was exported (ended) more than once"


def _assert_processor_state_empty() -> None:
    processor = struct_agents._active_processor
    assert processor is not None
    assert processor._spans == {}
    assert processor._traces == {}


@pytest.mark.asyncio
async def test_abandoned_stream_ends_every_span_once_and_logs_nothing(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    api = _weather_api()

    result = Runner.run_streamed(_weather_agent(api), "Weather in Paris?")
    async for _ in result.stream_events():
        break  # client walks away after the first event
    result.cancel()
    with contextlib.suppress(asyncio.CancelledError, Exception):
        if result.run_loop_task is not None:
            await result.run_loop_task
    await asyncio.sleep(0.05)

    assert _loud_records(caplog) == []
    _assert_all_ended_once(span_exporter)
    assert _named(span_exporter, "invoke_agent Agent workflow")
    _assert_processor_state_empty()
    assert not is_genai_suppressed()


@pytest.mark.asyncio
async def test_cancel_during_model_call_ends_spans_and_clears_suppression(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk(ContentCaptureMode.EVENT_ONLY)
    api = _weather_api()
    api.release = asyncio.Event()  # the model call never returns

    task = asyncio.create_task(Runner.run(_weather_agent(api), "Weather?"))
    await api.entered.wait()
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task

    assert _loud_records(caplog) == []
    _assert_all_ended_once(span_exporter)
    assert len(_named(span_exporter, "chat")) == 1
    _assert_processor_state_empty()
    assert not is_genai_suppressed()


@pytest.mark.asyncio
async def test_span_finished_on_another_task_skips_the_detach(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk(ContentCaptureMode.NONE)

    with trace("Cross-task workflow"):
        span = response_span()
        span.start(mark_as_current=False)

        async def finish_elsewhere() -> None:
            span.finish(reset_current=False)

        await asyncio.create_task(finish_elsewhere())

    assert _loud_records(caplog) == []
    assert len(_named(span_exporter, "chat")) == 1
    _assert_all_ended_once(span_exporter)
    _assert_processor_state_empty()


def test_trace_end_ends_spans_left_open(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.NONE)

    with trace("Leaky workflow"):
        response_span().start()  # never finished

    chat = _one(span_exporter, "chat")
    assert chat.status.status_code == StatusCode.ERROR
    assert chat.attributes["error.type"] == "_OTHER"
    _assert_all_ended_once(span_exporter)
    _assert_processor_state_empty()
    assert not is_genai_suppressed()


@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.SPAN_ONLY])
def test_a_span_error_message_is_kept_as_given_and_never_stringified(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, mode: ContentCaptureMode
) -> None:
    """the Agents error message is the status only in span-content modes. It is
    passed through as given: a ``str`` subclass whose ``__str__`` raises still lets the span
    end."""
    from agents.tracing import SpanError

    class Hostile(str):
        def __str__(self) -> str:
            raise KeyboardInterrupt

    message = Hostile("tool failed for SECRET input")
    make_sdk(mode)
    with trace("Failing workflow"):
        span = function_span("lookup")
        span.start()
        span.set_error(SpanError(message=message, data=None))
        span.finish()

    tool = _one(span_exporter, "execute_tool lookup")
    assert tool.status.status_code == StatusCode.ERROR
    expected = message if mode is ContentCaptureMode.SPAN_ONLY else "error"
    assert tool.status.description == expected
    _assert_all_ended_once(span_exporter)
    _assert_processor_state_empty()


def test_abandoned_nested_spans_restore_the_hosts_context(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    # Spans still open at trace end unwind newest first, so the host's span is
    # current afterwards, not an ended tool or model span. Repeated: an
    # unordered cleanup would pass a single run by chance.
    sdk = make_sdk(ContentCaptureMode.NONE)
    host = sdk.get_tracer("host")
    with host.start_as_current_span("POST /chat") as outer:
        for _ in range(8):
            with trace("Leaky nested workflow"):
                function_span("lookup").start(mark_as_current=True)
                response_span().start(mark_as_current=True)
                function_span("inner").start(mark_as_current=True)
                response_span().start(mark_as_current=True)
            assert otel_trace.get_current_span() is outer
            assert not is_genai_suppressed()
        with host.start_as_current_span("SELECT orders") as later:
            pass

    assert later.parent is not None and later.parent.span_id == outer.get_span_context().span_id
    assert len(_named(span_exporter, "execute_tool")) == 16
    _assert_all_ended_once(span_exporter)
    _assert_processor_state_empty()


def test_an_abandoned_top_level_agent_fails_the_run(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.NONE)

    with trace("Interrupted workflow"):
        agent_span(name="Assistant").start(mark_as_current=True)
        response_span().start(mark_as_current=True)

    root = _one(span_exporter, "invoke_agent Interrupted workflow")
    assert _one(span_exporter, "invoke_agent Assistant").status.status_code == StatusCode.ERROR
    assert _one(span_exporter, "chat").status.status_code == StatusCode.ERROR
    assert root.status.status_code == StatusCode.ERROR
    _assert_all_ended_once(span_exporter)
    _assert_processor_state_empty()


def test_a_trace_started_before_init_is_adopted_and_cleaned_up(
    span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter
) -> None:
    # Processors registered during an active trace never see its start; its
    # spans are still tracked, parented under the host's span, and ended when
    # the trace ends.
    with trace("Earlier workflow"):
        _make_sdk(span_exporter, log_exporter, ContentCaptureMode.NONE)
        response_span().start(mark_as_current=True)  # never finished
        assert otel_trace.get_current_span().is_recording()

    chat = _one(span_exporter, "chat")
    assert chat.parent is None
    assert chat.status.status_code == StatusCode.ERROR
    assert not _named(span_exporter, "invoke_agent")
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN
    assert not is_genai_suppressed()
    _assert_all_ended_once(span_exporter)
    _assert_processor_state_empty()


@pytest.mark.asyncio
async def test_handler_state_is_empty_after_many_runs(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.NONE)
    for _ in range(5):
        await Runner.run(_weather_agent(_weather_api()), "Weather?")
    _assert_processor_state_empty()
    _assert_all_ended_once(span_exporter)


def test_sync_run_works(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk(ContentCaptureMode.NONE)
    result = Runner.run_sync(_weather_agent(_weather_api()), "Weather?")
    assert result.final_output == "Rainy in Paris."
    assert _named(span_exporter, "invoke_agent Agent workflow")
    _assert_processor_state_empty()


# ---------------------------------------------------------------------------
# Serving model — SSE endpoint with a mid-stream client disconnect
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_sse_endpoint_disconnect_mid_stream(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    from fastapi import FastAPI
    from fastapi.responses import StreamingResponse

    caplog.set_level(logging.DEBUG)
    make_sdk(ContentCaptureMode.EVENT_ONLY)
    api = _weather_api()
    api.release = asyncio.Event()  # the model call is still streaming when the client leaves
    finished = False
    app = FastAPI()

    @app.get("/chat")
    async def chat() -> StreamingResponse:
        async def events() -> AsyncIterator[str]:
            nonlocal finished
            result = Runner.run_streamed(_weather_agent(api), "Weather in Paris?")
            try:
                await api.entered.wait()  # the model call is open
                yield "data: open\n\n"
                async for event in result.stream_events():
                    yield f"data: {event.type}\n\n"
                finished = True
            finally:
                result.cancel()

        return StreamingResponse(events(), media_type="text/event-stream")

    sent = await stream_until_disconnect(app, "/chat", chunks_before_disconnect=1)
    await asyncio.sleep(0.1)

    # Events already queued before the model call may still go out; the run
    # itself never finishes because its model call is still open.
    assert sent >= 1 and not finished, "the client must leave while the run is still streaming"
    assert len(api.requests) == 1
    assert _loud_records(caplog) == []
    _assert_all_ended_once(span_exporter)
    # Named by the requested model, recorded before the call was cut off.
    _one(span_exporter, "chat gpt-5.5")
    assert _named(span_exporter, "invoke_agent Agent workflow")
    _assert_processor_state_empty()
    assert not is_genai_suppressed()


# ---------------------------------------------------------------------------
# Fault isolation
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
@pytest.mark.parametrize("method", ["set_attribute", "set_status", "end"])
async def test_broken_spans_never_break_the_run(
    make_sdk: Any, caplog: pytest.LogCaptureFixture, method: str
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    processor = struct_agents._active_processor
    assert processor is not None
    processor._tracer = make_throwing_tracer(
        processor._tracer, lambda real: ThrowingSpan(real, method)
    )

    result = await Runner.run(_weather_agent(_weather_api()), "Weather?")

    assert result.final_output == "Rainy in Paris."
    assert _loud_records(caplog) == []
    assert not is_genai_suppressed()


@pytest.mark.asyncio
async def test_a_raising_tracer_never_breaks_the_run(
    make_sdk: Any, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    processor = struct_agents._active_processor
    assert processor is not None

    class _Broken:
        def start_span(self, *args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("tracer down")

    processor._tracer = _Broken()

    result = await Runner.run(_weather_agent(_weather_api()), "Weather?")

    assert result.final_output == "Rainy in Paris."
    assert _loud_records(caplog) == []
    _assert_processor_state_empty()


def test_hostile_span_data_never_raises_or_logs(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)

    class Hostile:
        def __getattr__(self, name: str) -> Any:
            raise RuntimeError(f"no {name}")

        def __str__(self) -> str:
            raise RuntimeError("no str")

        __repr__ = __str__

    with trace("Hostile workflow", group_id="g-1"):
        with function_span("lookup") as tool:
            tool.span_data.input = Hostile()  # type: ignore[assignment]
            tool.span_data.output = Hostile()
        with response_span() as model_call:
            model_call.span_data.response = Hostile()  # type: ignore[assignment]
            model_call.span_data.input = Hostile()  # type: ignore[assignment]
            model_call.span_data.usage = {"input_tokens": Hostile()}  # type: ignore[dict-item]
        with generation_span(model="m", model_config=Hostile()) as generation:  # type: ignore[arg-type]
            generation.span_data.input = [Hostile()]  # type: ignore[list-item]
            generation.span_data.output = [{"output": [Hostile()]}]

    assert _loud_records(caplog) == []
    _assert_all_ended_once(span_exporter)
    _assert_processor_state_empty()
    assert {s.name.split(" ")[0] for s in span_exporter.get_finished_spans()} == {
        "invoke_agent",
        "execute_tool",
        "chat",
    }


# ---------------------------------------------------------------------------
# Activation
# ---------------------------------------------------------------------------


def test_patch_registers_once_and_keeps_host_processors(
    span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter
) -> None:
    class HostProcessor:
        def on_trace_start(self, t: Any) -> None: ...
        def on_trace_end(self, t: Any) -> None: ...
        def on_span_start(self, s: Any) -> None: ...
        def on_span_end(self, s: Any) -> None: ...
        def shutdown(self) -> None: ...
        def force_flush(self) -> None: ...

    host = HostProcessor()
    set_trace_processors([host])  # type: ignore[list-item]
    sdk = _make_sdk(span_exporter, log_exporter, ContentCaptureMode.NONE)
    struct_agents.patch(sdk)  # second call is a no-op

    processors = get_trace_provider()._multi_processor._processors  # type: ignore[attr-defined]
    assert processors[0] is host
    assert [p for p in processors if isinstance(p, struct_agents.StructTracingProcessor)] == [
        struct_agents._active_processor
    ]

    struct_agents.unpatch()
    assert get_trace_provider()._multi_processor._processors == (host,)  # type: ignore[attr-defined]


def test_a_callback_struct_does_not_implement_is_the_agents_sdks_own(
    make_sdk: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    """From 0.27.0 the Agents SDK adds optional callbacks. It looks each one up on
    the processor's class, skips its own default and logs an error for a class
    without one."""
    monkeypatch.setattr(TracingProcessor, "on_something_new", lambda self, span: None, raising=False)
    make_sdk(ContentCaptureMode.NONE)
    processor = type(struct_agents.get_tracing_processor())
    assert issubclass(processor, TracingProcessor)
    assert processor.on_something_new is TracingProcessor.on_something_new


def test_a_newly_required_callback_does_not_stop_the_recording(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch
) -> None:
    required = abc.abstractmethod(lambda self, span: None)
    monkeypatch.setattr(TracingProcessor, "on_something_required", required, raising=False)
    abc.update_abstractmethods(TracingProcessor)
    try:
        make_sdk(ContentCaptureMode.NONE)
        Runner.run_sync(_weather_agent(_weather_api()), "Weather?")
        assert _named(span_exporter, "invoke_agent Agent workflow")
    finally:
        monkeypatch.undo()
        abc.update_abstractmethods(TracingProcessor)


def test_replacing_processors_after_init_can_keep_structs(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.NONE)
    processor = struct_agents.get_tracing_processor()
    assert processor is struct_agents._active_processor

    set_trace_processors([processor])  # type: ignore[list-item]
    Runner.run_sync(_weather_agent(_weather_api()), "Weather?")

    assert _named(span_exporter, "invoke_agent Agent workflow")


def test_a_local_agents_package_is_never_imported(
    tmp_path: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    package = tmp_path / "agents"
    package.mkdir()
    (package / "__init__.py").write_text("raise RuntimeError('customer module imported')\n")
    saved = {name: mod for name, mod in sys.modules.items() if name == "agents" or name.startswith("agents.")}
    for name in saved:
        monkeypatch.delitem(sys.modules, name)
    monkeypatch.syspath_prepend(str(tmp_path))

    assert struct_agents._provided_by_distribution() is False
    with pytest.raises(ImportError):
        struct_agents.patch(StructSDK())
    assert "agents" not in sys.modules


def test_tracing_disabled_leaves_only_the_provider_patch_spans(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk(ContentCaptureMode.NONE)
    Runner.run_sync(
        _weather_agent(_weather_api()), "Weather?", run_config=RunConfig(tracing_disabled=True)
    )
    spans = span_exporter.get_finished_spans()
    # The Agents SDK creates no spans, so nothing suppresses the OpenAI patch:
    # each non-streamed Responses call is a root chat span of its own.
    assert [s.name for s in spans] == ["chat gpt-5.5"] * 2
    assert {s.instrumentation_scope.name for s in spans} == {"struct-sdk-openai"}
    # The Agents SDK passes ``omit`` for unset settings; none may reach an
    # attribute (OpenTelemetry would log a WARNING per call).
    assert _loud_records(caplog) == []


def test_get_current_span_is_untouched_by_the_processor(make_sdk: Any) -> None:
    make_sdk(ContentCaptureMode.NONE)
    before = otel_trace.get_current_span()
    Runner.run_sync(_weather_agent(_weather_api()), "Weather?")
    assert otel_trace.get_current_span() is before
