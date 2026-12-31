"""CrewAI auto-instrumentation — OTel GenAI semantic conventions.

Wraps ``CrewAIEventsBus.emit``, the one method every CrewAI crew, agent, model
and tool event goes through, and reads each event after CrewAI has stamped its
ids. Struct maps four scopes:

- ``CrewKickoffStarted`` .. ``CrewKickoffCompleted``/``Failed`` ->
  ``invoke_agent {crew name}`` (INTERNAL).
- ``AgentExecutionStarted`` .. ``Completed``/``Error`` -> ``invoke_agent {role}``,
  named by the role as configured (CrewAI interpolates kickoff inputs into the
  role and goal; the resolved goal is content).
- ``LLMCallStarted`` .. ``LLMCallCompleted``/``Failed`` -> ``chat {model}``
  (CLIENT): model and settings from the event (falling back to the LLM), the
  provider from CrewAI's provider class (``crewai.llms.providers.<name>``; the
  configured provider for its OpenAI-compatible adapter, Vertex AI or the
  Gemini API for its Gemini class) or the LiteLLM model prefix, and CrewAI's
  normalized usage (``prompt_tokens`` /
  ``input_tokens`` are already inclusive of cached tokens;
  ``cached_prompt_tokens``, ``cache_creation_tokens``).
- ``ToolUsageStarted`` .. ``Finished``/``Error`` -> ``execute_tool {name}``, with
  the tool-call id the model's preceding answer gave for that tool.

Content follows ``ContentCaptureMode`` like the provider patches: a
chat's ``gen_ai.input.messages`` (``system`` messages included, as chat
history), ``gen_ai.tool.definitions`` and ``gen_ai.output.messages`` are built
once and handed to ``_operation_details.record_content``, which puts them on the
``chat`` span in span modes and on the call's one
``gen_ai.client.inference.operation.details`` record (written when the span
ends, at the call's end event) in event modes. In ``none`` no message content
is built; only the answer's tool-call names and ids are read, for the
``execute_tool`` spans.

Why not a ``BaseEventListener``: CrewAI runs synchronous listeners on a thread
pool under a copied context, fire-and-forget, so a listener can neither make a
span current nor hold ``struct.suppress_genai`` while the model call runs. The
``emit`` wrapper runs in the emitting frame: each span is current from its
start event to its end event (same thread), so the provider SDK call, HTTP
spans and the caller's own spans nest under it, and the suppression key is held
for the model call — Struct's Anthropic patch (CrewAI's native Anthropic
provider) and LiteLLM patch (CrewAI's LiteLLM fallback) add no second ``chat``.
Parents are therefore the current span; CrewAI copies the context into the
threads its agent executor and async tasks run on. CrewAI's own event tree
(``parent_event_id`` through task and flow scopes) supplies the session and the
enclosing agent.

Only CrewAI's own scope events (``SCOPE_STARTING_EVENTS`` /
``SCOPE_ENDING_EVENTS``) are tracked. CrewAI catches ``Exception`` only, so a
cancelled or interrupted run emits no end events: ``Crew.kickoff`` /
``akickoff`` and ``Agent.kickoff`` / ``akickoff`` are wrapped as run
boundaries, and a ``BaseException`` leaving one ends every span the run opened
(ERROR, ``error.type`` the exception's type name), releases the context it
attached in that thread or task, and re-raises the same object. Every boundary
also drains leftover bookkeeping on normal exit, including failed span starts.

Requires CrewAI 1.15.13 or later; older releases are left alone. Ended events
carry ``started_event_id`` from 1.10, LLM events carry usage from 1.13 and
finish reasons and response ids from 1.15.0, and CrewAI counts Anthropic cache
tokens inside ``input_tokens`` from 1.15.13. Tasks, flows, memory, knowledge,
guardrail and planning events are not mapped.

Auto-applied by ``struct.init()`` when ``crewai`` is installed.
"""

from __future__ import annotations

import contextvars
import functools
import json
import threading
from typing import TYPE_CHECKING, Any, Callable, Optional

from opentelemetry import trace
from opentelemetry.trace import StatusCode

from struct_sdk._genai_content import (
    _contain,
    propagate_provider_to_parent,
    propagate_user_prompt_to_parent,
    safe_json,
    span_error_description,
    stamp_provider_once,
    truncate_and_serialize,
)
from struct_sdk._logging import own_logger
from struct_sdk._operation_details import record_content

