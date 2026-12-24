"""LiteLLM instrumentation — conformance, ownership, content, lifecycle and
fault-isolation tests.

Exercises the REAL ``litellm.completion`` / ``litellm.acompletion`` (and
``litellm.Router``) with HTTP mocked at the transport boundary: an OpenAI
client over ``httpx.MockTransport`` for the ``openai`` provider, and LiteLLM's
own ``HTTPHandler`` over a mock transport for ``anthropic`` (LiteLLM calls
Anthropic with its own HTTP client, not the anthropic SDK).

In event modes a call's content arrives as ONE
``gen_ai.client.inference.operation.details`` log record linked to its
``chat`` span, never as per-message events.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import subprocess
import sys
import textwrap
import threading
import types
from typing import Any, AsyncIterator, Optional, Sequence

import httpx
import litellm
import openai
import pytest
from litellm.llms.custom_httpx.http_handler import AsyncHTTPHandler, HTTPHandler
from opentelemetry import trace as otel_trace
from opentelemetry._logs import SeverityNumber
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from ._exporters import GenAILogExporter as InMemoryLogExporter
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExporter, SpanExportResult
from opentelemetry.trace import SpanKind, StatusCode

import struct_sdk.litellm as struct_litellm
from struct_sdk.core import (
    ContentCaptureMode,
    StructSDK,
    _patched_integrations,
    _pending_tool_calls,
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
    struct_litellm.unpatch()
    _patched_integrations.clear()


@pytest.fixture(autouse=True)
def _no_network(monkeypatch: pytest.MonkeyPatch) -> None:
    """Every provider call here goes through a mock transport. LiteLLM picks
    its HTTP path per model and feature (its Responses bridge ignores an
    OpenAI ``client``), so a routing change must fail loudly, never reach
    the internet."""
    import aiohttp

    def deny(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("test_litellm reached the real network")

    monkeypatch.setattr(httpx.HTTPTransport, "handle_request", deny)
    monkeypatch.setattr(httpx.AsyncHTTPTransport, "handle_async_request", deny)
    monkeypatch.setattr(aiohttp.ClientSession, "_request", deny)


@pytest.fixture()
def make_sdk(span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter) -> Any:
    def make(mode: ContentCaptureMode = ContentCaptureMode.NONE) -> StructSDK:
        struct_litellm.unpatch()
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
        struct_litellm.patch(sdk)
        return sdk

    return make


# ---------------------------------------------------------------------------
# Mocked providers
# ---------------------------------------------------------------------------


def _tool_call_message() -> dict[str, Any]:
    return {
        "role": "assistant",
        "content": None,
        "tool_calls": [
            {"id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": '{"city": "Paris"}'}}
        ],
    }


_USAGE = {
    "prompt_tokens": 100,
    "completion_tokens": 10,
    "total_tokens": 110,
    "prompt_tokens_details": {"cached_tokens": 40},
    "completion_tokens_details": {"reasoning_tokens": 3},
}


def _sse(text: str, usage: Optional[dict[str, Any]] = None) -> bytes:
    """A chat-completions stream answering ``text``, as server-sent events."""

    def chunk(delta: dict[str, Any], finish_reason: Optional[str] = None) -> dict[str, Any]:
        return {
            "id": "chatcmpl-s",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "gpt-4.1-mini-2025-04-14",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        }

    events = [chunk({"role": "assistant", "content": ""}), chunk({"content": text}), chunk({}, "stop")]
    if usage:
        events.append({**chunk({}), "choices": [], "usage": usage})
    return b"".join(f"data: {json.dumps(e)}\n\n".encode() for e in events) + b"data: [DONE]\n\n"


class _OpenAI:
    """An OpenAI chat-completions endpoint; records what the request saw.
    A ``stream: true`` request is answered with server-sent events."""

    def __init__(
        self,
        message: Optional[dict[str, Any]] = None,
        status_code: int = 200,
        finish_reason: Optional[str] = None,
        choices: Optional[list[dict[str, Any]]] = None,
    ) -> None:
        self.message = message or {"role": "assistant", "content": "Rainy in Paris."}
        self.status_code = status_code
        self.finish_reason = finish_reason
        self.choices = choices
        self.requests: list[dict[str, Any]] = []
        self.suppressed_during_call: list[bool] = []
        self.release: Optional[asyncio.Event] = None
        self.entered = asyncio.Event()

    def _respond(self, request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content)
        self.requests.append(body)
        # The context the provider call runs in: what Struct's own OpenAI
        # Responses patch (LiteLLM's Responses bridge) would read.
        self.suppressed_during_call.append(is_genai_suppressed())
        if self.status_code >= 400:
            return httpx.Response(
                self.status_code, json={"error": {"message": "slow down", "type": "rate_limit", "code": None}}
            )
        if body.get("stream"):
            usage = _USAGE if (body.get("stream_options") or {}).get("include_usage") else None
            return httpx.Response(
                200,
                headers={"content-type": "text/event-stream"},
                content=_sse(self.message.get("content") or "", usage),
            )
        finish = self.finish_reason or ("tool_calls" if self.message.get("tool_calls") else "stop")
        return httpx.Response(
            200,
            json={
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-4.1-mini-2025-04-14",
                "choices": self.choices or [{"index": 0, "message": self.message, "finish_reason": finish}],
                "usage": _USAGE,
            },
        )

    async def _arespond(self, request: httpx.Request) -> httpx.Response:
        self.entered.set()
        if self.release is not None:
            await self.release.wait()
        return self._respond(request)

    def client(self) -> openai.OpenAI:
        return openai.OpenAI(
            api_key="test-not-real", max_retries=0, http_client=httpx.Client(transport=httpx.MockTransport(self._respond))
        )

    def aclient(self) -> openai.AsyncOpenAI:
        return openai.AsyncOpenAI(
            api_key="test-not-real",
            max_retries=0,
            http_client=httpx.AsyncClient(transport=httpx.MockTransport(self._arespond)),
        )


class _Anthropic:
    """An Anthropic Messages endpoint behind LiteLLM's own HTTP handler."""

    def __init__(self) -> None:
        self.requests: list[dict[str, Any]] = []

    def _respond(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(json.loads(request.content))
        return httpx.Response(
            200,
            json={
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-5-20261001",
                "content": [
                    {"type": "text", "text": "Checking."},
                    {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "Paris"}},
                ],
                "stop_reason": "tool_use",
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 7,
                    "cache_read_input_tokens": 30,
                    "cache_creation_input_tokens": 5,
                },
            },
        )

    def client(self) -> HTTPHandler:
        return HTTPHandler(client=httpx.Client(transport=httpx.MockTransport(self._respond)))

    def aclient(self) -> AsyncHTTPHandler:
        async def arespond(request: httpx.Request) -> httpx.Response:
            return self._respond(request)

        handler = AsyncHTTPHandler()
        handler.client = httpx.AsyncClient(transport=httpx.MockTransport(arespond))
        return handler


_MESSAGES: list[dict[str, Any]] = [
    {"role": "system", "content": "Be brief."},
    {"role": "user", "content": "Weather in Paris?"},
]


def _call(api: _OpenAI, **extra: Any) -> Any:
    kwargs: dict[str, Any] = {"model": "openai/gpt-4.1-mini", "messages": _MESSAGES, "client": api.client()}
    kwargs.update(extra)
    return litellm.completion(**kwargs)


async def _acall(api: _OpenAI, **extra: Any) -> Any:
    kwargs: dict[str, Any] = {"model": "openai/gpt-4.1-mini", "messages": _MESSAGES, "client": api.aclient()}
    kwargs.update(extra)
    return await litellm.acompletion(**kwargs)


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def _spans(exporter: _InMemorySpanExporter, prefix: str = "chat") -> list[ReadableSpan]:
    return [s for s in exporter.get_finished_spans() if s.name.startswith(prefix)]


