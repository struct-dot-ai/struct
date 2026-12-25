"""pydantic-ai auto-instrumentation — pydantic-ai's own OpenTelemetry
instrumentation, driven with Struct's tracer provider.

pydantic-ai already emits OTel GenAI spans (``invoke_agent {agent}``,
``chat {model}``, ``execute_tool {tool}``) when instrumentation is on.
``struct.init()`` turns it on for every agent with ``Agent.instrument_all``
unless the application already configured a default through another instrumentor,
its own ``InstrumentationSettings``, or ``True``. pydantic-ai's
initial default is ``False``, the same value ``instrument_all(False)`` sets, so
an app keeps pydantic-ai uninstrumented with
``instrumentation_options={"pydantic_ai": {"enabled": False}}``, or per agent
with ``agent.instrument = False``. Agents that carry their own
``Instrumentation`` capability keep it.

Settings: content capture is enabled in every mode except ``none``
(``include_content = capture_content``); chat content goes to spans or to the
call's operation-details record according to the mode, and in ``none`` the
message structure, tool definitions and run history pydantic-ai still writes
are discarded. Binary content and the ``model_request_parameters`` attribute are off; message format
version 6 (tool results under ``role="tool"``, like Struct's own emitters) when
the installed pydantic-ai supports it; metrics go nowhere (pydantic-ai would
otherwise write them to the host's global meter provider).

Fault isolation: pydantic-ai's telemetry runs on the host's call path, so the
settings Struct creates write through a guarded tracer. Every span operation
(attributes, events, status, exception records, end) is contained, a span
current across an ``await`` detaches only on the task that attached it, and
content attributes are cut to Struct's limits as they are written. The
settings' message conversions, the run's ``final_result``, ``metadata`` and
tool/output result serialization are contained too (BaseException included:
none of them runs customer code), and pydantic-ai's
``set_error_status`` (which formats the exception when content is on) falls
back to a bare ERROR status, so a successful result or the host's original
exception always reaches the caller.

Owner per span: the Anthropic/OpenAI patches stand down only for the provider
call pydantic-ai itself makes under its ``chat`` span. Struct wraps the
``request`` / ``request_stream`` of pydantic-ai's provider models whose SDKs it
patches (``OpenAIResponsesModel``, ``OpenAIChatModel``, ``AnthropicModel``,
``GoogleModel``) or whose package is traced otherwise
(``BedrockConverseModel``): while one runs, or while a stream opens, under a recording
pydantic-ai ``chat`` span, ``struct.suppress_genai`` is set. pydantic-ai keeps
its ``chat`` span current in the caller's task while a stream is consumed, so
holding the key for the whole span would also silence the caller's own model
calls made between chunks.

Sessions: inside a ``struct.agent(session_id=...)`` scope, Struct's session
replaces the ``gen_ai.conversation.id`` pydantic-ai stamps on spans created on
Struct's provider; outside one, pydantic-ai's own conversation id (passed,
carried by ``message_history``, or generated) stays. pydantic-ai
instrumentation the host set up on its own provider keeps its conversation ids.

Auto-applied by ``struct.init()`` when ``pydantic_ai`` is installed; turn it off
with ``instrumentation_options={"pydantic_ai": {"enabled": False}}``.
"""

from __future__ import annotations

import asyncio
import contextlib
import contextvars
import functools
import inspect
import json
import logging
import os
import sys
import threading
from collections.abc import AsyncGenerator, Generator
from typing import TYPE_CHECKING, Any, Optional
from urllib.parse import urlparse

from opentelemetry import trace as otel_trace
from opentelemetry.sdk.trace import Span as SdkSpan
from opentelemetry.sdk.trace import SpanProcessor
from opentelemetry.trace import (
    Span,
    SpanKind,
    Status,
    StatusCode,
    Tracer,
    TracerProvider,
)

from struct_sdk._genai_content import (
    _MAX_CONTENT_SIZE,
    _MAX_FIELD_SIZE,
    _contain,
    truncate_and_serialize,
)
from struct_sdk._operation_details import CONTENT_KEYS, buffer_content

if TYPE_CHECKING:
    from struct_sdk.core import StructSDK

logger = logging.getLogger("struct_sdk.pydantic_ai")

_SCOPE = "pydantic-ai"
_MESSAGE_FORMAT_VERSION = 6

# pydantic-ai models that call an SDK Struct patches, or one that makes spans of
# its own. Their provider call is the boundary where the provider patch must stand
# down, and where the package's span is for the chat span.
_PROVIDER_MODELS: tuple[tuple[str, tuple[str, ...]], ...] = (
    ("pydantic_ai.models.openai", ("OpenAIResponsesModel", "OpenAIChatModel")),
    ("pydantic_ai.models.anthropic", ("AnthropicModel",)),
    ("pydantic_ai.models.google", ("GoogleModel",)),
    ("pydantic_ai.models.bedrock", ("BedrockConverseModel",)),
)

# InstrumentationSettings methods that only build telemetry, and what each
# returns when it fails.
_SETTINGS_FALLBACKS: tuple[tuple[str, Any], ...] = (
    ("handle_messages", None),
    ("messages_to_otel_messages", []),
    ("messages_to_otel_events", []),
    ("system_instructions_attributes", {}),
    ("aggregated_usage_attributes", {}),
    ("record_metrics", None),
)

# Every value conversion pydantic-ai's Instrumentation capability binds and runs on
# customer values for span attributes only: binary redaction, then serialization
# (``final_result``, run ``metadata``, output-function arguments and results, a
# deferred tool's metadata, ``pydantic_ai.all_messages``). On Struct runs each
# returns a placeholder instead of raising. ``to_json`` is contained too
# so a deferral's ``repr`` fallback is never reached.
_CONVERSIONS = ("redact_binary_content", "serialize_any", "safe_to_json", "to_json")

# Whether the Instrumentation capability running now uses Struct's settings: the
# serializers above are contained only for those runs.
_struct_run: contextvars.ContextVar[bool] = contextvars.ContextVar("struct_sdk_pydantic_ai_run", default=False)

# Where pydantic-ai binds ``set_error_status``.
_ERROR_STATUS_MODULES = ("pydantic_ai._instrumentation", "pydantic_ai._model_request_attempts")

# What patch() changed, so unpatch() can restore it (tests).
_installed_settings: Any = None
# The SDK whose content mode routes pydantic-ai's content attributes.
_content_sdk: Any = None
_processor: Optional["_SessionProcessor"] = None
_struct_span_processor: Any = None  # Struct's provider's span pipeline, set by patch()

# The struct.agent() span a pydantic-ai span started under (a private attribute on the
# live span), and whether this opentelemetry-sdk hands processors the live span as it
# ends (1.40+).
_AGENT_SPAN_ATTR = "_struct_agent_span"
_ENDING_HOOK = "_on_ending" in getattr(getattr(SdkSpan.end, "__code__", None), "co_names", ())
# Set while Struct's guarded tracer starts a span: on a host's provider, how the session processor
# tells Struct's pydantic-ai spans from the host's own instrumentation.
_starting_guarded_span: contextvars.ContextVar[bool] = contextvars.ContextVar("_starting_guarded_span", default=False)
_wrapped: list[tuple[Any, str, Any]] = []
_pending_models: list[tuple[str, tuple[str, ...]]] = []
_lock = threading.Lock()


def _reset_after_fork() -> None:
    """A forked child gets a fresh lock: one another thread held at fork time would stay
    locked in the child and hang its first model request (provider patching takes it)."""
    global _lock
    _lock = threading.Lock()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_reset_after_fork)


def patch(sdk: StructSDK) -> None:
    """Turn on pydantic-ai's instrumentation on Struct's provider. Raises
    ImportError if pydantic-ai is not installed."""
    global _installed_settings, _processor, _struct_span_processor, _content_sdk

    from pydantic_ai import Agent
    from pydantic_ai.models.instrumented import (
        InstrumentationSettings,
        InstrumentedModel,
    )

    if _wrapped or _processor is not None:
        return
    _content_sdk = sdk
    tracer_provider = sdk.ai_tracer_provider
    if tracer_provider is None:
        return

    # Provider models are imported by the app, often after init(): the first
    # model request (agent flow or a directly wrapped model) patches them.
    _pending_models[:] = list(_PROVIDER_MODELS)
    _wrap(InstrumentedModel, "request", _patching_provider_models)
    _wrap(InstrumentedModel, "request_stream", _patching_provider_models_stream)
    try:
        import pydantic_ai.capabilities.instrumentation as capability
        from pydantic_ai.capabilities.instrumentation import Instrumentation

        _wrap(Instrumentation, "wrap_run", lambda original: _outcome_preserving(original, None, owns_run=True))
        _wrap(
            Instrumentation,
            "wrap_model_request",
            lambda original: _outcome_preserving(_patching_provider_models(original), "request_context"),
        )
        _wrap(Instrumentation, "wrap_tool_execute", lambda original: _outcome_preserving(original, "args"))
        _wrap(Instrumentation, "wrap_output_process", lambda original: _outcome_preserving(original, "output"))
        _wrap(Instrumentation, "on_tool_validate_error", _validate_error_preserving)
        _wrap(Instrumentation, "_run_span_end_attributes", _contained_run_end_attributes)
        _wrap(Instrumentation, "_run_tool_span", _contained_tool_span)
        for name in _CONVERSIONS:
            _wrap(capability, name, _contained_conversion, instance=True)
    except ImportError:
        pass
    # After the before_model_request hooks, right before the provider call: a
    # hook may import a provider model (and route the request to it).
    agent_graph = sys.modules.get("pydantic_ai._agent_graph")
    if agent_graph is not None:
        _wrap(agent_graph, "capture_model_request_span_context", _patching_before_dispatch, instance=True)
    _patch_provider_models()
    for module_name in _ERROR_STATUS_MODULES:
        module = sys.modules.get(module_name)
        if module is not None:
            _wrap(module, "set_error_status", _contained_error_status, instance=True)
    try:
        import pydantic_ai._instrumentation as instrumentation

        _wrap(instrumentation, "provider_attributes", _platform_provider_attributes, instance=True)
    except ImportError:
        pass

    _processor = _SessionProcessor(guarded_only=tracer_provider is not sdk._tracer_provider)
    tracer_provider.add_span_processor(_processor)
    _struct_span_processor = getattr(tracer_provider, "_active_span_processor", None)

    if getattr(Agent, "_instrument_default", None) is False:
        settings = _settings(InstrumentationSettings, sdk)
        Agent.instrument_all(settings)
        _installed_settings = settings


def unpatch() -> None:
    """Undo patch(). Primarily for tests; the span processor stays registered
    but inert (an OTel provider cannot remove one)."""
    global _installed_settings, _processor, _struct_span_processor, _content_sdk

    _struct_span_processor = None
    _content_sdk = None
    with _lock:
        while _wrapped:
            owner, name, original = _wrapped.pop()
            setattr(owner, name, original)
        _pending_models.clear()
    if _processor is not None:
        _processor.enabled = False
        _processor = None
    if _installed_settings is not None:
        try:
            from pydantic_ai import Agent

            if getattr(Agent, "_instrument_default", None) is _installed_settings:
                Agent.instrument_all(False)
        except ImportError:
            pass
        _installed_settings = None


def _wrap(owner: Any, name: str, wrap: Any, *, instance: bool = False) -> None:
    original = getattr(owner, name, None) if instance else owner.__dict__.get(name)
    if original is None or getattr(original, "__struct_wrapped__", False):
        return
    setattr(owner, name, wrap(original))
    _wrapped.append((owner, name, original))


def _mark(wrapper: Any, original: Any) -> Any:
    wrapper.__struct_wrapped__ = True
    wrapper.__struct_original__ = original
    return wrapper


# ---------------------------------------------------------------------------
# Settings Struct creates: a guarded tracer, contained conversions
# ---------------------------------------------------------------------------


def _settings(settings_cls: Any, sdk: StructSDK) -> Any:
    from opentelemetry.metrics import NoOpMeterProvider

    kwargs: dict[str, Any] = {
        "tracer_provider": _GuardedTracerProvider(sdk.ai_tracer_provider),
        "meter_provider": NoOpMeterProvider(),
        # pydantic-ai writes messages, tool arguments and results as span
        # attributes; in event modes Struct's guarded spans move the chat
        # span's message content into the call's operation.details event, so any content mode turns capture on.
        "include_content": sdk.capture_content,
        "include_binary_content": False,
        "include_model_request_parameters": False,
        "version": _MESSAGE_FORMAT_VERSION,
    }
    cls = _contained_settings_class(settings_cls)
    try:
        return cls(**kwargs)
    except ValueError:  # an older pydantic-ai without format version 6
        kwargs.pop("version")
        return cls(**kwargs)


def _contained_settings_class(base: Any) -> Any:
    namespace: dict[str, Any] = {
        "__doc__": "pydantic-ai settings whose telemetry conversions never fail the call.",
        "__struct_settings__": True,
    }
    for name, fallback in _SETTINGS_FALLBACKS:
        original = getattr(base, name, None)
        if callable(original):
            namespace[name] = _contained_method(original, name, fallback)
    return type("StructInstrumentationSettings", (base,), namespace)


def _contained_method(original: Any, name: str, fallback: Any) -> Any:
    @functools.wraps(original)
    def method(*args: Any, **kwargs: Any) -> Any:
        result = [fallback.copy() if isinstance(fallback, (list, dict)) else fallback]

        def call() -> None:
            result[0] = original(*args, **kwargs)

        _contain(call, f"pydantic_ai.{name}")
        return result[0]

    return method


def _contained_run_end_attributes(original: Any) -> Any:
    """The run span's closing attributes serialize the run's ``metadata`` with no
    guarded settings method on the way; a value whose ``repr`` raises would fail a
    run that succeeded. Contained only for runs on Struct's settings: drop the
    metadata, then everything, before letting telemetry reach the host.

    The method is private and its arguments change between releases (2.77.0 added
    ``new_messages``), so they are passed on as they come and ``metadata`` is found
    by name. An app's own settings get the original call and nothing else."""

    @functools.wraps(original)
    def run_span_end_attributes(self: Any, *args: Any, **kwargs: Any) -> Any:
        if not _is_struct_settings(self):
            return original(self, *args, **kwargs)
        attributes: list[Any] = []

        def without_metadata() -> None:
            call = inspect.signature(original).bind(self, *args, **kwargs)
            if call.arguments.get("metadata") is not None:
                call.arguments["metadata"] = None
                attributes.append(original(*call.args, **call.kwargs))

        _contain(lambda: attributes.append(original(self, *args, **kwargs)), "pydantic_ai.run_end")
        if not attributes:
            _contain(without_metadata, "pydantic_ai.run_end")
        return attributes[0] if attributes else {}

    return _mark(run_span_end_attributes, original)


def _is_struct_settings(instrumentation: Any) -> bool:
    return bool(getattr(type(getattr(instrumentation, "settings", None)), "__struct_settings__", False))


def _unserializable(value: Any) -> str:
    try:
        return f"<unserializable {type(value).__name__}>"
    except BaseException:  # noqa: BLE001
        return "<unserializable>"


_INTERRUPTS = (asyncio.CancelledError, KeyboardInterrupt)


def _outcome_preserving(original: Any, handler_arg: Optional[str], *, owns_run: bool = False) -> Any:
    """An ``Instrumentation`` hook on Struct's settings that cannot change the call's
    outcome. The hook runs the customer's work through ``handler``; the
    handler's own result or exception is the outcome, whatever the hook's telemetry
    does around it:

    - the hook raises something other than the handler's exception: the handler's
      result is returned, or its exception raised;
    - the hook fails before calling the handler: the handler runs once, untraced;
    - cancellation and KeyboardInterrupt always propagate.

    ``owns_run`` (``wrap_run``) also marks the run as Struct's, so the capability's
    value conversions are contained for it (``_CONVERSIONS``)."""

    async def preserving(self: Any, args: Any, handler: Any, kwargs: Any) -> Any:
        outcome: list[tuple[bool, Any]] = []

        async def tracked(*handler_args: Any, **handler_kwargs: Any) -> Any:
            try:
                value = await handler(*handler_args, **handler_kwargs)
            except BaseException as error:
                outcome[:] = [(False, error)]
                raise
            outcome[:] = [(True, value)]
            return value

        try:
            try:
                return await original(self, *args, handler=tracked, **kwargs)
            except BaseException as error:
                if isinstance(error, _INTERRUPTS) or (outcome and not outcome[0][0] and outcome[0][1] is error):
                    raise
                _contain(functools.partial(_raise, error), f"pydantic_ai.{original.__name__}")
            # Outside the handler of the telemetry fault, so re-raising the customer's
            # exception keeps its own __cause__ and __context__.
            if outcome:
                if outcome[0][0]:
                    return outcome[0][1]
                raise outcome[0][1]
            # The hook failed before the customer's work ran: run it once, untraced.
            return await (handler() if handler_arg is None else handler(kwargs[handler_arg]))
        finally:
            # A retry's traceback can reach this closure. Native validation errors
            # can hide part of that cycle from GC; release our temporary reference,
            # without keeping an exception alias in this frame or changing its chain.
            outcome.clear()

    @functools.wraps(original)
    async def hook(self: Any, *args: Any, handler: Any, **kwargs: Any) -> Any:
        struct_owned = _is_struct_settings(self)
        token = _struct_run.set(struct_owned) if owns_run else None
        try:
            if not struct_owned:
                return await original(self, *args, handler=handler, **kwargs)
            return await preserving(self, args, handler, kwargs)
        finally:
            if token is not None:
                _contain(functools.partial(_struct_run.reset, token), "pydantic_ai.run_owner")

    return _mark(hook, original)


def _validate_error_preserving(original: Any) -> Any:
    """``on_tool_validate_error`` records the failure, then raises it: on Struct's
    settings that raise is always the validation error itself."""

    @functools.wraps(original)
    async def on_tool_validate_error(self: Any, *args: Any, error: BaseException, **kwargs: Any) -> Any:
        if not _is_struct_settings(self):
            return await original(self, *args, error=error, **kwargs)
        try:
            return await original(self, *args, error=error, **kwargs)
        except BaseException as raised:
            if raised is error or isinstance(raised, _INTERRUPTS):
                raise
            _contain(functools.partial(_raise, raised), "pydantic_ai.on_tool_validate_error")
        raise error  # outside the fault's handler: the error's own chain is kept

    return _mark(on_tool_validate_error, original)


def _raise(error: BaseException) -> None:
    """Re-raised inside ``_contain`` so a contained telemetry fault is logged like any other."""
    raise error


def _contained_conversion(original: Any) -> Any:
    """A capability value conversion (``_CONVERSIONS``) as the capability binds it: on
    a Struct run, a value it cannot convert (a ``__str__``, ``__repr__`` or ``items()``
    that raises, even SystemExit) becomes a placeholder instead of failing the run. The
    placeholder never carries the value, so nothing a redaction would drop leaks."""
    name = getattr(original, "__name__", "conversion")
    as_json = name in ("safe_to_json", "to_json")

    @functools.wraps(original)
    def conversion(*args: Any, **kwargs: Any) -> Any:
        if not _struct_run.get():
            return original(*args, **kwargs)
        result: list[Any] = []
        _contain(lambda: result.append(original(*args, **kwargs)), f"pydantic_ai.{name}")
        if result:
            return result[0]
        placeholder = _unserializable(args[0] if args else None)
        return json.dumps(placeholder).encode() if as_json else placeholder

    return _mark(conversion, original)


def _contained_tool_span(original: Any) -> Any:
    """A tool's or output function's result is serialized for its span after the
    call succeeded; on Struct's settings that serialization cannot fail it."""

    @functools.wraps(original)
    async def run_tool_span(self: Any, *args: Any, serialize_result: Any = None, **kwargs: Any) -> Any:
        if serialize_result is not None and _is_struct_settings(self):
            serialize_result = _contained_result_serializer(serialize_result)
        return await original(self, *args, serialize_result=serialize_result, **kwargs)

    return _mark(run_tool_span, original)


def _contained_result_serializer(serialize: Any) -> Any:
    def serialize_result(value: Any) -> str:
        result: list[str] = []
        _contain(lambda: result.append(serialize(value)), "pydantic_ai.serialize_result")
        return result[0] if result else _unserializable(value)

    return serialize_result


def _contained_error_status(original: Any) -> Any:
    # pydantic-ai describes the ERROR status with ``f"{type}: {error}"`` when
    # content is on; an exception whose ``__str__`` raises would replace the
    # host's exception. Fall back to a bare ERROR status.
    @functools.wraps(original)
    def set_error_status(span: Any, error: BaseException, *args: Any, **kwargs: Any) -> None:
        if isinstance(span, _GuardedSpan):
            # The span-level classification OTel requires on a failed operation, with
            # no content in it (the exception's type name, as Struct's own patches set).
            _contain(lambda: span.set_attribute("error.type", type(error).__name__), "pydantic_ai.error_type")
        try:
            original(span, error, *args, **kwargs)
        except BaseException:  # noqa: BLE001 — containment is the contract on the host path
            _contain(lambda: span.set_status(Status(StatusCode.ERROR)), "pydantic_ai.set_error_status")

    return _mark(set_error_status, original)


class _GuardedTracerProvider(TracerProvider):
    """The provider Struct's GenAI spans use, handing out guarded tracers."""

    def __init__(self, provider: Any) -> None:
        self._provider = provider

    def get_tracer(self, *args: Any, **kwargs: Any) -> Tracer:
        return _GuardedTracer(self._provider.get_tracer(*args, **kwargs))


class _GuardedTracer(Tracer):
    """pydantic-ai's tracer: spans whose operations never raise, made current
    with a task-safe detach."""

    def __init__(self, tracer: Tracer) -> None:
        self._tracer = tracer

    def start_span(  # type: ignore[override]
        self,
        name: str,
        context: Any = None,
        kind: SpanKind = SpanKind.INTERNAL,
        attributes: Any = None,
        links: Any = None,
        start_time: Optional[int] = None,
        record_exception: bool = True,
        set_status_on_exception: bool = True,
    ) -> Span:
        started: list[Span] = []

        def start() -> None:
            attrs = dict(attributes) if attributes else None
            chat = bool(attrs) and attrs.get("gen_ai.operation.name") == "chat"
            kept, diverted = _routed(attrs, chat=chat)
            guarded = _starting_guarded_span.set(True)
            try:
                started.append(
                    self._tracer.start_span(
                        name,
                        context,
                        kind,
                        kept,
                        links,
                        start_time,
                        record_exception,
                        set_status_on_exception,
                    )
                )
            finally:
                _starting_guarded_span.reset(guarded)
            _buffer(started[0], diverted)

        _contain(start, "pydantic_ai.start_span")
        # A failed start leaves pydantic-ai a non-recording span.
        return _GuardedSpan(started[0] if started else otel_trace.INVALID_SPAN)

    @contextlib.contextmanager
    def start_as_current_span(  # type: ignore[override]
        self,
        name: str,
        context: Any = None,
        kind: SpanKind = SpanKind.INTERNAL,
        attributes: Any = None,
        links: Any = None,
        start_time: Optional[int] = None,
        record_exception: bool = True,
        set_status_on_exception: bool = True,
        end_on_exit: bool = True,
    ) -> Generator[Span, None, None]:
        from struct_sdk.core import _attach_current_span, _detach_current_span

        span = self.start_span(name, context, kind, attributes, links, start_time, record_exception, set_status_on_exception)
        attached: list[Any] = []
        _contain(lambda: attached.append(_attach_current_span(span)), "pydantic_ai.attach")
        try:
            yield span
        except BaseException as error:
            if record_exception:
                span.record_exception(error)
            if set_status_on_exception:
                span.set_status(Status(StatusCode.ERROR, description=_describe(error)))
            raise
        finally:
            if attached:
                _contain(lambda: _detach_current_span(*attached[0]), "pydantic_ai.detach")
            if end_on_exit:
                span.end()


class _GuardedSpan(Span):
    """A pydantic-ai span: every operation contained, content capped."""

    def __init__(self, span: Span) -> None:
        self._span = span

    def __getattr__(self, name: str) -> Any:  # name, attributes, instrumentation_scope, …
        return getattr(self._span, name)

    def get_span_context(self) -> Any:
        return self._span.get_span_context()

    def is_recording(self) -> bool:
        recording = [False]

        def check() -> None:
            recording[0] = bool(self._span.is_recording())

        _contain(check, "pydantic_ai.is_recording")
        return recording[0]

    def set_attributes(self, attributes: Any) -> None:
        def write() -> None:
            kept, diverted = _routed(attributes, chat=_is_chat(self._span))
            if kept:
                self._span.set_attributes(kept)
            _buffer(self._span, diverted)

        _contain(write, "pydantic_ai.set_attributes")

    def set_attribute(self, key: str, value: Any) -> None:
        self.set_attributes({key: value})

    def add_event(self, name: str, attributes: Any = None, timestamp: Optional[int] = None) -> None:
        if name == "exception":
            # With content off pydantic-ai records an exception as this event (type only),
            # not through record_exception.
            _contain(lambda: self._classify_type((attributes or {}).get("exception.type")), "pydantic_ai.error_type")
        _contain(lambda: self._span.add_event(name, attributes, timestamp), "pydantic_ai.add_event")

    def add_link(self, context: Any, attributes: Any = None) -> None:
        _contain(lambda: self._span.add_link(context, attributes), "pydantic_ai.add_link")

    def update_name(self, name: str) -> None:
        _contain(lambda: self._span.update_name(name), "pydantic_ai.update_name")

    def set_status(self, status: Any, description: Optional[str] = None) -> None:
        def write() -> None:
            # Error text can quote prompts: span text only in span-content modes.
            if _text_off_spans() and isinstance(status, Status):
                self._span.set_status(Status(status.status_code))
            else:
                self._span.set_status(status, None if _text_off_spans() else description)

        _contain(write, "pydantic_ai.set_status")

    def record_exception(
        self, exception: BaseException, attributes: Any = None, timestamp: Optional[int] = None, escaped: bool = False
    ) -> None:
        # pydantic-ai records the exception on every span it then marks ERROR (agent,
        # chat, execute_tool, output and validation spans); some set ERROR directly,
        # never through set_error_status, so the span's error.type is set here.
        _contain(lambda: self._classify(exception), "pydantic_ai.error_type")

        def type_only() -> None:
            error_type = type(exception)
            self._span.add_event(
                "exception",
                {"exception.type": f"{error_type.__module__}.{error_type.__qualname__}", "exception.escaped": str(escaped)},
                timestamp,
            )

        def record() -> None:
            # pydantic-ai's content capture (on in every content mode) also
            # writes exception messages and stack traces; outside span-content modes
            # only the type reaches the span, as it did before.
            if _text_off_spans():
                type_only()
                return
            try:
                self._span.record_exception(exception, attributes, timestamp, escaped)
            except Exception:  # noqa: BLE001 — e.g. an exception whose __str__ raises
                type_only()

        _contain(record, "pydantic_ai.record_exception")

    def end(self, end_time: Optional[int] = None) -> None:
        _contain(lambda: self._span.end(end_time), "pydantic_ai.end")

    def _classify(self, exception: BaseException) -> None:
        self._classify_type(type(exception).__name__)

    def _classify_type(self, type_name: Any) -> None:
        """``error.type`` as Struct's patches set it: the exception's class name."""
        attributes = getattr(self._span, "attributes", None) or {}
        if isinstance(type_name, str) and type_name and "error.type" not in attributes:
            self._span.set_attribute("error.type", type_name.rsplit(".", 1)[-1])


# Content pydantic-ai records only on spans: the run's whole history and result.
_SPAN_ONLY_CONTENT = frozenset({"pydantic_ai.all_messages", "final_result"})


def _text_off_spans() -> bool:
    """Struct turned pydantic-ai's content capture on for an event mode,
    but span text is not allowed: messages, exception text and error descriptions
    stay off spans."""
    sdk = _content_sdk
    return sdk is not None and sdk.capture_content and not sdk.emit_span_content


def _is_chat(span: Any) -> bool:
    return (getattr(span, "attributes", None) or {}).get("gen_ai.operation.name") == "chat"


def _split_content(attributes: Any, *, chat: bool) -> tuple[Any, dict[str, Any]]:
    """``attributes`` split into what the span keeps and what goes to the chat call's
    ``operation.details`` event, by the content mode. With its capture
    off pydantic-ai still writes each message's role and part types, the tool
    definitions (opt-in in the GenAI conventions, about 100 KB per call with a large
    tool list) and the run's history: in ``none`` those go nowhere, as in Struct's
    other integrations."""
    sdk = _content_sdk
    if not attributes or sdk is None:
        return attributes, {}
    kept: dict[str, Any] = {}
    diverted: dict[str, Any] = {}
    for key, value in dict(attributes).items():
        if key in CONTENT_KEYS:
            if sdk.emit_span_content:
                kept[key] = value
            if sdk.emit_events and chat:
                diverted[key] = value
        elif key in _SPAN_ONLY_CONTENT:
            if sdk.emit_span_content:
                kept[key] = value
        else:
            kept[key] = value
    return kept, diverted


def _buffer(span: Any, diverted: dict[str, Any]) -> None:
    for key, value in diverted.items():
        buffer_content(span, key, value)


def _describe(error: BaseException) -> Optional[str]:
    try:
        return f"{type(error).__name__}: {error}"
    except BaseException:  # noqa: BLE001 — an exception's __str__ may raise anything
        try:
            return type(error).__name__
        except BaseException:  # noqa: BLE001
            return None


def _capped(value: Any) -> Any:
    """Struct's content limits for an attribute pydantic-ai writes: a message
    array keeps 16 KiB per text field and 128 KiB in all; anything else is cut
    at 128 KiB."""
    if not isinstance(value, str) or len(value) <= _MAX_FIELD_SIZE:
        return value
    try:
        parsed = json.loads(value)
    except ValueError:
        parsed = None
    if isinstance(parsed, list):
        return truncate_and_serialize(parsed)
    return value[:_MAX_CONTENT_SIZE] if len(value) > _MAX_CONTENT_SIZE else value


def _capped_attributes(attributes: Any) -> Any:
    if not attributes:
        return attributes
    return {key: _capped(value) for key, value in dict(attributes).items()}


def _routed(attributes: Any, *, chat: bool) -> tuple[Any, dict[str, Any]]:
    """``_split_content``, then Struct's limits, once per value even when it goes to both
    the span and the event: content the mode drops is never parsed or cut on the host's
    call path."""
    kept, diverted = _split_content(attributes, chat=chat)
    if not kept and not diverted:
        return kept, diverted
    kept = dict(kept or {})
    capped = _capped_attributes({**kept, **diverted})
    return {key: capped[key] for key in kept}, {key: capped[key] for key in diverted}


# ---------------------------------------------------------------------------
# Owner per span: suppress the provider patch for pydantic-ai's provider call
# ---------------------------------------------------------------------------


def _patch_provider_models() -> None:
    if not _pending_models:
        return
    with _lock:
        for entry in list(_pending_models):
            module_name, class_names = entry
            module = sys.modules.get(module_name)
            if module is None:
                continue
            for class_name in class_names:
                cls = getattr(module, class_name, None)
                if isinstance(cls, type):
                    _wrap(cls, "request", _provider_request)
                    _wrap(cls, "request_stream", _provider_stream)
            _pending_models.remove(entry)


def _patching_provider_models(original: Any) -> Any:
    @functools.wraps(original)
    async def wrapper(*args: Any, **kwargs: Any) -> Any:
        _contain(_patch_provider_models, "pydantic_ai.patch_provider_models")
        return await original(*args, **kwargs)

    return _mark(wrapper, original)


def _patching_before_dispatch(original: Any) -> Any:
    @functools.wraps(original)
    def capture_model_request_span_context(*args: Any, **kwargs: Any) -> Any:
        _contain(_patch_provider_models, "pydantic_ai.patch_provider_models")
        if not _struct_run.get():
            return original(*args, **kwargs)
        # Telemetry-only (the request's span attributes), run inside the customer's model
        # call: on a Struct run its failure leaves the request unrecorded, not failed.
        _contain(lambda: original(*args, **kwargs), "pydantic_ai.capture_request")
        return None

    return _mark(capture_model_request_span_context, original)


def _patching_provider_models_stream(original: Any) -> Any:
    @functools.wraps(original)
    def wrapper(*args: Any, **kwargs: Any) -> Any:
        _contain(_patch_provider_models, "pydantic_ai.patch_provider_models")
        return original(*args, **kwargs)

    return _mark(wrapper, original)


def _pydantic_ai_chat_is_current() -> bool:
    span = otel_trace.get_current_span()
    if not span.is_recording():
        return False
    scope = getattr(span, "instrumentation_scope", None)
    if getattr(scope, "name", None) != _SCOPE:
        return False
    attributes = getattr(span, "attributes", None) or {}
    return attributes.get("gen_ai.operation.name") == "chat" and _reaches_struct(span)


def _reaches_struct(span: Any) -> bool:
    """The span is exported to Struct: made through Struct's settings, or on a host
    provider Struct's full-app mode attached to. A pydantic-ai span only the host's
    own pipeline exports must not silence the provider span Struct would send."""
    if isinstance(span, _GuardedSpan):
        return True
    pipeline = getattr(span, "_span_processor", None)
    if pipeline is not None and pipeline is _struct_span_processor:
        return True  # the app's own settings on Struct's provider
    from struct_sdk._auto import _HostAttachedSpanProcessor

    processors = getattr(pipeline, "_span_processors", ())
    return any(isinstance(processor, _HostAttachedSpanProcessor) and processor.exports for processor in processors)


def _suppress() -> Any:
    from struct_sdk import core

    pair: list[Any] = []

    def suppress() -> None:
        if _pydantic_ai_chat_is_current():
            # The chat span stamps the agent's provider when it ends, from the call
            # that answered (a router's first, failed endpoint must not win).
            pair.append(core.suppress_genai_token(owns_provider_stamp=_stamps_agent_provider()))

    _contain(suppress, "pydantic_ai.suppress")
    return pair[0] if pair else None


def _stamps_agent_provider() -> bool:
    """Struct's session processor sees the current chat span end (Struct's provider)."""
    span = otel_trace.get_current_span()
    return isinstance(span, _GuardedSpan) or getattr(span, "_span_processor", None) is _struct_span_processor


def _release(pair: Any) -> None:
    if pair is not None:
        from struct_sdk.core import reset_genai

        _contain(lambda: reset_genai(pair), "pydantic_ai.release_suppression")


def _provider_request(original: Any) -> Any:
    @functools.wraps(original)
    async def request(*args: Any, **kwargs: Any) -> Any:
        pair = _suppress()
        try:
            return await original(*args, **kwargs)
        finally:
            _release(pair)

    return _mark(request, original)


def _provider_stream(original: Any) -> Any:
    @functools.wraps(original)
    @contextlib.asynccontextmanager
    async def request_stream(*args: Any, **kwargs: Any) -> AsyncGenerator[Any, None]:
        async with contextlib.AsyncExitStack() as stack:
            # Only while the stream opens: that is the provider call. The
            # caller's iteration afterwards runs under pydantic-ai's chat span
            # too, and its own model calls there must keep their spans.
            pair = _suppress()
            try:
                stream = await stack.enter_async_context(original(*args, **kwargs))
            finally:
                _release(pair)
            yield stream

    return _mark(request_stream, original)


# ---------------------------------------------------------------------------
# Platform provider names
# ---------------------------------------------------------------------------


# pydantic-ai provider names that identify a platform by themselves, with no
# endpoint host to read: its Bedrock Converse models go through boto3.
_PLATFORM_SYSTEMS: dict[str, str] = {
    "bedrock": "aws.bedrock",
    "bedrock-mantle": "aws.bedrock",
}


def _composite(value: Any) -> bool:
    """True for a wrapper model's JOINED name (``fallback:a,b``, ``chain:a,b``).

    ``FallbackModel`` (and Struct's own chain wrapper) report every wrapped
    model's name joined with commas as one string, for the model AND for the
    provider. That is not a provider: pydantic-ai replaces it with the answering
    model's own attributes once a model answers, so a composite is only ever
    seen on a request that did not finish (cancelled, or every model failed).
    """
    return isinstance(value, str) and (value.startswith(("fallback:", "chain:")) or "," in value)


def _platform(system: Any, base_url: Any) -> Optional[str]:
    """The platform serving a pydantic-ai model: ``aws.bedrock`` for pydantic-ai's
    ``bedrock`` (Converse) models, and otherwise the platform its endpoint host
    identifies, by the same host rules as Struct's OpenAI and Anthropic patches
    (Azure, Bedrock, Vertex, Databricks, OpenAI-compatible vendors).

    The host decides, whatever name the framework gave the provider: pydantic-ai
    names its Azure provider ``azure`` and a custom provider whatever its
    ``name`` property returns, so a check on ``openai``/``anthropic`` alone let
    those through unmapped — and a value such as ``azure_openai`` conflicts with
    the registry's ``azure.ai.openai`` for the very same platform. ``None`` when
    not positively detected, which leaves the framework's own value in place."""
    if isinstance(system, str) and system in _PLATFORM_SYSTEMS:
        return _PLATFORM_SYSTEMS[system]
    host = urlparse(str(base_url or "")).hostname or ""
    if not host:
        return None
    from struct_sdk.anthropic import _HOST_RULES as _ANTHROPIC_RULES
    from struct_sdk.openai import _HOST_RULES as _OPENAI_RULES

    # One host set: the two rule sets name official endpoint shapes and agree
    # wherever they overlap (both map Bedrock's hosts to aws.bedrock), so the
    # host identifies the platform without knowing which client library called it.
    for matches_host, provider in (*_OPENAI_RULES, *_ANTHROPIC_RULES):
        if matches_host(host):
            return provider
    return None


def _platform_provider_attributes(original: Any) -> Any:
    """pydantic-ai names the provider by the model's provider (``openai`` for an
    Azure or Bedrock client too, and a wrapper model's joined name for a fallback
    route). Its span opening and its fallback refresh both build the provider
    attributes here, so the platform is set once for both. A composite name is
    dropped rather than reported: ``gen_ai.provider.name`` must be one real
    provider, and a joined ``fallback:a,b`` value adds a group of its
    own to every provider-grouped monitor. ``server.address`` is kept."""

    @functools.wraps(original)
    def provider_attributes(system: Any, base_url: Any = None) -> Any:
        attributes = original(system, base_url)
        named: list[Any] = []

        def name() -> None:
            if _composite(system):
                # The host would name the FIRST wrapped model's platform, which is
                # not where the request necessarily ran: omit rather than guess.
                named.append({
                    key: value for key, value in attributes.items()
                    if key not in ("gen_ai.provider.name", "gen_ai.system")
                })
                return
            platform = _platform(system, base_url)
            if platform is not None:
                named.append({**attributes, "gen_ai.provider.name": platform, "gen_ai.system": platform})

        _contain(name, "pydantic_ai.platform")
        return named[0] if named else attributes

    return _mark(provider_attributes, original)


# ---------------------------------------------------------------------------
# Sessions
# ---------------------------------------------------------------------------


class _SessionProcessor(SpanProcessor):
    """Stamps the enclosing ``struct.agent()`` session on pydantic-ai spans as
    they start (pydantic-ai has already set its own conversation id). On a host's
    provider (``guarded_only``), only on the spans Struct's settings started: the
    host's own pydantic-ai instrumentation keeps its conversation ids."""

    def __init__(self, *, guarded_only: bool = False) -> None:
        self.enabled = True
        self._guarded_only = guarded_only

    def on_start(self, span: Any, parent_context: Any = None) -> None:
        if self.enabled:
            _contain(lambda: self._stamp(span), "pydantic_ai.session")

    def _stamp(self, span: Any) -> None:
        scope = getattr(span, "instrumentation_scope", None)
        if getattr(scope, "name", None) != _SCOPE:
            return
        from struct_sdk.core import _current_agent_span, _current_session_id

        session_id = _current_session_id.get(None)
        if session_id and (_starting_guarded_span.get() or not self._guarded_only):
            span.set_attribute("gen_ai.conversation.id", session_id)
        # The struct.agent() span this call belongs to, held on the call's own span: a
        # stream may end it in another task or scope.
        setattr(span, _AGENT_SPAN_ATTR, _current_agent_span.get(None))

    def _on_ending(self, span: Any) -> None:
        if self.enabled and _ENDING_HOOK:
            _contain(lambda: self._stamp_agent_provider(span, getattr(span, _AGENT_SPAN_ATTR, None)),
                     "pydantic_ai.agent_provider")

    def on_end(self, span: Any) -> None:
        if self.enabled and not _ENDING_HOOK:  # opentelemetry-sdk before 1.40: the ambient agent
            from struct_sdk.core import _current_agent_span

            _contain(lambda: self._stamp_agent_provider(span, _current_agent_span.get(None)),
                     "pydantic_ai.agent_provider")

    @staticmethod
    def _stamp_agent_provider(span: Any, agent_span: Any) -> None:
        """For pydantic-ai calls, the enclosing ``struct.agent()`` span takes
        its provider from the first chat call that ends with a resolved one (not a
        ``fallback:…``/``chain:…`` composite, which ``provider_attributes`` already
        drops — this stays as the last guard for a value written elsewhere).
        pydantic-ai's own agent spans are left as they are."""
        if agent_span is None or getattr(getattr(span, "instrumentation_scope", None), "name", None) != _SCOPE:
            return
        attributes = span.attributes or {}
        provider = attributes.get("gen_ai.provider.name")
        if attributes.get("gen_ai.operation.name") != "chat" or not isinstance(provider, str):
            return
        if _composite(provider):
            return
        from struct_sdk._genai_content import stamp_provider_once

        stamp_provider_once(agent_span, provider)

    def shutdown(self) -> None:
        pass

    def force_flush(self, timeout_millis: int = 30000) -> bool:
        return True