if TYPE_CHECKING:
    from struct_sdk.core import StructSDK

logger = own_logger("struct_sdk.crewai")

_TRACER_NAME = "struct-sdk-crewai"
_MIN_VERSION = (1, 15, 13)
_MAX_TOOL_FIELD = 8192
# Parent links of unmapped scopes (tasks, flows) whose end never came — a flow
# cancelled outside any kickoff boundary — are dropped oldest first past this.
_MAX_PARENTS = 10_000

# ``crewai.llms.providers.<name>`` (native providers) or a LiteLLM prefix ->
# GenAI conventions' ``gen_ai.provider.name``.
_PROVIDER_NAMES = {
    "azure": "azure.ai.openai",
    "azure_ai": "azure.ai.inference",
    "bedrock": "aws.bedrock",
    "gemini": "gcp.gemini",
    "vertex_ai": "gcp.vertex_ai",
    "mistral": "mistral",
    "watsonx": "ibm.watsonx.ai",
    "xai": "x_ai",
    "ollama_chat": "ollama",
}

# Chat-completions message role -> GenAI message role.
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
    "end_turn": "stop",
    "length": "length",
    "max_tokens": "length",
    "tool_calls": "tool_calls",
    "tool_use": "tool_calls",
    "content_filter": "content_filter",
}


class _Open:
    __slots__ = (
        "span", "kind", "session", "attach", "window", "agent_id", "tool_calls", "key", "crew", "thread",
    )

    def __init__(self, span: Any, kind: str, session: Optional[str]) -> None:
        self.span = span
        self.kind = kind
        self.session = session
        self.attach: Any = None
        self.window: Any = None  # the suppression token pair, chat spans only
        self.agent_id: Optional[str] = None  # nearest agent scope, for tool-call ids
        self.tool_calls: dict[str, list[str]] = {}  # agents only: model-issued call ids by tool
        self.key: Any = None
        self.crew: Optional[str] = None  # the crew run this scope belongs to
        self.thread = threading.get_ident()  # where attach/window were set, for a same-thread release


class _State:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.parents: dict[str, Optional[str]] = {}
        self.crew_of: dict[str, str] = {}  # open scope -> the crew run it belongs to
        self.mapped: dict[str, _Open] = {}
        # Natural key -> open event ids (a stack), for end events whose
        # started_event_id CrewAI paired wrongly (seen on a failed call before 1.15.20).
        self.by_key: dict[Any, list[str]] = {}

    def clear(self) -> None:
        with self.lock:
            self.parents.clear()
            self.crew_of.clear()
            self.mapped.clear()
            self.by_key.clear()


class _Frame:
    """The scopes opened inside one run boundary (a kickoff), oldest first. Once
    the boundary exits, scopes a lingering CrewAI worker thread still starts
    for it are not recorded."""

    __slots__ = ("ids", "closed")

    def __init__(self) -> None:
        self.ids: dict[str, None] = {}
        self.closed = False


_state = _State()
_sdk: Optional[StructSDK] = None
_tracer: Any = None
_wrapped: list[tuple[type, str, Any]] = []
_run_frame: contextvars.ContextVar[Optional[_Frame]] = contextvars.ContextVar("struct_crewai_run", default=None)
# CrewAI's own scope registry (event ``type`` values); filled at patch time.
_scope_starts: frozenset[str] = frozenset()
_scope_ends: frozenset[str] = frozenset()


def _open_state() -> dict[str, int]:
    """Non-empty internal maps, for tests: every crew must leave none behind."""
    with _state.lock:
        sizes = {
            "parents": len(_state.parents),
            "crew_of": len(_state.crew_of),
            "mapped": len(_state.mapped),
            "by_key": len(_state.by_key),
        }
    return {k: v for k, v in sizes.items() if v}


def _crewai_version() -> tuple[int, ...]:
    from importlib.metadata import version

    parts = []
    for piece in version("crewai").split(".")[:3]:
        digits = "".join(ch for ch in piece if ch.isdigit())
        parts.append(int(digits) if digits else 0)
    return tuple(parts)