def _one(exporter: _InMemorySpanExporter, prefix: str = "chat") -> ReadableSpan:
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


def _loud_records(caplog: pytest.LogCaptureFixture) -> list[str]:
    return [
        f"{r.name}: {r.getMessage()}"
        for r in caplog.records
        if (r.levelno >= logging.WARNING and r.name.startswith(("struct_sdk", "opentelemetry")))
        or (r.name == "opentelemetry.context" and "detach" in r.getMessage().lower())
    ]


# ---------------------------------------------------------------------------
# Semconv conformance
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("asynchronous", [False, True])
def test_completion_span_shape(make_sdk: Any, span_exporter: _InMemorySpanExporter, asynchronous: bool) -> None:
    make_sdk()
    api = _OpenAI()
    extra = {"temperature": 0.2, "top_p": 0.9, "max_tokens": 64}
    response = asyncio.run(_acall(api, **extra)) if asynchronous else _call(api, **extra)

    assert response.choices[0].message.content == "Rainy in Paris."
    span = _one(span_exporter)
    attrs = span.attributes
    # LiteLLM's provider prefix is routing, not part of the model name.
    assert span.name == "chat gpt-4.1-mini"
    assert span.kind == SpanKind.CLIENT
    assert span.status.status_code == StatusCode.OK
    assert attrs["gen_ai.operation.name"] == "chat"
    assert attrs["gen_ai.provider.name"] == "openai"
    assert attrs["gen_ai.request.model"] == "gpt-4.1-mini"
    assert attrs["gen_ai.request.temperature"] == 0.2
    assert attrs["gen_ai.request.top_p"] == 0.9
    assert attrs["gen_ai.request.max_tokens"] == 64
    assert attrs["gen_ai.response.model"] == "gpt-4.1-mini-2025-04-14"
    assert attrs["gen_ai.response.id"] == "chatcmpl-1"
    assert attrs["gen_ai.response.finish_reasons"] == ("stop",)
    # prompt_tokens already includes the cached tokens (inclusive total).
    assert attrs["gen_ai.usage.input_tokens"] == 100
    assert attrs["gen_ai.usage.cache_read.input_tokens"] == 40
    assert attrs["gen_ai.usage.output_tokens"] == 10
    assert attrs["gen_ai.usage.reasoning.output_tokens"] == 3
    assert attrs["struct.input.message_count"] == 2
    assert "gen_ai.conversation.id" not in attrs


