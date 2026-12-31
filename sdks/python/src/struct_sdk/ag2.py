"""AG2 auto-instrumentation — OTel GenAI semantic conventions.

AG2 0.x (the ``autogen`` package: ``ConversableAgent``, group chats) sends
every model call through ``autogen.oai.client.OpenAIWrapper.create`` and every
tool call through ``ConversableAgent.execute_function`` /
``a_execute_function``. Struct wraps those three:

- ``OpenAIWrapper.create`` -> ``chat {model}`` (CLIENT). The span describes the
  request AG2 actually sent: AG2 merges the call's config UNDER each client's
  config, picks the client by routing and fallback, and instantiates message
  templates, so Struct reads the merged config and built params of the attempt
  that answered (observed from ``OpenAIWrapper._construct_create_params``,
  never recomputed). Model, provider (the ``api_type`` mapped to the GenAI
  name, V2 variants included), settings and tool definitions come from there;
  usage, finish reasons, response id and model from the response — AG2's
  ``ChatCompletion`` shape or the V2 clients' ``UnifiedResponse`` — and content
  per ``ContentCaptureMode`` (below). ``struct.suppress_genai`` is held during
  the call, so Struct's OpenAI and Anthropic patches under AG2's Responses and
  Anthropic clients add no second span or record; they report the provider's
  own usage to this span instead, because AG2's conversion drops the cache
  counts. ``stream=True`` calls are recorded too: AG2 returns the assembled
  response.
- ``execute_function`` / ``a_execute_function`` -> ``execute_tool {name}`` with
  the call id, arguments and result (when content is captured); a failed
  execution is ``error.type = "tool_error"``.

AG2's own OpenTelemetry instrumentation (0.x ``autogen.opentelemetry``,
1.x ``TelemetryMiddleware``) is opt-in. When it is on, its spans own the calls:
Struct's model wrapper and its OpenAI/Anthropic patches defer under AG2's
recording inference spans (``chat``, ``text_completion``, ``generate_content``).
Its tool wrappers defer under AG2's recording ``execute_tool`` spans. Struct
leaves ``OpenAIWrapper.create`` alone if AG2's ``instrument_llm_wrapper``
already wrapped it. A span processor stamps the enclosing ``struct.agent()``
session on AG2's spans as they start: on Struct's tracer provider, and in
full-app attach mode also on the host's provider, which AG2's instrumentation
usually writes to.

Content follows ``ContentCaptureMode`` like the provider patches: a
call's ``gen_ai.input.messages`` (the messages AG2 sent, system messages kept
as chat history), ``gen_ai.tool.definitions`` and ``gen_ai.output.messages``
are built once and handed to ``_operation_details.record_content``, which puts
them on Struct's ``chat`` span in span modes and on the call's one
``gen_ai.client.inference.operation.details`` record (written when that span
ends) in event modes. They are recorded before the span ends, so a failed call
keeps its input. In ``none`` the messages are counted, never mapped, and the
answer is not read. Under AG2's own inference span Struct records no span and
no content for the call: AG2's span, and the content AG2 itself writes on it,
are AG2's.

AG2 1.x (the ``ag2`` package) has no ``autogen`` module: only the session
processor applies there.

Auto-applied by ``struct.init()`` when AG2 is installed.
"""

from __future__ import annotations

import functools
import json
from contextvars import ContextVar
from typing import TYPE_CHECKING, Any, Generator, Optional

from opentelemetry import trace
from opentelemetry.sdk.trace import SpanProcessor, TracerProvider
from opentelemetry.trace import StatusCode

from struct_sdk._genai_content import (
    AG2_SCOPE,
    _contain,
    collect_native_usage,
    drive_instrumented_call,
    drive_instrumented_call_async,
    framework_owns_current_span,
    guarded_client_span,
    propagate_provider_to_parent,
    propagate_user_prompt_to_parent,
    record_span_error,
    safe_json,
    stop_collecting_native_usage,
    truncate_and_serialize,
)
from struct_sdk._logging import own_logger
from struct_sdk._operation_details import record_content

if TYPE_CHECKING:
    from struct_sdk.core import StructSDK

logger = own_logger("struct_sdk.ag2")

_TRACER_NAME = "struct-sdk-ag2"
_MAX_TOOL_FIELD = 8192

