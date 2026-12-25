"""Counts an Anthropic call once when the ``anthropic`` package traces it too.

From 1.14.0 the package makes an OpenTelemetry span for each API call, next to the ``chat`` span that
Struct or a framework makes for it. Struct gets both, each when it ends and under its own ID. It counts
model calls and tokens by their labels, so only one of the two keeps those: the ``chat`` span, with the
package's token counts if that span ended first.

A ``chat`` span can end before any token count is known, because the app reads a raw response later or a
framework leaves a stream early. The package's span then keeps the labels instead. So does one that failed
before a framework went on to its next model: the ``chat`` span has only the outcome.

Nothing waits for the other span. If the app shuts down between the two, the open one goes out as it is.
Only what Struct sends changes: the app's other exporters get both spans as they were made. A call that
no ``chat`` span covers, such as ``messages.parse()``, keeps the package's span as it is.
"""

from __future__ import annotations

import copy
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
_COUNTED_BY = frozenset({_OPERATION, _PROVIDER, _MODEL, "gen_ai.response.model"})
_CALL = "_struct_anthropic_call"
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
        self.chat: Optional[ReadableSpan] = None  # once it has ended
        self.packages: dict[int, ReadableSpan] = {}  # those that ended, until their counts are on a record

    def chat_ended(self, chat: ReadableSpan) -> ReadableSpan:
        self.chat = chat
        packages = [span for key in list(self.packages) if (span := self.packages.pop(key, None)) is not None]
        if packages:
            return _counted_chat(chat, packages)
        if self.failed_try:  # another model's answer, or the last failure again
            return _uncounted(chat) if _failed(chat) else chat
        return chat if _counts(chat) else _uncounted(chat)

    def package_ended(self, package: ReadableSpan) -> ReadableSpan:
        if self.several_models and _failed(package) and _RESPONSE_ID not in (package.attributes or {}):
            self.failed_try = True
            return self._counted(package)
        span_id = package.context.span_id
        self.packages[span_id] = package
        chat = self.chat
        if chat is None or self.packages.pop(span_id, None) is None or _counts(chat):
            return _uncounted(package)
        return self._counted(package)

    def _counted(self, package: ReadableSpan) -> ReadableSpan:
        session = {_SESSION: self.session} if self.session else {}
        return _with(package, {**(package.attributes or {}), **_package_counts(package), **session})


_spans: "WeakValueDictionary[int, Any]" = WeakValueDictionary()
"""The live spans of these calls, by ID."""

if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_spans.clear)  # the parent sends its own


def started(span: Any) -> None:
    """Pair a model call's package span, as it starts, with the ``chat`` span that covers the call: the
    one that ``suppress_genai_token`` names, or the current span."""
    if not _from_package(span) or span.attributes.get(_OPERATION) != "chat":
        return
    from struct_sdk.core import genai_owner

    owner = genai_owner()
    for owners in (owner if isinstance(owner, list) else [owner], [trace.get_current_span()]):
        spans: list[Any] = [getattr(each, "_span", each) for each in owners]  # pydantic-ai's are wrapped
        chats = [chat for chat in spans if _covers(chat, span)]
        if not chats:
            continue
        chat = chats[0]
        if len(chats) == 1:
            vars(span)[_CALL] = vars(chat).setdefault(_CALL, _Call(chat))
            _spans[chat.context.span_id] = chat
        else:
            vars(span)[_CALL] = None  # one prompt of a batch: each of their spans has its own counts
        _spans[span.context.span_id] = span
        return


def sent(span: ReadableSpan) -> ReadableSpan:
    """The ended ``span`` as Struct gets it: the same for each of Struct's processors, of which a
    provider has two once Struct has started again."""
    live = _spans.get(span.context.span_id)
    if live is None:
        return span
    known = vars(live)
    if _RECORD not in known:
        call = known[_CALL]
        if call is None:
            known[_RECORD] = _uncounted(span)
        else:
            known[_RECORD] = call.package_ended(span) if _from_package(span) else call.chat_ended(span)
    return known[_RECORD]


def unfinished() -> Iterator[ReadableSpan]:
    """At a shutdown, each open span whose other span Struct has, as it is now. It may be the one that
    was to keep the labels."""

    def other_was_sent(span: Any) -> bool:
        call = vars(span)[_CALL]
        return bool(call and (call.chat if _from_package(span) else call.packages))

    live = [span for ref in _spans.valuerefs() if (span := ref()) is not None]  # values() fails if a call starts
    # All chosen before the first is sent: that looks like the end of a chat span to the package's.
    for span in [span for span in live if _RECORD not in vars(span) and other_was_sent(span)]:
        now = span._readable_span()
        now._end_time = now.end_time or time.time_ns()
        yield sent(now)


def _counts(span: ReadableSpan) -> dict[str, Any]:
    return {key: value for key, value in (span.attributes or {}).items() if key.startswith(_USAGE)}


def _package_counts(span: ReadableSpan) -> dict[str, Any]:
    counts = _counts(span)
    if f"{_USAGE}cache_write.input_tokens" in counts:
        counts[f"{_USAGE}cache_creation.input_tokens"] = counts[f"{_USAGE}cache_write.input_tokens"]
    return counts


def _uncounted(span: ReadableSpan) -> ReadableSpan:
    attributes = span.attributes or {}
    return _with(span, {k: v for k, v in attributes.items() if k not in _COUNTED_BY and not k.startswith(_USAGE)})


def _counted_chat(chat: ReadableSpan, packages: list[ReadableSpan]) -> ReadableSpan:
    attributes = dict(chat.attributes or {})
    found = [_package_counts(package) for package in packages]
    for key in set().union(*found):
        # Before 2.22.0 the package's counts leave out an attempt that a first model declined.
        own = attributes.get(key)
        attributes[key] = max(sum(counts.get(key, 0) for counts in found), own if isinstance(own, int) else 0)
    last = packages[-1]
    answered = last.attributes or {}
    if _failed(last) and not _failed(chat) and _RESPONSE_ID in answered:
        # The server cut the stream short, which the app does not see.
        return _with(chat, {**attributes, "error.type": answered.get("error.type", "_OTHER")}, last.status)
    return _with(chat, attributes)


def _failed(span: ReadableSpan) -> bool:
    return span.status.status_code is StatusCode.ERROR


def _with(span: ReadableSpan, attributes: dict[str, Any], status: Any = None) -> ReadableSpan:
    changed = copy.copy(span)
    changed._attributes = attributes
    changed._status = status or span.status
    return changed


def _from_package(span: Any) -> bool:
    scope = span.instrumentation_scope
    return scope is not None and scope.name.startswith(PACKAGE_SCOPE)


def _covers(chat: Any, package: Any) -> bool:
    return (
        isinstance(chat, SdkSpan)
        and chat.is_recording()
        and (chat.attributes or {}).get(_OPERATION) == "chat"
        and _names_model(chat, package.attributes.get(_MODEL))
        and _reaches_struct(chat)
    )


def _names_model(chat: Any, model: Any) -> bool:
    """AG2 names no model until the response names one. pydantic-ai's fallback model names all of its
    models until one answers."""
    named = chat.attributes.get(_MODEL)
    return named is None or model in str(named).replace("fallback:", "").split(",")


def _reaches_struct(span: Any) -> bool:
    from struct_sdk.core import _StructBatchSpanProcessor

    processors = getattr(getattr(span, "_span_processor", None), "_span_processors", ())
    return span.context.trace_flags.sampled and any(
        isinstance(getattr(processor, "_inner", processor), _StructBatchSpanProcessor) for processor in processors
    )
