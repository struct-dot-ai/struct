"""Microsoft AutoGen auto-instrumentation (``autogen-agentchat`` / ``autogen-ext``)
— OTel GenAI semantic conventions.

AutoGen 0.7 traces its own agents and tools: ``invoke_agent {name}``,
``execute_tool {name}`` and ``create_agent {name}`` spans from the
``autogen-core`` tracer on the global provider, which Struct owns or attaches to
in full-app mode. Struct fills the two gaps:

- **Model calls.** AutoGen emits no span for them. Its OpenAI-family clients
  (``OpenAIChatCompletionClient``, ``AzureOpenAIChatCompletionClient``, any
  OpenAI-compatible endpoint) call ``chat.completions``.
  ``BaseOpenAIChatCompletionClient.create`` is wrapped:
  each call is one ``chat {model}`` CLIENT span under the current AutoGen span,
  with the request settings from the client's create arguments, the provider
  (``azure.ai.openai`` for the Azure client, else read from the endpoint like
  the OpenAI patch), AutoGen's usage (``prompt_tokens`` / ``completion_tokens``;
  AutoGen keeps no cache split) and finish reason, and content per
  ``ContentCaptureMode`` (below). ``struct.suppress_genai`` is held during the
  call, so Struct's OpenAI patch underneath adds no second span or record.
  ``create_stream`` is not wrapped: the OpenAI patch records the stream as its
  own ``chat`` span. AutoGen's Anthropic client
  needs nothing: it goes through the anthropic SDK, which Struct's Anthropic
  patch already records with full usage.
- **Sessions.** A span processor on the provider Struct's GenAI spans use stamps
  the enclosing ``struct.agent()`` session on ``autogen-core`` spans as they start.

Content follows ``ContentCaptureMode`` like the provider patches: a
call's ``gen_ai.input.messages`` (``SystemMessage``s included, as chat history),
``gen_ai.tool.definitions`` and ``gen_ai.output.messages`` are built once and
handed to ``_operation_details.record_content``, which puts them on the ``chat``
span in span modes and on the call's one
``gen_ai.client.inference.operation.details`` record (written when the span
ends) in event modes. In ``none`` the messages are counted, never mapped, and
the answer is not read.

Auto-applied by ``struct.init()`` when ``autogen-ext`` is installed. Not AG2,
which also imports as ``autogen``.
"""

from __future__ import annotations

import functools
import json
import sys
import types
from collections.abc import Mapping
from typing import TYPE_CHECKING, Any, Generator, Optional

import wrapt
from opentelemetry import trace
from opentelemetry.sdk.trace import SpanProcessor
from opentelemetry.trace import StatusCode

from struct_sdk._genai_content import (
    _contain,
    detect_provider_from_resource,
    drive_instrumented_call_async,
    guarded_client_span,
    propagate_provider_to_parent,
    propagate_user_prompt_to_parent,
    record_span_error,
    safe_json,
    truncate_and_serialize,
)
from struct_sdk._logging import own_logger
from struct_sdk._operation_details import record_content

if TYPE_CHECKING:
    from struct_sdk.core import StructSDK

logger = own_logger("struct_sdk.autogen")

_TRACER_NAME = "struct-sdk-autogen"
_AUTOGEN_SCOPE = "autogen-core"

_CHOICE_FINISH_REASONS = {
    "stop": "stop",
    "length": "length",
    "function_calls": "tool_calls",
    "content_filter": "content_filter",
}

_OPENAI_CLIENT_MODULE = "autogen_ext.models.openai"

_wrapped: list[tuple[type, Any]] = []
_processor: Optional[_SessionProcessor] = None
_pending_sdk: Optional["StructSDK"] = None
_import_hook_registered = False


class _SessionProcessor(SpanProcessor):
    """Stamps the enclosing ``struct.agent()`` session on AutoGen's own spans."""

    def __init__(self) -> None:
        self.active = True

    def on_start(self, span: Any, parent_context: Any = None) -> None:
        if not self.active:
            return
        try:
            scope = getattr(getattr(span, "instrumentation_scope", None), "name", None)
            if scope != _AUTOGEN_SCOPE:
                return
            from struct_sdk.core import _current_session_id

            session_id = _current_session_id.get(None)
            if session_id and "gen_ai.conversation.id" not in (span.attributes or {}):
                span.set_attribute("gen_ai.conversation.id", session_id)
        except Exception:  # noqa: BLE001 — enrichment must never fault span creation
            logger.debug("Failed to stamp the session on an AutoGen span", exc_info=True)



