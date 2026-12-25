"""Counts an Anthropic call once when the ``anthropic`` package traces it too.

From 1.14.0 the package makes an OpenTelemetry span for each API call, next to the ``chat`` span that
Struct or a framework makes for it. Struct gets both, each when it ends and under its own ID. It counts
model calls and tokens by their labels, so only one of the two keeps those: the ``chat`` span, with the
package's token counts if that span ended first.

A ``chat`` span can end while an answer is still being read, because the app reads a raw response later or
a framework leaves a stream early. The package's span then keeps the labels, with the tokens that the
``chat`` span's counts leave out. So does one that failed before a framework went on to its next model: the
``chat`` span has only the outcome.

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
_MODEL = "gen_ai.request.model"
_SESSION = "gen_ai.conversation.id"
_USAGE = "gen_ai.usage."
_INPUT = "gen_ai.usage.input_tokens"
_OUTPUT = "gen_ai.usage.output_tokens"
_WRITTEN = "gen_ai.usage.cache_write.input_tokens", "gen_ai.usage.cache_creation.input_tokens"  # the package's name first
_COUNTED_BY = frozenset({_OPERATION, "gen_ai.provider.name", _MODEL, "gen_ai.response.model"})
_CHAT = 0  # stands for the chat span's ID, which no span has
CALL = "_struct_anthropic_call"  # set on both spans once a request starts
_MADE_FROM = "_struct_anthropic_made_from"


class _Call:
    """What a ``chat`` span and the package's spans under it need from each other. The live spans hold
    it, so it goes when they do.

    Two threads can end them at once, and a finalizer can end one at any point, where a lock could
    already be held. A dict takes one key at a time, so ``ended`` puts the ends in an order, and what
    goes out for each depends only on those before it.
    """

    def __init__(self, chat: Any) -> None:
        self.session = chat.attributes.get(_SESSION)
        self.several_models = "," in str(chat.attributes.get(_MODEL))
        self.one_request = _scope(chat) == "struct-sdk-anthropic"
        self.failed_try = False
        self.last_end: Optional[int] = None
        self.ended: dict[int, tuple[dict[str, int], Any]] = {}  # the counts of each span, and an answer's failure

    def chat_ended(self, chat: ReadableSpan) -> ReadableSpan:
        own = {key: count for key, count in _counts(chat).items() if count}
        self.ended.setdefault(_CHAT, (own, None))
        answers = self._before(_CHAT)
        if not answers:
            # After a failed try it has another model's answer, or the last failure again.
            return chat if (not _failed(chat) if self.failed_try else own) else _uncounted(chat)
        attributes = {**(chat.attributes or {}), **self._total(answers)}
        failure = self.ended[answers[-1]][1]
        if failure is None or _failed(chat):
            return _with(chat, attributes)
        return _with(chat, {**attributes, "error.type": failure[0]}, failure[1])

    def package_ended(self, package: ReadableSpan) -> ReadableSpan:
        span_id, counts, failure = package.context.span_id, _counts(package), None
        self.last_end = package.end_time
        if _failed(package) and "gen_ai.response.id" in (attributes := package.attributes or {}):
            # The server cut the stream short, which the app does not see.
            failure = attributes.get("error.type", "_OTHER"), package.status
        elif _failed(package) and self.several_models:
            self.failed_try = True
            return self._counted(package, counts)
        self.ended.setdefault(span_id, (counts, failure))
        if _CHAT not in self.ended or _CHAT not in (earlier := self._before(span_id)):
            return _uncounted(package)  # its counts go on the chat span
        sent, total = self._total(earlier), self._total([*earlier, span_id])
        left = {key: total[key] - sent.get(key, 0) for key in counts}
        # Struct's own chat span is for one request, so its counts are this answer's.
        complete = self.one_request or not (left.get(_INPUT) or left.get(_OUTPUT))
        return _uncounted(package) if complete and self.ended[_CHAT][0] else self._counted(package, left)

    def _before(self, end: int) -> list[int]:
        return list(itertools.takewhile(lambda key: key != end, list(self.ended)))

    def _total(self, ends: list[int]) -> dict[str, int]:
        """The tokens of these answers, or the chat span's own counts where those are larger: before
        2.22.0 the package's leave out an attempt that a first model declined."""
        own, answers = self.ended[_CHAT][0], [self.ended[end][0] for end in ends if end != _CHAT]
        keys = set().union(own, *answers)
        return {key: max(own.get(key, 0), sum(counts.get(key, 0) for counts in answers)) for key in keys}

    def _counted(self, package: ReadableSpan, counts: dict[str, int]) -> ReadableSpan:
        session = {_SESSION: self.session} if self.session else {}
        return _with(package, {**(package.attributes or {}), **counts, **session})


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
    call = None  # for one prompt of a batch: each of their spans has its own counts
    if len(chats) == 1:
        call = vars(chats[0]).setdefault(CALL, _Call(chats[0]))
        _spans[chats[0].context.span_id] = chats[0]
    vars(span)[CALL] = call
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
    """The ended ``span`` as Struct gets it, or None if a shutdown has just sent it. Each of Struct's
    processors asks, and a provider has two of them once Struct has started again: the answer is the same."""
    live = _spans.get(span.context.span_id)
    return span if live is None else _record(live, span)


def unfinished(processor: Any) -> Iterator[ReadableSpan]:
    """At the shutdown of one of Struct's processors, each open span it would have got whose other span
    Struct has, as it is now. It may be the one that was to keep the labels."""

    def other_was_sent(span: Any) -> bool:
        call = vars(span)[CALL]
        return bool(call and call.ended) and (_CHAT in call.ended) == _from_package(span)

    live = [span for ref in _spans.valuerefs() if (span := ref()) is not None]  # values() fails if a call starts
    # All chosen before the first is sent: that looks like the end of a chat span to the package's.
    for span in [span for span in live if other_was_sent(span) and processor in _struct_processors(span)]:
        now = span._readable_span()
        now._end_time = now.end_time or time.time_ns()
        if (record := _record(span, now)) is not None:
            yield record


def _record(live: Any, span: ReadableSpan) -> Optional[ReadableSpan]:
    """What goes out for the ``live`` span: from its end, or from a shutdown before that. The later of the
    two gets None, so the call can't count twice. After a fault it is the span as it is."""
    if vars(live).setdefault(_MADE_FROM, span) is not span:
        return None
    call = vars(live)[CALL]
    try:
        if call is None:
            return _uncounted(span)
        return call.package_ended(span) if _from_package(span) else call.chat_ended(span)
    except Exception:
        from struct_sdk.core import _suppressed

        _suppressed("anthropic_spans.record")
        return span


def _counts(span: ReadableSpan) -> dict[str, int]:
    attributes = span.attributes or {}
    counts = {key: value for key, value in attributes.items() if key.startswith(_USAGE) and isinstance(value, int)}
    written = [counts[name] for name in _WRITTEN if name in counts]
    return {**counts, **dict.fromkeys(_WRITTEN, written[0])} if written else counts


def _uncounted(span: ReadableSpan) -> ReadableSpan:
    attributes = span.attributes or {}
    return _with(span, {k: v for k, v in attributes.items() if k not in _COUNTED_BY and not k.startswith(_USAGE)})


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
    unwrapped = (getattr(processor, "_inner", processor) for processor in processors)
    return [processor for processor in unwrapped if isinstance(processor, _StructBatchSpanProcessor)]
