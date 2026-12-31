"""MCP client auto-instrumentation — OTel MCP and GenAI semantic conventions.

Patches ``mcp.client.session.ClientSession.call_tool`` at the class level (the
method every MCP client path reaches: direct sessions, ``ClientSessionGroup``,
mcp 2.x's ``Client``, the OpenAI Agents SDK's MCP servers).

Each tool call is one ``tools/call {tool}`` CLIENT span carrying
``mcp.method.name``, ``gen_ai.operation.name = "execute_tool"`` (MCP tool calls
are GenAI tool executions), ``gen_ai.tool.name``, the request's
``jsonrpc.request.id``, the enclosing session's
``gen_ai.conversation.id``, a queued ``gen_ai.tool.call.id``, and
the arguments and result in every content mode but ``none``. Failures follow
the MCP conventions: a JSON-RPC error sets ``error.type`` and
``rpc.response.status_code`` to its code and the status to its message; a
transport failure sets ``error.type`` to the exception class; a result with
``isError`` set is ``error.type = "tool_error"``.

The span's trace context is injected into the request's ``params._meta``
(SEP-414) with the configured OpenTelemetry propagators, so an instrumented
MCP server continues the caller's trace. Keys the caller already put in
``meta`` win, and the caller's dict is never mutated. mcp before 1.19 has no
``meta`` parameter: those calls get the span and no propagation. mcp 2.x's
network transports inject context again from MCP's own ``MCP send`` span,
which nests under Struct's span (same trace).

Owner per span: when a Struct ``execute_tool`` span is current and has no MCP
call yet (``struct.tool()``), the MCP conventions say not to add a second span;
that span gets the MCP attributes and the call's outcome (``error.type``,
``rpc.response.status_code``, status) and is propagated instead. The outcome
is handed to the span (``core._record_inner_outcome``) and the scope's exit
records it, unless a different exception ends the scope: the span's status is
set once, as OpenTelemetry 1.46.0 keeps the first ERROR description. mcp 2.x also creates its own ``MCP send ...`` transport span (through
the global tracer provider); it nests under Struct's span.

Auto-applied by ``struct.init()`` when the ``mcp`` package is installed.
"""

from __future__ import annotations

import contextlib
import functools
import inspect
import json
from contextvars import ContextVar
from typing import TYPE_CHECKING, Any, Generator, Optional

from opentelemetry import propagate, trace
from opentelemetry.trace import StatusCode

from struct_sdk._genai_content import (
    _contain,
    drive_instrumented_call_async,
    guarded_client_span,
    record_span_error,
    span_error_description,
)
from struct_sdk._logging import own_logger

if TYPE_CHECKING:
    from struct_sdk.core import StructSDK

logger = own_logger("struct_sdk.mcp")

_TRACER_NAME = "struct-sdk-mcp"
_METHOD = "tools/call"
# 8 KiB of JSON, like struct.tool()'s arguments and result.
_MAX_TOOL_CONTENT = 8192
_request_id_wrappers: list[tuple[Any, str, Any]] = []


class _Call:
    """A tool call under way: its span, what it asks for, and what the last attempt at
    it did. The last two are an MCP 2 dispatcher, the tool's name and the arguments.
    All three are None once the call has ended."""

    def __init__(self, span: trace.Span, session: Any, name: Any, arguments: Any) -> None:
        self.span: Optional[trace.Span] = span
        self.asked: Any = getattr(session, "_dispatcher", None), name, {} if arguments is None else arguments
        self.attempt: Any = None


# The tool call under way in this context, for the request id MCP 2 gives it.
_call: ContextVar[Optional[_Call]] = ContextVar("struct_mcp_call", default=None)
# Whether the request MCP 2 is about to dispatch in process is an attempt at that call.
_in_process: ContextVar[bool] = ContextVar("struct_mcp_in_process", default=False)


def patch(sdk: StructSDK) -> None:
    """Patch ``ClientSession.call_tool``. Raises ImportError if mcp is not installed."""
    from mcp.client.session import ClientSession

    current = ClientSession.__dict__.get("call_tool")
    if current is None or getattr(current, "__struct_wrapped__", False):
        return
    ClientSession.call_tool = _wrap_call_tool(  # type: ignore[method-assign]
        current, sdk.get_tracer(_TRACER_NAME), sdk, accepts_meta=_accepts_meta(current)
    )
    _patch_mcp2_request_ids()


def _record_allocated_request_id(request_id: Any) -> None:
    """Put the id of this context's tool call on its span. The last attempt's stays."""
    call = _call.get()
    if call is None or call.span is None or not call.span.is_recording():
        return
    if isinstance(request_id, (str, int)) and not isinstance(request_id, bool):
        call.span.set_attribute("jsonrpc.request.id", str(request_id))