def patch(sdk: StructSDK) -> None:
    """Register the session processor, and wrap
    ``BaseOpenAIChatCompletionClient.create`` now if the app has loaded AutoGen's
    OpenAI client, else when it does, so importing ``autogen_ext`` alone never
    loads ``openai``. Raises ImportError if autogen-ext is not installed."""
    global _processor, _pending_sdk, _import_hook_registered
    import autogen_ext  # noqa: F401

    provider = sdk.ai_tracer_provider
    if _processor is None and provider is not None and hasattr(provider, "add_span_processor"):
        _processor = _SessionProcessor()
        provider.add_span_processor(_processor)
    if _OPENAI_CLIENT_MODULE in sys.modules:
        _wrap_openai_client(sdk)
        return
    _pending_sdk = sdk
    if not _import_hook_registered:
        _import_hook_registered = True
        try:
            wrapt.register_post_import_hook(_on_openai_client_import, _OPENAI_CLIENT_MODULE)
        except BaseException:
            _pending_sdk = None
            _import_hook_registered = False
            raise


def _on_openai_client_import(module: types.ModuleType) -> None:
    global _pending_sdk, _import_hook_registered
    _import_hook_registered = False
    sdk, _pending_sdk = _pending_sdk, None
    if sdk is not None and sdk._initialized and not sdk._activation_cancelled:
        _contain(lambda: _wrap_openai_client(sdk), "autogen.patch_on_import")


def _wrap_openai_client(sdk: StructSDK) -> None:
    from autogen_ext.models.openai import BaseOpenAIChatCompletionClient

    if _wrapped:
        return
    original = BaseOpenAIChatCompletionClient.__dict__.get("create")
    if original is not None and not getattr(original, "__struct_wrapped__", False):
        BaseOpenAIChatCompletionClient.create = _wrap(original, sdk.get_tracer(_TRACER_NAME), sdk)  # type: ignore[method-assign]
        _wrapped.append((BaseOpenAIChatCompletionClient, original))


def unpatch() -> None:
    """Restore ``create``, cancel a pending wrap and deactivate the session processor.
    Primarily for tests."""
    global _processor, _pending_sdk
    _pending_sdk = None
    while _wrapped:
        cls, original = _wrapped.pop()
        setattr(cls, "create", original)
    if _processor is not None:
        _processor.active = False
        _processor = None


def _wrap(original: Any, tracer: trace.Tracer, sdk: StructSDK) -> Any:
    @functools.wraps(original)
    async def wrapper(*args: Any, **kwargs: Any) -> Any:
        return await drive_instrumented_call_async(
            lambda: _create_common(original, args, kwargs, tracer, sdk),
            original,
            args,
            kwargs,
            site="autogen.create",
        )

    wrapper.__struct_wrapped__ = True  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    wrapper.__struct_original__ = original  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    return wrapper