def patch(sdk: StructSDK) -> None:
    """Wrap ``CrewAIEventsBus.emit`` and the kickoff run boundaries. Raises
    ImportError if crewai is not installed; does nothing on CrewAI releases
    before 1.15.13."""
    global _sdk, _tracer, _scope_starts, _scope_ends
    from crewai.events.event_bus import CrewAIEventsBus

    if _wrapped:
        return
    if _crewai_version() < _MIN_VERSION:
        logger.debug("CrewAI release too old for Struct's instrumentation (needs 1.15.13 or later)")
        return
    original = CrewAIEventsBus.__dict__.get("emit")
    if original is None or getattr(original, "__struct_wrapped__", False):
        return
    from crewai.events.event_context import SCOPE_ENDING_EVENTS, SCOPE_STARTING_EVENTS

    _scope_starts, _scope_ends = frozenset(SCOPE_STARTING_EVENTS), frozenset(SCOPE_ENDING_EVENTS)
    _sdk = sdk
    _tracer = sdk.get_tracer(_TRACER_NAME)

    @functools.wraps(original)
    def emit(self: Any, *args: Any, **kwargs: Any) -> Any:
        result = original(self, *args, **kwargs)

        def observe() -> None:
            call = dict(zip(("source", "event"), args), **kwargs)
            _observe(call["source"], call["event"])

        _contain(observe, "crewai.observe")
        return result

    _replace(CrewAIEventsBus, "emit", emit, original)
    from crewai import Agent, Crew

    for cls in (Crew, Agent):
        for name in ("kickoff", "akickoff"):
            method = cls.__dict__.get(name)
            if callable(method) and not getattr(method, "__struct_wrapped__", False):
                _replace(cls, name, _boundary(method), method)


def _replace(cls: type, name: str, wrapper: Any, original: Any) -> None:
    wrapper.__struct_wrapped__ = True
    wrapper.__struct_original__ = original
    setattr(cls, name, wrapper)
    _wrapped.append((cls, name, original))


def unpatch() -> None:
    """Restore ``emit`` and the kickoff methods. Primarily for tests."""
    global _sdk, _tracer
    while _wrapped:
        cls, name, original = _wrapped.pop()
        setattr(cls, name, original)
    _state.clear()
    _sdk = _tracer = None


def _boundary(original: Callable[..., Any]) -> Callable[..., Any]:
    """Every kickoff owns its bookkeeping. Native terminal events normally
    consume it; finally also clears failed starts and scopes without an end."""
    import inspect

    if inspect.iscoroutinefunction(original):

        @functools.wraps(original)
        async def run_async(*args: Any, **kwargs: Any) -> Any:
            frame = _Frame()
            token = _run_frame.set(frame)
            error: Optional[BaseException] = None
            try:
                return await original(*args, **kwargs)
            except BaseException as exc:
                error = exc
                raise
            finally:
                _contain(functools.partial(_finish_frame, frame, error), "crewai.finish_run")
                _contain(lambda: _run_frame.reset(token), "crewai.run_frame_reset")

        return run_async

    @functools.wraps(original)
    def run(*args: Any, **kwargs: Any) -> Any:
        frame = _Frame()
        token = _run_frame.set(frame)
        error: Optional[BaseException] = None
        try:
            return original(*args, **kwargs)
        except BaseException as exc:
            error = exc
            raise
        finally:
            _contain(functools.partial(_finish_frame, frame, error), "crewai.finish_run")
            _contain(lambda: _run_frame.reset(token), "crewai.run_frame_reset")

    return run


def _finish_frame(frame: _Frame, exc: Optional[BaseException]) -> None:
    """Claim and drain only this run's remaining scopes, newest first. Failed
    starts still own parent links; a missing span must not prevent cleanup."""
    from struct_sdk.core import _detach_current_span, reset_genai

    error_type = type(exc).__name__ if exc is not None else None
    with _state.lock:
        frame.closed = True
        ids = list(reversed(frame.ids))
        frame.ids.clear()
        records = []
        for event_id in ids:
            record = _state.mapped.pop(event_id, None)
            if record is not None:
                _unindex(record.key, event_id)
                records.append(record)
            _state.parents.pop(event_id, None)
            _state.crew_of.pop(event_id, None)
    here = threading.get_ident()
    for record in records:
        if record.thread == here:
            if record.window is not None:
                window, record.window = record.window, None
                _contain(lambda: reset_genai(window), "crewai.abandon_reset")
            if record.attach is not None:
                token, task = record.attach
                record.attach = None
                _contain(lambda: _detach_current_span(token, task), "crewai.abandon_detach")
        span = record.span
        if error_type is not None:
            _contain(lambda: span.set_attribute("error.type", error_type), "crewai.abandon_error_type")
            _contain(lambda: span.set_status(StatusCode.ERROR, error_type), "crewai.abandon_status")
        _contain(span.end, "crewai.abandon_end")