def test_positional_model_and_messages(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk()
    api = _OpenAI()
    litellm.completion("openai/gpt-4.1-mini", _MESSAGES, client=api.client())
    span = _one(span_exporter)
    assert span.name == "chat gpt-4.1-mini"
    assert span.attributes["struct.input.message_count"] == 2


def test_positional_settings_are_recorded(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk()
    # completion(model, messages, timeout, temperature, top_p, ...)
    litellm.completion("openai/gpt-4.1-mini", _MESSAGES, None, 0.3, 0.8, client=_OpenAI().client())
    attrs = _one(span_exporter).attributes
    assert attrs["gen_ai.request.temperature"] == 0.3
    assert attrs["gen_ai.request.top_p"] == 0.8


def test_a_positional_stream_passes_through_without_a_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    # completion(model, messages, timeout, temperature, top_p, n, stream, ...)
    stream = litellm.completion("openai/gpt-4.1-mini", _MESSAGES, None, None, None, None, True, mock_response="hi")
    assert isinstance(stream, litellm.CustomStreamWrapper)
    assert "".join(chunk.choices[0].delta.content or "" for chunk in stream) == "hi"
    assert _spans(span_exporter) == []


@pytest.mark.asyncio
async def test_a_positional_async_stream_passes_through_without_a_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    # acompletion(model, messages, functions, function_call, timeout, temperature, top_p, n, stream, ...)
    stream = await litellm.acompletion(
        "openai/gpt-4.1-mini", _MESSAGES, None, None, None, None, None, None, True, mock_response="hi"
    )
    assert isinstance(stream, litellm.CustomStreamWrapper)
    assert "".join([chunk.choices[0].delta.content or "" async for chunk in stream]) == "hi"
    assert _spans(span_exporter) == []


def test_a_model_alias_is_resolved_for_the_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(litellm, "model_alias_map", {"fast": "openai/gpt-4.1-mini"})
    sdk = make_sdk()
    api = _OpenAI()
    with sdk.agent(name="planner"):
        _call(api, model="fast")

    assert len(api.requests) == 1
    span = _one(span_exporter)
    assert span.name == "chat gpt-4.1-mini"
    assert span.attributes["gen_ai.request.model"] == "gpt-4.1-mini"
    assert span.attributes["gen_ai.provider.name"] == "openai"
    assert _one(span_exporter, "invoke_agent planner").attributes["gen_ai.provider.name"] == "openai"


@pytest.mark.parametrize("asynchronous", [False, True])
def test_anthropic_usage_counts_cache_tokens_inside_input(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, asynchronous: bool
) -> None:
    make_sdk()
    api = _Anthropic()
    kwargs: dict[str, Any] = {
        "model": "anthropic/claude-sonnet-5",
        "messages": _MESSAGES,
        "api_key": "test-not-real",
        "max_tokens": 50,
    }
    if asynchronous:
        asyncio.run(litellm.acompletion(client=api.aclient(), **kwargs))
    else:
        litellm.completion(client=api.client(), **kwargs)

    assert len(api.requests) == 1
    attrs = _one(span_exporter).attributes
    assert attrs["gen_ai.provider.name"] == "anthropic"
    assert attrs["gen_ai.request.model"] == "claude-sonnet-5"
    assert attrs["gen_ai.response.model"] == "claude-sonnet-5-20261001"
    # The inclusive total the GenAI conventions use (10 + 30 + 5): LiteLLM
    # folds cache reads and writes into prompt_tokens (writes only since 1.77.3).
    assert attrs["gen_ai.usage.input_tokens"] == 45
    assert attrs["gen_ai.usage.cache_read.input_tokens"] == 30
    assert attrs["gen_ai.usage.cache_creation.input_tokens"] == 5
    assert attrs["gen_ai.usage.output_tokens"] == 7
    # LiteLLM reports finish reasons in OpenAI's vocabulary.
    assert attrs["gen_ai.response.finish_reasons"] == ("tool_calls",)


@pytest.mark.parametrize(
    ("model", "expected"),
    [
        ("openai/gpt-5.4", "openai"),
        ("gpt-4o", "openai"),
        ("anthropic/claude-sonnet-5", "anthropic"),
        ("azure/my-deployment", "azure.ai.openai"),
        ("azure_ai/mistral-large", "azure.ai.inference"),
        ("bedrock/anthropic.claude-sonnet-5", "aws.bedrock"),
        ("vertex_ai/gemini-3.0-pro", "gcp.vertex_ai"),
        ("gemini/gemini-3.0-flash", "gcp.gemini"),
        ("mistral/mistral-large-latest", "mistral_ai"),
        ("xai/grok-4.7", "x_ai"),
        ("watsonx/ibm/granite-13b", "ibm.watsonx.ai"),
        ("groq/llama-3.3-70b", "groq"),
        ("deepseek/deepseek-chat", "deepseek"),
        # No GenAI semconv name: LiteLLM's own provider name.
        ("openrouter/meta/llama-4", "openrouter"),
    ],
)
def test_provider_names_follow_the_genai_conventions(model: str, expected: str) -> None:
    provider, _ = struct_litellm._resolve_provider_and_model(model, {})
    assert provider == expected


def test_struct_agent_session_parent_and_provider(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    sdk = make_sdk()
    with sdk.agent(name="planner", session_id="sess-l"):
        _call(_OpenAI())

    span = _one(span_exporter)
    agent = _one(span_exporter, "invoke_agent planner")
    assert span.attributes["gen_ai.conversation.id"] == "sess-l"
    assert span.parent is not None and span.parent.span_id == agent.context.span_id
    assert agent.attributes["gen_ai.provider.name"] == "openai"


def test_tool_calls_queue_tool_call_ids(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    sdk = make_sdk()
    with sdk.agent(name="planner"):
        response = _call(_OpenAI(message=_tool_call_message()))
        assert response.choices[0].finish_reason == "tool_calls"
        assert _pending_tool_calls.get() == {"get_weather": ["call_1"]}

        @sdk.tool(name="get_weather")
        def get_weather(city: str) -> str:
            return "rainy"

        get_weather(city="Paris")

    assert _one(span_exporter).attributes["gen_ai.response.finish_reasons"] == ("tool_calls",)
    assert _one(span_exporter, "execute_tool get_weather").attributes["gen_ai.tool.call.id"] == "call_1"


@pytest.mark.asyncio
async def test_router_calls_get_one_span_per_deployment_call(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    router = litellm.Router(
        model_list=[
            {
                "model_name": "fast",
                "litellm_params": {"model": "openai/gpt-4.1-mini", "api_key": "test-not-real", "mock_response": "hi"},
            }
        ]
    )
    response = await router.acompletion(model="fast", messages=_MESSAGES)
    assert response.choices[0].message.content == "hi"
    span = _one(span_exporter)
    assert span.name == "chat gpt-4.1-mini"
    assert span.attributes["gen_ai.provider.name"] == "openai"


def test_responses_bridge_calls_get_one_span_with_usage(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    """LiteLLM sends gpt-5 models with tools through the OpenAI Responses API
    on its own HTTP handler; the call is still one chat span."""
    if "gpt-5.4-mini" not in litellm.model_cost:
        pytest.skip("this LiteLLM release predates the gpt-5.4 Responses API bridge")
    make_sdk()
    seen: list[bool] = []

    def respond(request: httpx.Request) -> httpx.Response:
        assert request.url.path == "/v1/responses"
        seen.append(is_genai_suppressed())
        return httpx.Response(
            200,
            json={
                "id": "resp_1",
                "object": "response",
                "created_at": 1,
                "model": "gpt-5.4-mini-2026-03-01",
                "status": "completed",
                "output": [
                    {
                        "type": "function_call",
                        "id": "fc_1",
                        "call_id": "call_9",
                        "name": "get_weather",
                        "arguments": '{"city": "Paris"}',
                        "status": "completed",
                    }
                ],
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 10,
                    "total_tokens": 110,
                    "input_tokens_details": {"cached_tokens": 40},
                    "output_tokens_details": {"reasoning_tokens": 3},
                },
                "parallel_tool_calls": True,
                "tool_choice": "auto",
                "tools": [],
            },
        )

    response = litellm.completion(
        model="openai/gpt-5.4-mini",
        messages=_MESSAGES,
        tools=_TOOLS,
        api_key="test-not-real",
        client=HTTPHandler(client=httpx.Client(transport=httpx.MockTransport(respond))),
    )
    assert response.choices[0].finish_reason == "tool_calls"
    assert seen == [True]
    attrs = _one(span_exporter).attributes
    assert attrs["gen_ai.request.model"] == "gpt-5.4-mini"
    assert attrs["gen_ai.usage.input_tokens"] == 100
    assert attrs["gen_ai.usage.cache_read.input_tokens"] == 40
    assert attrs["gen_ai.usage.reasoning.output_tokens"] == 3
    assert attrs["gen_ai.response.finish_reasons"] == ("tool_calls",)


# ---------------------------------------------------------------------------
# Content capture — every mode explicitly
# ---------------------------------------------------------------------------


_CONVERSATION: list[dict[str, Any]] = [
    {"role": "system", "content": "Be brief."},
    {
        "role": "user",
        "content": [
            {"type": "text", "text": "Weather here?"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}},
        ],
    },
    _tool_call_message(),
    {"role": "tool", "tool_call_id": "call_1", "content": "rainy"},
]

_TOOLS = [
    {
        "type": "function",
        "function": {
            "name": "get_weather",
            "description": "Weather for a city.",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}},
        },
    }
]


@pytest.mark.parametrize("mode", ALL_MODES)
def test_content_follows_the_capture_mode(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    sdk = make_sdk(mode)
    with sdk.agent(name="planner", session_id="sess-c"):
        _call(_OpenAI(), messages=_CONVERSATION, tools=_TOOLS)

    span = _one(span_exporter)
    attrs = span.attributes
    agent = _one(span_exporter, "invoke_agent planner")
    events_on = mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    span_on = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)

    # Usage and structure are never content.
    assert attrs["gen_ai.usage.input_tokens"] == 100
    assert attrs["struct.input.message_count"] == 4

    expected = {
        # System messages are chat history: they stay in the input messages,
        # and the call has no gen_ai.system_instructions.
        "gen_ai.input.messages": [
            {"role": "system", "parts": [{"type": "text", "content": "Be brief."}]},
            {
                "role": "user",
                "parts": [
                    {"type": "text", "content": "Weather here?"},
                    {"type": "blob", "modality": "image", "content": "iVBORw0KGgo=...", "mime_type": "image/png"},
                ],
            },
            {
                "role": "assistant",
                "parts": [{"type": "tool_call", "id": "call_1", "name": "get_weather", "arguments": {"city": "Paris"}}],
            },
            {"role": "tool", "parts": [{"type": "tool_call_response", "id": "call_1", "response": "rainy"}]},
        ],
        "gen_ai.output.messages": [
            {"role": "assistant", "parts": [{"type": "text", "content": "Rainy in Paris."}], "finish_reason": "stop"}
        ],
        # The GenAI tool-definition shape, not chat-completions' nested ``function``.
        "gen_ai.tool.definitions": [
            {
                "type": "function",
                "name": "get_weather",
                "description": "Weather for a city.",
                "parameters": {"type": "object", "properties": {"city": {"type": "string"}}},
            }
        ],
    }
    assert "gen_ai.system_instructions" not in attrs
    if span_on:
        assert {key: json.loads(attrs[key]) for key in expected} == expected
    else:
        for key in expected:
            assert key not in attrs

    if events_on:
        # One operation.details record for the call: its content structured,
        # its skeleton copied from the chat span.
        detail = _call_detail(log_exporter, span)
        assert {key: detail[key] for key in expected} == expected
        assert "gen_ai.system_instructions" not in detail
        assert detail["gen_ai.operation.name"] == "chat"
        assert detail["gen_ai.provider.name"] == "openai"
        assert detail["gen_ai.request.model"] == "gpt-4.1-mini"
        assert detail["gen_ai.response.model"] == "gpt-4.1-mini-2025-04-14"
        assert detail["gen_ai.response.id"] == "chatcmpl-1"
        assert detail["gen_ai.response.finish_reasons"] == ["stop"]
        assert detail["gen_ai.conversation.id"] == "sess-c"
        assert detail["gen_ai.usage.input_tokens"] == 100
        assert detail["gen_ai.usage.cache_read.input_tokens"] == 40
    else:
        assert log_exporter.get_finished_logs() == ()

    # The prompt is content: it reaches the parent agent span only when captured.
    assert ("gen_ai.input.messages" in agent.attributes) == (events_on or span_on)


def test_no_content_work_without_capture_and_tool_ids_still_link(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch
) -> None:
    parsed: list[Any] = []
    real = struct_litellm._arguments
    monkeypatch.setattr(struct_litellm, "_arguments", lambda raw: parsed.append(raw) or real(raw))
    monkeypatch.setattr(struct_litellm, "_messages", lambda messages: pytest.fail("messages mapped with capture off"))

    sdk = make_sdk(ContentCaptureMode.NONE)
    with sdk.agent(name="planner"):
        _call(_OpenAI(message=_tool_call_message()), messages=_CONVERSATION, tools=_TOOLS)
        assert _pending_tool_calls.get() == {"get_weather": ["call_1"]}

    assert parsed == []  # neither the history's nor the response's arguments
    assert _one(span_exporter).attributes["struct.input.message_count"] == 4


@pytest.mark.parametrize("mode", [ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_ONLY])
def test_a_legacy_function_call_keeps_its_finish_reason(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, mode: ContentCaptureMode
) -> None:
    make_sdk(mode)
    message = {"role": "assistant", "content": None, "function_call": {"name": "get_weather", "arguments": '{"city": "Paris"}'}}
    _call(_OpenAI(message=message, finish_reason="function_call"))

    attrs = _one(span_exporter).attributes
    assert attrs["gen_ai.response.finish_reasons"] == ("function_call",)
    part = {"type": "tool_call", "name": "get_weather", "arguments": {"city": "Paris"}}
    if mode == ContentCaptureMode.SPAN_ONLY:
        assert json.loads(attrs["gen_ai.output.messages"]) == [
            {"role": "assistant", "parts": [part], "finish_reason": "function_call"}
        ]
    else:
        assert _call_detail(log_exporter, _one(span_exporter))["gen_ai.output.messages"] == [
            {"role": "assistant", "parts": [part], "finish_reason": "function_call"}
        ]


@pytest.mark.parametrize("mode", [ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_ONLY])
def test_every_choice_is_an_output_message_with_its_finish_reason(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, mode: ContentCaptureMode
) -> None:
    sdk = make_sdk(mode)
    choices = [
        {"index": 0, "message": {"role": "assistant", "content": "first"}, "finish_reason": "stop"},
        {"index": 1, "message": _tool_call_message(), "finish_reason": "tool_calls"},
    ]
    with sdk.agent(name="planner"):
        response = _call(_OpenAI(choices=choices), n=2)
        assert len(response.choices) == 2
        # Only the answer response.choices[0] gives the caller queues tool calls.
        assert not (_pending_tool_calls.get() or {}).get("get_weather")

    span = _one(span_exporter)
    assert span.attributes["gen_ai.response.finish_reasons"] == ("stop", "tool_calls")
    if mode == ContentCaptureMode.EVENT_ONLY:
        output = _call_detail(log_exporter, span)["gen_ai.output.messages"]
    else:
        output = json.loads(span.attributes["gen_ai.output.messages"])
    # One output message per choice, each with its own finish reason.
    assert output == [
        {"role": "assistant", "parts": [{"type": "text", "content": "first"}], "finish_reason": "stop"},
        {
            "role": "assistant",
            "parts": [{"type": "tool_call", "id": "call_1", "name": "get_weather", "arguments": {"city": "Paris"}}],
            "finish_reason": "tool_calls",
        },
    ]


@pytest.mark.parametrize("mode", [ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_ONLY])
def test_output_messages_follow_the_choice_index(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, mode: ContentCaptureMode
) -> None:
    """LiteLLM numbers its choices in order; a response that lists them out of
    order is still recorded in choice-index order."""
    response = {
        "id": "chatcmpl-o",
        "model": "gpt-4.1-mini-2025-04-14",
        "choices": [
            {"index": 1, "message": {"role": "assistant", "content": "second"}, "finish_reason": "length"},
            {"index": 0, "message": {"role": "assistant", "content": "first"}, "finish_reason": "stop"},
        ],
    }

    def fake(*args: Any, **kwargs: Any) -> Any:
        return response

    sdk = make_sdk(mode)
    struct_litellm.unpatch()
    real = litellm.completion
    litellm.completion = fake
    try:
        struct_litellm.patch(sdk)
        assert litellm.completion(model="openai/gpt-4.1-mini", messages=_MESSAGES, n=2) is response
    finally:
        struct_litellm.unpatch()
        litellm.completion = real

    span = _one(span_exporter)
    assert span.attributes["gen_ai.response.finish_reasons"] == ("length", "stop")
    if mode == ContentCaptureMode.EVENT_ONLY:
        output = _call_detail(log_exporter, span)["gen_ai.output.messages"]
    else:
        output = json.loads(span.attributes["gen_ai.output.messages"])
    assert [(m["parts"][0]["content"], m["finish_reason"]) for m in output] == [("first", "stop"), ("second", "length")]


def test_tool_definitions_take_the_genai_shape() -> None:
    tools = [
        {"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object"}}},
        {"type": "web_search_preview"},
    ]
    functions = [{"name": "lookup", "description": "Find a record.", "parameters": {"type": "object"}}, {"no": "name"}]
    assert struct_litellm._tool_definitions(tools, functions) == [
        {"type": "function", "name": "get_weather", "parameters": {"type": "object"}},
        {"type": "web_search_preview"},
        {"type": "function", "name": "lookup", "description": "Find a record.", "parameters": {"type": "object"}},
    ]
    assert struct_litellm._tool_definitions(object(), None) == []
    # The host's tools are only read.
    assert tools[0] == {"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object"}}}


