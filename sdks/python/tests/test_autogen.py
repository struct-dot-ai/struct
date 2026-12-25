"""Microsoft AutoGen instrumentation — conformance, ownership, content,
lifecycle and fault-isolation tests.

Exercises REAL ``AssistantAgent`` runs and ``OpenAIChatCompletionClient`` /
``AzureOpenAIChatCompletionClient`` calls with HTTP mocked under the openai SDK
client they build. AutoGen traces its own agents and tools through the global
tracer provider; tests put Struct's provider there, as owned full-app mode does.

In event modes a model call's content arrives as ONE
``gen_ai.client.inference.operation.details`` log record linked to its
``chat`` span, never as per-message events.
"""

from __future__ import annotations

import asyncio
import json
import logging
import threading
import types
from typing import Any, AsyncIterator, Optional, Sequence

import httpx
import openai
import pytest
from autogen_agentchat.agents import AssistantAgent
from autogen_core.models import (
    AssistantMessage,
    FunctionExecutionResult,
    FunctionExecutionResultMessage,
    SystemMessage,
    UserMessage,
)
from autogen_core import FunctionCall
from autogen_ext.models.openai import AzureOpenAIChatCompletionClient, OpenAIChatCompletionClient
from opentelemetry import trace as otel_trace
from opentelemetry._logs import SeverityNumber
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from ._exporters import GenAILogExporter as InMemoryLogExporter
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExporter, SpanExportResult
from opentelemetry.trace import SpanKind, StatusCode

import struct_sdk.autogen as struct_autogen
import struct_sdk.openai as struct_openai
from struct_sdk.core import (
    ContentCaptureMode,
    StructSDK,
    _patched_integrations,
    is_genai_suppressed,
    reset_genai,
    suppress_genai_token,
)
from tests.asgi_disconnect import stream_until_disconnect
from tests.fault_injection import ThrowingSpan, make_throwing_tracer
from tests.framework_calls import framework_call_ends_on_another_task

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
    struct_autogen.unpatch()
    # A test may patch the openai client underneath AutoGen's (or run init(),
    # which patches it too), bound to an SDK that is gone afterwards.
    struct_openai.unpatch()
    _patched_integrations.clear()


@pytest.fixture(autouse=True)
def _no_network(monkeypatch: pytest.MonkeyPatch) -> None:
    def deny(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("test_autogen reached the real network")

    monkeypatch.setattr(httpx.HTTPTransport, "handle_request", deny)
    monkeypatch.setattr(httpx.AsyncHTTPTransport, "handle_async_request", deny)


@pytest.fixture()
def make_sdk(
    span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, monkeypatch: pytest.MonkeyPatch
) -> Any:
    def make(mode: ContentCaptureMode = ContentCaptureMode.NONE, global_provider: bool = True) -> StructSDK:
        struct_autogen.unpatch()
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
        if global_provider:
            # AutoGen traces through the global provider; owned full-app mode
            # makes that Struct's. The global can be set only once per process,
            # so tests swap it directly.
            monkeypatch.setattr(otel_trace, "_TRACER_PROVIDER", sdk._tracer_provider)
        struct_autogen.patch(sdk)
        return sdk

    return make


# ---------------------------------------------------------------------------
# Mocked provider
# ---------------------------------------------------------------------------

_TOOL_CALL = {"id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": '{"city": "Paris"}'}}


