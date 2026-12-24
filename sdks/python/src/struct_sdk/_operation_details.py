"""Message content as OTel's per-call ``gen_ai.client.inference.operation.details`` event.

Anthropic, OpenAI and LangChain build a model call's content once (``gen_ai.input.messages``,
``gen_ai.output.messages``, ``gen_ai.system_instructions``,
``gen_ai.tool.definitions``) and hand each attribute to :func:`record_content`.
The content mode decides where it goes:

- span modes (``span_only``, ``span_and_event``): on the ``chat`` span, as a capped
  JSON string, as before;
- event modes (``event_only``, ``span_and_event``): onto the ``chat`` span object
  itself (a private attribute, never exported). When that span ends,
  :class:`OperationDetailsProcessor` writes ONE
  log record for the call: linked to the span, severity DEBUG, with the
  span's provider, models, response id, finish reasons, usage, ``error.type`` and
  session, and the content as structured values (the conventions require structured
  content on events).

This replaces the deprecated one-record-per-message events (``gen_ai.user.message``
... ``gen_ai.choice``). pydantic-ai's content attributes reach the same place from
Struct's guarded tracer. Nothing here may fault the host's call.
"""

from __future__ import annotations

import json
import logging
import os
import threading
import weakref
from typing import Any, Optional

from opentelemetry.sdk.trace import Span as SdkSpan
from opentelemetry.sdk.trace import SpanProcessor
from opentelemetry.trace import NonRecordingSpan, StatusCode, set_span_in_context

from struct_sdk._anthropic_spans import sent_context
from struct_sdk._genai_content import truncate_and_serialize
from struct_sdk.core import _contain_logged

logger = logging.getLogger("struct_sdk._operation_details")

OPERATION_DETAILS_EVENT = "gen_ai.client.inference.operation.details"

CONTENT_KEYS = frozenset({
    "gen_ai.input.messages",
    "gen_ai.output.messages",
    "gen_ai.system_instructions",
    "gen_ai.tool.definitions",
})

# Span attributes copied onto the event (the convention's non-content attributes).
_SPAN_KEYS = (
    "gen_ai.operation.name",
    "gen_ai.provider.name",
    "gen_ai.request.model",
    "gen_ai.response.model",
    "gen_ai.response.id",
    "gen_ai.response.finish_reasons",
    "gen_ai.conversation.id",
    "gen_ai.request.max_tokens",
    "gen_ai.request.temperature",
    "gen_ai.request.top_p",
    "gen_ai.request.top_k",
    "gen_ai.request.stop_sequences",
    "gen_ai.request.frequency_penalty",
    "gen_ai.request.presence_penalty",
    "gen_ai.output.type",
    "server.address",
    "server.port",
    "error.type",
)
_USAGE_PREFIX = "gen_ai.usage."

# A call's content lives on its own span object until the span ends, under this
# private attribute (state about spans Struct creates lives on them; nothing global
# holds content). It goes when the span goes: no eviction, no fork or shutdown cleanup.
_CONTENT_ATTR = "_struct_operation_details"
_lock = threading.Lock()  # buffering vs. the span's end, which may run on another thread


def _reset_after_fork() -> None:
    """A forked child gets a fresh lock: one another thread held at fork time would
    otherwise stay locked in the child and hang its next model call."""
    global _lock
    _lock = threading.Lock()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_reset_after_fork)

# opentelemetry-sdk 1.40+ hands processors the live span at ``_on_ending``, before
# ``on_end`` gets a read-only copy. Older SDKs (the floor is 1.27) only call
# ``on_end``, so there a weak index from span id to the live span (spans only,
# never content) lets the processor find it.
def _log_record_has_event_name() -> bool:
    import inspect

    from struct_sdk._otel_logs import LogRecord

    try:
        return "event_name" in inspect.signature(LogRecord.__init__).parameters
    except (TypeError, ValueError):
        return False


# opentelemetry-sdk releases before LogRecord took ``event_name`` export only body and attributes.
_LOG_RECORD_HAS_EVENT_NAME = _log_record_has_event_name()
_ENDING_HOOK = "_on_ending" in getattr(getattr(SdkSpan.end, "__code__", None), "co_names", ())
_live_spans: "weakref.WeakValueDictionary[tuple[int, int], Any]" = weakref.WeakValueDictionary()


def _span_key(span: Any) -> Optional[tuple[int, int]]:
    context = span.get_span_context()
    if not context or not context.is_valid:
        return None
    return (context.trace_id, context.span_id)


_INT64_MIN, _INT64_MAX = -(2**63), 2**63 - 1


def _encodable(value: Any) -> Any:
    """``value`` with what an OTLP AnyValue cannot hold made lossless: an integer
    outside int64 becomes its decimal string, a string with a lone surrogate its
    JSON escape. Nulls stay."""
    if isinstance(value, bool) or value is None or isinstance(value, float):
        return value
    if isinstance(value, int):
        return value if _INT64_MIN <= value <= _INT64_MAX else str(value)
    if isinstance(value, str):
        try:
            value.encode("utf-8")
        except UnicodeEncodeError:
            return json.dumps(value)[1:-1]
        return value
    if isinstance(value, list):
        return [_encodable(item) for item in value]
    if isinstance(value, dict):
        # Escaping a key could merge it with a key already spelled that way: keep such
        # an object whole, as escaped JSON text (the messages around it stay structured).
        if any(isinstance(k, str) and _encodable(k) != k for k in value):
            return json.dumps(value)
        return {k if isinstance(k, str) else str(k): _encodable(v) for k, v in value.items()}
    return value