# ---------------------------------------------------------------------------
# Owner per span
# ---------------------------------------------------------------------------


def test_provider_call_runs_with_genai_suppressed_sync(make_sdk: Any) -> None:
    make_sdk()
    api = _OpenAI()
    _call(api)
    # Struct's OpenAI patch reads this key; LiteLLM's Responses bridge would
    # otherwise add a second chat span under LiteLLM's.
    assert api.suppressed_during_call == [True]
    assert not is_genai_suppressed()


@pytest.mark.asyncio
async def test_provider_call_runs_with_genai_suppressed_async(make_sdk: Any) -> None:
    make_sdk()
    api = _OpenAI()
    await _acall(api)
    assert api.suppressed_during_call == [True]
    assert not is_genai_suppressed()


def test_suppression_is_released_when_the_call_fails(make_sdk: Any) -> None:
    make_sdk()
    api = _OpenAI(status_code=429)
    with pytest.raises(litellm.RateLimitError):
        _call(api, num_retries=0)
    assert api.suppressed_during_call == [True]
    assert not is_genai_suppressed()


@pytest.mark.parametrize("fails", [False, True])
def test_suppression_is_released_when_the_span_cannot_be_made_current(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch, fails: bool
) -> None:
    import struct_sdk.core as core

    def broken(span: Any) -> Any:
        raise RuntimeError("context unavailable")

    make_sdk()
    # Without an ambient span token, nothing else would detach the key.
    monkeypatch.setattr(core, "_attach_current_span", broken)
    api = _OpenAI(status_code=429 if fails else 200)
    if fails:
        with pytest.raises(litellm.RateLimitError):
            _call(api, num_retries=0)
    else:
        _call(api)
    assert api.suppressed_during_call == [True]
    assert not is_genai_suppressed()
    assert len(_spans(span_exporter)) == 1


def test_a_framework_that_owns_the_call_suppresses_the_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    api = _OpenAI()
    pair = suppress_genai_token()
    try:
        response = _call(api)
    finally:
        reset_genai(pair)
    assert response.choices[0].message.content == "Rainy in Paris."
    assert len(api.requests) == 1
    assert _spans(span_exporter) == []


@pytest.fixture()
def openai_patch_on_this_sdk() -> Any:
    """Struct's OpenAI patch bound to the test's SDK (``init()`` keeps the patch
    bound to whichever SDK applied it first), and removed afterwards."""
    import struct_sdk.openai as struct_openai

    struct_openai.unpatch()
    yield
    struct_openai.unpatch()