class _OpenAI:
    """A chat-completions endpoint: a tool call when tools are offered first, then the answer."""

    def __init__(self, status_code: int = 200, tool_first: bool = True, reasoning: Optional[str] = None) -> None:
        self.status_code = status_code
        self.tool_first = tool_first
        self.reasoning = reasoning
        self.requests: list[dict[str, Any]] = []
        self.suppressed_during_call: list[bool] = []
        self.release: Optional[asyncio.Event] = None
        self.entered = asyncio.Event()

    async def _respond(self, request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content)
        self.requests.append(body)
        self.suppressed_during_call.append(is_genai_suppressed())
        self.entered.set()
        if self.release is not None:
            await self.release.wait()
        if self.status_code >= 400:
            return httpx.Response(self.status_code, json={"error": {"message": "boom", "type": "server_error"}})
        if self.tool_first and len(self.requests) % 2 == 1 and body.get("tools"):
            message: dict[str, Any] = {"role": "assistant", "content": None, "tool_calls": [_TOOL_CALL]}
            finish = "tool_calls"
        else:
            message, finish = {"role": "assistant", "content": "Rainy in Paris."}, "stop"
            if self.reasoning is not None:
                message["reasoning_content"] = self.reasoning
        return httpx.Response(
            200,
            json={
                "id": f"chatcmpl-{len(self.requests)}",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-4.1-mini-2025-04-14",
                "choices": [{"index": 0, "message": message, "finish_reason": finish}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55},
            },
        )

    def _http(self) -> httpx.AsyncClient:
        return httpx.AsyncClient(transport=httpx.MockTransport(self._respond))

    def client(self, **kwargs: Any) -> OpenAIChatCompletionClient:
        client = OpenAIChatCompletionClient(
            model="gpt-4.1-mini", api_key="test-not-real", temperature=0.3, max_tokens=64, **kwargs
        )
        client._client = openai.AsyncOpenAI(api_key="test-not-real", max_retries=0, http_client=self._http())
        return client

    def azure(self) -> AzureOpenAIChatCompletionClient:
        client = AzureOpenAIChatCompletionClient(
            model="gpt-4.1-mini",
            azure_deployment="mini",
            azure_endpoint="https://example.openai.azure.com",
            api_version="2025-04-01-preview",
            api_key="test-not-real",
        )
        client._client = openai.AsyncAzureOpenAI(
            api_key="test-not-real",
            azure_endpoint="https://example.openai.azure.com",
            api_version="2025-04-01-preview",
            max_retries=0,
            http_client=self._http(),
        )
        return client


async def get_weather(city: str) -> str:
    """Current weather for a city."""
    return f"14C and raining in {city}"


def _agent(client: Any, name: str = "weather") -> AssistantAgent:
    return AssistantAgent(
        name=name, model_client=client, tools=[get_weather], reflect_on_tool_use=True, system_message="Be brief."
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
    """Every log record belongs to a ``chat`` span, one per chat span."""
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


_CONVERSATION = [
    SystemMessage(content="Be brief."),
    UserMessage(content="Weather in Paris?", source="user"),
    AssistantMessage(content=[FunctionCall(id="call_1", name="get_weather", arguments='{"city": "Paris"}')], source="weather"),
    FunctionExecutionResultMessage(content=[FunctionExecutionResult(content="rainy", name="get_weather", call_id="call_1")]),
]


# A plain ToolSchema dict, which AutoGen accepts next to Tool objects.
_LOOKUP_SCHEMA = {
    "name": "lookup",
    "description": "Look a city up.",
    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]},
}


# ---------------------------------------------------------------------------
# Semconv conformance
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_an_agent_run_gets_chat_spans_under_autogens_agent_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    result = await _agent(_OpenAI().client()).run(task="Weather in Paris?")

    assert result.messages[-1].content == "Rainy in Paris."
    agent = _one(span_exporter, "invoke_agent weather")
    tool = _one(span_exporter, "execute_tool get_weather")
    chats = sorted(_spans(span_exporter, "chat"), key=lambda s: s.start_time or 0)
    assert agent.instrumentation_scope is not None and agent.instrumentation_scope.name == "autogen-core"
    assert tool.parent is not None and tool.parent.span_id == agent.context.span_id
    assert tool.attributes["gen_ai.tool.call.id"] == "call_1"
    assert len(chats) == 2
    for chat in chats:
        assert chat.name == "chat gpt-4.1-mini"
        assert chat.kind == SpanKind.CLIENT
        assert chat.instrumentation_scope is not None and chat.instrumentation_scope.name == "struct-sdk-autogen"
        assert chat.parent is not None and chat.parent.span_id == agent.context.span_id
        attrs = chat.attributes
        assert attrs["gen_ai.operation.name"] == "chat"
        assert attrs["gen_ai.provider.name"] == "openai"
        assert attrs["gen_ai.request.model"] == "gpt-4.1-mini"
        assert attrs["gen_ai.request.temperature"] == 0.3
        assert attrs["gen_ai.request.max_tokens"] == 64
        assert attrs["gen_ai.usage.input_tokens"] == 50
        assert attrs["gen_ai.usage.output_tokens"] == 5
        assert chat.status.status_code == StatusCode.OK
    assert chats[0].attributes["gen_ai.response.finish_reasons"] == ("function_calls",)
    assert chats[1].attributes["gen_ai.response.finish_reasons"] == ("stop",)


