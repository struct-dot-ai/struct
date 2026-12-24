"""pydantic-ai instrumentation — conformance, ownership, content, lifecycle and
fault-isolation tests.

Struct turns on pydantic-ai's OWN OpenTelemetry instrumentation
(``Agent.instrument_all``) with Struct's tracer provider, so every span here is
pydantic-ai's, produced by real ``Agent.run`` / ``run_stream`` calls: with a
``FunctionModel``, and with pydantic-ai's ``OpenAIResponsesModel`` over a
transport-mocked ``AsyncOpenAI`` client while Struct's OpenAI patch is
installed (the one-chat-span check).
"""

from __future__ import annotations

import asyncio
import collections
import collections.abc
import functools
import gc
import json
import logging
import threading
import weakref
from typing import Any, AsyncIterator, Sequence

import httpx
import openai
import pytest
from opentelemetry import trace as otel_trace
from opentelemetry.sdk.trace import ReadableSpan, SpanProcessor
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExporter, SpanExportResult
from opentelemetry.trace import SpanKind, StatusCode
from pydantic_ai import Agent, RunContext
from pydantic_ai.messages import ModelMessage, ModelResponse, TextPart, ToolCallPart
from pydantic_ai.models.function import AgentInfo, DeltaToolCall, FunctionModel

import struct_sdk.openai as struct_openai
import struct_sdk.pydantic_ai as struct_pai
from struct_sdk.core import (
    ContentCaptureMode,
    StructSDK,
    _patched_integrations,
    is_genai_suppressed,
    reset_genai,
    suppress_genai_token,
)
from tests.asgi_disconnect import stream_until_disconnect

if int(openai.__version__.split(".", 1)[0]) >= 3:
    import httpx2 as openai_http
else:
    openai_http = httpx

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
# Fixtures
# ---------------------------------------------------------------------------


@pytest.fixture()
def span_exporter() -> _InMemorySpanExporter:
    return _InMemorySpanExporter()


@pytest.fixture(autouse=True)
def _restore() -> Any:
    Agent.instrument_all(False)
    yield
    struct_pai.unpatch()
    struct_openai.unpatch()
    _patched_integrations.clear()
    Agent.instrument_all(False)


def _make_sdk(exporter: _InMemorySpanExporter, mode: ContentCaptureMode, **kwargs: Any) -> StructSDK:
    struct_pai.unpatch()
    struct_openai.unpatch()
    _patched_integrations.clear()
    sdk = StructSDK()
    sdk.init(
        ingest_key="pk-test-key",
        service_name="test-agent",
        endpoint="http://localhost:4318",
        content_capture=mode,
        auto_instrument=False,
        **kwargs,
    )
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(exporter))  # type: ignore[union-attr]
    return sdk


@pytest.fixture()
def make_sdk(span_exporter: _InMemorySpanExporter) -> Any:
    return lambda mode=ContentCaptureMode.NONE, **kw: _make_sdk(span_exporter, mode, **kw)


# ---------------------------------------------------------------------------
# Agents under test
# ---------------------------------------------------------------------------


def _weather_model() -> FunctionModel:
    def respond(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
        if len(messages) == 1:
            return ModelResponse(parts=[ToolCallPart("get_weather", {"city": "Paris"}, tool_call_id="call_w1")])
        return ModelResponse(parts=[TextPart("Rainy in Paris.")])

    async def stream(messages: list[ModelMessage], info: AgentInfo) -> AsyncIterator[Any]:
        if len(messages) == 1:
            yield {0: DeltaToolCall(name="get_weather", json_args='{"city": "Paris"}', tool_call_id="call_w1")}
            return
        for chunk in ("Rainy ", "in ", "Paris."):
            yield chunk

    return FunctionModel(respond, stream_function=stream)


def _weather_agent(model: Any = None, **kwargs: Any) -> Agent:
    agent = Agent(model or _weather_model(), name="assistant", instructions="Be brief.", **kwargs)

    @agent.tool_plain
    def get_weather(city: str) -> str:
        """Return the weather for a city."""
        return f"rainy in {city}"

    return agent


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
            "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": 110,
        },
        "parallel_tool_calls": True,
        "tool_choice": "auto",
        "tools": [],
        "incomplete_details": None,
        "instructions": None,
        "metadata": {},
        "temperature": 1.0,
        "top_p": 1.0,
    }


class _ResponsesAPI:
    def __init__(self) -> None:
        self.requests: list[dict[str, Any]] = []

    async def handler(self, request: Any) -> Any:
        self.requests.append(json.loads(request.content))
        if len(self.requests) == 1:
            output = [
                {
                    "type": "function_call",
                    "id": "fc_1",
                    "call_id": "call_w1",
                    "name": "get_weather",
                    "arguments": '{"city": "Paris"}',
                    "status": "completed",
                }
            ]
        else:
            output = [
                {
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "Rainy in Paris.", "annotations": []}],
                }
            ]
        return openai_http.Response(200, json=_response(output, f"resp_{len(self.requests)}"))

    def model(self) -> Any:
        from pydantic_ai.models.openai import OpenAIResponsesModel
        from pydantic_ai.providers.openai import OpenAIProvider

        client = openai.AsyncOpenAI(
            api_key="sk-test-not-real",
            http_client=openai_http.AsyncClient(transport=openai_http.MockTransport(self.handler)),
            max_retries=0,
        )
        return OpenAIResponsesModel("gpt-5.5", provider=OpenAIProvider(openai_client=client))