def _as_litellm(function: Any) -> Any:
    """``function`` as if LiteLLM's OpenAI module defined it: Struct tells LiteLLM's
    requests from the app's by the module that sends them."""
    return types.FunctionType(
        function.__code__,
        {**function.__globals__, "__name__": "litellm.llms.openai.openai"},
        function.__name__,
        function.__defaults__,
        function.__closure__,
    )


def _litellm_posts_itself(monkeypatch: pytest.MonkeyPatch) -> None:
    """Send LiteLLM's OpenAI chat completions as 1.108.1 and later do, whichever
    version is installed: with the client's own ``post()``, never with
    ``chat.completions.create()``."""
    from litellm.llms.openai.openai import OpenAIChatCompletion
    from openai._base_client import make_request_options
    from openai._constants import RAW_RESPONSE_HEADER
    from openai.types.chat import ChatCompletion, ChatCompletionChunk

    def request(data: dict[str, Any], timeout: Any) -> dict[str, Any]:
        return {
            "body": dict(data),
            "cast_to": ChatCompletion,
            "options": make_request_options(extra_headers={RAW_RESPONSE_HEADER: "true"}, timeout=timeout),
            "stream": bool(data.get("stream")),
        }

    def send(self: Any, openai_client: Any, data: Any, timeout: Any, logging_obj: Any) -> Any:
        stream_cls = openai.Stream[ChatCompletionChunk]
        raw = openai_client.post("/chat/completions", **request(data, timeout), stream_cls=stream_cls)
        return dict(raw.headers), raw.parse()

    async def asend(self: Any, openai_aclient: Any, data: Any, timeout: Any, logging_obj: Any) -> Any:
        stream_cls = openai.AsyncStream[ChatCompletionChunk]
        raw = await openai_aclient.post("/chat/completions", **request(data, timeout), stream_cls=stream_cls)
        return dict(raw.headers), raw.parse()

    monkeypatch.setattr(OpenAIChatCompletion, "make_sync_openai_chat_completion_request", _as_litellm(send))
    monkeypatch.setattr(OpenAIChatCompletion, "make_openai_chat_completion_request", _as_litellm(asend))


@pytest.mark.parametrize("posted", [False, True])
@pytest.mark.parametrize("stream", [False, True])
@pytest.mark.parametrize("asynchronous", [False, True])
def test_the_openai_provider_path_is_one_span_and_one_record(
    openai_patch_on_this_sdk: Any,
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    monkeypatch: pytest.MonkeyPatch,
    asynchronous: bool,
    stream: bool,
    posted: bool,
) -> None:
    """Both Struct patches see a LiteLLM call that reaches the openai SDK. A
    non-streaming call is LiteLLM's (it holds the key, so the OpenAI patch
    adds nothing); a stream passes LiteLLM through and is the OpenAI patch's.
    Either way the model call is one chat span and one operation.details
    record, written when that span ends."""
    if posted:
        _litellm_posts_itself(monkeypatch)
    make_sdk(ContentCaptureMode.EVENT_ONLY)
    api = _OpenAI()

    async def run_async() -> str:
        response = await _acall(api, stream=stream)
        if stream:
            return "".join([chunk.choices[0].delta.content or "" async for chunk in response])
        return response.choices[0].message.content

    if asynchronous:
        text = asyncio.run(run_async())
    else:
        response = _call(api, stream=stream)
        text = (
            "".join(chunk.choices[0].delta.content or "" for chunk in response)
            if stream
            else response.choices[0].message.content
        )

    assert text == "Rainy in Paris."
    assert len(api.requests) == 1
    span = _one(span_exporter)
    assert span.instrumentation_scope.name == ("struct-sdk-openai" if stream else "struct-sdk-litellm")
    assert len(log_exporter.get_finished_logs()) == 1
    detail = _call_detail(log_exporter, span)
    assert detail["gen_ai.input.messages"] == [
        {"role": "system", "parts": [{"type": "text", "content": "Be brief."}]},
        {"role": "user", "parts": [{"type": "text", "content": "Weather in Paris?"}]},
    ]
    assert detail["gen_ai.output.messages"] == [
        {"role": "assistant", "parts": [{"type": "text", "content": "Rainy in Paris."}], "finish_reason": "stop"}
    ]


@pytest.mark.parametrize("posted", [False, True])
@pytest.mark.parametrize("asynchronous", [False, True])
def test_a_stream_on_the_openai_provider_path_records_its_request_and_usage(
    openai_patch_on_this_sdk: Any,
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    monkeypatch: pytest.MonkeyPatch,
    asynchronous: bool,
    posted: bool,
) -> None:
    if posted:
        _litellm_posts_itself(monkeypatch)
    sdk = make_sdk()
    options = {"stream": True, "stream_options": {"include_usage": True}, "temperature": 0.2, "max_tokens": 50}

    async def run_async() -> None:
        async with sdk.agent(name="planner", session_id="session-1"):
            async for _ in await _acall(_OpenAI(), **options):
                pass

    if asynchronous:
        asyncio.run(run_async())
    else:
        with sdk.agent(name="planner", session_id="session-1"):
            for _ in _call(_OpenAI(), **options):
                pass

    span = _one(span_exporter)
    assert (span.name, span.kind, span.status.status_code) == ("chat gpt-4.1-mini", SpanKind.CLIENT, StatusCode.OK)
    assert span.parent is not None
    assert span.parent.span_id == _one(span_exporter, "invoke_agent").context.span_id
    attributes = {k: _plain(v) for k, v in span.attributes.items()}
    assert attributes.pop("gen_ai.response.time_to_first_chunk") > 0
    assert attributes == {
        "gen_ai.operation.name": "chat",
        "gen_ai.provider.name": "openai",
        "gen_ai.conversation.id": "session-1",
        "gen_ai.request.model": "gpt-4.1-mini",
        "gen_ai.request.stream": True,
        "gen_ai.request.temperature": 0.2,
        "gen_ai.request.max_tokens": 50,
        "struct.input.message_count": 2,
        "gen_ai.response.model": "gpt-4.1-mini-2025-04-14",
        "gen_ai.response.id": "chatcmpl-s",
        "gen_ai.response.finish_reasons": ["stop"],
        "gen_ai.usage.input_tokens": 100,
        "gen_ai.usage.output_tokens": 10,
        "gen_ai.usage.cache_read.input_tokens": 40,
        "gen_ai.usage.reasoning.output_tokens": 3,
    }


@pytest.mark.parametrize("posted", [False, True])
@pytest.mark.parametrize("asynchronous", [False, True])
def test_a_refused_stream_on_the_openai_provider_path_is_one_failed_span(
    openai_patch_on_this_sdk: Any,
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    monkeypatch: pytest.MonkeyPatch,
    asynchronous: bool,
    posted: bool,
) -> None:
    if posted:
        _litellm_posts_itself(monkeypatch)
    make_sdk()
    api = _OpenAI(status_code=429)
    with pytest.raises(litellm.RateLimitError) as caught:
        if asynchronous:
            asyncio.run(_acall(api, stream=True, num_retries=0))
        else:
            _call(api, stream=True, num_retries=0)

    assert caught.value.status_code == 429
    assert len(api.requests) == 1
    span = _one(span_exporter)
    assert span.status.status_code == StatusCode.ERROR
    assert span.attributes["error.type"] == "RateLimitError"


