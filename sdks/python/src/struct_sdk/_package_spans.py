"""Counts a model call once when the package that sends it traces it too.

Two packages make a span for each API call, next to the ``chat`` span that Struct or a framework makes for
it: ``anthropic`` from 1.14.0, and ``botocore`` for Amazon Bedrock, through OpenTelemetry's instrumentation.
Struct gets both, each when it ends and under its own ID. Only one keeps the labels that Struct counts calls
and tokens by: the ``chat`` span, with the package's token counts if that span ended first. What the ``chat``
span doesn't say about the model, the provider or the kind of error is taken from the package's span too.

If the ``chat`` span ended first, because the app reads a raw response later or a framework leaves a stream
early, the package's span keeps the labels, with the ``chat`` span's names for the provider and the model and
the tokens that its counts leave out. So does one that failed before a framework went on to its next model,
under its own names: the ``chat`` span has only the outcome.

Nothing waits for the other span. One that nothing ends goes out as it is once the app drops it or shuts down,
or when its Bedrock stream is over. A Bedrock call's span also gets what ``botocore``'s instrumentation leaves
out, with a ``chat`` span or without.
Only what Struct sends changes: the app's other exporters get both spans as they were made.
"""

from __future__ import annotations

import copy
import itertools
import os
import re
import sys
import time
import weakref
from asyncio import CancelledError
from typing import Any, NamedTuple, Optional, Sequence

from opentelemetry import trace
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace import Span as SdkSpan
from opentelemetry.trace import Status, StatusCode

# Each package's instrumentation scope. It adds the platform or the AWS service after it.
_BOTOCORE = "opentelemetry.instrumentation.botocore"
PACKAGE_SCOPES = ("com.anthropic.sdk.python", _BOTOCORE)

_OPERATION = "gen_ai.operation.name"
_NAMES = _PROVIDER, _MODEL, _ANSWERED_BY = "gen_ai.provider.name", "gen_ai.request.model", "gen_ai.response.model"
_MADE_FOR = "gen_ai.conversation.id", "gen_ai.agent.name"  # a package doesn't know its session and agent
_USAGE = "gen_ai.usage."
_INPUT, _OUTPUT = "gen_ai.usage.input_tokens", "gen_ai.usage.output_tokens"
_CACHED = _READ, _CREATED = "gen_ai.usage.cache_read.input_tokens", "gen_ai.usage.cache_creation.input_tokens"
_WRITTEN = "gen_ai.usage.cache_write.input_tokens", _CREATED  # the package's name first
_COUNTED_BY = frozenset({_OPERATION, "gen_ai.system", *_NAMES})
_GUESSED = re.compile(r"cohere\.command|mistral")  # botocore's: a token for every six characters
_UNKNOWN = "_OTHER"  # the kind of error where a framework doesn't tell
_CHAT = 0  # stands for the chat span's ID, which no span has
CALL = "_struct_model_call"  # in the context that each span shares with its ended copy
_WITH_END = "_struct_model_with_end"  # there too: whether the span had an end when it went out
_BEDROCK_COUNTS = "_struct_bedrock_counts"  # there too: the tokens as Bedrock itself counted them
_LEFT = "_struct_stream_left"  # there too: when the app stopped reading a stream
_OVER = "_struct_stream_over"  # there too: that the stream has nothing more to read
_FAILED = "_struct_stream_failed"  # there too: the kind of error and status of a stream that broke off
_HELD = "_struct_stream_held"  # there too: whether the stream outlives the package's span
_ASKED = "_struct_bedrock_request"  # there too: which model call the span of ``aiobotocore`` is for
_OWNERS = "_struct_model_owners"  # on the live span until the request hook calls ``asked``
# Releases of botocore's instrumentation whose input count leaves out cached tokens. A later one may include them.
_WITHOUT_CACHED = frozenset({"0.66b1", "0.66b2", "0.66b3", "0.67b0", "0.67b1", "0.67b2"})


class _End(NamedTuple):
    """What the end of one of a call's spans leaves for the others."""

    counts: dict[str, int]
    failure: Any  # its kind of error and status, if it failed
    hidden: bool = False  # an answer's failure that the app sees no error for
    names: dict[str, Any] = {}  # its provider and models


class _Call:
    """What a ``chat`` span and the package's spans under it need from each other. It is in their contexts,
    so it goes when they do. Two threads can end them at once, and a finalizer can end one at any point, where
    a lock could already be held. A dict takes one key at a time, so ``ended`` puts the ends in an order, and
    what goes out for each depends only on those before it."""

    def __init__(self, chat: Any, package: Any) -> None:
        self.made_for = {key: chat.attributes[key] for key in _MADE_FOR if chat.attributes.get(key)}
        self.several_models = "," in str(chat.attributes.get(_MODEL))
        self.names = {} if self.several_models else _names(package)
        self.one_request = _scope(chat) == "struct-sdk-anthropic"
        self.failed_try = False
        self.last_end: Optional[int] = None
        self.ended: dict[int, _End] = {}

    def __reduce__(self) -> Any:
        return str, ()  # an app can pickle a span's context for a process without Struct

    def chat_ended(self, chat: ReadableSpan) -> ReadableSpan:
        own, failure = {key: count for key, count in _counts(chat).items() if count}, _failure(chat)
        attributes = chat.attributes or {}
        names = {} if self.several_models else {key: attributes[key] for key in _NAMES if attributes.get(key)}
        self.ended.setdefault(_CHAT, _End(own, failure, names=names))
        answers = self._before(_CHAT)
        last = self.ended[answers[-1]] if answers else _End({}, None, names=self.names)
        attributes = {**last.names, **attributes}  # AG2 names neither if the call fails
        if not answers:
            # After a failed try it has another model's answer, or the last failure again.
            return _with(chat, attributes) if (not failure if self.failed_try else own) else _uncounted(chat)
        shown = last.failure if last.hidden and not failure else None
        if last.failure and failure and failure[0] == _UNKNOWN:
            shown = last.failure[0], chat.status  # CrewAI and AG2 don't tell what went wrong
        return _with(chat, {**attributes, **self._total(answers)}, shown)

    def package_ended(self, package: ReadableSpan) -> ReadableSpan:
        span_id, counts, failure = package.context.span_id, _counts(package), _failure(package)
        self.last_end, attributes = package.end_time, package.attributes or {}
        if failure and self.several_models and "gen_ai.response.id" not in attributes:
            self.failed_try = True
            return self._counted(package, counts)
        # The app sees no error if the server ends a stream too early, even before its first event.
        cut_short = str(attributes.get("http.response.status_code")).startswith("2")
        self.ended.setdefault(span_id, _End(counts, failure, cut_short, {} if self.several_models else _names(package)))
        if _CHAT not in self.ended or _CHAT not in (earlier := self._before(span_id)):
            return _uncounted(package)  # its counts go on the chat span
        sent, total = self._total(earlier), self._total([*earlier, span_id])
        left = {key: total[key] - sent.get(key, 0) for key in counts}
        # Struct's own chat span is for one request, so its counts are this answer's.
        complete = self.one_request or not (left.get(_INPUT) or left.get(_OUTPUT))
        own, chat_failure = self.ended[_CHAT][:2]
        if complete and (own or earlier[0] != _CHAT):
            return _uncounted(package)
        # The first answer after a chat span without counts stands for the whole call, including a kind of error
        # that the chat span knows and the package's doesn't.
        shown = chat_failure if not own and earlier == [_CHAT] and (not failure or failure[0] == _UNKNOWN) else None
        return self._counted(package, left, shown)

    def _before(self, end: int) -> list[int]:
        return list(itertools.takewhile(lambda key: key != end, list(self.ended)))

    def _total(self, ends: list[int]) -> dict[str, int]:
        """The tokens of these answers, or the chat span's own counts where those are larger: before
        2.22.0 the package's leave out an attempt that a first model declined."""
        own, answers = self.ended[_CHAT].counts, [self.ended[end].counts for end in ends if end != _CHAT]
        keys = set().union(own, *answers)
        return {key: max(own.get(key, 0), sum(counts.get(key, 0) for counts in answers)) for key in keys}

    def _counted(self, package: ReadableSpan, counts: dict[str, int], failure: Any = None) -> ReadableSpan:
        names = {**_names(package), **(self.ended[_CHAT].names if _CHAT in self.ended else {}), **self.made_for}
        return _with(package, {**(package.attributes or {}), **names, **counts}, failure)


_open: dict[int, Any] = {}
"""What Struct gets for each live span of these calls, by ID, if nothing ends it: a copy that shares its attributes."""

if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_open.clear)  # the parent sends its own


def started(span: Any) -> None:
    """Pair a package span with the ``chat`` span that covers it, as it starts. Without a pair or Struct's
    response hook, watch ``InvokeModelWithResponseStream``: some models never end that span, even when read in full."""
    if not _from_package(span):
        return
    attributes = span.attributes
    if attributes.get(_OPERATION) in ("chat", "text_completion"):
        _pair(span, _owners())
    elif attributes.get("rpc.service") == "Bedrock Runtime" and not attributes.get(_OPERATION):
        vars(span)[_OWNERS] = _owners()  # the AWS span isn't current yet


def asked(span: Any, labels: dict[str, Any]) -> None:
    """Fill in the model call of a generic ``aiobotocore`` span on Struct's copy."""
    if not span.attributes.get(_OPERATION):
        vars(span.context)[_ASKED] = labels
        _pair(span, vars(span).pop(_OWNERS, []))


def _pair(span: Any, owners: list[Any]) -> None:
    spans = [getattr(owner, "_span", owner) for owner in owners]  # pydantic-ai's are wrapped
    chats = [chat for chat in spans if _covers(chat, span)]
    if not chats:
        if span.attributes.get("rpc.method") == "InvokeModelWithResponseStream":
            watch(span)
        return
    call = None  # for one prompt of a batch: each of their spans has its own counts
    if len(chats) == 1:
        call = vars(chats[0].context).setdefault(CALL, new := _Call(chats[0], span))
        if call is new:
            watch(chats[0])
    vars(span.context)[CALL] = call
    watch(span)


def watch(span: Any) -> None:
    """Keep a copy to send to Struct if nothing ends the span."""
    from struct_sdk.core import _contain_logged

    span_id = span.context.span_id
    if span_id in _open:
        return
    copied = _open[span_id] = span._readable_span()
    copied._span_processor = span._span_processor
    copied._live = weakref.ref(span, lambda _: _contain_logged(lambda: _dropped(span_id), site="package_spans.dropped"))


def _dropped(span_id: int) -> None:
    """Queue a span that is gone without an end, because it may be the one to count the call. If it was in a
    reference cycle, a finalizer can end it just after this. That end is then what goes out."""
    span = _open.pop(span_id, None)
    if span and not hasattr(span.context, _WITH_END):
        vars(span.context).setdefault(_LEFT, time.time_ns())
        if (live := span._live()) is not None:
            span._name, span._status = live.name, live.status
        for processor in _struct_processors(span):
            processor.on_end(span)


def hold(span: Any) -> bool:
    """Defer Struct's record of an async stream until it ends, not when its headers arrive."""
    if not hasattr(span.context, _ASKED):
        return False
    watch(span)
    vars(span.context)[_HELD] = True
    return True


def left(span: Any) -> None:
    """The app has stopped reading a stream. It can still read on."""
    vars(span.context)[_LEFT] = time.time_ns()


def failed(span: Any, error: BaseException) -> None:
    """Keep a failure for Struct's copy, not the app's span."""
    kind = type(error).__qualname__
    message = kind if isinstance(error, CancelledError) else str(error) or kind
    vars(span.context)[_FAILED] = kind, Status(StatusCode.ERROR, message)


def over(span: Any, error: BaseException | None = None) -> None:
    """A stream has no more events, or ``error`` broke it off. End Struct's copy of its span if nothing has ended it."""
    left(span)
    vars(span.context)[_OVER] = True
    if error is not None:
        failed(span, error)
    _dropped(span.context.span_id)


def closing(processor: Any) -> None:
    """Queue, before one of Struct's processors shuts down, each open span it would have got that has no
    other span, or whose other span Struct has. It may be the one that was to keep the labels."""
    for span_id, span in list(_open.items()):
        call = vars(span.context).get(CALL)
        other_was_sent = call and call.ended and (_CHAT in call.ended) == _from_package(span)
        if (other_was_sent or not hasattr(span.context, CALL)) and processor in _struct_processors(span):
            _dropped(span_id)  # also to a second client's processor, which shuts down next
            vars(span.context).setdefault(_WITH_END, False)


def _owners() -> list[Any]:
    """The spans that the call being made can be for. ``suppress_genai_token`` names them, or says that it
    is the current one. Without either, the current span is the call's only if Struct or AG2 made it: other
    frameworks keep theirs current while the app's own code runs between the pieces of a stream."""
    from struct_sdk._genai_content import framework_owns_current_span
    from struct_sdk.core import genai_owner

    owner, current = genai_owner(), trace.get_current_span()
    if owner is True or not owner and (
        _scope(current).startswith("struct-sdk-") or framework_owns_current_span() or _strands_model_asks()
    ):
        return [current]
    return owner if isinstance(owner, list) else [owner]


def _strands_model_asks() -> bool:
    """Whether a model of Strands Agents makes the call, and not the app's hook or middleware."""
    frame: Any = sys._getframe(1)
    while frame is not None and not str(module := frame.f_globals.get("__name__")).startswith("strands."):
        frame = frame.f_back
    return frame is not None and module.startswith(("strands.models.", "strands.event_loop.streaming"))


def sent(span: ReadableSpan) -> ReadableSpan | None:
    """The ended ``span`` as Struct gets it, or None if a shutdown or the end of a stream has just sent it. Each of
    Struct's processors asks, and a provider has two of them once Struct has started again: the answer is the same."""
    if span.end_time and hasattr(span.context, _HELD):
        return None
    return _record(span) if span.end_time or hasattr(span.context, _OVER) else span


def due(spans: Sequence[ReadableSpan]) -> list[ReadableSpan]:
    """A batch as it goes out. A span without an end was dropped, or open at a shutdown."""
    return [record for span in spans if (record := span if span.end_time else _record(span)) is not None]


def _record(span: Any) -> ReadableSpan | None:
    """What goes out for ``span``. It goes out once, with or without an end, so the call can't count twice.
    After a fault it is the span as it is."""
    paired = hasattr(span.context, CALL)
    bedrock = _scope(span).startswith(_BOTOCORE) and _attributes(span).get("gen_ai.system") == "aws.bedrock"
    if not paired and not bedrock:
        return span
    call, with_end = vars(span.context).get(CALL), bool(span.end_time)
    if vars(span.context).setdefault(_WITH_END, with_end) != with_end:
        return None
    try:
        if not with_end:
            span = copy.copy(span)  # another of Struct's processors can have it too
            span._end_time = (None if _from_package(span) else call.last_end) or vars(span.context)[_LEFT]
        if bedrock:
            span = _completed(span, with_end)
        if not paired:
            return span
        if call is None:
            return _uncounted(span)
        return call.package_ended(span) if _from_package(span) else call.chat_ended(span)
    except Exception:
        from struct_sdk.core import _contain_logged, _suppressed

        _contain_logged(lambda: _suppressed("package_spans.record"), site="package_spans.record.report")
        return span


def _completed(span: ReadableSpan, with_end: bool) -> ReadableSpan:
    """A Bedrock call's span with what ``botocore``'s instrumentation leaves out: the provider by the name that Struct
    reads, and the counts that Bedrock sent. In an app that sets up OpenTelemetry itself Struct doesn't have those.
    The input count then gets the cached tokens that the span has, if this release leaves them out."""
    attributes = _attributes(span)
    counts = vars(span.context).get(_BEDROCK_COUNTS) or {}
    if not counts and getattr(span.instrumentation_scope, "version", None) in _WITHOUT_CACHED:
        cached = sum(attributes.get(name, 0) for name in _CACHED)
        counts = {_INPUT: attributes.get(_INPUT, 0) + cached} if cached else {}
    changed = _with(span, {**attributes, **_names(span), **counts}, vars(span.context).get(_FAILED))
    generic = hasattr(span.context, _ASKED) or (not with_end and changed.name.startswith("Bedrock Runtime."))
    if generic and (model := attributes.get(_MODEL)) and (operation := attributes.get(_OPERATION)):
        changed._name = f"{operation} {model}"
    if not with_end and changed.status.status_code is StatusCode.UNSET and "http.response.status_code" not in attributes:
        exception = next((event for event in reversed(span.events) if event.name == "exception"), None)
        if exception is not None:
            changed._status = Status(StatusCode.ERROR, str((exception.attributes or {}).get("exception.message") or ""))
    return changed


def _counts(span: ReadableSpan) -> dict[str, int]:
    attributes = span.attributes or {}
    guessed = str(attributes.get("rpc.method")).startswith("InvokeModel") and _GUESSED.search(str(attributes.get(_MODEL)))
    if guessed and not vars(span.context).get(_BEDROCK_COUNTS):
        return {}
    counts = {key: value for key, value in attributes.items() if key.startswith(_USAGE) and isinstance(value, int)}
    written = [counts[name] for name in _WRITTEN if name in counts]
    return {**counts, **dict.fromkeys(_WRITTEN, written[0])} if written else counts


def _uncounted(span: ReadableSpan) -> ReadableSpan:
    attributes = span.attributes or {}
    return _with(span, {k: v for k, v in attributes.items() if k not in _COUNTED_BY and not k.startswith(_USAGE)})


def _attributes(span: Any) -> dict[str, Any]:
    labels = vars(span.context).get(_ASKED)
    attributes = span.attributes or {}
    return {**labels, **attributes} if labels else attributes


def _names(package: Any) -> dict[str, Any]:
    """The provider and the models of a request. botocore names the provider by the older ``gen_ai.system``."""
    attributes = _attributes(package)
    names = {_PROVIDER: attributes.get("gen_ai.system"), **attributes}
    return {key: names[key] for key in _NAMES if names.get(key)}


def _failure(span: ReadableSpan) -> Any:
    """The kind of error and status of a failed call."""
    return ((span.attributes or {}).get("error.type", _UNKNOWN), span.status) if span.status.status_code is StatusCode.ERROR else None


def _with(span: ReadableSpan, attributes: dict[str, Any], failure: Any = None) -> ReadableSpan:
    changed = copy.copy(span)
    changed._attributes = {**attributes, "error.type": failure[0]} if failure else attributes
    changed._status = failure[1] if failure else span.status
    return changed


def _scope(span: Any) -> str:
    return getattr(getattr(span, "instrumentation_scope", None), "name", "")


def _from_package(span: Any) -> bool:
    return _scope(span).startswith(PACKAGE_SCOPES)


def _covers(chat: Any, package: Any) -> bool:
    if not isinstance(chat, SdkSpan) or not chat.is_recording() or not _struct_processors(chat):
        return False
    attributes: Any = chat.attributes
    # AG2 names no model until the response names one. pydantic-ai's fallback model names all of its
    # models until one answers. A framework can name the model behind an AWS inference profile, whose
    # ARN is in the request.
    named, model = str(attributes.get(_MODEL) or "").replace("fallback:", ""), str(_attributes(package).get(_MODEL))
    return attributes.get(_OPERATION) == "chat" and (not named or model.startswith("arn:") or model in named.split(","))


def _struct_processors(span: Any) -> list[Any]:
    """Those of Struct's processors that get the span if it ends now."""
    from struct_sdk.core import _StructBatchSpanProcessor

    processors = getattr(getattr(span, "_span_processor", None), "_span_processors", ())
    unwrapped = [getattr(processor, "_inner", processor) for processor in processors if span.context.trace_flags.sampled]
    return [processor for processor in unwrapped if isinstance(processor, _StructBatchSpanProcessor) and not processor.closed]
