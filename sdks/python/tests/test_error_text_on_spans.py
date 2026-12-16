"""a failed span carries the error's text (message, stack trace, status
description) only in span-content modes; otherwise only its type. Error text can quote the
prompt, a tool's arguments or the answer, so it goes where message content goes.

Drives the real anthropic and openai clients over ``httpx.MockTransport`` with a provider
error whose message echoes the prompt, and ``struct.agent()`` / ``struct.tool()`` scopes that
raise.
"""

from __future__ import annotations

import json
from typing import Iterator

import anthropic
import httpx
import openai
import pytest
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.trace import StatusCode

import struct_sdk.anthropic as struct_anthropic
import struct_sdk.openai as struct_openai
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations

SECRET = "SECRET PROMPT TEXT"
TEXT_OFF = [ContentCaptureMode.NONE, ContentCaptureMode.EVENT_ONLY]
TEXT_ON = [ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT]


def _restore() -> None:
    struct_anthropic.unpatch()
    struct_openai.unpatch()
    _patched_integrations.clear()


@pytest.fixture(autouse=True)
def _clean_patches() -> Iterator[None]:
    _restore()
    yield
    _restore()


@pytest.fixture()
def spans() -> InMemorySpanExporter:
    return InMemorySpanExporter()


def _sdk(spans: InMemorySpanExporter, mode: ContentCaptureMode) -> StructSDK:
    _restore()
    sdk = StructSDK()
    sdk.init(ingest_key="pk-test-key", service_name="test-agent", endpoint="http://localhost:4318", content_capture=mode)
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(spans))  # type: ignore[union-attr]
    return sdk


def _anthropic_client() -> anthropic.Anthropic:
    def handler(request: httpx.Request) -> httpx.Response:
        error = {"type": "invalid_request_error", "message": f"prompt too long: {SECRET}"}
        return httpx.Response(400, json={"type": "error", "error": error})

    return anthropic.Anthropic(api_key="test", max_retries=0, http_client=httpx.Client(transport=httpx.MockTransport(handler)))


def _openai_client() -> openai.OpenAI:
    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(400, json={"error": {"message": f"bad input: {SECRET}"}})

    return openai.OpenAI(api_key="sk-test-not-real", max_retries=0, http_client=httpx.Client(transport=httpx.MockTransport(handler)))


def _text_of(span: ReadableSpan) -> str:
    events = [dict(e.attributes or {}) for e in span.events]
    return json.dumps({"status": span.status.description, "events": events}, default=str)


def _assert_type_only(span: ReadableSpan, error_type: str) -> None:
    assert span.status.status_code == StatusCode.ERROR, span.name
    assert span.attributes is not None and span.attributes["error.type"] == error_type
    assert span.status.description == error_type
    [event] = [e for e in span.events if e.name == "exception"]
    assert set(event.attributes or {}) == {"exception.type"}
    assert SECRET not in _text_of(span)


def _assert_full_text(span: ReadableSpan) -> None:
    assert span.status.status_code == StatusCode.ERROR, span.name
    assert SECRET in (span.status.description or "")
    [event] = [e for e in span.events if e.name == "exception"]
    attributes = dict(event.attributes or {})
    assert SECRET in str(attributes["exception.message"])
    assert "Traceback" in str(attributes["exception.stacktrace"])


def _run_agent_with_anthropic(sdk: StructSDK) -> None:
    client = _anthropic_client()
    with pytest.raises(anthropic.BadRequestError):
        with sdk.agent(name="checkout"):
            client.messages.create(model="claude-opus-5-5", max_tokens=10, messages=[{"role": "user", "content": SECRET}])


@pytest.mark.parametrize("mode", TEXT_OFF)
def test_outside_span_content_modes_failed_spans_carry_the_error_type_only(
    spans: InMemorySpanExporter, mode: ContentCaptureMode
) -> None:
    _run_agent_with_anthropic(_sdk(spans, mode))
    by_name = {s.name: s for s in spans.get_finished_spans()}
    _assert_type_only(by_name["chat claude-opus-5-5"], "BadRequestError")
    _assert_type_only(by_name["invoke_agent checkout"], "BadRequestError")


@pytest.mark.parametrize("mode", TEXT_ON)
def test_span_content_modes_keep_the_error_text(spans: InMemorySpanExporter, mode: ContentCaptureMode) -> None:
    _run_agent_with_anthropic(_sdk(spans, mode))
    for span in spans.get_finished_spans():
        _assert_full_text(span)


@pytest.mark.parametrize("mode", TEXT_OFF)
def test_an_openai_error_keeps_its_text_off_the_chat_span(spans: InMemorySpanExporter, mode: ContentCaptureMode) -> None:
    _sdk(spans, mode)
    with pytest.raises(openai.BadRequestError):
        _openai_client().responses.create(model="gpt-5.5", input=SECRET)
    [span] = spans.get_finished_spans()
    _assert_type_only(span, "BadRequestError")


@pytest.mark.parametrize("mode", TEXT_OFF)
def test_a_failed_tool_scope_carries_the_error_type_only(spans: InMemorySpanExporter, mode: ContentCaptureMode) -> None:
    sdk = _sdk(spans, mode)
    with pytest.raises(LookupError):
        with sdk.tool(name="lookup_order"):
            raise LookupError(f"no order for {SECRET}")
    [span] = spans.get_finished_spans()
    _assert_type_only(span, "LookupError")


@pytest.mark.parametrize("mode", [ContentCaptureMode.NONE, ContentCaptureMode.SPAN_ONLY])
def test_an_unreadable_class_name_never_replaces_the_hosts_exception(
    spans: InMemorySpanExporter, mode: ContentCaptureMode
) -> None:
    """Reading ``type(exc).__name__`` can raise (a hostile metaclass): the agent and tool
    scopes still end their spans and the host gets its own exception."""

    class HostileMeta(type):
        def __getattribute__(cls, name: str) -> object:
            if name == "__name__":
                raise ValueError("no name")
            return super().__getattribute__(name)

    class Unnamed(Exception, metaclass=HostileMeta):
        pass

    sdk = _sdk(spans, mode)
    error = Unnamed()
    with pytest.raises(Unnamed) as raised:
        with sdk.agent(name="hostile"):
            with sdk.tool(name="lookup"):
                raise error
    assert raised.value is error
    by_name = {s.name: s for s in spans.get_finished_spans()}
    for name in ("invoke_agent hostile", "execute_tool lookup"):
        span = by_name[name]
        assert span.status.status_code == StatusCode.ERROR, name
        assert span.attributes is not None and span.attributes["error.type"] == "_OTHER", name


def test_a_hostile_str_never_replaces_the_hosts_exception(spans: InMemorySpanExporter) -> None:
    """In span-content modes the text is read with ``str(exc)``: a ``__str__`` that raises
    leaves the span without it, and the host still sees its own exception."""

    class Hostile(Exception):
        def __str__(self) -> str:
            raise KeyboardInterrupt

    sdk = _sdk(spans, ContentCaptureMode.SPAN_ONLY)
    with pytest.raises(Hostile):
        with sdk.agent(name="hostile"):
            raise Hostile()
    [span] = spans.get_finished_spans()
    assert span.status.status_code == StatusCode.ERROR
    assert span.attributes is not None and span.attributes["error.type"] == "Hostile"