class _StreamingResponsesAPI:
    """The Responses API over a mock transport: streamed answers for pydantic-ai,
    plain ones for the caller's own calls. Records, per request, whether
    ``struct.suppress_genai`` was set while the provider call ran."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, bool]] = []
        self.client = openai.AsyncOpenAI(
            api_key="sk-test-not-real",
            http_client=openai_http.AsyncClient(transport=openai_http.MockTransport(self.handler)),
            max_retries=0,
        )

    async def handler(self, request: Any) -> Any:
        body = json.loads(request.content)
        streamed = bool(body.get("stream"))
        self.calls.append(("pydantic-ai" if streamed else "caller", is_genai_suppressed()))
        if not streamed:
            output = [
                {
                    "type": "message",
                    "id": "msg_c",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "ok", "annotations": []}],
                }
            ]
            return openai_http.Response(200, json=_response(output, "resp_caller"))
        return openai_http.Response(200, headers={"content-type": "text/event-stream"}, content=self._sse("Rainy in Paris now"))

    @staticmethod
    def _sse(text: str) -> bytes:
        started = _response([], "resp_s")
        started["status"] = "in_progress"
        item = {"type": "message", "id": "msg_s", "status": "in_progress", "role": "assistant", "content": []}
        done = _response(
            [{**item, "status": "completed", "content": [{"type": "output_text", "text": text, "annotations": []}]}],
            "resp_s",
        )
        events: list[dict[str, Any]] = [
            {"type": "response.created", "response": started},
            {"type": "response.output_item.added", "output_index": 0, "item": item},
            {
                "type": "response.content_part.added",
                "item_id": "msg_s",
                "output_index": 0,
                "content_index": 0,
                "part": {"type": "output_text", "text": "", "annotations": []},
            },
        ]
        for word in text.split(" "):
            events.append(
                {
                    "type": "response.output_text.delta",
                    "item_id": "msg_s",
                    "output_index": 0,
                    "content_index": 0,
                    "delta": word + " ",
                    "logprobs": [],
                }
            )
        events.append({"type": "response.completed", "response": done})
        return b"".join(
            f"event: {e['type']}\ndata: {json.dumps({**e, 'sequence_number': i})}\n\n".encode()
            for i, e in enumerate(events)
        )

    def model(self) -> Any:
        from pydantic_ai.models.openai import OpenAIResponsesModel
        from pydantic_ai.providers.openai import OpenAIProvider

        return OpenAIResponsesModel("gpt-5.5", provider=OpenAIProvider(openai_client=self.client))


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def _named(exporter: _InMemorySpanExporter, prefix: str) -> list[ReadableSpan]:
    return [s for s in exporter.get_finished_spans() if s.name.startswith(prefix)]


def _one(exporter: _InMemorySpanExporter, name: str) -> ReadableSpan:
    spans = [s for s in exporter.get_finished_spans() if s.name == name]
    assert len(spans) == 1, [s.name for s in exporter.get_finished_spans()]
    return spans[0]


def _loud_records(caplog: pytest.LogCaptureFixture) -> list[str]:
    return [
        f"{r.name}: {r.getMessage()}"
        for r in caplog.records
        if r.levelno >= logging.WARNING
        or (r.name == "opentelemetry.context" and "detach" in r.getMessage().lower())
    ]


class _SpanLedger(SpanProcessor):
    """Every span started on the provider, and how often each ended."""

    def __init__(self) -> None:
        self.started: list[int] = []
        self.ended: collections.Counter[int] = collections.Counter()
        self._lock = threading.Lock()
        self._settled = threading.Event()

    def on_start(self, span: Any, parent_context: Any = None) -> None:
        with self._lock:
            self.started.append(span.context.span_id)
            self._settled.clear()

    def on_end(self, span: ReadableSpan) -> None:
        with self._lock:
            self.ended[span.context.span_id] += 1
            if set(self.started) <= set(self.ended):
                self._settled.set()

    async def assert_each_started_span_ended_once(self) -> None:
        """Wait (on an event, not a sleep) until every started span ended, then
        check each ended exactly once."""
        assert await asyncio.to_thread(self._settled.wait, 5), (self.started, dict(self.ended))
        assert self.started, "no spans started"
        assert sorted(self.ended) == sorted(self.started)
        assert set(self.ended.values()) == {1}


@pytest.fixture()
def ledger() -> _SpanLedger:
    return _SpanLedger()


# ---------------------------------------------------------------------------
# Semconv conformance
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_run_emits_pydantic_ai_genai_spans_on_structs_provider(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    sdk = make_sdk()
    host = sdk.get_tracer("host")
    with host.start_as_current_span("POST /chat") as request:
        result = await _weather_agent().run("Weather in Paris?")

    assert result.output == "Rainy in Paris."
    agent = _one(span_exporter, "invoke_agent assistant")
    tool = _one(span_exporter, "execute_tool get_weather")
    chats = _named(span_exporter, "chat ")
    assert len(chats) == 2
    for span in (agent, tool, *chats):
        assert span.instrumentation_scope.name == "pydantic-ai"
    assert agent.kind == tool.kind == SpanKind.INTERNAL
    assert {c.kind for c in chats} == {SpanKind.CLIENT}
    assert agent.attributes["gen_ai.operation.name"] == "invoke_agent"
    assert agent.attributes["gen_ai.agent.name"] == "assistant"
    assert tool.attributes["gen_ai.operation.name"] == "execute_tool"
    assert tool.attributes["gen_ai.tool.name"] == "get_weather"
    assert tool.attributes["gen_ai.tool.call.id"] == "call_w1"
    assert all(c.attributes["gen_ai.operation.name"] == "chat" for c in chats)
    assert agent.parent is not None and agent.parent.span_id == request.get_span_context().span_id
    assert {c.parent.span_id for c in chats if c.parent} == {agent.context.span_id}
    assert all(s.status.status_code != StatusCode.ERROR for s in span_exporter.get_finished_spans())


@pytest.mark.asyncio
async def test_one_chat_span_per_model_call_with_the_openai_patch_installed(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    assert getattr(openai, "__struct_patched", False)
    api = _ResponsesAPI()

    result = await _weather_agent(api.model()).run("Weather in Paris?")

    assert result.output == "Rainy in Paris."
    assert len(api.requests) == 2
    chats = _named(span_exporter, "chat")
    assert [c.instrumentation_scope.name for c in chats] == ["pydantic-ai", "pydantic-ai"]
    for chat in chats:
        assert chat.attributes["gen_ai.provider.name"] == "openai"
        assert chat.attributes["gen_ai.usage.input_tokens"] == 100
    assert not is_genai_suppressed()


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("base_url", "provider"),
    [
        ("https://struct-test.openai.azure.com/openai/v1/", "azure.ai.openai"),
        ("https://api.openai.com/v1/", "openai"),
        ("https://gateway.example.com/v1/", "openai"),
    ],
)
async def test_a_platform_client_names_its_platform_on_pydantic_ai_chat_spans(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, base_url: str, provider: str
) -> None:
    from pydantic_ai.models.openai import OpenAIResponsesModel
    from pydantic_ai.providers.openai import OpenAIProvider

    make_sdk()
    api = _ResponsesAPI()
    client = openai.AsyncOpenAI(
        api_key="sk-test-not-real", base_url=base_url, max_retries=0,
        http_client=openai_http.AsyncClient(transport=openai_http.MockTransport(api.handler)),
    )
    model = OpenAIResponsesModel("gpt-5.5", provider=OpenAIProvider(openai_client=client))

    await _weather_agent(model).run("Weather in Paris?")

    chats = _named(span_exporter, "chat")
    assert len(chats) == 2
    for chat in chats:
        assert chat.attributes["gen_ai.provider.name"] == provider


def test_pydantic_ais_bedrock_system_is_named_aws_bedrock(make_sdk: Any) -> None:
    import pydantic_ai._instrumentation as instrumentation

    make_sdk()
    attributes = instrumentation.provider_attributes("bedrock", None)
    assert attributes["gen_ai.provider.name"] == "aws.bedrock"
    assert instrumentation.provider_attributes("groq", None)["gen_ai.provider.name"] == "groq"


def test_a_custom_providers_name_is_named_by_its_host(make_sdk: Any) -> None:
    """pydantic-ai takes the provider name from the provider object, so an Azure
    endpoint reached through a custom provider (Struct's own investigation
    harness names one ``azure_openai``) reported that bare value — a conflicting
    spelling of the registry's ``azure.ai.openai`` for the same platform."""
    import pydantic_ai._instrumentation as instrumentation

    make_sdk()
    azure = instrumentation.provider_attributes(
        "azure_openai", "https://struct-test.openai.azure.com/openai/v1/"
    )
    assert azure["gen_ai.provider.name"] == "azure.ai.openai"
    assert azure["gen_ai.system"] == "azure.ai.openai"
    assert azure["server.address"] == "struct-test.openai.azure.com"
    # pydantic-ai's own name for the same platform, and a platform with no
    # registry value, by its documented gateway host.
    assert instrumentation.provider_attributes(
        "azure", "https://struct-test.openai.azure.com/openai/v1/"
    )["gen_ai.provider.name"] == "azure.ai.openai"
    assert instrumentation.provider_attributes(
        "vercel", "https://ai-gateway.vercel.sh/v1/"
    )["gen_ai.provider.name"] == "vercel"
    # An unknown provider on an unknown host keeps the framework's own value.
    assert instrumentation.provider_attributes(
        "mystery", "https://gateway.example.com/v1/"
    )["gen_ai.provider.name"] == "mystery"


def test_a_wrapper_models_joined_name_is_not_reported_as_a_provider(make_sdk: Any) -> None:
    """A fallback route's ``system`` is every wrapped model's name joined with
    commas. pydantic-ai replaces it once a model answers, so it only reaches an
    exporter on a request that never finished — and it must not arrive there as
    a provider value of its own."""
    import pydantic_ai._instrumentation as instrumentation

    make_sdk()
    attributes = instrumentation.provider_attributes(
        "fallback:azure_openai,databricks,vercel",
        "https://struct-test.openai.azure.com/openai/v1/",
    )
    assert "gen_ai.provider.name" not in attributes
    assert "gen_ai.system" not in attributes
    # The first endpoint's host is still recorded; it is not a provider claim.
    assert attributes["server.address"] == "struct-test.openai.azure.com"


