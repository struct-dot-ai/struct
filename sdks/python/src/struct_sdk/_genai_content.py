"""Provider-agnostic GenAI content primitives — shared by the anthropic and
openai integrations.

This module is the single home for the pieces that are genuinely the same
across providers once a message/response has been mapped to the spec's
``{"role", "parts"}`` shape:

- Truncation constants + helpers (``truncate_field`` / ``truncate_parts`` /
  ``truncate_and_serialize`` / ``safe_json``).
- (Message content leaves the SDK through ``_operation_details.record_content``:
  span attributes, or one ``operation.details`` record per call.)
- ``propagate_user_prompt_to_parent`` — write-once parent ``gen_ai.input.messages``
  from the last user message's parts.

The per-provider MAPPER (Anthropic message blocks vs OpenAI Responses items ->
``parts``) is the only content code that stays provider-specific; it lives in
``anthropic.py`` / ``openai.py`` and calls into this module.

Both this bug (OpenAI emitting zero content) and the earlier reset bug came from
``openai.py`` diverging from ``anthropic.py``; sharing these primitives is the
structural fix. Everything here is written to NEVER fault the customer call —
each public emitter is wrapped in try/except -> ``logger.debug``.
"""

from __future__ import annotations

import contextlib
import json
import sys
from collections.abc import Generator
from contextvars import ContextVar, Token
from typing import Any, Callable, Mapping, Optional, cast
from urllib.parse import urlparse

from opentelemetry import trace
from opentelemetry.trace import StatusCode

from struct_sdk._logging import own_logger
from struct_sdk.core import _contain_logged, _record_span_error, _span_error_description, _suppressed

logger = own_logger("struct_sdk._genai_content")

# Max size for content attributes (JSON strings on spans).
_MAX_CONTENT_SIZE = 128 * 1024  # 128KB — generous limit for full message capture
_TRUNCATION_MARKER = "… [truncated]"
# Per-field cap: individual text/content fields longer than this get truncated.
_MAX_FIELD_SIZE = 16384  # 16KB per field


# ---------------------------------------------------------------------------
# Truncation / serialization
# ---------------------------------------------------------------------------

# Shared with every integration: a failed span's error, with its text only in span-content
# modes.
record_span_error = _record_span_error
span_error_description = _span_error_description


def truncate_field(value: "str | Any", max_len: int = _MAX_FIELD_SIZE) -> "str | Any":
    """Truncate a single string field if it exceeds ``max_len``."""
    if isinstance(value, str) and len(value) > max_len:
        return value[:max_len] + _TRUNCATION_MARKER
    return value


# Part fields that hold a structured payload (tool arguments and results), capped as
# serialized JSON. pydantic-ai puts a tool's output under ``result``, OTel under
# ``response``.
_STRUCTURED_PART_FIELDS = ("arguments", "response", "result")


def truncate_parts(parts: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Cap every field of message parts: any string field (text, reasoning, ids, URIs,
    inline data, tool results) at 16 KiB, and a structured tool payload at 16 KiB of
    its JSON. Keys are kept."""
    result = []
    for part in parts:
        part = dict(part)  # shallow copy
        for key, value in part.items():
            if isinstance(value, str):
                part[key] = truncate_field(value)
            elif key in _STRUCTURED_PART_FIELDS and isinstance(value, (dict, list)):
                serialized = json.dumps(value, default=str)
                if len(serialized) > _MAX_FIELD_SIZE:
                    part[key] = serialized[:_MAX_FIELD_SIZE] + _TRUNCATION_MARKER
        result.append(part)
    return result


def truncate_and_serialize(obj: Any, max_size: int = _MAX_CONTENT_SIZE) -> str:
    """Truncate individual fields in message structures, then serialize.

    Unlike a blind string slice, this preserves valid JSON by truncating
    content/arguments/response fields within parts before serialization.
    If the result still exceeds ``max_size`` after field truncation, keeps the
    whole leading array elements that fit, so the result stays valid JSON.
    """
    if isinstance(obj, (list, tuple)):
        truncated = []
        for item in obj:
            if isinstance(item, dict):
                item = dict(item)  # shallow copy
                if "parts" in item and isinstance(item["parts"], list):
                    item["parts"] = truncate_parts(item["parts"])
                elif "content" in item and isinstance(item["content"], str):
                    # Top-level content (e.g. system_instructions format)
                    item["content"] = truncate_field(item["content"])
            truncated.append(item)
        result = json.dumps(truncated, default=str)
    else:
        result = json.dumps(obj, default=str)

    # Still too large after field-level truncation: keep whole leading array
    # elements that fit, so the result is always valid JSON. (Cutting at the last
    # "}" could land inside a nested part and leave its message open.)
    if len(result) > max_size:
        if not isinstance(obj, (list, tuple)):
            return "[]"
        kept: list[str] = []
        size = 2  # the enclosing brackets
        for item in truncated:
            encoded = json.dumps(item, default=str)
            if not kept and size + len(encoded) > max_size:
                # A first message too large on its own keeps its whole leading
                # parts instead, so a single oversize message is never dropped.
                encoded = _leading_parts_that_fit(item, max_size - size) or ""
                if encoded:
                    kept.append(encoded)
                break
            extra = len(encoded) + (2 if kept else 0)  # ", " between elements
            if size + extra > max_size:
                break
            kept.append(encoded)
            size += extra
        result = "[" + ", ".join(kept) + "]"

    return result


def _leading_parts_that_fit(item: Any, budget: int) -> Optional[str]:
    """``item`` (a message) serialized with only the leading ``parts`` that fit in
    ``budget`` characters, or ``None`` when it has no parts or none fit."""
    if not isinstance(item, dict) or not isinstance(item.get("parts"), list):
        return None
    # Linear: the envelope and each part are serialized once (re-serializing the
    # growing prefix per part was quadratic on the host's request path).
    marker = "\x00struct-parts\x00"
    envelope = json.dumps({**item, "parts": marker}, default=str)
    marker_json = json.dumps(marker)
    if envelope.count(marker_json) != 1:  # the message itself holds the marker text
        return _leading_parts_that_fit_slow(item, budget)
    size = len(envelope) - len(marker_json) + 2  # the parts list's brackets
    kept: list[str] = []
    for part in item["parts"]:
        encoded = json.dumps(part, default=str)
        extra = len(encoded) + (2 if kept else 0)  # ", " between parts
        if size + extra > budget:
            break
        kept.append(encoded)
        size += extra
    if not kept:
        return None
    return envelope.replace(marker_json, "[" + ", ".join(kept) + "]", 1)


def _leading_parts_that_fit_slow(item: Any, budget: int) -> Optional[str]:
    """``_leading_parts_that_fit`` for a message containing its marker text."""
    parts: list[Any] = []
    best: Optional[str] = None
    for part in item["parts"]:
        candidate = json.dumps({**item, "parts": [*parts, part]}, default=str)
        if len(candidate) > budget:
            break
        parts.append(part)
        best = candidate
    return best


def safe_json(obj: Any) -> str:
    """Safely serialize to JSON string with field-level truncation."""
    try:
        return truncate_and_serialize(obj)
    except Exception:
        return "[]"


# ---------------------------------------------------------------------------
# Host-boundary span lifecycle
# ---------------------------------------------------------------------------

def _contain(fn: Any, site: str) -> None:
    """``_safe`` with BASE-exception containment, for satellites that run
    directly ON THE HOST CALL PATH only: guarded_client_span's start/attach/
    finalize/end, and the create-path error satellites that stringify the
    host's exception inside ``gen.throw``. There, a host-installed
    SpanProcessor (or a host exception's ``__str__``) raising
    KeyboardInterrupt/SystemExit would otherwise replace the provider's
    successful result or in-flight exception — the one thing the harness
    guarantees cannot happen. Deliberately NOT the global ``_safe``
    semantics: everywhere else, delaying a genuine Ctrl-C matters more than
    a hostile input.

    Only the first fault per site carries a traceback: a stream's
    per-event hooks would otherwise format one per event.
    """
    _contain_logged(fn, site=site)


@contextlib.contextmanager
def guarded_client_span(
    tracer: Any, span_name: str, *, keep_open: Optional[Callable[[], bool]] = None,
    end_on_success: bool = True,
) -> Generator[Any, None, None]:
    """Explicit CLIENT span with ``_safe``-guarded start and end.

    ``keep_open`` hands the span's END to another owner: when it returns True at
    exit, everything else still runs (the ambient context is detached on this
    task) but the span stays open, and that owner must end it exactly once — the
    raw ``create(stream=True)`` event stream, which ends it when the stream does.

    ``end_on_success=False`` is for streaming calls: when the block exits
    WITHOUT an exception the span is left open (still detached from the
    ambient context) because the caller hands it to a stream wrapper that
    ends it exactly once; the caller must end it itself if that hand-off
    fails. An exception exit ends it here unless ``keep_open`` says another
    owner already has it.

    Deliberately NOT ``start_as_current_span``: ``use_span``'s exit runs
    ``span.end()`` — and with it every customer-added ``SpanProcessor.on_end``
    — plus its own ``record_exception``/``set_status`` (which stringify the
    host's exception) UNGUARDED, and in the create-path generator sandwich
    that exit executes on the ``gen.send``/``gen.throw`` HOST path. A broken
    processor or a host exception with a raising ``__str__`` would replace
    the customer's result/exception (host-crash-on-success).

    This CM starts the span under ``_safe`` (yields ``None`` on failure — the
    caller's ``_safe`` satellites degrade to no-telemetry) and ends it under
    ``_safe`` on every exit. Ambient propagation is GUARDED, not removed: the
    span is attached to the current context via a ``_safe`` satellite so a
    customer's own downstream instrumentation (their HTTP-layer spans fired
    during the provider call) still nests under ``chat`` — removing
    propagation outright was struct-sdk-typescript's round-2 regression
    (#3280, 343de609d). A hostile runtime context degrades to no-ambient
    (span still emitted; event linkage rides the explicit span); OTel's
    ``context.detach`` swallows internally and is ``_safe``-wrapped besides.
    Nothing host-controllable wraps the caller's block unguarded. Mirrors
    struct-sdk-typescript's ``instrumentCall``.
    """
    from opentelemetry import trace as _trace

    from struct_sdk.core import (
        _attach_current_span,
        _detach_current_span,
    )

    span: Any = None
    token: Any = None
    enter_task: Any = None

    def start() -> None:
        nonlocal span
        span = tracer.start_span(span_name, kind=_trace.SpanKind.CLIENT)

    # DOCUMENTED DEGRADE: if a host-installed SpanProcessor raises from
    # on_start, the OTel SDK lets it propagate out of start_span WITHOUT
    # guarding (SynchronousMultiSpanProcessor.on_start is a bare loop) and
    # the just-created span's reference never escapes the SDK frame — it is
    # unrecoverable at this layer, and earlier processors see an on_start
    # with no on_end. Host survival takes precedence (the OTel spec requires
    # processors not to throw). We avoid tracking every span in a global
    # registry just to recover from a broken processor.
    _contain(start, "genai.client_span.start")

    if span is not None:
        def attach_ambient() -> None:
            # Reuse the SDK's ONE ambient-context lifecycle (task-aware pair
            # from core): a cross-task exit must SKIP the detach — OTel logs
            # "Failed to detach context" at ERROR internally, before _safe
            # could suppress it. No second lifecycle to drift.
            nonlocal token, enter_task
            token, enter_task = _attach_current_span(span)

        _contain(attach_ambient, "genai.client_span.attach")
    # Tracked explicitly, not via sys.exc_info(): a caller inside its own
    # ``except`` block would otherwise read as failed on a clean exit.
    failed = False
    try:
        yield span
    except BaseException:
        failed = True
        raise
    finally:
        if span is not None:
            def finalize_base_exception() -> None:
                # The caller's except-blocks record ordinary Exceptions; a
                # BaseException (CancelledError, KeyboardInterrupt) bypasses
                # them, so record it here — status + error.type only, message
                # is the type name (never str(exc): hostile __str__).
                # GeneratorExit is normal generator teardown, not a failure.
                exc = sys.exc_info()[1]
                if (
                    exc is not None
                    and not isinstance(exc, Exception)
                    and not isinstance(exc, GeneratorExit)
                ):
                    span.set_attribute("error.type", type(exc).__name__)
                    span.set_status(StatusCode.ERROR, type(exc).__name__)

            _contain(finalize_base_exception, "genai.client_span.finalize_base")
        _contain(lambda: _detach_current_span(token, enter_task), "genai.client_span.detach")
        if (
            span is not None
            and (end_on_success or failed)
            and not (keep_open is not None and keep_open())
        ):
            _contain(span.end, "genai.client_span.end")


# ---------------------------------------------------------------------------
# Generator-sandwich drivers — the host-boundary CHOKE POINT
# ---------------------------------------------------------------------------
#
# Provider modules express telemetry as a generator that yields exactly once:
# ``f, call_args, call_kwargs = yield`` marks the host call; code before the
# yield is setup, the except-block is error telemetry, code after is success
# telemetry. These two drivers own EVERY interaction with such a generator
# (prime / error-forward / complete) under BaseException containment, so the
# host-crash-on-success invariant holds structurally: a telemetry fault at
# ANY point degrades telemetry, never the host call. Per-site ``_safe`` /
# ``_contain`` calls inside the generators improve degradation quality (a
# broken satellite loses one attribute, not the span); they are no longer
# what stands between a hostile input and the customer's result. Mirrors
# struct-sdk-typescript's single ``instrumentCall`` combinator (and OTel
# contrib's ``safeExecuteInTheMiddle``).


def _log_contained(site: str) -> None:
    """``_contain``'s report, for a fault caught inline: call it from the
    ``except`` block. Only the first fault per site carries a traceback."""
    try:
        _suppressed(site)
    except BaseException:  # noqa: BLE001 — containment is the contract here
        pass


def _prime_sandwich(make_gen: Any, site: str) -> Any:
    """Create + advance the telemetry generator to its yield, contained.

    Returns ``(gen, f, call_args, call_kwargs)`` or ``None`` on any fault —
    including a hostile yielded shape — so the caller can degrade to an
    uninstrumented host call.
    """
    try:
        gen = make_gen()
        f, call_args, call_kwargs = next(gen)
        return gen, f, call_args, call_kwargs
    except BaseException:  # noqa: BLE001
        _log_contained(site + ".prime")
        return None


def _forward_error(gen: Any, exc: BaseException, site: str) -> Any:
    """Drive the generator's error path, contained. The host's original
    exception must keep propagating AS ITSELF even if the generator's error
    telemetry raises something else. Returns a ``StopIteration`` value only
    if the generator swallowed the error and returned one."""
    try:
        gen.throw(exc)
    except StopIteration as e:
        return e.value
    except BaseException as out:
        if out is exc:
            raise
        _log_contained(site + ".error_telemetry")
        raise exc from None
    # Generator yielded again instead of re-raising — out of contract;
    # surface the host's error regardless.
    raise exc


def _complete_sandwich(gen: Any, result: Any, site: str) -> Any:
    """Drive the generator's success path, contained. After the host call
    SUCCEEDS, nothing raised during telemetry completion may replace the
    result (a lazy response property can raise even ``KeyboardInterrupt``
    during extraction)."""
    try:
        return gen.send(result)
    except StopIteration as e:
        return e.value
    except BaseException:  # noqa: BLE001 — telemetry-only from here
        _log_contained(site + ".completion")
        return result


def drive_instrumented_call(
    make_gen: Any, original: Any, args: Any, kwargs: Any, site: str
) -> Any:
    """SYNC choke point: telemetry generator sandwich around ``original``."""
    primed = _prime_sandwich(make_gen, site)
    if primed is None:
        return original(*args, **kwargs)
    gen, f, call_args, call_kwargs = primed
    try:
        result = f(*call_args, **call_kwargs)
    except BaseException as exc:  # host error — forward into the generator
        return _forward_error(gen, exc, site)
    return _complete_sandwich(gen, result, site)


async def drive_instrumented_call_async(
    make_gen: Any, original: Any, args: Any, kwargs: Any, site: str
) -> Any:
    """ASYNC choke point — identical semantics; only the host call awaits."""
    primed = _prime_sandwich(make_gen, site)
    if primed is None:
        return await original(*args, **kwargs)
    gen, f, call_args, call_kwargs = primed
    try:
        result = await f(*call_args, **call_kwargs)
    except BaseException as exc:  # host error — forward into the generator
        return _forward_error(gen, exc, site)
    return _complete_sandwich(gen, result, site)


# ---------------------------------------------------------------------------
# Platform detection — shared by the anthropic/openai emitters
# ---------------------------------------------------------------------------

# Instrumentation scopes of frameworks whose own inference and tool spans own
# the calls under them (their own OpenTelemetry, enabled by the host).
AG2_SCOPE = "opentelemetry.instrumentation.ag2"
ADK_SCOPE = "gcp.vertex.agent"
_FRAMEWORK_SCOPES: tuple[str, ...] = (AG2_SCOPE,)
_INFERENCE_OPERATIONS = ("chat", "text_completion", "generate_content")


def framework_owns_current_span(
    operations: tuple[str, ...] = _INFERENCE_OPERATIONS, scopes: tuple[str, ...] = _FRAMEWORK_SCOPES,
) -> bool:
    """A recording span of one of ``operations`` from a framework's own
    instrumentation (``scopes``) is current: it owns this call, so Struct's
    span for it would be a duplicate. Never raises."""
    try:
        span = trace.get_current_span()
        if not span.is_recording():
            return False
        scope = getattr(getattr(span, "instrumentation_scope", None), "name", None)
        operation = (getattr(span, "attributes", None) or {}).get("gen_ai.operation.name")
        return scope in scopes and operation in operations
    except Exception:  # noqa: BLE001
        return False


# A framework that owns a model call (its span is current and it holds
# ``struct.suppress_genai``) can collect the provider's own usage for it: a
# framework such as AG2 converts the provider's response and drops the cache
# counts. The provider patch under it emits no span and reports the native
# numbers here instead. Keys: ``input_tokens`` (inclusive), ``output_tokens``,
# and when present ``cache_read``, ``cache_creation``, ``reasoning``.
_native_usage_sink: ContextVar[Optional[Callable[[dict[str, int]], None]]] = ContextVar(
    "struct_native_usage_sink", default=None
)


def collect_native_usage(sink: Callable[[dict[str, int]], None]) -> Token:
    """Route native usage reported under this context to ``sink``; reset with
    ``stop_collecting_native_usage``."""
    return _native_usage_sink.set(sink)


def stop_collecting_native_usage(token: Token) -> None:
    _native_usage_sink.reset(token)


def native_usage_wanted() -> bool:
    return _native_usage_sink.get() is not None


def report_native_usage(usage: dict[str, int]) -> None:
    """Hand a suppressed call's native usage to the owning framework span, if
    one asked for it. Never raises."""
    try:
        sink = _native_usage_sink.get()
        if sink is not None and usage:
            sink(usage)
    except BaseException:  # telemetry callbacks must not escape into the provider call
        logger.debug("Failed to report native usage", exc_info=True)


def detect_provider_from_resource(
    resource: Any,
    class_name_rules: tuple[tuple[frozenset[str], str], ...],
    host_rules: tuple[tuple[Callable[[str], bool], str], ...],
    default: str,
) -> str:
    """Best-knowledge ``gen_ai.provider.name`` from a bound resource.

    The platform client flavors (Bedrock/Vertex/Azure) reuse the exact same
    resource classes as the first-party clients, so the platform can only be
    read at call time from the resource's owning client: EXACT class names in
    the MRO first (exact, not substring — a customer class named
    ``NotAzureOpenAI`` must not match; real subclasses still match via their
    inherited base class in the MRO), then per-platform ``base_url`` host
    predicates matching only official endpoint shapes.

    Takes the RESOURCE, not the client: the ``_client`` attribute access is a
    host-boundary read (a proxied resource can raise from its descriptor —
    ``getattr(..., default)`` only swallows AttributeError), so it must happen
    inside this function's guard. Falls back to ``default`` whenever routing
    is not positively detectable; never raises.
    """
    try:
        client = getattr(resource, "_client", None)
        if client is None:
            return default
        mro_names = {cls.__name__ for cls in type(client).__mro__}
        for names, provider in class_name_rules:
            if mro_names & names:
                return provider
        host = urlparse(str(getattr(client, "base_url", "") or "")).hostname or ""
        for matches_host, provider in host_rules:
            if matches_host(host):
                return provider
    except Exception:  # noqa: BLE001 — detection must never fault the user's call
        pass
    return default


# ---------------------------------------------------------------------------
# Parent-span propagation
# ---------------------------------------------------------------------------

def propagate_user_prompt_to_parent(last_user_parts: Optional[list[dict[str, Any]]]) -> None:
    """Set the last user message on the parent invoke_agent span (write-once).

    This lets the waterfall UI show what the user asked without drilling into
    the child chat span. Provider-agnostic: the caller extracts the last user
    message's spec parts (Anthropic message blocks vs Responses items differ);
    this just stamps them once on the ambient ``_current_agent_span``.
    """
    try:
        if not last_user_parts:
            return
        from struct_sdk.core import _current_agent_span
        agent_span = _current_agent_span.get(None)
        if agent_span is None:
            return
        # Only set once — the first chat call within an invoke_agent scope wins.
        existing = None
        if hasattr(agent_span, "attributes"):
            existing = cast("Mapping[str, Any]", agent_span.attributes).get("gen_ai.input.messages")
        if existing:
            return
        agent_span.set_attribute(
            "gen_ai.input.messages",
            truncate_and_serialize([{"role": "user", "parts": last_user_parts}]),
        )
    except Exception:
        pass  # Never break the application for telemetry


def stamp_provider_once(agent_span: Any, provider: Optional[str]) -> None:
    """Write-once ``gen_ai.provider.name`` on an invoke_agent span.

    The GenAI spec puts ``gen_ai.provider.name`` on invoke_agent spans, but
    the layer that CREATES those spans (``struct.agent()``, the LangChain
    handler) is provider-agnostic — only a child inference call knows the
    value. The first child call stamps it; an agent that never reaches a
    model omits the attribute rather than carrying a framework name.

    Struct creates the agent span in ``struct.agent()`` or the LangChain
    handler. Struct owns the provider marker and sets it on the span
    after a successful write. The marker expires with the span.

    Semantics: "a real child provider" — if two child calls with DIFFERENT
    providers race in the same instant, either may win; both are real
    providers, and the semconv does not privilege one for a multi-provider
    agent. The sentinel is set only after a successful write, so a transient
    ``set_attribute`` failure can be retried by the next child call.
    """
    try:
        if not provider or agent_span is None:
            return
        if getattr(agent_span, "_struct_provider_stamped", False):
            return
        agent_span.set_attribute("gen_ai.provider.name", provider)
        try:
            agent_span._struct_provider_stamped = True
        except Exception:
            # Frozen/slotted span: sentinel unavailable. Worst case a later
            # child re-stamps another REAL provider — acceptable per the
            # semantics above.
            pass
    except Exception:
        pass  # Never break the application for telemetry


def propagate_provider_to_parent(provider: Optional[str]) -> None:
    """Stamp the ambient ``_current_agent_span`` with the child call's provider,
    unless a framework span that stamps it itself owns this call."""
    try:
        from opentelemetry import context as otel_context

        from struct_sdk.core import _PROVIDER_STAMP_OWNED_KEY, _current_agent_span

        if otel_context.get_value(_PROVIDER_STAMP_OWNED_KEY):
            return
        stamp_provider_once(_current_agent_span.get(None), provider)
    except Exception:
        pass  # Never break the application for telemetry


# ---------------------------------------------------------------------------
# Platform host predicates shared by the OpenAI and Anthropic integrations.
#
# Bedrock, Vertex and Snowflake each serve BOTH an OpenAI-compatible surface and
# the Anthropic Messages API on the same hosts, so both integrations need the
# same predicate — and pydantic_ai._platform() scans both rule sets and relies on
# them naming the same platform wherever they overlap. One copy here means they
# cannot drift (test_openai_and_anthropic_host_maps_agree_where_they_overlap
# still checks the assembled rule sets). Official endpoint host shapes only: a
# generic cloud host (API gateway, storage, an arbitrary *.amazonaws.com or
# *.googleapis.com proxy) is NOT platform routing and stays on the fallback.
# ---------------------------------------------------------------------------


def is_bedrock_host(host: str) -> bool:
    """True for Bedrock's runtime endpoints, which serve both APIs.

    AWS's endpoints page, verbatim: "bedrock-runtime.{region}.amazonaws.com
    (recommended) ... The OpenAI-compatible APIs are called on the /openai/v1
    paths of this endpoint rather than through the AWS SDKs", and
    "bedrock-mantle.{region}.api.aws ... for making inference requests for
    models hosted in Amazon Bedrock using the OpenAI-compatible endpoints and
    the Anthropic Messages API". Without the OpenAI side of this rule, Bedrock
    calls made with an unmodified OpenAI SDK reported first-party ``openai``:
    seen in our own traces as ``global.openai.gpt-6-sol`` arriving with
    ``gen_ai.provider.name="openai"``.

    Note the mantle host ends in ``.api.aws``, NOT ``.amazonaws.com``.
    """
    if host.startswith(("bedrock-runtime.", "bedrock-runtime-fips.")) and (
        host.endswith(".amazonaws.com") or host.endswith(".amazonaws.com.cn")
    ):
        return True
    return host.startswith("bedrock-mantle.") and host.endswith(".api.aws")


def is_vertex_host(host: str) -> bool:
    """True for Vertex AI's endpoints, global and regional.

    Google documents bringing an unmodified OpenAI client to Vertex by changing
    only the base URL: ``base_url="https://aiplatform.googleapis.com/v1/projects/
    {project_id}/locations/{location}/endpoints/openapi"`` and
    ``OPENAI_BASE_URL="https://${LOCATION}-aiplatform.googleapis.com/v1beta1/
    projects/${PROJECT_ID}/locations/${LOCATION}/endpoints/openapi"`` (read
    2026-11-17). A generic GCP host (``storage.googleapis.com``) is not routing.
    """
    return host == "aiplatform.googleapis.com" or host.endswith("-aiplatform.googleapis.com")


def is_snowflake_host(host: str) -> bool:
    """True for a Snowflake ACCOUNT host (open-enum extension ``snowflake``).

    Snowflake Cortex serves BOTH its OpenAI-compatible Chat Completions surface
    (``POST https://<account-identifier>.snowflakecomputing.com/api/v2/cortex/v1/
    chat/completions``, which "follows the OpenAI specification") and an Anthropic
    Messages surface on paths of the customer's own account host — "The Messages
    API follows the Anthropic specification and supports Claude models only"
    (read 2026-11-17). A suffix rule, never a bare ``snowflakecomputing.com``.
    """
    return host.endswith(".snowflakecomputing.com")