def _structured(value: Any) -> Any:
    """``value`` (a JSON string or a structure) as plain lists, dicts and scalars,
    capped like span content (16,384 characters per message-part field or top-level
    system content; 128 KiB per attribute, including tool definitions; valid JSON)
    and encodable as OTLP AnyValues (``_encodable``). ``null`` values are kept: tool
    arguments and schemas carry them, and the OTel log encoder accepts them."""
    if isinstance(value, str):
        value = json.loads(value)
    structured = _encodable(json.loads(truncate_and_serialize(value)))
    # Encoding can grow a value (a large integer becomes a quoted string): cap again.
    return json.loads(truncate_and_serialize(structured))


def _sdk_span(span: Any) -> Any:
    """The OTel SDK span under Struct's pydantic-ai guard, or ``span`` itself."""
    return getattr(span, "_span", span)


def buffer_content(span: Any, key: str, value: Any) -> None:
    """Keep ``value`` on the span for the call's ``operation.details`` event."""

    def buffer() -> None:
        target = _sdk_span(span)
        # A sampled-out (non-recording) span never reaches a processor: nothing to keep.
        if value is None or not target.is_recording():
            return
        structured = _structured(value)
        with _lock:
            content = getattr(target, _CONTENT_ATTR, None)
            if content is None:
                content = {}
                setattr(target, _CONTENT_ATTR, content)
                if not _ENDING_HOOK:
                    span_key = _span_key(target)
                    if span_key is not None:
                        _live_spans[span_key] = target
            content[key] = structured

    _contain_logged(buffer, site="operation_details.buffer")


def _take_content(live_span: Any) -> Optional[dict[str, Any]]:
    with _lock:
        content = getattr(live_span, _CONTENT_ATTR, None)
        if content is not None:
            setattr(live_span, _CONTENT_ATTR, None)
        return content


def record_content(sdk: Any, span: Any, key: str, value: Any) -> None:
    """Route one content attribute of a model call by the content mode.

    ``value`` is the capped JSON string the span would carry, or the structure."""
    if value is None:
        return
    if sdk.emit_span_content:
        _contain_logged(
            lambda: span.set_attribute(key, value if isinstance(value, str) else truncate_and_serialize(value)),
            site="operation_details.span_content",
        )
    if sdk.emit_events:
        buffer_content(span, key, value)


class OperationDetailsProcessor(SpanProcessor):
    """Writes a call's ``operation.details`` event when its span ends.

    Only spans carrying content produce an event; content is kept only in event
    modes. Runs inside the OTel SDK's span end, so nothing may escape."""

    def __init__(self, sdk: Any) -> None:
        self._sdk = sdk

    def on_start(self, span: Any, parent_context: Any = None) -> None:
        pass

    def _on_ending(self, span: Any) -> None:
        # The live span, ended (end time and status final), before on_end's copy.
        # Only a span buffer_content() kept content on has a record to write.
        if _ENDING_HOOK and getattr(span, _CONTENT_ATTR, None) is not None:
            _contain_logged(lambda: self._emit(span, _take_content(span)), site="operation_details.emit")

    def on_end(self, span: Any) -> None:
        if _ENDING_HOOK or not _live_spans:
            return

        def emit() -> None:
            span_key = _span_key(span)
            live = _live_spans.pop(span_key, None) if span_key is not None else None
            if live is not None:
                self._emit(span, _take_content(live))

        _contain_logged(emit, site="operation_details.emit")

    def _emit(self, span: Any, content: Optional[dict[str, Any]]) -> None:
        # A record needs the call's messages: tool definitions alone (a failed
        # pydantic-ai request, whose messages pydantic-ai never wrote) say nothing.
        if not content or not self._sdk.emit_events or not (
            "gen_ai.input.messages" in content or "gen_ai.output.messages" in content
        ):
            return
        from struct_sdk._otel_logs import LogRecord, SeverityNumber

        span_attributes = dict(span.attributes or {})
        attributes: dict[str, Any] = {"event.name": OPERATION_DETAILS_EVENT}
        for key in _SPAN_KEYS:
            if key in span_attributes:
                value = span_attributes[key]
                attributes[key] = list(value) if isinstance(value, tuple) else value
        for key, value in span_attributes.items():
            if key.startswith(_USAGE_PREFIX):
                attributes[key] = value
        attributes.setdefault("gen_ai.operation.name", "chat")
        status = getattr(span, "status", None)
        if status is not None and status.status_code == StatusCode.ERROR:
            attributes.setdefault("error.type", _error_type(span, status))
        attributes.update(content)

        record: dict[str, Any] = {
            "timestamp": span.end_time,
            "context": set_span_in_context(NonRecordingSpan(sent_context(span))),
            "severity_text": "DEBUG",
            "severity_number": SeverityNumber.DEBUG,
            "body": OPERATION_DETAILS_EVENT,  # Struct's readers match the body
            "attributes": attributes,
        }
        if _LOG_RECORD_HAS_EVENT_NAME:  # the OTLP event name the conventions require
            record["event_name"] = OPERATION_DETAILS_EVENT
        self._sdk.get_logger("struct-sdk").emit(LogRecord(**record))

    def shutdown(self) -> None:
        pass

    def force_flush(self, timeout_millis: int = 30000) -> bool:
        return True


def _error_type(span: Any, status: Any) -> str:
    """The exception type recorded on the span, else ``_OTHER`` (the convention's
    fallback when the error class is unknown)."""
    for event in reversed(getattr(span, "events", None) or ()):
        if event.name == "exception":
            error_type = (event.attributes or {}).get("exception.type")
            if error_type:
                return str(error_type)
    return "_OTHER"