# ---------------------------------------------------------------------------
# Event routing
# ---------------------------------------------------------------------------


_STARTS = {
    "CrewKickoffStartedEvent": "crew",
    "AgentExecutionStartedEvent": "agent",
    "LLMCallStartedEvent": "chat",
    "ToolUsageStartedEvent": "tool",
}
_ENDS_OK = {"CrewKickoffCompletedEvent", "AgentExecutionCompletedEvent", "LLMCallCompletedEvent", "ToolUsageFinishedEvent"}
_ENDS_ERROR = {"CrewKickoffFailedEvent", "AgentExecutionErrorEvent", "LLMCallFailedEvent", "ToolUsageErrorEvent"}


def _observe(source: Any, event: Any) -> None:
    from struct_sdk.core import _safe

    if _tracer is None:
        return
    frame = _run_frame.get()
    if frame is not None and frame.closed:
        return  # late events cannot resolve against a newer run of the same crew
    name = type(event).__name__
    event_id = getattr(event, "event_id", None)
    if not isinstance(event_id, str):
        return
    event_type = getattr(event, "type", None)
    if event_type in _scope_starts:
        # Every scope CrewAI pairs, mapped or not (tasks, flows), so parents resolve
        # through it. Other ``*StartedEvent``s never get an end: not tracked.
        parent_id = getattr(event, "parent_event_id", None)
        with _state.lock:
            if len(_state.parents) >= _MAX_PARENTS:
                _state.parents.pop(next(iter(_state.parents)))
            _state.parents[event_id] = parent_id
            crew = event_id if name == "CrewKickoffStartedEvent" else _state.crew_of.get(parent_id or "")
            if crew is not None:
                _state.crew_of[event_id] = crew
            if frame is not None:
                frame.ids[event_id] = None
        kind = _STARTS.get(name)
        if kind is not None:
            start_id: str = event_id
            _safe(lambda: _start(kind, start_id, source, event, crew), site=f"crewai.start_{kind}")
        return
    if event_type not in _scope_ends:
        return
    started = getattr(event, "started_event_id", None)
    closed: Optional[str] = started if isinstance(started, str) else None
    if name in _ENDS_OK or name in _ENDS_ERROR:
        closed = _resolve(_END_KINDS[name], started, source, event)
        if closed is not None:
            end_id: str = closed
            _safe(lambda: _end(end_id, event, name in _ENDS_ERROR), site="crewai.end")
    elif closed is not None:
        with _state.lock:
            if closed in _state.mapped:
                closed = None  # an unmapped end paired with a mapped scope: CrewAI mis-paired it
    if closed is not None:
        frame = _run_frame.get()
        with _state.lock:
            _state.parents.pop(closed, None)
            _state.crew_of.pop(closed, None)
            if frame is not None:
                frame.ids.pop(closed, None)


_END_KINDS = {
    "CrewKickoffCompletedEvent": "crew",
    "CrewKickoffFailedEvent": "crew",
    "AgentExecutionCompletedEvent": "agent",
    "AgentExecutionErrorEvent": "agent",
    "LLMCallCompletedEvent": "chat",
    "LLMCallFailedEvent": "chat",
    "ToolUsageFinishedEvent": "tool",
    "ToolUsageErrorEvent": "tool",
}


def _key(kind: str, source: Any, event: Any) -> Any:
    """A scope's identity apart from CrewAI's event ids. CrewAI passes the crew as
    the kickoff events' source; ``event.crew`` is unset."""
    if kind == "crew":
        return ("crew", id(getattr(event, "crew", None) or source))
    if kind == "agent":
        return ("agent", id(getattr(event, "agent", None)), id(getattr(event, "task", None)))
    if kind == "chat":
        return ("chat", getattr(event, "call_id", None))
    return ("tool", getattr(event, "agent_key", None), getattr(event, "tool_name", None))


def _resolve(kind: str, started: Any, source: Any, event: Any) -> Optional[str]:
    """The open scope an end event closes: by ``started_event_id`` when that scope
    has the end event's own identity (the same crew, agent and task, LLM call, or
    agent and tool), else the newest open scope with that identity. Releases that
    mis-pair failure events name another scope."""
    key = _key(kind, source, event)
    with _state.lock:
        record = _state.mapped.get(started) if isinstance(started, str) else None
        if record is not None and record.kind == kind and record.key == key:
            return started
        stack = _state.by_key.get(key)
        return stack[-1] if stack else None


def _nearest(parent_id: Optional[str], kind: Optional[str] = None) -> tuple[Optional[str], Optional[_Open]]:
    seen = 0
    with _state.lock:
        while parent_id is not None and seen < 1000:
            record = _state.mapped.get(parent_id)
            if record is not None and (kind is None or record.kind == kind):
                return parent_id, record
            parent_id = _state.parents.get(parent_id)
            seen += 1
    return None, None


def _session(parent: Optional[_Open]) -> Optional[str]:
    from struct_sdk.core import _current_session_id

    if parent is not None and parent.session:
        return parent.session
    return _current_session_id.get(None)


def _start(kind: str, event_id: str, source: Any, event: Any, crew: Optional[str]) -> None:
    from struct_sdk.core import (
        _attach_current_span,
        _safe,
        is_genai_suppressed,
        suppress_genai_token,
    )

    parent_event = getattr(event, "parent_event_id", None)
    _, parent = _nearest(parent_event)
    agent_id, agent = _nearest(parent_event, "agent")
    if kind == "chat" and is_genai_suppressed():
        return  # an owning framework already records this model call
    session = _session(parent)
    if kind == "crew":
        name = str(getattr(event, "crew_name", None) or getattr(getattr(event, "crew", None), "name", None) or "crew")
        span_name, span_kind = f"invoke_agent {name}", trace.SpanKind.INTERNAL
    elif kind == "agent":
        crew_agent = getattr(event, "agent", None)
        # The role as configured: CrewAI interpolates kickoff inputs into ``role``.
        role = getattr(crew_agent, "_original_role", None) or getattr(crew_agent, "role", None)
        name = str(role or getattr(event, "agent_role", None) or "agent")
        span_name, span_kind = f"invoke_agent {name}", trace.SpanKind.INTERNAL
    elif kind == "chat":
        name = _model(source, event)
        span_name, span_kind = f"chat {name}", trace.SpanKind.CLIENT
    else:
        name = str(getattr(event, "tool_name", None) or "tool")
        span_name, span_kind = f"execute_tool {name}", trace.SpanKind.INTERNAL
    span = _tracer.start_span(span_name, kind=span_kind)
    record = _Open(span, kind, session)
    record.agent_id = agent_id
    record.key = _key(kind, source, event)
    record.crew = crew
    with _state.lock:
        _state.mapped[event_id] = record
        _state.by_key.setdefault(record.key, []).append(event_id)

    def set_attrs() -> None:
        if session:
            span.set_attribute("gen_ai.conversation.id", session)
        if kind in ("crew", "agent"):
            span.set_attribute("gen_ai.operation.name", "invoke_agent")
            span.set_attribute("gen_ai.agent.name", name)
            if kind == "agent":
                # The resolved goal carries kickoff inputs and reaches the system prompt: content.
                goal = getattr(getattr(event, "agent", None), "goal", None)
                if _sdk is not None and _sdk.capture_content and isinstance(goal, str) and goal:
                    span.set_attribute("gen_ai.agent.description", goal[:_MAX_TOOL_FIELD])
                prompt = getattr(event, "task_prompt", None)
                if _sdk is not None and _sdk.capture_content and isinstance(prompt, str) and prompt:
                    parts = [{"type": "text", "content": prompt}]
                    span.set_attribute("gen_ai.input.messages", truncate_and_serialize([{"role": "user", "parts": parts}]))
                    propagate_user_prompt_to_parent(parts)
        elif kind == "chat":
            _set_chat_request(record, source, event, name, agent)
        else:
            span.set_attribute("gen_ai.operation.name", "execute_tool")
            span.set_attribute("gen_ai.tool.name", name)
            call_id = _take_tool_call_id(agent, name)
            if call_id:
                span.set_attribute("gen_ai.tool.call.id", call_id)
            if _sdk is not None and _sdk.capture_content:
                arguments = getattr(event, "tool_args", None)
                span.set_attribute("gen_ai.tool.call.arguments", json.dumps(arguments, default=str)[:_MAX_TOOL_FIELD])

    _safe(set_attrs, site=f"crewai.{kind}_attrs")

    def attach() -> None:
        record.attach = _attach_current_span(span)
        if kind == "chat":
            record.window = suppress_genai_token()

    _contain(attach, f"crewai.{kind}_attach")


def _end(started: str, event: Any, failed: bool) -> None:
    from struct_sdk.core import _detach_current_span, _safe, reset_genai

    frame = _run_frame.get()
    with _state.lock:
        record = _state.mapped.pop(started, None)
        if record is not None:
            _unindex(record.key, started)
        if frame is not None:
            frame.ids.pop(started, None)
    if record is None:
        return
    if record.window is not None:
        window, record.window = record.window, None
        _contain(lambda: reset_genai(window), "crewai.reset_suppression")
    if record.attach is not None:
        token, task = record.attach
        record.attach = None
        _contain(lambda: _detach_current_span(token, task), "crewai.detach")
    span = record.span
    if record.kind == "crew":
        _sweep(started)
    if failed:
        _contain(lambda: span.set_attribute("error.type", "_OTHER"), "crewai.error_type")
        message = getattr(event, "error", None)
        # CrewAI's error text can quote the prompt or tool input: span text only in
        # span-content modes.
        status = (
            span_error_description(_sdk, message[:256], "error") if isinstance(message, str) else "error"
        )
        _contain(lambda: span.set_status(StatusCode.ERROR, status), "crewai.error_status")
    else:
        _safe(lambda: _finish(record, event), site="crewai.finish")
    _contain(span.end, "crewai.end")


def _sweep(crew_id: str) -> None:
    """End spans the crew's run left open (a scope whose end event never came)."""
    with _state.lock:
        records = []
        for event_id in [e for e, r in _state.mapped.items() if r.crew == crew_id]:
            record = _state.mapped.pop(event_id)
            _unindex(record.key, event_id)
            records.append(record)
        for event_id in [e for e, crew in _state.crew_of.items() if crew == crew_id]:
            _state.parents.pop(event_id, None)
            _state.crew_of.pop(event_id, None)
    for record in records:
        if record.window is not None:
            from struct_sdk.core import reset_genai

            window, record.window = record.window, None
            _contain(lambda: reset_genai(window), "crewai.sweep_reset")
        _contain(record.span.end, "crewai.sweep_end")


def _unindex(key: Any, event_id: str) -> None:
    """Drop ``event_id`` from its key's stack. Caller holds the lock."""
    stack = _state.by_key.get(key)
    if stack and event_id in stack:
        stack.remove(event_id)
        if not stack:
            del _state.by_key[key]


def _finish(record: _Open, event: Any) -> None:
    span = record.span
    if record.kind == "chat":
        _set_chat_response(record, event)
    elif record.kind == "tool":
        if _sdk is not None and _sdk.capture_content:
            output = getattr(event, "output", None)
            if output is not None:
                span.set_attribute("gen_ai.tool.call.result", str(output)[:_MAX_TOOL_FIELD])
        if getattr(event, "from_cache", False) is True:
            span.set_attribute("struct.tool.from_cache", True)
    span.set_status(StatusCode.OK)


# ---------------------------------------------------------------------------
# Chat attributes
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


def _model(source: Any, event: Any) -> str:
    for value in (getattr(event, "model", None), getattr(source, "model", None)):
        if isinstance(value, str) and value:
            return value.split("/", 1)[1] if "/" in value and _litellm_style(source) else value
    return "unknown"


def _litellm_style(source: Any) -> bool:
    """CrewAI's LiteLLM fallback class (``crewai.llm.LLM``) keeps the ``provider/`` prefix."""
    module = type(source).__module__ or ""
    return not module.startswith("crewai.llms.providers.")


def _provider(source: Any, event: Any) -> str:
    module = type(source).__module__ or ""
    if module.startswith("crewai.llms.providers."):
        name = module.split(".")[3]
        if name == "openai_compatible":
            # One adapter for DeepSeek, OpenRouter, Ollama, vLLM and others: the
            # configured provider names the platform.
            configured = getattr(source, "provider", None)
            if isinstance(configured, str) and configured:
                name = configured
        elif name == "gemini":
            return "gcp.vertex_ai" if _gemini_on_vertex(source) else "gcp.gemini"
        return _PROVIDER_NAMES.get(name, name)
    for value in (getattr(source, "provider", None), getattr(event, "model", None), getattr(source, "model", None)):
        if isinstance(value, str) and value:
            prefix = value.split("/", 1)[0] if "/" in value else value if value == getattr(source, "provider", None) else ""
            if prefix:
                return _PROVIDER_NAMES.get(prefix, prefix)
    return "unknown"


def _gemini_on_vertex(source: Any) -> bool:
    """Whether CrewAI's Gemini class sends to Vertex AI: its built client says so;
    before the client is built, CrewAI's own routing (an API key wins over a
    project; ``use_vertexai`` selects Vertex either way)."""
    flag = getattr(getattr(source, "_client", None), "vertexai", None)
    if isinstance(flag, bool):
        return flag
    if getattr(source, "use_vertexai", False) is True:
        return True
    return bool(getattr(source, "project", None)) and not getattr(source, "api_key", None)


def _set_chat_request(record: _Open, source: Any, event: Any, model: str, agent: Optional[_Open]) -> None:
    span = record.span
    provider = _provider(source, event)
    span.set_attribute("gen_ai.operation.name", "chat")
    span.set_attribute("gen_ai.provider.name", provider)
    span.set_attribute("gen_ai.request.model", model)
    for key, attribute in (
        ("temperature", "gen_ai.request.temperature"),
        ("top_p", "gen_ai.request.top_p"),
        ("frequency_penalty", "gen_ai.request.frequency_penalty"),
        ("presence_penalty", "gen_ai.request.presence_penalty"),
    ):
        value = getattr(event, key, None)
        if value is None:
            value = getattr(source, key, None)
        if _number(value):
            span.set_attribute(attribute, value)
    max_tokens = getattr(event, "max_tokens", None) or getattr(source, "max_tokens", None)
    if isinstance(max_tokens, int) and not isinstance(max_tokens, bool):
        span.set_attribute("gen_ai.request.max_tokens", max_tokens)
    seed = getattr(event, "seed", None)
    if isinstance(seed, int) and not isinstance(seed, bool):
        span.set_attribute("gen_ai.request.seed", seed)
    stops = getattr(event, "stop_sequences", None)
    if isinstance(stops, list) and stops and all(isinstance(s, str) for s in stops):
        span.set_attribute("gen_ai.request.stop_sequences", stops)
    if agent is not None:
        _contain(lambda: stamp_provider_once(agent.span, provider), "crewai.stamp_provider")
    propagate_provider_to_parent(provider)
    raw_messages = getattr(event, "messages", None)
    if isinstance(raw_messages, str):
        raw_messages = [{"role": "user", "content": raw_messages}]
    capture = _sdk is not None and _sdk.capture_content
    messages = _messages(raw_messages, capture)
    span.set_attribute("struct.input.message_count", len(messages))
    if not capture:
        return
    # Record the chat history, including system messages, before the span ends.
    record_content(
        _sdk, span, "gen_ai.input.messages", truncate_and_serialize([{"role": r, "parts": p} for r, p in messages])
    )
    tools = getattr(event, "tools", None)
    if tools:
        record_content(_sdk, span, "gen_ai.tool.definitions", safe_json(tools))


def _set_chat_response(record: _Open, event: Any) -> None:
    span = record.span
    usage = getattr(event, "usage", None)
    if isinstance(usage, dict):
        input_tokens = _int(usage.get("prompt_tokens")) or _int(usage.get("input_tokens"))
        output_tokens = _int(usage.get("completion_tokens")) or _int(usage.get("output_tokens"))
        span.set_attribute("gen_ai.usage.input_tokens", input_tokens)
        span.set_attribute("gen_ai.usage.output_tokens", output_tokens)
        cache_read = _int(usage.get("cached_prompt_tokens"))
        if cache_read:
            span.set_attribute("gen_ai.usage.cache_read.input_tokens", cache_read)
        cache_write = _int(usage.get("cache_creation_tokens"))
        if cache_write:
            span.set_attribute("gen_ai.usage.cache_creation.input_tokens", cache_write)
        reasoning = _int(usage.get("reasoning_tokens"))
        if reasoning:
            span.set_attribute("gen_ai.usage.reasoning.output_tokens", reasoning)
    response_id = getattr(event, "response_id", None)
    if isinstance(response_id, str) and response_id:
        span.set_attribute("gen_ai.response.id", response_id)
    finish = getattr(event, "finish_reason", None)
    if isinstance(finish, str) and finish:
        span.set_attribute("gen_ai.response.finish_reasons", [finish])
    call_type = getattr(event, "call_type", None)
    capture = _sdk is not None and _sdk.capture_content
    # Without capture only the tool calls' names and ids are read (structural).
    parts = _response_parts(
        getattr(event, "response", None),
        tool_calls=_get(call_type, "value", call_type) == "tool_call",
        capture=capture,
    )
    with _state.lock:
        agent = _state.mapped.get(record.agent_id) if record.agent_id else None
    if agent is not None:
        for part in parts:
            if part.get("type") == "tool_call" and isinstance(part.get("id"), str):
                agent.tool_calls.setdefault(part.get("name") or "", []).append(part["id"])
    if not capture:
        return
    choice_finish = _CHOICE_FINISH_REASONS.get(finish if isinstance(finish, str) else "", "stop")
    record_content(
        _sdk, span, "gen_ai.output.messages",
        truncate_and_serialize([{"role": "assistant", "parts": parts, "finish_reason": choice_finish}]),
    )


