"""CrewAI instrumentation — conformance, ownership, content, lifecycle and
fault-isolation tests.

Exercises REAL CrewAI crews (``Crew.kickoff``, agents, tasks, ``@tool`` tools)
over CrewAI's native OpenAI and Anthropic providers, with HTTP mocked under the
openai / anthropic SDK clients those providers build.

In event modes a model call's content arrives as ONE
``gen_ai.client.inference.operation.details`` log record linked to its
``chat`` span, never as per-message events.

Not in the default dev environment: CrewAI's dependency set is validated
separately. It requires ``openai<3``, ``mcp<2`` and ``pydantic<2.13``.
Run the suite in its own venv::

    uv venv -p 3.13 /tmp/struct-crewai
    VIRTUAL_ENV=/tmp/struct-crewai uv pip install "crewai[anthropic]>=1.15.13" \\
        -e sdks/python pytest pytest-asyncio fastapi
    cd sdks/python && /tmp/struct-crewai/bin/python -m pytest tests/test_crewai.py
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import logging
import os
import tempfile
import threading
import time
from typing import Any, AsyncIterator, Iterator, Optional, Sequence

import pytest

# CrewAI reads these at import: no anonymous telemetry, no CrewAI tracing, and
# no files under the user's own app-data directory.
os.environ.setdefault("CREWAI_DISABLE_TELEMETRY", "true")
os.environ.setdefault("CREWAI_TRACING_ENABLED", "false")
os.environ.setdefault("CREWAI_STORAGE_DIR", tempfile.mkdtemp(prefix="struct-crewai-"))

crewai = pytest.importorskip("crewai")

import anthropic  # noqa: E402
import httpx  # noqa: E402
import openai  # noqa: E402
from crewai import LLM, Agent, Crew, Task  # noqa: E402
from crewai.tools import tool  # noqa: E402
from opentelemetry import trace as otel_trace  # noqa: E402
from opentelemetry._logs import SeverityNumber  # noqa: E402
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor  # noqa: E402
from ._exporters import GenAILogExporter as InMemoryLogExporter  # noqa: E402
from opentelemetry.sdk.trace import ReadableSpan, SpanProcessor  # noqa: E402
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExporter, SpanExportResult  # noqa: E402
from opentelemetry.trace import SpanKind, StatusCode  # noqa: E402

import struct_sdk.anthropic as struct_anthropic  # noqa: E402
import struct_sdk.crewai as struct_crewai  # noqa: E402
import struct_sdk.openai as struct_openai  # noqa: E402
from struct_sdk.core import (  # noqa: E402
    ContentCaptureMode,
    StructSDK,
    _patched_integrations,
    is_genai_suppressed,
    reset_genai,
    suppress_genai_token,
)
from tests.fault_injection import ThrowingSpan, make_throwing_tracer  # noqa: E402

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
    struct_crewai.unpatch()
    struct_anthropic.unpatch()
    # A test that runs init() patches the installed openai client too; CrewAI's
    # native OpenAI provider would reach that patch, bound to a shut-down SDK.
    struct_openai.unpatch()
    _patched_integrations.clear()


@pytest.fixture(autouse=True)
def _no_network(monkeypatch: pytest.MonkeyPatch) -> None:
    """Every model call goes through a mock transport; CrewAI's own telemetry
    would use requests/urllib3."""
    import urllib3

    def deny(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("test_crewai reached the real network")

    monkeypatch.setattr(httpx.HTTPTransport, "handle_request", deny)
    monkeypatch.setattr(httpx.AsyncHTTPTransport, "handle_async_request", deny)
    monkeypatch.setattr(urllib3.connectionpool.HTTPConnectionPool, "urlopen", deny)


@pytest.fixture()
def make_sdk(span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter) -> Any:
    def make(mode: ContentCaptureMode = ContentCaptureMode.NONE) -> StructSDK:
        struct_crewai.unpatch()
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
        struct_crewai.patch(sdk)
        return sdk

    return make


# ---------------------------------------------------------------------------
# Mocked providers
# ---------------------------------------------------------------------------


class _OpenAI:
    """A chat-completions endpoint: a tool call when tools are offered first, then the answer.

    ``delay`` makes the async client's calls wait that long, and ``hang_after``
    makes every async call after that many requests wait forever, so a test can
    cancel a crew while its model call is in flight. Token-count preflights
    (CrewAI 1.15.30+) do not consume model-response fixtures."""

    def __init__(self, status_code: int = 200, delay: float = 0.0, hang_after: Optional[int] = None) -> None:
        self.status_code = status_code
        self.delay = delay
        self.hang_after = hang_after
        self.release = threading.Event()  # ends a hung call
        self.entered = threading.Event()
        self.async_finished = threading.Event()
        self.requests: list[dict[str, Any]] = []
        self.suppressed_during_call: list[bool] = []

    async def _respond_async(self, request: httpx.Request) -> httpx.Response:
        try:
            response = self._reply(request)
            if self.hang_after is not None and len(self.requests) > self.hang_after:
                self.entered.set()
                while not self.release.is_set():
                    await asyncio.sleep(0.01)
            if self.delay:
                await asyncio.sleep(self.delay)
            return response
        finally:
            self.async_finished.set()

    def _respond(self, request: httpx.Request) -> httpx.Response:
        # CrewAI's native async path still makes some model calls on worker threads.
        response = self._reply(request)
        if self.hang_after is not None and len(self.requests) > self.hang_after:
            self.entered.set()
            self.release.wait(10)
        if self.delay:
            time.sleep(self.delay)
        return response

    def _reply(self, request: httpx.Request) -> httpx.Response:
        if request.url.path.endswith("/responses/input_tokens"):
            return httpx.Response(200, json={"object": "response.input_tokens", "input_tokens": 50})
        body = json.loads(request.content)
        self.requests.append(body)
        self.suppressed_during_call.append(is_genai_suppressed())
        if self.status_code >= 400:
            return httpx.Response(self.status_code, json={"error": {"message": "boom", "type": "server_error"}})
        if len(self.requests) % 2 == 1 and body.get("tools"):
            message: dict[str, Any] = {
                "role": "assistant",
                "content": None,
                "tool_calls": [
                    {"id": f"call_{len(self.requests)}", "type": "function", "function": {"name": "get_weather", "arguments": '{"city": "Paris"}'}}
                ],
            }
            finish = "tool_calls"
        else:
            message, finish = {"role": "assistant", "content": "Rainy in Paris."}, "stop"
        return httpx.Response(
            200,
            json={
                "id": f"chatcmpl-{len(self.requests)}",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-4.1-mini-2025-04-14",
                "choices": [{"index": 0, "message": message, "finish_reason": finish}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55, "prompt_tokens_details": {"cached_tokens": 20}},
            },
        )

    def llm(self) -> Any:
        llm = LLM(model="gpt-4.1-mini", api_key="test-not-real", temperature=0.3, max_tokens=64)
        llm._client = openai.OpenAI(
            api_key="test-not-real", max_retries=0, http_client=httpx.Client(transport=httpx.MockTransport(self._respond))
        )
        llm._async_client = openai.AsyncOpenAI(
            api_key="test-not-real",
            max_retries=0,
            http_client=httpx.AsyncClient(transport=httpx.MockTransport(self._respond_async)),
        )
        return llm


def _watch_llm_completion(monkeypatch: pytest.MonkeyPatch, llm: Any) -> threading.Event:
    """Observe the native terminal event after Struct has processed it. A sync
    provider worker may finish after the awaiting kickoff has been cancelled."""
    completed = threading.Event()
    original = struct_crewai._observe

    def observe(source: Any, event: Any) -> None:
        original(source, event)
        if source is llm and type(event).__name__ in {"LLMCallCompletedEvent", "LLMCallFailedEvent"}:
            completed.set()

    monkeypatch.setattr(struct_crewai, "_observe", observe)
    return completed


class _Responses:
    """CrewAI's native OpenAI provider on the Responses API: a function call, then the answer."""

    def __init__(self) -> None:
        self.requests: list[dict[str, Any]] = []

    def _respond(self, request: httpx.Request) -> httpx.Response:
        if request.url.path.endswith("/responses/input_tokens"):
            return httpx.Response(200, json={"object": "response.input_tokens", "input_tokens": 40})
        body = json.loads(request.content)
        self.requests.append(body)
        n = len(self.requests)
        if n == 1:
            output: list[dict[str, Any]] = [
                {
                    "type": "function_call",
                    "id": "fc_1",
                    "call_id": "call_r1",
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
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": "Rainy in Paris.", "annotations": []}],
                }
            ]
        return httpx.Response(
            200,
            json={
                "id": f"resp_{n}",
                "object": "response",
                "created_at": 1,
                "model": "gpt-4.1-mini-2025-04-14",
                "status": "completed",
                "output": output,
                "parallel_tool_calls": True,
                "tool_choice": "auto",
                "tools": [],
                "usage": {
                    "input_tokens": 40,
                    "output_tokens": 6,
                    "total_tokens": 46,
                    "input_tokens_details": {"cached_tokens": 0},
                    "output_tokens_details": {"reasoning_tokens": 0},
                },
            },
        )

    def llm(self) -> Any:
        llm = LLM(model="gpt-4.1-mini", api_key="test-not-real", api="responses")
        llm._client = openai.OpenAI(
            api_key="test-not-real", max_retries=0, http_client=httpx.Client(transport=httpx.MockTransport(self._respond))
        )
        return llm