@pytest.mark.parametrize(
    ("scope", "operation", "full_app", "recorded"),
    [
        ("gcp.vertex.agent", "generate_content", True, False),  # Google ADK
        ("strands.telemetry.tracer", "chat", True, False),  # Strands Agents
        ("gcp.vertex.agent", "invoke_agent", True, True),
        ("some.other.library", "chat", True, True),
        ("gcp.vertex.agent", "generate_content", False, True),  # AI-only mode: Struct doesn't receive ADK's span
        (None, "generate_content", True, True),  # a span that isn't recording
    ],
)
@pytest.mark.parametrize("asynchronous", [False, True])
def test_a_posted_stream_is_left_to_the_framework_that_records_it(
    openai_patch_on_this_sdk: Any,
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    monkeypatch: pytest.MonkeyPatch,
    asynchronous: bool,
    scope: Optional[str],
    operation: str,
    full_app: bool,
    recorded: bool,
) -> None:
    _litellm_posts_itself(monkeypatch)
    sdk = make_sdk()
    sdk._full_app_requested = full_app
    tracer = sdk._tracer_provider.get_tracer(scope) if scope else otel_trace.NoOpTracer()

    async def ask(api: _OpenAI) -> str:
        options = {"stream": True, "num_retries": 0}
        with tracer.start_as_current_span("model call", attributes={"gen_ai.operation.name": operation}):
            if asynchronous:
                return "".join([c.choices[0].delta.content or "" async for c in await _acall(api, **options)])
            return "".join(c.choices[0].delta.content or "" for c in _call(api, **options))

    api, refusing = _OpenAI(), _OpenAI(status_code=429)
    assert asyncio.run(ask(api)) == "Rainy in Paris."
    with pytest.raises(litellm.RateLimitError):
        asyncio.run(ask(refusing))
    assert (len(api.requests), len(refusing.requests)) == (1, 1)
    errors = [s.attributes.get("error.type") for s in _spans(span_exporter)]
    assert errors == ([None, "RateLimitError"] if recorded else [])


@pytest.mark.parametrize("stream", [False, True])
def test_the_openai_patch_records_a_posted_call_without_the_litellm_integration(
    openai_patch_on_this_sdk: Any,
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    monkeypatch: pytest.MonkeyPatch,
    stream: bool,
) -> None:
    _litellm_posts_itself(monkeypatch)
    make_sdk()
    struct_litellm.unpatch()
    response = _call(_OpenAI(), stream=stream, stream_options={"include_usage": True} if stream else None)
    if stream:
        assert "".join(chunk.choices[0].delta.content or "" for chunk in response if chunk.choices) == "Rainy in Paris."
    else:
        assert response.choices[0].message.content == "Rainy in Paris."

    attributes = _one(span_exporter).attributes
    assert attributes["gen_ai.usage.input_tokens"] == 100
    assert attributes["gen_ai.usage.output_tokens"] == 10
    assert attributes["gen_ai.response.finish_reasons"] == ("stop",)


