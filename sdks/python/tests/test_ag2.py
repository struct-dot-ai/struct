"""AG2 instrumentation — conformance, ownership, content, lifecycle and
fault-isolation tests.

Two parts:

- **Owner per span with AG2's own instrumentation** (runs everywhere): a
  recording ``chat`` span from AG2's tracer (``opentelemetry.instrumentation.ag2``)
  owns the provider call under it, so Struct's OpenAI and Anthropic patches emit
  nothing there.
- **AG2 0.x** (``autogen`` package; skipped where AG2 is not installed): real
  ``OpenAIWrapper`` calls and ``ConversableAgent`` chats with HTTP mocked under the
  openai SDK client, and AG2's own ``instrument_llm_wrapper`` / ``instrument_agent``.

In event modes a model call Struct's AG2 wrapper records arrives as ONE
``gen_ai.client.inference.operation.details`` log record linked to its
``chat`` span, never as per-message events.

Not in the default dev environment: AG2 0.x requires ``openai<3`` and is
installed separately. Run its version matrix in its own venv::

    uv venv -p 3.12 /tmp/struct-ag2
    VIRTUAL_ENV=/tmp/struct-ag2 uv pip install "ag2[openai]<1" -e sdks/python \\
        pytest pytest-asyncio fastapi
    cd sdks/python && /tmp/struct-ag2/bin/python -m pytest tests/test_ag2.py
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import logging
import subprocess
import sys
import textwrap
import threading
from typing import Any, AsyncIterator, Optional, Sequence

import httpx
import openai
import pytest
from opentelemetry import trace as otel_trace
from opentelemetry._logs import SeverityNumber
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from ._exporters import GenAILogExporter as InMemoryLogExporter
from opentelemetry.sdk.trace import ReadableSpan, SpanProcessor
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExporter, SpanExportResult
from opentelemetry.trace import SpanKind, StatusCode

import struct_sdk.ag2 as struct_ag2
import struct_sdk.openai as struct_openai
from struct_sdk._genai_content import AG2_SCOPE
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

try:
    from autogen.oai.client import OpenAIWrapper

    HAVE_AG2 = True
except ImportError:  # AG2 0.x is not in the default dev environment
    HAVE_AG2 = False

needs_ag2 = pytest.mark.skipif(not HAVE_AG2, reason="AG2 0.x (the autogen package) is not installed")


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
    original_create = OpenAIWrapper.create if HAVE_AG2 else None
    yield
    struct_ag2.unpatch()
    struct_openai.unpatch()
    _patched_integrations.clear()
    if HAVE_AG2 and OpenAIWrapper.create is not original_create:
        # AG2's own instrument_llm_wrapper has no undo.
        import autogen.oai.client as client_module

        OpenAIWrapper.create = original_create  # type: ignore[method-assign]
        client_module.OpenAIWrapper.create = original_create  # type: ignore[method-assign]


@pytest.fixture(autouse=True)
def _no_network(monkeypatch: pytest.MonkeyPatch) -> None:
    def deny(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("test_ag2 reached the real network")

    monkeypatch.setattr(httpx.HTTPTransport, "handle_request", deny)
    monkeypatch.setattr(httpx.AsyncHTTPTransport, "handle_async_request", deny)
    try:
        import httpx2
    except ImportError:
        pass
    else:
        monkeypatch.setattr(httpx2.HTTPTransport, "handle_request", deny)
        monkeypatch.setattr(httpx2.AsyncHTTPTransport, "handle_async_request", deny)


@pytest.fixture()
def make_sdk(span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter) -> Any:
    def make(mode: ContentCaptureMode = ContentCaptureMode.NONE) -> StructSDK:
        struct_ag2.unpatch()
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
        if HAVE_AG2:
            struct_ag2.patch(sdk)
        return sdk

    return make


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
    """Every log record belongs to a ``chat`` span, one per chat span, and every
    chat span is Struct's AG2 span: the provider patch underneath added none."""
    chats = _spans(span_exporter, "chat")
    assert all(c.instrumentation_scope is not None and c.instrumentation_scope.name == "struct-sdk-ag2" for c in chats)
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


# ---------------------------------------------------------------------------
# Owner per span with AG2's own instrumentation (no AG2 needed)
# ---------------------------------------------------------------------------


def _responses_client(status_code: int = 200, *, usage: Optional[dict[str, Any]] = None) -> openai.OpenAI:
    def handler(request: httpx.Request) -> httpx.Response:
        if status_code >= 400:
            return httpx.Response(status_code, json={"error": {"message": "mocked model failure", "type": "server_error"}})
        return httpx.Response(
            200,
            json={
                "id": "resp_1",
                "object": "response",
                "created_at": 1,
                "status": "completed",
                "model": "gpt-5.4-mini",
                "output": [
                    {
                        "type": "message",
                        "id": "msg_1",
                        "status": "completed",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "hi", "annotations": []}],
                    }
                ],
                "usage": usage if usage is not None else {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12},
                "parallel_tool_calls": True,
                "tool_choice": "auto",
                "tools": [],
            },
        )

    return openai.OpenAI(api_key="sk-test-not-real", max_retries=0, http_client=_Http(transport=httpx.MockTransport(handler)))


@pytest.mark.parametrize(
    ("scope", "operation", "owned"),
    [
        (AG2_SCOPE, "chat", True),
        (AG2_SCOPE, "text_completion", True),
        (AG2_SCOPE, "generate_content", True),
        (AG2_SCOPE, "invoke_agent", False),
        ("some.other.library", "chat", False),
        ("some.other.library", "text_completion", False),
        ("some.other.library", "generate_content", False),
    ],
)
def test_an_ag2_inference_span_owns_the_provider_call_under_it(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, scope: str, operation: str, owned: bool
) -> None:
    sdk = make_sdk()
    struct_openai.patch(sdk)
    outer = sdk._tracer_provider.get_tracer(scope)  # type: ignore[union-attr]
    with outer.start_as_current_span(f"{operation} x", attributes={"gen_ai.operation.name": operation}):
        _responses_client().responses.create(model="gpt-5.4-mini", input="hi")

    struct_spans = [s for s in _spans(span_exporter, "chat") if s.instrumentation_scope and s.instrumentation_scope.name == "struct-sdk-openai"]
    assert len(struct_spans) == (0 if owned else 1)


def test_a_non_recording_ag2_span_does_not_own_the_call(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    sdk = make_sdk()
    struct_openai.patch(sdk)
    with otel_trace.NoOpTracer().start_as_current_span("chat x"):
        _responses_client().responses.create(model="gpt-5.4-mini", input="hi")
    assert len(_spans(span_exporter, "chat")) == 1


@pytest.mark.parametrize("operation", ["chat", "text_completion", "generate_content"])
def test_an_ag2_inference_span_owns_an_anthropic_call(make_sdk: Any, span_exporter: _InMemorySpanExporter, operation: str) -> None:
    anthropic = pytest.importorskip("anthropic")
    import struct_sdk.anthropic as struct_anthropic
    # Anthropic 2.x uses httpx2; older SDK releases use httpx.
    from anthropic import _base_client
    native_http = getattr(_base_client, "httpx2", httpx)

    def handler(request: httpx.Request) -> httpx.Response:
        return native_http.Response(
            200,
            json={
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-5",
                "content": [{"type": "text", "text": "hi"}],
                "stop_reason": "end_turn",
                "stop_sequence": None,
                "usage": {"input_tokens": 1, "output_tokens": 1},
            },
        )

    sdk = make_sdk()
    struct_anthropic.patch(sdk)
    try:
        client = anthropic.Anthropic(api_key="test-not-real", max_retries=0, http_client=native_http.Client(transport=native_http.MockTransport(handler)))
        outer = sdk._tracer_provider.get_tracer(AG2_SCOPE)  # type: ignore[union-attr]
        with outer.start_as_current_span(f"{operation} claude-sonnet-5", attributes={"gen_ai.operation.name": operation}):
            client.messages.create(model="claude-sonnet-5", max_tokens=5, messages=[{"role": "user", "content": "hi"}])
    finally:
        struct_anthropic.unpatch()
    assert [s.instrumentation_scope.name for s in _spans(span_exporter, "") if s.instrumentation_scope] == [AG2_SCOPE]


# ---------------------------------------------------------------------------
# AG2 0.x
# ---------------------------------------------------------------------------

_TOOL_CALL = {"id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": '{"city": "Paris"}'}}


