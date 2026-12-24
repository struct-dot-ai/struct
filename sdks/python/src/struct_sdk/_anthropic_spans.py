"""One record per Anthropic call when the ``anthropic`` package traces it too.

From 1.14.0 the package makes an OpenTelemetry span for each API call, next to the ``chat`` span that
Struct or a framework makes for it. Sending both would count the call and its tokens twice. Struct's
processors pair the two and send one span: the ``chat`` span, with the package's token counts, its
other fields and its ID. The HTTP request, the log lines and the services that the call's context
reached name the package's span as their parent, so its ID keeps them attached.

Only what Struct sends changes: the app's other exporters get both spans as they were made. A call
that no ``chat`` span covers, such as ``messages.parse()``, keeps the package's span.
"""

from __future__ import annotations

import os
from typing import Any, Optional

from opentelemetry import context as otel_context
from opentelemetry import trace
from opentelemetry.context import Context
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace import Span as SdkSpan
from opentelemetry.trace import SpanContext, StatusCode

PACKAGE_SCOPE = "com.anthropic.sdk.python"
"""The package's instrumentation scope. A platform client adds the platform after it."""

_OPERATION = "gen_ai.operation.name"
_MODEL = "gen_ai.request.model"
_USAGE = "gen_ai.usage."
_WEB_REQUEST = frozenset({"http.request.method", "http.response.status_code", "http.route"})
"""Left to the HTTP client's own span: Struct counts web requests by these fields."""
_COVERING_SPAN = otel_context.create_key("struct.covering_chat_span")
_MAX_OPEN_SPANS = 8192
"""A span that never ends would hold its call for good. Past this many, the oldest call is split. The
send queue holds more than this, so a shutdown can queue every call that waits."""


class _Call:
    """One call's two spans, each the live span until it ends. The second to end sends the call.

    ``list.pop`` is atomic, so two threads never both send. A stream's finalizer or a forked child
    can end a span at any point, where a lock could already be held.
    """

    def __init__(self, chat: Any, package: Any) -> None:
        self.chat: Any = chat
        self.package: Any = package
        self._chat_processor: Any = None
        self._package_processor: Any = None
        self._ends = [True, False]
        same_trace = chat.context.trace_id == package.context.trace_id
        # Leaving its trace would take the chat span away from its parent.
        self.context: SpanContext = package.context if same_trace or chat.parent is None else chat.context
        self.parent = chat.parent if same_trace or chat.parent is not None else package.parent

    def failed(self) -> bool:
        return self._package_processor is not None and self.package.status.status_code is StatusCode.ERROR

    def split(self, parent: Optional[SpanContext] = None) -> None:
        """Send the two spans as two records, each when it ends. ``parent`` replaces the ended one's."""
        for span, processor in ((self.chat, self._chat_processor), (self.package, self._package_processor)):
            _calls.pop(span.context.span_id, None)
            if processor is not None and self._is_second_end():
                processor.enqueue_call(_copy(span, parent=parent) if parent else span)

    def end_package(self, span: ReadableSpan, processor: Any) -> None:
        self.package, self._package_processor = span, processor
        if self._is_second_end():
            self._send()

    def end_chat(self, span: ReadableSpan, processor: Any) -> None:
        self.chat, self._chat_processor = span, processor
        if self._is_second_end():
            self._send()

    def release(self, shutdown: bool) -> None:
        if self._chat_processor is not None:
            if (shutdown or _answered(self.chat)) and self._is_second_end():
                self._send()
        elif shutdown and self._package_processor is not None and self._is_second_end():
            self._package_processor.enqueue_call(self.package)

    def _is_second_end(self) -> bool:
        try:
            return self._ends.pop()
        except IndexError:
            return False

    def _send(self) -> None:
        """Queue the merged span or, if it can't be made, the two spans as they are."""
        try:
            merged = self._merged()
        except Exception:
            from struct_sdk.core import _suppressed

            _suppressed("anthropic_spans.merge")
            _calls.pop(self.package.context.span_id, None)
            self._chat_processor.enqueue_call(self.chat)
            if self._package_processor is not None:
                self._package_processor.enqueue_call(self.package)
        else:
            self._chat_processor.enqueue_call(merged)

    def _merged(self) -> ReadableSpan:
        from struct_sdk._operation_details import CONTENT_KEYS

        chat, package = self.chat, self.package
        taken = {
            key: value
            for key, value in package.attributes.items()
            if key not in CONTENT_KEYS and key not in _WEB_REQUEST and not key.startswith("url.")
        }
        usage = {key: value for key, value in taken.items() if key.startswith(_USAGE)}
        if f"{_USAGE}cache_write.input_tokens" in usage:
            usage[f"{_USAGE}cache_creation.input_tokens"] = usage[f"{_USAGE}cache_write.input_tokens"]
        failed = [span.status for span in (chat, package) if span.status.status_code is StatusCode.ERROR]
        return _copy(
            chat,
            context=self.context,
            parent=self.parent,
            attributes={**taken, **chat.attributes, **usage},
            events=(*chat.events, *package.events),
            links=(*chat.links, *package.links),
            status=failed[0] if failed else chat.status,
            end_time=chat.end_time if _answered(chat) else max(chat.end_time, package.end_time or 0),
        )


_calls: dict[int, _Call] = {}
"""The calls with a span still open, by the ID of each open span."""

if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_calls.clear)


def covered_by(chat: Any, context: Optional[Context] = None) -> Context:
    """``context`` with ``chat`` as the span that covers the Anthropic call made in it, for a caller
    that does not make ``chat`` the current span."""
    return otel_context.set_value(_COVERING_SPAN, chat, context)


def started(span: Any) -> None:
    """Pair a model call's package span, as it starts, with the ``chat`` span that covers the call: the
    one ``covered_by`` named, or the current span."""
    scope = span.instrumentation_scope
    if scope is None or not scope.name.startswith(PACKAGE_SCOPE) or span.attributes.get(_OPERATION) != "chat":
        return
    for owner in (otel_context.get_value(_COVERING_SPAN), trace.get_current_span()):
        chat: Any = getattr(owner, "_span", owner)  # pydantic-ai's spans are wrapped
        if not _covers(chat, span):
            continue
        call = _Call(chat, span)
        earlier = _calls.setdefault(chat.context.span_id, call)
        if earlier is not call:
            if not earlier.failed():
                continue
            # The next attempt under one chat span takes its place, so the failed one is sent under that.
            earlier.split(parent=call.context)
            _calls[chat.context.span_id] = call
        _calls[span.context.span_id] = call
        while len(_calls) > _MAX_OPEN_SPANS:
            next(iter(_calls.copy().values())).split()
        return


def ended(span: ReadableSpan, processor: Any) -> bool:
    """Take the end of one of a call's two spans. False for any other span, which is sent as it is."""
    call = _calls.pop(span.context.span_id, None)
    if call is None:
        return False
    if span.context.span_id == call.package.context.span_id:
        call.end_package(span, processor)
    elif _names_model(span, call.package):
        call.end_chat(span, processor)
    else:
        call.split()
        return False
    return True


def release(*, shutdown: bool) -> None:
    """Queue the calls that wait for a span still open: at a flush those whose ``chat`` span has its
    answer, and at shutdown whichever span ended."""
    for call in _calls.copy().values():
        call.release(shutdown)


def sent_context(span: Any) -> SpanContext:
    """The IDs that Struct receives ``span`` under."""
    context = span.get_span_context()
    call = _calls.get(context.span_id)
    return context if call is None or not _names_model(span, call.package) else call.context


def _copy(span: Any, **changes: Any) -> ReadableSpan:
    fields = ("name", "context", "parent", "resource", "attributes", "events", "links", "kind", "status",
              "start_time", "end_time", "instrumentation_scope")
    return ReadableSpan(**{**{field: getattr(span, field) for field in fields}, **changes})


def _covers(chat: Any, package: Any) -> bool:
    if not isinstance(chat, SdkSpan) or not chat.is_recording():
        return False
    return (
        (chat.attributes or {}).get(_OPERATION) == "chat"
        and _names_model(chat, package)
        and chat.context.trace_flags.sampled
        and package.context.trace_flags.sampled
        and _reaches_struct(chat)
    )


def _names_model(chat: Any, package: Any) -> bool:
    """AG2 names no model until the response names one. pydantic-ai's fallback model names all of its
    models until one answers."""
    named = chat.attributes.get(_MODEL)
    if named is None or named == package.attributes.get("gen_ai.response.model"):
        return True
    return package.attributes.get(_MODEL) in str(named).replace("fallback:", "").split(",")


def _reaches_struct(span: Any) -> bool:
    from struct_sdk.core import _StructBatchSpanProcessor

    processors = getattr(getattr(span, "_span_processor", None), "_span_processors", ())
    return any(isinstance(getattr(p, "_inner", p), _StructBatchSpanProcessor) for p in processors)


def _answered(chat: Any) -> bool:
    """The chat span saw its call's outcome. A raw response is read after its span has ended."""
    return f"{_USAGE}output_tokens" in chat.attributes or chat.status.status_code is StatusCode.ERROR