def _create_common(f: Any, args: tuple, kwargs: dict, tracer: trace.Tracer, sdk: StructSDK) -> Generator:
    """Telemetry around one ``create``; ``yield`` marks the host call."""
    from struct_sdk.core import (
        _current_session_id,
        _safe,
        is_genai_suppressed,
        reset_genai,
        suppress_genai_token,
    )

    client = args[0] if args else kwargs.get("self")
    messages = args[1] if len(args) > 1 else kwargs.get("messages")
    settings = _request_settings(client, kwargs.get("extra_create_args"))
    model = settings.get("model")
    model = model if isinstance(model, str) and model else "unknown"
    provider = _provider(client)
    propagate_provider_to_parent(provider)

    if is_genai_suppressed():
        result = yield f, args, kwargs
        return result  # noqa: B901

    with guarded_client_span(tracer, f"chat {model}") as span:
        if span is None:
            result = yield f, args, kwargs
            return result  # noqa: B901

        def set_request_attrs() -> None:
            span.set_attribute("gen_ai.operation.name", "chat")
            span.set_attribute("gen_ai.provider.name", provider)
            span.set_attribute("gen_ai.request.model", model)
            session_id = _current_session_id.get(None)
            if session_id:
                span.set_attribute("gen_ai.conversation.id", session_id)
            _set_request_settings(span, settings)
            if not sdk.capture_content:
                # Content is never sent in this mode: count, don't map.
                span.set_attribute("struct.input.message_count", _message_count(messages))
                return
            mapped = _messages(messages)
            span.set_attribute("struct.input.message_count", len(mapped))
            last_user = next((p for r, p in reversed(mapped) if r == "user"), None)
            propagate_user_prompt_to_parent(last_user)
            # Record input before the call so failed calls retain it when capture is enabled.
            # System messages stay in the input messages (chat history).
            record_content(
                sdk, span, "gen_ai.input.messages", truncate_and_serialize([{"role": r, "parts": p} for r, p in mapped])
            )
            tools = kwargs.get("tools")
            if tools:
                record_content(sdk, span, "gen_ai.tool.definitions", safe_json([_tool_schema(t) for t in tools]))

        _safe(set_request_attrs, site="autogen.request_attrs")
        suppression: Any = None

        def suppress() -> None:
            nonlocal suppression
            suppression = suppress_genai_token()

        _safe(suppress, site="autogen.suppress")
        try:
            result = yield f, args, kwargs
        except Exception as e:
            record_span_error(span, e, sdk, "autogen")
            raise
        finally:
            # Released before the span's own context detaches (LIFO).
            _contain(lambda: reset_genai(suppression), "autogen.reset_suppression")
        _safe(lambda: _set_response_attrs(span, sdk, result), site="autogen.response_attrs")
        _safe(lambda: span.set_status(StatusCode.OK), site="autogen.ok")
        return result  # noqa: B901


def _provider(client: Any) -> str:
    try:
        if any(cls.__name__ == "AzureOpenAIChatCompletionClient" for cls in type(client).__mro__):
            return "azure.ai.openai"
        from struct_sdk.openai import _CLASS_NAME_RULES, _HOST_RULES

        return detect_provider_from_resource(
            types.SimpleNamespace(_client=getattr(client, "_client", None)), _CLASS_NAME_RULES, _HOST_RULES, "openai"
        )
    except Exception:  # noqa: BLE001 — detection must never fault the call
        return "openai"


# ---------------------------------------------------------------------------
# Request / response attributes
# ---------------------------------------------------------------------------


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


def _request_settings(client: Any, extra: Any) -> dict[str, Any]:
    """The create arguments the request is sent with: AutoGen copies the client's
    ``_create_args`` and updates the copy with the call's ``extra_create_args``
    (any ``Mapping``), so a per-call model or setting wins. Neither is modified."""
    create_args = getattr(client, "_create_args", None)
    settings = dict(create_args) if isinstance(create_args, Mapping) else {}
    if isinstance(extra, Mapping):
        settings.update(extra)
    return settings


def _set_request_settings(span: Any, settings: dict) -> None:
    for key, attribute in (
        ("temperature", "gen_ai.request.temperature"),
        ("top_p", "gen_ai.request.top_p"),
        ("frequency_penalty", "gen_ai.request.frequency_penalty"),
        ("presence_penalty", "gen_ai.request.presence_penalty"),
    ):
        value = settings.get(key)
        if _number(value):
            span.set_attribute(attribute, value)
    max_tokens = settings.get("max_tokens", settings.get("max_completion_tokens"))
    if isinstance(max_tokens, int) and not isinstance(max_tokens, bool):
        span.set_attribute("gen_ai.request.max_tokens", max_tokens)
    seed = settings.get("seed")
    if isinstance(seed, int) and not isinstance(seed, bool):
        span.set_attribute("gen_ai.request.seed", seed)
    stop = settings.get("stop")
    if isinstance(stop, str):
        span.set_attribute("gen_ai.request.stop_sequences", [stop])
    elif isinstance(stop, list) and stop and all(isinstance(s, str) for s in stop):
        span.set_attribute("gen_ai.request.stop_sequences", stop)