@pytest.mark.asyncio
async def test_struct_agent_session_reaches_autogens_spans_and_the_chats(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    sdk = make_sdk()
    async with sdk.agent(name="support", session_id="sess-ag"):
        await _agent(_OpenAI().client()).run(task="Weather in Paris?")

    support = _one(span_exporter, "invoke_agent support")
    weather = _one(span_exporter, "invoke_agent weather")
    assert weather.parent is not None and weather.parent.span_id == support.context.span_id
    for span in _spans(span_exporter, "invoke_agent") + _spans(span_exporter, "execute_tool") + _spans(span_exporter, "chat"):
        assert span.attributes.get("gen_ai.conversation.id") == "sess-ag", span.name
    assert support.attributes["gen_ai.provider.name"] == "openai"


@pytest.mark.asyncio
async def test_an_azure_client_reports_the_azure_provider(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk()
    await _OpenAI().azure().create([UserMessage(content="hi", source="user")])
    assert _one(span_exporter, "chat").attributes["gen_ai.provider.name"] == "azure.ai.openai"


@pytest.mark.asyncio
async def test_an_openai_compatible_endpoint_reports_its_provider(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    api = _OpenAI()
    client = api.client()
    client._client = openai.AsyncOpenAI(
        api_key="test-not-real", base_url="https://api.groq.com/openai/v1", max_retries=0, http_client=api._http()
    )
    await client.create([UserMessage(content="hi", source="user")])
    assert _one(span_exporter, "chat").attributes["gen_ai.provider.name"] == "groq"


@pytest.mark.asyncio
async def test_a_per_call_model_and_settings_override_what_the_span_records(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    # AutoGen copies the client's create args and updates them with the call's
    # extra_create_args, any Mapping; the span must describe the request sent.
    make_sdk()
    api = _OpenAI()
    overrides = types.MappingProxyType({"model": "gpt-4.1", "temperature": 0.9, "max_tokens": 24})
    await api.client().create([UserMessage(content="hi", source="user")], extra_create_args=overrides)

    sent = api.requests[0]
    assert (sent["model"], sent["temperature"], sent["max_tokens"]) == ("gpt-4.1", 0.9, 24)
    chat = _one(span_exporter, "chat")
    assert chat.name == "chat gpt-4.1"
    assert chat.attributes["gen_ai.request.model"] == "gpt-4.1"
    assert chat.attributes["gen_ai.request.temperature"] == 0.9
    assert chat.attributes["gen_ai.request.max_tokens"] == 24


@pytest.mark.asyncio
async def test_without_the_global_provider_chat_spans_still_reach_struct(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    # AI-only mode with no host OpenTelemetry: AutoGen's own spans go nowhere.
    make_sdk(global_provider=False)
    await _agent(_OpenAI().client()).run(task="Weather in Paris?")
    assert len(_spans(span_exporter, "chat")) == 2
    assert _spans(span_exporter, "invoke_agent") == []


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
    from autogen_core.tools import FunctionTool

    make_sdk(mode)
    tool = FunctionTool(get_weather, description="Current weather for a city.")
    await _OpenAI(tool_first=False).client().create(_CONVERSATION, tools=[tool, _LOOKUP_SCHEMA])

    events_on = mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    span_on = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    chat = _one(span_exporter, "chat")
    attrs = chat.attributes
    assert attrs["gen_ai.usage.input_tokens"] == 50
    assert attrs["struct.input.message_count"] == 4

    def check(content: dict[str, Any]) -> None:
        """The call's content, as span JSON or as the call's record."""
        messages = content["gen_ai.input.messages"]
        # System messages are chat history: they stay in the input messages.
        assert [m["role"] for m in messages] == ["system", "user", "assistant", "tool"]
        assert messages[0]["parts"] == [{"type": "text", "content": "Be brief."}]
        assert messages[1]["parts"] == [{"type": "text", "content": "Weather in Paris?"}]
        assert messages[2]["parts"] == [
            {"type": "tool_call", "name": "get_weather", "id": "call_1", "arguments": {"city": "Paris"}}
        ]
        assert messages[3]["parts"] == [{"type": "tool_call_response", "response": "rainy", "id": "call_1"}]
        assert content["gen_ai.output.messages"] == [
            {"role": "assistant", "parts": [{"type": "text", "content": "Rainy in Paris."}], "finish_reason": "stop"}
        ]
        definitions = content["gen_ai.tool.definitions"]
        assert [(d["type"], d["name"]) for d in definitions] == [("function", "get_weather"), ("function", "lookup")]
        assert definitions[0]["description"] == "Current weather for a city."
        assert definitions[0]["parameters"]["properties"]["city"]["type"] == "string"
        assert definitions[1]["parameters"] == _LOOKUP_SCHEMA["parameters"]
        assert "gen_ai.system_instructions" not in content

    if span_on:
        check({k: json.loads(v) for k, v in attrs.items() if k in CONTENT_KEYS})
    else:
        for key in CONTENT_KEYS:
            assert key not in attrs

    if events_on:
        # One operation.details record for the call, linked to its chat span and
        # written when it ends; the skeleton comes from the span.
        assert len(log_exporter.get_finished_logs()) == 1
        record = _call_detail(log_exporter, chat)
        check(record)
        assert record["gen_ai.operation.name"] == "chat"
        assert record["gen_ai.provider.name"] == "openai"
        assert record["gen_ai.request.model"] == "gpt-4.1-mini"
        assert record["gen_ai.request.temperature"] == 0.3
        assert record["gen_ai.request.max_tokens"] == 64
        assert record["gen_ai.response.finish_reasons"] == ["stop"]
        assert record["gen_ai.usage.input_tokens"] == 50
        assert record["gen_ai.usage.output_tokens"] == 5
    else:
        assert log_exporter.get_finished_logs() == ()


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", ALL_MODES)
async def test_image_bytes_and_thoughts_are_never_sent(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    from autogen_core import Image
    from PIL import Image as PILImage

    make_sdk(mode)
    image = Image(PILImage.new("RGB", (4, 4), "red"))
    conversation = [
        UserMessage(content=["What is in this picture?", image], source="user"),
        AssistantMessage(
            content=[FunctionCall(id="call_1", name="get_weather", arguments='{"city": "Paris"}')],
            thought="SECRET-THOUGHT-IN",
            source="weather",
        ),
        FunctionExecutionResultMessage(content=[FunctionExecutionResult(content="rainy", name="get_weather", call_id="call_1")]),
    ]
    api = _OpenAI(tool_first=False, reasoning="SECRET-THOUGHT-OUT")
    result = await api.client().create(conversation)

    assert result.thought == "SECRET-THOUGHT-OUT"  # AutoGen read it; Struct must not send it
    assert image.to_base64() in json.dumps(api.requests[0])  # the image did reach the model
    exported = [json.dumps(dict(s.attributes or {})) for s in span_exporter.get_finished_spans()]
    exported += [json.dumps(dict(r.log_record.attributes or {})) for r in log_exporter.get_finished_logs()]
    for text in exported:
        assert "SECRET-THOUGHT" not in text
        assert image.to_base64()[:64] not in text
    user_parts = [
        {"type": "text", "content": "What is in this picture?"},
        {"type": "blob", "modality": "image", "mime_type": "image/png"},
    ]
    if mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT):
        user = json.loads(_one(span_exporter, "chat").attributes["gen_ai.input.messages"])[0]
        assert user["parts"] == user_parts
    if mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT):
        record = _call_detail(log_exporter, _one(span_exporter, "chat"))
        assert record["gen_ai.input.messages"][0]["parts"] == user_parts


@pytest.mark.asyncio
async def test_without_content_capture_messages_are_counted_not_mapped(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    make_sdk(ContentCaptureMode.NONE)
    calls: list[str] = []
    monkeypatch.setattr(struct_autogen, "_messages", lambda messages: calls.append("_messages") or [])
    monkeypatch.setattr(struct_autogen, "_assistant_parts", lambda content: calls.append("_assistant_parts") or [])
    monkeypatch.setattr(struct_autogen, "_tool_schema", lambda tool: calls.append("_tool_schema") or {})
    monkeypatch.setattr(struct_autogen, "truncate_and_serialize", lambda value: calls.append("serialize") or "[]")
    await _OpenAI(tool_first=False).client().create(_CONVERSATION, tools=[_LOOKUP_SCHEMA])
    assert calls == []  # no message, answer or tool definition built
    assert _one(span_exporter, "chat").attributes["struct.input.message_count"] == 4
    assert log_exporter.get_finished_logs() == ()


# ---------------------------------------------------------------------------
# Owner per span
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.EVENT_ONLY])
async def test_the_call_runs_with_the_key_held_and_released(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, mode: ContentCaptureMode
) -> None:
    sdk = make_sdk(mode)
    struct_openai.patch(sdk)
    api = _OpenAI()
    await _agent(api.client()).run(task="Weather in Paris?")
    assert api.suppressed_during_call == [True, True]
    assert not is_genai_suppressed()
    # Struct's OpenAI patch underneath added no span and no record: one chat
    # span per model call, AutoGen's, and in event modes its one record.
    chats = _spans(span_exporter, "chat")
    assert len(chats) == 2
    assert all(c.instrumentation_scope is not None and c.instrumentation_scope.name == "struct-sdk-autogen" for c in chats)
    if mode == ContentCaptureMode.EVENT_ONLY:
        _one_record_per_chat(log_exporter, span_exporter)
    else:
        assert log_exporter.get_finished_logs() == ()


@pytest.mark.asyncio
async def test_a_framework_that_owns_the_call_suppresses_the_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    pair = suppress_genai_token()
    try:
        await _OpenAI().client().create([UserMessage(content="hi", source="user")])
    finally:
        reset_genai(pair)
    assert _spans(span_exporter, "chat") == []


@pytest.mark.asyncio
async def test_a_call_after_a_frameworks_own_has_a_span(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk()
    await framework_call_ends_on_another_task()
    await _OpenAI().client().create([UserMessage(content="hi", source="user")])
    assert len(_spans(span_exporter, "chat")) == 1


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.EVENT_ONLY])
async def test_streaming_passes_through_without_a_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, mode: ContentCaptureMode
) -> None:
    make_sdk(mode)  # init() patches the openai client underneath too, as in an app
    api = _OpenAI()
    client = api.client()

    async def stream_respond(request: httpx.Request) -> httpx.Response:
        chunks = [
            {"choices": [{"index": 0, "delta": {"role": "assistant", "content": "Rainy."}, "finish_reason": None}]},
            {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
        ]
        text = "".join(
            "data: " + json.dumps({"id": "c", "object": "chat.completion.chunk", "created": 1, "model": "gpt-4.1-mini", **c}) + "\n\n"
            for c in chunks
        )
        return httpx.Response(200, content=(text + "data: [DONE]\n\n").encode(), headers={"content-type": "text/event-stream"})

    client._client = openai.AsyncOpenAI(
        api_key="test-not-real", max_retries=0, http_client=httpx.AsyncClient(transport=httpx.MockTransport(stream_respond))
    )
    items = [item async for item in client.create_stream([UserMessage(content="hi", source="user")])]
    assert items[-1].content == "Rainy."
    # AutoGen's wrapper adds no span: the stream is the OpenAI patch's one chat
    # span and, in event modes, its one record; never both.
    chats = _spans(span_exporter, "chat")
    assert [c.instrumentation_scope.name for c in chats if c.instrumentation_scope] == ["struct-sdk-openai"]
    if mode == ContentCaptureMode.EVENT_ONLY:
        _one_record_per_chat(log_exporter, span_exporter)
        assert _call_detail(log_exporter, chats[0])["gen_ai.output.messages"][0]["parts"] == [
            {"type": "text", "content": "Rainy."}
        ]
    else:
        assert log_exporter.get_finished_logs() == ()


# ---------------------------------------------------------------------------
# Errors and fault isolation
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.EVENT_ONLY])
async def test_api_errors_re_raise_unchanged_and_mark_the_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, mode: ContentCaptureMode
) -> None:
    make_sdk(mode)
    with pytest.raises(openai.InternalServerError):
        await _OpenAI(status_code=500).client().create([UserMessage(content="hi", source="user")])
    chat = _one(span_exporter, "chat")
    assert chat.status.status_code == StatusCode.ERROR
    assert chat.attributes["error.type"] == "InternalServerError"
    assert not is_genai_suppressed()
    if mode == ContentCaptureMode.EVENT_ONLY:
        # The call's one record still carries what was sent, and the error; no output.
        _one_record_per_chat(log_exporter, span_exporter)
        detail = _call_detail(log_exporter, chat)
        assert detail["error.type"] == "InternalServerError"
        assert detail["gen_ai.input.messages"] == [{"role": "user", "parts": [{"type": "text", "content": "hi"}]}]
        assert "gen_ai.output.messages" not in detail
    else:
        assert log_exporter.get_finished_logs() == ()


@pytest.mark.asyncio
async def test_the_host_exception_reaches_the_caller_as_the_same_object(
    make_sdk: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    from autogen_ext.models.openai import BaseOpenAIChatCompletionClient

    class Hostile(Exception):
        def __str__(self) -> str:
            raise RuntimeError("no str")

    boom = Hostile()

    async def failing(self: Any, *args: Any, **kwargs: Any) -> Any:
        raise boom

    struct_autogen.unpatch()
    monkeypatch.setattr(BaseOpenAIChatCompletionClient, "create", failing)
    make_sdk()
    with pytest.raises(Hostile) as caught:
        await _OpenAI().client().create([UserMessage(content="hi", source="user")])
    assert caught.value is boom


@pytest.mark.asyncio
@pytest.mark.parametrize("method", ["set_attribute", "set_status", "end"])
async def test_broken_spans_never_break_the_run(
    make_sdk: Any, caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch, method: str
) -> None:
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    struct_autogen.unpatch()
    real = sdk.get_tracer
    monkeypatch.setattr(
        sdk, "get_tracer", lambda name="struct-sdk": make_throwing_tracer(real(name), lambda s: ThrowingSpan(s, method))
    )
    struct_autogen.patch(sdk)

    result = await _agent(_OpenAI().client()).run(task="Weather in Paris?")
    assert result.messages[-1].content == "Rainy in Paris."
    assert _loud_records(caplog) == []
    assert not is_genai_suppressed()


@pytest.mark.asyncio
async def test_hostile_messages_never_break_the_call(make_sdk: Any, caplog: pytest.LogCaptureFixture) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)

    class Weird:
        type = "UserMessage"

        @property
        def content(self) -> Any:
            raise RuntimeError("no content")

    from struct_sdk.autogen import _messages

    assert _messages([Weird(), object(), None]) == []
    result = await _OpenAI().client().create([UserMessage(content=["hi", "there"], source="user")])
    assert result.content == "Rainy in Paris."
    assert _loud_records(caplog) == []


# ---------------------------------------------------------------------------
# Activation, lifecycle and serving model
# ---------------------------------------------------------------------------


def test_patch_wraps_once_and_unpatch_restores(make_sdk: Any) -> None:
    from autogen_ext.models.openai import BaseOpenAIChatCompletionClient

    struct_autogen.unpatch()
    original = BaseOpenAIChatCompletionClient.create
    sdk = make_sdk()
    wrapped = BaseOpenAIChatCompletionClient.create
    assert wrapped is not original
    struct_autogen.patch(sdk)
    assert BaseOpenAIChatCompletionClient.create is wrapped
    struct_autogen.unpatch()
    assert BaseOpenAIChatCompletionClient.create is original


def test_struct_init_auto_instruments_autogen() -> None:
    from autogen_ext.models.openai import BaseOpenAIChatCompletionClient

    _patched_integrations.clear()
    struct_autogen.unpatch()
    sdk = StructSDK()
    sdk.init(ingest_key="pk-test-key", endpoint="http://localhost:4318", content_capture=ContentCaptureMode.NONE)
    assert "autogen_ext" in _patched_integrations
    assert getattr(BaseOpenAIChatCompletionClient.create, "__struct_wrapped__", False)


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.SPAN_AND_EVENT])
async def test_cancel_mid_call_ends_the_span_once(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter,
    caplog: pytest.LogCaptureFixture, mode: ContentCaptureMode,
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk(mode)
    api = _OpenAI()
    api.release = asyncio.Event()
    task = asyncio.create_task(api.client().create([UserMessage(content="hi", source="user")]))
    await asyncio.wait_for(api.entered.wait(), timeout=5)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task

    chat = _one(span_exporter, "chat")
    assert chat.status.status_code == StatusCode.ERROR
    assert chat.attributes["error.type"] == "CancelledError"
    if mode == ContentCaptureMode.SPAN_AND_EVENT:
        # The cancelled call's one record: its input and the error, no output.
        _one_record_per_chat(log_exporter, span_exporter)
        detail = _call_detail(log_exporter, chat)
        assert detail["error.type"] == "CancelledError"
        assert [m["role"] for m in detail["gen_ai.input.messages"]] == ["user"]
        assert "gen_ai.output.messages" not in detail
    else:
        assert log_exporter.get_finished_logs() == ()
    assert _loud_records(caplog) == []
    assert not is_genai_suppressed()
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


@pytest.mark.asyncio
async def test_concurrent_runs_keep_their_own_trees(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    sdk = make_sdk()

    async def one(session: str) -> None:
        async with sdk.agent(name=f"outer-{session}", session_id=session):
            await _agent(_OpenAI().client(), name=f"agent_{session}").run(task="Weather in Paris?")

    await asyncio.gather(*(one(f"s{i}") for i in range(3)))

    agents = {s.context.span_id: s for s in _spans(span_exporter, "invoke_agent agent_")}
    assert len(agents) == 3
    chats = _spans(span_exporter, "chat")
    assert len(chats) == 6
    for chat in chats:
        assert chat.parent is not None
        parent = agents[chat.parent.span_id]
        assert chat.attributes["gen_ai.conversation.id"] == parent.attributes["gen_ai.conversation.id"]


@pytest.mark.asyncio
async def test_sse_endpoint_disconnect_mid_stream(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter,
    caplog: pytest.LogCaptureFixture,
) -> None:
    from fastapi import FastAPI
    from fastapi.responses import StreamingResponse

    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.EVENT_ONLY)
    api = _OpenAI()
    api.release = asyncio.Event()  # the model request never returns on its own
    stream: dict[str, Any] = {"finished": False, "cancelled": False}
    app = FastAPI()

    @app.get("/chat")
    async def chat_endpoint() -> StreamingResponse:
        # The keepalive serving model: the run is a task, the endpoint streams
        # while it waits and cancels the run when the client goes away.
        async def events() -> AsyncIterator[str]:
            try:
                async with sdk.agent(name="support", session_id="sse-1"):
                    run = asyncio.ensure_future(_agent(api.client()).run(task="Weather in Paris?"))
                    stream["run"] = run
                    try:
                        await api.entered.wait()
                        yield ": keepalive\n\n"
                        result = await run
                        yield f"data: {result.messages[-1].content}\n\n"
                    finally:
                        run.cancel()
                stream["finished"] = True
            except asyncio.CancelledError:
                stream["cancelled"] = True
                raise

        return StreamingResponse(events(), media_type="text/event-stream")

    # The client goes away after the keepalive, while the model request is open.
    chunks = await stream_until_disconnect(app, "/chat", chunks_before_disconnect=1)
    with pytest.raises(asyncio.CancelledError):
        await stream["run"]

    assert chunks == 1
    assert (stream["finished"], stream["cancelled"]) == (False, True)
    assert len(api.requests) == 1
    assert _loud_records(caplog) == []
    ids = [s.context.span_id for s in span_exporter.get_finished_spans()]
    assert len(ids) == len(set(ids))
    chat = _one(span_exporter, "chat")
    assert chat.status.status_code == StatusCode.ERROR
    assert chat.attributes["error.type"] == "CancelledError"
    assert chat.attributes["gen_ai.conversation.id"] == "sse-1"
    weather = _one(span_exporter, "invoke_agent weather")
    support = _one(span_exporter, "invoke_agent support")
    assert chat.parent is not None and chat.parent.span_id == weather.context.span_id
    assert weather.parent is not None and weather.parent.span_id == support.context.span_id
    # The cut-off call's one record: its input, the error and the session; no output.
    _one_record_per_chat(log_exporter, span_exporter)
    detail = _call_detail(log_exporter, chat)
    assert (detail["error.type"], detail["gen_ai.conversation.id"]) == ("CancelledError", "sse-1")
    assert [m["role"] for m in detail["gen_ai.input.messages"]] == ["system", "user"]
    assert "gen_ai.output.messages" not in detail
    assert not is_genai_suppressed()
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN
