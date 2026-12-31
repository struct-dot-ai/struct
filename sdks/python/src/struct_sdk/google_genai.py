"""google-genai auto-instrumentation (Gemini API and Vertex AI) — OTel GenAI
semantic conventions.

Patches ``generate_content`` at the CLASS level on both client flavors:

- ``google.genai.models.Models.generate_content``       (``client.models``)
- ``google.genai.models.AsyncModels.generate_content``  (``client.aio.models``)

Each call is one ``generate_content {model}`` CLIENT span
(``gen_ai.operation.name = "generate_content"``, the conventions' operation for
Gemini's GenerateContent) with ``gen_ai.provider.name`` ``gcp.vertex_ai`` for a
Vertex AI client or ``gcp.gemini`` otherwise, the request settings, response
model and id, raw finish reasons, and usage: ``promptTokenCount`` (which
already includes cached tokens) plus ``toolUsePromptTokenCount`` as the
inclusive input total, ``cachedContentTokenCount`` as the cached sub-count,
and ``candidatesTokenCount + thoughtsTokenCount`` as output with the thoughts
as the reasoning sub-count. Content follows ``ContentCaptureMode`` like the
Anthropic/OpenAI patches: the call's ``gen_ai.input.messages``,
``gen_ai.system_instructions``, ``gen_ai.tool.definitions`` and
``gen_ai.output.messages`` are built once and handed to
``_operation_details.record_content``, which puts them on the span in span
modes and on the call's one ``gen_ai.client.inference.operation.details``
record (written when the span ends) in event modes; thought parts are never
recorded. Content is mapped only when it is captured: ``contents`` go through
google-genai's own normalization (the request it sends), each returned
candidate is an output message with its own finish reason, in candidate-index
order, and tools become GenAI tool definitions.

Why not ``opentelemetry-instrumentation-google-genai``: driving it from
``struct.init()`` would make Struct alter the host process —
``instrument_generate_content`` sets
``os.environ["OTEL_INSTRUMENTATION_GENAI_EMIT_EVENT"] = "true"`` (process-wide,
changing every util-genai-based instrumentor the host runs) and rewrites the
original google-genai function's ``__code__`` (``_set_co_filename``). When the
host installs that instrumentor itself, Struct leaves google-genai unpatched.

Owner per span: no span when a framework layer owns the call
(``struct.suppress_genai``: LangChain, pydantic-ai) or when the current span
is a recording inference span from Google ADK (``gcp.vertex.agent``) or the
upstream instrumentor — ADK emits its own ``generate_content`` span around the
model call.

Scope and non-goals: ``generate_content_stream`` passes through with no span
(the stream is never consumed or buffered); automatic function calling inside
one ``generate_content`` call is one span.

Auto-applied by ``struct.init()`` when ``google-genai`` is installed.
"""

from __future__ import annotations

import base64
import functools
import inspect
from typing import TYPE_CHECKING, Any, Generator, Optional

from opentelemetry import trace
from opentelemetry.trace import StatusCode

from struct_sdk._genai_content import (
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

logger = own_logger("struct_sdk.google_genai")

_TRACER_NAME = "struct-sdk-google-genai"
_OPERATION = "generate_content"
_UPSTREAM_FILE = "opentelemetry/instrumentation/google_genai"
# Instrumentation scopes whose current inference span owns the model call.
_OWNING_SCOPES = ("gcp.vertex.agent", "opentelemetry.instrumentation.google_genai")
_INFERENCE_OPERATIONS = ("generate_content", "chat", "text_completion")
# Inline data previews: the first 256 bytes, base64-encoded.
_BLOB_PREVIEW_BYTES = 256

_wrapped: list[tuple[type, Any]] = []


def patch(sdk: StructSDK) -> None:
    """Patch ``Models`` / ``AsyncModels.generate_content``. Raises ImportError
    if google-genai is not installed."""
    from google.genai.models import AsyncModels, Models

    if _wrapped or _upstream_instrumented(Models.generate_content):
        return
    tracer = sdk.get_tracer(_TRACER_NAME)
    for cls, is_async in ((Models, False), (AsyncModels, True)):
        original = cls.__dict__.get("generate_content")
        if original is None or getattr(original, "__struct_wrapped__", False):
            continue
        cls.generate_content = _wrap(original, tracer, sdk, is_async)  # type: ignore[method-assign]
        _wrapped.append((cls, original))


def unpatch() -> None:
    """Restore the original methods. Primarily for tests."""
    while _wrapped:
        cls, original = _wrapped.pop()
        setattr(cls, "generate_content", original)


def _upstream_instrumented(function: Any) -> bool:
    """Whether ``opentelemetry-instrumentation-google-genai`` already wraps
    ``function`` (the check Google ADK itself uses)."""
    try:
        while (inner := getattr(function, "__wrapped__", None)) is not None:
            code = getattr(function, "__code__", None)
            if code is not None and _UPSTREAM_FILE in code.co_filename.replace("\\", "/"):
                return True
            function = inner
    except Exception:  # noqa: BLE001
        pass
    return False


def _wrap(original: Any, tracer: trace.Tracer, sdk: StructSDK, is_async: bool) -> Any:
    if is_async:

        @functools.wraps(original)
        async def wrapper(*args: Any, **kwargs: Any) -> Any:
            return await drive_instrumented_call_async(
                lambda: _generate_common(original, args, kwargs, tracer, sdk),
                original,
                args,
                kwargs,
                site="google_genai.generate_content.async",
            )

    else:

        @functools.wraps(original)
        def wrapper(*args: Any, **kwargs: Any) -> Any:
            return drive_instrumented_call(
                lambda: _generate_common(original, args, kwargs, tracer, sdk),
                original,
                args,
                kwargs,
                site="google_genai.generate_content.sync",
            )

    wrapper.__struct_wrapped__ = True  # type: ignore[attr-defined]  # ty: ignore[invalid-assignment]
    wrapper.__struct_original__ = original  # type: ignore[attr-defined]  # ty: ignore[invalid-assignment]
    return wrapper


def _generate_common(f: Any, args: tuple, kwargs: dict, tracer: trace.Tracer, sdk: StructSDK) -> Generator:
    """Telemetry around one ``generate_content``; ``yield`` marks the host call."""
    from struct_sdk.core import _current_session_id, _safe, is_genai_suppressed

    model = kwargs.get("model")
    model = model if isinstance(model, str) and model else "unknown"
    models = args[0] if args else kwargs.get("self")
    provider = _provider(models)
    propagate_provider_to_parent(provider)

    if is_genai_suppressed() or _outer_inference_span():
        result = yield f, args, kwargs
        return result  # noqa: B901

    with guarded_client_span(tracer, f"{_OPERATION} {model}") as span:
        if span is None:
            result = yield f, args, kwargs
            return result  # noqa: B901
        contents = kwargs.get("contents")
        config = kwargs.get("config")

        def set_request_attrs() -> None:
            span.set_attribute("gen_ai.operation.name", _OPERATION)
            span.set_attribute("gen_ai.provider.name", provider)
            span.set_attribute("gen_ai.request.model", model)
            session_id = _current_session_id.get(None)
            if session_id:
                span.set_attribute("gen_ai.conversation.id", session_id)
            settings = _config(config)
            _set_config_attrs(span, settings)
            if not sdk.capture_content:
                return  # nothing below is recorded: skip the content work
            messages = _messages(contents, getattr(models, "_api_client", None))
            system = _system_parts(_get(settings, "system_instruction"))
            last_user = next((p for r, p in reversed(messages) if r == "user"), None)
            propagate_user_prompt_to_parent(last_user)
            # Content: on the span and/or the call's operation.details record.
            record_content(
                sdk, span, "gen_ai.input.messages",
                truncate_and_serialize([{"role": r, "parts": p} for r, p in messages]),
            )
            if system:
                record_content(sdk, span, "gen_ai.system_instructions", truncate_and_serialize(system))
            tools = _get(settings, "tools")
            if tools:
                record_content(sdk, span, "gen_ai.tool.definitions", safe_json(_tool_definitions(tools, provider)))

        _safe(set_request_attrs, site="google_genai.generate_content.request_attrs")
        try:
            result = yield f, args, kwargs
        except Exception as e:
            record_span_error(span, e, sdk, "google_genai")
            raise
        _safe(
            lambda: _set_response_attrs(span, sdk, result),
            site="google_genai.generate_content.response_attrs",
        )
        _safe(lambda: span.set_status(StatusCode.OK), site="google_genai.generate_content.ok")
        return result  # noqa: B901


def _provider(models: Any) -> str:
    try:
        client = getattr(models, "_api_client", None)
        if client is not None and getattr(client, "vertexai", False) is True:
            return "gcp.vertex_ai"
    except Exception:  # noqa: BLE001 — detection must never fault the call
        pass
    return "gcp.gemini"


def _outer_inference_span() -> bool:
    """A recording inference span from Google ADK or the upstream
    instrumentor is current: it owns this call."""
    span = trace.get_current_span()
    try:
        if not span.is_recording():
            return False
        scope = getattr(getattr(span, "instrumentation_scope", None), "name", None)
        operation = (getattr(span, "attributes", None) or {}).get("gen_ai.operation.name")
        return scope in _OWNING_SCOPES and operation in _INFERENCE_OPERATIONS
    except Exception:  # noqa: BLE001
        return False


# ---------------------------------------------------------------------------
# Request / response attributes
# ---------------------------------------------------------------------------


def _get(obj: Any, key: str, default: Any = None) -> Any:
    if obj is None:
        return default
    if isinstance(obj, dict):
        return obj.get(key, default)
    return getattr(obj, key, default)


def _config(config: Any) -> Any:
    """A dict ``config`` as google-genai reads it (``GenerateContentConfig``
    accepts snake_case and camelCase keys); anything else as given. Read-only:
    the caller's dict is not changed."""
    if isinstance(config, dict):
        try:
            from google.genai import types

            return types.GenerateContentConfig.model_validate(config)
        except Exception:  # noqa: BLE001 — google-genai rejects it itself
            return config
    return config


def _tool_definitions(tools: Any, provider: str) -> list[dict[str, Any]]:
    """``config.tools`` as GenAI tool definitions: one ``function`` definition
    per function declaration or Python callable, ``{"type": name, "name":
    name}`` for each built-in tool (``google_search``, ``code_execution``, …)."""
    from google.genai import types

    definitions: list[dict[str, Any]] = []
    for tool in tools if isinstance(tools, (list, tuple)) else [tools]:
        try:
            definitions.extend(_tool_definition(tool, types, provider))
        except Exception:  # noqa: BLE001 — one odd tool must not hide the others
            name = getattr(tool, "__name__", None) or type(tool).__name__
            definitions.append({"type": "function", "name": str(name)})
    return definitions


def _tool_definition(tool: Any, types: Any, provider: str) -> list[dict[str, Any]]:
    if isinstance(tool, dict):
        tool = types.Tool.model_validate(tool)
    if isinstance(tool, types.Tool):
        definitions = [_function_definition(d) for d in tool.function_declarations or []]
        for field in type(tool).model_fields:
            if field != "function_declarations" and getattr(tool, field, None) is not None:
                definitions.append({"type": field, "name": field})
        return definitions
    if callable(tool):
        api_option = "VERTEX_AI" if provider == "gcp.vertex_ai" else "GEMINI_API"
        declaration = types.FunctionDeclaration.from_callable_with_api_option(callable=tool, api_option=api_option)
        return [_function_definition(declaration)]
    # An MCP session or tool google-genai calls through.
    kind = "mcp" if type(tool).__module__.split(".")[0] == "mcp" else type(tool).__name__
    return [{"type": kind, "name": type(tool).__name__}]


def _function_definition(declaration: Any) -> dict[str, Any]:
    definition: dict[str, Any] = {"type": "function", "name": declaration.name or ""}
    if declaration.description:
        definition["description"] = declaration.description
    schema = getattr(declaration, "parameters_json_schema", None)
    if schema is None and declaration.parameters is not None:
        # Google's Schema (``type="OBJECT"``) as JSON Schema (``"object"``).
        schema = declaration.parameters.json_schema.model_dump(mode="json", exclude_none=True, by_alias=True)
    if schema is not None:
        definition["parameters"] = schema
    return definition


def _number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _set_config_attrs(span: trace.Span, config: Any) -> None:
    for key, attribute in (
        ("temperature", "gen_ai.request.temperature"),
        ("top_p", "gen_ai.request.top_p"),
        ("top_k", "gen_ai.request.top_k"),
        ("frequency_penalty", "gen_ai.request.frequency_penalty"),
        ("presence_penalty", "gen_ai.request.presence_penalty"),
    ):
        value = _get(config, key)
        if _number(value):
            span.set_attribute(attribute, value)
    max_tokens = _get(config, "max_output_tokens")
    if isinstance(max_tokens, int) and not isinstance(max_tokens, bool):
        span.set_attribute("gen_ai.request.max_tokens", max_tokens)
    seed = _get(config, "seed")
    if isinstance(seed, int) and not isinstance(seed, bool):
        span.set_attribute("gen_ai.request.seed", seed)
    count = _get(config, "candidate_count")
    if isinstance(count, int) and not isinstance(count, bool) and count != 1:
        span.set_attribute("gen_ai.request.choice.count", count)
    stops = _get(config, "stop_sequences")
    if isinstance(stops, list) and all(isinstance(s, str) for s in stops):
        span.set_attribute("gen_ai.request.stop_sequences", stops)


def _int(value: Any) -> int:
    return value if isinstance(value, int) and not isinstance(value, bool) else 0


def _set_response_attrs(span: trace.Span, sdk: StructSDK, response: Any) -> None:
    usage = _get(response, "usage_metadata")
    if usage is not None:
        prompt = _int(_get(usage, "prompt_token_count")) + _int(_get(usage, "tool_use_prompt_token_count"))
        thoughts = _int(_get(usage, "thoughts_token_count"))
        span.set_attribute("gen_ai.usage.input_tokens", prompt)
        span.set_attribute("gen_ai.usage.output_tokens", _int(_get(usage, "candidates_token_count")) + thoughts)
        cached = _int(_get(usage, "cached_content_token_count"))
        if cached:
            span.set_attribute("gen_ai.usage.cache_read.input_tokens", cached)
        if thoughts:
            span.set_attribute("gen_ai.usage.reasoning.output_tokens", thoughts)
    model_version = _get(response, "model_version")
    if isinstance(model_version, str) and model_version:
        span.set_attribute("gen_ai.response.model", model_version)
    response_id = _get(response, "response_id")
    if isinstance(response_id, str) and response_id:
        span.set_attribute("gen_ai.response.id", response_id)

    candidates = list(_get(response, "candidates") or [])
    reasons = [_finish_reason(_get(c, "finish_reason")) for c in candidates]
    raw_reasons = [r for r in reasons if r]
    if raw_reasons:
        span.set_attribute("gen_ai.response.finish_reasons", raw_reasons)
    if candidates:
        # The first candidate is the one ``response.text`` and the caller act on.
        _queue_tool_calls(candidates[0])
    if not candidates or not sdk.capture_content:
        return
    outputs: list[tuple[int, list[dict[str, Any]], str]] = []
    for position, candidate in enumerate(candidates):
        index = _get(candidate, "index")
        outputs.append((
            index if isinstance(index, int) and not isinstance(index, bool) else position,
            _parts(_get(_get(candidate, "content"), "parts")),
            _choice_finish_reason(reasons[position]),
        ))
    # One output message per candidate, in candidate-index order.
    outputs.sort(key=lambda output: output[0])
    record_content(
        sdk, span, "gen_ai.output.messages",
        truncate_and_serialize(
            [{"role": "assistant", "parts": parts, "finish_reason": finish} for _, parts, finish in outputs]
        ),
    )


def _finish_reason(value: Any) -> Optional[str]:
    if value is None:
        return None
    name = getattr(value, "value", value)
    return name if isinstance(name, str) and name else None


_CHOICE_FINISH_REASONS = {
    "STOP": "stop",
    "MAX_TOKENS": "length",
    "SAFETY": "content_filter",
    "RECITATION": "content_filter",
    "BLOCKLIST": "content_filter",
    "PROHIBITED_CONTENT": "content_filter",
    "SPII": "content_filter",
    "IMAGE_SAFETY": "content_filter",
    "IMAGE_PROHIBITED_CONTENT": "content_filter",
    "IMAGE_RECITATION": "content_filter",
    "MALFORMED_FUNCTION_CALL": "error",
}


def _choice_finish_reason(raw: Optional[str]) -> str:
    """The spec name where one fits; otherwise Google's own reason, lowercased
    (``UNEXPECTED_TOOL_CALL`` → ``unexpected_tool_call``), never a made-up stop."""
    if not raw:
        return "stop"
    return _CHOICE_FINISH_REASONS.get(raw, raw.lower())


def _queue_tool_calls(candidate: Any) -> None:
    """Queue function-call ids for ``struct.tool()``. The Gemini API
    often omits them; only calls that carry one are queued. Reads the raw parts,
    so it costs no content mapping when content is not captured."""
    from struct_sdk.core import _ambient_pending_tool_calls

    calls: list[tuple[str, str]] = []
    for part in _get(_get(candidate, "content"), "parts") or []:
        if _get(part, "thought"):
            continue
        call = _get(part, "function_call")
        name, call_id = _get(call, "name"), _get(call, "id")
        if isinstance(name, str) and name and isinstance(call_id, str) and call_id:
            calls.append((name, call_id))
    if not calls:
        return
    _ambient_pending_tool_calls().enqueue(calls)


# ---------------------------------------------------------------------------
# Content -> spec parts
# ---------------------------------------------------------------------------


def _part(part: Any) -> Optional[dict[str, Any]]:
    if isinstance(part, str):
        return {"type": "text", "content": part}
    if _get(part, "thought") is True:
        return None  # thinking is never emitted
    text = _get(part, "text")
    if isinstance(text, str):
        return {"type": "text", "content": text}
    call = _get(part, "function_call")
    if call is not None:
        out: dict[str, Any] = {"type": "tool_call", "name": _get(call, "name") or ""}
        if _get(call, "id"):
            out["id"] = _get(call, "id")
        args = _get(call, "args")
        if args is not None:
            out["arguments"] = args
        return out
    response = _get(part, "function_response")
    if response is not None:
        result: dict[str, Any] = {"type": "tool_call_response"}
        if _get(response, "id"):
            result["id"] = _get(response, "id")
        result["response"] = _get(response, "response")
        return result
    blob = _get(part, "inline_data")
    if blob is not None:
        return _media_part("blob", _get(blob, "mime_type"), **_blob_preview(_get(blob, "data")))
    file_data = _get(part, "file_data")
    if file_data is not None:
        return _media_part("uri", _get(file_data, "mime_type"), uri=_get(file_data, "file_uri") or "")
    return None


def _media_part(kind: str, mime_type: Any, **fields: Any) -> dict[str, Any]:
    part: dict[str, Any] = {"type": kind}
    modality = mime_type.split("/", 1)[0] if isinstance(mime_type, str) else None
    if modality in ("image", "video", "audio"):
        part["modality"] = modality
    elif mime_type == "application/pdf" or modality == "text":
        part["modality"] = "document"
    part.update(fields)
    part["mime_type"] = mime_type
    return part


def _blob_preview(data: Any) -> dict[str, Any]:
    """A bounded, valid base64 value; truncation is separate metadata.

    Decode only enough of an already encoded string to inspect the preview,
    rather than materializing the full attachment on the request path.
    """
    truncated = False
    if isinstance(data, str):
        encoded_limit = 4 * ((_BLOB_PREVIEW_BYTES + 2) // 3)
        truncated = len(data) > encoded_limit
        try:
            data = base64.b64decode(data[:encoded_limit], validate=True)
        except ValueError:
            data = b""
    if not isinstance(data, bytes):
        data = b""
    preview: dict[str, Any] = {"content": base64.b64encode(data[:_BLOB_PREVIEW_BYTES]).decode("ascii")}
    if truncated or len(data) > _BLOB_PREVIEW_BYTES:
        preview["struct.truncated"] = True
    return preview


def _parts(parts: Any) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for part in parts or []:
        mapped = _part(part)
        if mapped is not None:
            out.append(mapped)
    return out


def _messages(contents: Any, api_client: Any = None) -> list[tuple[str, list[dict[str, Any]]]]:
    """``contents`` as ``(role, parts)`` messages, read through google-genai's
    own normalization (``_transformers.t_contents``, what the client sends: loose
    parts grouped by role, nested lists, ``File`` values, camelCase dicts). Falls
    back to a plain walk if that is unavailable or rejects the input."""
    if contents is None:
        return []
    normalized = _google_contents(contents, api_client)
    if normalized is not None:
        return [_message(_get(c, "role"), _parts(_get(c, "parts"))) for c in normalized]
    items = contents if isinstance(contents, list) else [contents]
    messages: list[tuple[str, list[dict[str, Any]]]] = []
    loose: list[dict[str, Any]] = []
    for item in items:
        if not isinstance(item, str) and _get(item, "parts") is not None:
            if loose:
                messages.append(("user", loose))
                loose = []
            messages.append(_message(_get(item, "role"), _parts(_get(item, "parts"))))
        else:
            mapped = _part(item)
            if mapped is not None:
                loose.append(mapped)
    if loose:
        messages.append(("user", loose))
    return messages


def _message(role: Any, parts: list[dict[str, Any]]) -> tuple[str, list[dict[str, Any]]]:
    mapped = "assistant" if role == "model" else "user"
    if mapped == "user" and parts and all(p["type"] == "tool_call_response" for p in parts):
        mapped = "tool"
    return mapped, parts


def _google_contents(contents: Any, api_client: Any) -> Optional[list[Any]]:
    try:
        from google.genai import _transformers

        t_contents = _transformers.t_contents
        # Older google-genai releases (1.12 among them) take the API client first.
        if "client" in inspect.signature(t_contents).parameters:
            return list(t_contents(api_client, contents))  # type: ignore[call-arg]  # ty: ignore[too-many-positional-arguments]
        return list(t_contents(contents))
    except Exception:  # noqa: BLE001 — telemetry falls back to its own walk
        return None


def _system_parts(instruction: Any) -> list[dict[str, Any]]:
    if instruction is None:
        return []
    if isinstance(instruction, str):
        return [{"type": "text", "content": instruction}]
    if _get(instruction, "parts") is not None:
        return _parts(_get(instruction, "parts"))
    if isinstance(instruction, list):
        return _parts(instruction)
    mapped = _part(instruction)
    return [mapped] if mapped else []