# AG2 ``api_type`` -> GenAI conventions' ``gen_ai.provider.name``. The V2
# clients (``openai_v2``, ``responses_v2``, ``anthropic_v2``, ``bedrock_v2``)
# are AG2 implementations of the same providers: ``_provider_name`` strips the
# suffix.
_PROVIDER_NAMES = {
    "openai": "openai",
    "responses": "openai",
    "azure": "azure.ai.openai",
    "anthropic": "anthropic",
    "bedrock": "aws.bedrock",
    "google": "gcp.gemini",
    "gemini": "gcp.gemini",
    "mistral": "mistral",
    # ⚠️ 2026-12-04: `together_ai` is emitted HERE AND NOWHERE ELSE. Eight other
    # sites across both SDKs emit `together` for this vendor
    # (openai.py:"api.together.ai"/"us-api.together.ai", langchain.py:
    # "ChatTogether"/"together", and the four matching TypeScript entries), so
    # an ag2 caller and an OpenAI-client caller hitting the same vendor land in
    # two different `gen_ai.provider.name` series. Both spellings are
    # off-registry (the OTel registry has neither; `together` is a genuine
    # open-enum extension), so this is purely our own inconsistency, 8 sites to
    # 1 — not a question of which value is canonical.
    #
    # Left UNCHANGED deliberately, and escalated instead: changing an emitted
    # attribute is customer-facing and retires a live `GenAiProvider` series,
    # which is a `LowCardinality(String)` SORT-KEY dimension in three ClickHouse
    # rollups, so it wants a human and a migration rather than a drive-by edit.
    # What this run could add is a measurement rather than another opinion: over
    # the 5 days to 2026-12-04 the demand spine carried TEN distinct
    # `gen_ai.provider.name` values (azure.ai.openai, vercel, azure_openai,
    # databricks, groq, baseten, openai, x_ai and two `fallback:` composites)
    # and NEITHER `together_ai` NOR `together` appeared at all — so for that
    # tenant the rename would retire nothing. That is one tenant only (the
    # telemetry path available to this run is tenant-scoped), and the blast
    # radius is every tenant, so it narrows the decision without settling it.
    "together": "together_ai",
    "groq": "groq",
    "cohere": "cohere",
    "deepseek": "deepseek",
}

# Chat-completions roles -> GenAI message roles; others pass through.
_ROLES = {
    "system": "system",
    "developer": "system",
    "user": "user",
    "assistant": "assistant",
    "tool": "tool",
    "function": "tool",
}

_CHOICE_FINISH_REASONS = {
    "stop": "stop",
    "length": "length",
    "tool_calls": "tool_calls",
    "function_call": "tool_calls",
    "content_filter": "content_filter",
}

_wrapped: list[tuple[type, str, Any]] = []
_processors: list[_SessionProcessor] = []


class _Request:
    """What AG2 sent in one ``OpenAIWrapper.create``: the merged config and
    the built params of its latest attempt (the one that answered, or the
    last that failed)."""

    __slots__ = ("config", "params", "native_usage")

    def __init__(self) -> None:
        self.config: Optional[dict] = None
        self.params: Optional[dict] = None
        self.native_usage: dict[str, int] = {}


# Set while Struct's chat span for an ``OpenAIWrapper.create`` is open.
_current_request: ContextVar[Optional[_Request]] = ContextVar("struct_ag2_request", default=None)


def _provider_name(api_type: Any) -> str:
    if not isinstance(api_type, str) or not api_type:
        return "openai"  # AG2's default client
    base = api_type[: -len("_v2")] if api_type.endswith("_v2") else api_type
    return _PROVIDER_NAMES.get(base, base)


class _SessionProcessor(SpanProcessor):
    """Stamps the enclosing ``struct.agent()`` session on AG2's own spans."""

    def __init__(self) -> None:
        self.active = True

    def on_start(self, span: Any, parent_context: Any = None) -> None:
        if not self.active:
            return
        try:
            scope = getattr(getattr(span, "instrumentation_scope", None), "name", None)
            if scope != AG2_SCOPE:
                return
            from struct_sdk.core import _current_session_id

            session_id = _current_session_id.get(None)
            if session_id and "gen_ai.conversation.id" not in (span.attributes or {}):
                span.set_attribute("gen_ai.conversation.id", session_id)
        except BaseException:  # enrichment runs inside the host's unguarded on_start loop
            logger.debug("Failed to stamp the session on an AG2 span", exc_info=True)