def _is_attempt(dispatcher: Any, params: Any) -> bool:
    """Whether a ``tools/call`` request is an attempt at this context's tool call.

    The first one counts whatever it asks for, because client middleware (mcp 2.4.0)
    can change the arguments. After it, only one with the same tool and arguments does.
    Middleware can also make other calls, and an in-process server's tool, which runs
    in this context, can pass the call on to another server.
    """
    call = _call.get()
    if call is None or call.span is None:
        return False
    asked = dispatcher, params["name"], params.get("arguments") or {}
    if call.attempt is not None and asked not in (call.attempt, call.asked):
        return False
    call.attempt = asked
    return True


def _patch_mcp2_request_ids() -> None:
    """Observe the id MCP 2 gives each tool call, without predicting or changing it.

    A network dispatcher writes the id on the call's JSON-RPC message. The
    in-process one sends no message: it makes a context with the id. Other
    requests sent during the call, such as a ``tools/list``, have ids of their own.
    """
    try:
        from mcp.shared.direct_dispatcher import DirectDispatcher
        from mcp.shared.jsonrpc_dispatcher import JSONRPCDispatcher
    except ImportError:  # MCP 1.x has a session-local counter instead.
        return

    def on_write(dispatcher: Any, message: Any, *_args: Any, **_kwargs: Any) -> None:
        if getattr(message, "method", None) == _METHOD and _is_attempt(dispatcher, message.params):
            _record_allocated_request_id(message.id)

    def on_send(dispatcher: Any, method: Any, params: Any = None, *_args: Any, **_kwargs: Any) -> None:
        _in_process.set(method == _METHOD and _is_attempt(dispatcher, params))

    def on_make_context(
        _dispatcher: Any, _on_progress: Any = None, request_id: Any = None, *_args: Any, **_kwargs: Any
    ) -> None:
        if _in_process.get():
            _in_process.set(False)  # the server handles the request in this context, and can send its own
            _record_allocated_request_id(request_id)

    _observe(JSONRPCDispatcher, "_write", on_write)
    _observe(DirectDispatcher, "send_raw_request", on_send)
    _observe(DirectDispatcher, "_make_context", on_make_context)


def _observe(owner: Any, name: str, observer: Any) -> None:
    """Show ``observer`` each ``owner.name`` call, then make the call as it was."""
    original = getattr(owner, name, None)
    if original is None:
        logger.debug("mcp has no %s.%s to read request ids from", owner.__name__, name)
        return

    @functools.wraps(original)
    def observed(self: Any, *args: Any, **kwargs: Any) -> Any:
        _contain(lambda: observer(self, *args, **kwargs), site=f"mcp.request_id.{name}")
        return original(self, *args, **kwargs)

    setattr(owner, name, observed)
    _request_id_wrappers.append((owner, name, original))


@contextlib.contextmanager
def _recording_request_id(
    span: trace.Span, session: Any, name: Any, arguments: Any
) -> Generator[None, None, None]:
    """``span`` gets the request id of the tool call made in this block."""
    call = _Call(span, session, name, arguments)
    token = _call.set(call)

    def end() -> None:
        # A task started during the call keeps its context. What it sends later isn't the call.
        call.span = call.asked = call.attempt = None
        _call.reset(token)  # another context refuses this, and can finalize an abandoned call
        _in_process.set(False)

    try:
        yield
    finally:
        _contain(end, site="mcp.request_id.end")


def _accepts_meta(call_tool: Any) -> bool:
    """Whether ``call_tool`` takes ``meta`` (mcp 1.19+). Decided once, at patch
    time: passing it to an older version would raise before the call runs."""
    try:
        params = inspect.signature(call_tool).parameters
    except (TypeError, ValueError):
        return False
    return "meta" in params or any(p.kind is inspect.Parameter.VAR_KEYWORD for p in params.values())


def unpatch() -> None:
    """Restore the original ``ClientSession.call_tool``. Primarily for tests."""
    while _request_id_wrappers:
        owner, name, original = _request_id_wrappers.pop()
        setattr(owner, name, original)
    try:
        from mcp.client.session import ClientSession
    except ImportError:
        return
    current = ClientSession.__dict__.get("call_tool")
    if getattr(current, "__struct_wrapped__", False):
        ClientSession.call_tool = current.__struct_original__  # type: ignore[method-assign, union-attr]  # ty: ignore[missing-union-attribute]


def _wrap_call_tool(original: Any, tracer: trace.Tracer, sdk: StructSDK, *, accepts_meta: bool = True) -> Any:
    # Host-boundary mechanics (prime / error-forward / complete, each
    # BaseException-contained) live in the shared driver.
    @functools.wraps(original)
    async def call_tool(*args: Any, **kwargs: Any) -> Any:
        return await drive_instrumented_call_async(
            lambda: _call_tool_telemetry(original, args, kwargs, tracer, sdk, accepts_meta),
            original,
            args,
            kwargs,
            site="mcp.call_tool",
        )

    call_tool.__struct_wrapped__ = True  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    call_tool.__struct_original__ = original  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]
    return call_tool


def _call_tool_telemetry(
    f: Any, args: tuple, kwargs: dict, tracer: trace.Tracer, sdk: StructSDK, accepts_meta: bool = True
) -> Generator:
    """Telemetry around one ``call_tool``. ``f, args, kwargs = yield`` marks the
    host call; ``kwargs`` may carry the injected ``meta``."""
    from struct_sdk.core import _record_inner_outcome, _safe, _tool_result_signals_error

    # call_tool(self, name, arguments=None, ...); ``meta`` is keyword-only.
    session = args[0] if args else None
    name = _string(args[1] if len(args) > 1 else kwargs.get("name"))
    arguments = args[2] if len(args) > 2 else kwargs.get("arguments")

    def propagated(target: trace.Span) -> dict:
        return _with_trace_context(kwargs, target) if accepts_meta else kwargs

    outer = _enclosing_tool_span()
    if outer is not None:
        def enrich() -> None:
            outer.set_attribute("mcp.method.name", _METHOD)
            if name and not (getattr(outer, "attributes", None) or {}).get("gen_ai.tool.name"):
                outer.set_attribute("gen_ai.tool.name", name)
            _set_request_id(outer, session)

        _safe(enrich, site="mcp.call_tool.enrich")
        try:
            with _recording_request_id(outer, session, name, arguments):
                result = yield f, args, propagated(outer)
        except Exception as e:
            exc = e  # ``except ... as e`` unbinds ``e`` before the closure runs

            def record_failure() -> None:
                # Read now: the caller can change the error before the scope ends.
                code, description = _error_outcome(exc, sdk)
                if code is not None:
                    outer.set_attribute("rpc.response.status_code", str(code))
                _record_inner_outcome(outer, exc, lambda: _write_error(outer, exc, sdk, code, description))

            # On the host's error path, and stringifying a hostile exception
            # can raise anything: ``_contain``, not ``_safe``.
            _contain(record_failure, site="mcp.call_tool.outer_error")
            raise

        def outcome() -> None:
            if _tool_result_signals_error(result):
                message = _tool_error_message(sdk, result)  # the result is the caller's to change
                _record_inner_outcome(outer, True, lambda: _mark_tool_error(outer, message))

        _safe(outcome, site="mcp.call_tool.outer_result")
        return result  # noqa: B901

    with guarded_client_span(tracer, f"{_METHOD} {name}" if name else _METHOD) as span:
        if span is None:
            result = yield f, args, kwargs
            return result  # noqa: B901

        _safe(lambda: _set_request_attrs(span, sdk, name, arguments, session), site="mcp.call_tool.request_attrs")
        try:
            with _recording_request_id(span, session, name, arguments):
                result = yield f, args, propagated(span)
        except Exception as e:
            # Snapshot outside the lambdas (``except ... as e`` unbinds ``e``).
            # These run on the host's error path, and stringifying a hostile
            # exception can raise anything: ``_contain``, not ``_safe``.
            exc = e
            _contain(lambda: _record_error(span, exc, sdk), site="mcp.call_tool.error")
            raise
        _safe(lambda: _record_result(span, sdk, result), site="mcp.call_tool.result")
        return result  # noqa: B901


def _string(value: Any) -> Optional[str]:
    return value if isinstance(value, str) and value else None


def _enclosing_tool_span() -> Optional[trace.Span]:
    """The current span when it is a Struct ``execute_tool`` span that has not
    yet recorded an MCP call; spans from other tracers are never written to."""
    span = trace.get_current_span()
    try:
        if not span.is_recording():
            return None
        scope = getattr(span, "instrumentation_scope", None)
        # Only the manual tool scope participates in the outcome hand-off.
        # Framework processors finalize their own spans with different rules.
        if getattr(scope, "name", None) != "struct-sdk":
            return None
        attributes = getattr(span, "attributes", None) or {}
        if attributes.get("gen_ai.operation.name") != "execute_tool" or "mcp.method.name" in attributes:
            return None
    except Exception:  # noqa: BLE001 — detection must never fault the call
        return None
    return span


def _with_trace_context(kwargs: dict, span: trace.Span) -> dict:
    """``kwargs`` with the span's trace context merged into ``meta``.

    A caller's own keys win and their dict is copied, never mutated. ``meta``
    that is not a dict is left alone.
    """
    from struct_sdk.core import _safe

    meta = kwargs.get("meta")
    if meta is not None and not isinstance(meta, dict):
        return kwargs
    carrier: dict[str, str] = {}
    _safe(
        lambda: propagate.inject(carrier, context=trace.set_span_in_context(span)),
        site="mcp.call_tool.inject",
    )
    if not carrier:
        return kwargs
    merged = dict(meta or {})
    for key, value in carrier.items():
        merged.setdefault(key, value)
    return {**kwargs, "meta": merged}


def _set_request_id(span: trace.Span, session: Any) -> None:
    """``jsonrpc.request.id`` of the request this call is about to send.

    mcp 1.x allocates it from the session's counter inside ``send_request``,
    which ``call_tool`` reaches before its first suspension (1.0 to 1.28), and
    the driver starts the call right after this runs: no other task can take
    the id in between. MCP 2.x ids are observed at their allocation boundaries
    by ``_patch_mcp2_request_ids`` instead.
    """
    try:
        from mcp.shared.session import BaseSession
    except ImportError:  # mcp 2.x
        return
    if not isinstance(session, BaseSession):
        return
    request_id = getattr(session, "_request_id", None)
    if isinstance(request_id, int) and not isinstance(request_id, bool):
        span.set_attribute("jsonrpc.request.id", str(request_id))


def _set_request_attrs(
    span: trace.Span, sdk: StructSDK, name: Optional[str], arguments: Any, session: Any = None
) -> None:
    from struct_sdk.core import _current_session_id, _pending_tool_calls

    span.set_attribute("mcp.method.name", _METHOD)
    span.set_attribute("gen_ai.operation.name", "execute_tool")
    _set_request_id(span, session)
    if name:
        span.set_attribute("gen_ai.tool.name", name)
        pending = _pending_tool_calls.get()
        call_id = pending.consume(name) if pending is not None else None
        if call_id:
            span.set_attribute("gen_ai.tool.call.id", call_id)
    session_id = _current_session_id.get(None)
    if session_id:
        span.set_attribute("gen_ai.conversation.id", session_id)
    if sdk.capture_content and arguments is not None:
        span.set_attribute(
            "gen_ai.tool.call.arguments", json.dumps(arguments, default=str)[:_MAX_TOOL_CONTENT]
        )


def _record_result(span: trace.Span, sdk: StructSDK, result: Any) -> None:
    if sdk.capture_content and result is not None:
        span.set_attribute("gen_ai.tool.call.result", _serialize(result)[:_MAX_TOOL_CONTENT])
    if not _record_tool_error(span, sdk, result):
        span.set_status(StatusCode.OK)


def _record_tool_error(span: trace.Span, sdk: StructSDK, result: Any) -> bool:
    """Mark ``span`` as a tool error when ``result`` has ``isError`` set."""
    from struct_sdk.core import _tool_result_signals_error

    if not _tool_result_signals_error(result):
        return False
    _mark_tool_error(span, _tool_error_message(sdk, result))
    return True


def _tool_error_message(sdk: StructSDK, result: Any) -> str:
    """The status description for an error result. It is content on a span (the
    tool's error text): only the span-content modes carry it, as for struct.tool()."""
    from struct_sdk.core import _tool_error_status_message

    return _tool_error_status_message(result) if sdk.emit_span_content else "tool returned is_error=true"


def _mark_tool_error(span: trace.Span, message: str) -> None:
    span.set_attribute("error.type", "tool_error")
    span.set_status(StatusCode.ERROR, message)


def _record_error(span: trace.Span, exc: BaseException, sdk: Any) -> None:
    """A failed call: a JSON-RPC error's code as ``error.type``, else the exception's type.
    Its text (the server's error message, the exception's message and stack trace) reaches
    the span only in span-content modes: it can quote the tool's arguments."""
    _write_error(span, exc, sdk, *_error_outcome(exc, sdk))


def _error_outcome(exc: BaseException, sdk: Any) -> tuple[Optional[int], Optional[str]]:
    """A JSON-RPC error's code and status description, else (None, None)."""
    code = getattr(getattr(exc, "error", None), "code", None)
    if not isinstance(code, int) or isinstance(code, bool):
        return None, None
    message = getattr(getattr(exc, "error", None), "message", None)
    return code, span_error_description(sdk, message, str(code)) if isinstance(message, str) else None


def _write_error(
    span: trace.Span, exc: BaseException, sdk: Any, code: Optional[int], description: Optional[str]
) -> None:
    if code is not None:
        span.set_attribute("rpc.response.status_code", str(code))
        record_span_error(span, exc, sdk, "mcp.error", error_type=str(code), description=description)
    else:
        record_span_error(span, exc, sdk, "mcp.error")


def _serialize(result: Any) -> str:
    dump = getattr(result, "model_dump", None)
    if callable(dump):
        try:
            return json.dumps(dump(mode="json", by_alias=True, exclude_none=True), default=str)
        except Exception:  # noqa: BLE001 — fall back to the generic form
            pass
    return json.dumps(result, default=str)