def test_the_clients_post_is_traced_only_for_litellms_chat_completions(
    openai_patch_on_this_sdk: Any, make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk()
    client = _OpenAI().client()
    request: dict[str, Any] = {"model": "gpt-4.1-mini", "messages": _MESSAGES}

    def send(path: str, **options: Any) -> Any:
        return client.post(path=path, cast_to=object, **options)

    assert send("/chat/completions", body=request)["id"] == "chatcmpl-1"  # the app's own
    assert _as_litellm(send)("/embeddings", body=request)["id"] == "chatcmpl-1"
    # A request Struct cannot read still goes out.
    assert _as_litellm(send)("/chat/completions", options={"extra_json": request})["id"] == "chatcmpl-1"
    assert _spans(span_exporter) == []
    assert _loud_records(caplog) == []

    assert _as_litellm(send)("/chat/completions", body=request)["id"] == "chatcmpl-1"
    assert _one(span_exporter).attributes["gen_ai.request.model"] == "gpt-4.1-mini"


def test_a_post_without_a_calling_frame_goes_out(
    openai_patch_on_this_sdk: Any, make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    """``gevent.spawn(client.post, ...)`` runs it with no Python frame above."""
    greenlet = pytest.importorskip("greenlet")
    make_sdk()
    job = greenlet.greenlet(_OpenAI().client().post)
    request = {"model": "gpt-4.1-mini", "messages": _MESSAGES}
    assert job.switch("/chat/completions", cast_to=object, body=request)["id"] == "chatcmpl-1"
    assert _spans(span_exporter) == []


@pytest.mark.parametrize("fault", [RuntimeError, SystemExit])
@pytest.mark.parametrize("asynchronous", [False, True])
def test_a_request_goes_out_once_when_struct_cannot_see_who_sends_it(
    openai_patch_on_this_sdk: Any,
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    asynchronous: bool,
    fault: type[BaseException],
) -> None:
    """An app's audit hook can refuse ``sys._getframe()``."""
    import struct_sdk.core as struct_core
    import struct_sdk.openai as struct_openai

    def refuse() -> Any:
        raise fault("no access to frames")

    class BrokenHandler(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            raise fault("the app's log handler failed")

    def send(client: Any, path: Optional[str]) -> Any:
        request = {"model": "gpt-4.1-mini", "messages": _MESSAGES}
        if path is None:
            return client.chat.completions.create(**request)
        return client.post(path, cast_to=object, body=request)

    async def asend(client: Any, path: Optional[str]) -> Any:
        return await send(client, path)

    def run(api: _OpenAI, path: Optional[str]) -> Any:
        return asyncio.run(asend(api.aclient(), path)) if asynchronous else send(api.client(), path)

    def send_each() -> None:
        for path in (None, "/chat/completions", "/embeddings"):
            api, refusing = _OpenAI(), _OpenAI(status_code=429)
            answer = run(api, path)
            assert (answer.id if path is None else answer["id"]) == "chatcmpl-1"
            with pytest.raises(openai.RateLimitError):
                run(refusing, path)
            assert (len(api.requests), len(refusing.requests)) == (1, 1)

    caplog.set_level(logging.DEBUG)
    make_sdk()
    monkeypatch.setattr(struct_core, "_first_failure_logged", set())
    monkeypatch.setattr(struct_openai, "sys", types.SimpleNamespace(_getframe=refuse))
    send_each()

    # create() is recorded whoever calls it.
    assert [s.attributes.get("error.type") for s in _spans(span_exporter)] == [None, "RateLimitError"]
    assert _loud_records(caplog) == []
    reports = [r for r in caplog.records if "openai.chat.post.caller" in r.getMessage()]
    assert [r.exc_info is not None for r in reports] == [True] + [False] * 5

    monkeypatch.setattr(logging.getLogger("struct_sdk"), "handlers", [BrokenHandler()])
    send_each()


def test_unpatching_openai_restores_the_clients_post(openai_patch_on_this_sdk: Any, make_sdk: Any) -> None:
    from openai._base_client import AsyncAPIClient, SyncAPIClient

    import struct_sdk.openai as struct_openai

    originals = SyncAPIClient.post, AsyncAPIClient.post
    make_sdk()
    assert SyncAPIClient.post is not originals[0]
    assert AsyncAPIClient.post is not originals[1]
    struct_openai.unpatch()
    assert (SyncAPIClient.post, AsyncAPIClient.post) == originals


def test_streaming_passes_through_without_a_span(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk()
    stream = litellm.completion(model="openai/gpt-4.1-mini", messages=_MESSAGES, stream=True, mock_response="hi there")
    assert isinstance(stream, litellm.CustomStreamWrapper)
    text = "".join(chunk.choices[0].delta.content or "" for chunk in stream)
    assert text == "hi there"
    assert _spans(span_exporter) == []


# ---------------------------------------------------------------------------
# Errors and fault isolation
# ---------------------------------------------------------------------------


def test_api_errors_re_raise_unchanged_and_mark_the_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter
) -> None:
    make_sdk(ContentCaptureMode.EVENT_ONLY)
    with pytest.raises(litellm.RateLimitError) as caught:
        _call(_OpenAI(status_code=429), num_retries=0)

    assert caught.value.status_code == 429
    span = _one(span_exporter)
    assert span.status.status_code == StatusCode.ERROR
    assert span.attributes["error.type"] == "RateLimitError"
    # The call's record still carries what was sent, and the error; no output.
    detail = _call_detail(log_exporter, span)
    assert detail["error.type"] == "RateLimitError"
    assert [m["role"] for m in detail["gen_ai.input.messages"]] == ["system", "user"]
    assert "gen_ai.output.messages" not in detail


def test_the_host_exception_reaches_the_caller_as_the_same_object(
    make_sdk: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    class Hostile(Exception):
        def __str__(self) -> str:
            raise RuntimeError("no str")

    boom = Hostile()

    def failing(*args: Any, **kwargs: Any) -> Any:
        raise boom

    sdk = make_sdk()
    struct_litellm.unpatch()
    monkeypatch.setattr(litellm, "completion", failing)
    struct_litellm.patch(sdk)
    assert litellm.completion is not failing

    with pytest.raises(Hostile) as caught:
        litellm.completion(model="openai/gpt-4.1-mini", messages=_MESSAGES)
    assert caught.value is boom


@pytest.mark.parametrize("method", ["set_attribute", "set_status", "end"])
def test_broken_spans_never_break_the_call(
    make_sdk: Any, caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch, method: str
) -> None:
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    struct_litellm.unpatch()
    real = sdk.get_tracer
    monkeypatch.setattr(
        sdk, "get_tracer", lambda name="struct-sdk": make_throwing_tracer(real(name), lambda s: ThrowingSpan(s, method))
    )
    struct_litellm.patch(sdk)

    response = _call(_OpenAI(message=_tool_call_message()), messages=_CONVERSATION, tools=_TOOLS)
    assert response.choices[0].message.tool_calls[0].id == "call_1"
    assert _loud_records(caplog) == []
    assert not is_genai_suppressed()


def test_provider_resolution_failing_never_breaks_the_call(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk()

    def broken(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("resolver down")

    # Only the instrumentation reads the package attribute; LiteLLM's own
    # routing imported the function by name.
    monkeypatch.setattr(litellm, "get_llm_provider", broken)
    response = _call(_OpenAI())
    assert response.choices[0].message.content == "Rainy in Paris."
    attrs = _one(span_exporter).attributes
    assert attrs["gen_ai.provider.name"] == "openai"
    assert attrs["gen_ai.request.model"] == "gpt-4.1-mini"
    assert _loud_records(caplog) == []


def test_hostile_inputs_and_responses_never_break_the_call(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)

    class Part(dict):  # type: ignore[type-arg]
        def get(self, *args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("no get")

    class NoUsage:
        id = "chatcmpl-h"

        @property
        def usage(self) -> Any:
            raise RuntimeError("no usage")

    class NoChoices:
        id = "chatcmpl-h"
        usage = {"prompt_tokens": 3, "completion_tokens": 1}  # read fine, so choices is reached

        @property
        def choices(self) -> Any:
            raise KeyboardInterrupt  # even a BaseException from a lazy property

    returned: list[Any] = []

    def fake(*args: Any, **kwargs: Any) -> Any:
        return returned[0]

    sdk = make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    struct_litellm.unpatch()
    monkeypatch.setattr(litellm, "completion", fake)
    struct_litellm.patch(sdk)

    messages = [
        {"role": "user", "content": [Part(type="text", text="hi")]},
        {"role": 7, "content": object()},
        "not a message",
    ]
    for response in (NoUsage(), NoChoices()):
        returned[:] = [response]
        assert litellm.completion(model=object(), messages=messages, temperature="hot", stop=[1]) is response
        assert litellm.completion("openai/gpt-4.1-mini", messages, tools=object()) is response
    assert _loud_records(caplog) == []
    assert not is_genai_suppressed()
    ids = [s.context.span_id for s in span_exporter.get_finished_spans()]
    assert len(ids) == 4 and len(set(ids)) == 4  # each call's span ended once


# ---------------------------------------------------------------------------
# Activation
# ---------------------------------------------------------------------------


def test_init_patches_once_and_unpatch_restores(make_sdk: Any) -> None:
    original_sync, original_async = litellm.completion, litellm.acompletion
    struct_litellm.unpatch()
    assert litellm.completion is original_sync

    sdk = make_sdk()
    wrapped = litellm.completion
    assert wrapped is not original_sync
    struct_litellm.patch(sdk)
    assert litellm.completion is wrapped

    struct_litellm.unpatch()
    assert litellm.completion is original_sync
    assert litellm.acompletion is original_async


def test_struct_init_auto_instruments_litellm(span_exporter: _InMemorySpanExporter) -> None:
    _patched_integrations.clear()
    struct_litellm.unpatch()
    sdk = StructSDK()
    sdk.init(ingest_key="pk-test-key", endpoint="http://localhost:4318", content_capture=ContentCaptureMode.NONE)
    assert "litellm" in _patched_integrations
    assert getattr(litellm.completion, "__struct_wrapped__", False)
    assert getattr(litellm.acompletion, "__struct_wrapped__", False)


_COLD_PROCESS = textwrap.dedent(
    """
    import sys
    from struct_sdk.core import ContentCaptureMode, StructSDK
    import struct_sdk.litellm as struct_litellm

    if sys.argv[1] in ("broken", "broken_base"):
        def broken(*args, **kwargs):
            if sys.argv[1] == "broken_base":
                raise KeyboardInterrupt("patch failed")
            raise RuntimeError("patch failed")
        struct_litellm._patch_module = broken

    sdk = StructSDK()
    sdk.init(ingest_key="pk-test-key", endpoint="http://127.0.0.1:9", content_capture=ContentCaptureMode.NONE,
             shutdown_timeout_seconds=0.1)
    assert "litellm" not in sys.modules, "struct.init() imported litellm"
    if sys.argv[1] == "cancelled":
        struct_litellm.unpatch()
    if sys.argv[1] == "shutdown":
        sdk.shutdown()

    from litellm import acompletion, completion
    import litellm
    if sys.argv[1] == "shutdown":
        reply = completion(model="openai/gpt-4.1-mini", messages=[{"role": "user", "content": "hi"}], mock_response="pong")
        assert reply.choices[0].message.content == "pong"

    wrapped = getattr(completion, "__struct_wrapped__", False)
    assert wrapped == (sys.argv[1] == "ok"), wrapped
    assert getattr(acompletion, "__struct_wrapped__", False) == wrapped
    assert litellm.__spec__.loader is litellm.__loader__
    assert struct_litellm._pending_sdk is None
    assert not struct_litellm._import_hook_registered
    print("ok")
    """
)


@pytest.mark.parametrize("case", ["ok", "broken", "broken_base", "cancelled", "shutdown"])
def test_init_never_imports_litellm_and_patches_when_the_host_does(case: str) -> None:
    """LiteLLM fetches its model cost map over the network at import; init()
    must not pay that for the host. A failing patch never fails the import."""
    result = subprocess.run(
        [sys.executable, "-c", _COLD_PROCESS, case],
        capture_output=True,
        text=True,
        timeout=180,
        env={**os.environ, "LITELLM_LOCAL_MODEL_COST_MAP": "True"},
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stdout.strip().endswith("ok")
    assert "WARNING" not in result.stderr


_SHUTDOWN_INSIDE_DDTRACE_RUN_BOOTSTRAP = textwrap.dedent(
    """
    import sys, types
    from struct_sdk.core import StructSDK

    # ddtrace-run's bootstrap while it imports the next sitecustomize: nothing patched yet,
    # and the post-preload steps still to run.
    post_preload = []
    ddtrace = types.ModuleType("ddtrace")
    monkey = types.ModuleType("ddtrace._monkey")
    monkey._get_patched_modules = lambda: set()
    bootstrap = types.ModuleType("ddtrace.bootstrap.sitecustomize")
    preload = types.ModuleType("ddtrace.bootstrap.preload")
    preload.register_post_preload = post_preload.append
    sys.modules.update({m.__name__: m for m in (ddtrace, monkey, bootstrap, preload)})

    sdk = StructSDK()
    sdk.init(ingest_key="pk-test", endpoint="http://127.0.0.1:9", shutdown_timeout_seconds=0.1)
    later = []
    preload.register_post_preload(lambda: later.append("ddtrace's next step"))
    sdk.shutdown()
    import litellm

    bootstrap.loaded = True
    for step in post_preload:
        step()

    assert not getattr(litellm.completion, "__struct_wrapped__", False)
    assert not getattr(litellm.acompletion, "__struct_wrapped__", False)
    assert later == ["ddtrace's next step"], later
    print("ok")
    """
)


def test_shutting_down_inside_ddtrace_run_bootstrap_leaves_litellm_unwrapped() -> None:
    result = subprocess.run(
        [sys.executable, "-c", _SHUTDOWN_INSIDE_DDTRACE_RUN_BOOTSTRAP],
        capture_output=True, text=True, timeout=180,
        env={**os.environ, "LITELLM_LOCAL_MODEL_COST_MAP": "True"},
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stdout.strip().endswith("ok")
    assert "WARNING" not in result.stderr


_IMPORT_LIFECYCLE = textwrap.dedent(
    """
    import importlib.abc, importlib.util, sys, threading
    from struct_sdk.core import StructSDK
    import struct_sdk.litellm as integration

    entered, release = threading.Event(), threading.Event()
    error = RuntimeError("host finder failed")
    mode = sys.argv[1]

    class Loader(importlib.abc.Loader):
        def create_module(self, spec):
            return None
        def exec_module(self, module):
            module.completion = lambda *args, **kwargs: "host result"
            async def acompletion(*args, **kwargs):
                return "host result"
            module.acompletion = acompletion
            if mode == "cancel_during_import":
                entered.set()
                assert release.wait(10), "test did not release the host import"

    class Finder(importlib.abc.MetaPathFinder):
        armed = False
        attempts = 0
        def find_spec(self, fullname, path=None, target=None):
            if fullname != "litellm":
                return None
            if self.armed:
                self.attempts += 1
                if mode == "finder_error" and self.attempts == 1:
                    raise error
            return importlib.util.spec_from_loader(fullname, Loader())

    finder = Finder()
    sys.meta_path.insert(0, finder)
    sdk = StructSDK()
    sdk.init(ingest_key="pk-test", endpoint="http://127.0.0.1:9", auto_instrument=False,
             shutdown_timeout_seconds=0.1)
    assert "litellm" not in sys.modules
    finder.armed = True
    if mode == "finder_error":
        try:
            import litellm
        except RuntimeError as caught:
            assert caught is error
        else:
            raise AssertionError("Struct retried and hid the host finder failure")
        assert finder.attempts == 1
        # A retry belongs to the host, and still activates instrumentation.
        import litellm
        assert getattr(litellm.completion, "__struct_wrapped__", False)
    else:
        failures = []
        def load():
            try:
                __import__("litellm")
            except BaseException as caught:
                failures.append(caught)
        thread = threading.Thread(target=load)
        thread.start()
        assert entered.wait(10), "host import never started"
        integration.unpatch()
        release.set()
        thread.join(10)
        assert not thread.is_alive() and not failures
        assert not getattr(sys.modules["litellm"].completion, "__struct_wrapped__", False)
        assert sys.modules["litellm"].completion() == "host result"
    print("ok")
    """
)


@pytest.mark.parametrize("case", ["finder_error", "cancel_during_import"])
def test_deferred_activation_preserves_the_hosts_import_lifecycle(case: str) -> None:
    result = subprocess.run(
        [sys.executable, "-c", _IMPORT_LIFECYCLE, case],
        capture_output=True, text=True, timeout=60,
        env={**os.environ, "LITELLM_LOCAL_MODEL_COST_MAP": "True"},
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stdout.strip().endswith("ok")


# ---------------------------------------------------------------------------
# Context / asyncio lifecycle and serving model
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_cancel_mid_call_ends_the_span_once(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk()
    api = _OpenAI()
    api.release = asyncio.Event()
    task = asyncio.create_task(_acall(api))
    await asyncio.wait_for(api.entered.wait(), timeout=5)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task

    span = _one(span_exporter)
    assert span.status.status_code == StatusCode.ERROR
    assert span.attributes["error.type"] == "CancelledError"
    assert _loud_records(caplog) == []
    assert not is_genai_suppressed()
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


@pytest.mark.asyncio
async def test_concurrent_calls_keep_their_own_parents_and_sessions(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    sdk = make_sdk()

    async def one(session: str) -> None:
        async with sdk.agent(name=f"agent-{session}", session_id=session):
            await _acall(_OpenAI())

    await asyncio.gather(*(one(f"s{i}") for i in range(4)))

    chats = _spans(span_exporter)
    assert len(chats) == 4
    agents = {s.context.span_id: s for s in _spans(span_exporter, "invoke_agent")}
    for chat in chats:
        assert chat.parent is not None
        parent = agents[chat.parent.span_id]
        assert chat.attributes["gen_ai.conversation.id"] == parent.attributes["gen_ai.conversation.id"]
    assert not is_genai_suppressed()


@pytest.mark.asyncio
async def test_sse_endpoint_disconnect_mid_stream(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    from fastapi import FastAPI
    from fastapi.responses import StreamingResponse
    import anyio

    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.EVENT_ONLY)
    api = _OpenAI()
    never = asyncio.Event()
    second_entered = asyncio.Event()
    respond = api._arespond

    async def first_answers_then_hangs(request: httpx.Request) -> httpx.Response:
        if api.requests:  # the second completion is in flight when the client leaves
            second_entered.set()
            await never.wait()
        return await respond(request)

    api._arespond = first_answers_then_hangs  # type: ignore[method-assign]
    finished = False
    app = FastAPI()

    @app.get("/chat")
    async def chat() -> StreamingResponse:
        async def events() -> AsyncIterator[str]:
            nonlocal finished
            async with sdk.agent(name="support", session_id="sse-1"):
                first = await _acall(api)
                pending = asyncio.create_task(_acall(api))
                try:
                    # Do not release the first event until the second request
                    # reaches the provider and blocks. The first request's
                    # entered event cannot establish this lifecycle state.
                    await second_entered.wait()
                    yield f"data: {first.choices[0].message.content}\n\n"
                    response = await pending
                    yield f"data: {response.choices[0].message.content}\n\n"
                finally:
                    pending.cancel()
                    with anyio.CancelScope(shield=True):
                        try:
                            await pending
                        except asyncio.CancelledError:
                            pass
            finished = True

        return StreamingResponse(events(), media_type="text/event-stream")

    # A real ASGI disconnect: httpx.ASGITransport would run the endpoint to
    # completion before the client read its first line.
    sent = await stream_until_disconnect(app, "/chat", chunks_before_disconnect=1)

    assert sent == 1 and not finished and second_entered.is_set()
    assert _loud_records(caplog) == []
    ids = [s.context.span_id for s in span_exporter.get_finished_spans()]
    assert len(ids) == len(set(ids)) == 3  # the agent and both started model calls
    chats = sorted(_spans(span_exporter), key=lambda s: s.start_time or 0)
    assert [c.status.status_code for c in chats] == [StatusCode.OK, StatusCode.ERROR]
    assert chats[1].attributes["error.type"] == "CancelledError"
    agent = _one(span_exporter, "invoke_agent support")
    assert all(c.parent is not None and c.parent.span_id == agent.context.span_id for c in chats)
    assert not is_genai_suppressed()
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN
