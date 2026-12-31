"""Anthropic SDK auto-instrumentation — OTel GenAI Semantic Conventions v1.37+.

Patches anthropic.Messages.create() and messages.stream() at the CLASS level.
Content capture modes:
- EVENT_ONLY: the call's content on one ``gen_ai.client.inference.operation.details``
  log record linked to the chat span (``_operation_details``)
- SPAN_ONLY: content as JSON string span attributes
- SPAN_AND_EVENT: both

Follows the OTel GenAI spec:
- Span name: "chat {model}"
- gen_ai.operation.name = "chat"
- gen_ai.provider.name = "anthropic", the platform value ("aws.bedrock" /
  "gcp.vertex_ai") when the call is detectably routed through Bedrock/Vertex, or
  the vendor's own value for a known Anthropic-compatible Messages host
  (semconv: set from the instrumentation's best knowledge)
- Structured message format with parts (text, tool_call, tool_call_response)

Auto-applied by struct.init() when the anthropic package is installed.
"""

from __future__ import annotations

import contextvars
import functools
import inspect
import itertools
import json
import logging
import re
import threading
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, Callable, Generator, Optional, cast

from opentelemetry import trace
from opentelemetry.trace import StatusCode

from struct_sdk._genai_content import (
    _MAX_FIELD_SIZE,
    _contain,
    detect_provider_from_resource,
    drive_instrumented_call,
    drive_instrumented_call_async,
    framework_owns_current_span,
    guarded_client_span,
    is_bedrock_host,
    is_snowflake_host,
    is_vertex_host,
    native_usage_wanted,
    propagate_provider_to_parent,
    propagate_user_prompt_to_parent,
    record_span_error,
    report_native_usage,
    safe_json,
    truncate_and_serialize,
    truncate_field,
    truncate_parts,
)
from struct_sdk._operation_details import record_content
from struct_sdk.core import reset_genai, suppress_genai_token

if TYPE_CHECKING:
    from struct_sdk.core import StructSDK, _PendingToolCallQueue

logger = logging.getLogger("struct_sdk.anthropic")

# Truncation helpers are shared with the OpenAI integration via
# ``struct_sdk._genai_content``; re-exported here under their original private
# names so existing internal callers keep working unchanged.
_AMBIENT: Any = object()
"""Sentinel: record tool-use ids into the current context's queue (the default)."""

_truncate_field = truncate_field
_truncate_parts = truncate_parts
_truncate_and_serialize = truncate_and_serialize
_safe_json = safe_json


# Exact client class names per platform (sync, async, and the shared base —
# the base covers customer subclasses via the MRO without substring matching).
_CLASS_NAME_RULES: tuple[tuple[frozenset[str], str], ...] = (
    # Mantle names included: anthropic/lib/bedrock/_mantle.py's clients extend
    # BaseMantleClient, NOT BaseBedrockClient, so the plain-Bedrock names never
    # match them via the MRO.
    (frozenset({
        "AnthropicBedrock", "AsyncAnthropicBedrock", "BaseBedrockClient",
        "AnthropicBedrockMantle", "AsyncAnthropicBedrockMantle", "BaseMantleClient",
    }), "aws.bedrock"),
    (frozenset({"AnthropicVertex", "AsyncAnthropicVertex", "BaseVertexClient"}), "gcp.vertex_ai"),
)
# Vendors that serve an ANTHROPIC-compatible Messages surface on their own
# host. Without these, a call through the Anthropic SDK is attributed to
# first-party ``anthropic``, which is wrong for both the platform breakdown and
# lifecycle dates (the same model id retires on different dates per platform).
# Exact host match, so a lookalike (``inference.baseten.co.evil.test``) still
# falls back. Read off the vendor's own docs on 2026-11-16:
#   Baseten, verbatim: "Set the Anthropic SDK's base URL to
#   https://inference.baseten.co" — the same host its OpenAI-compatible Model
#   APIs use, which ``openai.py`` already maps.
# Added 2026-11-17, each host read off the vendor's own docs that day. These
# vendors serve the Messages API on their OWN first-party host, so a call
# through the Anthropic SDK is the VENDOR's, not Anthropic's.
#   REGISTRY values:
#     DeepSeek, verbatim: "the base_url being https://api.deepseek.com/anthropic"
#     ("export ANTHROPIC_BASE_URL=https://api.deepseek.com/anthropic"). Same host
#     openai.py maps to deepseek; only the path differs.
#     Moonshot (Kimi), verbatim: "ANTHROPIC_BASE_URL":
#     "https://api.moonshot.ai/anthropic".
#     api.moonshot.cn ADDED 2026-11-29. This comment used to say the host was
#     "deliberately NOT listed: the .cn platform documents no Anthropic surface
#     today" — that is no longer true. platform.moonshot.cn/docs/api/overview
#     now prints the row verbatim:
#       Anthropic Messages | https://api.moonshot.cn/anthropic | /messages |
#       Anthropic 官方 SDK、Claude Code 等工具
#     with its own samples (base_url="https://api.moonshot.cn/anthropic" and
#     baseURL: "https://api.moonshot.cn/anthropic"). Until this entry, those
#     calls were attributed to `anthropic` — the wrong platform.
#   Open-enum EXTENSION:
#     MiniMax calls its Anthropic-compatible endpoint the "recommended" one,
#     verbatim "https://api.minimax.io/anthropic" (examples post to
#     .../anthropic/v1/messages); the China platform serves it on api.minimax.cn.
# Added 2026-12-18. ``openai.py`` already maps each of these hosts to its
# vendor, so without an entry here an Anthropic-SDK call to the same host was
# reported as ``anthropic``. Each vendor documents the host as an Anthropic
# base URL:
#   Together, docs.together.ai/docs/inference/messages-api: "Together AI
#   implements the Anthropic Messages API at `POST /v1/messages`", with
#   base_url="https://api.together.ai".
#   Novita, docs.novita.ai/guides/llm-anthropic-compatibility:
#   ANTHROPIC_BASE_URL="https://api.novita.ai/anthropic".
#   AI/ML API, docs.aimlapi.com/integrations/claude-code:
#   ANTHROPIC_BASE_URL=https://api.aimlapi.com.
#   Ollama Cloud, docs.ollama.com/integrations/claude-code:
#   ANTHROPIC_BASE_URL=https://ollama.com. Local Ollama uses
#   http://localhost:11434, a loopback host that names no platform, so it
#   stays ``anthropic``.
_ANTHROPIC_COMPATIBLE_HOSTS: dict[str, str] = {
    "inference.baseten.co": "baseten",
    "api.deepseek.com": "deepseek",
    "api.moonshot.ai": "moonshot_ai",
    "api.moonshot.cn": "moonshot_ai",
    "api.minimax.io": "minimax",
    "api.minimax.cn": "minimax",
    "api.together.ai": "together",
    "api.novita.ai": "novita",
    "api.aimlapi.com": "aimlapi",
    "ollama.com": "ollama",
}

_HOST_RULES: tuple[tuple[Callable[[str], bool], str], ...] = (
    (is_bedrock_host, "aws.bedrock"),
    (is_vertex_host, "gcp.vertex_ai"),
    (is_snowflake_host, "snowflake"),
    # One (predicate, provider) entry per fixed vendor host —
    # detect_provider_from_resource returns the first matching rule's value.
    *(
        ((lambda h, _host=vendor_host: h == _host), provider)
        for vendor_host, provider in _ANTHROPIC_COMPATIBLE_HOSTS.items()
    ),
)


def _detect_provider(instance: Any) -> str:
    """Best-knowledge ``gen_ai.provider.name`` for one messages call.

    See ``struct_sdk._genai_content.detect_provider_from_resource`` — the
    Bedrock/Vertex client flavors reuse the exact same ``Messages`` resource
    classes as the first-party client, so the platform is read per call from
    the resource's bound client. Falls back to ``"anthropic"``.
    """
    return detect_provider_from_resource(
        instance, _CLASS_NAME_RULES, _HOST_RULES, "anthropic",
    )


def _message_classes() -> tuple[list[Any], list[Any]]:
    """The sync and the async Messages classes: regular, beta, Bedrock beta and Vertex beta."""
    from anthropic.resources import AsyncMessages, Messages

    sync_classes = [Messages]
    async_classes = [AsyncMessages]

    for import_path in [
        ("anthropic.resources.beta.messages.messages", "Messages", "AsyncMessages"),
        ("anthropic.lib.bedrock._beta_messages", "Messages", "AsyncMessages"),
        ("anthropic.lib.vertex._beta_messages", "Messages", "AsyncMessages"),
    ]:
        try:
            mod = __import__(import_path[0], fromlist=[import_path[1], import_path[2]])
            sync_classes.append(getattr(mod, import_path[1]))
            async_classes.append(getattr(mod, import_path[2]))
        except (ImportError, AttributeError):
            pass
    return sync_classes, async_classes


def patch(sdk: StructSDK) -> None:
    """Patch anthropic SDK classes. Raises ImportError if not installed."""
    import anthropic

    if getattr(anthropic, "__struct_patched", False):
        return

    tracer = sdk.get_tracer("struct-sdk-anthropic")
    otel_logger = sdk.get_logger("struct-sdk-anthropic") if sdk.emit_events else None
    sync_classes, async_classes = _message_classes()

    for sync_cls in sync_classes:
        if not getattr(sync_cls.create, "__struct_wrapped__", False):
            sync_cls.create = _wrap_create(sync_cls.create, tracer, sdk, otel_logger, is_async=False)  # type: ignore[method-assign]
        if hasattr(sync_cls, "stream") and not getattr(sync_cls.stream, "__struct_wrapped__", False):
            sync_cls.stream = _wrap_stream(sync_cls.stream, tracer, sdk, otel_logger, is_async=False)  # type: ignore[method-assign]

    for async_cls in async_classes:
        if not getattr(async_cls.create, "__struct_wrapped__", False):
            async_cls.create = _wrap_create(async_cls.create, tracer, sdk, otel_logger, is_async=True)  # type: ignore[method-assign]
        if hasattr(async_cls, "stream") and not getattr(async_cls.stream, "__struct_wrapped__", False):
            async_cls.stream = _wrap_stream(async_cls.stream, tracer, sdk, otel_logger, is_async=True)  # type: ignore[method-assign]

    for stream_cls in (anthropic.Stream, anthropic.AsyncStream):
        if not getattr(stream_cls.close, "__struct_close_hook__", False):
            stream_cls.close = _close_hook(stream_cls.close)  # type: ignore[method-assign]

    anthropic.__struct_patched = True  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]


def unpatch() -> None:
    """Remove patches. Restores original methods."""
    try:
        import anthropic
    except ImportError:
        return

    if not getattr(anthropic, "__struct_patched", False):
        return

    for cls in itertools.chain(*_message_classes()):
        for method_name in ("create", "stream"):
            method = getattr(cls, method_name, None)
            if method and getattr(method, "__struct_wrapped__", False):
                setattr(cls, method_name, method.__struct_original__)
    for stream_cls in (anthropic.Stream, anthropic.AsyncStream):
        if getattr(stream_cls.close, "__struct_close_hook__", False):
            stream_cls.close = getattr(stream_cls.close, "__struct_original__")  # type: ignore[method-assign]

    anthropic.__struct_patched = False  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]


# ---------------------------------------------------------------------------
# messages.create — sync/async via generator
# ---------------------------------------------------------------------------

def _create_common(
    f: Any, args: tuple, kwargs: dict, tracer: trace.Tracer, sdk: StructSDK,
    otel_logger: Any = None,
) -> Generator:
    """Shared pre/post logic for messages.create. Generator pattern.

    Telemetry side-effects (pre-call attribute setup, post-call attribute
    extraction, error-path attribute writes) are wrapped in ``_safe`` so a
    failure inside instrumentation can never replace the user's response or
    mask the user's API exception.

    Two paths:

    1. **Suppressed** — when ``is_genai_suppressed()`` is True, a framework
       layer (e.g. the LangChain callback handler) already owns a ``chat
       <model>`` span for this call. We run the original call to completion
       and emit NO span — avoiding the duplicate-Anthropic-spans problem.

    2. **Standalone** — no framework suppression in the picture. Create our
       own span and set the full attribute set as before.
    """
    from struct_sdk.core import _safe, is_genai_suppressed

    model = kwargs.get("model", "unknown")
    # args[0] for bound calls; unbound ``Messages.create(self=resource, ...)``
    # passes the resource as a keyword; absent when tests drive the wrapper as
    # a bare callable.
    provider = _detect_provider(args[0] if args else kwargs.get("self"))
    # CLASS RULE: detection => propagation, on EVERY path (see openai.py).
    propagate_provider_to_parent(provider)

    # Suppression path: a framework layer (LangChain handler) already owns the
    # ``chat <model>`` span for this call, or a framework's own inference span
    # (AG2's) is current. Run the original call to completion and emit NO
    # span — the framework's span covers this invocation.
    if is_genai_suppressed() or framework_owns_current_span():
        result = yield f, args, kwargs
        if native_usage_wanted():
            _safe(lambda: report_native_usage(_native_usage(result)), site="anthropic.native_usage")
        return result  # noqa: B901

    # guarded_client_span, not start_as_current_span: use_span's exit runs
    # span.end() (=> every customer SpanProcessor.on_end) and its own
    # record_exception unguarded on the gen.send/gen.throw host path.
    # ``handed_off``: a raw ``stream=True`` result took over ending the span.
    handed_off = False
    with guarded_client_span(tracer, f"chat {model}", keep_open=lambda: handed_off) as span:
        def set_pre_call_attrs() -> None:
            # Required attributes
            span.set_attribute("gen_ai.operation.name", "chat")
            span.set_attribute("gen_ai.provider.name", provider)

            # Conditionally required
            span.set_attribute("gen_ai.request.model", model)
            from struct_sdk.core import _current_session_id
            session_id = _current_session_id.get(None)
            if session_id:
                span.set_attribute("gen_ai.conversation.id", session_id)

            # Recommended request attributes
            if kwargs.get("max_tokens"):
                span.set_attribute("gen_ai.request.max_tokens", kwargs["max_tokens"])
            if kwargs.get("temperature") is not None:
                span.set_attribute("gen_ai.request.temperature", kwargs["temperature"])
            if kwargs.get("top_p") is not None:
                span.set_attribute("gen_ai.request.top_p", kwargs["top_p"])
            if kwargs.get("top_k") is not None:
                span.set_attribute("gen_ai.request.top_k", kwargs["top_k"])
            if kwargs.get("stop_sequences"):
                span.set_attribute("gen_ai.request.stop_sequences", kwargs["stop_sequences"])

            # Always: message count and user prompt propagation
            if "messages" in kwargs:
                span.set_attribute("struct.input.message_count", len(kwargs["messages"]))
                _propagate_user_prompt_to_parent(sdk, kwargs["messages"])

            # Content: on the span and/or the call's operation.details event
            if sdk.capture_content:
                if "messages" in kwargs:
                    record_content(sdk, span, "gen_ai.input.messages", _to_input_messages(kwargs["messages"]))
                if kwargs.get("system"):
                    record_content(sdk, span, "gen_ai.system_instructions", _to_system_instructions(kwargs["system"]))
                if kwargs.get("tools"):
                    record_content(sdk, span, "gen_ai.tool.definitions", _safe_json(kwargs["tools"]))

        _safe(set_pre_call_attrs, site="anthropic.create.pre_call_attrs")

        try:
            result = yield f, args, kwargs
        except Exception as e:
            # Snapshot ``e`` outside the lambdas — ``except X as e`` unbinds
            # ``e`` at end-of-block, and ruff (correctly) flags closures that
            # reference it. These satellites run inside ``gen.throw`` on the
            # HOST error path, and two of them stringify the host's exception
            # (``str(exc)``; ``record_exception`` formats it internally) — a
            # hostile ``__str__`` raising a BASE exception would escape
            # ``_safe`` (Exception-only) and REPLACE the original exception
            # we're re-raising. ``record_span_error`` contains each step.
            exc = e
            # Exception text only in span-content modes.
            record_span_error(span, exc, sdk, "anthropic.create")
            raise
        if kwargs.get("stream") and span is not None:
            # The raw event stream: the response (and its usage) is still to
            # come, so the span ends when the stream does.
            def hand_off() -> None:
                nonlocal handed_off
                handed_off = _instrument_raw_stream(result, span, sdk, model, otel_logger, provider)

            _safe(hand_off, site="anthropic.create.raw_stream")
            if handed_off:
                return result  # noqa: B901
        _safe(lambda: _set_response_attrs(span, sdk, model, result, otel_logger, provider),
              site="anthropic.create.set_response_attrs")
        _safe(lambda: span.set_status(StatusCode.OK),
              site="anthropic.create.set_ok_status")
        return result  # noqa: B901


# ---------------------------------------------------------------------------
# messages.create(stream=True) — the raw event stream
# ---------------------------------------------------------------------------
#
# ``create(stream=True)`` returns the provider's ``Stream`` / ``AsyncStream`` of
# raw SSE events; usage, the response id and the content only arrive as the
# caller iterates. The SDK keeps the host's stream object (identity, type and
# every event unchanged) and swaps in an iterator that observes each event and
# ends the ``chat`` span exactly once: on exhaustion, an error or cancellation
# mid-stream, ``close()`` (which ``with`` / ``async with`` exit calls), or
# garbage collection of an abandoned stream. Mirrors struct-sdk-typescript's
# ``instrumentRawStream``. No ambient context is held across the caller's
# iteration: the span was detached when ``create()`` returned.

_ITERATOR_SLOT = "_iterator"
"""The attribute anthropic's ``Stream`` / ``AsyncStream`` iterate (``__iter__``,
``__next__`` and their async twins all read it). A stream without it keeps the
pre-0.2.32 behaviour: the span ends when ``create()`` returns."""


_TELEMETRY_SLOT = "_struct_raw_stream_telemetry"
"""Where a hooked stream keeps its ``_RawStreamTelemetry``, read by the
class-level close hook. The stream holds the telemetry, never the reverse."""


def _close_hook(original: Any) -> Any:
    """Stream / AsyncStream ``close``, hooked once at the class: a stream with
    telemetry ends its span after the provider's close (with the error, if it
    raised); any other stream just closes. The method stays bound to the
    stream, so cleanup the host defers (an ExitStack callback) keeps it alive."""
    if inspect.iscoroutinefunction(original):
        @functools.wraps(original)
        async def aclose(self: Any, *args: Any, **kwargs: Any) -> Any:
            telemetry = _attached_telemetry(self)
            try:
                result = await original(self, *args, **kwargs)
            except BaseException as e:
                if telemetry is not None:
                    telemetry.end((type(e), e, None))
                raise
            if telemetry is not None:
                telemetry.end(())
            return result
        hooked: Any = aclose
    else:
        @functools.wraps(original)
        def close(self: Any, *args: Any, **kwargs: Any) -> Any:
            telemetry = _attached_telemetry(self)
            try:
                result = original(self, *args, **kwargs)
            except BaseException as e:
                if telemetry is not None:
                    telemetry.end((type(e), e, None))
                raise
            if telemetry is not None:
                telemetry.end(())
            return result
        hooked = close
    setattr(hooked, "__struct_close_hook__", True)
    setattr(hooked, "__struct_original__", original)
    return hooked


def _attached_telemetry(stream: Any) -> Any:
    try:
        return vars(stream).get(_TELEMETRY_SLOT)
    except BaseException:  # noqa: BLE001 — never fail the host's close
        return None


_TEXT_BUDGET = _MAX_FIELD_SIZE + 1
"""Characters of text or reasoning one content block retains: one over the
exported field cap, so truncation (and its marker) still applies downstream."""
_MAX_TOOL_INPUT_DEPTH = 10_000
_JSON_STRUCTURE = re.compile(r'[\\"\[\]{}]')


def _parse_tool_input(raw: str) -> Any:
    """Tool arguments as JSON, or the raw text when malformed or nested deeper than
    ``_MAX_TOOL_INPUT_DEPTH``, where json stops on CPython 3.12 and 3.13: from 3.14
    json's nesting is bounded only by the C stack. The depth check is one pass over
    the structural characters; brackets inside strings do not count."""
    if not raw:
        return {}
    if raw.count("[") + raw.count("{") > _MAX_TOOL_INPUT_DEPTH:
        depth, in_string, escaped_at = 0, False, -1
        for match in _JSON_STRUCTURE.finditer(raw):
            char, at = match.group(), match.start()
            if in_string:
                if at == escaped_at:
                    continue
                if char == "\\":
                    escaped_at = at + 1
                elif char == '"':
                    in_string = False
            elif char == '"':
                in_string = True
            elif char in "[{":
                depth += 1
                if depth > _MAX_TOOL_INPUT_DEPTH:
                    return raw
            elif char in "]}":
                depth -= 1
    try:
        return json.loads(raw)
    except (ValueError, RecursionError):
        return raw


