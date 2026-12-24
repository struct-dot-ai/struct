"""Counts an Anthropic call once when the ``anthropic`` package traces it too.

From 1.14.0 the package makes an OpenTelemetry span for each API call, next to the ``chat`` span that
Struct or a framework makes for it. Struct gets both, each when it ends and under its own ID. It counts
model calls and tokens by their labels, so only one of the two keeps those: the ``chat`` span, with the
package's token counts if that span ended first.

A ``chat`` span can end before any token count is known, because the app reads a raw response later or a
framework leaves a stream early. The package's span then keeps the labels instead.

Only what Struct sends changes: the app's other exporters get both spans as they were made. A call that
no ``chat`` span covers, such as ``messages.parse()``, keeps the package's span as it is.
"""

from __future__ import annotations

import copy
from typing import Any, Optional
from weakref import WeakValueDictionary

from opentelemetry import context as otel_context
from opentelemetry import trace
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace import Span as SdkSpan

PACKAGE_SCOPE = "com.anthropic.sdk.python"
"""The package's instrumentation scope. A platform client adds the platform after it."""

_OPERATION = "gen_ai.operation.name"
_PROVIDER = "gen_ai.provider.name"
_MODEL = "gen_ai.request.model"
_SESSION = "gen_ai.conversation.id"
_USAGE = "gen_ai.usage."
_COUNTED_BY = frozenset({_OPERATION, _PROVIDER, _MODEL, "gen_ai.response.model"})
_CALL = "_struct_anthropic_call"


class _Call:
    """What a ``chat`` span and the package's spans under it need from each other. The live spans hold
    it, so it goes when they do.

    Two threads can end them at once, and a finalizer can end one at any point, where a lock could
    already be held. ``dict.pop`` is atomic, so a package span's counts go out on one record only.
    """

    def __init__(self) -> None:
        self.counts: dict[int, dict[str, Any]] = {}
        self.chat_without_counts: Optional[dict[str, Any]] = None


_calls: "WeakValueDictionary[int, _Call]" = WeakValueDictionary()
"""By the ID of each span."""


def started(span: Any) -> None:
    """Pair a model call's package span, as it starts, with the ``chat`` span that covers the call: the
    one that ``suppress_genai_token`` names, or the current span."""
    if not _from_package(span) or span.attributes.get(_OPERATION) != "chat":
        return
    from struct_sdk.core import _GENAI_SUPPRESS_KEY

    for owner in (otel_context.get_value(_GENAI_SUPPRESS_KEY), trace.get_current_span()):
        chat: Any = getattr(owner, "_span", owner)  # pydantic-ai's spans are wrapped
        if _covers(chat, span):
            call = vars(chat).setdefault(_CALL, _Call())
            vars(span)[_CALL] = _calls[chat.context.span_id] = _calls[span.context.span_id] = call
            return


def sent(span: ReadableSpan) -> ReadableSpan:
    """The ended ``span`` as Struct gets it."""
    span_id = span.context.span_id
    call = _calls.get(span_id)
    if call is None:
        return span
    attributes = dict(span.attributes or {})
    counts = {key: value for key, value in attributes.items() if key.startswith(_USAGE)}
    uncounted = {key: value for key, value in attributes.items() if key not in _COUNTED_BY and key not in counts}

    if _from_package(span):
        if f"{_USAGE}cache_write.input_tokens" in counts:
            counts[f"{_USAGE}cache_creation.input_tokens"] = counts[f"{_USAGE}cache_write.input_tokens"]
        call.counts[span_id] = counts
        chat = call.chat_without_counts
        if chat is None or call.counts.pop(span_id, None) is None:
            return _with(span, uncounted)
        return _with(span, {**attributes, **counts, **{key: chat[key] for key in (_PROVIDER, _SESSION) if key in chat}})

    if not counts:
        call.chat_without_counts = attributes
    ended = [found for key in list(call.counts) if (found := call.counts.pop(key, None)) is not None]
    if not ended:
        return span if counts else _with(span, uncounted)
    for key in set().union(*ended):
        # Before 2.22.0 the package's counts leave out an attempt that a first model declined.
        own = counts.get(key)
        attributes[key] = max(sum(found.get(key, 0) for found in ended), own if isinstance(own, int) else 0)
    return _with(span, attributes)


def _with(span: ReadableSpan, attributes: dict[str, Any]) -> ReadableSpan:
    changed = copy.copy(span)
    changed._attributes = attributes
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