class _Http(httpx.Client):
    """AG2 deep-copies ``llm_config``; its docs ask HTTP clients to copy as themselves."""

    def __deepcopy__(self, memo: Any) -> "_Http":
        return self


class _OpenAI:
    """A chat-completions endpoint: a tool call when tools are offered first, then the answer."""

    def __init__(self, status_code: int = 200, tool_first: bool = True) -> None:
        self.status_code = status_code
        self.tool_first = tool_first
        self.requests: list[dict[str, Any]] = []
        self.suppressed_during_call: list[bool] = []

    def _respond(self, request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content)
        self.requests.append(body)
        self.suppressed_during_call.append(is_genai_suppressed())
        if self.status_code >= 400:
            return httpx.Response(self.status_code, json={"error": {"message": "boom", "type": "server_error"}})
        if body.get("stream"):
            chunks = [
                {"role": "assistant", "content": "Rainy in "},
                {"content": "Paris. TERMINATE"},
            ]
            lines = [
                {
                    "id": f"chatcmpl-{len(self.requests)}",
                    "object": "chat.completion.chunk",
                    "created": 1,
                    "model": "gpt-4.1-mini-2025-04-14",
                    "choices": [{"index": 0, "delta": delta, "finish_reason": "stop" if i == len(chunks) - 1 else None}],
                }
                for i, delta in enumerate(chunks)
            ]
            text = "".join(f"data: {json.dumps(line)}\n\n" for line in lines) + "data: [DONE]\n\n"
            return httpx.Response(200, headers={"content-type": "text/event-stream"}, text=text)
        if self.tool_first and len(self.requests) == 1 and body.get("tools"):
            message: dict[str, Any] = {"role": "assistant", "content": None, "tool_calls": [_TOOL_CALL]}
            finish = "tool_calls"
        elif self.tool_first and len(self.requests) == 1 and body.get("functions"):
            message = {"role": "assistant", "content": None, "function_call": _TOOL_CALL["function"]}
            finish = "function_call"
        else:
            message, finish = {"role": "assistant", "content": "Rainy in Paris. TERMINATE"}, "stop"
        return httpx.Response(
            200,
            json={
                "id": f"chatcmpl-{len(self.requests)}",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-4.1-mini-2025-04-14",
                "choices": [{"index": 0, "message": message, "finish_reason": finish}],
                "usage": {
                    "prompt_tokens": 50,
                    "completion_tokens": 5,
                    "total_tokens": 55,
                    "prompt_tokens_details": {"cached_tokens": 20},
                },
            },
        )

    def config(self, **extra: Any) -> dict[str, Any]:
        return {
            "model": "gpt-4.1-mini",
            "api_key": "sk-test-not-real",
            "http_client": _Http(transport=httpx.MockTransport(self._respond)),
            "temperature": 0.3,
            "max_tokens": 64,
            **extra,
        }


def get_weather(city: str) -> str:
    """Current weather for a city."""
    return f"14C and raining in {city}"


def _pair(api: _OpenAI, tool: Any = get_weather) -> tuple[Any, Any]:
    from autogen import ConversableAgent

    assistant = ConversableAgent(
        name="weather",
        system_message="Be brief.",
        llm_config={"config_list": [api.config()]},
        human_input_mode="NEVER",
    )
    user = ConversableAgent(
        name="user",
        llm_config=False,
        human_input_mode="NEVER",
        is_termination_msg=lambda m: "TERMINATE" in (m.get("content") or ""),
    )
    assistant.register_for_llm(name="get_weather", description="Current weather for a city.")(tool)
    user.register_for_execution(name="get_weather")(tool)
    return user, assistant


_MESSAGES = [{"role": "system", "content": "Be brief."}, {"role": "user", "content": "Weather in Paris?"}]


