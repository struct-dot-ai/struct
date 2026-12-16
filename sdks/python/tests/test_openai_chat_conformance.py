"""OpenAI Chat Completions instrumentation — OTel GenAI conformance tests.

Mirrors ``test_openai_conformance.py`` (the Responses API suite) for
``chat.completions.create`` on the REAL ``openai.OpenAI`` / ``openai.AsyncOpenAI``
clients, with HTTP mocked at the httpx transport boundary — the layer directly
beneath the class-level patch, so a span asserted here is a span a customer
gets. Chat Completions is the surface OpenAI-compatible providers (vLLM, Groq,
Together, DeepSeek, xAI, Azure OpenAI) mostly serve.

Every test that depends on content capture names its mode explicitly: the
default mode is a product decision that changes independently of this suite.
In event modes a call's content arrives as ONE
``gen_ai.client.inference.operation.details`` log record linked to its chat
span, never as per-message events.

Streaming is covered in ``test_openai_streaming.py``.
"""

from __future__ import annotations

import json
import logging
from typing import Any

import httpx
import openai
import pytest
from opentelemetry._logs import SeverityNumber
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from ._exporters import GenAILogExporter as InMemoryLogExporter
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.trace import SpanKind, StatusCode

import struct_sdk.openai as struct_openai
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations
from tests.fault_injection import ThrowingSpan, make_throwing_tracer
from tests.test_openai_conformance import (
    _OPERATION_DETAILS,
    _InMemorySpanExporter,
    _find_span,
    _find_spans,
    _input_messages,
    _plain,
)

_ALL_MODES = [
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


def _make_sdk(
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    content_capture: ContentCaptureMode,
) -> StructSDK:
    struct_openai.unpatch()
    _patched_integrations.clear()
    s = StructSDK()
    s.init(
        ingest_key="pk-test-key",
        service_name="test-agent",
        endpoint="http://localhost:4318",
        content_capture=content_capture,
    )
    s._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))  # type: ignore[union-attr]
    s._logger_provider.add_log_record_processor(  # type: ignore[union-attr]
        SimpleLogRecordProcessor(log_exporter)
    )
    return s


@pytest.fixture()
def make_sdk(
    span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter
) -> Any:
    def factory(content_capture: ContentCaptureMode) -> StructSDK:
        return _make_sdk(span_exporter, log_exporter, content_capture)

    yield factory
    struct_openai.unpatch()
    _patched_integrations.clear()


@pytest.fixture()
def sdk(make_sdk: Any) -> StructSDK:
    """Span-and-event mode: every content signal is observable."""
    return make_sdk(ContentCaptureMode.SPAN_AND_EVENT)  # type: ignore[no-any-return]


_CONTENT_KEYS = (
    "gen_ai.input.messages",
    "gen_ai.output.messages",
    "gen_ai.system_instructions",
    "gen_ai.tool.definitions",
)


def _call_detail(log_exporter: InMemoryLogExporter, span: Any) -> dict[str, Any]:
    """The ONE ``operation.details`` record of the call ``span`` records.

    Asserts every log record is an operation.details record (no per-message
    ``gen_ai.*.message`` / ``gen_ai.choice`` events), exactly one is linked to
    ``span``, it was written when the span ended, and its content is
    structured. Returns its attributes, sequences as lists.
    """
    records = [r.log_record for r in log_exporter.get_finished_logs()]
    assert all(r.body == _OPERATION_DETAILS for r in records), [r.body for r in records]
    linked = [r for r in records if r.span_id == span.context.span_id]
    assert len(linked) == 1, f"expected one operation.details record for the call, got {len(linked)}"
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


# ---------------------------------------------------------------------------
# Transport-mocked real clients
# ---------------------------------------------------------------------------


def _chat_body(
    model: str = "gpt-5.5",
    message: dict[str, Any] | None = None,
    finish_reason: str = "stop",
    choices: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """A minimal, schema-valid Chat Completions JSON payload."""
    return {
        "id": "chatcmpl_abc123",
        "object": "chat.completion",
        "created": 1_700_000_000,
        "model": model,
        "choices": choices
        if choices is not None
        else [
            {
                "index": 0,
                "finish_reason": finish_reason,
                "logprobs": None,
                "message": message
                or {"role": "assistant", "content": "hi there", "refusal": None},
            }
        ],
        "usage": {
            "prompt_tokens": 100,
            "completion_tokens": 10,
            "total_tokens": 110,
            "prompt_tokens_details": {"cached_tokens": 40},
            "completion_tokens_details": {"reasoning_tokens": 0},
        },
    }


class _Recorder:
    """Captures every request body the mocked transport receives."""

    def __init__(self) -> None:
        self.bodies: list[dict[str, Any]] = []


def _make_sync_client(
    body: dict[str, Any] | None = None,
    status_code: int = 200,
    base_url: str | None = None,
    recorder: _Recorder | None = None,
) -> openai.OpenAI:
    def handler(request: httpx.Request) -> httpx.Response:
        if recorder is not None:
            recorder.bodies.append(json.loads(request.content))
        if status_code >= 400:
            return httpx.Response(status_code, json={"error": {"message": "boom"}})
        return httpx.Response(status_code, json=body or _chat_body())

    return openai.OpenAI(
        api_key="sk-test-not-real",
        http_client=httpx.Client(transport=httpx.MockTransport(handler)),
        max_retries=0,
        base_url=base_url,
    )


def _make_async_client(
    body: dict[str, Any] | None = None, status_code: int = 200
) -> openai.AsyncOpenAI:
    async def handler(request: httpx.Request) -> httpx.Response:
        if status_code >= 400:
            return httpx.Response(status_code, json={"error": {"message": "boom"}})
        return httpx.Response(status_code, json=body or _chat_body())

    return openai.AsyncOpenAI(
        api_key="sk-test-not-real",
        http_client=httpx.AsyncClient(transport=httpx.MockTransport(handler)),
        max_retries=0,
    )


_MESSAGES = [
    {"role": "system", "content": "you are helpful"},
    {"role": "user", "content": "what is 2+2?"},
]


# ---------------------------------------------------------------------------
# Span shape — sync and async clients
# ---------------------------------------------------------------------------


def _assert_chat_span_shape(span: Any) -> None:
    attrs = span.attributes
    assert attrs is not None
    assert span.name == "chat gpt-5.5"
    assert span.kind == SpanKind.CLIENT
    assert attrs["gen_ai.operation.name"] == "chat"
    assert attrs["gen_ai.provider.name"] == "openai"
    assert attrs["gen_ai.request.model"] == "gpt-5.5"
    # prompt_tokens is INCLUSIVE of cached tokens — reported as-is.
    assert attrs["gen_ai.usage.input_tokens"] == 100
    assert attrs["gen_ai.usage.output_tokens"] == 10
    assert attrs["gen_ai.usage.cache_read.input_tokens"] == 40
    assert "gen_ai.usage.reasoning.output_tokens" not in attrs
    assert attrs["gen_ai.response.model"] == "gpt-5.5"
    assert attrs["gen_ai.response.id"] == "chatcmpl_abc123"
    assert attrs["gen_ai.response.finish_reasons"] == ("stop",)
    # A non-streaming request leaves gen_ai.request.stream unset (spec: unset
    # means non-streaming).
    assert "gen_ai.request.stream" not in attrs
    assert span.status.status_code == StatusCode.OK


def test_sync_chat_span_required_attrs(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    client = _make_sync_client()
    with sdk.agent(name="chat_probe", session_id="conv-chat-sync"):
        resp = client.chat.completions.create(
            model="gpt-5.5",
            messages=_MESSAGES,
            max_completion_tokens=64,
            temperature=0.5,
            top_p=0.9,
        )

    assert resp.choices[0].message.content == "hi there"
    span = _find_span(span_exporter, "chat gpt-5.5")
    _assert_chat_span_shape(span)
    attrs = span.attributes
    assert attrs is not None
    assert attrs["gen_ai.conversation.id"] == "conv-chat-sync"
    assert attrs["gen_ai.request.max_tokens"] == 64
    assert attrs["gen_ai.request.temperature"] == 0.5
    assert attrs["gen_ai.request.top_p"] == 0.9
    assert attrs["struct.input.message_count"] == 2
    agent_span = _find_span(span_exporter, "invoke_agent chat_probe")
    assert span.parent is not None
    assert span.parent.span_id == agent_span.context.span_id  # type: ignore[union-attr]
    assert agent_span.attributes is not None
    assert agent_span.attributes["gen_ai.provider.name"] == "openai"


@pytest.mark.asyncio
async def test_async_chat_span_required_attrs(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    client = _make_async_client()
    async with sdk.agent(name="chat_probe_async", session_id="conv-chat-async"):
        resp = await client.chat.completions.create(model="gpt-5.5", messages=_MESSAGES)

    assert resp.choices[0].message.content == "hi there"
    span = _find_span(span_exporter, "chat gpt-5.5")
    _assert_chat_span_shape(span)
    assert span.attributes is not None
    assert span.attributes["gen_ai.conversation.id"] == "conv-chat-async"


def test_legacy_max_tokens_maps_to_request_max_tokens(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    client = _make_sync_client()
    client.chat.completions.create(model="gpt-5.5", messages=_MESSAGES, max_tokens=32)
    span = _find_span(span_exporter, "chat gpt-5.5")
    assert span.attributes is not None
    assert span.attributes["gen_ai.request.max_tokens"] == 32


def test_reasoning_tokens_emitted_when_present(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    body = _chat_body()
    body["usage"]["completion_tokens"] = 42
    body["usage"]["completion_tokens_details"]["reasoning_tokens"] = 30
    _make_sync_client(body=body).chat.completions.create(model="gpt-5.5", messages=_MESSAGES)
    attrs = _find_span(span_exporter, "chat gpt-5.5").attributes
    assert attrs is not None
    assert attrs["gen_ai.usage.reasoning.output_tokens"] == 30
    assert attrs["gen_ai.usage.output_tokens"] == 42


def test_xai_reasoning_tokens_count_as_output_tokens(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    """xAI's ``completion_tokens`` exclude reasoning tokens (OpenAI's include them),
    so the span adds them back: output tokens are inclusive on every provider."""
    body = _chat_body(model="grok-4.6")
    body["usage"]["completion_tokens"] = 1
    body["usage"]["completion_tokens_details"]["reasoning_tokens"] = 78
    client = _make_sync_client(body=body, base_url="https://api.x.ai/v1")
    client.chat.completions.create(model="grok-4.6", messages=_MESSAGES)
    attrs = _find_span(span_exporter, "chat grok-4.6").attributes
    assert attrs is not None
    assert attrs["gen_ai.provider.name"] == "x_ai"
    assert attrs["gen_ai.usage.output_tokens"] == 79
    assert attrs["gen_ai.usage.reasoning.output_tokens"] == 78


def test_xai_usage_handed_to_an_owning_framework_counts_reasoning(sdk: StructSDK) -> None:
    """Under a framework that owns the call (suppressed, collecting native usage, as
    AG2 does) the patch emits no span and hands over xAI's usage with reasoning
    counted in output tokens, matching its own span."""
    from struct_sdk._genai_content import collect_native_usage, stop_collecting_native_usage
    from struct_sdk.core import reset_genai, suppress_genai_token

    body = _chat_body(model="grok-4.6")
    body["usage"]["completion_tokens"] = 1
    body["usage"]["completion_tokens_details"]["reasoning_tokens"] = 78
    client = _make_sync_client(body=body, base_url="https://api.x.ai/v1")
    seen: dict[str, int] = {}
    token = collect_native_usage(seen.update)
    pair = suppress_genai_token()
    try:
        client.chat.completions.create(model="grok-4.6", messages=_MESSAGES)
    finally:
        reset_genai(pair)
        stop_collecting_native_usage(token)
    assert (seen["output_tokens"], seen["reasoning"], seen["input_tokens"]) == (79, 78, 100)


def test_request_parameters_are_sent_unchanged(sdk: StructSDK) -> None:
    """The SDK observes the request; it never adds or changes a parameter."""
    recorder = _Recorder()
    client = _make_sync_client(recorder=recorder)
    client.chat.completions.create(model="gpt-5.5", messages=_MESSAGES, temperature=0.2)
    assert recorder.bodies == [
        {"model": "gpt-5.5", "messages": _MESSAGES, "temperature": 0.2}
    ]


def test_no_conversation_id_outside_agent_scope(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    _make_sync_client().chat.completions.create(model="gpt-5.5", messages=_MESSAGES)
    span = _find_span(span_exporter, "chat gpt-5.5")
    assert span.attributes is not None
    assert "gen_ai.conversation.id" not in span.attributes


def test_openai_compatible_host_sets_provider(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    """Chat Completions is what OpenAI-compatible vendors serve — provider
    detection must run on this path exactly as on the Responses path."""
    client = _make_sync_client(base_url="https://api.groq.com/openai/v1")
    client.chat.completions.create(model="gpt-5.5", messages=_MESSAGES)
    span = _find_span(span_exporter, "chat gpt-5.5")
    assert span.attributes is not None
    assert span.attributes["gen_ai.provider.name"] == "groq"


def test_azure_client_sets_provider(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, json=_chat_body())

    client = openai.AzureOpenAI(
        api_key="sk-test-not-real",
        api_version="2024-10-21",
        azure_endpoint="https://myres.openai.azure.com",
        http_client=httpx.Client(transport=httpx.MockTransport(handler)),
        max_retries=0,
    )
    client.chat.completions.create(model="gpt-5.5", messages=_MESSAGES)
    span = _find_span(span_exporter, "chat gpt-5.5")
    assert span.attributes is not None
    assert span.attributes["gen_ai.provider.name"] == "azure.ai.openai"


# ---------------------------------------------------------------------------
# Error path — span ends with ERROR, customer exception unchanged
# ---------------------------------------------------------------------------


def test_sync_error_sets_error_status_and_reraises(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    client = _make_sync_client(status_code=500)
    with pytest.raises(openai.InternalServerError):
        client.chat.completions.create(model="gpt-5.5", messages=_MESSAGES)

    spans = _find_spans(span_exporter, "chat gpt-5.5")
    assert len(spans) == 1, "the failed call's span must end exactly once"
    assert spans[0].status.status_code == StatusCode.ERROR
    assert spans[0].attributes is not None
    assert spans[0].attributes["error.type"] == "InternalServerError"
    assert "gen_ai.usage.input_tokens" not in spans[0].attributes
    # The call's record still carries what was sent, and the error — no output.
    detail = _call_detail(log_exporter, spans[0])
    assert detail["error.type"] == "InternalServerError"
    assert [m["role"] for m in detail["gen_ai.input.messages"]] == ["system", "user"]
    assert "gen_ai.output.messages" not in detail


@pytest.mark.asyncio
async def test_async_error_sets_error_status_and_reraises(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    client = _make_async_client(status_code=500)
    with pytest.raises(openai.InternalServerError):
        await client.chat.completions.create(model="gpt-5.5", messages=_MESSAGES)

    spans = _find_spans(span_exporter, "chat gpt-5.5")
    assert len(spans) == 1
    assert spans[0].status.status_code == StatusCode.ERROR
    assert spans[0].attributes is not None
    assert spans[0].attributes["error.type"] == "InternalServerError"


# ---------------------------------------------------------------------------
# Suppression and patch lifecycle
# ---------------------------------------------------------------------------


def test_suppressed_call_emits_no_duplicate_span(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    """A framework layer (LangChain's handler) owns the chat span: the provider
    patch must not add a second one (manual > framework > provider)."""
    from struct_sdk.core import reset_genai, suppress_genai_token

    client = _make_sync_client()
    pair = suppress_genai_token()
    try:
        resp = client.chat.completions.create(model="gpt-5.5", messages=_MESSAGES)
    finally:
        reset_genai(pair)

    assert resp.choices[0].message.content == "hi there"
    assert _find_spans(span_exporter, "chat ") == []


def test_patch_is_idempotent(sdk: StructSDK, span_exporter: _InMemorySpanExporter) -> None:
    from openai.resources.chat.completions import Completions

    struct_openai.patch(sdk)
    openai.__struct_patched = False  # type: ignore[attr-defined]
    struct_openai.patch(sdk)
    openai.__struct_patched = True  # type: ignore[attr-defined]

    original = Completions.create.__struct_original__  # type: ignore[attr-defined]
    assert not getattr(original, "__struct_wrapped__", False)
    _make_sync_client().chat.completions.create(model="gpt-5.5", messages=_MESSAGES)
    assert len(_find_spans(span_exporter, "chat gpt-5.5")) == 1


def test_unpatch_restores_original_methods(sdk: StructSDK) -> None:
    from openai.resources.chat.completions import AsyncCompletions, Completions

    assert getattr(Completions.create, "__struct_wrapped__", False)
    assert getattr(AsyncCompletions.create, "__struct_wrapped__", False)
    struct_openai.unpatch()
    assert not getattr(Completions.create, "__struct_wrapped__", False)
    assert not getattr(AsyncCompletions.create, "__struct_wrapped__", False)


# ---------------------------------------------------------------------------
# tool_calls → @struct.tool() linkage
# ---------------------------------------------------------------------------


_TOOL_CALL_MESSAGE = {
    "role": "assistant",
    "content": None,
    "refusal": None,
    "tool_calls": [
        {
            "id": "call_123",
            "type": "function",
            "function": {"name": "get_weather", "arguments": '{"city": "SF"}'},
        }
    ],
}


@pytest.mark.parametrize("mode", _ALL_MODES, ids=lambda m: m.value)
def test_tool_call_links_tool_span_call_id_in_every_mode(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, mode: ContentCaptureMode
) -> None:
    """Tool-call linkage is structural, not content: it runs in every mode."""
    sdk = make_sdk(mode)
    body = _chat_body(message=_TOOL_CALL_MESSAGE, finish_reason="tool_calls")
    with sdk.agent(name="tool_probe", session_id="conv-tool"):
        _make_sync_client(body=body).chat.completions.create(
            model="gpt-5.5", messages=_MESSAGES
        )
        with sdk.tool(name="get_weather"):
            pass

    tool_span = _find_span(span_exporter, "execute_tool get_weather")
    assert tool_span.attributes is not None
    assert tool_span.attributes.get("gen_ai.tool.call.id") == "call_123"
    chat = _find_span(span_exporter, "chat gpt-5.5")
    assert chat.attributes is not None
    # Raw provider finish reason on the span.
    assert chat.attributes["gen_ai.response.finish_reasons"] == ("tool_calls",)


def test_none_mode_builds_no_output_parts_and_still_links_tool_calls(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Nothing carries a response's content parts in ``none`` mode (no span
    content, no operation.details record), so none are built and no
    tool-argument JSON is decoded; the tool call's name and id are structural
    and still link the tool span."""
    sdk = make_sdk(ContentCaptureMode.NONE)
    built: list[Any] = []
    real_part = struct_openai._tool_call_part

    def spy(*args: Any, **kwargs: Any) -> Any:
        built.append(args)
        return real_part(*args, **kwargs)

    monkeypatch.setattr(struct_openai, "_tool_call_part", spy)
    body = _chat_body(message=_TOOL_CALL_MESSAGE, finish_reason="tool_calls")
    with sdk.agent(name="tool_probe", session_id="conv-tool"):
        _make_sync_client(body=body).chat.completions.create(model="gpt-5.5", messages=_MESSAGES)
        with sdk.tool(name="get_weather"):
            pass
    tool_span = _find_span(span_exporter, "execute_tool get_weather")
    assert tool_span.attributes is not None
    assert tool_span.attributes.get("gen_ai.tool.call.id") == "call_123"
    assert built == []
    chat = _find_span(span_exporter, "chat gpt-5.5")
    assert chat.attributes is not None
    assert not set(_CONTENT_KEYS) & set(chat.attributes)
    assert not log_exporter.get_finished_logs()


# ---------------------------------------------------------------------------
# Message-content capture — every mode, explicitly
# ---------------------------------------------------------------------------


_CONVERSATION = [
    {"role": "system", "content": "the system prompt"},
    {"role": "user", "content": "weather in SF?"},
    _TOOL_CALL_MESSAGE,
    {"role": "tool", "tool_call_id": "call_123", "content": "sunny, 72F"},
]


@pytest.mark.parametrize("mode", _ALL_MODES, ids=lambda m: m.value)
def test_content_destination_follows_capture_mode(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    make_sdk(mode)
    _make_sync_client().chat.completions.create(
        model="gpt-5.5",
        messages=_CONVERSATION,
        tools=[{"type": "function", "function": {"name": "get_weather", "parameters": {}}}],
    )
    span = _find_span(span_exporter, "chat gpt-5.5")
    attrs = span.attributes
    assert attrs is not None
    content_attrs = {"gen_ai.input.messages", "gen_ai.output.messages", "gen_ai.tool.definitions"}
    if mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT):
        assert content_attrs <= set(attrs)
    else:
        assert not content_attrs & set(attrs)
    # System messages are part of the chat history — spec: recorded in
    # gen_ai.input.messages, never as gen_ai.system_instructions.
    assert "gen_ai.system_instructions" not in attrs
    if mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT):
        # One operation.details record for the call, content structured.
        detail = _call_detail(log_exporter, span)
        assert content_attrs <= set(detail)
        assert "gen_ai.system_instructions" not in detail
        assert len(detail["gen_ai.input.messages"]) == len(_CONVERSATION)
        assert detail["gen_ai.tool.definitions"][0]["function"]["name"] == "get_weather"
        # The call's skeleton is copied from the span.
        assert detail["gen_ai.provider.name"] == "openai"
        assert detail["gen_ai.response.id"] == "chatcmpl_abc123"
        assert detail["gen_ai.usage.input_tokens"] == 100
        if mode is ContentCaptureMode.SPAN_AND_EVENT:
            for key in content_attrs:
                assert detail[key] == json.loads(attrs[key]), key
    else:
        assert not log_exporter.get_finished_logs()
    # The skeleton survives in every mode.
    assert attrs["gen_ai.usage.input_tokens"] == 100


def test_input_messages_map_chat_roles(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    with sdk.agent(name="content_probe", session_id="conv-content"):
        _make_sync_client().chat.completions.create(model="gpt-5.5", messages=_CONVERSATION)

    detail = _call_detail(log_exporter, _find_span(span_exporter, "chat gpt-5.5"))
    assert detail["gen_ai.provider.name"] == "openai"
    assert detail["gen_ai.conversation.id"] == "conv-content"
    # Every chat message, in order; the system message stays chat history.
    assert detail["gen_ai.input.messages"] == [
        {"role": "system", "parts": [{"type": "text", "content": "the system prompt"}]},
        {"role": "user", "parts": [{"type": "text", "content": "weather in SF?"}]},
        {
            "role": "assistant",
            "parts": [{
                "type": "tool_call", "name": "get_weather", "id": "call_123",
                "arguments": {"city": "SF"},
            }],
        },
        {
            "role": "tool",
            "parts": [{"type": "tool_call_response", "id": "call_123", "response": "sunny, 72F"}],
        },
    ]
    assert "gen_ai.system_instructions" not in detail


def test_user_content_parts_map_text_and_images(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    b64 = "A" * 400
    _make_sync_client().chat.completions.create(
        model="gpt-5.5",
        messages=[{"role": "user", "content": [
            {"type": "text", "text": "what is this?"},
            {"type": "image_url", "image_url": {"url": f"data:image/png;base64,{b64}"}},
            {"type": "image_url", "image_url": {"url": "https://example.com/cat.png"}},
        ]}],
    )
    detail = _call_detail(log_exporter, _find_span(span_exporter, "chat gpt-5.5"))
    parts = _input_messages(detail, "user")[0]["parts"]
    assert parts == [
        {"type": "text", "content": "what is this?"},
        {"type": "blob", "modality": "image", "content": "A" * 256 + "...", "mime_type": "image/png"},
        {"type": "uri", "modality": "image", "uri": "https://example.com/cat.png"},
    ]


def test_output_message_from_choice(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    _make_sync_client().chat.completions.create(model="gpt-5.5", messages=_MESSAGES)
    detail = _call_detail(log_exporter, _find_span(span_exporter, "chat gpt-5.5"))
    assert detail["gen_ai.output.messages"] == [{
        "role": "assistant",
        "parts": [{"type": "text", "content": "hi there"}],
        "finish_reason": "stop",
    }]
    assert "gen_ai.message.index" not in detail


def test_tool_calls_finish_reason_maps_to_spec_tool_call(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    body = _chat_body(message=_TOOL_CALL_MESSAGE, finish_reason="tool_calls")
    _make_sync_client(body=body).chat.completions.create(model="gpt-5.5", messages=_MESSAGES)
    detail = _call_detail(log_exporter, _find_span(span_exporter, "chat gpt-5.5"))
    [choice] = detail["gen_ai.output.messages"]
    assert choice["finish_reason"] == "tool_call"
    assert choice["parts"] == [{
        "type": "tool_call", "name": "get_weather", "id": "call_123", "arguments": {"city": "SF"},
    }]


def test_custom_tool_call_maps_name_input_and_links_tool_span(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    custom_message = {
        "role": "assistant",
        "content": None,
        "refusal": None,
        "tool_calls": [
            {
                "id": "call_custom_1",
                "type": "custom",
                "custom": {"name": "code_exec", "input": "42"},
            }
        ],
    }

    @sdk.tool(name="code_exec")
    def code_exec(src: str) -> str:
        return src

    with sdk.agent(name="custom_tool_agent", session_id="conv-custom"):
        _make_sync_client(
            body=_chat_body(message=custom_message, finish_reason="tool_calls")
        ).chat.completions.create(
            model="gpt-5.5",
            messages=[
                {"role": "user", "content": "run it"},
                custom_message,
                {"role": "tool", "tool_call_id": "call_custom_1", "content": "ok"},
            ],
        )
        code_exec("42")

    expected_part = {
        "type": "tool_call",
        "name": "code_exec",
        "id": "call_custom_1",
        "arguments": "42",
    }
    detail = _call_detail(log_exporter, _find_span(span_exporter, "chat gpt-5.5"))
    [choice] = detail["gen_ai.output.messages"]
    assert choice["finish_reason"] == "tool_call"
    assert choice["parts"] == [expected_part]
    assert _input_messages(detail, "assistant") == [
        {"role": "assistant", "parts": [expected_part]}
    ]
    tool_span = _find_span(span_exporter, "execute_tool code_exec")
    assert tool_span.attributes is not None
    assert tool_span.attributes.get("gen_ai.tool.call.id") == "call_custom_1"


def test_legacy_function_call_maps_tool_call_part_without_id(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    legacy_message = {
        "role": "assistant",
        "content": None,
        "refusal": None,
        "function_call": {"name": "get_weather", "arguments": '{"city": "SF"}'},
    }
    _make_sync_client(
        body=_chat_body(message=legacy_message, finish_reason="function_call")
    ).chat.completions.create(
        model="gpt-5.5",
        messages=[{"role": "user", "content": "weather?"}, legacy_message],
    )
    expected_part = {
        "type": "tool_call",
        "name": "get_weather",
        "arguments": {"city": "SF"},
    }
    detail = _call_detail(log_exporter, _find_span(span_exporter, "chat gpt-5.5"))
    [choice] = detail["gen_ai.output.messages"]
    assert choice["finish_reason"] == "tool_call"
    assert choice["parts"] == [expected_part]
    assert _input_messages(detail, "assistant") == [
        {"role": "assistant", "parts": [expected_part]}
    ]


def test_multiple_choices_record_one_output_message_each(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
) -> None:
    body = _chat_body(choices=[
        {"index": 0, "finish_reason": "stop", "logprobs": None,
         "message": {"role": "assistant", "content": "first", "refusal": None}},
        {"index": 1, "finish_reason": "length", "logprobs": None,
         "message": {"role": "assistant", "content": "second", "refusal": None}},
    ])
    _make_sync_client(body=body).chat.completions.create(model="gpt-5.5", messages=_MESSAGES, n=2)

    span = _find_span(span_exporter, "chat gpt-5.5")
    # One output message per choice, in choice-index order, on the call's one record.
    choices = _call_detail(log_exporter, span)["gen_ai.output.messages"]
    assert [(c["finish_reason"], c["parts"]) for c in choices] == [
        ("stop", [{"type": "text", "content": "first"}]),
        ("length", [{"type": "text", "content": "second"}]),
    ]
    attrs = span.attributes
    assert attrs is not None
    assert attrs["gen_ai.response.finish_reasons"] == ("stop", "length")
    assert json.loads(attrs["gen_ai.output.messages"]) == [
        {"role": "assistant", "parts": [{"type": "text", "content": "first"}], "finish_reason": "stop"},
        {"role": "assistant", "parts": [{"type": "text", "content": "second"}], "finish_reason": "length"},
    ]


def test_span_content_attrs(sdk: StructSDK, span_exporter: _InMemorySpanExporter) -> None:
    _make_sync_client().chat.completions.create(
        model="gpt-5.5",
        messages=_MESSAGES,
        tools=[{"type": "function", "function": {"name": "search", "parameters": {}}}],
    )
    attrs = _find_span(span_exporter, "chat gpt-5.5").attributes
    assert attrs is not None
    assert json.loads(attrs["gen_ai.input.messages"]) == [
        {"role": "system", "parts": [{"type": "text", "content": "you are helpful"}]},
        {"role": "user", "parts": [{"type": "text", "content": "what is 2+2?"}]},
    ]
    assert "search" in attrs["gen_ai.tool.definitions"]
    assert json.loads(attrs["gen_ai.output.messages"]) == [
        {"role": "assistant", "parts": [{"type": "text", "content": "hi there"}], "finish_reason": "stop"},
    ]


@pytest.mark.parametrize("mode", _ALL_MODES, ids=lambda m: m.value)
def test_user_prompt_propagates_to_parent_agent_span_when_content_captured(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, mode: ContentCaptureMode
) -> None:
    """the agent's prompt preview is written only when content is captured."""
    sdk = make_sdk(mode)
    with sdk.agent(name="prop_probe", session_id="conv-prop"):
        _make_sync_client().chat.completions.create(
            model="gpt-5.5",
            messages=[
                {"role": "user", "content": "first"},
                {"role": "assistant", "content": "ok"},
                {"role": "user", "content": "the last user turn"},
            ],
        )
    agent_span = _find_span(span_exporter, "invoke_agent prop_probe")
    assert agent_span.attributes is not None
    if mode is ContentCaptureMode.NONE:
        assert "gen_ai.input.messages" not in agent_span.attributes
    else:
        assert json.loads(agent_span.attributes["gen_ai.input.messages"]) == [
            {"role": "user", "parts": [{"type": "text", "content": "the last user turn"}]}
        ]


def test_messages_iterator_is_never_consumed(
    sdk: StructSDK, span_exporter: _InMemorySpanExporter
) -> None:
    """``messages`` is typed ``Iterable`` — a one-shot iterator must reach the
    openai client unconsumed; the SDK only reads lists and tuples."""
    recorder = _Recorder()
    client = _make_sync_client(recorder=recorder)
    client.chat.completions.create(model="gpt-5.5", messages=iter(_MESSAGES))
    assert recorder.bodies[0]["messages"] == _MESSAGES
    attrs = _find_span(span_exporter, "chat gpt-5.5").attributes
    assert attrs is not None
    assert "struct.input.message_count" not in attrs


def test_not_given_parameters_are_not_recorded(
    sdk: StructSDK,
    span_exporter: _InMemorySpanExporter,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Wrappers such as pydantic-ai pass openai's ``NOT_GIVEN`` for unset
    parameters. Recording one would make OpenTelemetry log an "Invalid type"
    WARNING on the host's request path."""
    from tests.test_openai_conformance import _make_sync_client as _make_responses_client

    with caplog.at_level(logging.WARNING):
        _make_sync_client().chat.completions.create(
            model="gpt-5.5", messages=_MESSAGES, temperature=openai.NOT_GIVEN,
            top_p=openai.NOT_GIVEN, max_completion_tokens=openai.NOT_GIVEN,
        )
        _make_responses_client().responses.create(
            model="gpt-5.5", input="hello", temperature=openai.NOT_GIVEN,
            top_p=openai.NOT_GIVEN, max_output_tokens=openai.NOT_GIVEN,
        )
    spans = _find_spans(span_exporter, "chat gpt-5.5")
    assert len(spans) == 2
    for span in spans:
        assert span.attributes is not None
        for key in ("gen_ai.request.temperature", "gen_ai.request.top_p", "gen_ai.request.max_tokens"):
            assert key not in span.attributes
    loud = [r for r in caplog.records if r.levelno >= logging.WARNING]
    assert not loud, [(r.name, r.getMessage()) for r in loud]


# ---------------------------------------------------------------------------
# Fault isolation — a broken span never breaks the customer's call
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("method", ["set_attribute", "set_status", "end"])
def test_broken_span_never_breaks_chat_call(
    sdk: StructSDK, caplog: pytest.LogCaptureFixture, method: str
) -> None:
    from openai.resources.chat.completions import Completions

    throwing_tracer = make_throwing_tracer(
        sdk.get_tracer("struct-sdk-openai"),
        lambda real_span: ThrowingSpan(real_span, method_to_break=method),
    )
    original = Completions.create.__struct_original__  # type: ignore[attr-defined]
    Completions.create = struct_openai._wrap_create(  # type: ignore[method-assign]
        original, throwing_tracer, sdk, sdk.get_logger("struct-sdk-openai"),
        is_async=False, api=struct_openai._CHAT,
    )
    with caplog.at_level(logging.WARNING):
        resp = _make_sync_client().chat.completions.create(model="gpt-5.5", messages=_MESSAGES)
    assert resp.choices[0].message.content == "hi there"
    loud = [r for r in caplog.records if r.levelno >= logging.WARNING]
    assert not loud, [(r.name, r.getMessage()) for r in loud]


def test_hostile_response_returns_same_object(sdk: StructSDK) -> None:
    class _Hostile:
        def __getattr__(self, name: str) -> Any:
            raise RuntimeError(f"hostile {name}")

    hostile = _Hostile()
    wrapped = struct_openai._wrap_create(
        lambda **kwargs: hostile, sdk.get_tracer("t"), sdk,
        sdk.get_logger("t"), is_async=False, api=struct_openai._CHAT,
    )
    assert wrapped(model="m", messages=_MESSAGES) is hostile