class _StreamAccumulator:
    """Rebuilds the final message from raw events, for ``_set_response_attrs``.

    Text, reasoning and tool arguments are kept only when content is captured;
    tool-use ids and names always are (tool-call linkage is structural).
    """

    def __init__(self, keep_text: bool) -> None:
        self._keep_text = keep_text
        self._seen = False
        self.id: Optional[str] = None
        self.model: Optional[str] = None
        self.stop_reason: Optional[str] = None
        self._usage: dict[str, Any] = {}
        self._blocks: dict[int, dict[str, Any]] = {}

    def _take_usage(self, usage: Any) -> None:
        for key in ("input_tokens", "output_tokens", "cache_read_input_tokens",
                    "cache_creation_input_tokens", "output_tokens_details", "iterations"):
            value = getattr(usage, key, None)
            if value is not None:
                self._usage[key] = value

    def add(self, event: Any) -> None:
        kind = getattr(event, "type", None)
        index = getattr(event, "index", None)
        if kind == "message_start":
            message = getattr(event, "message", None)
            self._seen = True
            self.id = getattr(message, "id", None)
            self.model = getattr(message, "model", None)
            self._take_usage(getattr(message, "usage", None))
        elif kind == "message_delta":
            self.stop_reason = getattr(getattr(event, "delta", None), "stop_reason", None) or self.stop_reason
            # Cumulative counts: output always, input/cache when the API sends them.
            self._take_usage(getattr(event, "usage", None))
        elif kind == "content_block_start" and isinstance(index, int):
            block = getattr(event, "content_block", None)
            block_type = getattr(block, "type", None)
            entry: dict[str, Any] = {"type": block_type}
            # Text pieces are collected in lists and joined once in
            # final_message: += on a stored str copies it on every delta.
            if block_type == "tool_use":
                # Linkage needs only the id and name; the arguments are content.
                entry.update(id=getattr(block, "id", None), name=getattr(block, "name", None))
                if self._keep_text:
                    entry["json"] = []
            elif block_type == "text" and self._keep_text:
                entry.update(text=[], budget=_TEXT_BUDGET)
                self._keep(entry, "text", getattr(block, "text", "") or "")
            elif block_type == "thinking" and self._keep_text:
                entry.update(thinking=[], budget=_TEXT_BUDGET)
                self._keep(entry, "thinking", getattr(block, "thinking", "") or "")
            elif block_type == "fallback":
                # The model that ``message_start`` named declined partway, and another one goes on.
                self.model = _get(_get(block, "to"), "model") or self.model
            self._blocks[index] = entry
        elif kind == "content_block_delta" and isinstance(index, int):
            open_block = self._blocks.get(index)
            delta = getattr(event, "delta", None)
            delta_type = getattr(delta, "type", None)
            if open_block is None:
                return
            if delta_type == "input_json_delta" and "json" in open_block:
                open_block["json"].append(getattr(delta, "partial_json", "") or "")
            elif delta_type == "text_delta" and "text" in open_block:
                self._keep(open_block, "text", getattr(delta, "text", "") or "")
            elif delta_type == "thinking_delta" and "thinking" in open_block:
                self._keep(open_block, "thinking", getattr(delta, "thinking", "") or "")

    @staticmethod
    def _keep(block: dict[str, Any], key: str, piece: str) -> None:
        """Text and reasoning are exported truncated to the field cap, so each block
        retains only that much (its own budget: a long reasoning block never
        crowds out the answer); tool arguments are always kept whole."""
        if block["budget"] <= 0 or not piece:
            return
        block[key].append(piece[: block["budget"]])
        block["budget"] -= len(piece)

    def final_message(self) -> Any:
        if not self._seen:
            return None
        content = []
        for index in sorted(self._blocks):
            entry = {key: "".join(value) if isinstance(value, list) else value
                     for key, value in self._blocks[index].items() if key != "budget"}
            raw = entry.pop("json", None)
            if raw is not None:
                entry["input"] = _parse_tool_input(raw)
            content.append(SimpleNamespace(**entry))
        return SimpleNamespace(
            id=self.id, model=self.model, stop_reason=self.stop_reason, content=content,
            usage=SimpleNamespace(**self._usage),
        )


class _RawStreamTelemetry:
    """Owns the ``chat`` span of one raw stream; ``end`` is idempotent and
    thread-safe (garbage collection may finalize on any thread)."""

    def __init__(self, span: trace.Span, sdk: "StructSDK", model: str, otel_logger: Any,
                 provider: str) -> None:
        # The creating call's tool-use queue, created here when none exists (as the
        # non-streaming path does on response): child tasks that pull events, and
        # whatever context finally ends the stream, all feed THIS queue.
        from struct_sdk.core import _ambient_pending_tool_calls

        pending = _ambient_pending_tool_calls()
        # The creating call's context: the stream may end (or be collected) in
        # another request's, whose session must not label this one's events.
        self._origin: Optional[contextvars.Context] = contextvars.copy_context()
        self._span, self._sdk, self._model = span, sdk, model
        self._otel_logger, self._provider = otel_logger, provider
        self._acc: Optional[_StreamAccumulator] = _StreamAccumulator(
            keep_text=bool(sdk.emit_events or sdk.emit_span_content))
        self._pending_tool_calls: Optional[_PendingToolCallQueue] = pending
        self._lock = threading.Lock()
        # Armed only once every hook is in place: a half-installed stream leaves
        # the span to create(), and these hooks must then never end it again.
        self.armed = False
        self._ended = False

    def release(self) -> None:
        """Drop what pins the creating request (its context and tool queue)."""
        self._origin = None
        self._pending_tool_calls = None
        self._acc = None

    def observe(self, event: Any) -> None:
        acc = self._acc
        if acc is not None:
            # Runs inside the host's next(): contained like every host-path satellite.
            _contain(lambda: acc.add(event), "anthropic.raw_stream.accumulate")
        # The response is complete at message_stop: end now, so a consumer that
        # acts on the terminal event (e.g. runs the tools) already has the
        # tool-use ids. Contained: the event's own getters may raise.
        def end_if_complete() -> None:
            if getattr(event, "type", None) == "message_stop":
                self.end(())

        _contain(end_if_complete, "anthropic.raw_stream.terminal")

    def end(self, exc: tuple) -> None:
        with self._lock:
            if self._ended or not self.armed:
                return
            self._ended = True
        acc, self._acc = self._acc, None  # release what was accumulated
        pending: Any = self._pending_tool_calls  # captured at create; always set here
        final: Any = None

        def build() -> None:
            nonlocal final
            if acc is not None:
                final = acc.final_message()

        # Its own guard: a fault rebuilding the message loses response attributes,
        # never the span's end.
        _contain(build, "anthropic.raw_stream.final_message")
        origin = self._origin or contextvars.copy_context()  # set until the one end
        try:
            _contain(
                lambda: origin.run(
                    _finish_stream_span_with_final,
                    self._span, final, self._sdk, self._model, self._otel_logger, exc,
                    self._provider, pending_tool_calls=pending,
                ),
                "anthropic.raw_stream.end",
            )
        finally:
            # Ended: drop what pins the creating request (its whole context and
            # tool queue) for as long as the host keeps the stream object.
            self._origin = None
            self._pending_tool_calls = None


class _ObservedEvents:
    """The stream's iterator, observed: every event passes through unchanged."""

    __slots__ = ("_inner", "_telemetry")

    def __init__(self, inner: Any, telemetry: _RawStreamTelemetry) -> None:
        self._inner, self._telemetry = inner, telemetry

    def __iter__(self) -> "_ObservedEvents":
        return self

    def __del__(self) -> None:
        # The stream was collected without ending: GC ends the span. (No
        # weakref.finalize: its first use registers a process exit hook.)
        try:
            self._telemetry.end(())
        except BaseException:  # noqa: BLE001 — never raise out of a finalizer
            pass

    def __next__(self) -> Any:
        try:
            event = next(self._inner)
        except StopIteration:
            self._telemetry.end(())
            raise
        except BaseException as e:
            # No traceback read here: a host exception's __traceback__ getter
            # can raise, and nothing may replace the host's error.
            self._telemetry.end((type(e), e, None))
            raise
        self._telemetry.observe(event)
        return event


class _ObservedAsyncEvents:
    __slots__ = ("_inner", "_telemetry")

    def __init__(self, inner: Any, telemetry: _RawStreamTelemetry) -> None:
        self._inner, self._telemetry = inner, telemetry

    def __aiter__(self) -> "_ObservedAsyncEvents":
        return self

    def __del__(self) -> None:
        try:
            self._telemetry.end(())
        except BaseException:  # noqa: BLE001 — never raise out of a finalizer
            pass

    async def __anext__(self) -> Any:
        try:
            event = await self._inner.__anext__()
        except StopAsyncIteration:
            self._telemetry.end(())
            raise
        except BaseException as e:
            self._telemetry.end((type(e), e, None))
            raise
        self._telemetry.observe(event)
        return event


def _instrument_raw_stream(
    stream: Any, span: trace.Span, sdk: "StructSDK", model: str, otel_logger: Any, provider: str,
) -> bool:
    """Make ``stream`` end ``span`` when it ends. False when it can't be hooked
    (the caller then ends the span now, as before)."""
    # Another tracer may hand back a proxy around the provider's stream (ddtrace's
    # wrapt TracedStream): hook the stream it wraps, which the proxy delegates to.
    for _ in range(8):
        if getattr(type(stream), "close", None) is not None or not hasattr(stream, "__wrapped__"):
            break
        stream = stream.__wrapped__
    inner = getattr(stream, _ITERATOR_SLOT, None)
    class_close = getattr(type(stream), "close", None)
    if inner is None or class_close is None:
        return False
    if "close" in getattr(stream, "__dict__", {}):
        # Someone already replaced close on this instance (the host, another
        # tracer): calling the class's would bypass their cleanup. Decline.
        return False
    if not getattr(class_close, "__struct_close_hook__", False):
        # The class overrides close below the hooked Stream / AsyncStream: its
        # close would never reach the hook. Decline.
        return False
    telemetry = _RawStreamTelemetry(span, sdk, model, otel_logger, provider)
    inner_async = hasattr(inner, "__anext__")
    observed: Any = _ObservedAsyncEvents(inner, telemetry) if inner_async else _ObservedEvents(inner, telemetry)
    # close stays the class's own method (the class-level hook reads this slot),
    # so a host that keeps ``stream.close`` for later cleanup keeps the stream.
    setattr(stream, _TELEMETRY_SLOT, telemetry)
    try:
        setattr(stream, _ITERATOR_SLOT, observed)
    except BaseException:
        # Half-installed: detach the telemetry, and let go of the creating
        # request's context; create() ends the span itself.
        _contain(lambda: delattr(stream, _TELEMETRY_SLOT), "anthropic.raw_stream.detach")
        telemetry.release()
        raise
    telemetry.armed = True
    return True


def _wrap_create(original: Any, tracer: trace.Tracer, sdk: StructSDK, otel_logger: Any, is_async: bool) -> Any:
    # All host-boundary mechanics (prime / error-forward / complete, each
    # BaseException-contained) live in the shared drivers — the choke point.
    # This wrapper only binds the provider's telemetry generator.
    if is_async:
        @functools.wraps(original)
        async def wrapper(*args: Any, **kwargs: Any) -> Any:
            return await drive_instrumented_call_async(
                lambda: _create_common(original, args, kwargs, tracer, sdk, otel_logger),
                original, args, kwargs,
                site="anthropic.create.async",
            )
    else:
        @functools.wraps(original)
        def wrapper(*args: Any, **kwargs: Any) -> Any:
            return drive_instrumented_call(
                lambda: _create_common(original, args, kwargs, tracer, sdk, otel_logger),
                original, args, kwargs,
                site="anthropic.create.sync",
            )

    wrapper.__struct_wrapped__ = True  # type: ignore[attr-defined]  # ty: ignore[invalid-assignment]
    wrapper.__struct_original__ = original  # type: ignore[attr-defined]  # ty: ignore[invalid-assignment]
    return wrapper


# ---------------------------------------------------------------------------
# messages.stream — context manager wrapping
# ---------------------------------------------------------------------------

def _resolve_final_message_sync(stream: Any) -> Any:
    """Best-effort final message from a SYNC stream. Never raises."""
    if stream is None:
        return None
    try:
        getter = getattr(stream, "get_final_message", None)
        if getter is None:
            return None
        result = getter()
        if inspect.isawaitable(result):
            # An async stream surfaced through the sync finish path — we can't
            # await here. Close the coroutine (no unawaited warning) and record
            # nothing rather than attach attrs read off a coroutine object.
            if inspect.iscoroutine(result):
                result.close()
            return None
        return result
    except Exception:  # noqa: BLE001 — partial/aborted streams have no final message
        return None


async def _resolve_final_message_async(stream: Any) -> Any:
    """Best-effort final message from an ASYNC stream. Never raises.

    Anthropic's ``AsyncMessageStream.get_final_message()`` is a coroutine —
    it must be awaited (calling it synchronously yields a coroutine object,
    which used to silently drop every response attribute from async streaming
    spans). Sync-shaped fakes are tolerated too.
    """
    if stream is None:
        return None
    try:
        getter = getattr(stream, "get_final_message", None)
        if getter is None:
            return None
        result = getter()
        if inspect.isawaitable(result):
            result = await result
        return result
    except Exception:  # noqa: BLE001 — partial/aborted streams have no final message
        return None


def _finish_stream_span_with_final(
    span: trace.Span, final_msg: Any, sdk: "StructSDK", model: str, otel_logger: Any, exc: tuple,
    provider: str = "anthropic", *, pending_tool_calls: Any = _AMBIENT,
) -> None:
    """End the streaming ``chat`` span EXACTLY ONCE on block exit: populate
    response attributes from the already-resolved final message (best-effort —
    the stream may have been left partially consumed), set status, and end. All
    contained so a broken stream can never fault the host's ``with`` block."""

    def body() -> None:
        if final_msg is not None:
            _set_response_attrs(span, sdk, model, final_msg, otel_logger, provider,
                                pending_tool_calls=pending_tool_calls)
        if exc and exc[0] is not None:
            record_span_error(span, exc[1], sdk, "anthropic.stream.finish")
        else:
            span.set_status(StatusCode.OK)

    # Contained separately, BaseException-safe (a failing log handler included):
    # whatever happens to the attributes, the span still ends.
    _contain(body, "anthropic.stream.finish")
    _contain(span.end, "anthropic.stream.end")


def _finish_stream_span(
    span: trace.Span, stream: Any, sdk: "StructSDK", model: str, otel_logger: Any, exc: tuple,
    provider: str = "anthropic",
) -> None:
    """Sync finish: resolve the final message synchronously, then finish."""
    _finish_stream_span_with_final(
        span, _resolve_final_message_sync(stream), sdk, model, otel_logger, exc, provider,
    )


async def _finish_stream_span_async(
    span: trace.Span, stream: Any, sdk: "StructSDK", model: str, otel_logger: Any, exc: tuple,
    provider: str = "anthropic",
) -> None:
    """Async finish: AWAIT the final message, then finish.

    try/finally, not try/except: ``CancelledError`` is a ``BaseException`` and
    must keep propagating (swallowing it would suppress task cancellation),
    but the span must STILL end exactly once on that path — this helper is
    awaited from ``__aexit__``'s ``finally``, so a leak here is permanent.
    """
    final_msg = None
    try:
        final_msg = await _resolve_final_message_async(stream)
    finally:
        _finish_stream_span_with_final(
            span, final_msg, sdk, model, otel_logger, exc, provider,
        )


def _own_request(span: trace.Span) -> Any:
    """Name ``span`` as the owner of the request that a stream manager sends on enter."""
    window: list[Any] = []
    _contain(lambda: window.append(suppress_genai_token(owner=span)), "anthropic.stream.own_request")
    return window[0] if window else None


class _TracedStreamManager:
    """Wraps a sync Anthropic ``MessageStreamManager`` so the chat span ends
    exactly once when the customer's ``with`` block exits (the only guaranteed
    single termination point), without making the span the ambient current
    context across iteration."""

    def __init__(
        self, inner: Any, span: trace.Span, sdk: "StructSDK", model: str, otel_logger: Any,
        provider: str = "anthropic",
    ) -> None:
        self._inner = inner
        self._stream: Any = None
        self._ended = False
        # Back-compat: downstream code may read these stashed attrs.
        self._struct_span = span
        self._struct_sdk = sdk
        self._struct_model = model
        self._struct_logger = otel_logger
        self._struct_provider = provider

    def __enter__(self) -> Any:
        # Anthropic does request setup on enter, so __enter__ can raise
        # (auth/connection). If it does, __exit__ never runs — end the span here
        # or it leaks unexported. Re-raise so the customer still sees their error.
        window = _own_request(self._struct_span)
        try:
            self._stream = self._inner.__enter__()
        except BaseException as e:
            self._finish_once((type(e), e, e.__traceback__))
            raise
        finally:
            _contain(lambda: reset_genai(window), "anthropic.stream.release_request")
        return self._stream

    def __exit__(self, *exc: Any) -> Any:
        try:
            return self._inner.__exit__(*exc)
        finally:
            self._finish_once(exc)

    def _finish_once(self, exc: Any) -> None:
        if not self._ended:
            self._ended = True
            _finish_stream_span(
                self._struct_span, self._stream, self._struct_sdk,
                self._struct_model, self._struct_logger, exc,
                self._struct_provider,
            )

    def __getattr__(self, name: str) -> Any:
        # Delegate unknown attributes to the wrapped manager (e.g. .text_stream).
        return getattr(object.__getattribute__(self, "_inner"), name)


class _TracedAsyncStreamManager:
    """Async twin of ``_TracedStreamManager``."""

    def __init__(
        self, inner: Any, span: trace.Span, sdk: "StructSDK", model: str, otel_logger: Any,
        provider: str = "anthropic",
    ) -> None:
        self._inner = inner
        self._stream: Any = None
        self._ended = False
        self._struct_span = span
        self._struct_sdk = sdk
        self._struct_model = model
        self._struct_logger = otel_logger
        self._struct_provider = provider

    async def __aenter__(self) -> Any:
        # See _TracedStreamManager.__enter__: a failed enter must still end the
        # span (it would otherwise leak unexported), then re-raise.
        window = _own_request(self._struct_span)
        try:
            self._stream = await self._inner.__aenter__()
        except BaseException as e:
            await self._finish_once((type(e), e, e.__traceback__))
            raise
        finally:
            _contain(lambda: reset_genai(window), "anthropic.stream.release_request")
        return self._stream

    async def __aexit__(self, *exc: Any) -> Any:
        try:
            return await self._inner.__aexit__(*exc)
        finally:
            await self._finish_once(exc)

    async def _finish_once(self, exc: Any) -> None:
        # AWAIT the async finish: AsyncMessageStream.get_final_message() is a
        # coroutine, and the exactly-once flag is flipped BEFORE the await so a
        # re-entrant finish can never run the body twice.
        if not self._ended:
            self._ended = True
            await _finish_stream_span_async(
                self._struct_span, self._stream, self._struct_sdk,
                self._struct_model, self._struct_logger, exc,
                self._struct_provider,
            )

    def __getattr__(self, name: str) -> Any:
        return getattr(object.__getattribute__(self, "_inner"), name)


def _wrap_stream(original: Any, tracer: trace.Tracer, sdk: StructSDK, otel_logger: Any, is_async: bool) -> Any:
    """Wrap messages.stream() to trace the streaming context manager.

    The returned manager is wrapped in ``_TracedStreamManager`` /
    ``_TracedAsyncStreamManager`` so the ``chat`` span ENDS exactly once when the
    customer's ``with``/``async with`` block exits, with response attributes
    populated from the accumulated final message (best-effort). The span is never
    made the ambient current context across iteration — there is no token to
    detach on a foreign task. (Pre-fix this wrapper only stashed the span and
    never ended it, dropping every streaming chat from telemetry.)
    """
    if is_async:
        # NOTE: Anthropic's async ``messages.stream()`` is a SYNC method that
        # returns an ``AsyncMessageStreamManager`` — customers write
        # ``async with client.messages.stream(...) as s:`` WITHOUT awaiting the
        # call. So this wrapper must be SYNC and return the manager directly
        # (the async work lives in the manager's __aenter__/__aexit__). Making it
        # ``async def`` would return a coroutine and break ``async with``.
        @functools.wraps(original)
        def wrapper(*args: Any, **kwargs: Any) -> Any:
            from struct_sdk.core import _current_session_id, _safe, is_genai_suppressed
            model = kwargs.get("model", "unknown")
            provider = _detect_provider(args[0] if args else kwargs.get("self"))
            propagate_provider_to_parent(provider)

            # Suppression path: a framework layer (LangChain handler, or a
            # framework's own inference span) already owns the chat span.
            # Don't create a duplicate; pass through.
            if is_genai_suppressed() or framework_owns_current_span():
                return original(*args, **kwargs)

            span: Optional[trace.Span] = None

            def start() -> None:
                nonlocal span
                span = tracer.start_span(f"chat {model}", kind=trace.SpanKind.CLIENT)

            _safe(start, site="anthropic.stream.start_span_async")

            if span is not None:
                def set_pre_call_attrs() -> None:
                    assert span is not None
                    span.set_attribute("gen_ai.operation.name", "chat")
                    span.set_attribute("gen_ai.provider.name", provider)
                    span.set_attribute("gen_ai.request.model", model)
                    session_id = _current_session_id.get(None)
                    if session_id:
                        span.set_attribute("gen_ai.conversation.id", session_id)
                    if "messages" in kwargs:
                        span.set_attribute("struct.input.message_count", len(kwargs["messages"]))
                        _propagate_user_prompt_to_parent(sdk, kwargs["messages"])
                    if sdk.capture_content and "messages" in kwargs:
                        record_content(sdk, span, "gen_ai.input.messages", _to_input_messages(kwargs["messages"]))
                        if kwargs.get("system"):
                            record_content(sdk, span, "gen_ai.system_instructions", _to_system_instructions(kwargs["system"]))
                    if sdk.capture_content and kwargs.get("tools"):
                        record_content(sdk, span, "gen_ai.tool.definitions", _safe_json(kwargs["tools"]))

                _safe(set_pre_call_attrs, site="anthropic.stream.pre_call_attrs")

            try:
                stream_manager = original(*args, **kwargs)
            except BaseException as setup_exc:
                # Synchronous setup failure: no manager exists, so lifecycle
                # ownership never reaches the traced manager — end the span
                # here (error recorded; no final message, the stream was
                # never entered) and re-raise the host's exception unchanged.
                if span is not None:
                    exc_snapshot = (type(setup_exc), setup_exc, setup_exc.__traceback__)
                    _safe(
                        lambda: _finish_stream_span_with_final(
                            cast("trace.Span", span), None, sdk, model, otel_logger, exc_snapshot, provider,
                        ),
                        site="anthropic.stream.setup_failure_finish",
                    )
                raise

            if span is None:
                return stream_manager
            # Wrap so the chat span ENDS exactly once on block exit (was leaked).
            result: Any = stream_manager

            def wrap_mgr() -> None:
                nonlocal result
                result = _TracedAsyncStreamManager(stream_manager, cast("trace.Span", span), sdk, model, otel_logger, provider)

            _safe(wrap_mgr, site="anthropic.stream.wrap_async")
            return result
    else:
        @functools.wraps(original)
        def wrapper(*args: Any, **kwargs: Any) -> Any:
            from struct_sdk.core import _current_session_id, _safe, is_genai_suppressed
            model = kwargs.get("model", "unknown")
            provider = _detect_provider(args[0] if args else kwargs.get("self"))
            propagate_provider_to_parent(provider)

            # Suppression path: a framework layer (LangChain handler, or a
            # framework's own inference span) already owns the chat span.
            # Don't create a duplicate; pass through.
            if is_genai_suppressed() or framework_owns_current_span():
                return original(*args, **kwargs)

            span: Optional[trace.Span] = None

            def start() -> None:
                nonlocal span
                span = tracer.start_span(f"chat {model}", kind=trace.SpanKind.CLIENT)

            _safe(start, site="anthropic.stream.start_span")

            if span is not None:
                def set_pre_call_attrs() -> None:
                    assert span is not None
                    span.set_attribute("gen_ai.operation.name", "chat")
                    span.set_attribute("gen_ai.provider.name", provider)
                    span.set_attribute("gen_ai.request.model", model)
                    session_id = _current_session_id.get(None)
                    if session_id:
                        span.set_attribute("gen_ai.conversation.id", session_id)
                    if "messages" in kwargs:
                        span.set_attribute("struct.input.message_count", len(kwargs["messages"]))
                        _propagate_user_prompt_to_parent(sdk, kwargs["messages"])
                    if sdk.capture_content and "messages" in kwargs:
                        record_content(sdk, span, "gen_ai.input.messages", _to_input_messages(kwargs["messages"]))
                        if kwargs.get("system"):
                            record_content(sdk, span, "gen_ai.system_instructions", _to_system_instructions(kwargs["system"]))
                    if sdk.capture_content and kwargs.get("tools"):
                        record_content(sdk, span, "gen_ai.tool.definitions", _safe_json(kwargs["tools"]))

                _safe(set_pre_call_attrs, site="anthropic.stream.pre_call_attrs")

            try:
                stream_manager = original(*args, **kwargs)
            except BaseException as setup_exc:
                # Synchronous setup failure: no manager exists, so lifecycle
                # ownership never reaches the traced manager — end the span
                # here (error recorded; no final message, the stream was
                # never entered) and re-raise the host's exception unchanged.
                if span is not None:
                    exc_snapshot = (type(setup_exc), setup_exc, setup_exc.__traceback__)
                    _safe(
                        lambda: _finish_stream_span_with_final(
                            cast("trace.Span", span), None, sdk, model, otel_logger, exc_snapshot, provider,
                        ),
                        site="anthropic.stream.setup_failure_finish",
                    )
                raise

            if span is None:
                return stream_manager
            # Wrap so the chat span ENDS exactly once on block exit (was leaked).
            result: Any = stream_manager

            def wrap_mgr() -> None:
                nonlocal result
                result = _TracedStreamManager(stream_manager, cast("trace.Span", span), sdk, model, otel_logger, provider)

            _safe(wrap_mgr, site="anthropic.stream.wrap_sync")
            return result

    wrapper.__struct_wrapped__ = True  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    wrapper.__struct_original__ = original  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    return wrapper


# ---------------------------------------------------------------------------
# Response attribute extraction
# ---------------------------------------------------------------------------

def _iter_tool_uses(content_blocks: Any) -> list[tuple[str, str]]:
    """Walk response content blocks and yield (tool_name, tool_use_id) pairs.

    Pure helper — no side effects. Used to (a) emit events and output messages,
    and (b) populate the SDK-internal pending-tool-calls contextvar so that
    ``@struct.tool()`` spans get auto-linked to the originating tool_use.
    """
    result: list[tuple[str, str]] = []
    if not content_blocks:
        return result
    for block in content_blocks:
        block_type = None
        if hasattr(block, "type"):
            block_type = getattr(block, "type", None)
        elif isinstance(block, dict):
            block_type = block.get("type")
        if block_type != "tool_use":
            continue
        if hasattr(block, "name"):
            name = getattr(block, "name", "") or ""
            tool_id = getattr(block, "id", "") or ""
        else:
            name = (block.get("name") or "") if isinstance(block, dict) else ""
            tool_id = (block.get("id") or "") if isinstance(block, dict) else ""
        if name and tool_id:
            result.append((name, tool_id))
    return result


def _record_pending_tool_calls(content_blocks: Any, into: Any = _AMBIENT) -> None:
    """Push every tool_use (name, id) from the response into the SDK contextvar.

    ``into`` selects a captured queue: the creating agent scope's queue or
    the ambient queue created for a raw stream outside an agent. The default
    uses the current context's queue; passing None skips recording.

    Always runs (not gated on content-capture mode) — the linkage between a
    chat span and its child execute_tool spans is structural, not content.
    """
    from struct_sdk.core import _ambient_pending_tool_calls
    pairs = _iter_tool_uses(content_blocks)
    if not pairs or into is None:
        return
    pending = _ambient_pending_tool_calls() if into is _AMBIENT else into
    pending.enqueue(pairs)


def _get(obj: Any, key: str) -> Any:
    return obj.get(key) if isinstance(obj, dict) else getattr(obj, key, None)


def _native_usage(response: Any) -> dict[str, int]:
    """The call's tokens (a streamed response has none here). Anthropic's totals
    cover only the attempt that answered, so where ``iterations`` lists the
    attempts this adds them up. ``input_tokens`` excludes the cache, so the
    inclusive total adds it back."""
    usage = getattr(response, "usage", None)
    if usage is None:
        return {}

    def total(name: str) -> int:
        return sum(_get(attempt, name) or 0 for attempt in attempts)

    listed = _get(usage, "iterations")
    attempts = [
        attempt for attempt in (listed if isinstance(listed, list) else ())
        if _get(attempt, "type") in ("message", "fallback_message")
    ] or [usage]
    cache_read, cache_creation = total("cache_read_input_tokens"), total("cache_creation_input_tokens")
    thinking = _get(_get(usage, "output_tokens_details"), "thinking_tokens")
    return {
        "input_tokens": total("input_tokens") + cache_read + cache_creation,
        "output_tokens": total("output_tokens"),
        "cache_read": cache_read,
        "cache_creation": cache_creation,
        "reasoning": thinking if isinstance(thinking, int) else 0,
    }


def _set_response_attrs(
    span: trace.Span, sdk: StructSDK, model: str, response: Any, otel_logger: Any = None,
    provider: str = "anthropic", *, pending_tool_calls: Any = _AMBIENT,
) -> None:
    if not hasattr(response, "usage"):
        return

    usage = _native_usage(response)
    span.set_attribute("gen_ai.usage.input_tokens", usage.get("input_tokens", 0))
    span.set_attribute("gen_ai.usage.output_tokens", usage.get("output_tokens", 0))
    for key, attribute in (
        ("cache_read", "gen_ai.usage.cache_read.input_tokens"),
        ("cache_creation", "gen_ai.usage.cache_creation.input_tokens"),
        ("reasoning", "gen_ai.usage.reasoning.output_tokens"),
    ):
        if usage.get(key):
            span.set_attribute(attribute, usage[key])

    if hasattr(response, "model"):
        span.set_attribute("gen_ai.response.model", response.model)
    if hasattr(response, "stop_reason") and response.stop_reason:
        span.set_attribute("gen_ai.response.finish_reasons", [response.stop_reason])
    if hasattr(response, "id"):
        span.set_attribute("gen_ai.response.id", response.id)

    if hasattr(response, "content"):
        # Populate pending tool_use ids for @struct.tool() auto-linkage.
        # Runs unconditionally — independent of content-capture mode.
        _record_pending_tool_calls(response.content, into=pending_tool_calls)

        finish_reason = getattr(response, "stop_reason", None)

        if sdk.capture_content:
            record_content(sdk, span, "gen_ai.output.messages", _to_output_messages(response.content, finish_reason))