def patch(sdk: StructSDK) -> None:
    """Wrap AG2 0.x's model and tool entry points and register the session
    processor. Raises ImportError if AG2 is not installed."""
    try:
        from autogen.agentchat.conversable_agent import ConversableAgent
        from autogen.oai.client import OpenAIWrapper
    except ImportError:
        import ag2  # noqa: F401 — AG2 1.x: only the session processor applies

        ConversableAgent = OpenAIWrapper = None  # type: ignore[assignment,misc]

    if not _wrapped and OpenAIWrapper is not None and ConversableAgent is not None:
        tracer = sdk.get_tracer(_TRACER_NAME)
        create = OpenAIWrapper.__dict__.get("create")
        # AG2's own instrument_llm_wrapper already owns model calls.
        if create is not None and not getattr(create, "__otel_wrapped__", False) and not getattr(create, "__struct_wrapped__", False):
            _install(OpenAIWrapper, "create", _wrap_sync(create, _chat_common, tracer, sdk, "ag2.create"))
            construct = OpenAIWrapper.__dict__.get("_construct_create_params")
            if construct is not None and not getattr(construct, "__struct_wrapped__", False):
                _install(OpenAIWrapper, "_construct_create_params", _wrap_construct(construct))
        execute = ConversableAgent.__dict__.get("execute_function")
        if execute is not None and not getattr(execute, "__struct_wrapped__", False):
            _install(ConversableAgent, "execute_function", _wrap_sync(execute, _tool_common, tracer, sdk, "ag2.tool"))
        a_execute = ConversableAgent.__dict__.get("a_execute_function")
        if a_execute is not None and not getattr(a_execute, "__struct_wrapped__", False):
            _install(ConversableAgent, "a_execute_function", _wrap_async(a_execute, _tool_common, tracer, sdk, "ag2.a_tool"))
    if not _processors:
        for provider in _session_providers(sdk):
            processor = _SessionProcessor()
            provider.add_span_processor(processor)
            _processors.append(processor)


def _session_providers(sdk: StructSDK) -> list[Any]:
    """Struct's provider, plus, in full-app attach mode, the host's
    OpenTelemetry SDK provider: Struct exports its spans, and AG2's own
    instrumentation is usually given that provider. AI-only mode leaves the
    host's provider untouched."""
    providers: list[Any] = []
    own = getattr(sdk, "_tracer_provider", None)
    if own is not None and hasattr(own, "add_span_processor"):
        providers.append(own)
    if getattr(sdk, "_full_app_requested", False):
        host = trace.get_tracer_provider()
        if isinstance(host, TracerProvider) and host is not own:
            providers.append(host)
    return providers


def unpatch() -> None:
    """Restore AG2's methods and deactivate the session processors (a host
    provider keeps the inert processor). Primarily for tests."""
    while _wrapped:
        cls, name, original = _wrapped.pop()
        setattr(cls, name, original)
    while _processors:
        _processors.pop().active = False


def _install(cls: type, name: str, wrapper: Any) -> None:
    _wrapped.append((cls, name, cls.__dict__[name]))
    setattr(cls, name, wrapper)


def _wrap_sync(original: Any, common: Any, tracer: trace.Tracer, sdk: StructSDK, site: str) -> Any:
    @functools.wraps(original)
    def wrapper(*args: Any, **kwargs: Any) -> Any:
        return drive_instrumented_call(
            lambda: common(original, args, kwargs, tracer, sdk), original, args, kwargs, site=site
        )

    wrapper.__struct_wrapped__ = True  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    wrapper.__struct_original__ = original  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    return wrapper


def _wrap_async(original: Any, common: Any, tracer: trace.Tracer, sdk: StructSDK, site: str) -> Any:
    @functools.wraps(original)
    async def wrapper(*args: Any, **kwargs: Any) -> Any:
        return await drive_instrumented_call_async(
            lambda: common(original, args, kwargs, tracer, sdk), original, args, kwargs, site=site
        )

    wrapper.__struct_wrapped__ = True  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    wrapper.__struct_original__ = original  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    return wrapper