class _Anthropic:
    def __init__(self) -> None:
        self.requests: list[dict[str, Any]] = []
        self.suppressed_during_call: list[bool] = []

    def _respond(self, request: httpx.Request) -> httpx.Response:
        if request.url.path.endswith("/messages/count_tokens"):
            return httpx.Response(200, json={"input_tokens": 45})
        self.requests.append(json.loads(request.content))
        self.suppressed_during_call.append(is_genai_suppressed())
        return httpx.Response(
            200,
            json={
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-5-20261001",
                "content": [{"type": "text", "text": "Rainy in Paris."}],
                "stop_reason": "end_turn",
                "stop_sequence": None,
                "usage": {"input_tokens": 10, "output_tokens": 7, "cache_read_input_tokens": 30, "cache_creation_input_tokens": 5},
            },
        )

    def llm(self) -> Any:
        llm = LLM(model="anthropic/claude-sonnet-5", api_key="test-not-real", max_tokens=50)
        llm._client = anthropic.Anthropic(
            api_key="test-not-real", max_retries=0, http_client=httpx.Client(transport=httpx.MockTransport(self._respond))
        )
        return llm


@tool("get_weather")
def get_weather(city: str) -> str:
    """Current weather for a city."""
    return f"14C and raining in {city}"


def _crew(
    llm: Any,
    tools: Optional[list[Any]] = None,
    name: str = "weather-crew",
    role: str = "Weather analyst",
    goal: str = "Report the weather",
) -> Crew:
    agent = Agent(
        role=role,
        goal=goal,
        backstory="A meteorologist.",
        tools=tools if tools is not None else [get_weather],
        llm=llm,
        verbose=False,
    )
    task = Task(description="What is the weather in Paris?", expected_output="One sentence.", agent=agent)
    return Crew(name=name, agents=[agent], tasks=[task], verbose=False)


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
    """Every log record belongs to a CrewAI ``chat`` span, one per chat span."""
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


def _assert_clean() -> None:
    assert struct_crewai._open_state() == {}
    assert not is_genai_suppressed()
    assert otel_trace.get_current_span() is otel_trace.INVALID_SPAN


# ---------------------------------------------------------------------------
# Semconv conformance
# ---------------------------------------------------------------------------