@needs_ag2
def test_an_openai_wrapper_call_is_one_chat_span(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk()
    response = OpenAIWrapper(config_list=[_OpenAI().config()]).create(messages=_MESSAGES)

    assert response.choices[0].message.content == "Rainy in Paris. TERMINATE"
    span = _one(span_exporter, "chat")
    attrs = span.attributes
    assert span.name == "chat gpt-4.1-mini"
    assert span.kind == SpanKind.CLIENT
    assert span.status.status_code == StatusCode.OK
    assert attrs["gen_ai.operation.name"] == "chat"
    assert attrs["gen_ai.provider.name"] == "openai"
    assert attrs["gen_ai.request.model"] == "gpt-4.1-mini"
    assert attrs["gen_ai.request.temperature"] == 0.3
    assert attrs["gen_ai.request.max_tokens"] == 64
    assert attrs["gen_ai.response.model"] == "gpt-4.1-mini-2025-04-14"
    assert attrs["gen_ai.response.id"] == "chatcmpl-1"
    assert attrs["gen_ai.response.finish_reasons"] == ("stop",)
    assert attrs["gen_ai.usage.input_tokens"] == 50
    assert attrs["gen_ai.usage.cache_read.input_tokens"] == 20
    assert attrs["gen_ai.usage.output_tokens"] == 5
    assert attrs["struct.input.message_count"] == 2


@pytest.mark.parametrize(
    ("api_type", "provider"),
    [
        (None, "openai"),
        ("azure", "azure.ai.openai"),
        ("anthropic", "anthropic"),
        ("google", "gcp.gemini"),
        ("openai_v2", "openai"),
        ("responses_v2", "openai"),
        ("anthropic_v2", "anthropic"),
        ("bedrock_v2", "aws.bedrock"),
    ],
)
def test_the_config_api_type_names_the_provider(api_type: Optional[str], provider: str) -> None:
    from struct_sdk.ag2 import _provider_name

    assert _provider_name(api_type) == provider


@needs_ag2
def test_the_span_records_the_request_ag2_sent_not_the_call_overrides(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    # AG2 merges the call's config UNDER the client's: the config list wins.
    make_sdk()
    api = _OpenAI()
    OpenAIWrapper(config_list=[api.config()]).create(messages=_MESSAGES, model="gpt-4.1", temperature=0.7)

    sent = api.requests[-1]
    assert (sent["model"], sent["temperature"]) == ("gpt-4.1-mini", 0.3)
    span = _one(span_exporter, "chat")
    assert span.name == "chat gpt-4.1-mini"
    assert span.attributes["gen_ai.request.model"] == "gpt-4.1-mini"
    assert span.attributes["gen_ai.request.temperature"] == 0.3


@needs_ag2
def test_round_robin_and_fallback_record_the_client_that_answered(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    api = _OpenAI()
    wrapper = OpenAIWrapper(
        config_list=[api.config(model="gpt-4.1-mini"), api.config(model="gpt-4.1-nano")], routing_method="round_robin"
    )
    wrapper.create(messages=_MESSAGES)
    wrapper.create(messages=_MESSAGES)
    failing, answering = _OpenAI(status_code=500), _OpenAI()
    OpenAIWrapper(config_list=[failing.config(model="gpt-4.1"), answering.config(model="gpt-4.1-nano")]).create(
        messages=_MESSAGES
    )

    spans = sorted(_spans(span_exporter, "chat"), key=lambda s: s.start_time or 0)
    assert [s.attributes["gen_ai.request.model"] for s in spans] == ["gpt-4.1-mini", "gpt-4.1-nano", "gpt-4.1-nano"]
    assert [s.status.status_code for s in spans] == [StatusCode.OK] * 3


@needs_ag2
@pytest.mark.parametrize(("config_stream", "sent_stream"), [(None, True), (False, False)])
def test_streamed_calls_are_recorded_from_the_response_ag2_assembles(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    config_stream: Optional[bool],
    sent_stream: bool,
) -> None:
    make_sdk(ContentCaptureMode.SPAN_ONLY)
    api = _OpenAI()
    extra = {} if config_stream is None else {"stream": config_stream}
    response = OpenAIWrapper(config_list=[api.config(**extra)]).create(messages=_MESSAGES, stream=True)

    assert bool(api.requests[-1].get("stream")) is sent_stream
    assert response.choices[0].message.content == "Rainy in Paris. TERMINATE"
    span = _one(span_exporter, "chat")
    assert json.loads(span.attributes["gen_ai.output.messages"])[0]["parts"] == [
        {"type": "text", "content": "Rainy in Paris. TERMINATE"}
    ]


@needs_ag2
def test_content_is_the_message_ag2_instantiated_and_the_template_runs_once(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.SPAN_ONLY)
    calls: list[str] = []

    def template(context: dict[str, Any]) -> str:
        calls.append(context["name"])
        return "Hello " + context["name"]

    OpenAIWrapper(config_list=[_OpenAI().config()]).create(
        messages=[{"role": "user", "content": template}], context={"name": "acme"}
    )

    assert calls == ["acme"]
    span = _one(span_exporter, "chat")
    assert json.loads(span.attributes["gen_ai.input.messages"]) == [
        {"role": "user", "parts": [{"type": "text", "content": "Hello acme"}]}
    ]


@needs_ag2
@pytest.mark.parametrize("mode", ALL_MODES)
def test_a_v2_client_response_is_recorded(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    make_sdk(mode)
    response = OpenAIWrapper(config_list=[_OpenAI().config(api_type="openai_v2")]).create(messages=_MESSAGES)

    assert type(response).__name__ == "UnifiedResponse"
    span = _one(span_exporter, "chat")
    attrs = span.attributes
    assert attrs["gen_ai.provider.name"] == "openai"
    assert attrs["gen_ai.response.finish_reasons"] == ("stop",)
    assert attrs["gen_ai.response.id"] == "chatcmpl-1"
    assert (attrs["gen_ai.usage.input_tokens"], attrs["gen_ai.usage.output_tokens"]) == (50, 5)
    # AG2's conversion drops cached_tokens; the OpenAI patch hands the API's over.
    assert attrs["gen_ai.usage.cache_read.input_tokens"] == 20
    answer = [{"type": "text", "content": "Rainy in Paris. TERMINATE"}]
    span_on = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    events_on = mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    if span_on:
        assert json.loads(attrs["gen_ai.output.messages"])[0]["parts"] == answer
    else:
        assert "gen_ai.output.messages" not in attrs
    if events_on:
        # The call's one record: the answer with its finish reason, the input.
        record = _call_detail(log_exporter, span)
        assert record["gen_ai.output.messages"] == [{"role": "assistant", "parts": answer, "finish_reason": "stop"}]
        assert [m["role"] for m in record["gen_ai.input.messages"]] == ["system", "user"]
        assert record["gen_ai.response.finish_reasons"] == ["stop"]
        assert record["gen_ai.provider.name"] == "openai"
        assert (record["gen_ai.usage.input_tokens"], record["gen_ai.usage.output_tokens"]) == (50, 5)
    else:
        assert log_exporter.get_finished_logs() == ()


@needs_ag2
def test_legacy_function_calls_are_tool_calls(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter
) -> None:
    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    functions = [{"name": "get_weather", "description": "Current weather for a city.", "parameters": {"type": "object"}}]
    wrapper = OpenAIWrapper(config_list=[_OpenAI().config()])
    first = wrapper.create(messages=_MESSAGES, functions=functions)
    call = first.choices[0].message.function_call
    follow_up = _MESSAGES + [
        {"role": "assistant", "content": None, "function_call": {"name": call.name, "arguments": call.arguments}},
        {"role": "function", "name": "get_weather", "content": "14C and raining in Paris"},
    ]
    wrapper.create(messages=follow_up, functions=functions)

    first_span, second_span = sorted(_spans(span_exporter, "chat"), key=lambda s: s.start_time or 0)
    tool_call = {"type": "tool_call", "name": "get_weather", "arguments": {"city": "Paris"}}
    assert first_span.attributes["gen_ai.response.finish_reasons"] == ("function_call",)
    assert json.loads(first_span.attributes["gen_ai.output.messages"])[0] == {
        "role": "assistant", "parts": [tool_call], "finish_reason": "tool_calls"
    }
    assert json.loads(first_span.attributes["gen_ai.tool.definitions"]) == [
        {"type": "function", "name": "get_weather", "description": "Current weather for a city.", "parameters": {"type": "object"}}
    ]
    inputs = json.loads(second_span.attributes["gen_ai.input.messages"])
    assert inputs[2] == {"role": "assistant", "parts": [tool_call]}
    assert inputs[3]["role"] == "tool"
    # The same content in each call's one record (span_and_event).
    _one_record_per_chat(log_exporter, span_exporter)
    first_record = _call_detail(log_exporter, first_span)
    assert first_record["gen_ai.output.messages"] == [
        {"role": "assistant", "parts": [tool_call], "finish_reason": "tool_calls"}
    ]
    assert first_record["gen_ai.response.finish_reasons"] == ["function_call"]
    assert first_record["gen_ai.tool.definitions"] == json.loads(first_span.attributes["gen_ai.tool.definitions"])
    assert _call_detail(log_exporter, second_span)["gen_ai.input.messages"] == inputs


@needs_ag2
def test_tool_definitions_use_the_flat_genai_shape(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk(ContentCaptureMode.SPAN_ONLY)
    tools = [{"type": "function", "function": {"name": "get_weather", "description": "d", "parameters": {"type": "object"}}}]
    OpenAIWrapper(config_list=[_OpenAI(tool_first=False).config()]).create(messages=_MESSAGES, tools=tools)
    span = _one(span_exporter, "chat")
    assert json.loads(span.attributes["gen_ai.tool.definitions"]) == [
        {"type": "function", "name": "get_weather", "description": "d", "parameters": {"type": "object"}}
    ]


@needs_ag2
@pytest.mark.parametrize("api_type", ["openai", "openai_v2"])
def test_without_content_capture_messages_are_counted_not_mapped(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    monkeypatch: pytest.MonkeyPatch,
    api_type: str,
) -> None:
    make_sdk(ContentCaptureMode.NONE)
    calls: list[str] = []
    for name in ("_messages", "_content_parts", "_tool_call_parts", "_function_call_parts", "_block_parts", "_tool_definitions"):
        monkeypatch.setattr(struct_ag2, name, lambda *args, _name=name, **kwargs: calls.append(_name) or [])
    monkeypatch.setattr(struct_ag2, "truncate_and_serialize", lambda value: calls.append("serialize") or "[]")
    tools = [{"type": "function", "function": {"name": "get_weather", "description": "d", "parameters": {"type": "object"}}}]
    OpenAIWrapper(config_list=[_OpenAI(tool_first=False).config(api_type=api_type)]).create(messages=_MESSAGES, tools=tools)

    assert calls == []  # no message, answer or tool definition built
    attrs = _one(span_exporter, "chat").attributes
    assert attrs["struct.input.message_count"] == 2
    assert attrs["gen_ai.response.finish_reasons"] == ("stop",)
    assert attrs["gen_ai.usage.input_tokens"] == 50
    assert log_exporter.get_finished_logs() == ()


def _anthropic_transport(monkeypatch: pytest.MonkeyPatch, usage: dict[str, Any]) -> None:
    def handle(self: Any, request: httpx.Request) -> httpx.Response:
        assert request.url.host == "api.anthropic.com"
        return httpx.Response(
            200,
            json={
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-4-5",
                "content": [{"type": "text", "text": "Rainy in Paris."}],
                "stop_reason": "end_turn",
                "stop_sequence": None,
                "usage": usage,
            },
        )

    monkeypatch.setattr(httpx.HTTPTransport, "handle_request", handle)


@needs_ag2
@pytest.mark.parametrize("api_type", ["anthropic", "anthropic_v2"])
def test_an_anthropic_call_keeps_the_native_cache_usage_in_one_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch, api_type: str
) -> None:
    pytest.importorskip("anthropic")
    import struct_sdk.anthropic as struct_anthropic

    _anthropic_transport(
        monkeypatch,
        {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 50},
    )
    sdk = make_sdk()
    struct_anthropic.patch(sdk)
    try:
        config = {"model": "claude-sonnet-4-5", "api_key": "test-not-real", "api_type": api_type}
        response = OpenAIWrapper(config_list=[config]).create(messages=[{"role": "user", "content": "Weather?"}])
    finally:
        struct_anthropic.unpatch()

    # AG2's own response still carries its converted usage; only the span changes.
    usage = response.usage
    assert (usage["prompt_tokens"] if isinstance(usage, dict) else usage.prompt_tokens) == 10
    span = _one(span_exporter, "chat")
    assert span.instrumentation_scope.name == "struct-sdk-ag2"  # type: ignore[union-attr]
    assert span.attributes["gen_ai.provider.name"] == "anthropic"
    assert span.attributes["gen_ai.usage.input_tokens"] == 160
    assert span.attributes["gen_ai.usage.cache_read.input_tokens"] == 100
    assert span.attributes["gen_ai.usage.cache_creation.input_tokens"] == 50
    assert span.attributes["gen_ai.usage.output_tokens"] == 5


@needs_ag2
@pytest.mark.parametrize("api_type", ["anthropic", "anthropic_v2"])
def test_an_anthropic_call_counts_a_declined_attempt_in_its_one_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch, api_type: str
) -> None:
    pytest.importorskip("anthropic")
    import struct_sdk.anthropic as struct_anthropic

    declined = {"input_tokens": 5, "output_tokens": 2, "cache_read_input_tokens": 20, "cache_creation_input_tokens": 4}
    answered = {"input_tokens": 11, "output_tokens": 7, "cache_read_input_tokens": 30, "cache_creation_input_tokens": 6}
    after_a_fallback = {
        **answered,
        "output_tokens_details": {"thinking_tokens": 3},
        "iterations": [{"type": "message", **declined}, {"type": "fallback_message", **answered}],
    }
    struct_anthropic.patch(make_sdk())
    try:
        config = {"model": "claude-sonnet-4-5", "api_key": "test-not-real", "api_type": api_type}
        client = OpenAIWrapper(config_list=[config])
        for usage in (after_a_fallback, {"input_tokens": 1, "output_tokens": 1}):
            _anthropic_transport(monkeypatch, usage)
            client.create(messages=[{"role": "user", "content": "Weather?"}])
    finally:
        struct_anthropic.unpatch()

    spans = span_exporter.get_finished_spans()
    assert [span.instrumentation_scope.name for span in spans] == ["struct-sdk-ag2"] * 2  # type: ignore[union-attr]
    first, second = (
        {key.removeprefix("gen_ai.usage."): value for key, value in (span.attributes or {}).items() if "usage" in key}
        for span in spans
    )
    assert first == {
        "input_tokens": 5 + 20 + 4 + 11 + 30 + 6, "output_tokens": 2 + 7, "cache_read.input_tokens": 20 + 30,
        "cache_creation.input_tokens": 4 + 6, "reasoning.output_tokens": 3,
    }
    assert second == {"input_tokens": 1, "output_tokens": 1}


def test_native_usage_reaches_only_a_collecting_owner() -> None:
    from struct_sdk._genai_content import collect_native_usage, report_native_usage, stop_collecting_native_usage

    seen: dict[str, int] = {}
    report_native_usage({"input_tokens": 1})  # nobody collecting: dropped
    token = collect_native_usage(seen.update)
    try:
        report_native_usage({"input_tokens": 3, "cache_read": 2})
    finally:
        stop_collecting_native_usage(token)
    report_native_usage({"input_tokens": 9})
    assert seen == {"input_tokens": 3, "cache_read": 2}


def test_the_openai_patch_hands_an_owner_usage_in_either_apis_names() -> None:
    """A Chat Completions response names its usage prompt_tokens / completion_tokens,
    not Responses' input_tokens / output_tokens; an owning AG2 span must get the
    provider's numbers either way, not zeros."""
    from types import SimpleNamespace

    chat = SimpleNamespace(
        prompt_tokens=120,
        completion_tokens=30,
        prompt_tokens_details=SimpleNamespace(cached_tokens=100),
        completion_tokens_details=SimpleNamespace(reasoning_tokens=12),
    )
    assert struct_openai._native_usage(SimpleNamespace(usage=chat)) == {
        "input_tokens": 120, "output_tokens": 30, "cache_read": 100, "cache_creation": 0, "reasoning": 12,
    }
    responses = SimpleNamespace(
        input_tokens=50,
        output_tokens=5,
        input_tokens_details=SimpleNamespace(cached_tokens=10, cache_write_tokens=4),
        output_tokens_details=None,
    )
    assert struct_openai._native_usage(SimpleNamespace(usage=responses)) == {
        "input_tokens": 50, "output_tokens": 5, "cache_read": 10, "cache_creation": 4, "reasoning": 0,
    }


def test_an_owner_gets_xai_output_tokens_that_include_reasoning() -> None:
    """xAI's completion_tokens exclude reasoning tokens (OpenAI's include them), so
    the usage handed to an owning framework adds them back, as the patch's own span
    does; the reasoning sub-count is unchanged."""
    from types import SimpleNamespace

    chat = SimpleNamespace(
        prompt_tokens=120,
        completion_tokens=1,
        prompt_tokens_details=None,
        completion_tokens_details=SimpleNamespace(reasoning_tokens=78),
    )
    usage = struct_openai._native_usage(SimpleNamespace(usage=chat), "x_ai")
    assert (usage["output_tokens"], usage["reasoning"]) == (79, 78)
    assert struct_openai._native_usage(SimpleNamespace(usage=chat), "openai")["output_tokens"] == 1


@needs_ag2
@pytest.mark.parametrize("scope", [AG2_SCOPE, "some.other.library"])
@pytest.mark.parametrize("operation", ["chat", "text_completion", "generate_content"])
def test_the_ag2_model_wrapper_defers_under_any_ag2_inference_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, operation: str, scope: str
) -> None:
    sdk = make_sdk()
    outer = sdk._tracer_provider.get_tracer(scope)  # type: ignore[union-attr]
    with outer.start_as_current_span(f"{operation} x", attributes={"gen_ai.operation.name": operation}):
        OpenAIWrapper(config_list=[_OpenAI().config()]).create(messages=_MESSAGES)
    scopes = [s.instrumentation_scope.name for s in _spans(span_exporter, "") if s.instrumentation_scope]
    assert scopes.count("struct-sdk-ag2") == (0 if scope == AG2_SCOPE else 1)
    assert scopes.count(scope) == 1


@needs_ag2
def test_a_model_call_on_another_thread_keeps_the_session_when_the_trace_context_is_carried(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    # Full-app mode's threading instrumentation carries OpenTelemetry's
    # context into AG2's executor thread, but not Struct's contextvar.
    from opentelemetry import context as otel_context

    sdk = make_sdk()
    with sdk.agent(name="support", session_id="sess-thread"):
        carried = otel_context.get_current()

        def run() -> None:
            token = otel_context.attach(carried)
            try:
                OpenAIWrapper(config_list=[_OpenAI().config()]).create(messages=_MESSAGES)
            finally:
                otel_context.detach(token)

        worker = threading.Thread(target=run)
        worker.start()
        worker.join()

    support = _one(span_exporter, "invoke_agent support")
    chat = _one(span_exporter, "chat")
    assert chat.parent is not None and chat.parent.span_id == support.context.span_id
    assert chat.attributes["gen_ai.conversation.id"] == "sess-thread"


@needs_ag2
def test_in_attach_mode_the_session_reaches_ag2_spans_on_the_host_provider(span_exporter: _InMemorySpanExporter) -> None:
    from opentelemetry.sdk.trace import TracerProvider

    host = TracerProvider()
    host.add_span_processor(SimpleSpanProcessor(span_exporter))
    otel_trace.set_tracer_provider(host)
    _patched_integrations.clear()
    struct_ag2.unpatch()
    sdk = StructSDK()
    sdk.init(ingest_key="pk-test-key", endpoint="http://localhost:4318", content_capture=ContentCaptureMode.NONE)
    assert sdk._full_app is not None and sdk._full_app.host_processors  # attach mode
    try:
        with sdk.agent(name="support", session_id="sess-host"):
            with host.get_tracer(AG2_SCOPE).start_as_current_span("chat gpt-4.1-mini"):
                pass
    finally:
        sdk._shutdown()

    ag2_span = [s for s in span_exporter.get_finished_spans() if s.instrumentation_scope and s.instrumentation_scope.name == AG2_SCOPE]
    assert len(ag2_span) == 1
    assert ag2_span[0].attributes["gen_ai.conversation.id"] == "sess-host"


@needs_ag2
def test_ai_only_mode_leaves_the_host_provider_alone(make_sdk: Any) -> None:
    from opentelemetry.sdk.trace import TracerProvider

    host = TracerProvider()
    otel_trace.set_tracer_provider(host)
    before = list(host._active_span_processor._span_processors)
    make_sdk()  # auto_instrument=False
    assert list(host._active_span_processor._span_processors) == before


@needs_ag2
def test_a_two_agent_chat_records_chats_and_the_tool(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    sdk = make_sdk()
    api = _OpenAI()
    user, assistant = _pair(api)
    with sdk.agent(name="support", session_id="sess-ag2"):
        user.initiate_chat(assistant, message="Weather in Paris?", max_turns=3)

    support = _one(span_exporter, "invoke_agent support")
    chats = sorted(_spans(span_exporter, "chat"), key=lambda s: s.start_time or 0)
    tool = _one(span_exporter, "execute_tool get_weather")
    assert len(chats) == 2
    assert chats[0].attributes["gen_ai.response.finish_reasons"] == ("tool_calls",)
    assert tool.attributes["gen_ai.tool.call.id"] == "call_1"
    assert tool.status.status_code == StatusCode.OK
    for span in chats + [tool]:
        assert span.parent is not None and span.parent.span_id == support.context.span_id
        assert span.attributes["gen_ai.conversation.id"] == "sess-ag2"
    assert support.attributes["gen_ai.provider.name"] == "openai"
    assert api.suppressed_during_call == [True, True]
    assert not is_genai_suppressed()


@needs_ag2
@pytest.mark.parametrize("mode", ALL_MODES)
def test_content_follows_the_capture_mode(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    make_sdk(mode)
    user, assistant = _pair(_OpenAI())
    user.initiate_chat(assistant, message="Weather in Paris?", max_turns=3)

    events_on = mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    span_on = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    first, second = sorted(_spans(span_exporter, "chat"), key=lambda s: s.start_time or 0)
    tool = _one(span_exporter, "execute_tool")
    assert first.attributes["gen_ai.usage.input_tokens"] == 50

    if span_on:
        inputs = json.loads(first.attributes["gen_ai.input.messages"])
        assert [m["role"] for m in inputs] == ["system", "user"]
        assert json.loads(first.attributes["gen_ai.output.messages"])[0]["parts"] == [
            {"type": "tool_call", "name": "get_weather", "id": "call_1", "arguments": {"city": "Paris"}}
        ]
        follow_up = json.loads(second.attributes["gen_ai.input.messages"])
        assert [m["role"] for m in follow_up] == ["system", "user", "assistant", "tool"]
        assert "get_weather" in first.attributes["gen_ai.tool.definitions"]
    else:
        for span in (first, second):
            for key in ("gen_ai.input.messages", "gen_ai.output.messages", "gen_ai.tool.definitions"):
                assert key not in span.attributes

    if events_on:
        # One operation.details record per model call, each linked to its chat
        # span; Struct's OpenAI patch underneath added no span and no record.
        _one_record_per_chat(log_exporter, span_exporter)
        first_record, second_record = _call_detail(log_exporter, first), _call_detail(log_exporter, second)
        # System messages are chat history: in each call's input messages.
        assert [m["role"] for m in first_record["gen_ai.input.messages"]] == ["system", "user"]
        assert first_record["gen_ai.input.messages"][0]["parts"] == [{"type": "text", "content": "Be brief."}]
        assert first_record["gen_ai.output.messages"] == [{
            "role": "assistant",
            "parts": [{"type": "tool_call", "name": "get_weather", "id": "call_1", "arguments": {"city": "Paris"}}],
            "finish_reason": "tool_calls",
        }]
        assert [d["name"] for d in first_record["gen_ai.tool.definitions"]] == ["get_weather"]
        follow_up_record = second_record["gen_ai.input.messages"]
        assert [m["role"] for m in follow_up_record] == ["system", "user", "assistant", "tool"]
        assert follow_up_record[3]["parts"][0]["id"] == "call_1"
        assert second_record["gen_ai.output.messages"][0]["finish_reason"] == "stop"
        for record in (first_record, second_record):
            assert "gen_ai.system_instructions" not in record
            assert record["gen_ai.usage.input_tokens"] == 50
        assert [r["gen_ai.response.finish_reasons"] for r in (first_record, second_record)] == [["tool_calls"], ["stop"]]
    else:
        assert log_exporter.get_finished_logs() == ()

    captured = events_on or span_on
    assert ("gen_ai.tool.call.arguments" in tool.attributes) == captured
    assert ("gen_ai.tool.call.result" in tool.attributes) == captured
    if captured:
        assert json.loads(tool.attributes["gen_ai.tool.call.arguments"]) == {"city": "Paris"}
        assert tool.attributes["gen_ai.tool.call.result"] == "14C and raining in Paris"


@needs_ag2
@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.EVENT_ONLY])
def test_ag2s_own_instrumentation_owns_the_calls_and_gets_the_session(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, mode: ContentCaptureMode
) -> None:
    from autogen.opentelemetry import instrument_agent, instrument_llm_wrapper

    sdk = make_sdk(mode)
    provider = sdk._tracer_provider
    capture = mode != ContentCaptureMode.NONE
    # AG2 wraps the model call after Struct did: its span is outside Struct's.
    instrument_llm_wrapper(tracer_provider=provider, capture_messages=capture)  # type: ignore[arg-type]
    user, assistant = _pair(_OpenAI())
    instrument_agent(assistant, tracer_provider=provider)  # type: ignore[arg-type]
    instrument_agent(user, tracer_provider=provider)  # type: ignore[arg-type]
    with sdk.agent(name="support", session_id="sess-own"):
        user.initiate_chat(assistant, message="Weather in Paris?", max_turns=3)

    chats = _spans(span_exporter, "chat")
    tools = _spans(span_exporter, "execute_tool")
    assert chats and all(s.instrumentation_scope.name == AG2_SCOPE for s in chats)  # type: ignore[union-attr]
    assert tools and all(s.instrumentation_scope.name == AG2_SCOPE for s in tools)  # type: ignore[union-attr]
    for span in chats + tools:
        assert span.attributes["gen_ai.conversation.id"] == "sess-own"
    # AG2's span owns each call: Struct's AG2 wrapper and the OpenAI patch under
    # it record no span and no content, so Struct writes no operation.details
    # record; the content on AG2's span is what AG2's own setting wrote.
    assert log_exporter.get_finished_logs() == ()
    for chat in chats:
        assert ("gen_ai.input.messages" in chat.attributes) == capture


@needs_ag2
def test_an_instrumented_llm_wrapper_is_left_alone(make_sdk: Any) -> None:
    from autogen.opentelemetry import instrument_llm_wrapper

    struct_ag2.unpatch()
    sdk = make_sdk()
    struct_ag2.unpatch()
    instrument_llm_wrapper(tracer_provider=sdk._tracer_provider)  # type: ignore[arg-type]
    theirs = OpenAIWrapper.create
    struct_ag2.patch(sdk)
    assert OpenAIWrapper.create is theirs


@needs_ag2
def test_a_framework_that_owns_the_call_suppresses_the_span(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk()
    pair = suppress_genai_token()
    try:
        OpenAIWrapper(config_list=[_OpenAI().config()]).create(messages=_MESSAGES)
    finally:
        reset_genai(pair)
    assert _spans(span_exporter, "chat") == []


@needs_ag2
def test_a_failing_tool_is_a_tool_error_span(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    def get_weather(city: str) -> str:
        """Current weather for a city."""
        raise ValueError("weather service down")

    make_sdk()
    user, assistant = _pair(_OpenAI(), tool=get_weather)
    user.initiate_chat(assistant, message="Weather in Paris?", max_turns=3)
    tool = _one(span_exporter, "execute_tool")
    assert tool.status.status_code == StatusCode.ERROR
    assert tool.attributes["error.type"] == "tool_error"


@needs_ag2
def test_a_telemetry_base_exception_still_ends_the_tool_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch
) -> None:
    from autogen import ConversableAgent

    def interrupted(*args: Any) -> None:
        raise KeyboardInterrupt  # e.g. a result's __str__ while recording it

    monkeypatch.setattr(struct_ag2, "_set_tool_result", interrupted)
    make_sdk(ContentCaptureMode.SPAN_ONLY)
    agent = ConversableAgent(name="user", llm_config=False, human_input_mode="NEVER")
    agent.register_function(function_map={"get_weather": get_weather})
    ok, result = agent.execute_function({"name": "get_weather", "arguments": '{"city": "Paris"}'}, call_id="call_1")

    assert ok and result["content"] == "14C and raining in Paris"
    tool = _one(span_exporter, "execute_tool get_weather")
    assert tool.end_time is not None
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


@needs_ag2
@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.EVENT_ONLY])
def test_api_errors_re_raise_unchanged_and_mark_the_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, mode: ContentCaptureMode
) -> None:
    make_sdk(mode)
    with pytest.raises(openai.InternalServerError):
        OpenAIWrapper(config_list=[_OpenAI(status_code=500).config()]).create(messages=_MESSAGES)
    chat = _one(span_exporter, "chat")
    assert chat.status.status_code == StatusCode.ERROR
    assert chat.attributes["error.type"] == "InternalServerError"
    assert not is_genai_suppressed()
    if mode == ContentCaptureMode.EVENT_ONLY:
        # The failed call's one record keeps its input and the error, no output.
        _one_record_per_chat(log_exporter, span_exporter)
        record = _call_detail(log_exporter, chat)
        assert record["error.type"] == "InternalServerError"
        assert [m["role"] for m in record["gen_ai.input.messages"]] == ["system", "user"]
        assert "gen_ai.output.messages" not in record
    else:
        assert log_exporter.get_finished_logs() == ()


@needs_ag2
def test_the_host_exception_reaches_the_caller_as_the_same_object(make_sdk: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    class Hostile(Exception):
        def __str__(self) -> str:
            raise RuntimeError("no str")

    boom = Hostile()

    def failing(self: Any, **config: Any) -> Any:
        raise boom

    struct_ag2.unpatch()
    monkeypatch.setattr(OpenAIWrapper, "create", failing)
    make_sdk()
    with pytest.raises(Hostile) as caught:
        OpenAIWrapper(config_list=[_OpenAI().config()]).create(messages=_MESSAGES)
    assert caught.value is boom


@needs_ag2
@pytest.mark.parametrize("method", ["set_attribute", "set_status", "end"])
def test_broken_spans_never_break_the_chat(
    make_sdk: Any, caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch, method: str
) -> None:
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    struct_ag2.unpatch()
    real = sdk.get_tracer
    monkeypatch.setattr(
        sdk, "get_tracer", lambda name="struct-sdk": make_throwing_tracer(real(name), lambda s: ThrowingSpan(s, method))
    )
    struct_ag2.patch(sdk)

    user, assistant = _pair(_OpenAI())
    result = user.initiate_chat(assistant, message="Weather in Paris?", max_turns=3)
    assert "Rainy in Paris" in str(result.chat_history[-1]["content"])
    assert _loud_records(caplog) == []
    assert not is_genai_suppressed()
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


@needs_ag2
def test_hostile_messages_never_break_the_call(make_sdk: Any, caplog: pytest.LogCaptureFixture) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    from struct_sdk.ag2 import _messages

    class Weird(dict):  # type: ignore[type-arg]
        def get(self, *args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("no get")

    assert _messages([Weird(role="user"), object(), {"role": 7}]) == []
    OpenAIWrapper(config_list=[_OpenAI().config()]).create(messages=[{"role": "user", "content": [{"type": "text", "text": "hi"}]}])
    assert _loud_records(caplog) == []


@needs_ag2
def test_patch_wraps_once_and_unpatch_restores(make_sdk: Any) -> None:
    from autogen import ConversableAgent

    struct_ag2.unpatch()
    originals = (OpenAIWrapper.create, ConversableAgent.execute_function, ConversableAgent.a_execute_function)
    sdk = make_sdk()
    wrapped = (OpenAIWrapper.create, ConversableAgent.execute_function, ConversableAgent.a_execute_function)
    assert all(w is not o for w, o in zip(wrapped, originals))
    struct_ag2.patch(sdk)
    assert (OpenAIWrapper.create, ConversableAgent.execute_function, ConversableAgent.a_execute_function) == wrapped
    struct_ag2.unpatch()
    assert (OpenAIWrapper.create, ConversableAgent.execute_function, ConversableAgent.a_execute_function) == originals


@needs_ag2
def test_struct_init_auto_instruments_ag2() -> None:
    _patched_integrations.clear()
    struct_ag2.unpatch()
    sdk = StructSDK()
    sdk.init(ingest_key="pk-test-key", endpoint="http://localhost:4318", content_capture=ContentCaptureMode.NONE)
    assert "ag2" in _patched_integrations
    assert getattr(OpenAIWrapper.create, "__struct_wrapped__", False)


@needs_ag2
@pytest.mark.asyncio
async def test_concurrent_async_chats_keep_their_tools_in_their_sessions(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    sdk = make_sdk()

    async def one(session: str) -> None:
        user, assistant = _pair(_OpenAI())
        async with sdk.agent(name=f"outer-{session}", session_id=session):
            await user.a_initiate_chat(assistant, message="Weather in Paris?", max_turns=3)

    await asyncio.gather(*(one(f"s{i}") for i in range(3)))

    outers = {s.context.span_id: s for s in _spans(span_exporter, "invoke_agent outer-")}
    assert len(outers) == 3
    tools = _spans(span_exporter, "execute_tool")
    assert len(tools) == 3
    for span in tools:
        assert span.parent is not None
        assert span.attributes["gen_ai.conversation.id"] == outers[span.parent.span_id].attributes["gen_ai.conversation.id"]
    # AG2 0.x runs an async agent's model call through run_in_executor, which
    # does not carry the caller's context: those chat spans are their own
    # traces, without the session.
    chats = _spans(span_exporter, "chat")
    assert len(chats) == 6
    assert all(s.parent is None and "gen_ai.conversation.id" not in s.attributes for s in chats)
    assert not is_genai_suppressed()


class _SpanLedger(SpanProcessor):
    """Every span started and ended on the provider, in order."""

    def __init__(self) -> None:
        self.started: list[int] = []
        self.ended: list[int] = []

    def on_start(self, span: Any, parent_context: Any = None) -> None:
        self.started.append(span.context.span_id)

    def on_end(self, span: ReadableSpan) -> None:
        self.ended.append(span.context.span_id)  # type: ignore[union-attr]


@needs_ag2
@pytest.mark.asyncio
async def test_sse_client_disconnect_while_a_tool_runs_ends_every_span_once(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    from fastapi import FastAPI
    from fastapi.responses import StreamingResponse

    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.EVENT_ONLY)
    ledger = _SpanLedger()
    sdk._tracer_provider.add_span_processor(ledger)
    tool_running = asyncio.Event()
    finished: list[bool] = []

    async def get_weather(city: str) -> str:
        """Current weather for a city."""
        tool_running.set()
        await asyncio.sleep(30)
        return "never"

    app = FastAPI()

    @app.get("/chat")
    async def chat() -> StreamingResponse:
        async def events() -> AsyncIterator[str]:
            yield "data: start\n\n"
            async with sdk.agent(name="support", session_id="sse-1"):
                user, assistant = _pair(_OpenAI(), tool=get_weather)
                run = asyncio.ensure_future(user.a_initiate_chat(assistant, message="Weather in Paris?", max_turns=3))
                try:
                    await tool_running.wait()
                    yield "data: tool running\n\n"
                    await run
                    yield "data: done\n\n"
                finally:
                    # The endpoint stops its chat when the client leaves.
                    run.cancel()
                    with contextlib.suppress(asyncio.CancelledError):
                        await run
            finished.append(True)

        return StreamingResponse(events(), media_type="text/event-stream")

    sent = await stream_until_disconnect(app, "/chat", chunks_before_disconnect=2)

    assert sent == 2 and finished == []  # the client left while the tool was awaiting
    assert ledger.started and sorted(ledger.started) == sorted(ledger.ended)
    assert len(ledger.ended) == len(set(ledger.ended))
    tool = _one(span_exporter, "execute_tool get_weather")
    assert tool.status.status_code == StatusCode.ERROR
    assert tool.attributes["error.type"] == "CancelledError"
    assert tool.attributes["gen_ai.conversation.id"] == "sse-1"
    assert _one(span_exporter, "invoke_agent support").end_time is not None
    assert _loud_records(caplog) == []
    assert not is_genai_suppressed()


@needs_ag2
@pytest.mark.parametrize("deferred", [False, True])
def test_routed_attempt_metadata_belongs_to_the_client_that_answered(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch, deferred: bool
) -> None:
    pytest.importorskip("anthropic")
    import struct_sdk.anthropic as struct_anthropic

    _anthropic_transport(monkeypatch, {"input_tokens": 10, "output_tokens": 7, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 50})
    sdk = make_sdk()
    struct_anthropic.patch(sdk)
    answering = _OpenAI()
    wrapper = OpenAIWrapper(**({"routing_method": "round_robin"} if deferred else {}), config_list=[
        {"model": "claude-sonnet-4-5", "api_key": "test-not-real", "api_type": "anthropic"},
        answering.config(),
    ])
    seen: list[str] = []

    def accept(context: Any, response: Any) -> bool:
        seen.append(response.model)
        return response.model.startswith("gpt")

    try:
        if deferred:
            wrapper.create(messages=_MESSAGES)  # advance past the first configured client
        with sdk.agent(name="routed"):
            owner = sdk._tracer_provider.get_tracer(AG2_SCOPE).start_as_current_span(
                "chat owned", attributes={"gen_ai.operation.name": "chat", "gen_ai.provider.name": "openai"}
            ) if deferred else contextlib.nullcontext()
            with owner:
                response = wrapper.create(messages=_MESSAGES, filter_func=accept)
    finally:
        struct_anthropic.unpatch()

    assert len(seen) == (1 if deferred else 2) and len(answering.requests) == 1
    assert response.usage.prompt_tokens == 50  # the customer's response stays unchanged
    assert struct_ag2._current_request.get() is None
    from struct_sdk._genai_content import native_usage_wanted
    assert not native_usage_wanted()
    parent = _one(span_exporter, "invoke_agent routed")
    # Existing first-provider propagation includes actual rejected attempts.
    assert parent.attributes["gen_ai.provider.name"] == ("openai" if deferred else "anthropic")
    chat = _one(span_exporter, "chat owned" if deferred else "chat")
    if deferred:
        assert chat.instrumentation_scope.name == AG2_SCOPE
        assert len([s for s in _spans(span_exporter, "chat") if s.parent and s.parent.span_id == parent.context.span_id]) == 1
    else:
        assert chat.attributes["gen_ai.provider.name"] == "openai"
        assert chat.attributes["gen_ai.usage.input_tokens"] == 50
        assert chat.attributes["gen_ai.usage.cache_read.input_tokens"] == 20
        assert "gen_ai.usage.cache_creation.input_tokens" not in chat.attributes


@pytest.mark.parametrize("fault", [RuntimeError, SystemExit])
def test_session_enrichment_fault_cannot_break_a_host_span(
    make_sdk: Any, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture, fault: type[BaseException]
) -> None:
    from opentelemetry.sdk.trace import Span, TracerProvider

    sdk = make_sdk()
    host = TracerProvider(shutdown_on_exit=False)
    host.add_span_processor(struct_ag2._SessionProcessor())
    original = Span.set_attribute

    def broken(span: Any, key: str, value: Any) -> None:
        if key == "gen_ai.conversation.id" and span.instrumentation_scope.name == AG2_SCOPE:
            raise fault("session telemetry failed")
        original(span, key, value)

    monkeypatch.setattr(Span, "set_attribute", broken)
    caught: Optional[BaseException] = None
    try:
        with sdk.agent(name="outer", session_id="safe-session"):
            try:
                span = host.get_tracer(AG2_SCOPE).start_span("host call")
                span.end()
            except BaseException as error:
                caught = error
    finally:
        host.shutdown()
    assert caught is None
    assert _loud_records(caplog) == []


def test_native_usage_sink_fault_is_contained(caplog: pytest.LogCaptureFixture) -> None:
    from struct_sdk._genai_content import collect_native_usage, report_native_usage, stop_collecting_native_usage

    def broken(usage: dict[str, int]) -> None:
        raise SystemExit("usage telemetry failed")

    caught: Optional[BaseException] = None
    token = collect_native_usage(broken)
    try:
        try:
            report_native_usage({"input_tokens": 1})
        except BaseException as error:
            caught = error
    finally:
        stop_collecting_native_usage(token)
    assert caught is None
    assert _loud_records(caplog) == []


@pytest.mark.parametrize("api_type", ["mistral", "mistral_v2"])
def test_mistral_names_the_published_provider(api_type: str) -> None:
    assert struct_ag2._provider_name(api_type) == "mistral"


@pytest.mark.asyncio
@pytest.mark.parametrize("outcome", ["success", "error", "cancel"])
async def test_ag2_1x_middleware_keeps_host_session_and_lifecycle(
    span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture, outcome: str
) -> None:
    telemetry = pytest.importorskip("ag2.middleware.builtin.telemetry")
    from ag2.events import ModelRequest, ModelResponse, Usage
    from opentelemetry.sdk.resources import Resource
    from opentelemetry.sdk.trace import TracerProvider

    resource = Resource.create({"service.name": "host-service"})
    host = TracerProvider(resource=resource, shutdown_on_exit=False)
    ledger = _SpanLedger()
    host.add_span_processor(ledger)
    host.add_span_processor(SimpleSpanProcessor(span_exporter))
    otel_trace.set_tracer_provider(host)
    sdk = StructSDK()
    sdk.init(ingest_key="pk-test-key", endpoint="http://localhost:4318", content_capture=ContentCaptureMode.NONE)
    sdk._tracer_provider.add_span_processor(ledger)
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))
    assert sdk._full_app is not None and sdk._full_app.host_processors
    assert otel_trace.get_tracer_provider() is host and host.resource is resource
    factory = telemetry.TelemetryMiddleware(tracer_provider=host, capture_content=False, provider_name="openai", model_name="gpt-5.4-mini")
    request = ModelRequest.ensure_request(["hi"])
    context = object()  # this LLM hook only forwards context to call_next
    middleware = factory(request, context)
    entered = asyncio.Event()
    errors: list[BaseException] = []
    results: list[Any] = []

    async def call_next(events: Any, passed_context: Any) -> Any:
        assert events == [request] and passed_context is context
        try:
            if outcome == "cancel":
                entered.set()
                await asyncio.Event().wait()
            raw = _responses_client(500 if outcome == "error" else 200).responses.create(model="gpt-5.4-mini", input="hi")
            response = ModelResponse(provider="openai", model=raw.model, finish_reason="stop", usage=Usage(
                prompt_tokens=raw.usage.input_tokens, completion_tokens=raw.usage.output_tokens,
            ))
            results.append(response)
            return response
        except BaseException as error:
            errors.append(error)
            raise

    try:
        with sdk.agent(name="modern", session_id="session-1x"):
            parent_span = otel_trace.get_current_span()
            if outcome == "cancel":
                task = asyncio.create_task(middleware.on_llm_call(call_next, [request], context))
                await entered.wait()
                task.cancel()
                with pytest.raises(asyncio.CancelledError) as caught:
                    await task
                assert caught.value is errors[0]
            elif outcome == "error":
                with pytest.raises(openai.InternalServerError) as caught:
                    await middleware.on_llm_call(call_next, [request], context)
                assert caught.value is errors[0]
            else:
                result = await middleware.on_llm_call(call_next, [request], context)
                assert result is results[0]
            assert otel_trace.get_current_span() is parent_span
        chat = _one(span_exporter, "chat")
        assert chat.instrumentation_scope.name == AG2_SCOPE
        assert chat.kind == SpanKind.CLIENT
        assert chat.attributes["gen_ai.operation.name"] == "chat"
        assert chat.attributes["gen_ai.conversation.id"] == "session-1x"
        outer = _one(span_exporter, "invoke_agent modern")
        assert chat.parent.span_id == outer.context.span_id
        assert len(ledger.started) == 2 and sorted(ledger.started) == sorted(ledger.ended)
        assert len(ledger.ended) == len(set(ledger.ended))
        if outcome == "success":
            assert chat.attributes["gen_ai.usage.input_tokens"] == 10
            assert chat.attributes["gen_ai.usage.output_tokens"] == 2
        elif outcome == "error":
            assert chat.status.status_code == StatusCode.ERROR
        else:
            # Struct enriches the host's spans; it must not rewrite native
            # cancellation status. Compare with the same hook on a bare provider.
            bare = TracerProvider(shutdown_on_exit=False)
            bare_exporter = _InMemorySpanExporter()
            bare.add_span_processor(SimpleSpanProcessor(bare_exporter))
            bare_middleware = telemetry.TelemetryMiddleware(tracer_provider=bare, capture_content=False)(request, context)
            bare_entered = asyncio.Event()

            async def bare_call_next(events: Any, passed_context: Any) -> Any:
                bare_entered.set()
                await asyncio.Event().wait()

            try:
                bare_task = asyncio.create_task(bare_middleware.on_llm_call(bare_call_next, [request], context))
                await bare_entered.wait()
                bare_task.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await bare_task
                baseline = bare_exporter.get_finished_spans()
                assert len(baseline) == 1 and baseline[0].end_time is not None
                assert chat.status.status_code == baseline[0].status.status_code
            finally:
                bare.shutdown()
        assert _loud_records(caplog) == []
        assert not is_genai_suppressed()
        assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN
    finally:
        sdk._shutdown()
        host.shutdown()


@needs_ag2
@pytest.mark.parametrize("api_type", ["responses", "responses_v2"])
def test_responses_native_cache_write_usage_remains_an_inclusive_subcount(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, api_type: str
) -> None:
    sdk = make_sdk()
    struct_openai.patch(sdk)
    client = _responses_client(usage={
        "input_tokens": 100, "output_tokens": 10, "total_tokens": 110,
        "input_tokens_details": {"cached_tokens": 20, "cache_write_tokens": 30},
        "output_tokens_details": {"reasoning_tokens": 4},
    })
    wrapper = OpenAIWrapper(config_list=[{
        "api_type": api_type, "model": "gpt-5.6-mini", "api_key": "sk-test-not-real", "http_client": client._client,
    }])
    wrapper.create(messages=_MESSAGES)
    span = _one(span_exporter, "chat")
    assert span.attributes["gen_ai.usage.input_tokens"] == 100
    assert span.attributes["gen_ai.usage.output_tokens"] == 10
    assert span.attributes["gen_ai.usage.cache_read.input_tokens"] == 20
    assert span.attributes["gen_ai.usage.cache_creation.input_tokens"] == 30
    assert span.attributes["gen_ai.usage.reasoning.output_tokens"] == 4


@needs_ag2
def test_init_leaves_ag2_unloaded_and_patches_it_once_when_the_app_imports_it() -> None:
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
    imported_by_init = [m for m in ("autogen", "ag2", "openai") if m in sys.modules]
    calls.clear()
    from autogen import ConversableAgent
    from autogen import ConversableAgent
    print(json.dumps({"imported_by_init": imported_by_init, "calls": sorted(calls), "patched": sorted(name for name in calls if name in _patched_integrations)}))
    struct.shutdown()
""")
    result = subprocess.run([sys.executable, "-c", script], capture_output=True, text=True, timeout=120)
    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout) == {"imported_by_init": [], "calls": ["ag2", "openai"], "patched": ["ag2", "openai"]}