@pytest.mark.asyncio
async def test_a_route_whose_models_all_fail_reports_no_composite_provider(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    """The real shape in production: the chat span of a request no model answered
    keeps the route's own joined name. It stays unresolved — never a provider.

    Fault isolation is asserted too, not just the missing attribute: the caller
    must get pydantic-ai's own FallbackExceptionGroup carrying both models'
    errors, so an instrumentation failure cannot pass this test by raising
    something else."""
    from pydantic_ai.exceptions import FallbackExceptionGroup, ModelHTTPError
    from pydantic_ai.models.fallback import FallbackModel

    make_sdk()

    def down(messages: Any, info: Any) -> Any:
        raise ModelHTTPError(status_code=503, model_name="down")

    route = FallbackModel(
        FunctionModel(down, model_name="primary"), FunctionModel(down, model_name="rail")
    )
    with pytest.raises(FallbackExceptionGroup) as failure:
        await _weather_agent(route).run("Weather in Paris?")
    assert len(failure.value.exceptions) == 2
    assert all(
        isinstance(e, ModelHTTPError) and e.status_code == 503
        for e in failure.value.exceptions
    )

    chats = _named(span_exporter, "chat")
    assert len(chats) == 1
    assert "gen_ai.provider.name" not in (chats[0].attributes or {})
    assert "gen_ai.system" not in (chats[0].attributes or {})


@pytest.mark.asyncio
async def test_a_fallback_route_names_the_answering_models_platform(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    from pydantic_ai.models.fallback import FallbackModel
    from pydantic_ai.models.openai import OpenAIResponsesModel
    from pydantic_ai.providers.openai import OpenAIProvider

    make_sdk()
    api = _ResponsesAPI()

    def down(messages: Any, info: Any) -> Any:
        from pydantic_ai.exceptions import ModelHTTPError

        raise ModelHTTPError(status_code=503, model_name="primary")

    client = openai.AsyncOpenAI(
        api_key="sk-test-not-real", base_url="https://struct-test.openai.azure.com/openai/v1/", max_retries=0,
        http_client=openai_http.AsyncClient(transport=openai_http.MockTransport(api.handler)),
    )
    route = FallbackModel(
        FunctionModel(down, model_name="primary"),
        OpenAIResponsesModel("gpt-5.5", provider=OpenAIProvider(openai_client=client)),
    )

    await _weather_agent(route).run("Weather in Paris?")

    for chat in _named(span_exporter, "chat"):
        assert chat.attributes["gen_ai.provider.name"] == "azure.ai.openai"


@pytest.mark.asyncio
async def test_streamed_run_ends_its_spans_and_clears_suppression(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    async with _weather_agent().run_stream("Weather in Paris?") as result:
        text = [chunk async for chunk in result.stream_text(delta=True)]

    assert "".join(text) == "Rainy in Paris."
    assert _one(span_exporter, "invoke_agent assistant")
    assert _one(span_exporter, "execute_tool get_weather")
    assert len(_named(span_exporter, "chat ")) == 2
    assert not is_genai_suppressed()


@pytest.mark.asyncio
async def test_the_callers_own_model_call_inside_a_stream_keeps_its_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    api = _StreamingResponsesAPI()
    agent = Agent(api.model(), name="talker")

    async with agent.run_stream("Weather in Paris?") as result:
        async for _ in result.stream_text(delta=True):
            # pydantic-ai keeps its chat span current here, between chunks.
            await api.client.responses.create(model="gpt-5.5", input="Summarize so far")
            break

    # pydantic-ai's own provider call is suppressed; the caller's is not.
    assert api.calls == [("pydantic-ai", True), ("caller", False)]
    chats = _named(span_exporter, "chat")
    assert sorted(c.instrumentation_scope.name for c in chats) == ["pydantic-ai", "struct-sdk-openai"]
    assert not is_genai_suppressed()


@pytest.mark.asyncio
async def test_suppression_an_enclosing_owner_set_survives_the_run(make_sdk: Any) -> None:
    make_sdk()
    api = _ResponsesAPI()
    outer = suppress_genai_token()  # e.g. an enclosing framework owns this call
    try:
        await _weather_agent(api.model()).run("Weather in Paris?")
        assert is_genai_suppressed()
    finally:
        reset_genai(outer)
    assert not is_genai_suppressed()


# ---------------------------------------------------------------------------
# Sessions
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_struct_agent_session_wins_on_every_pydantic_ai_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    sdk = make_sdk()
    async with sdk.agent(name="support", session_id="sess-3"):
        await _weather_agent().run("Weather in Paris?")

    pai = [s for s in span_exporter.get_finished_spans() if s.instrumentation_scope.name == "pydantic-ai"]
    assert len(pai) == 4
    assert {s.attributes["gen_ai.conversation.id"] for s in pai} == {"sess-3"}
    manual = _one(span_exporter, "invoke_agent support")
    inner = _one(span_exporter, "invoke_agent assistant")
    assert inner.parent is not None and inner.parent.span_id == manual.context.span_id


@pytest.mark.asyncio
async def test_pydantic_ai_conversation_id_is_kept_without_a_struct_session(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    first = await _weather_agent().run("Weather in Paris?", conversation_id="conv-1")
    await _weather_agent().run("And tomorrow?", message_history=first.all_messages())

    pai = [s for s in span_exporter.get_finished_spans() if s.instrumentation_scope.name == "pydantic-ai"]
    assert {s.attributes["gen_ai.conversation.id"] for s in pai} == {"conv-1"}


# ---------------------------------------------------------------------------
# Content capture — every mode explicitly
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", ALL_MODES)
async def test_content_reaches_spans_only_in_span_content_modes(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, mode: ContentCaptureMode
) -> None:
    make_sdk(mode)
    await _weather_agent().run("Weather in Paris?")

    chat = sorted(_named(span_exporter, "chat "), key=lambda s: s.start_time or 0)[0]
    tool = _one(span_exporter, "execute_tool get_weather")
    span_content = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    captured = mode is not ContentCaptureMode.NONE

    if span_content:
        inputs = json.loads(chat.attributes["gen_ai.input.messages"])
        assert any("content" in part for message in inputs for part in message["parts"])
        assert "gen_ai.system_instructions" in chat.attributes
        # pydantic-ai's tool definitions (app-authored names, descriptions and
        # schemas) stay on the span as written; Struct does not rewrite them.
        definitions = json.loads(chat.attributes["gen_ai.tool.definitions"])
        assert definitions[0]["description"] == "Return the weather for a city."
    else:
        # event_only: the chat span's content keys go to the call's
        # operation.details event. none: they go nowhere.
        for key in _MESSAGE_KEYS:
            assert key not in chat.attributes
    # Tool arguments and results stay on execute_tool spans in every content mode.
    assert ("gen_ai.tool.call.arguments" in tool.attributes) is captured
    assert ("gen_ai.tool.call.result" in tool.attributes) is captured
    # Usage never depends on the mode.
    assert "gen_ai.usage.input_tokens" in chat.attributes


# What pydantic-ai writes about a run's messages and tools, even with its content
# capture off: message roles and part types, the tool schemas, the run's history.
_MESSAGE_KEYS = (
    "gen_ai.input.messages",
    "gen_ai.output.messages",
    "gen_ai.system_instructions",
    "gen_ai.tool.definitions",
    "pydantic_ai.all_messages",
    "final_result",
)


def _without_message_keys(exporter: _InMemorySpanExporter) -> None:
    pai = [s for s in exporter.get_finished_spans() if s.instrumentation_scope.name == "pydantic-ai"]
    assert {s.name.split(" ", 1)[0] for s in pai} >= {"invoke_agent", "chat", "execute_tool"}
    for span in pai:
        present = [key for key in _MESSAGE_KEYS if key in span.attributes]
        assert not present, (span.name, present)


@pytest.mark.asyncio
@pytest.mark.parametrize("streamed", [False, True])
async def test_none_mode_keeps_messages_and_tool_definitions_off_every_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, streamed: bool
) -> None:
    make_sdk(ContentCaptureMode.NONE)
    agent = _weather_agent()
    if streamed:
        async with agent.run_stream("Weather in Paris?") as result:
            assert await result.get_output() == "Rainy in Paris."
    else:
        assert (await agent.run("Weather in Paris?")).output == "Rainy in Paris."

    _without_message_keys(span_exporter)


@pytest.mark.asyncio
async def test_none_mode_chat_spans_keep_models_usage_finish_reasons_and_ids(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.NONE)
    agent = _weather_agent(_ResponsesAPI().model())
    assert (await agent.run("Weather in Paris?")).output == "Rainy in Paris."

    _without_message_keys(span_exporter)
    # What the call was, what it cost and how it ended stays.
    chats = sorted(_named(span_exporter, "chat "), key=lambda s: s.start_time or 0)
    assert len(chats) == 2
    for chat, response_id in zip(chats, ("resp_1", "resp_2")):
        assert chat.attributes["gen_ai.operation.name"] == "chat"
        assert chat.attributes["gen_ai.request.model"] == "gpt-5.5"
        assert chat.attributes["gen_ai.response.model"] == "gpt-5.5-2026-08-01"
        assert chat.attributes["gen_ai.response.id"] == response_id
        assert chat.attributes["gen_ai.response.finish_reasons"]
        assert chat.attributes["gen_ai.usage.input_tokens"] == 100
        assert chat.attributes["gen_ai.usage.output_tokens"] == 10
    assert _one(span_exporter, "execute_tool get_weather").attributes["gen_ai.tool.call.id"] == "call_w1"


@pytest.mark.asyncio
async def test_none_mode_chat_spans_stay_small_with_large_tool_schemas(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    """Tool schemas, not message text, made pydantic-ai's chat spans about 120 KB
    each in ``none``: every tool's name, description and JSON schema on every call."""
    make_sdk(ContentCaptureMode.NONE)
    agent = _weather_agent()
    for i in range(40):
        agent.tool_plain(name=f"lookup_{i}", description="Look something up. " + "d" * 5_000)(lambda query: query)

    await agent.run("Weather in Paris?")

    chats = _named(span_exporter, "chat ")
    assert len(chats) == 2
    for chat in chats:
        size = sum(len(str(key)) + len(str(value)) for key, value in chat.attributes.items())
        assert size < 4_096, (chat.name, size)


@pytest.mark.asyncio
async def test_long_content_is_cut_to_structs_limits(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk(ContentCaptureMode.SPAN_ONLY)
    await _weather_agent().run("Weather in Paris? " + "x" * 200_000)

    chat = sorted(_named(span_exporter, "chat "), key=lambda s: s.start_time or 0)[0]
    agent = _one(span_exporter, "invoke_agent assistant")
    for value in (chat.attributes["gen_ai.input.messages"], agent.attributes["pydantic_ai.all_messages"]):
        assert len(value) <= 128 * 1024
        messages = json.loads(value)  # still valid JSON
        texts = [part["content"] for m in messages for part in m["parts"] if part.get("type") == "text"]
        assert texts and all(len(t) < 17_000 for t in texts)


@pytest.mark.asyncio
async def test_a_long_multipart_history_stays_valid_json_within_the_cap(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    from pydantic_ai.messages import ModelRequest, UserPromptPart

    make_sdk(ContentCaptureMode.SPAN_ONLY)
    history: list[ModelMessage] = []
    for i in range(10):
        history.append(ModelRequest(parts=[UserPromptPart(f"q{i} " + "y" * 16_000) for _ in range(3)]))
        history.append(ModelResponse(parts=[TextPart(f"a{i} " + "z" * 16_000) for _ in range(3)]))

    await _weather_agent().run("Weather in Paris?", message_history=history)

    chat = sorted(_named(span_exporter, "chat "), key=lambda s: s.start_time or 0)[0]
    agent = _one(span_exporter, "invoke_agent assistant")
    for value in (chat.attributes["gen_ai.input.messages"], agent.attributes["pydantic_ai.all_messages"]):
        assert len(value) <= 128 * 1024
        messages = json.loads(value)  # whole messages only: still valid JSON
        assert messages and all(isinstance(m, dict) and "parts" in m for m in messages)


# ---------------------------------------------------------------------------
# Ownership and activation
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("mode", ALL_MODES)
def test_structs_settings_follow_the_span_content_policy_and_send_no_metrics(
    span_exporter: _InMemorySpanExporter, mode: ContentCaptureMode
) -> None:
    from opentelemetry.metrics import NoOpMeter

    _make_sdk(span_exporter, mode)
    settings = Agent._instrument_default

    # Any content mode turns pydantic-ai's content on; Struct's tracer then routes
    # it to spans and/or the operation.details event.
    assert settings.include_content is (mode is not ContentCaptureMode.NONE)
    assert settings.include_binary_content is False
    assert settings.include_model_request_parameters is False
    assert settings.version == 6
    assert isinstance(settings.meter, NoOpMeter)  # pydantic-ai's histograms go nowhere
    assert isinstance(settings.tracer, struct_pai._GuardedTracer)


def test_a_pydantic_ai_without_message_format_6_keeps_its_default_format(
    span_exporter: _InMemorySpanExporter,
) -> None:
    from pydantic_ai.models.instrumented import InstrumentationSettings

    class OlderSettings(InstrumentationSettings):  # rejects version 6, as releases before it do
        def __init__(self, **kwargs: Any) -> None:
            if kwargs.get("version") == 6:
                raise ValueError("Instrumentation version must be one of 2, 3, 4, or 5.")
            super().__init__(**kwargs)

    sdk = _make_sdk(span_exporter, ContentCaptureMode.NONE)
    settings = struct_pai._settings(OlderSettings, sdk)

    assert isinstance(settings, OlderSettings)
    assert settings.version == 5  # pydantic-ai's default
    assert settings.include_binary_content is False


def test_a_host_that_already_instrumented_pydantic_ai_keeps_its_settings(
    span_exporter: _InMemorySpanExporter,
) -> None:
    from pydantic_ai.models.instrumented import InstrumentationSettings

    theirs = InstrumentationSettings()
    Agent.instrument_all(theirs)
    _make_sdk(span_exporter, ContentCaptureMode.NONE)
    assert Agent._instrument_default is theirs


@pytest.mark.asyncio
async def test_an_agent_opted_out_keeps_the_provider_patchs_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    api = _ResponsesAPI()
    agent = _weather_agent(api.model())
    agent.instrument = False  # per-agent opt-out

    await agent.run("Weather in Paris?")

    chats = _named(span_exporter, "chat")
    assert [c.instrumentation_scope.name for c in chats] == ["struct-sdk-openai"] * 2
    assert not [s for s in span_exporter.get_finished_spans() if s.instrumentation_scope.name == "pydantic-ai"]


def test_instrumentation_options_turn_the_integration_off(
    span_exporter: _InMemorySpanExporter,
) -> None:
    from pydantic_ai.models.instrumented import InstrumentedModel

    _make_sdk(span_exporter, ContentCaptureMode.NONE, instrumentation_options={"pydantic_ai": {"enabled": False}})
    assert Agent._instrument_default is False
    assert not getattr(InstrumentedModel.request, "__struct_wrapped__", False)
    assert "pydantic_ai" not in _patched_integrations
    # Other GenAI integrations are unaffected.
    assert "openai" in _patched_integrations


def test_unpatch_restores_pydantic_ai(make_sdk: Any) -> None:
    from pydantic_ai.models.instrumented import InstrumentedModel

    make_sdk()
    assert Agent._instrument_default is not False
    assert getattr(InstrumentedModel.request, "__struct_wrapped__", False)
    struct_pai.unpatch()
    assert Agent._instrument_default is False
    assert not getattr(InstrumentedModel.request, "__struct_wrapped__", False)


@pytest.mark.asyncio
async def test_a_directly_instrumented_model_also_suppresses_the_provider_patch(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    from pydantic_ai.models.instrumented import InstrumentationSettings, InstrumentedModel

    sdk = make_sdk()
    Agent.instrument_all(False)  # the app wraps its own model instead
    api = _ResponsesAPI()
    model = InstrumentedModel(api.model(), InstrumentationSettings(tracer_provider=sdk._tracer_provider))

    await _weather_agent(model).run("Weather in Paris?")

    assert [c.instrumentation_scope.name for c in _named(span_exporter, "chat")] == ["pydantic-ai"] * 2


# ---------------------------------------------------------------------------
# Context / asyncio lifecycle
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_cancel_during_a_model_request_ends_spans_and_clears_suppression(
    make_sdk: Any, ledger: _SpanLedger, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk()
    sdk._tracer_provider.add_span_processor(ledger)
    entered = asyncio.Event()

    async def hang(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
        entered.set()
        await asyncio.Event().wait()
        raise AssertionError("unreachable")

    task = asyncio.create_task(Agent(FunctionModel(hang), name="stuck").run("hi"))
    await entered.wait()
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task

    await ledger.assert_each_started_span_ended_once()
    assert len(ledger.started) == 2  # invoke_agent stuck, chat
    assert [r for r in _loud_records(caplog) if not r.startswith("pydantic_ai")] == []
    assert not is_genai_suppressed()


@pytest.mark.asyncio
async def test_a_stream_abandoned_early_ends_every_span_once(
    make_sdk: Any, ledger: _SpanLedger, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk()
    sdk._tracer_provider.add_span_processor(ledger)

    async def chunks(messages: list[ModelMessage], info: AgentInfo) -> AsyncIterator[str]:
        for i in range(1000):
            yield f"chunk{i} "

    agent = Agent(FunctionModel(stream_function=chunks), name="talker")
    async with agent.run_stream("hi") as result:
        async for _ in result.stream_text(delta=True):
            break

    await ledger.assert_each_started_span_ended_once()
    assert not is_genai_suppressed()
    assert [r for r in _loud_records(caplog) if "detach" in r] == []


@pytest.mark.asyncio
async def test_a_stream_closed_from_another_task_ends_its_span_without_detach_errors(
    make_sdk: Any, ledger: _SpanLedger, caplog: pytest.LogCaptureFixture
) -> None:
    from pydantic_ai.messages import ModelRequest
    from pydantic_ai.models import ModelRequestParameters
    from pydantic_ai.models.instrumented import InstrumentedModel

    caplog.set_level(logging.DEBUG)
    sdk = make_sdk()
    sdk._tracer_provider.add_span_processor(ledger)

    async def chunks(messages: list[ModelMessage], info: AgentInfo) -> AsyncIterator[str]:
        for i in range(100):
            yield f"chunk{i} "

    # Struct's settings (the default it installed) on a directly wrapped model.
    model = InstrumentedModel(FunctionModel(stream_function=chunks), Agent._instrument_default)

    async def events() -> AsyncIterator[Any]:
        async with model.request_stream([ModelRequest.user_text_prompt("hi")], None, ModelRequestParameters()) as stream:
            async for event in stream:
                yield event

    stream = events()
    await asyncio.create_task(stream.__anext__())  # opened on another task
    await stream.aclose()  # finalized here

    await ledger.assert_each_started_span_ended_once()
    assert [r for r in _loud_records(caplog) if "detach" in r.lower()] == []
    assert not is_genai_suppressed()


@pytest.mark.asyncio
async def test_sse_endpoint_disconnect_mid_stream(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, ledger: _SpanLedger, caplog: pytest.LogCaptureFixture
) -> None:
    from fastapi import FastAPI
    from fastapi.responses import StreamingResponse

    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    sdk._tracer_provider.add_span_processor(ledger)
    app = FastAPI()
    finished = False

    async def chunks(messages: list[ModelMessage], info: AgentInfo) -> AsyncIterator[str]:
        for i in range(10_000):
            await asyncio.sleep(0)
            yield f"chunk{i} "

    agent = Agent(FunctionModel(stream_function=chunks), name="talker")

    @app.get("/chat")
    async def chat() -> StreamingResponse:
        async def events() -> AsyncIterator[str]:
            nonlocal finished
            async with sdk.agent(name="support", session_id="sse-1"):
                async with agent.run_stream("hi") as result:
                    async for text in result.stream_text(delta=True):
                        yield f"data: {text}\n\n"
            finished = True

        return StreamingResponse(events(), media_type="text/event-stream")

    sent = await stream_until_disconnect(app, "/chat", chunks_before_disconnect=3)

    # The client left while pydantic-ai was still streaming.
    assert 3 <= sent < 100
    assert not finished
    await ledger.assert_each_started_span_ended_once()
    assert {"invoke_agent support", "invoke_agent talker"} <= {s.name for s in span_exporter.get_finished_spans()}
    assert [r for r in _loud_records(caplog) if "detach" in r or r.startswith("struct_sdk")] == []
    assert not is_genai_suppressed()


# ---------------------------------------------------------------------------
# Fault isolation
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_a_failing_suppression_never_breaks_the_run(
    make_sdk: Any, caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch
) -> None:
    caplog.set_level(logging.DEBUG)
    make_sdk()

    def broken() -> Any:
        raise RuntimeError("context unavailable")

    monkeypatch.setattr("struct_sdk.core.suppress_genai_token", broken)
    result = await _weather_agent().run("Weather in Paris?")
    assert result.output == "Rainy in Paris."
    assert [r for r in _loud_records(caplog) if r.startswith("struct_sdk")] == []


@pytest.mark.asyncio
async def test_hostile_span_attributes_never_break_the_run(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.NONE)
    tracer = sdk._tracer_provider.get_tracer("pydantic-ai")  # type: ignore[union-attr]
    with tracer.start_as_current_span("chat x", attributes={"gen_ai.tool.definitions": "not json"}):
        pass
    with tracer.start_as_current_span("chat y", attributes={"gen_ai.tool.definitions": '[{"name": 1}, 7]'}):
        pass

    assert [r for r in _loud_records(caplog) if r.startswith("struct_sdk")] == []
    assert len(span_exporter.get_finished_spans()) == 2


@pytest.mark.asyncio
async def test_model_errors_reach_the_caller_unchanged(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    class QuotaExceeded(Exception):
        pass

    error = QuotaExceeded("over quota")

    def fail(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
        raise error

    make_sdk()
    with pytest.raises(QuotaExceeded) as raised:
        await Agent(FunctionModel(fail), name="failing").run("hi")

    assert raised.value is error
    agent = _one(span_exporter, "invoke_agent failing")
    assert agent.status.status_code == StatusCode.ERROR
    assert not is_genai_suppressed()
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


@pytest.mark.asyncio
async def test_a_failing_pydantic_ai_telemetry_conversion_never_fails_the_run(
    span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch
) -> None:
    from pydantic_ai.models.instrumented import InstrumentationSettings

    caplog.set_level(logging.DEBUG)

    def broken(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("telemetry bug")

    for name in ("handle_messages", "messages_to_otel_messages", "system_instructions_attributes"):
        monkeypatch.setattr(InstrumentationSettings, name, broken)
    _make_sdk(span_exporter, ContentCaptureMode.SPAN_ONLY)  # Struct's settings, over the broken methods

    result = await _weather_agent().run("Weather in Paris?")

    assert result.output == "Rainy in Paris."
    assert len(_named(span_exporter, "chat ")) == 2
    assert [r for r in _loud_records(caplog) if r.startswith("struct_sdk")] == []


@pytest.mark.asyncio
async def test_span_operations_that_raise_never_fail_the_run(
    make_sdk: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    from opentelemetry.sdk.trace import Span as SdkSpan

    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)

    def broken(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("span bug")

    for name in ("set_attribute", "set_attributes", "add_event", "set_status", "update_name", "record_exception", "end"):
        monkeypatch.setattr(SdkSpan, name, broken)

    result = await _weather_agent().run("Weather in Paris?")
    assert result.output == "Rainy in Paris."

    error = RuntimeError("model down")

    def fail(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
        raise error

    with pytest.raises(RuntimeError) as raised:
        await Agent(FunctionModel(fail), name="failing").run("hi")
    assert raised.value is error


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", ALL_MODES)
@pytest.mark.parametrize("formatting_error", [TypeError, SystemExit])
async def test_a_model_exception_whose_str_raises_reaches_the_caller_unchanged(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    mode: ContentCaptureMode,
    formatting_error: type[BaseException],
) -> None:
    class Unprintable(Exception):
        def __str__(self) -> str:
            raise formatting_error("cannot print")

    error = Unprintable()

    def fail(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
        raise error

    make_sdk(mode)
    with pytest.raises(Unprintable) as raised:
        await Agent(FunctionModel(fail), name="failing").run("hi")

    assert raised.value is error
    assert _one(span_exporter, "invoke_agent failing").status.status_code == StatusCode.ERROR


class _FailingHandler(logging.Handler):
    def emit(self, record: logging.LogRecord) -> None:
        raise RuntimeError("log handler down")


@pytest.fixture()
def failing_debug_log() -> Any:
    """Installs, once called (after init), a host log handler that raises on
    Struct's loggers at DEBUG."""
    root = logging.getLogger("struct_sdk")
    handler, level = _FailingHandler(), root.level

    def install() -> None:
        root.addHandler(handler)
        root.setLevel(logging.DEBUG)

    yield install
    root.removeHandler(handler)
    root.setLevel(level)


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", ALL_MODES)
@pytest.mark.parametrize("formatting_error", [TypeError, SystemExit])
async def test_run_metadata_whose_repr_raises_never_fails_the_run(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    mode: ContentCaptureMode,
    formatting_error: type[BaseException],
    failing_debug_log: Any,
) -> None:
    class Unprintable(Exception):
        def __str__(self) -> str:
            raise formatting_error("cannot print")

    class BadRepr:
        def __repr__(self) -> str:
            raise Unprintable()

    make_sdk(mode)
    failing_debug_log()
    result = await _weather_agent().run("Weather in Paris?", metadata={"x": BadRepr()})

    assert result.output == "Rainy in Paris."
    run = _one(span_exporter, "invoke_agent assistant")
    # Dropped, or a placeholder where Struct's settings contain the serializer.
    assert "unserializable" in (run.attributes or {}).get("metadata", "unserializable")


def test_capping_a_huge_message_is_linear_in_its_parts(monkeypatch: pytest.MonkeyPatch) -> None:
    """Capping runs on the host's request path, so its work must be linear in the
    message: the JSON it serializes stays a small multiple of the message itself
    (re-serializing the growing prefix per part was quadratic), and the result is
    valid JSON within the cap."""
    import struct_sdk._genai_content as genai_content
    from struct_sdk._genai_content import _MAX_CONTENT_SIZE, truncate_and_serialize

    serialized = [0]
    real_dumps = json.dumps

    def counting_dumps(*args: Any, **kwargs: Any) -> str:
        out = real_dumps(*args, **kwargs)
        serialized[0] += len(out)
        return out

    monkeypatch.setattr(genai_content.json, "dumps", counting_dumps)
    message = {"role": "user", "parts": [{"type": "text", "content": "x"} for _ in range(20_000)]}
    message_size = len(real_dumps(message))
    capped = truncate_and_serialize([message])
    assert serialized[0] < 5 * message_size
    assert len(capped) <= _MAX_CONTENT_SIZE
    [kept] = json.loads(capped)
    assert kept["role"] == "user" and 0 < len(kept["parts"]) < 20_000


def test_a_message_holding_the_capping_marker_still_caps_to_valid_json() -> None:
    from struct_sdk._genai_content import _leading_parts_that_fit

    marker = "\x00struct-parts\x00"
    message = {"meta": {marker: 1}, "note": marker, "parts": [{"t": i} for i in range(50)]}
    capped = _leading_parts_that_fit(message, 300)
    assert capped is not None
    decoded = json.loads(capped)
    assert decoded["meta"] == {marker: 1} and decoded["note"] == marker
    assert decoded["parts"] == [{"t": i} for i in range(len(decoded["parts"]))]


def test_one_oversize_message_keeps_its_leading_parts_as_valid_json() -> None:
    from struct_sdk._genai_content import truncate_and_serialize

    message = {"role": "assistant", "parts": [{"type": "text", "content": "p" * 20_000} for _ in range(12)]}
    value = truncate_and_serialize([message])

    assert len(value) <= 128 * 1024
    [kept] = json.loads(value)
    assert kept["role"] == "assistant" and 0 < len(kept["parts"]) < 12
    assert json.loads(truncate_and_serialize(({"role": "user", "content": "x" * 300_000},) * 2)) != []


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", [ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.EVENT_ONLY])
@pytest.mark.parametrize("formatting_error", [TypeError, SystemExit])
async def test_an_output_that_cannot_be_serialized_never_fails_the_run(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    mode: ContentCaptureMode,
    formatting_error: type[BaseException],
    failing_debug_log: Any,
) -> None:
    """The output function's result and the run's final_result are serialized for
    span attributes only; on Struct's settings neither can fail a run that
    succeeded."""

    class Unprintable(Exception):
        def __str__(self) -> str:
            raise formatting_error("cannot print")

    class Opaque:
        def __str__(self) -> str:
            raise Unprintable()

    def build(answer: str) -> Any:
        return Opaque()

    def respond(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
        return ModelResponse(parts=[ToolCallPart(info.output_tools[0].name, {"answer": "x"}, tool_call_id="call_o1")])

    calls: list[str] = []

    def counted(answer: str) -> Any:
        calls.append(answer)
        return build(answer)

    make_sdk(mode)
    failing_debug_log()
    result = await Agent(FunctionModel(respond), name="opaque", output_type=counted).run("hi")

    assert isinstance(result.output, Opaque)
    assert calls == ["x"]  # the output function ran once
    run = _one(span_exporter, "invoke_agent opaque")
    assert run.status.status_code != StatusCode.ERROR
    if mode == ContentCaptureMode.SPAN_ONLY:
        assert "<unserializable Opaque>" in run.attributes["final_result"]
    else:
        assert "final_result" not in (run.attributes or {})


@pytest.mark.asyncio
async def test_span_attributes_that_cannot_be_capped_never_fail_the_run(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    """An agent description of deeply nested JSON (RecursionError while capping) leaves
    the run on a non-recording span instead of failing it."""
    make_sdk(ContentCaptureMode.EVENT_ONLY)
    nested = "[" * 100_000 + "]" * 100_000
    result = await _weather_agent(description=nested).run("Weather in Paris?")
    assert result.output == "Rainy in Paris."


@pytest.mark.asyncio
async def test_a_model_a_request_hook_routes_to_keeps_one_chat_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    """A ``before_model_request`` hook that first imports a provider model and
    routes the request to it: the provider patch still stands down for it."""
    from pydantic_ai.capabilities import Hooks
    from pydantic_ai.models.openai import OpenAIChatModel, OpenAIResponsesModel

    make_sdk()
    api = _ResponsesAPI()
    hooks = Hooks()

    @hooks.on.before_model_request
    async def route(ctx: Any, request_context: Any) -> Any:
        # As if pydantic_ai.models.openai were imported only now: unpatched, pending.
        for entry in [e for e in struct_pai._wrapped if e[0] in (OpenAIResponsesModel, OpenAIChatModel)]:
            setattr(entry[0], entry[1], entry[2])
            struct_pai._wrapped.remove(entry)
        entry = ("pydantic_ai.models.openai", ("OpenAIResponsesModel", "OpenAIChatModel"))
        if entry not in struct_pai._pending_models:
            struct_pai._pending_models.append(entry)
        request_context.model = api.model()
        return request_context

    result = await _weather_agent(capabilities=[hooks]).run("Weather in Paris?")

    assert result.output == "Rainy in Paris."
    assert len(api.requests) == 2
    assert [c.instrumentation_scope.name for c in _named(span_exporter, "chat")] == ["pydantic-ai", "pydantic-ai"]


class _HostileMapping(collections.abc.Mapping):  # type: ignore[type-arg]
    """A mapping whose iteration raises SystemExit: redaction walks it first."""

    def __getitem__(self, key: Any) -> Any:
        raise KeyError(key)

    def __iter__(self) -> Any:
        raise SystemExit("hostile mapping")

    def __len__(self) -> int:
        return 1

    def items(self) -> Any:
        raise SystemExit("hostile mapping")


class _BadRepr:
    def __repr__(self) -> str:
        raise ValueError("cannot repr")


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", [ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.EVENT_ONLY])
@pytest.mark.parametrize("path", ["output_mapping", "deferred_metadata"])
async def test_a_value_telemetry_cannot_convert_never_changes_the_run(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, mode: ContentCaptureMode, path: str
) -> None:
    """Every capability conversion of a customer value (redaction, serialization,
    a deferral's metadata) is contained on Struct runs: the run returns what it
    returns without Struct, and the tool or output function runs once."""
    from pydantic_ai import DeferredToolRequests
    from pydantic_ai.exceptions import CallDeferred

    calls: list[str] = []
    make_sdk(mode)
    if path == "output_mapping":
        def build(answer: str) -> Any:
            calls.append(answer)
            return _HostileMapping()

        def respond(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
            return ModelResponse(parts=[ToolCallPart(info.output_tools[0].name, {"answer": "x"}, tool_call_id="c1")])

        result = await Agent(FunctionModel(respond), name="hostile", output_type=build).run("hi")
        assert isinstance(result.output, _HostileMapping)
    else:
        def respond(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
            return ModelResponse(parts=[ToolCallPart("defer", {}, tool_call_id="c1")])

        agent = Agent(FunctionModel(respond), name="hostile", output_type=[str, DeferredToolRequests])

        @agent.tool_plain
        def defer() -> str:
            calls.append("defer")
            raise CallDeferred(metadata={"x": _BadRepr()})

        result = await agent.run("hi")
        assert isinstance(result.output, DeferredToolRequests)
    assert len(calls) == 1
    assert _one(span_exporter, "invoke_agent hostile").status.status_code != StatusCode.ERROR


@pytest.mark.asyncio
async def test_a_failed_pydantic_ai_call_classifies_its_spans_with_error_type(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    class RateLimited(Exception):
        pass

    def fail(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
        raise RateLimited("slow down")

    make_sdk(ContentCaptureMode.NONE)
    with pytest.raises(RateLimited):
        await Agent(FunctionModel(fail), name="limited").run("hi")
    failed = [s for s in span_exporter.get_finished_spans() if s.status.status_code == StatusCode.ERROR]
    assert {s.name.split(" ")[0] for s in failed} >= {"chat", "invoke_agent"}
    assert all(s.attributes.get("error.type") == "RateLimited" for s in failed)


# ---------------------------------------------------------------------------
# Outcome guarantee: Struct's Instrumentation hooks never change a run's outcome
# ---------------------------------------------------------------------------


class _HostileModule:
    """An exception ``__module__`` that cannot be compared or formatted."""

    def __ne__(self, other: object) -> bool:
        raise RuntimeError("telemetry formatted __module__")

    def __format__(self, spec: str) -> str:
        raise RuntimeError("telemetry formatted __module__")


def _tool_then_answer(tool: str, args: Any = None) -> FunctionModel:
    def respond(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
        if len(messages) == 1:
            return ModelResponse(parts=[ToolCallPart(tool, args or {}, tool_call_id="c1")])
        return ModelResponse(parts=[TextPart("done")])

    return FunctionModel(respond)


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.SPAN_ONLY])
async def test_telemetry_failing_before_the_run_starts_still_runs_it_once(
    make_sdk: Any, monkeypatch: pytest.MonkeyPatch, mode: ContentCaptureMode
) -> None:
    """``wrap_run`` renders the agent description for its span before running the
    agent: if that raises (here SystemExit), the run still happens, once, untraced."""
    make_sdk(mode)
    calls: list[str] = []
    agent = _weather_agent()

    def broken(*args: Any, **kwargs: Any) -> Any:
        calls.append("render")
        raise SystemExit("telemetry render")

    monkeypatch.setattr(Agent, "render_description", broken)
    result = await agent.run("Weather in Paris?")
    assert result.output == "Rainy in Paris."
    assert calls == ["render"]


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.SPAN_ONLY])
async def test_telemetry_failing_after_a_successful_run_keeps_its_result(
    make_sdk: Any, mode: ContentCaptureMode
) -> None:
    """A tool mutating history in place makes pydantic-ai's run telemetry warn; with
    warnings as errors (pytest's ``filterwarnings=error``) the run still returns."""
    import warnings

    make_sdk(mode)
    agent = Agent(_tool_then_answer("edit"), name="mutating")

    @agent.tool
    def edit(ctx: RunContext[None]) -> str:
        ctx.messages[0].parts[-1].content = "scrubbed"  # type: ignore[union-attr]
        return "ok"

    with warnings.catch_warnings():
        warnings.simplefilter("error")
        result = await agent.run("my secret prompt")
    assert result.output == "done"


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.SPAN_ONLY])
async def test_telemetry_failing_on_a_tools_error_raises_that_error(
    make_sdk: Any, mode: ContentCaptureMode
) -> None:
    """Recording a tool's exception fails (its type's ``__module__`` is hostile): the
    caller gets the tool's own exception, as without Struct."""

    class HostError(Exception):
        pass

    HostError.__module__ = _HostileModule()  # type: ignore[assignment]
    error = HostError("tool failed")
    make_sdk(mode)
    agent = Agent(_tool_then_answer("boom"), name="failing_tool")

    @agent.tool_plain
    def boom() -> str:
        raise error

    with pytest.raises(HostError) as raised:
        await agent.run("hi")
    assert raised.value is error


@pytest.mark.asyncio
async def test_telemetry_failing_on_invalid_tool_arguments_keeps_the_retry(
    make_sdk: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    """``on_tool_validate_error`` records the failure, then raises it so the agent
    retries; a telemetry fault there (SystemExit) still raises the validation error."""
    from pydantic_ai.capabilities.instrumentation import Instrumentation

    def broken(*args: Any, **kwargs: Any) -> None:
        raise SystemExit("telemetry span attributes")

    monkeypatch.setattr(Instrumentation, "_tool_span_attributes", broken)
    make_sdk(ContentCaptureMode.SPAN_ONLY)
    seen: list[int] = []

    def respond(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
        seen.append(len(messages))
        if len(messages) == 1:
            return ModelResponse(parts=[ToolCallPart("get_weather", {"city": 7}, tool_call_id="c1")])  # invalid
        return ModelResponse(parts=[TextPart("Rainy in Paris.")])

    result = await _weather_agent(FunctionModel(respond)).run("Weather in Paris?")
    assert result.output == "Rainy in Paris."
    assert len(seen) == 2  # the validation retry went back to the model


@pytest.mark.asyncio
@pytest.mark.parametrize("instrumentation", ["plain", "struct", "struct_fault"])
async def test_recovered_validation_retries_release_the_runs_dependencies(
    make_sdk: Any, monkeypatch: pytest.MonkeyPatch, instrumentation: str
) -> None:
    """A validator's native ValidationError owns its inner ValueError outside
    Python's GC traversal. An SDK reference back to the retry can keep its entire
    run alive, even after recovery and with content capture disabled."""
    from pydantic import BaseModel, ValidationError, field_validator
    from pydantic_ai import ModelRetry
    from pydantic_ai.capabilities.instrumentation import Instrumentation

    class Dependencies:
        pass

    class Arguments(BaseModel):
        value: str

        @field_validator("value")
        @classmethod
        def reject(cls, value: str) -> str:
            raise ValueError("try again")

    if instrumentation == "struct_fault":
        original = Instrumentation.wrap_tool_execute

        async def broken(self: Any, *args: Any, handler: Any, **kwargs: Any) -> Any:
            try:
                return await original(self, *args, handler=handler, **kwargs)
            finally:
                raise SystemExit("telemetry teardown")

        monkeypatch.setattr(Instrumentation, "wrap_tool_execute", broken)
    if instrumentation != "plain":
        make_sdk(ContentCaptureMode.NONE)

    calls: list[str] = []
    agent = Agent(_tool_then_answer("validate", {"value": "invalid"}), deps_type=Dependencies)

    @agent.tool
    async def validate(ctx: RunContext[Any], value: str) -> str:
        calls.append(value)
        try:
            Arguments(value=value)
        except ValidationError as error:
            raise ModelRetry("try again") from error
        return "unreachable"

    async def run_once() -> weakref.ReferenceType[Dependencies]:
        deps = Dependencies()
        result = await agent.run("validate then recover", deps=deps)
        assert result.output == "done"
        return weakref.ref(deps)

    try:
        references = [await asyncio.create_task(run_once()) for _ in range(3)]
        # Collect completed frames, drain their cleanup, then collect anything
        # that cleanup released (needed on Python 3.10).
        gc.collect()
        await asyncio.sleep(0)
        gc.collect()
        assert calls == ["invalid"] * 3
        assert all(reference() is None for reference in references)
    finally:
        # Restore the instrumentation before monkeypatch restores its original hook.
        struct_pai.unpatch()


@pytest.mark.asyncio
@pytest.mark.parametrize("fault", ["none", "before", "after"])
@pytest.mark.parametrize("outcome", ["result", "exception", "cancel", "interrupt"])
async def test_outcome_cleanup_preserves_identity_chain_and_single_call(
    fault: str, outcome: str
) -> None:
    """Cleanup must preserve the exact customer outcome, including an existing
    exception chain, even when telemetry fails before or after the handler."""
    from types import SimpleNamespace

    class Settings:
        __struct_settings__ = True

    result = object()
    error = {
        "exception": ValueError("customer error"),
        "cancel": asyncio.CancelledError("customer cancellation"),
        "interrupt": KeyboardInterrupt("customer interrupt"),
    }.get(outcome)
    cause = RuntimeError("customer cause")
    context = RuntimeError("customer context")
    if error is not None:
        error.__cause__ = cause
        error.__context__ = context
    calls = 0

    async def handler() -> Any:
        nonlocal calls
        calls += 1
        if error is not None:
            raise error
        return result

    async def original(self: Any, *, handler: Any) -> Any:
        if fault == "before":
            raise SystemExit("telemetry setup")
        try:
            return await handler()
        finally:
            if fault == "after":
                raise SystemExit("telemetry teardown")

    hook = struct_pai._outcome_preserving(original, None)
    instance = SimpleNamespace(settings=Settings())
    if error is None:
        assert await hook(instance, handler=handler) is result
    else:
        with pytest.raises(type(error)) as raised:
            await hook(instance, handler=handler)
        assert raised.value is error
        assert error.__cause__ is cause
        assert error.__context__ is context
        assert error.__suppress_context__
        frames = []
        tb = error.__traceback__
        while tb is not None:
            frames.append(tb.tb_frame.f_code.co_name)
            tb = tb.tb_next
        assert "handler" in frames
    assert calls == 1


async def _streamed(agent: Agent) -> Any:
    async with agent.run_stream("Weather in Paris?") as result:
        return await result.get_output()


def _streamed_sync(agent: Agent) -> Any:
    with agent.run_stream_sync("Weather in Paris?") as result:
        return result.get_output()


async def _streamed_events(agent: Agent) -> Any:
    async with agent.run_stream_events("Weather in Paris?") as events:
        return [event async for event in events][-1].result.output


async def _iterated(agent: Agent) -> Any:
    async with agent.iter("Weather in Paris?") as run:
        async for _ in run:
            pass
    return run.result.output


_WAYS_TO_RUN: dict[str, Any] = {
    "run": lambda agent: asyncio.run(agent.run("Weather in Paris?")).output,
    "run_sync": lambda agent: agent.run_sync("Weather in Paris?").output,
    "run_stream": lambda agent: asyncio.run(_streamed(agent)),
    "run_stream_sync": _streamed_sync,
    "run_stream_events": lambda agent: asyncio.run(_streamed_events(agent)),
    "iter": lambda agent: asyncio.run(_iterated(agent)),
}


@pytest.fixture(params=["struct_traces", "the_app_traces"])
def run_spans(request: pytest.FixtureRequest, make_sdk: Any, span_exporter: _InMemorySpanExporter) -> _InMemorySpanExporter:
    """Where a run's spans go, on Struct's settings or on the app's own."""
    from opentelemetry.sdk.trace import TracerProvider
    from pydantic_ai.models.instrumented import InstrumentationSettings

    make_sdk()
    if request.param == "struct_traces":
        return span_exporter
    own, provider = _InMemorySpanExporter(), TracerProvider()
    provider.add_span_processor(SimpleSpanProcessor(own))
    Agent.instrument_all(InstrumentationSettings(tracer_provider=provider))
    return own


@pytest.fixture()
def new_run_end_argument(run_spans: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch) -> _InMemorySpanExporter:
    """pydantic-ai calls its private run-end method with an argument Struct has never seen, as
    it did from 2.77.0. Returns where the run's spans go."""
    from pydantic_ai.capabilities.instrumentation import Instrumentation

    installed = Instrumentation._run_span_end_attributes.__struct_original__
    wrapped = struct_pai._contained_run_end_attributes(lambda self, new, *args: installed(self, *args))
    monkeypatch.setattr(Instrumentation, "_run_span_end_attributes", lambda self, *args: wrapped(self, "new", *args))
    return run_spans


@pytest.mark.parametrize("way", _WAYS_TO_RUN)
def test_a_new_run_end_argument_keeps_the_answer_the_status_and_the_totals(
    new_run_end_argument: _InMemorySpanExporter, way: str
) -> None:
    assert _WAYS_TO_RUN[way](_weather_agent()) == "Rainy in Paris."

    run = _one(new_run_end_argument, "invoke_agent assistant")
    assert run.status.status_code != StatusCode.ERROR
    assert "error.type" not in run.attributes
    chats = _named(new_run_end_argument, "chat ")
    assert len(chats) == 2
    for tokens in ("input_tokens", "output_tokens"):
        total = sum(chat.attributes[f"gen_ai.usage.{tokens}"] for chat in chats)
        assert run.attributes[f"gen_ai.aggregated_usage.{tokens}"] == total > 0


class _StationOffline(Exception):
    pass


def _offline_agent(error: _StationOffline) -> Agent:
    agent = Agent(_weather_model(), name="assistant")

    @agent.tool_plain
    def get_weather(city: str) -> str:
        raise error

    return agent


@pytest.mark.parametrize("way", _WAYS_TO_RUN)
def test_a_new_run_end_argument_keeps_a_failed_runs_own_error(
    new_run_end_argument: _InMemorySpanExporter, span_exporter: _InMemorySpanExporter, way: str
) -> None:
    error = _StationOffline("no reading")
    with pytest.raises(_StationOffline) as raised:
        _WAYS_TO_RUN[way](_offline_agent(error))

    assert raised.value is error
    run = _one(new_run_end_argument, "invoke_agent assistant")
    assert run.status.status_code == StatusCode.ERROR
    [recorded] = [event for event in run.events if event.name == "exception"]
    assert recorded.attributes["exception.type"].endswith("_StationOffline")
    struct_traces = new_run_end_argument is span_exporter
    # pydantic-ai's own spans may lack it
    assert run.attributes.get("error.type") in (("_StationOffline",) if struct_traces else ("_StationOffline", None))
    [chat] = _named(new_run_end_argument, "chat ")
    for tokens in ("input_tokens", "output_tokens"):
        assert run.attributes[f"gen_ai.aggregated_usage.{tokens}"] == chat.attributes[f"gen_ai.usage.{tokens}"] > 0


@pytest.mark.asyncio
@pytest.mark.parametrize("tool_works", [True, False])
@pytest.mark.parametrize("works_without_metadata", [True, False])
async def test_a_failing_run_end_method_costs_closing_attributes_and_nothing_else(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    monkeypatch: pytest.MonkeyPatch,
    works_without_metadata: bool,
    tool_works: bool,
) -> None:
    """A method that fails on the run's metadata is called again without it, and one that fails
    then too leaves no closing attributes. The next run has them all."""
    from pydantic_ai.capabilities.instrumentation import Instrumentation

    make_sdk()
    installed = Instrumentation._run_span_end_attributes.__struct_original__
    metadata, calls = {"customer": "synthetic"}, []

    @functools.wraps(installed)
    def broken(self: Any, *args: Any, **kwargs: Any) -> Any:
        calls.append(args)
        if metadata in (*args, *kwargs.values()) or not works_without_metadata:
            raise SystemExit("telemetry bug")
        return installed(self, *args, **kwargs)

    error = _StationOffline("no reading")
    with monkeypatch.context() as patched:
        contained = struct_pai._contained_run_end_attributes(broken)
        patched.setattr(Instrumentation, "_run_span_end_attributes", contained)
        if tool_works:
            result = await _weather_agent().run("Weather in Paris?", metadata=metadata)
            assert result.output == "Rainy in Paris."
        else:
            with pytest.raises(_StationOffline) as raised:
                await _offline_agent(error).run("Weather in Paris?", metadata=metadata)
            assert raised.value is error

    assert len(calls) == 2
    totals = {"gen_ai.aggregated_usage.input_tokens", "gen_ai.aggregated_usage.output_tokens"}
    run = _one(span_exporter, "invoke_agent assistant")
    assert {*totals, "metadata"} & set(run.attributes) == (totals if works_without_metadata else set())
    assert (run.status.status_code == StatusCode.ERROR) is not tool_works
    assert run.attributes.get("error.type") == (None if tool_works else "_StationOffline")

    await _weather_agent().run("Weather in Paris?", metadata=metadata)
    _, after = _named(span_exporter, "invoke_agent assistant")
    assert {*totals, "metadata"} <= set(after.attributes)


def test_changed_provider_arguments_keep_the_answer_and_the_platform(
    run_spans: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch
) -> None:
    """pydantic-ai's private provider function has an argument added and the others renamed."""
    import pydantic_ai._instrumentation as instrumentation

    installed = instrumentation.provider_attributes.__struct_original__
    wrapped = struct_pai._platform_provider_attributes(lambda name, new, url: installed(name, url))
    monkeypatch.setattr(
        instrumentation, "provider_attributes", lambda system, base_url=None: wrapped(system, "new", base_url)
    )
    monkeypatch.setattr(FunctionModel, "system", "openai")
    monkeypatch.setattr(FunctionModel, "base_url", "https://struct-test.openai.azure.com/openai/v1/")

    assert _weather_agent().run_sync("Weather in Paris?").output == "Rainy in Paris."

    chats = _named(run_spans, "chat ")
    assert [chat.attributes["gen_ai.provider.name"] for chat in chats] == ["azure.ai.openai"] * 2


def _rename_serialize_result(monkeypatch: pytest.MonkeyPatch, to_text: Any = None) -> None:
    """pydantic-ai's private tool-span method no longer takes ``serialize_result``. ``to_text``
    replaces the serializer pydantic-ai passes."""
    from pydantic_ai.capabilities.instrumentation import Instrumentation

    installed = Instrumentation._run_tool_span.__struct_original__

    async def newer(self: Any, *, to_text: Any, **kwargs: Any) -> Any:
        return await installed(self, serialize_result=to_text, **kwargs)

    wrapped = struct_pai._contained_tool_span(newer)

    def call(self: Any, *, serialize_result: Any, **kwargs: Any) -> Any:
        return wrapped(self, to_text=to_text or serialize_result, **kwargs)

    monkeypatch.setattr(Instrumentation, "_run_tool_span", call)


def test_a_renamed_tool_argument_keeps_the_answer_and_the_tool_span(
    run_spans: _InMemorySpanExporter, monkeypatch: pytest.MonkeyPatch
) -> None:
    _rename_serialize_result(monkeypatch)

    assert _weather_agent().run_sync("Weather in Paris?").output == "Rainy in Paris."
    assert _one(run_spans, "execute_tool get_weather").status.status_code != StatusCode.ERROR


@pytest.mark.parametrize("mode", [ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.EVENT_ONLY])
@pytest.mark.parametrize("error", [ValueError, SystemExit])
def test_a_renamed_serializer_that_raises_costs_only_the_result_on_the_span(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    monkeypatch: pytest.MonkeyPatch,
    mode: ContentCaptureMode,
    error: type[BaseException],
) -> None:
    """A tool and an output function each run once and give their result. Their spans have the
    arguments, no result and no error, and the next run is the same."""
    make_sdk(mode)
    unwritten: list[Any] = []
    calls: list[str] = []

    def to_text(value: Any) -> str:
        unwritten.append(value)
        raise error("cannot print")

    def get_weather(city: str) -> dict[str, str]:
        calls.append(city)
        return {"weather": "rainy"}

    def report(answer: str) -> dict[str, str]:
        calls.append(answer)
        return {"answer": answer}

    def respond(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
        if len(messages) == 1:
            return ModelResponse(parts=[ToolCallPart("get_weather", {"city": "Paris"}, tool_call_id="call_1")])
        return ModelResponse(parts=[ToolCallPart(info.output_tools[0].name, {"answer": "Rainy"}, tool_call_id="call_2")])

    _rename_serialize_result(monkeypatch, to_text)
    agent = Agent(FunctionModel(respond), name="weather", tools=[get_weather], output_type=report)

    for runs in (1, 2):
        assert agent.run_sync("Weather in Paris?").output == {"answer": "Rainy"}
        assert calls == ["Paris", "Rainy"] * runs
    assert unwritten == [{"weather": "rainy"}, {"answer": "Rainy"}] * 2

    tools = _named(span_exporter, "execute_tool ")
    assert len(tools) == 4
    for span in (*tools, *_named(span_exporter, "invoke_agent ")):
        assert span.status.status_code == StatusCode.UNSET
        assert not {"error.type", "gen_ai.tool.call.result"} & set(span.attributes)
    assert all("gen_ai.tool.call.arguments" in span.attributes for span in tools)


@pytest.mark.asyncio
async def test_cancelling_a_run_is_never_contained(make_sdk: Any) -> None:
    make_sdk(ContentCaptureMode.SPAN_ONLY)
    entered = asyncio.Event()

    async def stall(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
        entered.set()
        await asyncio.Event().wait()
        raise AssertionError("unreachable")

    task = asyncio.create_task(Agent(FunctionModel(stall), name="stalled").run("hi"))
    await entered.wait()
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task


@pytest.mark.asyncio
async def test_a_host_owned_pydantic_ai_pipeline_keeps_structs_provider_spans(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    """The app instruments pydantic-ai on its own provider, which Struct does not
    export: the OpenAI patch's spans are Struct's only record, so they stay."""
    from opentelemetry.sdk.trace import TracerProvider
    from pydantic_ai.models.instrumented import InstrumentationSettings

    make_sdk()
    host = TracerProvider()
    Agent.instrument_all(InstrumentationSettings(tracer_provider=host))
    api = _ResponsesAPI()
    await _weather_agent(api.model()).run("Weather in Paris?")
    chats = _named(span_exporter, "chat")
    assert [c.instrumentation_scope.name for c in chats] == ["struct-sdk-openai", "struct-sdk-openai"]


class _BedrockFunctionModel(FunctionModel):
    @property
    def system(self) -> str:
        return "bedrock"


@pytest.mark.asyncio
async def test_a_struct_agent_takes_its_provider_from_pydantic_ais_chat(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    """the enclosing ``struct.agent()`` span is stamped from the first
    pydantic-ai chat call; pydantic-ai's own agent span keeps its attributes."""
    sdk = make_sdk()

    def respond(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
        return ModelResponse(parts=[TextPart("hi")])

    with sdk.agent(name="outer", session_id="s-1"):
        await Agent(_BedrockFunctionModel(respond), name="inner").run("hi")
    outer = _one(span_exporter, "invoke_agent outer")
    inner = _one(span_exporter, "invoke_agent inner")
    assert outer.attributes["gen_ai.provider.name"] == "aws.bedrock"
    assert "gen_ai.provider.name" not in (inner.attributes or {})


@pytest.mark.asyncio
async def test_recovering_from_a_telemetry_fault_keeps_the_exception_chain(make_sdk: Any) -> None:
    class HostError(Exception):
        pass

    HostError.__module__ = _HostileModule()  # type: ignore[assignment]
    make_sdk(ContentCaptureMode.NONE)
    agent = Agent(_tool_then_answer("boom"), name="chained")
    cause = ValueError("root cause")

    @agent.tool_plain
    def boom() -> str:
        raise HostError("tool failed") from cause

    with pytest.raises(HostError) as instrumented:
        await agent.run("hi")
    agent.instrument = False
    with pytest.raises(HostError) as plain:
        await agent.run("hi")
    # The chain is what pydantic-ai itself leaves (it unwraps a TaskGroup), not a telemetry fault.
    assert instrumented.value.__cause__ is cause
    assert type(instrumented.value.__context__) is type(plain.value.__context__)
    assert "telemetry" not in repr(instrumented.value.__context__)


@pytest.mark.asyncio
async def test_a_failed_tool_span_carries_error_type(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.NONE)
    agent = Agent(_tool_then_answer("boom"), name="tool_fails")

    @agent.tool_plain
    def boom() -> str:
        raise ValueError("bad")

    with pytest.raises(ValueError):
        await agent.run("hi")
    tool = _one(span_exporter, "execute_tool boom")
    assert tool.status.status_code == StatusCode.ERROR
    assert tool.attributes["error.type"] == "ValueError"


@pytest.mark.asyncio
async def test_a_huge_tool_result_is_capped_and_later_history_kept(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    """pydantic-ai serializes a tool's output under ``parts[].result``: it is capped at
    the field limit like any content field, so the history after it survives."""
    from struct_sdk._genai_content import _MAX_FIELD_SIZE

    make_sdk(ContentCaptureMode.SPAN_ONLY)
    agent = Agent(_tool_then_answer("dump"), name="dumper")

    @agent.tool_plain
    def dump() -> str:
        return "r" * 200_000

    await agent.run("show me everything")
    final_chat = _named(span_exporter, "chat ")[-1]
    messages = json.loads(final_chat.attributes["gen_ai.input.messages"])
    results = [p for m in messages for p in m["parts"] if p.get("type") == "tool_call_response"]
    assert results, "the tool result was dropped"
    payload = results[0].get("result", results[0].get("response"))
    assert isinstance(payload, str) and len(payload) <= _MAX_FIELD_SIZE + 20
    assert messages[0]["parts"][0]["content"] == "show me everything"


@pytest.mark.skipif(not hasattr(__import__("os"), "fork"), reason="needs fork")
def test_a_fork_while_the_patch_lock_is_held_never_hangs_the_child(make_sdk: Any) -> None:
    """Another thread holds the provider-patching lock at fork time: the child's first
    agent run (which patches pending provider modules) must not block."""
    import os
    import time

    make_sdk()
    if not struct_pai._pending_models:
        struct_pai._pending_models.append(("pydantic_ai.models.google", ("GoogleModel",)))
    with struct_pai._lock:
        pid = os.fork()
        if pid == 0:
            try:
                asyncio.run(_weather_agent().run("Weather in Paris?"))
                os._exit(0)
            except BaseException:
                os._exit(1)
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        finished, status = os.waitpid(pid, os.WNOHANG)
        if finished:
            assert os.waitstatus_to_exitcode(status) == 0
            return
        time.sleep(0.05)
    os.kill(pid, 9)
    os.waitpid(pid, 0)
    raise AssertionError("the forked child hung on the provider-patching lock")


@pytest.mark.asyncio
async def test_a_pydantic_ai_call_writes_no_agent_prompt_preview(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    """pydantic-ai calls don't populate the enclosing struct.agent() prompt
    preview; the prompt is on pydantic-ai's own chat span (span-content modes)."""
    sdk = make_sdk(ContentCaptureMode.SPAN_ONLY)
    with sdk.agent(name="outer", session_id="s-2"):
        await _weather_agent().run("Weather in Paris?")
    outer = _one(span_exporter, "invoke_agent outer")
    assert "gen_ai.input.messages" not in (outer.attributes or {})
    first_chat = _named(span_exporter, "chat ")[0]
    assert "Weather in Paris?" in first_chat.attributes["gen_ai.input.messages"]