# ---------------------------------------------------------------------------
# Message serialization — Anthropic format → OTel GenAI spec format
#
# ``_truncate_field`` / ``_truncate_parts`` / ``_truncate_and_serialize`` /
# ``_safe_json`` are aliased at module top from ``struct_sdk._genai_content``
# (the shared, provider-agnostic implementations). The functions below are the
# Anthropic-specific mappers that convert Anthropic message/response shapes into
# spec ``parts`` and then serialize via those shared helpers.
# ---------------------------------------------------------------------------

def _to_input_messages(messages: list) -> str:
    """Convert Anthropic messages list to GenAI spec input messages format.

    Spec format: [{"role": "user", "parts": [{"type": "text", "content": "..."}]}, ...]
    """
    try:
        result = []
        for msg in messages:
            if isinstance(msg, dict):
                role = msg.get("role", "user")
                content = msg.get("content")
            else:
                role = getattr(msg, "role", "user")
                content = getattr(msg, "content", None)

            parts = _content_to_parts(content)
            result.append({"role": role, "parts": parts})

        return _truncate_and_serialize(result)
    except Exception:
        return json.dumps([], default=str)


def _to_output_messages(content_blocks: list, finish_reason: str | None) -> str:
    """Convert Anthropic response content blocks to GenAI spec output messages format.

    Spec format: [{"role": "assistant", "parts": [...], "finish_reason": "stop"}]
    """
    try:
        parts = []
        for block in content_blocks:
            block_type = getattr(block, "type", None)
            if block_type == "text":
                parts.append({"type": "text", "content": getattr(block, "text", "")})
            elif block_type == "tool_use":
                part: dict[str, Any] = {
                    "type": "tool_call",
                    "name": getattr(block, "name", ""),
                }
                tool_id = getattr(block, "id", None)
                if tool_id:
                    part["id"] = tool_id
                tool_input = getattr(block, "input", None)
                if tool_input is not None:
                    part["arguments"] = tool_input
                parts.append(part)
            elif block_type == "thinking":
                parts.append({"type": "reasoning", "content": getattr(block, "thinking", "")})
            else:
                parts.append({"type": block_type or "unknown"})

        msg: dict[str, Any] = {"role": "assistant", "parts": parts}
        if finish_reason:
            # Map Anthropic stop reasons to spec finish reasons
            reason_map = {
                "end_turn": "stop",
                "stop_sequence": "stop",
                "max_tokens": "length",
                "tool_use": "tool_call",
            }
            msg["finish_reason"] = reason_map.get(finish_reason, finish_reason)

        return _truncate_and_serialize([msg])
    except Exception:
        return json.dumps([], default=str)


def _to_system_instructions(system: Any) -> str:
    """Convert Anthropic system prompt to GenAI spec system_instructions format.

    Spec format: [{"type": "text", "content": "..."}]
    """
    try:
        if isinstance(system, str):
            return _truncate_and_serialize([{"type": "text", "content": system}])
        elif isinstance(system, list):
            parts = _content_to_parts(system)
            return _truncate_and_serialize(parts)
        return json.dumps([], default=str)
    except Exception:
        return json.dumps([], default=str)


def _flag_is_true(item: Any, key: str) -> bool:
    """Read a boolean flag defensively. A hostile ``get`` override (dict
    subclass) or a raising property must not poison the whole message
    capture — callers replace the ENTIRE parts payload with ``[]`` on an
    escape from ``_content_to_parts`` — so an unreadable flag is simply
    absent while the rest of the block survives. Local helper (not
    ``core._safe_probe``) to keep this module cycle-free. Mirrors TS
    ``flagIsTrue`` in anthropic-content.ts — keep in lockstep."""
    try:
        value = item.get(key) if isinstance(item, dict) else getattr(item, key, None)
    except Exception:
        return False
    return value is True


def _content_to_parts(content: Any) -> list[dict[str, Any]]:
    """Convert Anthropic content (string, list of blocks, or tool_result) to spec parts."""
    if content is None:
        return []
    if isinstance(content, str):
        return [{"type": "text", "content": content}]
    if isinstance(content, list):
        parts = []
        for item in content:
            if isinstance(item, dict):
                item_type = item.get("type")
                if item_type == "text":
                    parts.append({"type": "text", "content": item.get("text", "")})
                elif item_type == "tool_use":
                    part: dict[str, Any] = {"type": "tool_call", "name": item.get("name", "")}
                    if item.get("id"):
                        part["id"] = item["id"]
                    if item.get("input") is not None:
                        part["arguments"] = item["input"]
                    parts.append(part)
                elif item_type == "tool_result":
                    part2: dict[str, Any] = {"type": "tool_call_response"}
                    if item.get("tool_use_id"):
                        part2["id"] = item["tool_use_id"]
                    part2["response"] = item.get("content", "")
                    if _flag_is_true(item, "is_error"):
                        part2["is_error"] = True
                    parts.append(part2)
                elif item_type == "image":
                    source = item.get("source", {})
                    if source.get("type") == "base64":
                        parts.append({
                            "type": "blob",
                            "modality": "image",
                            "content": source.get("data", "")[:256] + "...",
                            "mime_type": source.get("media_type"),
                        })
                    elif source.get("type") == "url":
                        parts.append({
                            "type": "uri",
                            "modality": "image",
                            "uri": source.get("url", ""),
                        })
                else:
                    parts.append({"type": item_type or "unknown"})
            elif hasattr(item, "type"):
                # Anthropic SDK objects
                item_type = item.type
                if item_type == "text":
                    parts.append({"type": "text", "content": getattr(item, "text", "")})
                elif item_type == "tool_use":
                    part3: dict[str, Any] = {"type": "tool_call", "name": getattr(item, "name", "")}
                    if getattr(item, "id", None):
                        part3["id"] = item.id
                    if getattr(item, "input", None) is not None:
                        part3["arguments"] = item.input
                    parts.append(part3)
                elif item_type == "tool_result":
                    part4: dict[str, Any] = {"type": "tool_call_response"}
                    if getattr(item, "tool_use_id", None):
                        part4["id"] = item.tool_use_id
                    part4["response"] = getattr(item, "content", "")
                    if _flag_is_true(item, "is_error"):
                        part4["is_error"] = True
                    parts.append(part4)
                else:
                    parts.append({"type": item_type})
            elif isinstance(item, str):
                parts.append({"type": "text", "content": item})
        return parts
    return [{"type": "text", "content": str(content)}]


def _propagate_user_prompt_to_parent(sdk: StructSDK, messages: list) -> None:
    """Set the last user message on the parent invoke_agent span if present.

    Anthropic-specific: extract the LAST user message's spec parts from the
    Anthropic ``messages`` list, then hand them to the shared, provider-agnostic
    ``propagate_user_prompt_to_parent`` (write-once stamp on the ambient
    ``_current_agent_span``). Lets the waterfall UI show what the user asked
    without drilling into the child chat span.
    """
    if not (sdk.emit_events or sdk.emit_span_content):
        return  # content capture off: the prompt is content too
    try:
        last_user_parts = None
        for msg in reversed(messages):
            role = msg.get("role") if isinstance(msg, dict) else getattr(msg, "role", None)
            if role == "user":
                content = msg.get("content") if isinstance(msg, dict) else getattr(msg, "content", None)
                last_user_parts = _content_to_parts(content)
                break
        propagate_user_prompt_to_parent(last_user_parts)
    except Exception:
        pass  # Never break the application for telemetry
