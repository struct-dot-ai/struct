"""Reads the token counts that Amazon Bedrock sends with an answer.

OpenTelemetry's instrumentation of ``botocore`` makes the span of a Bedrock call, but its counts can be wrong. The
input leaves out the tokens that Bedrock read from its prompt cache or wrote to it. With ``invoke_model()`` these
aren't on the span at all, and the counts for Mistral and Cohere models are guesses.

Bedrock itself sends exact counts: in the answer of ``converse()``, in the headers of ``invoke_model()`` and in the
last event of a stream. Struct reads them through the instrumentation's response hook and leaves them with the span,
for the copy that ``_package_spans`` sends. The span itself stays as the instrumentation makes it.
For ``aiobotocore``, which doesn't name the model, a request hook also gives Struct's copy the model and operation.
"""

from __future__ import annotations

import json
import sys
from collections.abc import AsyncIterator, Callable, Iterator
from functools import partial
from typing import Any

import wrapt

from struct_sdk._package_spans import (
    _BEDROCK_COUNTS,
    _CREATED,
    _INPUT,
    _OUTPUT,
    _READ,
    asked,
    failed,
    hold,
    left,
    over,
    watch,
)
from struct_sdk.core import _contain_logged, _suppressed

_EVENTS = {"ConverseStream": "stream", "InvokeModelWithResponseStream": "body"}  # where an answer has them
_HEADERS = {
    "inputTokens": "x-amzn-bedrock-input-token-count",
    "outputTokens": "x-amzn-bedrock-output-token-count",
    "cacheReadInputTokens": "x-amzn-bedrock-cache-read-input-token-count",
    "cacheWriteInputTokens": "x-amzn-bedrock-cache-write-input-token-count",
}
_METRICS = "amazon-bedrock-invocationMetrics"


def with_hooks(package: str, options: dict[str, Any]) -> dict[str, Any]:
    """Add Struct's hooks to the AWS instrumentation, without replacing the app's own hooks."""
    asynchronous = package == "aiobotocore"
    response = partial(_answered, asynchronous=asynchronous)
    result = {**options, "response_hook": _hook("response_hook", response, options.get("response_hook"))}
    if asynchronous:
        result["request_hook"] = _hook("request_hook", _asked, options.get("request_hook"))
    return result


def _hook(name: str, fn: Callable[[Any, str, Any], None], app_hook: Any) -> Callable[[Any, str, str, Any], None]:
    site = f"bedrock.{name}"

    def hook(span: Any, service: str, operation: str, data: Any) -> None:
        if service == "bedrock-runtime" and span.is_recording():
            _contain_logged(lambda: fn(span, operation, data), site=site)
        if callable(app_hook):
            app_hook(span, service, operation, data)

    return hook


def _asked(span: Any, operation: str, params: Any) -> None:
    model = params.get("modelId")
    if isinstance(model, str) and model and operation in ("Converse", "InvokeModel", *_EVENTS):
        kind = "text_completion" if operation.startswith("InvokeModel") and "amazon.titan" in model else "chat"
        asked(span, {"gen_ai.system": "aws.bedrock", "gen_ai.operation.name": kind, "gen_ai.request.model": model})


def _answered(span: Any, operation: str, result: Any, *, asynchronous: bool) -> None:
    error = sys.exc_info()[1]
    if not result or getattr(error, "response", None) is result:
        if asynchronous:
            if error is not None:
                failed(span, error)
        else:
            if operation in _EVENTS:
                watch(span)
            over(span, error)
    elif operation not in _EVENTS:
        headers = (result.get("ResponseMetadata") or {}).get("HTTPHeaders") or {}
        _keep(span, result.get("usage") or {name: headers.get(header) for name, header in _HEADERS.items()})
    elif asynchronous:
        if hasattr(events := result.get(_EVENTS[operation]), "__aiter__") and hold(span):
            result[_EVENTS[operation]] = _AsyncEvents(events, span)
    elif hasattr(events := result.get(_EVENTS[operation]), "__wrapped__"):
        watch(span)
        events.__wrapped__ = _Events(events.__wrapped__, span)


class _Reading:
    """Follows the events of a stream, and how the app stops reading them. The instrumentation ends the span only at
    the last event of a model that it knows. If it doesn't get one, Struct sends its copy of the span."""

    def __init__(self, span: Any) -> None:
        self.span = span

    def __enter__(self) -> Callable[[Any], None]:
        return self.got

    def got(self, event: Any) -> None:
        try:
            _read(self.span, event)
        except Exception:
            _contain_logged(lambda: _suppressed("bedrock.event"), site="bedrock.event.report")

    def __exit__(self, kind: object, error: BaseException | None, trace: object) -> None:
        _contain_logged(partial(left, self.span) if kind is GeneratorExit else partial(over, self.span, error), site="bedrock.over")


class _Events(wrapt.ObjectProxy):
    """``botocore``'s events on their way to the instrumentation."""

    def __init__(self, events: Any, span: Any) -> None:
        super().__init__(events)
        self._self_span = span

    def __iter__(self) -> Iterator[Any]:
        with _Reading(self._self_span) as got:
            for event in self.__wrapped__:
                got(event)
                yield event


class _AsyncEvents(wrapt.ObjectProxy):
    """``aiobotocore``'s events on their way to the app."""

    def __init__(self, events: Any, span: Any) -> None:
        super().__init__(events)
        self._self_span = span

    async def __aiter__(self) -> AsyncIterator[Any]:
        with _Reading(self._self_span) as got:
            async for event in self.__wrapped__:
                got(event)
                yield event

    def close(self) -> Any:
        with _Reading(self._self_span):
            return self.__wrapped__.close()


def _read(span: Any, event: Any) -> None:
    chunk = event.get("chunk", {}).get("bytes", b"")
    last = json.loads(chunk) if _METRICS.encode() in chunk else event
    # Nova has the counts in both places, and those in the metrics can be 0.
    if usage := last.get("metadata", {}).get("usage") or last.get(_METRICS):
        _keep(span, usage)


def _keep(span: Any, usage: Any) -> None:
    def tokens(kind: str) -> int:
        return int(usage.get(f"{kind}Tokens") or usage.get(f"{kind}TokenCount") or 0)

    read, written = tokens("cacheReadInput"), tokens("cacheWriteInput")
    counts = {_INPUT: tokens("input") + read + written, _OUTPUT: tokens("output"), _READ: read, _CREATED: written}
    vars(span.context)[_BEDROCK_COUNTS] = {name: count for name, count in counts.items() if count}
