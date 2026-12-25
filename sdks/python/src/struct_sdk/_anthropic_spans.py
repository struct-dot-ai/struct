"""Counts an Anthropic call once when the ``anthropic`` package traces it too.

From 1.14.0 the package makes an OpenTelemetry span for each API call, next to the ``chat`` span that
Struct or a framework makes for it. Struct gets both, each when it ends and under its own ID. It counts
model calls and tokens by their labels, so only one of the two keeps those: the ``chat`` span, with the
package's token counts if that span ended first.

A ``chat`` span can end without the counts of an answer that is still being read, because the app reads a
raw response later or a framework leaves a stream early. The package's span then keeps the labels. So does
one that failed before a framework went on to its next model: the ``chat`` span has only the outcome.

Nothing waits for the other span. If the app shuts down between the two, the open one goes out as it is.
Only what Struct sends changes: the app's other exporters get both spans as they were made. A call that
no ``chat`` span covers, such as ``messages.parse()``, keeps the package's span as it is.
"""

from __future__ import annotations

import copy
import itertools
import os
import time
from typing import Any, Iterator, Optional
from weakref import WeakValueDictionary

from opentelemetry import trace
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace import Span as SdkSpan
from opentelemetry.trace import StatusCode

PACKAGE_SCOPE = "com.anthropic.sdk.python"
"""The package's instrumentation scope. A platform client adds the platform after it."""

_OPERATION = "gen_ai.operation.name"
_PROVIDER = "gen_ai.provider.name"
_MODEL = "gen_ai.request.model"
_SESSION = "gen_ai.conversation.id"
_RESPONSE_ID = "gen_ai.response.id"
_USAGE = "gen_ai.usage."
_INPUT = "gen_ai.usage.input_tokens"
_COUNTED_BY = frozenset({_OPERATION, _PROVIDER, _MODEL, "gen_ai.response.model"})
_CALL = "_struct_anthropic_call"
_MADE_FROM = "_struct_anthropic_made_from"
_RECORD = "_struct_anthropic_record"


class _Call:
    """What a ``chat`` span and the package's spans under it need from each other. The live spans hold
    it, so it goes when they do.

    Two threads can end them at once, and a finalizer can end one at any point, where a lock could
    already be held. ``dict.pop`` is atomic, so a package span's counts go out on one record only.
    """

    def __init__(self, chat: Any) -> None:
        self.session = chat.attributes.get(_SESSION)
        self.several_models = "," in str(chat.attributes.get(_MODEL))
        self.failed_try = False
        self.own: Optional[dict[str, int]] = None  # the chat span's own counts, once it has ended
        self.inputs: dict[int, int] = {}  # the input tokens of each package span, in the order they ended
        self.answers: dict[int, tuple[dict[str, int], Any]] = {}  # their counts, until those are on a record

    def chat_ended(self, chat: ReadableSpan) -> ReadableSpan:
        self.own = _counts(chat)
        answers = [answer for key in list(self.answers) if (answer := self.answers.pop(key, None)) is not None]
        if answers:
            return _counted_chat(chat, self.own, answers)
        if self.failed_try:  # another model's answer, or the last failure again
            return _uncounted(chat) if _failed(chat) else chat
        return chat if self.own else _uncounted(chat)

    def package_ended(self, package: ReadableSpan) -> ReadableSpan:
        attributes, failure = package.attributes or {}, None
        if _failed(package) and _RESPONSE_ID in attributes:
            # The server cut the stream short, which the app does not see.
            failure = attributes.get("error.type", "_OTHER"), package.status
        elif _failed(package) and self.several_models:
            self.failed_try = True
            return self._counted(package)
        span_id, counts = package.context.span_id, _counts(package)
        self.inputs[span_id] = counts.get(_INPUT, 0)
        self.answers[span_id] = counts, failure
        if self.own is None or self.answers.pop(span_id, None) is None or self._includes(span_id):
            return _uncounted(package)
        return self._counted(package)

    def _includes(self, span_id: int) -> bool:
        """Whether the chat span's own counts take in this answer. They do for the first one to end,
        and for each later one as long as they are large enough."""
        earlier = sum(self.inputs[key] for key in itertools.takewhile(lambda key: key != span_id, list(self.inputs)))
        return bool(self.own) and (not earlier or earlier + self.inputs[span_id] <= self.own.get(_INPUT, 0))

    def _counted(self, package: ReadableSpan) -> ReadableSpan:
        session = {_SESSION: self.session} if self.session else {}
        return _with(package, {**(package.attributes or {}), **_counts(package), **session})


_spans: "WeakValueDictionary[int, Any]" = WeakValueDictionary()
"""The live spans of these calls, by ID."""

if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_spans.clear)  # the parent sends its own


def started(span: Any) -> None:
    """Pair a model call's package span, as it starts, with the ``chat`` span that covers the call."""
    if not _from_package(span) or span.attributes.get(_OPERATION) != "chat":
        return
    spans = [getattr(owner, "_span", owner) for owner in _owners()]  # pydantic-ai's are wrapped
    chats = [chat for chat in spans if _covers(chat, span)]
    if not chats:
        return
    if len(chats) == 1:
        [chat] = chats
        vars(span)[_CALL] = vars(chat).setdefault(_CALL, _Call(chat))
        _spans[chat.context.span_id] = chat
    else:
        vars(span)[_CALL] = None  # one prompt of a batch: each of their spans has its own counts
    _spans[span.context.span_id] = span


def _owners() -> list[Any]:
    """The spans that the call being made can be for. ``suppress_genai_token`` names them, or says that it
    is the current one. Without either, the current span is the call's only if Struct or AG2 made it: other
    frameworks keep theirs current while the app's own code runs between the pieces of a stream."""
    from struct_sdk._genai_content import framework_owns_current_span
    from struct_sdk.core import genai_owner

    owner, current = genai_owner(), trace.get_current_span()
    if owner is True or not owner and (_scope(current).startswith("struct-sdk-") or framework_owns_current_span()):
        return [current]
    return owner if isinstance(owner, list) else [owner]


def sent(span: ReadableSpan) -> Optional[ReadableSpan]:
    """The ended ``span`` as Struct gets it, or None if a shutdown has just sent it. It is the same for
    each of Struct's processors, of which a provider has two once Struct has started again."""
    live = _spans.get(span.context.span_id)
    return span if live is None else _record(live, span)


def unfinished(processor: Any) -> Iterator[ReadableSpan]:
    """At the shutdown of one of Struct's processors, each open span it would have got whose other span
    Struct has, as it is now. It may be the one that was to keep the labels."""

    def other_was_sent(span: Any) -> bool:
        call = vars(span)[_CALL]
        return bool(call and (call.own is not None if _from_package(span) else call.answers))

    live = [span for ref in _spans.valuerefs() if (span := ref()) is not None]  # values() fails if a call starts
    # All chosen before the first is sent: that looks like the end of a chat span to the package's.
    for span in [span for span in live if other_was_sent(span) and processor in _struct_processors(span)]:
        now = span._readable_span()
        now._end_time = now.end_time or time.time_ns()
        if (record := _record(span, now)) is not None:
            yield record


def _record(live: Any, span: ReadableSpan) -> Optional[ReadableSpan]:
    """What goes out for the ``live`` span, made once: from its end, or from a shutdown before that. The
    later of the two gets None, so the call can't count twice."""
    known = vars(live)
    if known.setdefault(_MADE_FROM, span) is not span:
        return None
    if _RECORD not in known:
        call = known[_CALL]
        if call is None:
            known[_RECORD] = _uncounted(span)
        else:
            known[_RECORD] = call.package_ended(span) if _from_package(span) else call.chat_ended(span)
    return known[_RECORD]


def _counts(span: ReadableSpan) -> dict[str, int]:
    attributes = span.attributes or {}
    counts = {key: value for key, value in attributes.items() if key.startswith(_USAGE) and isinstance(value, int)}
    if (written := counts.get(f"{_USAGE}cache_write.input_tokens")) is not None:  # the package's name for it
        counts[f"{_USAGE}cache_creation.input_tokens"] = written
    return counts


def _uncounted(span: ReadableSpan) -> ReadableSpan:
    attributes = span.attributes or {}
    return _with(span, {k: v for k, v in attributes.items() if k not in _COUNTED_BY and not k.startswith(_USAGE)})


def _counted_chat(chat: ReadableSpan, own: dict[str, int], answers: list[tuple[dict[str, int], Any]]) -> ReadableSpan:
    attributes = dict(chat.attributes or {})
    for key in set().union(*(counts for counts, _ in answers)):
        # Before 2.22.0 the package's counts leave out an attempt that a first model declined.
        attributes[key] = max(sum(counts.get(key, 0) for counts, _ in answers), own.get(key, 0))
    _, failure = answers[-1]
    if failure is None or _failed(chat):
        return _with(chat, attributes)
    error, status = failure
    return _with(chat, {**attributes, "error.type": error}, status)


def _failed(span: ReadableSpan) -> bool:
    return span.status.status_code is StatusCode.ERROR


def _with(span: ReadableSpan, attributes: dict[str, Any], status: Any = None) -> ReadableSpan:
    changed = copy.copy(span)
    changed._attributes = attributes
    changed._status = status or span.status
    return changed


def _scope(span: Any) -> str:
    return getattr(getattr(span, "instrumentation_scope", None), "name", "")


def _from_package(span: Any) -> bool:
    return _scope(span).startswith(PACKAGE_SCOPE)


def _covers(chat: Any, package: Any) -> bool:
    if not isinstance(chat, SdkSpan) or not chat.is_recording() or not _struct_processors(chat):
        return False
    attributes: Any = chat.attributes
    # AG2 names no model until the response names one. pydantic-ai's fallback model names all of its
    # models until one answers.
    named = str(attributes.get(_MODEL) or "").replace("fallback:", "")
    return attributes.get(_OPERATION) == "chat" and (not named or package.attributes.get(_MODEL) in named.split(","))


def _struct_processors(span: Any) -> list[Any]:
    """Those of Struct's processors that get the span when it ends."""
    from struct_sdk.core import _StructBatchSpanProcessor

    if not span.context.trace_flags.sampled:
        return []
    processors = getattr(getattr(span, "_span_processor", None), "_span_processors", ())
    inner = [getattr(processor, "_inner", processor) for processor in processors]
    return [processor for processor in inner if isinstance(processor, _StructBatchSpanProcessor)]
