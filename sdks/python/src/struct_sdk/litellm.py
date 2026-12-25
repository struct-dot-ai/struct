"""LiteLLM auto-instrumentation — OTel GenAI semantic conventions.

Wraps LiteLLM's two public chat entry points on the ``litellm`` package:

- ``litellm.completion``
- ``litellm.acompletion``

``litellm.Router`` calls these package attributes for every deployment
attempt, so routed calls are covered too (one span per attempt). LiteLLM's
internal ``acompletion -> completion`` hop goes through ``litellm.main`` and is
never wrapped, so an async call is one span.

Each non-streaming call is one ``chat {model}`` CLIENT span
(``gen_ai.operation.name = "chat"``). ``gen_ai.request.model`` and the span name
use the model without LiteLLM's routing prefix (``anthropic/claude-sonnet-5`` ->
``claude-sonnet-5``); ``gen_ai.provider.name`` is LiteLLM's provider mapped to
the GenAI conventions' name (``bedrock`` -> ``aws.bedrock``, ...), or LiteLLM's
own name when the conventions have none. LiteLLM returns every provider's
response in OpenAI's chat-completions shape, so attributes are read from that:
``prompt_tokens`` (LiteLLM folds Anthropic's cache reads and writes into it, the
conventions' inclusive input total; before 1.77.3 it left the writes out, and
they are added back), ``prompt_tokens_details.cached_tokens``,
``cache_creation_input_tokens``, ``completion_tokens`` and
``completion_tokens_details.reasoning_tokens``; finish reasons are LiteLLM's
(OpenAI's vocabulary). Content follows ``ContentCaptureMode`` like the
Anthropic/OpenAI patches: the call's ``gen_ai.input.messages``
(``system`` messages included, as chat history), ``gen_ai.tool.definitions``
and ``gen_ai.output.messages`` (one message per choice, in choice-index order,
each with its finish reason) are built once and handed to
``_operation_details.record_content``, which puts them on the span in span
modes and on the call's one ``gen_ai.client.inference.operation.details``
record (written when the span ends) in event modes; ``reasoning_content`` is
never recorded.

Owner per span: no span when a framework layer owns the call
(``struct.suppress_genai``: LangChain, pydantic-ai, the OpenAI Agents SDK). While
LiteLLM's span is open the key is held, so a provider SDK patch underneath
(Struct's OpenAI or Anthropic patch, on a LiteLLM path that calls those SDKs)
adds no second ``chat``. Calls LiteLLM bridges through the OpenAI Responses
API (gpt-5 models with tools) run on LiteLLM's own HTTP client and are the
same one span.

Scope and non-goals: ``stream=True`` (keyword or positional) passes through
with no LiteLLM span and without the key held (the stream is never consumed or
buffered); on LiteLLM's OpenAI provider path, Struct's OpenAI patch underneath
traces the stream as its one ``chat`` span and record;
``text_completion``, ``responses``, ``embedding`` and the other LiteLLM
endpoints are not wrapped. A reference to ``completion`` imported before
``struct.init()`` (``from litellm import completion``) keeps the unwrapped
function.

Auto-applied by ``struct.init()`` when ``litellm`` is installed. ``init()``
never imports LiteLLM itself: importing it fetches LiteLLM's model cost map
over the network, so the functions are wrapped when
the host imports ``litellm`` (``wrapt``'s post-import hook), or at once when it already has.
"""

from __future__ import annotations

import functools
import importlib.util
import inspect
import json
import sys
import threading
from types import ModuleType
from typing import TYPE_CHECKING, Any, Generator, Optional

import wrapt
from opentelemetry import trace
from opentelemetry.trace import StatusCode