def _take_tool_call_id(agent: Optional[_Open], tool_name: str) -> Optional[str]:
    if agent is None:
        return None
    with _state.lock:
        queue = agent.tool_calls.get(tool_name)
        return queue.pop(0) if queue else None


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
            parts.append({"type": "uri", "modality": "image", "uri": url if isinstance(url, str) and not url.startswith("data:") else ""})
        else:
            parts.append({"type": kind if isinstance(kind, str) else "unknown"})
    return parts


def _tool_call_parts(calls: Any, capture: bool = True) -> list[dict[str, Any]]:
    """Tool calls as spec parts; without ``capture`` only their names and ids
    (structural, never content)."""
    parts: list[dict[str, Any]] = []
    for call in calls or []:
        gemini = _get(call, "function_call")
        if gemini is not None:
            # Gemini's own ids are usually empty; its executor makes its own, so none is invented.
            part: dict[str, Any] = {"type": "tool_call", "name": _get(gemini, "name") or ""}
            call_id = _get(gemini, "id")
            arguments = _get(gemini, "args")
        else:
            function = _get(call, "function")
            part = {"type": "tool_call", "name": _get(function, "name") or _get(call, "name") or ""}
            call_id = _get(call, "id") or _get(call, "toolUseId")
            arguments = _get(function, "arguments")
            if arguments is None:
                arguments = _get(call, "arguments", _get(call, "input"))
        if call_id:
            part["id"] = call_id
        if capture and arguments is not None:
            part["arguments"] = _arguments(arguments)
        parts.append(part)
    return parts


def _response_parts(response: Any, *, tool_calls: bool = False, capture: bool = True) -> list[dict[str, Any]]:
    """CrewAI labels model answers and tool calls explicitly. User JSON keys
    cannot identify a tool call: structured answers may contain any field name.
    Without ``capture`` only tool calls' names and ids are read; an answer gives
    no parts."""
    if isinstance(response, list) and tool_calls:
        return _tool_call_parts(response, capture)
    if not capture:
        return []
    if isinstance(response, (dict, list)):
        return [{"type": "text", "content": json.dumps(response, default=str)}]
    return _content_parts(response if isinstance(response, str) else None)


def _messages(messages: Any, capture: bool = True) -> list[tuple[str, list[dict[str, Any]]]]:
    """``(role, parts)`` per mappable message; a message that fails to map is skipped.
    Without ``capture`` no message content is walked (the parts are empty)."""
    out: list[tuple[str, list[dict[str, Any]]]] = []
    if not isinstance(messages, list):
        return out
    for message in messages:
        try:
            raw_role = _get(message, "role")
            if not isinstance(raw_role, str):
                continue
            role = _ROLES.get(raw_role, raw_role)
            if not capture:
                out.append((role, []))
                continue
            if role == "tool":
                part: dict[str, Any] = {"type": "tool_call_response"}
                call_id = _get(message, "tool_call_id")
                if isinstance(call_id, str) and call_id:
                    part["id"] = call_id
                part["response"] = _get(message, "content")
                out.append((role, [part]))
                continue
            parts = _content_parts(_get(message, "content"))
            if role == "assistant":
                parts += _tool_call_parts(_get(message, "tool_calls"))
            out.append((role, parts))
        except Exception:  # noqa: BLE001 — a hostile message loses its content, not the call
            continue
    return out