def test_a_crew_run_is_an_agent_tree(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk()
    result = _crew(_OpenAI().llm()).kickoff()

    assert "Rainy in Paris." in str(result)
    crew = _one(span_exporter, "invoke_agent weather-crew")
    agent = _one(span_exporter, "invoke_agent Weather analyst")
    chats = sorted(_spans(span_exporter, "chat"), key=lambda s: s.start_time or 0)
    tool_span = _one(span_exporter, "execute_tool")
    assert crew.kind == SpanKind.INTERNAL
    assert crew.attributes["gen_ai.operation.name"] == "invoke_agent"
    assert crew.attributes["gen_ai.agent.name"] == "weather-crew"
    assert agent.parent is not None and agent.parent.span_id == crew.context.span_id
    assert agent.attributes["gen_ai.agent.name"] == "Weather analyst"
    # The goal is content (CrewAI interpolates kickoff inputs into it): not in `none`.
    assert "gen_ai.agent.description" not in agent.attributes
    assert agent.attributes["gen_ai.provider.name"] == "openai"
    assert len(chats) == 2
    for chat in chats:
        assert chat.name == "chat gpt-4.1-mini"
        assert chat.kind == SpanKind.CLIENT
        assert chat.parent is not None and chat.parent.span_id == agent.context.span_id
        attrs = chat.attributes
        assert attrs["gen_ai.provider.name"] == "openai"
        assert attrs["gen_ai.request.model"] == "gpt-4.1-mini"
        assert attrs["gen_ai.request.temperature"] == 0.3
        assert attrs["gen_ai.request.max_tokens"] == 64
        assert attrs["gen_ai.usage.input_tokens"] == 50
        assert attrs["gen_ai.usage.cache_read.input_tokens"] == 20
        assert attrs["gen_ai.usage.output_tokens"] == 5
    assert chats[0].attributes["gen_ai.response.finish_reasons"] == ("tool_calls",)
    assert chats[0].attributes["gen_ai.response.id"] == "chatcmpl-1"
    assert chats[1].attributes["gen_ai.response.finish_reasons"] == ("stop",)
    assert tool_span.name == "execute_tool get_weather"
    assert tool_span.parent is not None and tool_span.parent.span_id == agent.context.span_id
    assert tool_span.attributes["gen_ai.tool.call.id"] == "call_1"
    assert all(s.status.status_code == StatusCode.OK for s in span_exporter.get_finished_spans())
    _assert_clean()


@contextlib.contextmanager
def _changed_emit(make_sdk: Any, monkeypatch: pytest.MonkeyPatch, newer: Any, arguments: Any) -> Iterator[StructSDK]:
    """A CrewAI release whose ``emit`` is ``newer`` and which calls it with ``arguments``.
    Its runs must leave nothing behind, which unpatch() would hide."""
    from crewai.events.event_bus import CrewAIEventsBus

    with monkeypatch.context() as release:
        release.setattr(CrewAIEventsBus, "emit", newer(CrewAIEventsBus.emit))
        sdk = make_sdk()
        wrapped = CrewAIEventsBus.emit

        def emit(self: Any, source: Any, event: Any) -> Any:
            args, kwargs = arguments(source, event)
            return wrapped(self, *args, **kwargs)

        release.setattr(CrewAIEventsBus, "emit", emit)
        try:
            yield sdk
            _assert_clean()
        finally:
            struct_crewai.unpatch()


@pytest.mark.parametrize(
    ("newer", "arguments", "agent_spans"),
    [
        (lambda emit: lambda self, source, event, new: emit(self, source, event), lambda *call: (call, {"new": 1}), 2),
        (
            lambda emit: lambda self, *, sender, payload: emit(self, sender, payload),
            lambda *call: ((), dict(zip(("sender", "payload"), call))),
            0,
        ),
    ],
    ids=["one_added", "renamed_keywords"],
)
def test_changed_emit_arguments_never_stop_a_crew(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    monkeypatch: pytest.MonkeyPatch,
    newer: Any,
    arguments: Any,
    agent_spans: int,
) -> None:
    """Only a renamed keyword costs the crew its spans, and never its answer."""
    with _changed_emit(make_sdk, monkeypatch, newer, arguments):
        result = _crew(_OpenAI().llm()).kickoff()

    assert "Rainy in Paris." in str(result)
    assert len(_spans(span_exporter, "invoke_agent")) == agent_spans


class _StartedSpans(SpanProcessor):
    def __init__(self) -> None:
        self.names: list[str] = []

    def on_start(self, span: Any, parent_context: Any = None) -> None:
        self.names.append(span.name)


async def _cancel_a_crew_during_its_model_call() -> None:
    api = _OpenAI(hang_after=0)

    async def kickoff() -> None:
        try:
            await _crew(api.llm()).akickoff()
        finally:
            _assert_clean()

    running = asyncio.create_task(kickoff())
    try:
        assert await asyncio.to_thread(api.entered.wait, 5)
        running.cancel()
        await running
    finally:
        api.release.set()


@pytest.mark.parametrize(
    ("run", "error_type"),
    [
        (lambda: _crew(_OpenAI().llm()).kickoff(), None),
        (lambda: _crew(_OpenAI(status_code=500).llm()).kickoff(), "InternalServerError"),
        (lambda: asyncio.run(_cancel_a_crew_during_its_model_call()), "CancelledError"),
    ],
    ids=["answered", "provider_failed", "cancelled"],
)
def test_a_kickoff_ends_the_spans_whose_end_events_struct_cannot_read(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    run: Any,
    error_type: Optional[str],
) -> None:
    """Start events come as they do today, end events with renamed keywords."""

    def arguments(source: Any, event: Any) -> Any:
        if type(event).__name__ in struct_crewai._END_KINDS:
            return (), {"sender": source, "payload": event}
        return (source, event), {}

    caplog.set_level(logging.DEBUG)
    started = _StartedSpans()
    with _changed_emit(
        make_sdk, monkeypatch, lambda emit: lambda self, *args, **kwargs: emit(self, *args, *kwargs.values()), arguments
    ) as sdk:
        sdk._tracer_provider.add_span_processor(started)  # type: ignore[union-attr]
        if error_type is None:
            assert "Rainy in Paris." in str(run())
        else:
            with pytest.raises(BaseException) as raised:
                run()
            assert type(raised.value).__name__ == error_type
        _assert_clean()
        spans = span_exporter.get_finished_spans()
        assert sorted(s.name for s in spans) == sorted(started.names)
        assert {"invoke_agent weather-crew", "invoke_agent Weather analyst", "chat gpt-4.1-mini"} <= set(started.names)
        assert {s.attributes.get("error.type") for s in spans} == {error_type}

        assert "Rainy in Paris." in str(_crew(_OpenAI().llm()).kickoff())

    assert sorted(s.name for s in span_exporter.get_finished_spans()) == sorted(started.names)
    assert len(_spans(span_exporter, "invoke_agent weather-crew")) == 2
    assert _loud_records(caplog) == []


def test_a_crew_inside_struct_agent_nests_and_takes_the_session(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    sdk = make_sdk()
    with sdk.agent(name="support", session_id="sess-crew"):
        _crew(_OpenAI().llm()).kickoff()

    support = _one(span_exporter, "invoke_agent support")
    crew = _one(span_exporter, "invoke_agent weather-crew")
    assert crew.parent is not None and crew.parent.span_id == support.context.span_id
    for span in span_exporter.get_finished_spans():
        assert span.attributes.get("gen_ai.conversation.id") == "sess-crew", span.name
    _assert_clean()


def test_async_execution_tasks_stay_in_the_crew_tree(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    make_sdk()
    llm = _OpenAI().llm()
    agent = Agent(role="Weather analyst", goal="Report the weather", backstory="b", tools=[get_weather], llm=llm, verbose=False)
    first = Task(description="Weather in Paris?", expected_output="One sentence.", agent=agent, async_execution=True)
    second = Task(description="Summarize.", expected_output="One sentence.", agent=agent, context=[first])
    Crew(name="async-crew", agents=[agent], tasks=[first, second], verbose=False).kickoff()

    crew = _one(span_exporter, "invoke_agent async-crew")
    agents = {s.context.span_id for s in _spans(span_exporter, "invoke_agent Weather analyst")}
    assert len(agents) == 2
    for span in _spans(span_exporter, "invoke_agent Weather analyst"):
        assert span.parent is not None and span.parent.span_id == crew.context.span_id
    for span in _spans(span_exporter, "chat") + _spans(span_exporter, "execute_tool"):
        assert span.parent is not None and span.parent.span_id in agents
    assert {s.context.trace_id for s in span_exporter.get_finished_spans()} == {crew.context.trace_id}
    _assert_clean()


@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.EVENT_ONLY])
def test_anthropic_provider_owns_its_call_and_counts_cache_tokens(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, mode: ContentCaptureMode
) -> None:
    sdk = make_sdk(mode)
    struct_anthropic.patch(sdk)
    api = _Anthropic()
    result = _crew(api.llm(), tools=[]).kickoff()

    assert "Rainy in Paris." in str(result)
    # The anthropic SDK call ran with the key held: Struct's Anthropic patch
    # added no second chat span.
    assert api.suppressed_during_call == [True]
    chat = _one(span_exporter, "chat")
    assert chat.instrumentation_scope is not None and chat.instrumentation_scope.name == "struct-sdk-crewai"
    attrs = chat.attributes
    assert attrs["gen_ai.provider.name"] == "anthropic"
    assert attrs["gen_ai.request.model"] == "claude-sonnet-5"
    # CrewAI folds Anthropic's cache reads and writes into input_tokens.
    assert attrs["gen_ai.usage.input_tokens"] == 45
    assert attrs["gen_ai.usage.cache_read.input_tokens"] == 30
    assert attrs["gen_ai.usage.cache_creation.input_tokens"] == 5
    assert attrs["gen_ai.usage.output_tokens"] == 7
    if mode == ContentCaptureMode.EVENT_ONLY:
        # One operation.details record for the call, CrewAI's: the Anthropic
        # patch underneath wrote none of its own.
        assert len(log_exporter.get_finished_logs()) == 1
        detail = _call_detail(log_exporter, chat)
        assert detail["gen_ai.provider.name"] == "anthropic"
        assert detail["gen_ai.usage.input_tokens"] == 45
        assert [m["role"] for m in detail["gen_ai.input.messages"]] == ["system", "user"]
        assert detail["gen_ai.output.messages"] == [
            {"role": "assistant", "parts": [{"type": "text", "content": "Rainy in Paris."}], "finish_reason": "stop"}
        ]
    else:
        assert log_exporter.get_finished_logs() == ()
    _assert_clean()


def test_responses_api_tool_calls_keep_their_arguments_and_call_id(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk(ContentCaptureMode.SPAN_ONLY)
    result = _crew(_Responses().llm()).kickoff()

    assert "Rainy in Paris." in str(result)
    first = sorted(_spans(span_exporter, "chat"), key=lambda s: s.start_time or 0)[0]
    output = json.loads(first.attributes["gen_ai.output.messages"])
    assert output[0]["parts"] == [
        {"type": "tool_call", "name": "get_weather", "id": "call_r1", "arguments": {"city": "Paris"}}
    ]
    assert _one(span_exporter, "execute_tool").attributes["gen_ai.tool.call.id"] == "call_r1"
    _assert_clean()


@pytest.mark.parametrize(
    ("model", "kwargs", "provider"),
    [
        ("deepseek/deepseek-chat", {"api_key": "test-not-real"}, "deepseek"),
        ("openrouter/anthropic/claude-3-opus", {"api_key": "test-not-real"}, "openrouter"),
        ("ollama/llama3", {}, "ollama"),
        ("gpt-4.1-mini", {"api_key": "test-not-real"}, "openai"),
    ],
)
def test_openai_compatible_providers_keep_their_configured_name(model: str, kwargs: dict[str, Any], provider: str) -> None:
    llm = LLM(model=model, **kwargs)
    assert struct_crewai._provider(llm, None) == provider


@pytest.mark.parametrize(
    ("kwargs", "provider"),
    [
        ({"api_key": "test-not-real"}, "gcp.gemini"),
        ({"api_key": "test-not-real", "use_vertexai": True}, "gcp.vertex_ai"),
        ({"project": "struct-test", "use_vertexai": True}, "gcp.vertex_ai"),
    ],
)
def test_gemini_provider_follows_the_route_crewai_built(
    monkeypatch: pytest.MonkeyPatch, kwargs: dict[str, Any], provider: str
) -> None:
    pytest.importorskip("google.genai")
    for var in ("GOOGLE_API_KEY", "GEMINI_API_KEY", "GOOGLE_CLOUD_PROJECT", "GOOGLE_GENAI_USE_VERTEXAI"):
        monkeypatch.delenv(var, raising=False)
    llm = LLM(model="gemini/gemini-2.5-flash", **kwargs)
    assert type(llm).__module__.startswith("crewai.llms.providers.gemini")
    assert struct_crewai._provider(llm, None) == provider


def test_gemini_route_without_a_built_client_uses_crewai_routing_rules() -> None:
    class GeminiCompletion:  # the shape of CrewAI's class before its client is built
        __module__ = "crewai.llms.providers.gemini.completion"
        _client = None

        def __init__(self, **kwargs: Any) -> None:
            self.api_key = kwargs.get("api_key")
            self.project = kwargs.get("project")
            self.use_vertexai = kwargs.get("use_vertexai", False)

    assert struct_crewai._provider(GeminiCompletion(api_key="k"), None) == "gcp.gemini"
    assert struct_crewai._provider(GeminiCompletion(api_key="k", use_vertexai=True), None) == "gcp.vertex_ai"
    assert struct_crewai._provider(GeminiCompletion(project="p"), None) == "gcp.vertex_ai"
    # An API key wins over a project in CrewAI: the Gemini API.
    assert struct_crewai._provider(GeminiCompletion(api_key="k", project="p"), None) == "gcp.gemini"


@pytest.mark.parametrize(
    ("response", "parts"),
    [
        # Native OpenAI, Responses API: function calls with top-level arguments.
        (
            [{"id": "call_1", "name": "get_weather", "arguments": '{"city": "Paris"}'}],
            [{"type": "tool_call", "name": "get_weather", "id": "call_1", "arguments": {"city": "Paris"}}],
        ),
        # Native Bedrock, non-streaming: toolUse blocks.
        (
            [{"toolUseId": "tooluse_1", "name": "get_weather", "input": {"city": "Paris"}}],
            [{"type": "tool_call", "name": "get_weather", "id": "tooluse_1", "arguments": {"city": "Paris"}}],
        ),
        # Native Gemini: serialized Part objects; Gemini gives no call id, so none is invented.
        (
            [{"function_call": {"id": None, "name": "get_weather", "args": {"city": "Paris"}}, "text": None, "thought": None}],
            [{"type": "tool_call", "name": "get_weather", "arguments": {"city": "Paris"}}],
        ),
        # Chat-completions tool calls.
        (
            [{"id": "call_2", "type": "function", "function": {"name": "get_weather", "arguments": '{"city": "Paris"}'}}],
            [{"type": "tool_call", "name": "get_weather", "id": "call_2", "arguments": {"city": "Paris"}}],
        ),
        # A structured answer CrewAI serialized from the response model.
        ({"weather": "rainy"}, [{"type": "text", "content": '{"weather": "rainy"}'}]),
        # A list answer that is not tool calls.
        (["rainy", "windy"], [{"type": "text", "content": '["rainy", "windy"]'}]),
        ("Rainy in Paris.", [{"type": "text", "content": "Rainy in Paris."}]),
    ],
)
def test_completed_responses_of_every_provider_shape_map_to_parts(response: Any, parts: list[dict[str, Any]]) -> None:
    assert struct_crewai._response_parts(response, tool_calls=bool(parts and parts[0]["type"] == "tool_call")) == parts


@pytest.mark.parametrize("response", [{"weather": "rainy"}, [{"input": "ordinary", "answer": 42}], {"tool_calls": "ordinary"}, {"role": "reviewer", "content": "answer"}, []])
def test_a_structured_answer_is_captured_as_text(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, response: Any
) -> None:
    from crewai.events.event_bus import crewai_event_bus
    from crewai.events.types.llm_events import LLMCallCompletedEvent, LLMCallStartedEvent

    make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    llm = _OpenAI().llm()
    started = LLMCallStartedEvent(model="gpt-4.1-mini", messages=[{"role": "user", "content": "Weather?"}], call_id="c-structured")
    crewai_event_bus.emit(llm, started)
    crewai_event_bus.emit(
        llm,
        LLMCallCompletedEvent(
            model="gpt-4.1-mini", messages=[], response=response, call_type="llm_call",
            call_id="c-structured", started_event_id=started.event_id,
        ),
    )
    chat = _one(span_exporter, "chat")
    output = json.loads(chat.attributes["gen_ai.output.messages"])
    assert output[0]["parts"] == [{"type": "text", "content": json.dumps(response)}]
    # The call's one record carries the same output, structured.
    assert _call_detail(log_exporter, chat)["gen_ai.output.messages"] == output
    assert len(log_exporter.get_finished_logs()) == 1
    _assert_clean()


# ---------------------------------------------------------------------------
# Content capture — every mode explicitly
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("mode", ALL_MODES)
def test_content_follows_the_capture_mode(
    make_sdk: Any,
    span_exporter: _InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    mode: ContentCaptureMode,
) -> None:
    make_sdk(mode)
    _crew(_OpenAI().llm()).kickoff()

    events_on = mode in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    span_on = mode in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)
    agent = _one(span_exporter, "invoke_agent Weather analyst")
    first, second = sorted(_spans(span_exporter, "chat"), key=lambda s: s.start_time or 0)
    tool_span = _one(span_exporter, "execute_tool")

    assert first.attributes["gen_ai.usage.input_tokens"] == 50
    assert tool_span.attributes["gen_ai.tool.call.id"] == "call_1"

    def check(content: dict[str, Any], follow_up: dict[str, Any]) -> None:
        """The two calls' content, as span JSON or as the call's record."""
        inputs = content["gen_ai.input.messages"]
        # System messages are chat history: they stay in the input messages.
        assert [m["role"] for m in inputs] == ["system", "user"]
        assert content["gen_ai.output.messages"] == [
            {
                "role": "assistant",
                "parts": [{"type": "tool_call", "name": "get_weather", "id": "call_1", "arguments": {"city": "Paris"}}],
                "finish_reason": "tool_calls",
            }
        ]
        assert "get_weather" in json.dumps(content["gen_ai.tool.definitions"])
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
        for record, span in zip(records, (first, second)):
            assert record["gen_ai.operation.name"] == "chat"
            assert record["gen_ai.provider.name"] == "openai"
            assert record["gen_ai.request.model"] == "gpt-4.1-mini"
            assert record["gen_ai.request.temperature"] == 0.3
            assert record["gen_ai.request.max_tokens"] == 64
            assert record["gen_ai.response.id"] == span.attributes["gen_ai.response.id"]
            assert record["gen_ai.response.finish_reasons"] == list(span.attributes["gen_ai.response.finish_reasons"])
            assert record["gen_ai.usage.input_tokens"] == 50
            assert record["gen_ai.usage.cache_read.input_tokens"] == 20
            assert record["gen_ai.usage.output_tokens"] == 5
    else:
        assert log_exporter.get_finished_logs() == ()

    captured = events_on or span_on
    assert ("gen_ai.tool.call.arguments" in tool_span.attributes) == captured
    assert ("gen_ai.tool.call.result" in tool_span.attributes) == captured
    if captured:
        assert json.loads(tool_span.attributes["gen_ai.tool.call.arguments"]) == {"city": "Paris"}
        assert tool_span.attributes["gen_ai.tool.call.result"] == "14C and raining in Paris"
    assert ("gen_ai.input.messages" in agent.attributes) == captured
    assert ("gen_ai.agent.description" in agent.attributes) == captured


def test_no_content_work_without_capture_and_tool_ids_still_link(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    walked: list[Any] = []
    parsed: list[Any] = []
    serialized: list[Any] = []
    real_parts, real_arguments = struct_crewai._content_parts, struct_crewai._arguments
    monkeypatch.setattr(struct_crewai, "_content_parts", lambda content: walked.append(content) or real_parts(content))
    monkeypatch.setattr(struct_crewai, "_arguments", lambda raw: parsed.append(raw) or real_arguments(raw))
    monkeypatch.setattr(struct_crewai, "truncate_and_serialize", lambda value: serialized.append(value) or "[]")

    make_sdk(ContentCaptureMode.NONE)
    _crew(_OpenAI().llm()).kickoff()

    assert walked == []  # no message or answer text
    assert parsed == []  # neither the history's nor the answer's arguments
    assert serialized == []  # no message content built
    first, second = sorted(_spans(span_exporter, "chat"), key=lambda s: s.start_time or 0)
    assert first.attributes["struct.input.message_count"] == 2
    assert second.attributes["struct.input.message_count"] == 4
    # The answer's tool-call name and id are structural: they reach the tool span.
    assert _one(span_exporter, "execute_tool").attributes["gen_ai.tool.call.id"] == "call_1"
    assert log_exporter.get_finished_logs() == ()
    _assert_clean()


@pytest.mark.parametrize("mode", ALL_MODES)
def test_kickoff_inputs_interpolated_into_the_agent_stay_out_unless_captured(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, mode: ContentCaptureMode
) -> None:
    make_sdk(mode)
    crew = _crew(_OpenAI().llm(), tools=[], role="{topic} analyst", goal="Review invoice {invoice}")
    crew.kickoff(inputs={"topic": "Weather", "invoice": "INV-4242"})

    captured = mode != ContentCaptureMode.NONE
    agent = _one(span_exporter, "invoke_agent {topic} analyst")
    # The name is the configured role, so the span name never carries kickoff inputs.
    assert agent.attributes["gen_ai.agent.name"] == "{topic} analyst"
    if captured:
        assert agent.attributes["gen_ai.agent.description"] == "Review invoice INV-4242"
    else:
        assert "gen_ai.agent.description" not in agent.attributes
        for span in span_exporter.get_finished_spans():
            assert "INV-4242" not in span.name
            assert not any("INV-4242" in str(v) for v in span.attributes.values()), span.name
    _assert_clean()


# ---------------------------------------------------------------------------
# Owner per span and context
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.EVENT_ONLY])
def test_the_provider_call_runs_inside_the_chat_span_with_the_key_held(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter, mode: ContentCaptureMode
) -> None:
    sdk = make_sdk(mode)
    struct_openai.patch(sdk)
    api = _OpenAI()
    _crew(api.llm()).kickoff()
    assert api.suppressed_during_call == [True, True]
    # Struct's OpenAI patch underneath added no span and no record: one chat
    # span per model call, CrewAI's, and in event modes its one record.
    chats = _spans(span_exporter, "chat")
    assert len(chats) == 2
    assert all(c.instrumentation_scope is not None and c.instrumentation_scope.name == "struct-sdk-crewai" for c in chats)
    if mode == ContentCaptureMode.EVENT_ONLY:
        _one_record_per_chat(log_exporter, span_exporter)
    else:
        assert log_exporter.get_finished_logs() == ()
    _assert_clean()


