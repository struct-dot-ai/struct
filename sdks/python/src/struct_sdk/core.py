"""Core SDK — wraps OpenTelemetry with Struct-specific defaults.

Users call struct.init() once at startup. The SDK auto-instruments any
supported libraries that are installed (anthropic, claude_agent_sdk,
langchain_core, openai, openai-agents) and, by default, runs full-app mode (see
``struct_sdk._auto``). The AI spans use the host's SDK tracer provider when it
has one. ``auto_instrument=False`` keeps only
the AI-library instrumentation on isolated providers.

OTel GenAI Semantic Conventions v1.37+ compliant.
"""

import asyncio
import atexit
import contextlib
import contextvars
import dataclasses
import fnmatch
import functools
import inspect
import json
import logging
import os
import platform
import socket
import sys
import threading
import time
import warnings
import weakref
import uuid
from collections.abc import Generator
from contextvars import Token
from enum import Enum
from importlib.metadata import version as _pkg_version
from typing import (
    TYPE_CHECKING,
    Any,
    Callable,
    Mapping,
    Optional,
    Sequence,
    TypeGuard,
    Union,
)

from opentelemetry import context as _otel_context
from opentelemetry import trace
from opentelemetry.context import create_key
from opentelemetry.context.context import Context as _OtelContext
from opentelemetry.exporter.otlp.proto.http import _OTLP_HTTP_HEADERS, Compression

from opentelemetry.exporter.otlp.proto.http.metric_exporter import OTLPMetricExporter
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.sdk.metrics import (
    Counter,
    Histogram,
    MeterProvider,
    ObservableCounter,
    ObservableGauge,
    ObservableUpDownCounter,
    UpDownCounter,
)
from opentelemetry.sdk.metrics.export import (
    AggregationTemporality,
    MetricExportResult,
    PeriodicExportingMetricReader,
)
from opentelemetry.sdk.resources import OTELResourceDetector, Resource
from opentelemetry.sdk.trace import (
    ReadableSpan,
    SpanProcessor,
    SynchronousMultiSpanProcessor,
    TracerProvider,
)
from opentelemetry.sdk.trace.export import BatchSpanProcessor, SpanExportResult
from opentelemetry.trace import StatusCode
from opentelemetry.util.types import AttributeValue
import requests
from requests.adapters import HTTPAdapter

from struct_sdk._fork_safe_http import fork_safe_session
from struct_sdk._otel_logs import (
    BatchLogRecordProcessor,
    LoggerProvider,
    LogRecord,
    LogRecordExportResult,
    OTLPLogExporter,
)
from struct_sdk._otel_logs import (
    RequestPayloadTooLargeError as _RequestPayloadTooLargeError,
)
from struct_sdk._otel_logs import encode_logs as _encode_logs
from struct_sdk._otel_logs import encode_spans as _encode_spans
from struct_sdk._otel_logs import is_request_too_large as _is_request_too_large

if TYPE_CHECKING:
    from struct_sdk._auto import FullAppState

logger = logging.getLogger("struct_sdk")
# A library must not configure logging on the host's behalf. Attach a NullHandler
# to the top-level ``struct_sdk`` logger so that, absent host configuration, the
# SDK's own records are dropped instead of triggering the "No handlers could be
# found" fallback. Child loggers (struct_sdk.anthropic, .langchain, ...) propagate
# here, so one handler covers them all. (Python logging library guidance.)
logger.addHandler(logging.NullHandler())


class _OwnLogger(logging.Logger):
    """One of Struct's own loggers. An error in the host's log handlers and filters ends at its
    ``handle``, also in a ``handle`` the host gives it, whenever that is."""

    @property
    def handle(self) -> Any:  # type: ignore[override]
        host_handle = vars(self).get("handle") or super().handle

        def handle(record: logging.LogRecord) -> None:
            with contextlib.suppress(Exception):  # A report would go to the same handlers.
                host_handle(record)

        return handle

    @handle.setter
    def handle(self, handle: Callable[[logging.LogRecord], None]) -> None:
        vars(self)["handle"] = handle

    @handle.deleter
    def handle(self) -> None:
        vars(self).pop("handle", None)


def _contain_host_handlers(source: logging.Logger) -> None:
    """Keep an error in the host's log handlers and filters from changing what Struct does.

    They run inside the call that logs, so one that raises would end the work around the message:
    a step of ``init()``, a request being sent, the metric reader's thread. Struct's own loggers
    always contain it. OpenTelemetry's and urllib3's are the host's too, so they do only while
    Struct exports, collects or polls. Every filter and handler still gets the record as usual,
    through the host's own ``handle`` if it gave the logger one.

    ``_filter_exporter_loggers`` finds the loggers. A module of Struct's that may log before that
    next runs calls this on its own."""
    if source.name.startswith("struct_sdk"):
        if not isinstance(source, _OwnLogger):
            source.__class__ = type(type(source).__name__, (_OwnLogger, type(source)), {})
        return
    if getattr(source.handle, "__struct_wrapped__", None) is source.handle:
        return
    host_handle = vars(source).get("handle")

    def handle(record: logging.LogRecord) -> None:
        try:
            if host_handle is None:
                type(source).handle(source, record)
            else:
                host_handle(record)
        except Exception:  # noqa: BLE001
            if _in_struct_export.get() is None:
                raise
            _suppressed("export.host_handler")

    # Names itself: functools.wraps copies the mark to a wrapper the host puts around this one.
    handle.__struct_wrapped__ = handle  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    source.handle = handle  # type: ignore[method-assign]


_contain_host_handlers(logger)

try:
    _SDK_VERSION = _pkg_version("struct-sdk")
except Exception:  # noqa: BLE001
    _SDK_VERSION = "0.0.0+local"

DEFAULT_ENDPOINT = "https://ingest.struct.ai"

# asyncio's check also accepts its ``_is_coroutine`` marker, which inspect's misses
# on every version (asgiref's sync_to_async sets it on 3.10/3.11). asyncio
# deprecates its check from 3.14.
if sys.version_info >= (3, 14):
    _is_coroutine_function = inspect.iscoroutinefunction
else:
    _is_coroutine_function = asyncio.iscoroutinefunction


class ContentCaptureMode(str, Enum):
    """Controls how LLM message content is captured in telemetry.

    Follows the OTel GenAI spec content capture modes.
    """
    NONE = "none"                # No message content captured (default)
    EVENT_ONLY = "event_only"    # Content in log events only
    SPAN_ONLY = "span_only"      # Content in span attributes only (legacy)
    SPAN_AND_EVENT = "span_and_event"  # Both log events and span attributes

# Context vars for propagating session context to child spans
_current_session_id: contextvars.ContextVar[Optional[str]] = contextvars.ContextVar("_current_session_id", default=None)
_current_conversation_id: contextvars.ContextVar[Optional[str]] = contextvars.ContextVar("_current_conversation_id", default=None)
_current_agent_span: contextvars.ContextVar[Optional[trace.Span]] = contextvars.ContextVar("_current_agent_span", default=None)
# Set by struct.agent() when it creates the top-level invoke_agent span. The
# LangChain handler checks this in on_chain_start: when a manual agent already
# owns the scope (parent_run_id is None), the handler suppresses its own
# invoke_agent span and instead parents its children to this span.
_manual_agent_active: contextvars.ContextVar[Optional[trace.Span]] = contextvars.ContextVar("_manual_agent_active", default=None)

AgentMetadataValue = Union[
    str, bool, int, float,
    list[str], list[bool], list[int], list[float],
    tuple[str, ...], tuple[bool, ...], tuple[int, ...], tuple[float, ...],
    None,
]
"""What ``struct.agent(metadata=...)`` accepts per key: a scalar, a list or
tuple of one scalar type, or None (inherits the enclosing value)."""

# The enclosing struct.agent() scopes' metadata, merged (inner wins). The
# _MetadataSpanProcessor stamps it on every span started on the provider the GenAI
# spans use, inside the scope. Never Baggage: it is propagated in-process
# only and exported as span attributes, never sent on outgoing request headers.
_current_metadata: contextvars.ContextVar[Optional["_MetadataFrame"]] = contextvars.ContextVar("_current_metadata", default=None)


class _MetadataFrame:
    """One struct.agent() scope's OWN metadata entries, linked to its nearest open
    enclosing scope. Teardown marks it closed, so a scope ended on another task
    (where the contextvar reset can't run) stops applying in every context that
    still points at it, including through open scopes nested inside it: lookups
    merge only the open frames, outer to inner."""

    __slots__ = ("metadata", "parent", "closed")

    def __init__(self, metadata: Mapping[str, AttributeValue], parent: Optional["_MetadataFrame"]) -> None:
        self.metadata = metadata
        self.parent = parent
        self.closed = False


def _open_frame(frame: Optional[_MetadataFrame]) -> Optional[_MetadataFrame]:
    while frame is not None and frame.closed:
        frame = frame.parent
    return frame


def _compacted(frame: Optional[_MetadataFrame]) -> Optional[_MetadataFrame]:
    """The nearest open frame, with every open ancestor relinked past closed ones
    (overlapping task handoffs close scopes out of order). Run on scope entry and
    on lookup, so the chain stays bounded even when no span processor runs (an
    unsampled trace)."""
    head = _open_frame(frame)
    node = head
    while node is not None:
        node.parent = _open_frame(node.parent)
        node = node.parent
    return head


def _active_metadata() -> Mapping[str, AttributeValue]:
    chain: list[Mapping[str, AttributeValue]] = []
    current = _current_metadata.get(None)
    frame = _compacted(current)
    if frame is not current:
        # Keep the compacted head, so closed scopes are released rather than
        # rescanned by every later span (open scopes keep their head identity).
        _current_metadata.set(frame)
    while frame is not None:
        chain.append(frame.metadata)
        frame = frame.parent
    merged: dict[str, AttributeValue] = {}
    for metadata in reversed(chain):  # outer first: inner entries win
        merged.update(metadata)
    return merged

# Pending tool_use ids keyed by tool name (FIFO per name).
# Populated by the Anthropic monkey-patch when a chat response arrives with
# tool_use blocks, consumed by @struct.tool() / struct.tool(...) when the
# decorated function/context manager starts its span.  Lets us auto-link
# execute_tool spans to the originating tool_use.id without forcing callers
# to pass tool_call_id= explicitly.  Customers who already pass it keep
# working unchanged (explicit override wins).
class _PendingToolCallQueue(dict[str, list[str]]):
    """FIFO state shared by copied contexts; mutate only via enqueue/consume.

    The lock belongs to the queue, not the context or provider. It covers only
    local bookkeeping, never provider I/O or telemetry export.
    Inherited queues are unavailable in a forked child: their lock may belong
    to a vanished thread, and their IDs belong to the parent's in-flight work.
    """

    def __init__(self) -> None:
        super().__init__()
        self._pid = os.getpid()
        self._lock = threading.Lock()
        self.overflowed = False

    def enqueue(self, pairs: list[tuple[str, str]], *, limit: Optional[int] = None) -> None:
        if os.getpid() != self._pid:
            return
        with self._lock:
            if self.overflowed:
                return
            if limit is not None and sum(map(len, self.values())) + len(pairs) > limit:
                # Once positions are ambiguous, every provider must leave this
                # shared scope disabled so a later tool cannot get a shifted ID.
                self.overflowed = True
                self.clear()
                return
            for name, call_id in pairs:
                self.setdefault(name, []).append(call_id)

    def consume(self, name: str, call_id: Optional[str] = None) -> Optional[str]:
        if os.getpid() != self._pid:
            return None
        with self._lock:
            ids = self.get(name)
            if not ids:
                return None
            if call_id is None:
                call_id = ids.pop(0)
            elif call_id in ids:
                ids.remove(call_id)
            else:
                return None
            # Remove the entry with its last ID. No producer can prune a stale
            # snapshot after another thread has repopulated the name.
            if not ids:
                del self[name]
            return call_id


_pending_tool_calls: contextvars.ContextVar[Optional[_PendingToolCallQueue]] = (
    contextvars.ContextVar("_pending_tool_calls", default=None)
)


def _ambient_pending_tool_calls() -> _PendingToolCallQueue:
    pending = _pending_tool_calls.get()
    if pending is None:
        pending = _PendingToolCallQueue()
        _pending_tool_calls.set(pending)
    return pending

# ---------------------------------------------------------------------------
# OTel GenAI suppression key
# ---------------------------------------------------------------------------
#
# When the LangChain callback handler owns a ``chat <model>`` span for an LLM
# call that also flows through a provider SDK (anthropic, etc.) that we
# instrument, the handler attaches this key to the OTel context for the
# duration of the call.  The provider-SDK wrapper checks ``is_genai_suppressed()``
# at entry and, when True, runs the original call to completion WITHOUT creating
# a duplicate span.  On exit the handler detaches the key via ``reset_genai()``.
#
# This replaces the fragile ``_current_langchain_chat_span`` enrich contextvar
# (which required the provider wrapper to set attributes on a span it didn't own,
# and whose contextvar token could raise ``ValueError: Token created in a different
# Context`` when detached from a different async context).
_GENAI_SUPPRESS_KEY = create_key("struct.suppress_genai")
# Set with the suppression key when the owning framework span stamps the agent's
# provider itself (pydantic-ai, from the call that answered): a stood-down provider
# patch then leaves the agent span's provider to it.
_PROVIDER_STAMP_OWNED_KEY = _otel_context.create_key("struct_provider_stamp_owned")


def is_genai_suppressed() -> bool:
    """Return True if a framework layer (e.g. LangChain handler) already owns
    the chat span for the current call — provider SDK patches should skip
    creating their own span."""
    return bool(_otel_context.get_value(_GENAI_SUPPRESS_KEY))


def suppress_genai_token(*, owns_provider_stamp: bool = False) -> "tuple[Token[_OtelContext], Optional[asyncio.Task[Any]]]":
    """Attach the suppression key to the current OTel context.

    Returns ``(token, enter_task)`` that MUST be passed to ``reset_genai()`` when
    the suppression window ends. The suppression window spans TWO LangChain
    callbacks (``on_chat_model_start`` -> ``on_llm_end``) that LangGraph can
    schedule on DIFFERENT asyncio tasks, so the enter-task travels with the token
    for a task-affinity-safe detach.
    """
    context = _otel_context.set_value(_GENAI_SUPPRESS_KEY, True)
    if owns_provider_stamp:
        context = _otel_context.set_value(_PROVIDER_STAMP_OWNED_KEY, True, context)
    token = _otel_context.attach(context)
    return token, _current_task_or_none()


def reset_genai(pair: "Optional[tuple[Token[_OtelContext], Optional[asyncio.Task[Any]]]]") -> None:
    """Detach the suppression key — ONLY on the asyncio task it was attached on.

    Detaching a token from a foreign task's ``contextvars.Context`` makes
    ``opentelemetry.context.detach`` raise AND log ``Failed to detach context`` at
    ERROR *internally, before our try/except runs*. Skipping the detach cross-task is correct:
    the foreign context is being torn down anyway. Sync code (no loop) always
    detaches — it can't hop tasks.
    """
    if pair is None:
        return
    token, enter_task = pair
    if token is None:
        return
    # KNOWN LIMITATION (deliberate — do NOT "fix" by forcing the detach below):
    # on a cross-task reset we skip the detach, so the task that ATTACHED the key
    # keeps ``struct.suppress_genai=True`` in its own context. contextvars are
    # task-isolated, so a foreign task literally cannot reset the entering task's
    # var — attempting it IS the cross-context detach that raises and re-spams
    # "Failed to detach context" (the 0.2.8 production breakage). A surviving
    # entering task that later makes a RAW (non-LangChain) provider call could be
    # silently suppressed. Accepted: cross-task reset only happens on abnormal
    # teardown (client disconnect) where that context is abandoned anyway, and the
    # real SSE shape attaches on an ephemeral pump task that dies. A clean restore
    # would require abandoning the context-key suppression model — tracked follow-up.
    if _current_task_or_none() is enter_task:
        try:
            _otel_context.detach(token)
        except Exception:  # noqa: BLE001 — never fail the host
            pass


def _current_task_or_none() -> Optional["asyncio.Task[Any]"]:
    try:
        return asyncio.current_task()
    except RuntimeError:  # no running event loop (sync code)
        return None


def _attach_current_span(
    span: trace.Span,
) -> tuple[Token[_OtelContext], Optional["asyncio.Task[Any]"]]:
    """Make ``span`` the current OTel span so children — customer-created raw spans
    AND nested SDK spans — nest under it (ambient-context honoring, good-citizen
    behavior). Returns ``(token, enter_task)`` for a later task-safe detach."""
    # Task queried BEFORE the attach: everything fallible happens first, so a
    # failure can never strand an attached token (an ended span left ambient
    # would reparent all subsequent host work).
    enter_task = _current_task_or_none()
    ctx = trace.set_span_in_context(span)
    token = _otel_context.attach(ctx)
    return token, enter_task


def _detach_current_span(
    token: Optional[Token[_OtelContext]], enter_task: Optional["asyncio.Task[Any]"]
) -> None:
    """Detach the OTel context token ONLY when we're on the SAME asyncio task it was
    attached on.

    A different task has a different ``contextvars.Context``, so
    ``opentelemetry.context.detach`` would raise AND log ``Failed to detach context``
    at ERROR *internally, before any guard of ours runs* — exactly the
    streaming/SSE bug (a generator's ``aclose()`` driven from a foreign task on
    client disconnect). Skipping the detach there is correct: the foreign context is
    being torn down anyway and our token belongs to the original context, which is no
    longer active here. Sync code (no running loop) always detaches — it can't hop
    tasks. This is what makes ``struct.agent()``/``struct.tool()`` teardown
    task-affinity-safe while still participating in the ambient OTel stack."""
    if token is None:
        return
    # KNOWN LIMITATION (deliberate — do NOT "fix" by forcing the detach or dropping
    # the ambient attach): a cross-task exit leaves the ENTERING task with this
    # (now-ended) span as its ambient current span. contextvars are task-isolated,
    # so a foreign task cannot reset the entering task's var without the
    # cross-context detach error ("Failed to detach context" — the 0.2.8 breakage).
    # If that task survives and creates more spans they parent under the ended span
    # (a slightly-wrong parent, not corruption). The two "fixes" both regress:
    # forcing the detach re-spams the ERROR; dropping the ambient attach orphans
    # customer-created raw OTel spans out of the agent's trace (loses nesting).
    # Cross-task exit only happens on abnormal teardown (disconnect) where the
    # entering context is abandoned. Tracked as an architectural follow-up.
    if _current_task_or_none() is enter_task:
        _otel_context.detach(token)


# Registry of patched integrations — prevents double-patching
_patched_integrations: set[str] = set()

# Each GenAI integration: its name, its Struct module, and the modules whose import
# by the app activates it. LiteLLM's patch() waits for that import itself, so init() calls it at once.
_GENAI_INTEGRATIONS: tuple[tuple[str, str, tuple[str, ...]], ...] = (
    ("ag2", "struct_sdk.ag2", ("autogen", "ag2")),
    ("anthropic", "struct_sdk.anthropic", ("anthropic",)),
    ("autogen_ext", "struct_sdk.autogen", ("autogen_ext",)),
    ("claude_agent_sdk", "struct_sdk.claude_agent", ("claude_agent_sdk",)),
    ("crewai", "struct_sdk.crewai", ("crewai",)),
    ("langchain_core", "struct_sdk.langchain", ("langchain_core",)),
    ("litellm", "struct_sdk.litellm", ()),
    ("llama_index", "struct_sdk.llamaindex", ("llama_index.core",)),
    ("openai", "struct_sdk.openai", ("openai",)),
    ("pydantic_ai", "struct_sdk.pydantic_ai", ("pydantic_ai",)),
    ("openai_agents", "struct_sdk.openai_agents", ("agents",)),
    ("mcp", "struct_sdk.mcp", ("mcp",)),
    ("google_genai", "struct_sdk.google_genai", ("google.genai",)),
)

# Integrations waiting for the app to import their library, each with the SDK
# that asked; a later init() replaces it. wrapt keeps one callback per module.
_pending_integrations: dict[str, "weakref.ref[StructSDK]"] = {}
_import_hooks: set[str] = set()
_pending_lock = threading.Lock()


def _importable(name: str) -> bool:
    """Whether ``name`` is installed; dotted lookups may import parent packages."""
    import importlib.util

    try:
        return importlib.util.find_spec(name) is not None
    except (ImportError, ValueError):
        return False


def _patch_on_import(module: Any) -> None:
    """wrapt's post-import callback: it runs inside the app's import, after the
    module has executed, so nothing may escape into that import."""

    def activate() -> None:
        for lib_name, module_path, modules in _GENAI_INTEGRATIONS:
            if module.__name__ not in modules:
                continue
            with _pending_lock:
                owner = _pending_integrations.pop(lib_name, None)
            sdk = owner() if owner is not None else None
            if sdk is not None and sdk._initialized and not sdk._activation_cancelled:
                sdk._patch_integration(lib_name, module_path)

    _contain_logged(activate, site="integrations.patch_on_import")

# Sites that have already logged a first-failure WARN; subsequent failures log at DEBUG.
_first_failure_logged: set[str] = set()
# PID of the process that has already emitted the one-time LLM content capture notice.
# Comparing against os.getpid() (and clearing in _sdk_after_fork) keeps the contract
# once-per-process even across os.fork().
_content_capture_warned_pid: Optional[int] = None


def _safe(fn: Callable[[], None], *, site: str) -> None:
    """Run fn(); swallow any exception so an SDK fault never reaches the host call.

    Self-faults are logged at DEBUG ONLY — a telemetry SDK must stay silent at
    WARN+; the whole point of fault isolation is invisibility, and a WARN with a
    traceback for an error we deliberately swallow is alarming noise. The first
    failure per site carries the traceback; repeats are terse to avoid DEBUG spam.
    """
    try:
        fn()
    except Exception:
        _suppressed(site)


def _suppressed(site: str) -> None:
    """``_safe``'s report, for a hot path that contains an exception inline:
    call it from the ``except Exception`` block."""
    if site in _first_failure_logged:
        logger.debug("Struct SDK suppressed exception at %s", site)
    else:
        _first_failure_logged.add(site)
        logger.debug("Struct SDK suppressed exception at %s", site, exc_info=True)


def _contain_logged(fn: Callable[[], None], *, site: str) -> None:
    """``_safe`` for hooks that run inside the host's own calls (a span
    processor's ``on_start``): contains BaseException and a failing log handler
    too, with the same first-failure-per-site traceback policy."""
    try:
        fn()
    except BaseException:  # noqa: BLE001 — the host's call must always proceed
        try:
            first = site not in _first_failure_logged
            _first_failure_logged.add(site)
            logger.debug("Struct SDK suppressed exception at %s", site, exc_info=True if first else None)
        except BaseException:  # noqa: BLE001
            pass


def _raise_host_interrupt() -> None:
    """Raise what the host's own code raised inside a native Observation proof during setup (a
    Ctrl-C, a shutdown, a signal handler's exception), once ``init()`` or ``start()`` has finished
    setting up: the host gets its own interrupt, as from any call, and the SDK stays set up.
    The native module saves the interrupt when loaded."""
    native = sys.modules.get("struct_sdk_native._native")
    if native is None:
        return
    try:
        interrupt = native.take_host_interrupt()
    except Exception:  # the SDK's own failure: nothing of it may reach the host
        return
    if isinstance(interrupt, BaseException):
        raise interrupt


def _drop_host_interrupt() -> None:
    """Let go of what a native proof kept for its caller on a thread of Struct's own (the
    controller), where no exception is the host's."""
    native = sys.modules.get("struct_sdk_native._native")
    if native is not None:
        native.take_host_interrupt()


def _error_text_on_spans(sdk: Any) -> bool:
    """Whether a failed span may carry the exception's text: its message, stack
    trace and status description. Error text can quote prompts, tool arguments or answers,
    so it goes where message content goes: on spans only in the span-content modes."""
    return bool(getattr(sdk, "emit_span_content", False))


def _exception_type(exc: BaseException) -> str:
    """``exception.type`` as OpenTelemetry's ``record_exception`` writes it."""
    module = type(exc).__module__
    qualname = type(exc).__qualname__
    return f"{module}.{qualname}" if module and module != "builtins" else qualname


def _exception_type_name(exc: BaseException) -> str:
    """The exception's class name, or ``_OTHER`` when reading it raises (a hostile metaclass):
    the host's own exception must still propagate."""
    try:
        name = type(exc).__name__
        return name if isinstance(name, str) and name else "_OTHER"
    except BaseException:  # noqa: BLE001 — containment is the contract on the host path
        return "_OTHER"


def _record_span_error(
    span: Any,
    exc: BaseException,
    sdk: Any,
    site: str,
    *,
    error_type: Optional[str] = None,
    description: Optional[str] = None,
) -> None:
    """Mark ``span`` failed by ``exc``: ``error.type`` and status ERROR always.
    In span-content modes the status description is ``str(exc)`` and ``record_exception``
    adds the message and stack trace; otherwise the description is the type name and the
    ``exception`` event carries only ``exception.type``. Each step is contained on its own,
    BaseException included: these run on the host's error path, where a hostile ``__str__``
    must not replace the host's exception. A given ``description`` replaces the status
    description: OpenTelemetry 1.46.0 keeps the first description an ERROR status gets."""
    type_name = _exception_type_name(exc)
    err_type = error_type or type_name
    _contain_logged(lambda: span.set_attribute("error.type", err_type), site=f"{site}.error_type")
    if _error_text_on_spans(sdk):
        text = [type_name]  # kept when ``str(exc)`` raises
        if description is None:
            _contain_logged(lambda: text.__setitem__(0, str(exc)), site=f"{site}.error_text")
        else:
            text[0] = description
        _contain_logged(lambda: span.set_status(StatusCode.ERROR, text[0]), site=f"{site}.error_status")
        _contain_logged(lambda: span.record_exception(exc), site=f"{site}.record_exception")
        return
    _contain_logged(
        lambda: span.set_status(StatusCode.ERROR, type_name if description is None else description),
        site=f"{site}.error_status",
    )
    _contain_logged(
        lambda: span.add_event("exception", {"exception.type": _exception_type(exc)}),
        site=f"{site}.record_exception",
    )


def _span_error_description(sdk: Any, text: str, fallback: str) -> str:
    """A status description from error text that isn't an exception (a provider's failure
    message, a framework's error string): ``text`` in span-content modes, else ``fallback``.
    Pass ``text`` through unchanged. Calling ``str()`` on a ``str`` subclass could
    raise an exception and interrupt the host."""
    return text if _error_text_on_spans(sdk) else fallback


# Passed explicitly: the OTLP exporters otherwise read the host's
# OTEL_EXPORTER_OTLP_* env, where an invalid value makes construction raise.
# It is one export's whole budget: the exporter gives each attempt what is left
# of it, and retries only while some is left.
_EXPORT_TIMEOUT_SECONDS = 10.0
# How long one attempt waits to connect and for each read: socket timeouts, not
# a deadline. The exporter retries an attempt that timed out, but
# gave the first one the whole budget, so a request to an ingest replica that
# never answered lost the batch. Three attempts fit in the budget; ingest
# normally answers in milliseconds.
_EXPORT_ATTEMPT_TIMEOUT_SECONDS = 3.0

# None outside Struct's exports, collections and polls. Inside one, whether OpenTelemetry's
# records about it move to DEBUG under struct_sdk (True) or stay in the host's logs (False).
_in_struct_export: contextvars.ContextVar[Optional[bool]] = contextvars.ContextVar(
    "struct_sdk_in_struct_export", default=None
)


class _StructExportDiagnostics(logging.Filter):
    """Struct's exporters log retries at WARNING and dropped batches at ERROR
    into the host's logs, and OpenTelemetry's metrics SDK logs an ERROR for a
    host callback that raises while Struct's reader collects. Those faults are
    already handled, so records from Struct's own export and collection activity
    move to DEBUG under struct_sdk; records from the host's own exporters and
    readers pass through."""

    def filter(self, record: logging.LogRecord) -> bool:
        if not _in_struct_export.get():
            return True
        source = "OpenTelemetry metrics" if record.name.startswith(_METRICS_SDK_LOGGERS) else "OTLP exporter"
        _safe(lambda: logger.debug("%s: %s", source, record.getMessage()), site="export.diagnostic")
        return False


_EXPORT_DIAGNOSTICS = _StructExportDiagnostics()
_exporter_loggers_lock = threading.Lock()
_exporter_loggers_seen = 0
_contained_loggers: list[logging.Logger] = []


def _reset_exporter_loggers_lock_after_fork() -> None:
    """A forked child gets a fresh lock: one an export or collection thread held
    at fork time would otherwise stay locked and hang the child's next export."""
    global _exporter_loggers_lock
    _exporter_loggers_lock = threading.Lock()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_reset_exporter_loggers_lock_after_fork)


# Where OpenTelemetry's batch processors report a full queue, by release.
_BATCH_PROCESSOR_LOGGERS = (
    "opentelemetry.sdk._shared_internal",
    "opentelemetry.sdk.trace.export",
    "opentelemetry.sdk._logs._internal.export",
    "opentelemetry.sdk.logs._internal.export",
)
# Where the metrics SDK reports a collection: a callback that raised, a reader
# shut down twice or never registered.
_METRICS_SDK_LOGGERS = "opentelemetry.sdk.metrics"


def _filter_exporter_loggers() -> None:
    # Filters on a parent logger skip records logged on its children, and the
    # module loggers differ across OpenTelemetry releases, so filter every
    # opentelemetry.exporter* and metrics SDK logger, rescanning only when new
    # loggers exist. urllib3's records stay the host's, so its loggers only
    # contain the host's handlers, as Struct's own do.
    global _contained_loggers, _exporter_loggers_seen
    loggers = logging.Logger.manager.loggerDict
    if len(loggers) == _exporter_loggers_seen:
        return
    with _exporter_loggers_lock:
        known = list(loggers.items())  # The app's threads may add more meanwhile.
        contained = []
        for name, candidate in known:
            if not isinstance(candidate, logging.Logger):
                continue
            moved = (
                name.startswith(("opentelemetry.exporter", _METRICS_SDK_LOGGERS)) or name in _BATCH_PROCESSOR_LOGGERS
            )
            if moved and _EXPORT_DIAGNOSTICS not in candidate.filters:
                candidate.addFilter(_EXPORT_DIAGNOSTICS)
            if moved or name.startswith(("urllib3", "struct_sdk")):
                _contain_host_handlers(candidate)
                if not isinstance(candidate, _OwnLogger):
                    contained.append(candidate)
        _contained_loggers = contained
        _exporter_loggers_seen = len(known)


@contextlib.contextmanager
def _struct_export_scope(*, host_records: bool = False) -> Any:
    _filter_exporter_loggers()
    for known in _contained_loggers:  # The host may have given one another ``handle`` since.
        _contain_host_handlers(known)
    token = _in_struct_export.set(not host_records)
    try:
        yield
    finally:
        _in_struct_export.reset(token)


# The process that ran a successful init(), and whether a fork hint was logged.
_init_pid: Optional[int] = None
_fork_hint_logged = False


def _hint_if_forked_after_init() -> None:
    """Pre-fork servers that run init() in the parent (gunicorn --preload)
    export from workers whose process metrics and instance id belong to the
    parent. One INFO hint per process; nothing is changed."""
    global _fork_hint_logged
    if _fork_hint_logged or _init_pid is None or os.getpid() == _init_pid:
        return
    _fork_hint_logged = True
    logger.info(
        "Struct SDK initialized in process %s but is exporting from process %s: in pre-fork "
        "servers call struct.init(defer_start=True) in the parent and struct.start() in each "
        "worker (for example gunicorn's post_fork hook), or struct.init() only in each worker.",
        _init_pid,
        os.getpid(),
    )


# OpenTelemetry's CA variables, which configure the host's own OTLP backend. Struct's export
# never uses them: its proxy and trust come from `_fork_safe_http.environment_settings`.
_OTLP_CERTIFICATE_VARIABLES = tuple(
    f"OTEL_EXPORTER_OTLP_{scope}CERTIFICATE" for scope in ("", "TRACES_", "LOGS_", "METRICS_")
)
# The process that logged the warning: a child forked after it warns again.
_otlp_certificate_warned_pid: Optional[int] = None


def _warn_if_otlp_certificate_ignored() -> None:
    """One WARNING per process when the host names a CA only in OpenTelemetry's certificate
    variables: a private CA there would not reach what Struct sends. It names the variables,
    never their paths."""
    global _otlp_certificate_warned_pid
    pid = os.getpid()
    if _otlp_certificate_warned_pid == pid or os.environ.get("REQUESTS_CA_BUNDLE") or os.environ.get("CURL_CA_BUNDLE"):
        return
    named = [name for name in _OTLP_CERTIFICATE_VARIABLES if os.environ.get(name)]
    if not named:
        return
    _otlp_certificate_warned_pid = pid
    logger.warning(
        "Struct: %s is set, but Struct doesn't use OpenTelemetry's certificate settings for what it "
        "sends to Struct. If a proxy or gateway on the way to Struct needs a private CA, add that CA "
        "to the bundle named by REQUESTS_CA_BUNDLE.",
        ", ".join(named),
    )


class _AttemptTimeoutAdapter(HTTPAdapter):
    """requests' own adapter, except that no request waits longer than one export attempt.

    The exporter passes each request the seconds left of the export's budget; a shorter
    remainder is kept as it is."""

    def send(
        self, request: Any, stream: bool = False, timeout: Any = None, verify: Any = True, cert: Any = None, proxies: Any = None
    ) -> Any:
        if timeout is None or timeout > _EXPORT_ATTEMPT_TIMEOUT_SECONDS:
            timeout = _EXPORT_ATTEMPT_TIMEOUT_SECONDS
        return super().send(request, stream=stream, timeout=timeout, verify=verify, cert=cert, proxies=proxies)


def _export_session() -> requests.Session:
    """The session one Struct exporter sends through: fork-safe, because the host may fork
    mid-export, and with each attempt capped at ``_EXPORT_ATTEMPT_TIMEOUT_SECONDS``."""
    session = fork_safe_session()
    for prefix in ("https://", "http://"):
        session.mount(prefix, _AttemptTimeoutAdapter())
    return session


class _InStructExportScope:
    def __init__(self, *args: Any, **kwargs: Any) -> None:
        # Struct's own session: otherwise the exporter may build one from the
        # host's OTLP credential-provider env and send its auth to Struct. The session also
        # resolves proxy and trust as the poller and Rust delivery do, never from the host's
        # OTLP CA and client certificate the exporter hands it.
        super().__init__(*args, session=_export_session(), **kwargs)  # type: ignore[call-arg]  # ty: ignore[unknown-argument]
        _safe(_warn_if_otlp_certificate_ignored, site="export.otlp_certificate_hint")
        # OpenTelemetry >= 1.45 merges the host's OTEL_EXPORTER_OTLP_*HEADERS
        # into the headers passed in, which would send another vendor's
        # credentials (or a Content-Encoding that doesn't match the body
        # Struct sends) to Struct's ingest. Rebuild them from the
        # protocol's fixed values plus Struct's own.
        sent = getattr(getattr(self, "_client", None), "_headers", None)
        if isinstance(sent, dict):
            sent.clear()
            sent.update({key.lower(): value for key, value in _OTLP_HTTP_HEADERS.items()})
            sent.update({key.lower(): value for key, value in (kwargs.get("headers") or {}).items()})
            # The rebuild drops the Content-Encoding the client added for its own compression, and
            # a compressed body without it can't be read. Struct's own setting decides it, never
            # the host's environment.
            encoding = getattr(getattr(self, "_compression", None), "value", None)
            if encoding and encoding != "none":
                sent["content-encoding"] = encoding

    # The signal's ExportResult.FAILURE, set by each exporter class.
    _FAILURE: Any = None

    def export(self, *args: Any, **kwargs: Any) -> Any:
        _safe(_hint_if_forked_after_init, site="export.fork_hint")
        with _struct_export_scope():
            try:
                return super().export(*args, **kwargs)  # type: ignore[misc]  # ty: ignore[missing-attribute]
            except Exception:
                # The batch processor would log this at ERROR outside the
                # scope, into the host's logs.
                logger.debug("OTLP exporter: export raised", exc_info=True)
                return self._FAILURE


_REDACTED = "[REDACTED]"
# Lowercased glob patterns from init(redact_attributes=...) or
# STRUCT_REDACT_ATTRIBUTES; applied to everything Struct's exporters send.
_redact_patterns: tuple[str, ...] = ()


def _container_apps_identity() -> dict[str, str]:
    """Azure Container Apps' identity, from the variables the platform sets in
    every replica; read for resource detection only. Empty elsewhere."""
    app = os.environ.get("CONTAINER_APP_NAME")
    if not app:
        return {}
    identity = {"cloud.provider": "azure", "cloud.platform": "azure.container_apps", "container_app": app}
    for env_var, key in (("CONTAINER_APP_REVISION", "container_app_revision"), ("CONTAINER_APP_REPLICA_NAME", "replica")):
        if os.environ.get(env_var):
            identity[key] = os.environ[env_var]
    return identity


# Keys Struct adds to the resource of what it exports when the resource lacks
# them: in attach mode the host's spans, logs and metrics carry the host's
# resource, which never changes; only Struct's copy gets these.
_export_identity: dict[str, Any] = {}


def _runtime_version() -> str:
    """``process.runtime.version`` as OpenTelemetry's ``ProcessResourceDetector`` writes it: the
    language version, with the release level and serial only for a prerelease."""
    info = sys.version_info
    return ".".join(map(str, info[:3] if info.releaselevel == "final" and not info.serial else info))


# OpenTelemetry's well-known host.arch values for platform.machine() names (semantic conventions,
# resource/host), so Python and TypeScript count one architecture under one name. Others pass through.
_HOST_ARCH = {
    "x86_64": "amd64", "amd64": "amd64",
    "aarch64": "arm64", "arm64": "arm64",
    "i386": "x86", "i686": "x86", "x86": "x86",
    "arm": "arm32", "armv6l": "arm32", "armv7l": "arm32",
    "ppc": "ppc32", "ppc64": "ppc64", "ppc64le": "ppc64",
    "ia64": "ia64", "s390x": "s390x",
}


def _host_arch(machine: str) -> str:
    return _HOST_ARCH.get(machine.lower(), machine)


def _host_and_runtime() -> dict[str, Any]:
    """The host, the OS and the language runtime, with OpenTelemetry's semantic-convention keys
    and values, so telemetry can count which runtimes and versions customers run. The runtime
    keys are the three OpenTelemetry's process detector writes. Only they are detected: the full
    detector also collects process identity (pid, executable, the command) and can look up the
    process owner, which can block on a directory service."""
    identity: dict[str, Any] = {
        "host.name": socket.gethostname(),
        "host.arch": _host_arch(platform.machine()),
        "os.type": platform.system().lower(),
        "process.runtime.name": sys.implementation.name,
        "process.runtime.version": _runtime_version(),
        "process.runtime.description": sys.version,
    }
    return {key: value for key, value in identity.items() if value}


def _set_export_identity() -> None:
    global _export_identity
    identity: dict[str, Any] = {}
    for detect in (_host_and_runtime, _container_apps_identity):
        try:
            identity.update(detect())
        except Exception:
            logger.debug("Struct SDK could not detect resource metadata", exc_info=True)
    _export_identity = identity
    _with_identity.cache_clear()


@functools.lru_cache(maxsize=64)
def _with_identity(resource: Resource) -> Resource:
    """The resource with Struct's export identity added; the resource's own keys win."""
    missing = {key: value for key, value in _export_identity.items() if key not in resource.attributes}
    if not missing:
        return resource
    return Resource({**missing, **resource.attributes}, resource.schema_url)


def _needs_identity(resource: Any) -> bool:
    return bool(_export_identity) and isinstance(resource, Resource) and _with_identity(resource) is not resource


def _set_redaction(patterns: Optional[Sequence[str]]) -> None:
    global _redact_patterns
    if patterns is None:
        patterns = [p for p in os.environ.get("STRUCT_REDACT_ATTRIBUTES", "").split(",")]
    _redact_patterns = tuple(p.strip().lower() for p in patterns if p and p.strip())


def _redacted(attributes: Any) -> Any:
    if not attributes or not _redact_patterns:
        return attributes
    return {
        key: _REDACTED if any(fnmatch.fnmatchcase(str(key).lower(), p) for p in _redact_patterns) else value
        for key, value in attributes.items()
    }


class _RedactedView:
    """What Struct's OTLP encoder reads instead of the span, event or log
    record: the original stays untouched, so in attach mode the host's own
    exporters still see its real values and resource."""

    __slots__ = ("_wrapped",)

    def __init__(self, wrapped: Any) -> None:
        self._wrapped = wrapped

    def __getattr__(self, name: str) -> Any:
        return getattr(self._wrapped, name)

    @property
    def attributes(self) -> Any:
        return _redacted(self._wrapped.attributes)


class _RedactedSpan(_RedactedView):
    __slots__ = ()

    @property
    def events(self) -> Any:
        return tuple(_RedactedView(event) for event in self._wrapped.events)

    @property
    def resource(self) -> Any:
        return _with_identity(self._wrapped.resource)


def _body_value(value: Any) -> Any:
    """A log body the OTLP encoder accepts. The SDK's logging handler keeps a
    non-str message as a structured body, and one unencodable value inside it
    (a datetime, None) fails the whole export batch."""
    if isinstance(value, (str, bytes, bool, int, float)):
        return value
    if isinstance(value, Mapping):
        return {str(k): _body_value(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_body_value(v) for v in value]
    return str(value)


def _has_structured_body(item: Any) -> bool:
    body = getattr(getattr(item, "log_record", None), "body", None)
    return body is not None and not isinstance(body, (str, bytes, bool, int, float))


# Struct's own Observation health records (`_observations/health.py`), which take this
# logs path only before the native sink accepts a pass: their fields name Struct's conditions, never
# application data, and the native queue never redacts them, so neither does this path.
# Attributes added by a host log processor still follow normal redaction rules.
_HEALTH_EVENTS = frozenset({"struct.observations.health", "struct.observations.health.representative_id"})
_HEALTH_DETAIL_FIELDS = frozenset({
    "struct.observations.condition_key", "struct.observations.process_sequence",
    "struct.observations.detail_code", "struct.observations.detail", "struct.observations.stream_id", "log.record.uid",
})
_HEALTH_FIELDS = frozenset(
    {
        "struct.observations." + name
        for name in (
            "observation_id", "condition_key", "reason", "code", "process_sequence", "overflow_count", "stream_id",
        )
    }
    | {"log.record.uid"}
)


class _ObservationHealthLogRecord(LogRecord):
    """SDK-created health record identified by type through OTel batching."""

    __slots__ = ()


class _ExportedLogRecord(_RedactedView):
    __slots__ = ()

    @property
    def attributes(self) -> Any:
        attributes = self._wrapped.attributes
        redacted = _redacted(attributes)
        if redacted is attributes or type(self._wrapped) is not _ObservationHealthLogRecord:
            return redacted
        if self._wrapped.event_name == "struct.observations.health.detail":
            fields = _HEALTH_DETAIL_FIELDS
        elif self._wrapped.event_name in _HEALTH_EVENTS:
            fields = _HEALTH_FIELDS
        else:
            return redacted
        return {key: attributes[key] if key in fields else value for key, value in redacted.items()}

    @property
    def body(self) -> Any:
        body = self._wrapped.body
        return body if body is None else _body_value(body)

    # opentelemetry-sdk releases before ReadableLogRecord keep the resource here.
    @property
    def resource(self) -> Any:
        resource = getattr(self._wrapped, "resource", None)
        return _with_identity(resource) if isinstance(resource, Resource) else resource


class _RedactedLogData(_RedactedView):
    """Also normalizes structured bodies: in attach mode the record is the
    host's, so only this export-side view may change."""

    __slots__ = ()

    @property
    def log_record(self) -> Any:
        return _ExportedLogRecord(self._wrapped.log_record)

    @property
    def resource(self) -> Any:
        resource = getattr(self._wrapped, "resource", None)
        return _with_identity(resource) if isinstance(resource, Resource) else resource


# The compiled module's OTLP encoders: (spans, logs), or () where only the
# pure fallback wheel is installed (Python 3.10 and 3.11, platforms without a compiled wheel) or
# the module failed to load. Resolved on the first export, never at import.
_native_encoders: Optional[tuple[Callable[..., bytes], ...]] = None


def _native_otlp_encoders() -> tuple[Callable[..., bytes], ...]:
    global _native_encoders
    if _native_encoders is None:
        try:
            from struct_sdk_native._native import encode_otlp_logs, encode_otlp_spans

            _native_encoders = (encode_otlp_spans, encode_otlp_logs)
        except BaseException as error:
            # PyO3 raises a Rust panic as PanicException, which is not an Exception.
            if not isinstance(error, Exception) and type(error).__name__ != "PanicException":
                raise
            logger.debug("Struct SDK: native OTLP encoding unavailable; using OpenTelemetry's encoder", exc_info=True)
            _native_encoders = ()
    return _native_encoders


def _native_encode(encode: Callable[..., bytes], batch: Any, **options: Any) -> Optional[bytes]:
    """``batch`` encoded natively with Struct's identity and redaction, or None when the encoder
    refused it: that batch then takes OpenTelemetry's encoder, as on a build without the module."""
    try:
        return encode(
            batch,
            extra_resource_attributes=_export_identity or None,
            redact=list(_redact_patterns) or None,
            **options,
        )
    except BaseException as error:
        if not isinstance(error, Exception) and type(error).__name__ != "PanicException":
            raise
        logger.debug("Struct SDK: native OTLP encoding failed; using OpenTelemetry's encoder", exc_info=True)
        return None


class _NativeEncodedExport:
    """Does what the exporter's own ``export`` does after encoding, with the batch encoded
    natively: one export operation for the exporter's metrics, its request-size limit, and its
    HTTP client with retries, timeouts, session and headers. A batch the native encoder refuses
    is encoded by OpenTelemetry's encoder inside the same operation. Only OpenTelemetry exporter
    releases with that client (1.45 and later) take this path; earlier ones keep ``export``."""

    _SUCCESS: Any = None
    _FAILURE: Any = None

    def _sends_encoded(self) -> bool:
        sends = self.__dict__.get("_struct_sends_encoded")
        if sends is None:
            client = getattr(self, "_client", None)
            sends = (
                callable(getattr(client, "export", None))
                and isinstance(getattr(self, "_max_request_size", None), int)
                and hasattr(getattr(self, "_metrics", None), "export_operation")
                and _is_request_too_large is not None
            )
            self.__dict__["_struct_sends_encoded"] = sends
        return bool(sends)

    def _export_encoded(
        self, count: int, native: Callable[[], Optional[bytes]], fallback: Callable[[], bytes]
    ) -> Any:
        exporter: Any = self
        _safe(_hint_if_forked_after_init, site="export.fork_hint")
        with _struct_export_scope():
            if exporter._shutdown:
                logger.debug("OTLP exporter: already shut down, ignoring batch")
                return self._FAILURE
            # Contained as `_InStructExportScope.export` contains OpenTelemetry's own `export`: the
            # metrics instruments come from the host's meter provider and may raise on entry or exit.
            try:
                with exporter._metrics.export_operation(count) as result:
                    data = native()
                    if data is None:
                        try:
                            data = fallback()
                        except Exception as error:
                            logger.debug("OTLP exporter: failed to encode a batch", exc_info=True)
                            result.error = error
                            return self._FAILURE
                    if _is_request_too_large(data, exporter._max_request_size):  # type: ignore[misc]  # ty: ignore[call-non-callable]
                        logger.debug(
                            "OTLP exporter: dropping a batch of %d bytes over max_request_size %d",
                            len(data), exporter._max_request_size,
                        )
                        result.error = _RequestPayloadTooLargeError(
                            f"Serialized request size {len(data)} bytes exceeds max_request_size "
                            f"{exporter._max_request_size} bytes."
                        )
                        return self._FAILURE
                    sent = exporter._client.export(data)
                    if not sent.success:
                        result.error = sent.error
                        status = getattr(sent, "status_code", None)
                        result.error_attrs = {"http.response.status_code": status} if status is not None else None
                        return self._FAILURE
            except Exception:
                logger.debug("OTLP exporter: export raised", exc_info=True)
                return self._FAILURE
            return self._SUCCESS


def _span_views(spans: Any) -> Any:
    if _redact_patterns or any(_needs_identity(getattr(span, "resource", None)) for span in spans):
        return [_RedactedSpan(span) for span in spans]
    return spans


class _StructSpanExporter(_InStructExportScope, _NativeEncodedExport, OTLPSpanExporter):
    _FAILURE = SpanExportResult.FAILURE
    _SUCCESS = SpanExportResult.SUCCESS

    def export(self, spans: Any, *args: Any, **kwargs: Any) -> Any:
        encoders = _native_otlp_encoders()
        if encoders and not args and not kwargs and self._sends_encoded():
            return self._export_encoded(
                len(spans),
                lambda: _native_encode(encoders[0], spans),
                lambda: _encode_spans(_span_views(spans)).SerializePartialToString(),  # ty: ignore[call-non-callable]
            )
        return super().export(_span_views(spans), *args, **kwargs)


def _health_record_in(batch: Any) -> bool:
    return any(type(getattr(item, "log_record", None)) is _ObservationHealthLogRecord for item in batch)


def _log_views(batch: Any) -> Any:
    if _redact_patterns or any(_has_structured_body(item) or _needs_identity(_log_resource(item)) for item in batch):
        return [_RedactedLogData(item) for item in batch]
    return batch


class _StructLogExporter(_InStructExportScope, _NativeEncodedExport, OTLPLogExporter):
    _FAILURE = LogRecordExportResult.FAILURE
    _SUCCESS = LogRecordExportResult.SUCCESS

    def export(self, batch: Any, *args: Any, **kwargs: Any) -> Any:
        encoders = _native_otlp_encoders()
        # Health records keep their own fields unredacted (_ExportedLogRecord): only
        # OpenTelemetry's encoder path knows them, and they are rare.
        if (
            encoders
            and not args
            and not kwargs
            and self._sends_encoded()
            and not (_redact_patterns and _health_record_in(batch))
        ):
            return self._export_encoded(
                len(batch),
                lambda: _native_encode(
                    encoders[1], batch, normalize_body=True, record_types=(_ObservationHealthLogRecord,)
                ),
                lambda: _encode_logs(_log_views(batch)).SerializePartialToString(),  # ty: ignore[call-non-callable]
            )
        return super().export(_log_views(batch), *args, **kwargs)


def _log_resource(item: Any) -> Any:
    resource = getattr(item, "resource", None)
    return resource if resource is not None else getattr(getattr(item, "log_record", None), "resource", None)


class _StructMetricExporter(_InStructExportScope, OTLPMetricExporter):
    _FAILURE = MetricExportResult.FAILURE

    def export(self, metrics_data: Any, *args: Any, **kwargs: Any) -> Any:
        resource_metrics = getattr(metrics_data, "resource_metrics", None)
        if resource_metrics and any(_needs_identity(rm.resource) for rm in resource_metrics):
            metrics_data = dataclasses.replace(
                metrics_data,
                resource_metrics=[dataclasses.replace(rm, resource=_with_identity(rm.resource)) for rm in resource_metrics],
            )
        return super().export(metrics_data, *args, **kwargs)


class _StructBatchSpanProcessor(BatchSpanProcessor):
    """Queues inside the export scope, so a full queue is reported at DEBUG
    like Struct's other export faults; host processors are unaffected. This
    runs for every span the host ends, so it sets the scope's context variable
    directly instead of through ``_struct_export_scope``'s context manager, and
    leaves looking for a replaced ``handle`` to the exports: they start long
    before the queue is full."""

    def on_end(self, span: ReadableSpan) -> None:
        _filter_exporter_loggers()
        token = _in_struct_export.set(True)
        try:
            super().on_end(span)
        finally:
            _in_struct_export.reset(token)


class _StructBatchLogRecordProcessor(BatchLogRecordProcessor):
    def enqueue_translated(self, record: Any) -> None:
        _filter_exporter_loggers()
        token = _in_struct_export.set(True)
        try:
            self._batch_processor.emit(record)
        finally:
            _in_struct_export.reset(token)

    def on_emit(self, *args: Any, **kwargs: Any) -> Any:
        _filter_exporter_loggers()
        token = _in_struct_export.set(True)
        try:
            return super().on_emit(*args, **kwargs)  # type: ignore[misc]
        finally:
            _in_struct_export.reset(token)

    # opentelemetry-sdk releases before on_emit call emit(log_data).
    def emit(self, *args: Any, **kwargs: Any) -> Any:
        with _struct_export_scope():
            return super().emit(*args, **kwargs)  # type: ignore[misc]  # ty: ignore[missing-attribute]


def _span_processor(endpoint: str, headers: dict[str, str]) -> BatchSpanProcessor:
    with _struct_export_scope():
        exporter = _StructSpanExporter(
            endpoint=f"{endpoint.rstrip('/')}/v1/traces",
            headers=headers,
            timeout=_EXPORT_TIMEOUT_SECONDS,
            compression=Compression.NoCompression,
        )
    return _StructBatchSpanProcessor(
        exporter,
        max_queue_size=10000,
        max_export_batch_size=100,
        schedule_delay_millis=1000,
    )


def _log_processor(endpoint: str, headers: dict[str, str]) -> BatchLogRecordProcessor:
    with _struct_export_scope():
        exporter = _StructLogExporter(
            endpoint=f"{endpoint.rstrip('/')}/v1/logs",
            headers=headers,
            timeout=_EXPORT_TIMEOUT_SECONDS,
            # Log bodies repeat field names and values, so gzip sends about a tenth of the bytes.
            # It runs on the export thread, never the logging call. Set here so the host's
            # OTEL_EXPORTER_OTLP_*COMPRESSION never changes it.
            compression=Compression.Gzip,
        )
    return _StructBatchLogRecordProcessor(
        exporter,
        max_queue_size=10000,
        max_export_batch_size=100,
        schedule_delay_millis=1000,
    )


# Delta for monotonic sums and histograms so a windowed sum() over stored points
# is correct without per-series reset handling.
_DELTA_TEMPORALITY: dict[type, AggregationTemporality] = {
    Counter: AggregationTemporality.DELTA,
    UpDownCounter: AggregationTemporality.CUMULATIVE,
    Histogram: AggregationTemporality.DELTA,
    ObservableCounter: AggregationTemporality.DELTA,
    ObservableUpDownCounter: AggregationTemporality.CUMULATIVE,
    ObservableGauge: AggregationTemporality.CUMULATIVE,
}


class _StructMetricReader(PeriodicExportingMetricReader):
    """Struct's periodic metric reader.

    With ``isolate_collection`` (every reader except owned mode's, where Struct
    is the app's own pipeline) a collection runs in the export scope and its
    failures are contained: OpenTelemetry's records about it, such as a host
    callback that raises, go to DEBUG under ``struct_sdk``, while the host's own
    readers keep theirs. A reader no provider took collects nothing.
    """

    def __init__(self, *args: Any, isolate_collection: bool, restart_after_fork: bool = True, **kwargs: Any) -> None:
        self._isolate_collection = isolate_collection
        self._restart_after_fork = restart_after_fork
        self._pid = os.getpid()
        self._abandoned = False
        if not restart_after_fork:
            # A vanished periodic thread must not keep a private reader/exporter
            # alive through its target or its sleeping ticker frame.
            self._ticker = functools.partial(_StructMetricReader._run_private_ticker, weakref.proxy(self))
        super().__init__(*args, **kwargs)

    @staticmethod
    def _run_private_ticker(reader: "_StructMetricReader") -> None:
        try:
            PeriodicExportingMetricReader._ticker(reader)
        except ReferenceError:
            # Discarding an unowned reader must not print a worker exception.
            return

    def _at_fork_reinit(self) -> None:
        if not self._restart_after_fork:
            # Observation meters belong to their original process/lifetime. Do not
            # start a child reader or flush inherited aggregation during abandonment.
            self._abandoned = True
            self._daemon_thread = None
            self._collect = None
            return
        # OpenTelemetry restarts the reader's thread in a forked child, but an export holds this lock
        # for its whole request. Forked during one, the child could never collect or flush again.
        self._export_lock = threading.Lock()
        super()._at_fork_reinit()

    def _ticker(self) -> None:
        # The reader's thread logs a collection that timed out from here, outside ``collect``.
        with _struct_export_scope(host_records=True):
            super()._ticker()

    # ``collect`` is final for type checkers only. Every collection goes through
    # it (the reader's own thread, ``force_flush``, the final one at shutdown),
    # so it is the one place a scope can cover the host's callbacks.
    def collect(self, timeout_millis: float = 10_000) -> None:  # type: ignore[misc]  # ty: ignore[override-of-final-method]
        if self._abandoned or (not self._restart_after_fork and self._pid != os.getpid()):
            return
        if not self._isolate_collection:
            with _struct_export_scope(host_records=True):
                super().collect(timeout_millis=timeout_millis)
            return
        collect = super().collect
        with _struct_export_scope():
            _safe(lambda: collect(timeout_millis=timeout_millis), site="metrics.collect")

    def _receive_metrics(self, metrics_data: Any, timeout_millis: float = 10_000, **kwargs: Any) -> None:
        # A collection already in progress can cross fork/abandonment in a callback.
        if self._abandoned or (not self._restart_after_fork and self._pid != os.getpid()):
            return
        super()._receive_metrics(metrics_data, timeout_millis=timeout_millis, **kwargs)


def _metric_reader(endpoint: str, headers: dict[str, str], *, isolate_collection: bool = True, restart_after_fork: bool = True) -> _StructMetricReader:
    # Explicit: the reader's defaults come from the host's OTEL_METRIC_EXPORT_*
    # env, where an interval of 0 makes construction raise. The exporter still
    # parses the host's temporality preference before the explicit map wins;
    # the scope keeps that warning out of the host's logs.
    with _struct_export_scope():
        exporter = _StructMetricExporter(
            endpoint=f"{endpoint.rstrip('/')}/v1/metrics",
            headers=headers,
            timeout=_EXPORT_TIMEOUT_SECONDS,
            compression=Compression.NoCompression,
            preferred_temporality=_DELTA_TEMPORALITY,
        )
    return _StructMetricReader(
        exporter,
        export_interval_millis=60_000,
        export_timeout_millis=30_000,
        isolate_collection=isolate_collection,
        restart_after_fork=restart_after_fork,
    )


@contextlib.contextmanager
def _new_metric_reader(
    endpoint: str, headers: dict[str, str], *, isolate_collection: bool = True, restart_after_fork: bool = True
) -> Generator[_StructMetricReader, None, None]:
    """A Struct reader for the block to hand to a provider. Its export thread
    starts at once, so if the block raises (a provider that cannot be built,
    for example with an invalid ``OTEL_METRICS_EXEMPLAR_FILTER``), the reader no
    provider took is stopped, and its final collection does nothing."""
    reader = _metric_reader(endpoint, headers, isolate_collection=isolate_collection, restart_after_fork=restart_after_fork)
    try:
        yield reader
    except BaseException:
        reader._abandoned = True
        _safe(lambda: reader.shutdown(timeout_millis=1_000), site="metrics.unused_reader.shutdown")
        raise


class _FaultIsolatedSpanProcessors(SynchronousMultiSpanProcessor):
    """Struct's provider runs instrumentation on the host's request path (GenAI
    spans, full-app instrumentors, Temporal's interceptor). A failing span
    processor, Struct's or one the host added to the global provider, must
    neither block the traced call nor replace its exception."""

    def on_start(self, span: Any, parent_context: Any = None) -> None:
        for processor in self._span_processors:
            _safe(
                functools.partial(processor.on_start, span, parent_context=parent_context),
                site="span_processor.on_start",
            )

    def _on_ending(self, span: Any) -> None:
        for processor in self._span_processors:
            _safe(functools.partial(processor._on_ending, span), site="span_processor.on_ending")

    def on_end(self, span: Any) -> None:
        for processor in self._span_processors:
            _safe(functools.partial(processor.on_end, span), site="span_processor.on_end")


def _detected_attributes() -> dict[str, Any]:
    """Host, runtime and deployment metadata for Struct's own resource, so
    investigations can tie telemetry to a pod, host and commit. No process
    command line: arguments can carry secrets."""
    detected: dict[str, Any] = _host_and_runtime()
    for env_var, key in (
        ("STRUCT_GIT_COMMIT_SHA", "vcs.ref.head.revision"),
        ("STRUCT_GIT_REPOSITORY_URL", "vcs.repository.url.full"),
    ):
        if os.environ.get(env_var):
            detected[key] = os.environ[env_var]
    detected.update(_container_apps_identity())
    try:
        from opentelemetry.resource.detector.containerid import (
            ContainerResourceDetector,
        )

        detected.update(ContainerResourceDetector().detect().attributes)
    except Exception:
        pass
    return {key: value for key, value in detected.items() if value}


# The standard key, and the one semantic conventions 1.27.0 deprecated in its favour. Struct
# writes both until a later release drops the old one.
_ENVIRONMENT_KEY = "deployment.environment.name"
_DEPRECATED_ENVIRONMENT_KEY = "deployment.environment"


def _build_resource(
    service_name: Optional[str], service_version: Optional[str], environment: Optional[str]
) -> Resource:
    """Explicit init() arguments win, then the standard OTEL_SERVICE_NAME /
    OTEL_RESOURCE_ATTRIBUTES (which every vendor and Kubernetes injector
    sets), then Struct's defaults."""
    explicit = {
        key: value
        for key, value in (
            ("service.name", service_name),
            ("service.version", service_version),
            (_ENVIRONMENT_KEY, environment),
            (_DEPRECATED_ENVIRONMENT_KEY, environment),
        )
        if value is not None
    }
    resource = Resource.create(explicit)
    detected = {key: value for key, value in _detected_attributes().items() if key not in resource.attributes}
    if detected:
        resource = Resource(detected).merge(resource)
    attributes = resource.attributes
    defaults: dict[str, Any] = {}
    # Resource.create fills a missing name with OpenTelemetry's "unknown_service";
    # only a name nobody gave is replaced.
    if not service_name and "service.name" not in OTELResourceDetector().detect().attributes:
        defaults["service.name"] = "default-agent"
    if "service.version" not in attributes:
        defaults["service.version"] = "0.0.0"
    # Either key fills the other, and an empty one counts as missing, as conditions read it;
    # two different values from the environment are both kept.
    given = attributes.get(_ENVIRONMENT_KEY) or attributes.get(_DEPRECATED_ENVIRONMENT_KEY) or "development"
    for key in (_ENVIRONMENT_KEY, _DEPRECATED_ENVIRONMENT_KEY):
        if not attributes.get(key):
            defaults[key] = given
    if "service.instance.id" not in attributes:
        defaults["service.instance.id"] = str(uuid.uuid4())
    return resource.merge(Resource(defaults)) if defaults else resource


_sdk_instances: Any = weakref.WeakValueDictionary()


@dataclasses.dataclass
class _ProcessLifecycle:
    """One process owns activation, its background services and bounded cleanup.

    The initializer publishes its provider tuple once before setting ready. Shutdown can
    request cancellation immediately; its caller never waits for startup beyond its budget.
    """

    pid: int = dataclasses.field(default_factory=os.getpid)
    requested: threading.Event = dataclasses.field(default_factory=threading.Event)
    ready: threading.Event = dataclasses.field(default_factory=threading.Event)
    finished: threading.Event = dataclasses.field(default_factory=threading.Event)
    lock: Any = dataclasses.field(default_factory=threading.Lock)
    deadline: Optional[float] = None
    runtime: Any = None
    runtime_failed: bool = False
    providers: tuple[Any, Any, Any, Any] = (None, None, None, None)
    pending_processors: list[Any] = dataclasses.field(default_factory=list)
    worker: Optional[threading.Thread] = None
    # The latest flush before shutdown: its thread, and when its caller stops waiting for it.
    flush: Optional[tuple[threading.Thread, float]] = None

    def attach_processor(self, create: Callable[[], Any], attach: Callable[[Any], None]) -> None:
        """Own each export worker until its provider has accepted ownership."""
        processor = create()
        self.pending_processors.append(processor)
        attach(processor)
        self.pending_processors.remove(processor)


def _not_live(sdk: "StructSDK") -> None:
    """Marks `sdk`'s Observation runtime not live: a child forked from now on does not re-arm it."""
    from struct_sdk._observations import runtime

    runtime._leave_live(sdk)


def _rearm_owns_child() -> bool:
    """Whether this forked child re-arms, or has re-armed, on its own thread.
    Never imports ``struct_sdk_native._native``: a child can only re-arm when
    the parent already loaded the native module and started Observations."""
    native = sys.modules.get("struct_sdk_native._native")
    if native is None:
        return False
    return native.rearm_state() in ("rearming", "armed")


def _rearm_owns(sdk: "StructSDK") -> bool:
    """Whether this forked child's bootstrap thread re-arms `sdk`: it re-arms, and `sdk`'s runtime
    was live at the fork. Another instance in the child keeps its own init()."""
    if sdk._observation_runtime is None or not _rearm_owns_child():
        return False
    runtime = sys.modules.get("struct_sdk._observations.runtime")
    if runtime is None:
        return False
    return runtime.rearms(sdk)


def _observations_switched_off(value: Optional[str]) -> bool:
    """The ``STRUCT_OBSERVATIONS`` switch, matching the TypeScript SDK:
    ``off``, ``false`` or ``0`` (any case, surrounding whitespace ignored)
    turns Observations off."""
    if not isinstance(value, str):
        return False
    return value.strip().lower() in ("off", "false", "0")


def _sdk_after_fork() -> None:
    global _pending_lock, _content_capture_warned_pid
    _pending_lock = threading.Lock()
    _content_capture_warned_pid = None
    for sdk in list(_sdk_instances.values()):
        # A vanished worker's frame can retain its cleanup job. The SDK still owns
        # these objects; drop only the job's references, without flushing or locking.
        for job in (sdk._shutdown_job, *sdk._pending_cleanup_jobs):
            if job is not None:
                job.runtime = None
                job.providers = (None, None, None, None)
                job.pending_processors.clear()
        sdk._pending_cleanup_jobs.clear()
        sdk._pending_cleanup_lock = threading.Lock()
        sdk._init_lock = threading.Lock()
        sdk._shutdown_worker = None
        sdk._shutdown_requested = threading.Event()
        sdk._shutdown_finished = threading.Event()
        sdk._shutdown_job = None


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_sdk_after_fork)


class StructSDK:
    """Global SDK instance. Call init() once at startup."""

    def __init__(self):
        self._initialized = False
        self._configuration: Optional[dict[str, Any]] = None
        self._activation_pid: Optional[int] = None
        self._inherited_released = False
        # Set in a forked child whose re-arm claimed this instance's activation.
        self._rearmed_here = False
        self._activation_cancelled = False
        self._pid = os.getpid()
        self._observation_runtime: Any = None
        self._shutdown_worker: Optional[threading.Thread] = None
        self._shutdown_requested = threading.Event()
        self._shutdown_finished = threading.Event()
        self._shutdown_job: Optional[_ProcessLifecycle] = None
        self._pending_cleanup_jobs: list[_ProcessLifecycle] = []
        self._pending_cleanup_lock: threading.Lock = threading.Lock()
        self._tracer_provider: Optional[TracerProvider] = None
        # The provider the GenAI spans use when it isn't Struct's: the host's.
        self._ai_tracer_provider: Optional[TracerProvider] = None
        self._logger_provider: Optional[LoggerProvider] = None
        # Set only in full-app mode (auto_instrument=True).
        self._meter_provider: Optional[MeterProvider] = None
        self._full_app: Optional["FullAppState"] = None
        # init()'s auto_instrument, known to the AI integrations as they patch
        # (full-app mode itself is enabled after them).
        self._full_app_requested = False
        self._copy_ddtrace_otel = False
        self._observations_poll_interval_seconds: Optional[float] = None
        self._ingest_key: str = ""
        self._endpoint: str = DEFAULT_ENDPOINT
        self._service_name: str = "default-agent"
        self._environment: str = "development"
        self._content_capture: ContentCaptureMode = ContentCaptureMode.NONE
        # Atexit/_shutdown reads this even when init() was never called or
        # failed before reaching the assignment in init() — keep it set here.
        self._shutdown_timeout_seconds: float = 5.0
        # Serializes init() so concurrent callers cannot both pass the
        # early-return check and double-run the init body. A second concurrent
        # init blocks on this lock instead of racing.
        self._init_lock: threading.Lock = threading.Lock()
        _sdk_instances[id(self)] = self

    def init(
        self,
        ingest_key: str,
        *,
        service_name: Optional[str] = None,
        service_version: Optional[str] = None,
        environment: Optional[str] = None,
        endpoint: str = DEFAULT_ENDPOINT,
        api_url: Optional[str] = None,
        shutdown_timeout_seconds: float = 5.0,
        capture_content: Optional[bool] = None,
        content_capture: Optional[Union[ContentCaptureMode, str]] = None,
        auto_instrument: bool = True,
        instrumentation_options: Optional[Mapping[str, Mapping[str, Any]]] = None,
        redact_attributes: Optional[Sequence[str]] = None,
        defer_start: bool = False,
        trace_source: str = "auto",
        copy_ddtrace_otel: Optional[bool] = None,
        observations: Optional[bool] = None,
        observations_poll_interval_seconds: Optional[float] = None,
    ):
        """Initialize the Struct SDK and auto-instrument installed libraries.

        After calling this, any installed supported library is automatically
        instrumented — no additional setup required.

        Auto-detected integrations:
            - ``anthropic`` — patches messages.create() and messages.stream()
            - ``claude_agent_sdk`` — patches ClaudeAgentOptions to inject OTel env vars
            - ``langchain_core`` — injects Struct's callback handler into every run
            - ``openai`` — patches responses.create() (sync and async)
            - ``openai-agents`` — adds a tracing processor to the Agents SDK

        Args:
            defer_start: Save configuration without creating providers, threads or
                instrumentation. Call start() inside each worker after configuring
                its host OTel providers. Duplicate init calls never activate saved
                configuration. shutdown() before start() cancels activation.
            ingest_key: The SDK's one key, a signed ingest key (pk-v2.…): it sends
                telemetry and reads the Observations configured for this service and
                environment (sent as a Bearer credential on config and artifact reads).
                An ingest key made before signing (pk- without v2.) only sends telemetry.
                An API key (sk-) with telemetry:write, observations:read and a read grant
                for the exact service and environment also works. Every key is a secret:
                keep it out of frontend code and source control.
            service_name: Name of your agent/service (e.g., "checkout-agent").
                Defaults to ``OTEL_SERVICE_NAME`` (or ``service.name`` in
                ``OTEL_RESOURCE_ATTRIBUTES``), else "default-agent".
            service_version: Version string. Defaults to ``service.version`` in
                ``OTEL_RESOURCE_ATTRIBUTES``, else "0.0.0".
            environment: Deployment environment (development, staging,
                production). Written as ``deployment.environment.name`` and the
                deprecated ``deployment.environment``. Defaults to either key in
                ``OTEL_RESOURCE_ATTRIBUTES``, else "development".
            endpoint: Struct ingestion endpoint. Override for self-hosted or local dev.
            api_url: Observation configuration API. Defaults to STRUCT_API_URL, or
                https://obs-api.struct.ai for ingest.struct.ai. Custom ingest hosts need
                an explicit API URL. An ingest key made before signing never polls
                configuration.
            shutdown_timeout_seconds: Maximum time the SDK may spend sending what
                it holds when the process exits or a signal stops its Uvicorn
                server. If the ingest endpoint is dead or slow, both go on within
                this budget rather than hanging. Defaults to 5.0.
            capture_content: Deprecated — use ``content_capture``. ``True``
                means EVENT_ONLY, ``False`` means NONE.
            content_capture: Controls how LLM message content is captured: a
                ``ContentCaptureMode`` or its value (``"span_and_event"``). An
                unknown value captures nothing. Takes precedence over
                ``capture_content``. Defaults to NONE: no prompts, completions,
                tool arguments or results are sent.
            auto_instrument: Full-app mode, on by default: HTTP servers and
                clients, databases, queues, app logs and process metrics
                (instrumentors come from ``struct-sdk[auto]``). Call init()
                before importing framework classes or creating your web app,
                and once per worker in pre-fork servers. Struct decides each
                signal separately: it attaches exporters to host providers
                (span and log processors, one metric reader) and installs its
                provider and instrumentation for signals the host left unset.
                Its own container and event-loop metrics run on a meter
                provider that is never global.
                ``False`` keeps AI-library instrumentation and configured Observation
                spans and logs on isolated providers. Observation metrics and
                self-metrics aggregate natively. It installs no global provider or
                general app instrumentors.
            instrumentation_options: Per-library settings for full-app mode,
                keyed by instrumentation name, e.g.
                ``{"sqlalchemy": {"enabled": True}, "logging": {"enabled": False}}``.
                Other keys are passed to that instrumentor's ``instrument()``.
                Names listed in ``OTEL_PYTHON_DISABLED_INSTRUMENTATIONS`` (or
                ``*``) default to disabled; an explicit entry here wins.
                ``{"enabled": False}`` also turns off GenAI integrations in any
                mode: pass ``{"genai": {"enabled": False}}`` to disable all GenAI
                auto-instrumentation (optionally re-enabling specific libraries
                such as ``{"openai": {"enabled": True}}``), or disable individual
                integrations by name (``ag2``, ``anthropic``, ``autogen_ext``,
                ``claude_agent_sdk``, ``crewai``, ``google_genai``,
                ``langchain_core``, ``litellm``, ``llama_index``, ``mcp``,
                ``openai``, ``openai_agents``, ``pydantic_ai``).
                ``OTEL_PYTHON_DISABLED_INSTRUMENTATIONS`` honors ``genai``,
                individual GenAI integration names, and ``*`` as well; an explicit
                per-integration ``enabled`` entry overrides that integration's env
                setting and the group default, while an explicit ``genai`` entry
                overrides only the ``genai``/``*`` env switch.
            redact_attributes: Glob patterns (case-insensitive) for span,
                span-event and log attributes whose values Struct sends as
                "[REDACTED]", e.g. ``["http.request.header.authorization",
                "*.password"]``. Defaults to ``STRUCT_REDACT_ATTRIBUTES``
                (comma-separated). Only what Struct exports is changed.
            trace_source: Where an Observation event reads its trace context.
                ``"auto"`` (default) reads ddtrace's current span when ddtrace is
                loaded with its tracer enabled at init() (at start() with
                ``defer_start=True``), and the OpenTelemetry API otherwise.
                ``"opentelemetry"`` always reads the OpenTelemetry API, for example
                when the service also runs its own OpenTelemetry SDK beside ddtrace.
            copy_ddtrace_otel: In full-app mode, also send Struct a copy of the
                OpenTelemetry logs and metrics ddtrace exports to Datadog
                (``DD_LOGS_OTEL_ENABLED``, ``DD_METRICS_OTEL_ENABLED``), for an app
                with no Datadog Agent copy into Struct. Each copy costs CPU in the
                app. Defaults to ``STRUCT_COPY_DDTRACE_OTEL`` (``true``, ``1``,
                ``yes`` or ``on``), else off.
            observations: Enable or disable Observations (runtime capture,
                configuration polling, fork hooks, and native ring/delivery
                threads). Defaults to enabled unless ``STRUCT_OBSERVATIONS`` is
                set to ``off``, ``false``, or ``0`` (case-insensitive).
            observations_poll_interval_seconds: How often Observations poll the
                control API for configuration updates, in seconds. Defaults to
                ``STRUCT_OBSERVATIONS_POLL_INTERVAL_SECONDS``, else ``2.0``.
                Clamped to ``[0.5, 300.0]``.
        """
        def configure() -> None:
            if self._rearming_here():
                return
            with self._init_lock:
                if self._inherited_activation():
                    return
                if self._configuration is not None or self._initialized:
                    logger.debug("struct.init() called multiple times — ignoring")
                    return
                # Snapshot our options, retaining references to customer-owned objects
                # (e.g. an SQLAlchemy engine) rather than copying those objects.
                self._configuration = dict(
                    ingest_key=ingest_key, service_name=service_name,
                    service_version=service_version, environment=environment,
                    endpoint=endpoint, api_url=api_url,
                    shutdown_timeout_seconds=shutdown_timeout_seconds,
                    capture_content=capture_content, content_capture=content_capture,
                    auto_instrument=auto_instrument,
                    instrumentation_options={name: dict(options) for name, options in (instrumentation_options or {}).items()},
                    redact_attributes=tuple(redact_attributes) if redact_attributes is not None else None,
                    trace_source=trace_source,
                    copy_ddtrace_otel=copy_ddtrace_otel,
                    observations=observations,
                    observations_poll_interval_seconds=observations_poll_interval_seconds,
                )
                if not defer_start:
                    self._start_locked()
        _contain_logged(configure, site="init.configure")
        _raise_host_interrupt()

    def start(self) -> None:
        """Activate saved configuration in this worker, after host OTel setup.

        Use ``init(..., defer_start=True)`` in a preloaded master and ``start()``
        in the server's worker hook. Calling start twice does nothing. An SDK
        already activated before fork cannot be recovered by this method.
        """
        def activate() -> None:
            if self._rearming_here():
                return
            with self._init_lock:
                self._start_locked()
        _contain_logged(activate, site="init.start")
        _raise_host_interrupt()

    def _rearming_here(self) -> bool:
        """A forked child whose re-arm runs or ran: init() and start() return before taking the
        lock its bootstrap thread holds while it claims activation (and prepares the shutdown
        job), so they never wait on it. Once re-armed they would do nothing anyway."""
        pid = self._activation_pid
        if pid is None or (self._observation_runtime is None and not self._rearmed_here):
            return False
        if not _rearm_owns_child():
            return False
        # After the bootstrap claims activation, this instance is one it claimed; before, the pid
        # is the parent's, and the bootstrap claims it only if its runtime was live at the fork.
        return self._rearmed_here or (pid != os.getpid() and _rearm_owns(self))

    def _inherited_activation(self) -> bool:
        if self._activation_pid is None or self._activation_pid == os.getpid():
            return False
        if self._observation_runtime is not None and _rearm_owns(self):
            # The child re-arms this instance on its own thread; once it has, init() and start()
            # see an SDK active in this process and do nothing.
            return True
        # Never acquire an inherited provider lock or restart its services. Native
        # after-fork hooks have disarmed capture; only affine Context cleanup remains.
        if not self._inherited_released:
            if self._observation_runtime is not None:
                self._observation_runtime.release_after_fork()
            self._inherited_released = True
            logger.debug("Struct was activated before fork; initialize telemetry in each worker")
        return True

    def _start_locked(self) -> None:
        if self._inherited_activation() or self._initialized or self._activation_cancelled:
            return
        if self._configuration is None:
            return
        self._activation_pid = os.getpid()
        try:
            self._activate(**self._configuration)
        finally:
            if not self._initialized:
                # Failed attempts keep their cleanup owner; init may retry.
                self._configuration = None

    def _activate(
        self,
        ingest_key: str,
        *,
        service_name: Optional[str] = None,
        service_version: Optional[str] = None,
        environment: Optional[str] = None,
        endpoint: str = DEFAULT_ENDPOINT,
        api_url: Optional[str] = None,
        shutdown_timeout_seconds: float = 5.0,
        capture_content: Optional[bool] = None,
        content_capture: Optional[Union[ContentCaptureMode, str]] = None,
        auto_instrument: bool = True,
        instrumentation_options: Optional[Mapping[str, Mapping[str, Any]]] = None,
        redact_attributes: Optional[Sequence[str]] = None,
        trace_source: str = "auto",
        copy_ddtrace_otel: Optional[bool] = None,
        observations: Optional[bool] = None,
        observations_poll_interval_seconds: Optional[float] = None,
    ):
        global _init_pid
        self._pid = os.getpid()
        self._ingest_key = ingest_key
        self._copy_ddtrace_otel = (
            copy_ddtrace_otel
            if copy_ddtrace_otel is not None
            else os.environ.get("STRUCT_COPY_DDTRACE_OTEL", "").strip().lower() in ("1", "true", "yes", "on")
        )
        self._observations_poll_interval_seconds = observations_poll_interval_seconds
        observations_enabled = (
            bool(observations)
            if observations is not None
            else not _observations_switched_off(os.environ.get("STRUCT_OBSERVATIONS"))
        )
        self._endpoint = endpoint
        # An unknown source must not raise into the app's init(): it keeps the default.
        if trace_source in ("auto", "opentelemetry"):
            self._trace_source = trace_source
        else:
            logger.warning("struct.init(): unknown trace_source %r; using 'auto'", trace_source)
            self._trace_source = "auto"

        # Resolve content capture mode: explicit content_capture > capture_content
        # bool > NONE (no message content by default).
        if content_capture is not None:
            # A plain string ("span_and_event") is a valid mode too; an unknown
            # value must not raise into the app's init(), so it captures nothing.
            try:
                self._content_capture = ContentCaptureMode(content_capture)
            except ValueError:
                logger.warning("struct.init(): unknown content_capture %r; capturing no content", content_capture)
                self._content_capture = ContentCaptureMode.NONE
        elif capture_content:
            self._content_capture = ContentCaptureMode.EVENT_ONLY
        else:
            self._content_capture = ContentCaptureMode.NONE

        try:
            # Stored before atexit registers _shutdown so the hook always sees
            # the user-configured timeout (or the default).
            self._shutdown_timeout_seconds = shutdown_timeout_seconds
            self._prepare_shutdown_job()
            job = self._shutdown_job
            assert job is not None

            headers = {"x-struct-ingest-key": ingest_key}
            _set_redaction(redact_attributes)
            _set_export_identity()

            # Struct's own TracerProvider — NOT set as the global (full-app
            # mode installs it when the host left traces unset). On a host's
            # SDK provider, the GenAI spans use that one instead.
            resource = _build_resource(service_name, service_version, environment)
            self._service_name = str(resource.attributes["service.name"])
            self._environment = str(resource.attributes[_ENVIRONMENT_KEY])
            self._full_app_requested = auto_instrument
            # shutdown_on_exit=False on every provider: the atexit
            # _shutdown below is bounded by shutdown_timeout_seconds, while
            # OpenTelemetry's own exit hook joins export workers that may
            # be retrying a dead endpoint.
            self._tracer_provider = TracerProvider(
                resource=resource,
                active_span_processor=_FaultIsolatedSpanProcessors(),
                shutdown_on_exit=False,
            )
            self._tracer_provider.add_span_processor(_MetadataSpanProcessor())
            from struct_sdk._operation_details import OperationDetailsProcessor

            # One gen_ai.client.inference.operation.details record per model
            # call, written when its chat span ends.
            self._tracer_provider.add_span_processor(OperationDetailsProcessor(self))
            job.attach_processor(
                lambda: _span_processor(endpoint, headers),
                self._tracer_provider.add_span_processor,
            )

            # --- LoggerProvider (for gen_ai operation.details records) ---
            self._logger_provider = LoggerProvider(resource=resource, shutdown_on_exit=False)
            job.attach_processor(
                lambda: _log_processor(endpoint, headers),
                self._logger_provider.add_log_record_processor,
            )

            self._initialized = True
            _init_pid = os.getpid()

            if auto_instrument:
                from struct_sdk import _auto

                _safe(lambda: _auto.attach_host_tracing(self), site="init.attach_host_tracing")
            self._auto_instrument(instrumentation_options or {})
        except BaseException:
            _contain_logged(lambda: logger.warning(
                "Struct SDK init failed; SDK disabled: service=%s endpoint=%s",
                service_name, endpoint, exc_info=True,
            ), site="init.failure_log")
            self._initialized = False
            self._finish_shutdown_setup()
            self._shutdown()
            self._tracer_provider = None
            self._logger_provider = None
            return

        def register_exit_hook() -> None:
            atexit.register(self._shutdown)

        def register_stop_hooks() -> None:
            from struct_sdk import _stop

            _stop.register()

        _contain_logged(register_exit_hook, site="init.exit_hook")
        _contain_logged(register_stop_hooks, site="init.stop_hooks")

        try:
            if auto_instrument:
                options = instrumentation_options or {}

                def enable_full_app() -> None:
                    from struct_sdk import _auto
                    _auto.enable(self, options)

                _contain_logged(enable_full_app, site="init.full_app")

            if observations_enabled:
                self._start_observations(api_url)
        finally:
            self._finish_shutdown_setup()

        _contain_logged(lambda: logger.info(
            "Struct SDK initialized: service=%s endpoint=%s content_capture=%s",
            self._service_name, endpoint, self._content_capture.value,
        ), site="init.success_log")

        global _content_capture_warned_pid
        pid = os.getpid()
        if self.capture_content and _content_capture_warned_pid != pid:
            _content_capture_warned_pid = pid
            _contain_logged(
                lambda: warnings.warn(
                    f"Struct SDK LLM content capture is enabled (content_capture={self._content_capture.value}); "
                    "prompts, responses, and tool inputs/outputs will be exported.",
                    UserWarning,
                    stacklevel=8,
                ),
                site="init.content_capture_notice",
            )

    def _rearm_after_fork(self, inherited: Any, generation: int) -> None:
        """On a forked child's bootstrap thread: this SDK's Observation services for the child.

        A new shutdown job and a new runtime, built from the inherited one. Shutdown starts the
        worker lazily. The job holds no provider: the inherited OpenTelemetry providers keep their
        ordinary after-fork behavior, and only the child's Observations are drained at its exit.
        The inherited atexit entry already calls `_shutdown`, which finds the new job, so none is
        registered again.
        """
        from struct_sdk._observations.runtime import ObservationRuntime

        # The lock is held only to claim activation, so a host's init() in this child never waits
        # on the build below.
        with self._init_lock:
            if self._activation_pid == os.getpid() or self._shutdown_job is not None:
                return
            # Marked before the pid moves, so `_rearming_here` holds throughout.
            self._rearmed_here = True
            self._activation_pid = os.getpid()
            self._inherited_released = True
            self._prepare_shutdown_job()
            job = self._shutdown_job
        if job is None:
            return
        owner = None
        try:
            if job.requested.is_set():
                return
            built: list[ObservationRuntime] = []

            def publish(runtime: ObservationRuntime) -> None:
                # Before its configuration, which can fail: the handler below and the shutdown
                # job both reach it then.
                built.append(runtime)
                self._observation_runtime = runtime
                job.runtime = runtime

            try:
                owner = ObservationRuntime.rearm(self, inherited, generation, publish)
            finally:
                owner = built[0] if built else owner
            # A shutdown that began during the build found no runtime to stop: look again. This
            # child is then not live, so one forked from it does not re-arm.
            if job.requested.is_set():
                owner.stop_admission()
                _contain_logged(lambda: _not_live(self), site="observations.rearm.not_live")
                return
            owner.start()
        except BaseException:
            job.runtime_failed = True
            if owner is not None:
                _contain_logged(owner.stop_admission, site="observations.rearm.stop")
            _contain_logged(lambda: _not_live(self), site="observations.rearm.not_live")
            raise
        finally:
            job.ready.set()
            if job.runtime_failed or job.requested.is_set():
                _contain_logged(
                    lambda: self._ensure_shutdown_worker(job),
                    site="observations.rearm.cleanup",
                )

    def _start_observations(self, api_url: Optional[str]) -> None:
        def start() -> None:
            from struct_sdk._observations.poller import resolve_api_url
            from struct_sdk._observations.runtime import ObservationRuntime

            job = self._shutdown_job
            if job is None or job.requested.is_set():
                return
            owner = ObservationRuntime(self)
            self._observation_runtime = owner
            job.runtime = owner
            try:
                owner._configure(self, resolve_api_url(api_url, self._endpoint, os.environ))
                if not job.requested.is_set():
                    owner.start()
                else:
                    owner.stop_admission()
            except BaseException:
                # Health collection can invoke arbitrary host processors. Cleanup
                # belongs to our executor, even when the controller never started.
                job.runtime_failed = True
                _contain_logged(owner.stop_admission, site="observations.failed_start.stop")
                raise
        _contain_logged(start, site="observations.init")

    def _retain_pending_cleanup_job(self, previous: Optional[_ProcessLifecycle]) -> None:
        if previous is None or previous.pid != os.getpid() or previous.finished.is_set():
            return
        with self._pending_cleanup_lock:
            if not previous.finished.is_set() and previous not in self._pending_cleanup_jobs:
                self._pending_cleanup_jobs.append(previous)

    def _prune_pending_cleanup_jobs(self) -> None:
        pid = os.getpid()
        with self._pending_cleanup_lock:
            self._pending_cleanup_jobs = [
                j for j in self._pending_cleanup_jobs if j.pid == pid and not j.finished.is_set()
            ]

    def _retry_pending_cleanup_jobs(self) -> list[_ProcessLifecycle]:
        """Prune finished jobs from earlier failed attempts and start off-thread
        workers for any that still need cleanup, without blocking the caller or
        erasing jobs appended concurrently."""
        pid = os.getpid()
        with self._pending_cleanup_lock:
            snapshot = [
                j for j in self._pending_cleanup_jobs if j.pid == pid and not j.finished.is_set()
            ]
            self._pending_cleanup_jobs = list(snapshot)
        unfinished: list[_ProcessLifecycle] = []
        for old in snapshot:
            with old.lock:
                if old.deadline is None:
                    old.deadline = time.monotonic() + max(0, self._shutdown_timeout_seconds)
                old.requested.set()
            _contain_logged(
                functools.partial(self._ensure_shutdown_worker, old),
                site="shutdown.pending.retry",
            )
            if not old.finished.is_set():
                unfinished.append(old)
        self._prune_pending_cleanup_jobs()
        return unfinished

    def _prepare_shutdown_job(self) -> None:
        self._retain_pending_cleanup_job(self._shutdown_job)
        job = _ProcessLifecycle()
        self._shutdown_job = job
        if self._activation_cancelled:
            job.requested.set()
        self._shutdown_requested = job.requested
        self._shutdown_finished = job.finished
        self._shutdown_worker = None
        self._retry_pending_cleanup_jobs()

    def _ensure_shutdown_worker(self, job: _ProcessLifecycle) -> None:
        owner_ref = weakref.ref(self)
        with job.lock:
            if job.worker is not None or job.finished.is_set():
                return
            state = {"claimed": False, "cancelled": False}

            def drain() -> None:
                with job.lock:
                    if state["cancelled"] or job.worker is not threading.current_thread():
                        return
                    state["claimed"] = True
                job.ready.wait()
                if job.runtime_failed and job.runtime is not None:
                    job.runtime_failed = False
                    _contain_logged(
                        lambda: job.runtime.shutdown(time.monotonic()),
                        site="observations.failed_start.cleanup",
                    )
                with job.lock:
                    if not job.requested.is_set():
                        if job.worker is threading.current_thread():
                            job.worker = None
                        owner = owner_ref()
                        if owner is not None and owner._shutdown_worker is threading.current_thread():
                            owner._shutdown_worker = None
                        return
                try:
                    owner = owner_ref()
                    if owner is not None:
                        owner._do_shutdown(job)
                finally:
                    job.finished.set()

            worker = threading.Thread(target=drain, name="struct-sdk-shutdown", daemon=True)
            job.worker = worker
            if self._shutdown_job is job:
                self._shutdown_worker = worker
        try:
            worker.start()
        except BaseException:
            with job.lock:
                if state["claimed"] or worker.is_alive():
                    # Thread.start() launched the target before raising (for example an
                    # interrupt during its startup wait); preserve this sole cleanup owner.
                    raise
                state["cancelled"] = True
                if job.worker is worker:
                    job.worker = None
                if self._shutdown_worker is worker:
                    self._shutdown_worker = None
            raise

    def _finish_shutdown_setup(self) -> None:
        job = self._shutdown_job
        if job is not None:
            job.providers = (
                self._full_app, self._meter_provider, self._logger_provider, self._tracer_provider,
            )
            job.ready.set()
            if job.runtime_failed or job.requested.is_set():
                _contain_logged(
                    lambda: self._ensure_shutdown_worker(job),
                    site="shutdown.worker.start",
                )

    @property
    def _shutdown_deadline(self) -> Optional[float]:
        return self._shutdown_job.deadline if self._shutdown_job is not None else None

    def _auto_instrument(self, options: Optional[Mapping[str, Mapping[str, Any]]] = None):
        """Patch each GenAI library the app has imported, and each other installed one
        when the app imports it, except those turned off with
        ``instrumentation_options`` (e.g. ``{"genai": {"enabled": False}}`` or
        ``{name: {"enabled": False}}``) or ``OTEL_PYTHON_DISABLED_INSTRUMENTATIONS``."""
        from struct_sdk import _auto

        merged = _auto._with_env_disabled(options or {})
        genai_default = bool(merged.get(_auto.GENAI, {}).get("enabled", True))
        enabled = [
            entry
            for entry in _GENAI_INTEGRATIONS
            if entry[0] not in _patched_integrations
            and bool(merged.get(entry[0], {}).get("enabled", genai_default))
        ]
        if not enabled:
            return
        if self._full_app_requested:
            _auto._after_ddtrace_patches(
                lambda: self._patch_genai(enabled), site="init.genai", cancelled=lambda: self._activation_cancelled
            )
        else:
            self._patch_genai(enabled)

    def _patch_genai(self, enabled: list[tuple[str, str, tuple[str, ...]]]) -> None:
        import wrapt

        from struct_sdk import _auto

        # The same ownership rule applies to GenAI patches and contrib
        # instrumentors. Explicit AI-only mode keeps its isolated patches.
        ddtrace_owned = _auto._ddtrace_instrumented() if self._full_app_requested else set()
        left_to_ddtrace = []
        for lib_name, module_path, modules in enabled:
            try:
                if _auto._left_to_ddtrace(lib_name, ddtrace_owned):
                    if _auto._genai_installed(lib_name):
                        left_to_ddtrace.append(lib_name)
                    continue
                if not modules or any(module in sys.modules for module in modules):
                    self._patch_integration(lib_name, module_path)
                    continue
                # Importing a library the app has not imported runs its import-time
                # code in the app's process (warnings, network fetches, start-up
                # cost), so the patch waits for the app's own import.
                for module in modules:
                    if not _importable(module):
                        continue
                    with _pending_lock:
                        _pending_integrations[lib_name] = weakref.ref(self)
                        registered = module in _import_hooks
                    if registered:
                        continue
                    # Marked only once wrapt holds the callback: a second
                    # registration is harmless, as activation pops the owner.
                    wrapt.register_post_import_hook(_patch_on_import, module)
                    with _pending_lock:
                        _import_hooks.add(module)
            except Exception:
                logger.debug("Failed to set up instrumentation for %s", lib_name, exc_info=True)
        if left_to_ddtrace:
            # WARNING, unlike the contrib skips' INFO: these libraries get no
            # Struct model spans at all, which a ddtrace-run user can't see.
            logger.warning(
                "Struct left %s to Datadog ddtrace: in full-app mode Struct records no model spans for them. "
                "Pass auto_instrument=False to keep Struct's AI spans alongside ddtrace.",
                ", ".join(sorted(left_to_ddtrace)),
            )

    def _patch_integration(self, lib_name: str, module_path: str) -> None:
        if lib_name in _patched_integrations:
            return
        try:
            import importlib

            mod = importlib.import_module(module_path)
            _filter_exporter_loggers()  # The module's own logger is new.
            mod.patch(self)  # type: ignore[attr-defined]
            _patched_integrations.add(lib_name)
            logger.info("Auto-instrumented: %s", lib_name)
        except ImportError:
            pass
        except Exception:
            logger.debug("Failed to instrument %s", lib_name, exc_info=True)

    @property
    def ai_tracer_provider(self) -> Optional[TracerProvider]:
        """The provider the GenAI spans use: the host's SDK provider in attach mode, else
        Struct's, which owned mode installs as the global."""
        return self._ai_tracer_provider if self._ai_tracer_provider is not None else self._tracer_provider

    def get_tracer(self, name: str = "struct-sdk") -> trace.Tracer:
        """Get an OTel tracer for Struct's GenAI spans."""
        provider = self.ai_tracer_provider
        if provider is None:
            raise RuntimeError("Call struct.init() before using the SDK")
        return provider.get_tracer(name, _SDK_VERSION)

    def get_logger(self, name: str = "struct-sdk") -> Any:
        """Get an OTel logger from our isolated provider."""
        if self._logger_provider is None:
            raise RuntimeError("Call struct.init() before using the SDK")
        return self._logger_provider.get_logger(name)

    def get_logging_handler(self) -> logging.Handler:
        """Return a detached stdlib handler exporting only to Struct.

        Attach once to a nonpropagating logger that bypasses the host's OTel
        handler. Keep that logger's console handlers, filters and levels; do
        not also route its records through a Struct-exporting root handler.
        Translation preserves the caller's trace context and source fields.
        Returns a NullHandler before init or when construction fails.
        """
        handler: logging.Handler = logging.NullHandler()

        def create() -> None:
            nonlocal handler
            if self._logger_provider is not None:
                from struct_sdk._auto import _logging_handler

                handler = _logging_handler(self._logger_provider)

        _contain_logged(create, site="logging_handler.create")
        return handler

    @property
    def capture_content(self) -> bool:
        """Backward-compatible property. True if any content capture is enabled."""
        return self._content_capture != ContentCaptureMode.NONE

    @property
    def content_capture(self) -> ContentCaptureMode:
        """The active content capture mode."""
        return self._content_capture

    @property
    def emit_events(self) -> bool:
        """True if content should be emitted as log events."""
        return self._content_capture in (ContentCaptureMode.EVENT_ONLY, ContentCaptureMode.SPAN_AND_EVENT)

    @property
    def emit_span_content(self) -> bool:
        """True if content should be set as span attributes."""
        return self._content_capture in (ContentCaptureMode.SPAN_ONLY, ContentCaptureMode.SPAN_AND_EVENT)

    # ── Decorators / Context Managers ──

    def agent(
        self,
        fn: Any = None,
        *,
        name: Optional[str] = None,
        session_id: Optional[str] = None,
        agent_id: Optional[str] = None,
        version: Optional[str] = None,
        metadata: Optional[Mapping[str, AgentMetadataValue]] = None,
    ) -> Any:
        """Mark a function or block as an agent session.

        Creates an ``invoke_agent`` span per the OTel GenAI spec that groups
        all LLM and tool calls within the scope.

        Usage::

            @struct.agent()
            async def my_agent():
                response = await client.messages.create(...)

            async with struct.agent(session_id=agent_id, name="checkout"):
                ...
        """
        if not self._initialized and self._configuration is None:
            return fn if fn is not None else _NoOpContext()

        ctx = _AgentContext(self, name=name, session_id=session_id, agent_id=agent_id, version=version, metadata=metadata)
        if fn is None:
            return ctx
        if callable(fn):
            return ctx(fn)
        raise TypeError("agent() argument must be callable or used as context manager")

    def tool(
        self,
        fn: Any = None,
        *,
        name: Optional[str] = None,
        tool_call_id: Optional[str] = None,
    ) -> Any:
        """Mark a function or block as a tool execution.

        Creates an ``execute_tool`` span per the OTel GenAI spec.

        ``gen_ai.tool.call.id`` is populated automatically when this is invoked
        after a patched Anthropic call flow — the SDK stashes each ``tool_use.id``
        from the assistant response and pops the first matching tool name when
        this span starts. Pass ``tool_call_id=`` explicitly to override.

        Usage::

            @struct.tool()
            async def search_investigations(query: str, limit: int):
                return await repo.search(query, limit)

            async with struct.tool(name="search"):
                result = await do_search()
        """
        if not self._initialized and self._configuration is None:
            return fn if fn is not None else _NoOpContext()

        ctx = _ToolContext(self, name=name, tool_call_id=tool_call_id)
        if fn is None:
            return ctx
        if callable(fn):
            return ctx(fn)
        raise TypeError("tool() argument must be callable or used as context manager")

    def shutdown(self) -> None:
        """Flush Struct telemetry within the configured shutdown time budget.

        Call after the application's last log/span, especially when exiting
        without atexit. Host-owned providers remain usable.
        """
        self._activation_cancelled = True
        _contain_logged(self._shutdown, site="shutdown")

    def _shutdown(self) -> None:
        """Fence capture and lazily spawn the bounded shutdown worker."""
        job = self._shutdown_job
        pending = self._retry_pending_cleanup_jobs()
        if job is None or job.pid != os.getpid():
            if pending:
                deadline = time.monotonic() + max(0, self._shutdown_timeout_seconds)
                for old in pending:
                    with old.lock:
                        old_worker = old.worker
                    if old_worker is not None and old_worker is not threading.current_thread():
                        old.finished.wait(max(0, deadline - time.monotonic()))
                self._prune_pending_cleanup_jobs()
            return
        with job.lock:
            if job.deadline is None:
                job.deadline = self._stop_deadline(job)
            deadline = job.deadline
            job.requested.set()
        owner = job.runtime
        if owner is not None and hasattr(owner, "stop_admission"):
            _contain_logged(owner.stop_admission, site="observations.stop")
        if job.finished.is_set():
            if owner is not None:
                _contain_logged(lambda: owner.shutdown(deadline), site="observations.cleanup_retry")
        else:
            _contain_logged(lambda: self._ensure_shutdown_worker(job), site="shutdown.worker.start")
            with job.lock:
                worker = job.worker
            if worker is not None and worker is not threading.current_thread():
                if not job.finished.wait(max(0, deadline - time.monotonic())):
                    logger.debug("Struct SDK shutdown timed out after %.1fs (ingest may be unreachable)",
                                 self._shutdown_timeout_seconds)
        for old in pending:
            with old.lock:
                old_worker = old.worker
            if old_worker is not None and old_worker is not threading.current_thread():
                old.finished.wait(max(0, deadline - time.monotonic()))
        self._prune_pending_cleanup_jobs()

    def _stop_deadline(self, job: _ProcessLifecycle) -> float:
        """When stopping must be over. A flush that ingest hasn't answered yet has used that time:
        waiting for ingest again would double how long the process takes to stop."""
        if job.flush is not None and job.flush[0].is_alive():
            return job.flush[1]
        return time.monotonic() + max(0, self._shutdown_timeout_seconds)

    def _start_flush(self) -> Callable[[], bool]:
        """Send what Struct holds, on a thread of its own, and leave Struct on. Returns what says
        whether to keep waiting: until it is sent or the shutdown time budget is spent."""
        job = self._shutdown_job
        if job is None or job.pid != os.getpid() or job.requested.is_set():
            return lambda: False  # Nothing of this process's, or shutdown sends it.
        deadline = self._stop_deadline(job)

        def remaining() -> float:
            return max(0.0, deadline - time.monotonic())

        def flush() -> None:
            if job.runtime is not None:
                # Half the time at most, so an unanswered Observation leaves some for the rest.
                _contain_logged(lambda: job.runtime.flush(remaining() / 2), site="flush.observations")
            full_app, *providers = job.providers
            for sender in (*(full_app.senders() if full_app is not None else ()), *providers):
                if sender is not None:
                    _contain_logged(functools.partial(sender.force_flush, int(remaining() * 1000)), site="flush")

        worker = threading.Thread(target=flush, name="struct-sdk-flush", daemon=True)
        job.flush = (worker, deadline)
        worker.start()
        return lambda: worker.is_alive() and time.monotonic() < deadline

    def _do_shutdown(self, job: _ProcessLifecycle) -> None:
        """Worker that calls each provider's shutdown(); each call is isolated.

        Order matches the previous behavior (logger first, tracer second) so
        any consumer that depended on relative ordering keeps working.
        Full-app additions are torn down before both.
        """
        deadline = job.deadline if job.deadline is not None else time.monotonic()
        for processor in job.pending_processors:
            _contain_logged(processor.shutdown, site="init.unattached_processor.shutdown")
        job.pending_processors.clear()
        if job.runtime is not None:
            _contain_logged(lambda: job.runtime.shutdown(deadline), site="observations.shutdown")
        full_app, meter_provider, logger_provider, tracer_provider = job.providers
        if full_app is not None:
            try:
                full_app.shutdown(max(0, int((deadline - time.monotonic()) * 1000)))
            except Exception:
                logger.debug("Full-app shutdown failed", exc_info=True)
        # The host can shut the global meter provider down itself, and a second
        # shutdown() logs a WARNING.
        if meter_provider is not None and not getattr(meter_provider, "_shutdown", False):
            try:
                meter_provider.shutdown()
            except Exception:
                logger.debug("MeterProvider shutdown failed", exc_info=True)
        if logger_provider is not None:
            try:
                logger_provider.shutdown()
            except Exception:
                logger.debug("LoggerProvider shutdown failed", exc_info=True)
        if tracer_provider is not None:
            try:
                tracer_provider.shutdown()
            except Exception:
                logger.debug("TracerProvider shutdown failed", exc_info=True)


# ---------------------------------------------------------------------------
# No-op context (when SDK not initialized)
# ---------------------------------------------------------------------------

class _NoOpContext:
    """No-op context manager / decorator when SDK is not initialized."""
    def __call__(self, fn: Any) -> Any:
        return fn
    def __enter__(self) -> "_NoOpContext":
        return self
    def __exit__(self, *args: Any) -> None:
        pass
    async def __aenter__(self) -> "_NoOpContext":
        return self
    async def __aexit__(self, *args: Any) -> None:
        pass


# ---------------------------------------------------------------------------
# Agent context — invoke_agent span (GenAI spec)
# ---------------------------------------------------------------------------

_ATTRIBUTE_SCALARS = (str, bool, int, float)
# Inherited metadata keys stamped per span, and the attribute slots left free for
# the span's own later fields (a model call's response and usage).
MAX_METADATA_KEYS = 32
METADATA_HEADROOM = 32
_INT64_MIN, _INT64_MAX = -(2**63), 2**63 - 1


def _encodable(item: Any) -> bool:
    """What OTLP's protobuf can encode: integers within signed 64 bits, and
    strings that are valid UTF-8 (a lone surrogate, as ``json.loads`` can
    produce, fails at export with an ERROR per span)."""
    if isinstance(item, str):
        try:
            item.encode("utf-8")
        except UnicodeEncodeError:
            return False
        return True
    return not isinstance(item, int) or isinstance(item, bool) or _INT64_MIN <= item <= _INT64_MAX


def _is_attribute_value(value: Any) -> TypeGuard[AttributeValue]:
    """The metadata values propagated to child spans: str, bool, int or float, or a
    list/tuple (empty, or all of one of those types). A subset of what OTel itself
    accepts (it also takes other sequences and None items); anything else is
    skipped silently and inherits the enclosing value."""
    if isinstance(value, _ATTRIBUTE_SCALARS):
        return _encodable(value)
    if isinstance(value, (list, tuple)):
        if not value:
            return True
        kind = type(value[0])
        return kind in _ATTRIBUTE_SCALARS and all(type(item) is kind and _encodable(item) for item in value)
    return False


class _MetadataSpanProcessor(SpanProcessor):
    """Stamps the enclosing agents' ``struct.metadata.*`` on each span as it
    starts, so chat, tool and the host's own spans carry them without a join
    back to ``invoke_agent``. An attribute the span already has at start wins.
    Runs inside ``start_span``, where the OTel SDK does not guard processors,
    so nothing may escape."""

    def on_start(self, span: Any, parent_context: Optional[_OtelContext] = None) -> None:
        # No scope has metadata: the common case, decided without a closure.
        # A lookup that fails falls through to stamp(), which contains it.
        try:
            if _current_metadata.get(None) is None:
                return
        except Exception:  # noqa: BLE001
            pass

        def stamp() -> None:
            metadata = _active_metadata()  # validated once, at scope entry
            if not metadata:
                return
            # A snapshot: the span's attributes are a live view.
            existing = set(span.attributes or ())
            # OTel evicts the OLDEST attribute past the span's limit, so inherited
            # keys only fill room left after the headroom.
            limit = getattr(getattr(span, "_limits", None), "max_span_attributes", None)
            budget = MAX_METADATA_KEYS if limit is None else min(
                MAX_METADATA_KEYS, limit - len(existing) - METADATA_HEADROOM)
            for key, value in metadata.items():
                if budget <= 0:
                    break
                attribute = f"struct.metadata.{key}"
                if attribute not in existing:
                    span.set_attribute(attribute, value)
                    budget -= 1

        _contain_logged(stamp, site="metadata.on_start")

    def on_end(self, span: Any) -> None:
        pass

    def shutdown(self) -> None:
        pass

    def force_flush(self, timeout_millis: int = 30000) -> bool:
        return True


class _AgentContext:
    """Creates an ``invoke_agent {name}`` span per the OTel GenAI spec."""

    def __init__(self, sdk: StructSDK, *, name: Optional[str] = None, session_id: Optional[str] = None, agent_id: Optional[str] = None, version: Optional[str] = None, metadata: Optional[Mapping[str, AgentMetadataValue]] = None):
        self._sdk = sdk
        self._name = name
        # _explicit_session_id is the CALLER-SUPPLIED value (may be None).
        # The resolved self._session_id is computed in _start_span after we can
        # read the ambient _current_session_id — this lets us inherit the
        # enclosing agent's id when the caller did not supply one, and defer the
        # "mint a fresh UUID" case until start-span time.
        self._explicit_session_id: Optional[str] = session_id
        self._session_id: str = session_id or ""  # placeholder; overwritten in _start_span
        self._agent_id = agent_id
        self._version = version
        self._metadata = metadata
        self._span: Optional[trace.Span] = None
        self._otel_token: Optional[Token[_OtelContext]] = None
        self._enter_task: Optional["asyncio.Task[Any]"] = None
        self._session_token: Optional[contextvars.Token[Optional[str]]] = None
        self._conversation_token: Optional[contextvars.Token[Optional[str]]] = None
        self._agent_span_token: Optional[contextvars.Token[Optional[trace.Span]]] = None
        self._pending_tool_token: Optional[contextvars.Token[Optional[_PendingToolCallQueue]]] = None
        self._manual_token: Optional[contextvars.Token[Optional[trace.Span]]] = None
        self._metadata_token: Optional[contextvars.Token[Optional[_MetadataFrame]]] = None
        self._metadata_frame: Optional[_MetadataFrame] = None

    def __call__(self, fn: Any) -> Any:
        """Use as decorator."""
        span_name = self._name or fn.__name__
        sdk = self._sdk
        # Preserve the CALLER-SUPPLIED value so each invocation resolves the
        # ambient session fresh (rather than baking in the UUID minted at
        # decoration time).
        explicit_session_id = self._explicit_session_id
        agent_id = self._agent_id
        version = self._version
        metadata = self._metadata

        if _is_coroutine_function(fn):
            @functools.wraps(fn)
            async def wrapper(*args: Any, **kwargs: Any) -> Any:
                async with _AgentContext(sdk, name=span_name, session_id=explicit_session_id, agent_id=agent_id, version=version, metadata=metadata):
                    return await fn(*args, **kwargs)
            return wrapper
        else:
            @functools.wraps(fn)
            def wrapper(*args: Any, **kwargs: Any) -> Any:
                with _AgentContext(sdk, name=span_name, session_id=explicit_session_id, agent_id=agent_id, version=version, metadata=metadata):
                    return fn(*args, **kwargs)
            return wrapper

    def _start_span(self) -> None:
        if not self._sdk._initialized or self._sdk._activation_cancelled or self._sdk._pid != os.getpid():
            return
        started = False
        entered = False

        def body() -> None:
            nonlocal started, entered
            agent_name = self._name or "agent"
            tracer = self._sdk.get_tracer("struct-sdk")

            # Capture the enclosing agent's session id and span BEFORE we overwrite
            # the contextvars.  These are used to:
            #   1. Detect whether this agent is a break-out (explicit, different id).
            #   2. Attach a spawned-by OTel Link if it is.
            #   3. Set struct.agent.parent_session_id for the UI affordance.
            enclosing_session_id = _current_session_id.get(None)
            enclosing_agent_span = _current_agent_span.get(None)

            # ── Resolve session_id (REVISION R1 grouping model) ──────────────
            # Resolution order:
            #   explicit caller arg  >  ambient (enclosing agent)  >  fresh UUID
            # A caller-supplied None means "inherit"; a caller-supplied value
            # that equals the enclosing id also means "inline".
            if self._explicit_session_id is not None:
                self._session_id = self._explicit_session_id
            elif enclosing_session_id is not None:
                # No explicit id → inherit the enclosing agent's session (inline).
                self._session_id = enclosing_session_id
            else:
                # No explicit id AND no ambient session → leave the run
                # SESSION-LESS (do NOT fabricate a uuid). The backend groups
                # session-less spans by trace; a per-run uuid would render each as
                # its own degenerate "session". (Spec: never fabricate
                # gen_ai.conversation.id.)
                self._session_id = ""

            # ── Break-out detection ──────────────────────────────────────────
            # Condition: caller supplied an EXPLICIT id AND it differs from the
            # enclosing agent's id AND there IS an enclosing agent span.
            # In that case this agent starts a new root trace (no OTel parent)
            # and carries a Link back to the enclosing span.
            break_out = (
                self._explicit_session_id is not None
                and enclosing_session_id is not None
                and self._explicit_session_id != enclosing_session_id
                and enclosing_agent_span is not None
            )

            # Keep the active OpenTelemetry parent so a host request and its nested
            # agents share a trace. Only an explicit change of session inside an
            # agent starts a new trace. Group turns using gen_ai.conversation.id.
            # Clear stale context at the boundary that propagated it.
            if break_out:
                # Explicit different session while nested under another Struct agent:
                # start a fresh root trace and carry a spawned-by Link to the
                # enclosing agent. This is the one deliberate re-root, and it is
                # opt-in (the caller passed an explicit, differing session_id).
                assert enclosing_agent_span is not None  # narrowing for mypy
                self._span = tracer.start_span(
                    f"invoke_agent {agent_name}",
                    kind=trace.SpanKind.INTERNAL,
                    context=_OtelContext(),  # empty context → new root trace
                    links=[trace.Link(enclosing_agent_span.get_span_context())],
                )
            else:
                self._span = tracer.start_span(
                    f"invoke_agent {agent_name}",
                    kind=trace.SpanKind.INTERNAL,
                )

            # Required
            self._span.set_attribute("gen_ai.operation.name", "invoke_agent")
            # gen_ai.provider.name is NOT set here: this layer is
            # provider-agnostic, and a framework name ("struct") isn't a
            # provider. The first child inference call stamps the real one via
            # propagate_provider_to_parent (write-once, best knowledge).
            # Conditionally required
            self._span.set_attribute("gen_ai.agent.name", agent_name)
            # gen_ai.agent.id is the stable agent-definition identifier per the
            # OTel GenAI spec — not a per-invocation value. Only set it when the
            # caller supplies one.
            if self._agent_id:
                self._span.set_attribute("gen_ai.agent.id", self._agent_id)
            if self._version:
                self._span.set_attribute("gen_ai.agent.version", self._version)
            # gen_ai.conversation.id is the spec-blessed name; we drop the
            # redundant session.id. Omitted when session-less (never fabricated).
            if self._session_id:
                self._span.set_attribute("gen_ai.conversation.id", self._session_id)
            # Link to the outer agent's session, if we're nested under one.
            # For break-out agents: the parent is the enclosing agent.
            # For inline nested agents: parent is the same session (same id).
            # ``struct.agent.parent_session_id`` is a SPAWNED-BY marker — set it
            # ONLY when this agent broke out into its own root session. For an
            # inline subagent (same session as the enclosing agent) the parent
            # relationship is already encoded by the OTel span tree
            # (ParentSpanId), so stamping parent_session_id = own-session-id would
            # be self-referential noise. Structure comes from the tree/Link, not
            # this attr (Link-canonical decision).
            if break_out:
                # parent_session_id is the spawner's session (enclosing_session_id).
                # break_out=True implies enclosing_session_id is not None (see condition above).
                assert enclosing_session_id is not None
                self._span.set_attribute("struct.agent.parent_session_id", enclosing_session_id)
            elif enclosing_session_id is not None and enclosing_session_id != self._session_id:
                # Legacy path: enclosing session exists with a DIFFERENT id but no
                # enclosing span (break_out was False). Records the cross-session
                # parent. Same-session inline subagents fall through with nothing.
                self._span.set_attribute("struct.agent.parent_session_id", enclosing_session_id)
            # Custom metadata, snapshotted once (lists become tuples: a caller's
            # list may change after the scope starts) and validated once, for
            # this span and its children alike. Values OTel can't store (None
            # included) are dropped, so they inherit the enclosing value.
            own: dict[str, AttributeValue] = {}
            for key, supplied in (self._metadata or {}).items():
                snapshot = tuple(supplied) if isinstance(supplied, list) else supplied
                if isinstance(key, str) and _encodable(key) and _is_attribute_value(snapshot):
                    own[key] = snapshot
            for key, value in own.items():
                self._span.set_attribute(f"struct.metadata.{key}", value)

            # Make this the current OTel span so children (incl. customer raw
            # spans) nest under it. Detach is TASK-SAFE on exit (see
            # _detach_current_span) — never the foreign-task detach that logged
            # "Failed to detach context".
            self._otel_token, self._enter_task = _attach_current_span(self._span)
            entered = True
            # Set context vars so child spans inherit session context. A
            # session-less run propagates None (not ""), so descendants stay
            # session-less rather than inheriting an empty string.
            self._session_token = _current_session_id.set(self._session_id or None)
            self._conversation_token = _current_conversation_id.set(self._session_id or None)
            self._agent_span_token = _current_agent_span.set(self._span)
            # Fresh pending-tool-calls dict scoped to this agent run, so tool_use
            # ids from an outer agent cannot leak in or out.
            self._pending_tool_token = _pending_tool_calls.set(_PendingToolCallQueue())
            # Signal to the LangChain handler that a manual struct.agent() owns
            # this scope. The handler will suppress its own invoke_agent span for
            # the same top-level chain (parent_run_id is None) and parent its
            # children under this span instead.
            self._manual_token = _manual_agent_active.set(self._span)
            if self._metadata:
                # Every span started inside this scope gets the merged metadata
                # (the span above got the enclosing scope's from the processor,
                # then its own keys on top).
                # Linked to the nearest OPEN scope: closed frames never pile up.
                self._metadata_frame = _MetadataFrame(own, _compacted(_current_metadata.get(None)))
                self._metadata_token = _current_metadata.set(self._metadata_frame)
            started = True

        _safe(body, site="agent.start_span")
        if not started:
            # body() raised partway. Roll back any partial state so __exit__ /
            # _end_span see a clean "no telemetry" view: tokens are reset
            # best-effort, the OTel context stack is popped if it was pushed,
            # the span is ended if it was started, and references are dropped.
            if self._metadata_frame is not None:
                self._metadata_frame.closed = True
                self._metadata_frame = None
            metadata_tok = self._metadata_token
            if metadata_tok is not None:
                _safe(lambda: _current_metadata.reset(metadata_tok),
                      site="agent.start_span.reset_metadata")
                self._metadata_token = None
            manual_tok = self._manual_token
            if manual_tok is not None:
                _safe(lambda: _manual_agent_active.reset(manual_tok),
                      site="agent.start_span.reset_manual")
                self._manual_token = None
            pending_tok = self._pending_tool_token
            if pending_tok is not None:
                _safe(lambda: _pending_tool_calls.reset(pending_tok),
                      site="agent.start_span.reset_pending_tool")
                self._pending_tool_token = None
            agent_tok = self._agent_span_token
            if agent_tok is not None:
                _safe(lambda: _current_agent_span.reset(agent_tok),
                      site="agent.start_span.reset_agent_span")
                self._agent_span_token = None
            conv_tok = self._conversation_token
            if conv_tok is not None:
                _safe(lambda: _current_conversation_id.reset(conv_tok),
                      site="agent.start_span.reset_conversation")
                self._conversation_token = None
            session_tok = self._session_token
            if session_tok is not None:
                _safe(lambda: _current_session_id.reset(session_tok),
                      site="agent.start_span.reset_session")
                self._session_token = None
            # Detach the OTel context (task-safe) if we attached.
            if entered and self._otel_token is not None:
                _safe(lambda: _detach_current_span(self._otel_token, self._enter_task),
                      site="agent.start_span.rollback_detach")
            self._otel_token = None
            # Then end the span so it isn't leaked unended.
            span = self._span
            if span is not None:
                _safe(span.end, site="agent.start_span.rollback_span_end")
            self._span = None

    def _end_span(self, exc_val: Any = None) -> None:
        # Contextvar resets must always run — they're cheap, can't fault on the
        # span, and leaving them set leaks session context into the caller.
        frame, self._metadata_frame = self._metadata_frame, None
        if frame is not None:
            frame.closed = True  # stops applying even where the reset can't run
        metadata_tok, self._metadata_token = self._metadata_token, None
        if metadata_tok is not None:
            # Only while this scope is still the head: when scopes close out of
            # order on one task (async generators), resetting would discard a
            # still-open inner scope; compaction skips this closed frame instead.
            _safe(lambda: _current_metadata.reset(metadata_tok)
                  if _current_metadata.get(None) is frame else None,
                  site="agent.end_span.reset_metadata")
        manual_tok, self._manual_token = self._manual_token, None
        if manual_tok is not None:
            _safe(lambda: _manual_agent_active.reset(manual_tok),
                  site="agent.exit.manual_reset")
        pending_tok, self._pending_tool_token = self._pending_tool_token, None
        if pending_tok is not None:
            _safe(lambda: _pending_tool_calls.reset(pending_tok),
                  site="agent.end_span.reset_pending_tool")
        agent_tok, self._agent_span_token = self._agent_span_token, None
        if agent_tok is not None:
            _safe(lambda: _current_agent_span.reset(agent_tok),
                  site="agent.end_span.reset_agent_span")
        session_tok, self._session_token = self._session_token, None
        if session_tok is not None:
            _safe(lambda: _current_session_id.reset(session_tok),
                  site="agent.end_span.reset_session")
        conv_tok, self._conversation_token = self._conversation_token, None
        if conv_tok is not None:
            _safe(lambda: _current_conversation_id.reset(conv_tok),
                  site="agent.end_span.reset_conversation")
        span, self._span = self._span, None
        if span is not None:
            if exc_val:
                _record_span_error(span, exc_val, self._sdk, "agent.end_span")
            else:
                _safe(lambda: span.set_status(StatusCode.OK),
                      site="agent.end_span.set_ok")
            _safe(span.end, site="agent.end_span.end")
        token, self._otel_token = self._otel_token, None
        if token is not None:
            _safe(lambda: _detach_current_span(token, self._enter_task),
                  site="agent.end_span.detach")

    def __enter__(self) -> "_AgentContext":
        self._start_span()
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        self._end_span(exc_val)

    async def __aenter__(self) -> "_AgentContext":
        self._start_span()
        return self

    async def __aexit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        self._end_span(exc_val)

    @property
    def session_id(self) -> str:
        return self._session_id


# ---------------------------------------------------------------------------
# Tool context — execute_tool span (GenAI spec)
# ---------------------------------------------------------------------------

def _safe_probe(obj: Any, key: str) -> Any:
    """Read one key/attribute from untrusted host data, isolating the
    read in its own try — a throwing property/getter on ONE key must
    never mask a readable value on a SIBLING key (each supported alias
    is probed independently by callers). Mirrors TS ``safeProbe`` —
    keep in lockstep."""
    try:
        if isinstance(obj, dict):
            return obj.get(key)
        return getattr(obj, key, None)
    except Exception:
        return None


def _tool_result_signals_error(result: Any) -> bool:
    """Whether a tool's RETURN VALUE signals in-band failure (MCP
    CallToolResult.isError / Anthropic tool_result.is_error). Strictly
    boolean ``True`` on the top-level object — truthy strings/numbers
    and nested flags do not trigger (host data is untrusted; be
    conservative). Each alias is probed independently so a hostile
    getter on one cannot mask the other. Mirrors TS
    ``toolResultSignalsError`` — keep in lockstep."""
    return (
        _safe_probe(result, "is_error") is True
        or _safe_probe(result, "isError") is True
    )


def _tool_error_status_message(result: Any) -> str:
    """Short status message from an error result's content, else fixed.

    TOTAL FUNCTION: never raises and does bounded work. It is called on
    the host's success path (``_note_result``), so a hostile collection —
    a ``list`` subclass with a throwing/infinite ``__iter__``, a ``str``
    subclass with throwing slicing — must neither escape into the host
    call nor prevent the caller from setting span status. Two layers:
    per-key ``_safe_probe`` isolation (one hostile item cannot mask a
    later readable one) INSIDE a whole-body catch (iteration/slicing
    machinery itself is untrusted), with traversal capped at the first
    20 items. Mirrors TS ``toolErrorStatusMessage`` — keep in lockstep."""
    try:
        content = _safe_probe(result, "content")
        if isinstance(content, str) and content:
            return str(content)[:256]
        if isinstance(content, list):
            for i, item in enumerate(content):
                if i >= 20:
                    break
                text = _safe_probe(item, "text")
                if isinstance(text, str) and text:
                    return str(text)[:256]
    except Exception:
        pass
    return "tool returned is_error=true"


# When a Struct execute_tool span also records an integration call (e.g. MCP),
# the integration stores that call's outcome on the span, as private fields (state
# on the object Struct created): the call's exception, or True for a failed
# result, and the function that records it. A struct.tool() scope's exit runs
# that function unless a different exception ends the scope, so the span's
# status is set once: OpenTelemetry 1.46.0 keeps the first ERROR description.
_INNER_OUTCOME = "_struct_inner_outcome"
_INNER_RECORD = "_struct_inner_record"
_NO_INNER_OUTCOME = object()


def _record_inner_outcome(span: Any, outcome: Any, record: Callable[[], object]) -> None:
    """Mark ``span``'s outcome as set by an inner call: its exception, or True, and
    ``record``, which the enclosing scope's exit runs to write that outcome."""
    setattr(span, _INNER_OUTCOME, outcome)
    setattr(span, _INNER_RECORD, record)


def _inner_outcome(span: Any) -> Any:
    try:
        return getattr(span, _INNER_OUTCOME, _NO_INNER_OUTCOME)
    except Exception:  # noqa: BLE001
        return _NO_INNER_OUTCOME


def _run_inner_record(span: Any) -> None:
    record = getattr(span, _INNER_RECORD, None)
    if record is not None:
        _contain_logged(record, site="tool.end_span.inner_outcome")


class _ToolContext:
    """Creates an ``execute_tool {name}`` span per the OTel GenAI spec."""

    def __init__(self, sdk: StructSDK, *, name: Optional[str] = None, tool_call_id: Optional[str] = None):
        self._sdk = sdk
        self._name = name
        self._tool_call_id = tool_call_id
        self._span: Optional[trace.Span] = None
        self._otel_token: Optional[Token[_OtelContext]] = None
        self._enter_task: Optional["asyncio.Task[Any]"] = None
        self._result: Any = None
        self._result_is_error: bool = False
        self._result_error_message: str = ""

    def __call__(self, fn: Any) -> Any:
        """Use as decorator. Captures function args and return value."""
        tool_name = self._name or fn.__name__
        sdk = self._sdk
        tool_call_id = self._tool_call_id

        if _is_coroutine_function(fn):
            @functools.wraps(fn)
            async def wrapper(*args: Any, **kwargs: Any) -> Any:
                async with _ToolContext(sdk, name=tool_name, tool_call_id=tool_call_id) as ctx:
                    # Capture arguments (opt-in)
                    if sdk.capture_content and kwargs:
                        ctx._set_arguments(kwargs)
                    result = await fn(*args, **kwargs)
                    # Record result: failure-flag detection always runs; the
                    # result attribute capture stays behind capture_content.
                    ctx._note_result(result)
                    return result
            return wrapper
        else:
            @functools.wraps(fn)
            def wrapper(*args: Any, **kwargs: Any) -> Any:
                with _ToolContext(sdk, name=tool_name, tool_call_id=tool_call_id) as ctx:
                    if sdk.capture_content and kwargs:
                        ctx._set_arguments(kwargs)
                    result = fn(*args, **kwargs)
                    ctx._note_result(result)
                    return result
            return wrapper

    def _start_span(self) -> None:
        if not self._sdk._initialized or self._sdk._activation_cancelled or self._sdk._pid != os.getpid():
            return
        started = False
        entered = False

        def body() -> None:
            nonlocal started, entered
            tool_name = self._name or "tool"
            tracer = self._sdk.get_tracer("struct-sdk")
            self._span = tracer.start_span(
                f"execute_tool {tool_name}",
                kind=trace.SpanKind.INTERNAL,
            )
            # Required
            self._span.set_attribute("gen_ai.operation.name", "execute_tool")
            # No gen_ai.provider.name: the spec's execute_tool span does not
            # define that attribute.
            # Recommended
            self._span.set_attribute("gen_ai.tool.name", tool_name)
            # Auto-link to the originating tool_use.id from the preceding chat
            # response if the caller didn't pass one explicitly.  Explicit
            # tool_call_id= always wins — pop from the pending queue only when
            # the caller left it unset.
            if self._tool_call_id is None:
                pending = _pending_tool_calls.get()
                if pending is not None:
                    self._tool_call_id = pending.consume(tool_name)
            if self._tool_call_id:
                self._span.set_attribute("gen_ai.tool.call.id", self._tool_call_id)
            # Propagate session context
            session_id = _current_session_id.get(None)
            if session_id:
                self._span.set_attribute("gen_ai.conversation.id", session_id)

            # Current OTel span for children; task-safe detach on exit.
            self._otel_token, self._enter_task = _attach_current_span(self._span)
            entered = True
            started = True

        _safe(body, site="tool.start_span")
        if not started:
            # Body raised partway. Detach (task-safe) if attached, end the span if
            # started, then drop references so _end_span sees a clean view.
            if entered and self._otel_token is not None:
                _safe(lambda: _detach_current_span(self._otel_token, self._enter_task),
                      site="tool.start_span.rollback_detach")
            self._otel_token = None
            span = self._span
            if span is not None:
                _safe(span.end, site="tool.start_span.rollback_span_end")
            self._span = None

    def _end_span(self, exc_val: Any = None) -> None:
        span, self._span = self._span, None
        if span is not None:
            inner = _inner_outcome(span)
            if exc_val and exc_val is inner:
                _run_inner_record(span)  # the inner call's exception: its code and status
            elif exc_val:
                _record_span_error(span, exc_val, self._sdk, "tool.end_span")
            elif self._result_is_error:
                _safe(lambda: span.set_attribute("error.type", "tool_error"),
                      site="tool.end_span.tool_error_type")
                _safe(lambda: span.set_status(StatusCode.ERROR, self._result_error_message),
                      site="tool.end_span.tool_error_status")
            elif inner is not _NO_INNER_OUTCOME:
                _run_inner_record(span)  # the inner call failed; its ERROR, not OK
            else:
                _safe(lambda: span.set_status(StatusCode.OK),
                      site="tool.end_span.set_ok")
            _safe(span.end, site="tool.end_span.end")
        token, self._otel_token = self._otel_token, None
        if token is not None:
            _safe(lambda: _detach_current_span(token, self._enter_task),
                  site="tool.end_span.detach")

    def _set_arguments(self, kwargs: dict) -> None:
        """Set tool call arguments (opt-in)."""
        if self._span:
            try:
                self._span.set_attribute("gen_ai.tool.call.arguments", json.dumps(kwargs, default=str)[:8192])
            except Exception:
                pass

    def _set_result(self, result: Any) -> None:
        """Set tool call result (opt-in)."""
        if self._span:
            try:
                self._span.set_attribute("gen_ai.tool.call.result", json.dumps(result, default=str)[:8192])
            except Exception:
                pass

    def _note_result(self, result: Any) -> None:
        """Record the tool's return value. Failure-flag detection runs
        ALWAYS (a boolean classification is not content), but the status
        MESSAGE is content placed on a SPAN — it follows the span-content
        routing gate ``emit_span_content``, not merely "any capture on":
        under EVENT_ONLY content routes to log events, so
        span text gets the fixed literal. Mirrors TS ``tool()``'s
        emitSpanContent gate — keep in lockstep.

        Deliberate class boundary: ``gen_ai.tool.call.result`` /
        ``.arguments`` below stay gated on ``capture_content`` — tool
        spans have NO log-event equivalent for arguments/results (the
        GenAI message events cover chat messages only), so the span
        attribute is the sanctioned tool-content channel in every
        non-NONE mode, and the platform UI reads it from there."""
        if result is None:
            return
        if _tool_result_signals_error(result):
            self._result_is_error = True
            self._result_error_message = (
                _tool_error_status_message(result)
                if self._sdk.emit_span_content
                else "tool returned is_error=true"
            )
        if self._sdk.capture_content:
            self._set_result(result)

    def __enter__(self) -> "_ToolContext":
        self._start_span()
        return self

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        self._end_span(exc_val)

    async def __aenter__(self) -> "_ToolContext":
        self._start_span()
        return self

    async def __aexit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        self._end_span(exc_val)