def _wrap_construct(original: Any) -> Any:
    """Observe the params AG2 builds for each attempt; never changes them."""

    @functools.wraps(original)
    def wrapper(self: Any, *args: Any, **kwargs: Any) -> Any:
        params = original(self, *args, **kwargs)
        request = _current_request.get()
        if request is not None:

            def record() -> None:
                # Each routing attempt owns its own native counters. A rejected
                # response must not supply usage for a later client.
                request.native_usage.clear()
                create_config = args[0] if args else kwargs.get("create_config")
                extra_kwargs = args[1] if len(args) > 1 else kwargs.get("extra_kwargs")
                request.config = {**(create_config or {}), **(extra_kwargs or {})}
                request.params = dict(params) if isinstance(params, dict) else None

            _contain(record, "ag2.request")
        return params

    wrapper.__struct_wrapped__ = True  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    wrapper.__struct_original__ = original  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    return wrapper


def _session_id() -> Optional[str]:
    """The ``struct.agent()`` session. AG2 0.x runs async model calls on an
    executor thread: when OpenTelemetry's context is carried there (full-app
    mode's threading instrumentation) but Struct's contextvar is not, the
    carried current Struct span still names the session."""
    from struct_sdk.core import _current_session_id

    session_id = _current_session_id.get(None)
    if session_id:
        return session_id
    try:
        span = trace.get_current_span()
        scope = getattr(getattr(span, "instrumentation_scope", None), "name", None) or ""
        if not scope.startswith("struct-sdk"):
            return None
        value = (getattr(span, "attributes", None) or {}).get("gen_ai.conversation.id")
        return value if isinstance(value, str) and value else None
    except Exception:  # noqa: BLE001
        return None




# ---------------------------------------------------------------------------
# Model calls
# ---------------------------------------------------------------------------


def _fallback_config(wrapper: Any, kwargs: dict) -> dict:
    """AG2's merge for its first client, ``{**call, **client_config}``: used
    for the span's name before the call, and if AG2 never built params."""
    configs = getattr(wrapper, "_config_list", None)
    first = configs[0] if isinstance(configs, list) and configs and isinstance(configs[0], dict) else {}
    return {**kwargs, **first}


def _chat_common(f: Any, args: tuple, kwargs: dict, tracer: trace.Tracer, sdk: StructSDK) -> Generator:
    """Telemetry around one ``OpenAIWrapper.create``; ``yield`` marks the host call."""
    from struct_sdk.core import (
        _safe,
        is_genai_suppressed,
        reset_genai,
        suppress_genai_token,
    )

    wrapper = args[0] if args else None
    fallback = _fallback_config(wrapper, kwargs)

    if is_genai_suppressed() or framework_owns_current_span():
        # The owner supplies the span; still observe actual routing for the
        # enclosing agent rather than stamping an unused first client.
        request = _Request()
        token = None
        try:
            token = _current_request.set(request)
            result = yield f, args, kwargs
        finally:
            if token is not None:
                _contain(lambda: _current_request.reset(token), "ag2.reset_deferred_request")
            config = request.config
            if config is not None:
                _contain(lambda: propagate_provider_to_parent(_provider_name(config.get("api_type"))), "ag2.deferred_provider")
        return result  # noqa: B901

    session_id = _session_id()
    model = fallback.get("model")
    with guarded_client_span(tracer, f"chat {model if isinstance(model, str) and model else 'unknown'}") as span:
        if span is None:
            result = yield f, args, kwargs
            return result  # noqa: B901

        def set_start_attrs() -> None:
            span.set_attribute("gen_ai.operation.name", "chat")
            if session_id:
                span.set_attribute("gen_ai.conversation.id", session_id)

        _safe(set_start_attrs, site="ag2.chat_start")
        request = _Request()
        native_usage = request.native_usage
        tokens: dict[str, Any] = {}

        def begin() -> None:
            tokens["suppression"] = suppress_genai_token()
            tokens["request"] = _current_request.set(request)
            tokens["usage"] = collect_native_usage(native_usage.update)

        _safe(begin, site="ag2.begin")
        try:
            result = yield f, args, kwargs
        except Exception as e:
            # The input goes on the span (and its record) before the span ends.
            _safe(lambda: _set_request_attrs(span, sdk, request, fallback), site="ag2.chat_request")
            record_span_error(span, e, sdk, "ag2.chat")
            raise
        finally:
            if "usage" in tokens:
                _contain(lambda: stop_collecting_native_usage(tokens["usage"]), "ag2.reset_usage")
            if "request" in tokens:
                _contain(lambda: _current_request.reset(tokens["request"]), "ag2.reset_request")
            _contain(lambda: reset_genai(tokens.get("suppression")), "ag2.reset_suppression")
        _safe(lambda: _set_request_attrs(span, sdk, request, fallback), site="ag2.chat_request")
        _safe(lambda: _set_response_attrs(span, sdk, result, native_usage), site="ag2.chat_response")
        _safe(lambda: span.set_status(StatusCode.OK), site="ag2.chat_ok")
        return result  # noqa: B901