def _set_response_attrs(span: Any, sdk: StructSDK, result: Any) -> None:
    usage = _get(result, "usage")
    if usage is not None:
        span.set_attribute("gen_ai.usage.input_tokens", _int(_get(usage, "prompt_tokens")))
        span.set_attribute("gen_ai.usage.output_tokens", _int(_get(usage, "completion_tokens")))
    finish = _get(result, "finish_reason")
    if isinstance(finish, str) and finish:
        span.set_attribute("gen_ai.response.finish_reasons", [finish])
    if not sdk.capture_content:
        return
    parts = _assistant_parts(_get(result, "content"))
    choice_finish = _CHOICE_FINISH_REASONS.get(finish if isinstance(finish, str) else "", "stop")
    # Recorded before the span ends: the call's one record carries the answer.
    record_content(
        sdk, span, "gen_ai.output.messages",
        truncate_and_serialize([{"role": "assistant", "parts": parts, "finish_reason": choice_finish}]),
    )


def _tool_schema(tool: Any) -> Any:
    """A ``Tool``'s schema, or a ``ToolSchema`` dict, as a GenAI tool definition.
    AutoGen's schemas carry no ``type``; the definition format requires one."""
    schema = getattr(tool, "schema", None)
    schema = schema if schema is not None else tool
    return {"type": "function", **schema} if isinstance(schema, Mapping) else schema


# ---------------------------------------------------------------------------
# AutoGen LLMMessage -> spec parts
# ---------------------------------------------------------------------------


def _arguments(raw: Any) -> Any:
    if isinstance(raw, str):
        try:
            return json.loads(raw) if raw else {}
        except (TypeError, ValueError):
            return raw
    return raw


def _assistant_parts(content: Any) -> list[dict[str, Any]]:
    if isinstance(content, str):
        return [{"type": "text", "content": content}] if content else []
    parts: list[dict[str, Any]] = []
    for call in content if isinstance(content, list) else []:
        part: dict[str, Any] = {"type": "tool_call", "name": _get(call, "name") or ""}
        if _get(call, "id"):
            part["id"] = _get(call, "id")
        part["arguments"] = _arguments(_get(call, "arguments"))
        parts.append(part)
    return parts


def _user_parts(content: Any) -> list[dict[str, Any]]:
    if isinstance(content, str):
        return [{"type": "text", "content": content}] if content else []
    parts: list[dict[str, Any]] = []
    for item in content if isinstance(content, list) else []:
        if isinstance(item, str):
            parts.append({"type": "text", "content": item})
        else:
            # An autogen_core Image; its bytes are never sent.
            parts.append({"type": "blob", "modality": "image", "mime_type": "image/png"})
    return parts


def _message_count(messages: Any) -> int:
    """How many messages ``_messages`` would map (one per tool result), without
    reading their content."""
    if not isinstance(messages, (list, tuple)):
        return 0
    count = 0
    for message in messages:
        try:
            kind = _get(message, "type")
            if kind in ("SystemMessage", "UserMessage", "AssistantMessage"):
                count += 1
            elif kind == "FunctionExecutionResultMessage":
                content = _get(message, "content")
                count += len(content) if isinstance(content, list) else 0
        except Exception:  # noqa: BLE001 — a hostile message is not counted, as in _messages
            continue
    return count


def _messages(messages: Any) -> list[tuple[str, list[dict[str, Any]]]]:
    """``(role, parts)`` per message; a message that fails to map is skipped."""
    out: list[tuple[str, list[dict[str, Any]]]] = []
    if not isinstance(messages, (list, tuple)):
        return out
    for message in messages:
        try:
            kind = _get(message, "type")
            content = _get(message, "content")
            if kind == "SystemMessage":
                out.append(("system", [{"type": "text", "content": str(content)}]))
            elif kind == "UserMessage":
                out.append(("user", _user_parts(content)))
            elif kind == "AssistantMessage":
                out.append(("assistant", _assistant_parts(content)))
            elif kind == "FunctionExecutionResultMessage":
                for result in content if isinstance(content, list) else []:
                    part: dict[str, Any] = {"type": "tool_call_response", "response": _get(result, "content")}
                    if _get(result, "call_id"):
                        part["id"] = _get(result, "call_id")
                    out.append(("tool", [part]))
        except Exception:  # noqa: BLE001 — a hostile message loses its content, not the call
            continue
    return out