from struct_sdk._genai_content import (
    _contain,
    drive_instrumented_call,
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

logger = own_logger("struct_sdk.litellm")

_TRACER_NAME = "struct-sdk-litellm"

# LiteLLM provider name -> GenAI conventions' ``gen_ai.provider.name``.
_PROVIDER_NAMES = {
    "azure": "azure.ai.openai",
    "azure_text": "azure.ai.openai",
    "azure_ai": "azure.ai.inference",
    "bedrock": "aws.bedrock",
    "sagemaker": "aws.sagemaker",
    "cohere_chat": "cohere",
    "gemini": "gcp.gemini",
    "vertex_ai": "gcp.vertex_ai",
    "vertex_ai_beta": "gcp.vertex_ai",
    "mistral": "mistral_ai",
    "text-completion-openai": "openai",
    "watsonx": "ibm.watsonx.ai",
    "watsonx_text": "ibm.watsonx.ai",
    "xai": "x_ai",
}

_CHOICE_FINISH_REASONS = {"stop", "length", "content_filter", "function_call", "tool_calls", "error"}

_wrapped: list[tuple[str, Any]] = []
_lock = threading.RLock()
_pending_sdk: Optional["StructSDK"] = None
_import_hook_registered = False


def patch(sdk: StructSDK) -> None:
    """Patch an already loaded LiteLLM, or register one deferred activation.

    Finding the module does not execute it. wrapt owns the shared import
    machinery; this adapter only owns its one pending activation and bindings.
    """
    global _pending_sdk, _import_hook_registered
    with _lock:
        if _wrapped:
            return
        module = sys.modules.get("litellm")
        if module is not None:
            _patch_module(module, sdk)
            return
        if importlib.util.find_spec("litellm") is None:
            raise ImportError("No module named 'litellm'")
        _pending_sdk = sdk
        if not _import_hook_registered:
            _import_hook_registered = True
            try:
                wrapt.register_post_import_hook(_on_import, "litellm")
            except BaseException:
                _pending_sdk = None
                _import_hook_registered = False
                raise


def _on_import(module: ModuleType) -> None:
    global _pending_sdk, _import_hook_registered
    # Serialize activation with unpatch. A cancelled import hook must not
    # reactivate instrumentation after the host finishes importing the module.
    with _lock:
        _import_hook_registered = False
        sdk, _pending_sdk = _pending_sdk, None
        if sdk is not None and sdk._initialized and not sdk._activation_cancelled:
            _contain(lambda: _patch_module(module, sdk), "litellm.patch_on_import")


def unpatch() -> None:
    """Restore our bindings and cancel any pending activation.

    Leave wrapt's shared finder alone: other instrumentation may use it. The
    single registered callback becomes a no-op unless patch() activates again.
    """
    global _pending_sdk
    with _lock:
        _pending_sdk = None
        module = sys.modules.get("litellm")
        while _wrapped:
            name, original = _wrapped.pop()
            if module is not None:
                setattr(module, name, original)


def _patch_module(litellm: ModuleType, sdk: StructSDK) -> None:
    with _lock:
        if _wrapped:
            return
        tracer = sdk.get_tracer(_TRACER_NAME)
        for name, is_async in (("completion", False), ("acompletion", True)):
            original = getattr(litellm, name, None)
            if original is None or getattr(original, "__struct_wrapped__", False):
                continue
            setattr(litellm, name, _wrap(original, tracer, sdk, is_async))
            _wrapped.append((name, original))


def _positional_names(function: Any) -> tuple[str, ...]:
    """The names LiteLLM binds positional arguments to (``completion`` and
    ``acompletion`` order them differently)."""
    try:
        return tuple(
            p.name
            for p in inspect.signature(function).parameters.values()
            if p.kind in (inspect.Parameter.POSITIONAL_ONLY, inspect.Parameter.POSITIONAL_OR_KEYWORD)
        )
    except (TypeError, ValueError):
        return ("model", "messages")


def _bound(names: tuple[str, ...], args: tuple, kwargs: dict) -> dict[str, Any]:
    """The call's arguments by name, for telemetry only; the host's ``args`` and
    ``kwargs`` are forwarded unchanged."""
    call = dict(zip(names, args))
    call.update(kwargs)
    return call


def _wrap(original: Any, tracer: trace.Tracer, sdk: StructSDK, is_async: bool) -> Any:
    names = _positional_names(original)
    if is_async:

        @functools.wraps(original)
        async def wrapper(*args: Any, **kwargs: Any) -> Any:
            return await drive_instrumented_call_async(
                lambda: _completion_common(original, args, kwargs, names, tracer, sdk),
                original,
                args,
                kwargs,
                site="litellm.acompletion",
            )

    else:

        @functools.wraps(original)
        def wrapper(*args: Any, **kwargs: Any) -> Any:
            return drive_instrumented_call(
                lambda: _completion_common(original, args, kwargs, names, tracer, sdk),
                original,
                args,
                kwargs,
                site="litellm.completion",
            )

    wrapper.__struct_wrapped__ = True  # type: ignore[attr-defined]  # ty: ignore[invalid-assignment]
    wrapper.__struct_original__ = original  # type: ignore[attr-defined]  # ty: ignore[invalid-assignment]
    return wrapper


def _completion_common(
    f: Any,
    args: tuple,
    kwargs: dict,
    names: tuple[str, ...],
    tracer: trace.Tracer,
    sdk: StructSDK,
) -> Generator:
    """Telemetry around one ``completion`` / ``acompletion``; ``yield`` marks the host call."""
    from struct_sdk.core import (
        _current_session_id,
        _safe,
        is_genai_suppressed,
        reset_genai,
        suppress_genai_token,
    )

    call = _bound(names, args, kwargs)
    messages = call.get("messages")
    provider, model = _resolve_provider_and_model(call.get("model"), call)
    propagate_provider_to_parent(provider)

    # ``acompletion=True`` makes the sync entry point return a coroutine.
    if is_genai_suppressed() or call.get("stream") or call.get("acompletion") is True:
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
            _set_request_settings(span, call)
            if isinstance(messages, list):
                span.set_attribute("struct.input.message_count", len(messages))
            if not sdk.capture_content:
                return  # no message walk, argument parsing or serialization
            mapped = _messages(messages)
            last_user = next((p for r, p in reversed(mapped) if r == "user"), None)
            propagate_user_prompt_to_parent(last_user)
            # Include system and developer messages in the captured chat history.
            record_content(
                sdk, span, "gen_ai.input.messages",
                truncate_and_serialize([{"role": r, "parts": p} for r, p in mapped]),
            )
            definitions = _tool_definitions(call.get("tools"), call.get("functions"))
            if definitions:
                record_content(sdk, span, "gen_ai.tool.definitions", safe_json(definitions))

        _safe(set_request_attrs, site="litellm.request_attrs")
        suppression: Any = None

        def suppress() -> None:
            nonlocal suppression
            suppression = suppress_genai_token()

        _safe(suppress, site="litellm.suppress")
        try:
            result = yield f, args, kwargs
        except Exception as e:
            record_span_error(span, e, sdk, "litellm")
            raise
        finally:
            # Released before the span's own context detaches (LIFO).
            _contain(lambda: reset_genai(suppression), "litellm.reset_suppression")
        _safe(lambda: _set_response_attrs(span, sdk, result), site="litellm.response_attrs")
        _safe(lambda: span.set_status(StatusCode.OK), site="litellm.ok")
        return result  # noqa: B901


def _resolve_provider_and_model(model: Any, kwargs: dict) -> tuple[str, str]:
    """``(gen_ai.provider.name, model without the routing prefix)`` for the
    model LiteLLM will call, after its ``model_alias_map``. Never raises."""
    if not isinstance(model, str) or not model:
        return "unknown", "unknown"
    raw_provider: Optional[str] = None
    bare = model
    try:
        import litellm

        aliases = getattr(litellm, "model_alias_map", None)
        if isinstance(aliases, dict) and isinstance(aliases.get(model), str) and aliases[model]:
            model = bare = aliases[model]
        custom = kwargs.get("custom_llm_provider")
        api_base = kwargs.get("api_base") or kwargs.get("base_url")
        resolved = litellm.get_llm_provider(
            model=model,
            custom_llm_provider=custom if isinstance(custom, str) else None,
            api_base=api_base if isinstance(api_base, str) else None,
        )
        if isinstance(resolved[0], str) and resolved[0]:
            bare = resolved[0]
        if isinstance(resolved[1], str) and resolved[1]:
            raw_provider = resolved[1]
    except Exception:  # noqa: BLE001 — resolution must never fault the call
        if "/" in model:
            raw_provider, bare = model.split("/", 1)
    if raw_provider is None:
        return "unknown", bare
    return _PROVIDER_NAMES.get(raw_provider, raw_provider), bare


# ---------------------------------------------------------------------------
# Request / response attributes
# ---------------------------------------------------------------------------


def _get(obj: Any, key: str, default: Any = None) -> Any:
    if obj is None:
        return default
    if isinstance(obj, dict):
        return obj.get(key, default)
    return getattr(obj, key, default)


def _number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _int(value: Any) -> int:
    return value if isinstance(value, int) and not isinstance(value, bool) else 0


def _set_request_settings(span: trace.Span, kwargs: dict) -> None:
    for key, attribute in (
        ("temperature", "gen_ai.request.temperature"),
        ("top_p", "gen_ai.request.top_p"),
        ("frequency_penalty", "gen_ai.request.frequency_penalty"),
        ("presence_penalty", "gen_ai.request.presence_penalty"),
    ):
        value = kwargs.get(key)
        if _number(value):
            span.set_attribute(attribute, value)
    max_tokens = kwargs.get("max_tokens")
    if max_tokens is None:
        max_tokens = kwargs.get("max_completion_tokens")
    if isinstance(max_tokens, int) and not isinstance(max_tokens, bool):
        span.set_attribute("gen_ai.request.max_tokens", max_tokens)
    seed = kwargs.get("seed")
    if isinstance(seed, int) and not isinstance(seed, bool):
        span.set_attribute("gen_ai.request.seed", seed)
    count = kwargs.get("n")
    if isinstance(count, int) and not isinstance(count, bool) and count != 1:
        span.set_attribute("gen_ai.request.choice.count", count)
    stop = kwargs.get("stop")
    if isinstance(stop, str):
        span.set_attribute("gen_ai.request.stop_sequences", [stop])
    elif isinstance(stop, list) and stop and all(isinstance(s, str) for s in stop):
        span.set_attribute("gen_ai.request.stop_sequences", stop)


def _set_response_attrs(span: trace.Span, sdk: StructSDK, response: Any) -> None:
    usage = _get(response, "usage")
    if usage is not None:
        prompt_details = _get(usage, "prompt_tokens_details")
        cache_write = _int(_get(usage, "cache_creation_input_tokens")) or _int(
            _get(prompt_details, "cache_creation_tokens")
        )
        input_tokens = _int(_get(usage, "prompt_tokens"))
        if cache_write and _get(prompt_details, "cache_creation_tokens") is None:
            # LiteLLM before 1.77.3 left Anthropic cache writes out of
            # prompt_tokens (and out of prompt_tokens_details).
            input_tokens += cache_write
        span.set_attribute("gen_ai.usage.input_tokens", input_tokens)
        span.set_attribute("gen_ai.usage.output_tokens", _int(_get(usage, "completion_tokens")))
        cache_read = _int(_get(prompt_details, "cached_tokens"))
        if cache_read:
            span.set_attribute("gen_ai.usage.cache_read.input_tokens", cache_read)
        if cache_write:
            span.set_attribute("gen_ai.usage.cache_creation.input_tokens", cache_write)
        reasoning = _int(_get(_get(usage, "completion_tokens_details"), "reasoning_tokens"))
        if reasoning:
            span.set_attribute("gen_ai.usage.reasoning.output_tokens", reasoning)
    for key, attribute in (("model", "gen_ai.response.model"), ("id", "gen_ai.response.id")):
        value = _get(response, key)
        if isinstance(value, str) and value:
            span.set_attribute(attribute, value)

    choices = _get(response, "choices") or []
    reasons = [r for r in (_get(c, "finish_reason") for c in choices) if isinstance(r, str) and r]
    if reasons:
        span.set_attribute("gen_ai.response.finish_reasons", reasons)
    if not choices:
        return
    # The first choice is the answer ``response.choices[0]`` gives the caller.
    _queue_tool_calls(_tool_call_ids(_get(choices[0], "message")))
    if not sdk.capture_content:
        return
    outputs: list[tuple[int, list[dict[str, Any]], str]] = []
    for position, choice in enumerate(choices):
        index = _get(choice, "index")
        message = _get(choice, "message")
        reason = _get(choice, "finish_reason")
        outputs.append((
            index if isinstance(index, int) and not isinstance(index, bool) else position,
            _content_parts(_get(message, "content")) + _tool_call_parts(message),
            reason if isinstance(reason, str) and reason in _CHOICE_FINISH_REASONS else "stop",
        ))
    # One output message per choice, in choice-index order.
    outputs.sort(key=lambda output: output[0])
    record_content(
        sdk, span, "gen_ai.output.messages",
        truncate_and_serialize(
            [{"role": "assistant", "parts": parts, "finish_reason": finish} for _, parts, finish in outputs]
        ),
    )


def _tool_call_ids(message: Any) -> list[tuple[str, str]]:
    """``(name, id)`` of each tool call in a response message, without reading
    the arguments: the linkage works with content capture off."""
    calls: list[tuple[str, str]] = []
    for call in _get(message, "tool_calls") or []:
        name, call_id = _get(_get(call, "function"), "name"), _get(call, "id")
        if isinstance(name, str) and name and isinstance(call_id, str) and call_id:
            calls.append((name, call_id))
    return calls


def _queue_tool_calls(calls: list[tuple[str, str]]) -> None:
    """Queue tool-call ids for ``struct.tool()``."""
    from struct_sdk.core import _ambient_pending_tool_calls

    if not calls:
        return
    _ambient_pending_tool_calls().enqueue(calls)


def _tool_definitions(tools: Any, functions: Any) -> list[dict[str, Any]]:
    """Chat-completions ``tools`` (``{"type": "function", "function": {...}}``)
    and legacy ``functions`` in the GenAI tool-definition shape: ``type`` and
    ``name`` at the top, then ``description`` and ``parameters``. The host's
    objects are only read."""
    definitions: list[dict[str, Any]] = []
    for tool in tools if isinstance(tools, list) else []:
        kind = _get(tool, "type")
        function = _get(tool, "function")
        source = function if function is not None else tool
        definition: dict[str, Any] = {"type": kind if isinstance(kind, str) and kind else "function"}
        name = _get(source, "name")
        if isinstance(name, str) and name:
            definition["name"] = name
        description = _get(source, "description")
        if isinstance(description, str) and description:
            definition["description"] = description
        parameters = _get(source, "parameters")
        if parameters is not None:
            definition["parameters"] = parameters
        definitions.append(definition)
    for function in functions if isinstance(functions, list) else []:
        name = _get(function, "name")
        if not isinstance(name, str) or not name:
            continue
        definition = {"type": "function", "name": name}
        description = _get(function, "description")
        if isinstance(description, str) and description:
            definition["description"] = description
        parameters = _get(function, "parameters")
        if parameters is not None:
            definition["parameters"] = parameters
        definitions.append(definition)
    return definitions


# ---------------------------------------------------------------------------
# Chat-completions messages -> spec parts
# ---------------------------------------------------------------------------


def _image_part(image_url: Any) -> dict[str, Any]:
    url = _get(image_url, "url") if not isinstance(image_url, str) else image_url
    if isinstance(url, str) and url.startswith("data:"):
        header, _, data = url.partition(",")
        mime = header[len("data:"):].split(";", 1)[0] or None
        return {"type": "blob", "modality": "image", "content": data[:256] + "...", "mime_type": mime}
    return {"type": "uri", "modality": "image", "uri": url if isinstance(url, str) else ""}


def _content_parts(content: Any) -> list[dict[str, Any]]:
    if content is None:
        return []
    if isinstance(content, str):
        return [{"type": "text", "content": content}] if content else []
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
            parts.append(_image_part(_get(entry, "image_url")))
        elif kind == "refusal":
            parts.append({"type": "text", "content": _get(entry, "refusal") or ""})
        else:
            parts.append({"type": kind if isinstance(kind, str) else "unknown"})
    return parts


def _arguments(raw: Any) -> Any:
    if isinstance(raw, str):
        try:
            return json.loads(raw) if raw else {}
        except (TypeError, ValueError):
            return raw
    return raw


def _tool_call_parts(message: Any) -> list[dict[str, Any]]:
    parts: list[dict[str, Any]] = []
    for call in _get(message, "tool_calls") or []:
        function = _get(call, "function")
        part: dict[str, Any] = {"type": "tool_call", "name": _get(function, "name") or ""}
        call_id = _get(call, "id")
        if call_id:
            part["id"] = call_id
        arguments = _get(function, "arguments")
        if arguments is not None:
            part["arguments"] = _arguments(arguments)
        parts.append(part)
    legacy = _get(message, "function_call")
    if legacy is not None:
        parts.append(
            {"type": "tool_call", "name": _get(legacy, "name") or "", "arguments": _arguments(_get(legacy, "arguments"))}
        )
    return parts


def _message(message: Any) -> Optional[tuple[str, list[dict[str, Any]]]]:
    """``(role, parts)`` for one chat-completions message; ``None`` when unmappable."""
    try:
        role = _get(message, "role")
        if not isinstance(role, str):
            return None
        if role in ("tool", "function"):
            part: dict[str, Any] = {"type": "tool_call_response"}
            call_id = _get(message, "tool_call_id")
            if call_id:
                part["id"] = call_id
            content = _get(message, "content")
            part["response"] = content if isinstance(content, str) else _content_parts(content)
            return "tool", [part]
        parts = _content_parts(_get(message, "content"))
        if role == "assistant":
            parts += _tool_call_parts(message)
        return role, parts
    except Exception:  # noqa: BLE001 — a hostile message loses its content, not the call
        return None


def _messages(messages: Any) -> list[tuple[str, list[dict[str, Any]]]]:
    if not isinstance(messages, list):
        return []
    out = []
    for message in messages:
        mapped = _message(message)
        if mapped is not None:
            out.append(mapped)
    return out