def test_a_framework_that_owns_the_call_suppresses_the_chat_span(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    make_sdk()
    pair = suppress_genai_token()
    try:
        _crew(_OpenAI().llm()).kickoff()
    finally:
        reset_genai(pair)
    assert _spans(span_exporter, "chat") == []
    assert len(_spans(span_exporter, "invoke_agent")) == 2


def test_spans_inside_a_tool_nest_under_execute_tool(make_sdk: Any, span_exporter: _InMemorySpanExporter) -> None:
    sdk = make_sdk()
    tracer = sdk.get_tracer("host")

    @tool("get_weather")
    def traced_weather(city: str) -> str:
        """Current weather for a city."""
        with tracer.start_as_current_span("db query"):
            return "rainy"

    _crew(_OpenAI().llm(), tools=[traced_weather]).kickoff()
    tool_span = _one(span_exporter, "execute_tool")
    inner = _one(span_exporter, "db query")
    assert inner.parent is not None and inner.parent.span_id == tool_span.context.span_id
    _assert_clean()


# ---------------------------------------------------------------------------
# Errors and fault isolation
# ---------------------------------------------------------------------------


def test_a_failing_llm_marks_the_tree_and_re_raises(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter
) -> None:
    # The same crew with Struct's wrapper off, for the exception CrewAI raises on its own.
    struct_crewai.unpatch()
    with pytest.raises(Exception) as bare:
        _crew(_OpenAI(status_code=500).llm()).kickoff()

    make_sdk(ContentCaptureMode.EVENT_ONLY)
    with pytest.raises(Exception) as patched:
        _crew(_OpenAI(status_code=500).llm()).kickoff()

    assert type(patched.value) is type(bare.value)
    assert str(patched.value) == str(bare.value)
    assert isinstance(patched.value, openai.InternalServerError)
    chat = _spans(span_exporter, "chat")[0]
    assert chat.status.status_code == StatusCode.ERROR
    assert chat.attributes["error.type"] == "_OTHER"
    # The call's one record still carries what was sent, and the error; no output.
    _one_record_per_chat(log_exporter, span_exporter)
    detail = _call_detail(log_exporter, chat)
    assert detail["error.type"] == "_OTHER"
    assert [m["role"] for m in detail["gen_ai.input.messages"]] == ["system", "user"]
    assert "gen_ai.output.messages" not in detail
    crew = _one(span_exporter, "invoke_agent weather-crew")
    assert crew.status.status_code == StatusCode.ERROR
    ids = [s.context.span_id for s in span_exporter.get_finished_spans()]
    assert len(ids) == len(set(ids))
    _assert_clean()


def test_a_failing_tool_is_an_error_span_and_the_crew_goes_on(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    @tool("get_weather")
    def broken_weather(city: str) -> str:
        """Current weather for a city."""
        raise ValueError("weather service down")

    make_sdk()
    result = _crew(_OpenAI().llm(), tools=[broken_weather]).kickoff()
    assert "Rainy in Paris." in str(result)
    tools = _spans(span_exporter, "execute_tool")
    assert tools and all(t.status.status_code == StatusCode.ERROR for t in tools)
    assert _one(span_exporter, "invoke_agent weather-crew").status.status_code == StatusCode.OK
    _assert_clean()


@pytest.mark.parametrize("method", ["set_attribute", "set_status", "end"])
def test_broken_spans_never_break_the_crew(
    make_sdk: Any, caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch, method: str
) -> None:
    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.SPAN_AND_EVENT)
    struct_crewai.unpatch()
    real = sdk.get_tracer
    monkeypatch.setattr(
        sdk, "get_tracer", lambda name="struct-sdk": make_throwing_tracer(real(name), lambda s: ThrowingSpan(s, method))
    )
    struct_crewai.patch(sdk)

    result = _crew(_OpenAI().llm()).kickoff()
    assert "Rainy in Paris." in str(result)
    assert _loud_records(caplog) == []
    _assert_clean()


def test_events_without_ids_or_with_unknown_scopes_are_ignored(make_sdk: Any, caplog: pytest.LogCaptureFixture) -> None:
    from crewai.events.event_bus import crewai_event_bus
    from crewai.events.types.llm_events import LLMCallCompletedEvent

    caplog.set_level(logging.DEBUG)
    make_sdk()
    # An ending event whose start Struct never saw.
    crewai_event_bus.emit(
        None,
        LLMCallCompletedEvent(model="gpt-4.1-mini", messages=[], response="x", call_type="llm_call", call_id="c1", started_event_id="nope"),
    )
    assert _loud_records(caplog) == []
    _assert_clean()


def test_a_failure_end_that_names_no_open_scope_closes_its_own_crew(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    """CrewAI passes the crew as the kickoff events' source, not ``event.crew``.
    A failure event paired with another crew's start (as releases that mis-pair
    failures send it) must close the crew that emitted it, not the other one."""
    import contextvars

    from crewai.events.event_bus import crewai_event_bus
    from crewai.events.types.crew_events import (
        CrewKickoffCompletedEvent,
        CrewKickoffFailedEvent,
        CrewKickoffStartedEvent,
    )

    make_sdk()
    first, second = _crew(_OpenAI().llm(), name="first"), _crew(_OpenAI().llm(), name="second")
    # Two concurrent crews, each in its own context, as threads and tasks run them.
    contexts = {crew.name: contextvars.copy_context() for crew in (first, second)}
    starts = {}
    for crew in (first, second):
        starts[crew.name] = CrewKickoffStartedEvent(crew_name=crew.name, inputs=None)
        contexts[crew.name].run(crewai_event_bus.emit, crew, starts[crew.name])

    mispaired = CrewKickoffFailedEvent(crew_name="first", error="boom", started_event_id=starts["second"].event_id)
    contexts["first"].run(struct_crewai._observe, first, mispaired)

    assert _one(span_exporter, "invoke_agent first").status.status_code == StatusCode.ERROR
    assert _spans(span_exporter, "invoke_agent second") == []
    completed = CrewKickoffCompletedEvent(crew_name="second", output="ok", started_event_id=starts["second"].event_id)
    contexts["second"].run(struct_crewai._observe, second, completed)
    assert _one(span_exporter, "invoke_agent second").status.status_code == StatusCode.OK
    _assert_clean()


def test_started_events_crewai_does_not_pair_leave_no_state(make_sdk: Any) -> None:
    """Only CrewAI's own scope events are tracked: a ``*StartedEvent`` CrewAI never
    pairs with an end (skill discovery) must not leave a parent entry behind."""
    skill_events = pytest.importorskip("crewai.events.types.skill_events")
    from crewai.events.event_bus import crewai_event_bus

    make_sdk()
    crewai_event_bus.emit(None, skill_events.SkillDiscoveryStartedEvent(search_path=tempfile.gettempdir()))
    crewai_event_bus.emit(
        None,
        skill_events.SkillDiscoveryCompletedEvent(search_path=tempfile.gettempdir(), skills_found=0, skill_names=[], duration_ms=1.0),
    )
    _assert_clean()


@pytest.mark.asyncio
@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.SPAN_AND_EVENT])
async def test_cancelling_a_native_akickoff_mid_model_call_ends_every_span_once(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter,
    caplog: pytest.LogCaptureFixture, mode: ContentCaptureMode, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """CrewAI catches ``Exception`` only, so a cancelled ``akickoff`` emits no end
    events: Struct ends the run's spans at the kickoff boundary, re-raises the
    cancellation unchanged and leaves the surviving task's context clean."""
    caplog.set_level(logging.DEBUG)
    make_sdk(mode)
    api = _OpenAI(hang_after=0)
    llm = api.llm()
    completed = _watch_llm_completion(monkeypatch, llm)
    crew = _crew(llm)

    async def run() -> tuple[bool, Any]:
        # Cancel this task's kickoff exactly when its first model call is in flight.
        with pytest.raises(TimeoutError):
            async with asyncio.timeout(None) as deadline:

                async def arm() -> None:
                    for _ in range(1000):
                        if api.requests:
                            break
                        await asyncio.sleep(0.01)
                    deadline.reschedule(asyncio.get_running_loop().time())

                arming = asyncio.create_task(arm())
                await crew.akickoff()
        await arming
        return is_genai_suppressed(), otel_trace.get_current_span()

    try:
        suppressed, current = await run()
        assert len(api.requests) == 1  # cancelled while the first model call was in flight
        exported_at_cancel = len(span_exporter.get_finished_spans())
    finally:
        api.release.set()
    # Await actual native completion, including a worker that outlives cancellation.
    if not api.async_finished.is_set():
        assert await asyncio.to_thread(completed.wait, 5)
    assert len(span_exporter.get_finished_spans()) == exported_at_cancel
    assert suppressed is False
    assert current is otel_trace.INVALID_SPAN
    spans = span_exporter.get_finished_spans()
    ids = [s.context.span_id for s in spans]
    assert len(ids) == len(set(ids))
    names = {s.name for s in spans}
    assert {"invoke_agent weather-crew", "invoke_agent Weather analyst", "chat gpt-4.1-mini"} <= names
    for span in spans:
        assert span.status.status_code == StatusCode.ERROR, span.name
        assert span.attributes["error.type"] == "CancelledError", span.name
    if mode == ContentCaptureMode.SPAN_AND_EVENT:
        # The cancelled call's one record: its input and the error, no output.
        _one_record_per_chat(log_exporter, span_exporter)
        detail = _call_detail(log_exporter, _one(span_exporter, "chat"))
        assert detail["error.type"] == "CancelledError"
        assert [m["role"] for m in detail["gen_ai.input.messages"]] == ["system", "user"]
        assert "gen_ai.output.messages" not in detail
    else:
        assert log_exporter.get_finished_logs() == ()
    assert _loud_records(caplog) == []
    _assert_clean()


def test_an_interrupt_inside_a_sync_kickoff_ends_its_spans_and_re_raises_the_same_object(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG)
    boom = KeyboardInterrupt()

    @tool("get_weather")
    def interrupted_weather(city: str) -> str:
        """Current weather for a city."""
        raise boom

    make_sdk()
    with pytest.raises(KeyboardInterrupt) as raised:
        _crew(_OpenAI().llm(), tools=[interrupted_weather]).kickoff()

    assert raised.value is boom
    spans = span_exporter.get_finished_spans()
    ids = [s.context.span_id for s in spans]
    assert len(ids) == len(set(ids))
    for name in ("invoke_agent weather-crew", "invoke_agent Weather analyst", "execute_tool get_weather"):
        span = _one(span_exporter, name)
        assert span.status.status_code == StatusCode.ERROR
        assert span.attributes["error.type"] == "KeyboardInterrupt"
    assert _loud_records(caplog) == []
    _assert_clean()


def test_kickoff_boundaries_wrap_once_and_unpatch_restores(make_sdk: Any) -> None:
    from crewai import Agent as CrewAIAgent

    struct_crewai.unpatch()
    originals = {(cls, name): cls.__dict__[name] for cls in (Crew, CrewAIAgent) for name in ("kickoff", "akickoff")}
    sdk = make_sdk()
    for (cls, name), original in originals.items():
        assert cls.__dict__[name] is not original
        assert getattr(cls.__dict__[name], "__struct_wrapped__", False)
    struct_crewai.patch(sdk)
    struct_crewai.unpatch()
    for (cls, name), original in originals.items():
        assert cls.__dict__[name] is original


# ---------------------------------------------------------------------------
# Activation, lifecycle and serving model
# ---------------------------------------------------------------------------


def test_patch_wraps_once_and_unpatch_restores(make_sdk: Any) -> None:
    from crewai.events.event_bus import CrewAIEventsBus

    struct_crewai.unpatch()
    original = CrewAIEventsBus.emit
    sdk = make_sdk()
    wrapped = CrewAIEventsBus.emit
    assert wrapped is not original
    struct_crewai.patch(sdk)
    assert CrewAIEventsBus.emit is wrapped
    struct_crewai.unpatch()
    assert CrewAIEventsBus.emit is original


def test_older_crewai_releases_are_left_alone(make_sdk: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    from crewai.events.event_bus import CrewAIEventsBus

    struct_crewai.unpatch()
    original = CrewAIEventsBus.emit
    monkeypatch.setattr(struct_crewai, "_crewai_version", lambda: (1, 15, 12))
    make_sdk()
    assert CrewAIEventsBus.emit is original


def test_struct_init_auto_instruments_crewai() -> None:
    from crewai.events.event_bus import CrewAIEventsBus

    _patched_integrations.clear()
    struct_crewai.unpatch()
    sdk = StructSDK()
    sdk.init(ingest_key="pk-test-key", endpoint="http://localhost:4318", content_capture=ContentCaptureMode.NONE)
    assert "crewai" in _patched_integrations
    assert getattr(CrewAIEventsBus.emit, "__struct_wrapped__", False)


@pytest.mark.asyncio
async def test_concurrent_async_kickoffs_keep_their_own_trees(
    make_sdk: Any, span_exporter: _InMemorySpanExporter
) -> None:
    sdk = make_sdk()

    async def one(session: str) -> None:
        async with sdk.agent(name=f"outer-{session}", session_id=session):
            await _crew(_OpenAI().llm(), name=f"crew-{session}").kickoff_async()

    await asyncio.gather(*(one(f"s{i}") for i in range(3)))

    crews = {s.context.span_id: s for s in _spans(span_exporter, "invoke_agent crew-")}
    assert len(crews) == 3
    agents = {s.context.span_id: s for s in _spans(span_exporter, "invoke_agent Weather analyst")}
    for agent in agents.values():
        assert agent.parent is not None
        crew = crews[agent.parent.span_id]
        assert agent.attributes["gen_ai.conversation.id"] == crew.attributes["gen_ai.conversation.id"]
    for span in _spans(span_exporter, "chat") + _spans(span_exporter, "execute_tool"):
        assert span.parent is not None and span.parent.span_id in agents
    assert struct_crewai._open_state() == {}


@pytest.mark.asyncio
async def test_sse_endpoint_disconnect_mid_stream(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter,
    caplog: pytest.LogCaptureFixture, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A real mid-stream disconnect: the client goes away after the first event,
    while the endpoint's second crew is waiting on its model."""
    import anyio
    from fastapi import FastAPI
    from fastapi.responses import StreamingResponse

    from tests.asgi_disconnect import stream_until_disconnect

    caplog.set_level(logging.DEBUG)
    sdk = make_sdk(ContentCaptureMode.EVENT_ONLY)
    app = FastAPI()
    finished: list[bool] = []
    blocked = _OpenAI(hang_after=0)
    blocked_llm = blocked.llm()
    completed = _watch_llm_completion(monkeypatch, blocked_llm)

    @app.get("/chat")
    async def chat() -> StreamingResponse:
        async def events() -> AsyncIterator[str]:
            async with sdk.agent(name="support", session_id="sse-1"):
                result = await _crew(_OpenAI().llm()).akickoff()
                pending = asyncio.create_task(_crew(blocked_llm).akickoff())
                try:
                    assert await asyncio.to_thread(blocked.entered.wait, 5)
                    yield f"data: {result}\n\n"
                    result = await pending
                    yield f"data: {result}\n\n"
                finally:
                    pending.cancel()
                    with anyio.CancelScope(shield=True):
                        try:
                            await pending
                        except asyncio.CancelledError:
                            pass

            finished.append(True)

        return StreamingResponse(events(), media_type="text/event-stream")

    try:
        sent = await stream_until_disconnect(app, "/chat", chunks_before_disconnect=1)
        requests_at_disconnect = len(blocked.requests)
    finally:
        blocked.release.set()
    assert requests_at_disconnect == 1, "disconnect must interrupt the second provider request"
    if not blocked.async_finished.is_set():
        assert await asyncio.to_thread(completed.wait, 5)

    assert sent == 1 and finished == []  # the endpoint never finished: the disconnect was mid-run
    spans = span_exporter.get_finished_spans()
    ids = [s.context.span_id for s in spans]
    assert len(ids) == len(set(ids))
    crews = _spans(span_exporter, "invoke_agent weather-crew")
    assert len(crews) == 2
    assert crews[0].status.status_code == StatusCode.OK
    cancelled = [s for s in spans if s.attributes.get("error.type") == "CancelledError"]
    assert any(s.name == "invoke_agent weather-crew" for s in cancelled)
    assert _one(span_exporter, "invoke_agent support").attributes["gen_ai.conversation.id"] == "sse-1"
    for span in spans:
        assert span.attributes.get("gen_ai.conversation.id") == "sse-1", span.name
    _one_record_per_chat(log_exporter, span_exporter)
    assert _loud_records(caplog) == []
    _assert_clean()


@pytest.mark.parametrize("native", [False, True])
def test_mistral_uses_the_published_provider_name(native: bool) -> None:
    class Mistral:
        __module__ = "crewai.llms.providers.mistral.completion" if native else "app.custom_llm"
        provider = "mistral"
        model = "mistral-small"

    assert struct_crewai._provider(Mistral(), None) == "mistral"


def test_failed_span_creation_leaves_no_run_bookkeeping(
    make_sdk: Any, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    make_sdk()

    def broken(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("telemetry start unavailable")

    monkeypatch.setattr(struct_crewai._tracer, "start_span", broken)
    assert "Rainy in Paris." in str(_crew(_OpenAI().llm()).kickoff())
    assert _loud_records(caplog) == []
    _assert_clean()


def test_late_terminal_event_from_a_closed_run_cannot_close_a_reused_crew(
    make_sdk: Any, span_exporter: _InMemorySpanExporter, caplog: pytest.LogCaptureFixture
) -> None:
    import contextvars
    from crewai.events.event_bus import crewai_event_bus
    from crewai.events.types.crew_events import CrewKickoffCompletedEvent, CrewKickoffFailedEvent, CrewKickoffStartedEvent

    make_sdk()
    crew = _crew(_OpenAI().llm())
    current, abandoned = contextvars.copy_context(), contextvars.copy_context()
    frame = struct_crewai._Frame()
    frame.closed = True
    abandoned.run(struct_crewai._run_frame.set, frame)
    started = CrewKickoffStartedEvent(crew_name=crew.name, inputs=None)
    current.run(crewai_event_bus.emit, crew, started)
    stale = CrewKickoffFailedEvent(crew_name=crew.name, error="old run", started_event_id="ended-old-run")
    abandoned.run(struct_crewai._observe, crew, stale)
    assert not span_exporter.get_finished_spans()
    completed = CrewKickoffCompletedEvent(crew_name=crew.name, output="ok", started_event_id=started.event_id)
    current.run(struct_crewai._observe, crew, completed)
    assert _one(span_exporter, "invoke_agent weather-crew").status.status_code == StatusCode.OK
    assert _loud_records(caplog) == []
    _assert_clean()