def _set_request_attrs(span: Any, sdk: StructSDK, request: _Request, fallback: dict) -> None:
    """Request attributes and input content from what AG2 sent."""
    config = request.config if request.config is not None else fallback
    params = request.params if request.params is not None else fallback
    model = config.get("model")
    model = model if isinstance(model, str) and model else "unknown"
    provider = _provider_name(config.get("api_type"))
    propagate_provider_to_parent(provider)
    span.update_name(f"chat {model}")
    span.set_attribute("gen_ai.provider.name", provider)
    span.set_attribute("gen_ai.request.model", model)
    _set_request_settings(span, config)
    if not sdk.capture_content:
        # Counted, never mapped: nothing textual is built in ``none``.
        span.set_attribute("struct.input.message_count", _message_count(params.get("messages")))
        return
    mapped = _messages(params.get("messages"))
    span.set_attribute("struct.input.message_count", len(mapped))
    last_user = next((p for r, p in reversed(mapped) if r == "user"), None)
    propagate_user_prompt_to_parent(last_user)
    # Keep system messages in the chat history for both span and event capture.
    record_content(
        sdk, span, "gen_ai.input.messages", truncate_and_serialize([{"role": r, "parts": p} for r, p in mapped])
    )
    definitions = _tool_definitions(params.get("tools"), params.get("functions"))
    if definitions:
        record_content(sdk, span, "gen_ai.tool.definitions", safe_json(definitions))


def _tool_definitions(tools: Any, functions: Any) -> list[dict[str, Any]]:
    """Chat-completions ``tools`` (``{"type": "function", "function": {...}}``)
    and legacy ``functions`` as the GenAI conventions' flat definitions."""
    out: list[dict[str, Any]] = []
    entries = [(_get(t, "function") if _get(t, "type") == "function" else None) for t in (tools or [])]
    entries += list(functions or [])
    for function in entries:
        name = _get(function, "name")
        if not isinstance(name, str) or not name:
            continue
        definition: dict[str, Any] = {"type": "function", "name": name}
        description = _get(function, "description")
        if isinstance(description, str) and description:
            definition["description"] = description
        parameters = _get(function, "parameters")
        if parameters is not None:
            definition["parameters"] = parameters
        out.append(definition)
    return out


def _get(obj: Any, key: str, default: Any = None) -> Any:
    if obj is None:
        return default
    if isinstance(obj, dict):
        return obj.get(key, default)
    return getattr(obj, key, default)


def _int(value: Any) -> int:
    return value if isinstance(value, int) and not isinstance(value, bool) else 0


def _number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _set_request_settings(span: Any, config: dict) -> None:
    for key, attribute in (
        ("temperature", "gen_ai.request.temperature"),
        ("top_p", "gen_ai.request.top_p"),
        ("frequency_penalty", "gen_ai.request.frequency_penalty"),
        ("presence_penalty", "gen_ai.request.presence_penalty"),
    ):
        value = config.get(key)
        if _number(value):
            span.set_attribute(attribute, value)
    max_tokens = config.get("max_tokens", config.get("max_completion_tokens"))
    if isinstance(max_tokens, int) and not isinstance(max_tokens, bool):
        span.set_attribute("gen_ai.request.max_tokens", max_tokens)
    seed = config.get("seed")
    if isinstance(seed, int) and not isinstance(seed, bool):
        span.set_attribute("gen_ai.request.seed", seed)
    stop = config.get("stop")
    if isinstance(stop, str):
        span.set_attribute("gen_ai.request.stop_sequences", [stop])
    elif isinstance(stop, list) and stop and all(isinstance(s, str) for s in stop):
        span.set_attribute("gen_ai.request.stop_sequences", stop)


def _set_response_attrs(span: Any, sdk: StructSDK, response: Any, native_usage: dict[str, int]) -> None:
    usage, reasons, parts = _response_view(response, with_parts=sdk.capture_content)
    if native_usage:
        # The provider's own numbers (AG2's conversion drops the cache counts).
        usage = native_usage
    if usage:
        span.set_attribute("gen_ai.usage.input_tokens", usage.get("input_tokens", 0))
        span.set_attribute("gen_ai.usage.output_tokens", usage.get("output_tokens", 0))
        for key, attribute in (
            ("cache_read", "gen_ai.usage.cache_read.input_tokens"),
            ("cache_creation", "gen_ai.usage.cache_creation.input_tokens"),
            ("reasoning", "gen_ai.usage.reasoning.output_tokens"),
        ):
            if usage.get(key):
                span.set_attribute(attribute, usage[key])
    for key, attribute in (("model", "gen_ai.response.model"), ("id", "gen_ai.response.id")):
        value = _get(response, key)
        if isinstance(value, str) and value:
            span.set_attribute(attribute, value)
    if reasons:
        span.set_attribute("gen_ai.response.finish_reasons", reasons)
    if parts is None:
        return
    finish = _CHOICE_FINISH_REASONS.get(reasons[0] if reasons else "", "stop")
    # Recorded before the span ends: the call's one record carries the answer.
    record_content(
        sdk, span, "gen_ai.output.messages",
        truncate_and_serialize([{"role": "assistant", "parts": parts, "finish_reason": finish}]),
    )


def _response_view(
    response: Any, *, with_parts: bool = True
) -> tuple[dict[str, int], list[str], Optional[list[dict[str, Any]]]]:
    """Usage, finish reasons and (``with_parts``) the first answer's parts from
    either response shape AG2 returns: a ``ChatCompletion`` (``choices``) or a
    V2 client's ``UnifiedResponse`` (``messages``, top-level ``finish_reason``,
    ``usage`` dict). Reads only; the customer's object is unchanged."""
    raw_usage = _get(response, "usage")
    usage: dict[str, int] = {}
    if isinstance(raw_usage, dict):  # UnifiedResponse
        usage = {
            "input_tokens": _int(raw_usage.get("prompt_tokens")),
            "output_tokens": _int(raw_usage.get("completion_tokens")),
            "reasoning": _int(raw_usage.get("reasoning_tokens")),
        }
    elif raw_usage is not None:
        usage = {
            "input_tokens": _int(_get(raw_usage, "prompt_tokens")),
            "output_tokens": _int(_get(raw_usage, "completion_tokens")),
            "cache_read": _int(_get(_get(raw_usage, "prompt_tokens_details"), "cached_tokens")),
            "reasoning": _int(_get(_get(raw_usage, "completion_tokens_details"), "reasoning_tokens")),
        }

    choices = _get(response, "choices")
    if choices is not None:
        choices = list(choices or [])
        reasons = [r for r in (_get(c, "finish_reason") for c in choices) if isinstance(r, str) and r]
        if not choices or not with_parts:
            return usage, reasons, None
        message = _get(choices[0], "message")
        parts = (
            _content_parts(_get(message, "content"))
            + _tool_call_parts(_get(message, "tool_calls"))
            + _function_call_parts(_get(message, "function_call"))
        )
        return usage, reasons, parts

    messages = _get(response, "messages")
    if isinstance(messages, list):
        reason = _get(response, "finish_reason")
        reasons = [reason] if isinstance(reason, str) and reason else []
        if not with_parts:
            return usage, reasons, None
        parts = []
        for message in messages:
            role = _get(message, "role")
            if getattr(role, "value", role) == "assistant":
                parts += _block_parts(_get(message, "content"))
        return usage, reasons, parts
    return usage, [], None


def _block_parts(blocks: Any) -> list[dict[str, Any]]:
    """A V2 ``UnifiedMessage``'s typed content blocks as GenAI parts."""
    parts: list[dict[str, Any]] = []
    for block in blocks or []:
        kind = _get(block, "type")
        kind = getattr(kind, "value", kind)  # ContentType enum members
        kind = kind if isinstance(kind, str) else ""
        if kind == "text":
            parts.append({"type": "text", "content": _get(block, "text") or ""})
        elif kind == "tool_call":
            part: dict[str, Any] = {"type": "tool_call", "name": _get(block, "name") or ""}
            if _get(block, "id"):
                part["id"] = _get(block, "id")
            if _get(block, "arguments") is not None:
                part["arguments"] = _arguments(_get(block, "arguments"))
            parts.append(part)
        elif kind == "reasoning":
            parts.append({"type": "reasoning", "content": _get(block, "reasoning") or ""})
        elif kind == "image":
            url = _get(block, "image_url") or _get(block, "data_uri")
            if isinstance(url, str) and url.startswith("data:"):
                parts.append({"type": "blob", "modality": "image", "mime_type": url[5:].split(";", 1)[0] or None})
            else:
                parts.append({"type": "uri", "modality": "image", "uri": url if isinstance(url, str) else ""})
        else:
            parts.append({"type": kind or "unknown"})
    return parts


# ---------------------------------------------------------------------------
# Tool calls
# ---------------------------------------------------------------------------


def _tool_common(f: Any, args: tuple, kwargs: dict, tracer: trace.Tracer, sdk: StructSDK) -> Generator:
    """Telemetry around one ``execute_function`` / ``a_execute_function``."""
    from struct_sdk.core import _safe

    func_call = args[1] if len(args) > 1 else kwargs.get("func_call")
    name = _get(func_call, "name")
    name = name if isinstance(name, str) and name else "tool"
    call_id = args[2] if len(args) > 2 else kwargs.get("call_id")

    if framework_owns_current_span(("execute_tool",)):
        result = yield f, args, kwargs
        return result  # noqa: B901

    span = None

    def start() -> None:
        nonlocal span
        span = tracer.start_span(f"execute_tool {name}", kind=trace.SpanKind.INTERNAL)

    _contain(start, "ag2.tool_start")
    if span is None:
        result = yield f, args, kwargs
        return result  # noqa: B901
    tool_span: Any = span

    def set_attrs() -> None:
        tool_span.set_attribute("gen_ai.operation.name", "execute_tool")
        tool_span.set_attribute("gen_ai.tool.name", name)
        if isinstance(call_id, str) and call_id:
            tool_span.set_attribute("gen_ai.tool.call.id", call_id)
        session_id = _session_id()
        if session_id:
            tool_span.set_attribute("gen_ai.conversation.id", session_id)
        if sdk.capture_content:
            arguments = _get(func_call, "arguments")
            if arguments is not None:
                text = arguments if isinstance(arguments, str) else json.dumps(arguments, default=str)
                tool_span.set_attribute("gen_ai.tool.call.arguments", text[:_MAX_TOOL_FIELD])

    _safe(set_attrs, site="ag2.tool_attrs")
    from struct_sdk.core import _attach_current_span, _detach_current_span

    attached: Any = None

    def attach() -> None:
        nonlocal attached
        attached = _attach_current_span(tool_span)

    _contain(attach, "ag2.tool_attach")

    def finish() -> None:
        if attached is not None:
            token, task = attached
            _contain(lambda: _detach_current_span(token, task), "ag2.tool_detach")
        _contain(tool_span.end, "ag2.tool_end")

    try:
        result = yield f, args, kwargs
    except BaseException as e:
        if isinstance(e, Exception):
            record_span_error(tool_span, e, sdk, "ag2.tool")
        else:
            err_type = type(e).__name__
            _contain(lambda: tool_span.set_attribute("error.type", err_type), "ag2.tool_base_error")
            _contain(lambda: tool_span.set_status(StatusCode.ERROR, err_type), "ag2.tool_base_status")
        finish()
        raise
    try:
        _safe(lambda: _set_tool_result(tool_span, sdk, result), site="ag2.tool_result")
    finally:
        # _safe stops Exception only: a KeyboardInterrupt from the result's
        # __str__ must still end the span and restore the context (the driver
        # then returns AG2's result unchanged).
        finish()
    return result  # noqa: B901


def _set_tool_result(span: Any, sdk: StructSDK, result: Any) -> None:
    """AG2 returns ``(is_exec_success, {"name", "role", "content"})``."""
    success = bool(result[0]) if isinstance(result, tuple) and len(result) == 2 else None
    content = _get(result[1], "content") if success is not None else None
    if sdk.capture_content and content is not None:
        span.set_attribute("gen_ai.tool.call.result", str(content)[:_MAX_TOOL_FIELD])
    if success is False:
        span.set_attribute("error.type", "tool_error")
        span.set_status(StatusCode.ERROR, "tool_error")
    else:
        span.set_status(StatusCode.OK)


# ---------------------------------------------------------------------------
# Chat-completions messages -> spec parts
# ---------------------------------------------------------------------------


def _arguments(raw: Any) -> Any:
    if isinstance(raw, str):
        try:
            return json.loads(raw) if raw else {}
        except (TypeError, ValueError):
            return raw
    return raw


def _content_parts(content: Any) -> list[dict[str, Any]]:
    if content is None:
        return []
    if isinstance(content, str):
        return [{"type": "text", "content": content}] if content else []
    if callable(content):
        return []  # an uninstantiated AG2 template; never called from telemetry
    if not isinstance(content, list):
        return [{"type": "text", "content": str(content)}]
    parts: list[dict[str, Any]] = []
    for entry in content:
        if isinstance(entry, str):
            parts.append({"type": "text", "content": entry})
            continue
        kind = _get(entry, "type")
        if kind == "text":
            parts.append({"type": "text", "content": _get(entry, "text") or ""})
        elif kind == "image_url":
            url = _get(_get(entry, "image_url"), "url")
            if isinstance(url, str) and url.startswith("data:"):
                parts.append({"type": "blob", "modality": "image", "mime_type": url[5:].split(";", 1)[0] or None})
            else:
                parts.append({"type": "uri", "modality": "image", "uri": url if isinstance(url, str) else ""})
        else:
            parts.append({"type": kind if isinstance(kind, str) else "unknown"})
    return parts


def _tool_call_parts(calls: Any) -> list[dict[str, Any]]:
    parts: list[dict[str, Any]] = []
    for call in calls or []:
        function = _get(call, "function")
        part: dict[str, Any] = {"type": "tool_call", "name": _get(function, "name") or ""}
        if _get(call, "id"):
            part["id"] = _get(call, "id")
        arguments = _get(function, "arguments")
        if arguments is not None:
            part["arguments"] = _arguments(arguments)
        parts.append(part)
    return parts


def _function_call_parts(call: Any) -> list[dict[str, Any]]:
    """A legacy ``function_call`` (``register_for_llm(api_style="function")``)
    as a tool-call part; it has no id."""
    name = _get(call, "name")
    if not isinstance(name, str) or not name:
        return []
    part: dict[str, Any] = {"type": "tool_call", "name": name}
    arguments = _get(call, "arguments")
    if arguments is not None:
        part["arguments"] = _arguments(arguments)
    return [part]


def _message_count(messages: Any) -> int:
    """How many messages ``_messages`` would map (those with a string role),
    without mapping any."""
    if not isinstance(messages, list):
        return 0
    count = 0
    for message in messages:
        try:
            if isinstance(_get(message, "role"), str):
                count += 1
        except Exception:  # noqa: BLE001 — a hostile message is not counted
            continue
    return count


def _messages(messages: Any) -> list[tuple[str, list[dict[str, Any]]]]:
    """``(role, parts)`` per message; a message that fails to map is skipped."""
    out: list[tuple[str, list[dict[str, Any]]]] = []
    if not isinstance(messages, list):
        return out
    for message in messages:
        try:
            raw_role = _get(message, "role")
            if not isinstance(raw_role, str):
                continue
            role = _ROLES.get(raw_role, raw_role)
            if role == "tool":
                part: dict[str, Any] = {"type": "tool_call_response", "response": _get(message, "content")}
                if _get(message, "tool_call_id"):
                    part["id"] = _get(message, "tool_call_id")
                out.append((role, [part]))
                continue
            parts = _content_parts(_get(message, "content"))
            if role == "assistant":
                parts += _tool_call_parts(_get(message, "tool_calls")) + _function_call_parts(_get(message, "function_call"))
            out.append((role, parts))
        except Exception:  # noqa: BLE001 — a hostile message loses its content, not the call
            continue
    return out
