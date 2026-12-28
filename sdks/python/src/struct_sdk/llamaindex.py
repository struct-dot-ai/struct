"""LlamaIndex auto-instrumentation — OTel GenAI semantic conventions.

Registers a span handler and an event handler on LlamaIndex's root
instrumentation dispatcher (``llama_index.core.instrumentation``), the hooks
LlamaIndex itself offers for observability. Every ``@dispatcher.span`` method
and every instrumentation event reaches them; Struct maps four of them:

- A workflow agent's ``run`` (``FunctionAgent``, ``ReActAgent``, ``CodeActAgent``,
  ``AgentWorkflow``) -> ``invoke_agent {name}`` (INTERNAL).
- An LLM chat (``LLMChatStartEvent`` .. ``LLMChatEndEvent``, sync, async and
  streamed) -> ``chat {model}`` (CLIENT), with the model, settings and provider
  read from the LLM instance (``llama_index.llms.<package>`` mapped to the GenAI
  provider name) and usage from the provider's raw response: OpenAI-shaped
  ``prompt_tokens`` as the inclusive input, Anthropic-shaped ``input_tokens``
  plus cache reads and writes; streamed usage is merged across chunks.
- A tool's ``call`` / ``acall`` -> ``execute_tool {name}`` (INTERNAL), with the
  tool-call id the agent's ``call_tool`` step carries.
- A retriever's ``retrieve`` / ``aretrieve`` -> ``retrieval {class}`` (CLIENT).

Content follows ``ContentCaptureMode`` like the provider patches: a
chat's ``gen_ai.input.messages`` (``system`` messages included, as chat history),
``gen_ai.tool.definitions`` and ``gen_ai.output.messages`` are built once and
handed to ``_operation_details.record_content``, which puts them on the ``chat``
span in span modes and on the call's one
``gen_ai.client.inference.operation.details`` record (written when the span
ends; for a stream, when the stream ends) in event modes. Thinking blocks are
never recorded. In ``none`` no message content is built; only tool-call names
and ids are read, for ``struct.tool()``.

Parentage follows LlamaIndex's own span tree (``parent_span_id``), so model and
tool calls nest under their run although workflow steps run on separate
asyncio tasks; a mapped span without a mapped ancestor nests under the current
OpenTelemetry span. The run's span is never made current: its dispatcher span
ends from a future's done-callback, on another task. Tool and retrieval spans
are current while they run (same frame), so spans inside a tool nest under it.

Owner per span: while LlamaIndex opens the provider call (from the chat start
event to the end of the LLM method's dispatcher span) the chat span is current
and ``struct.suppress_genai`` is held, so Struct's Anthropic/OpenAI patches
underneath add no second ``chat``. No chat span when the key is already set by
an owning framework. A stream ends its span at its end event, at the
``ExceptionEvent`` LlamaIndex sends when it fails or is closed (``GeneratorExit``
is teardown, not an error), or at explicit close through a close-aware return
facade (including before the first item). Bindings cached before patching retain
native-event tracing: their unstarted close has no native event, so cleanup still
waits for later LlamaIndex activity, run completion, or garbage collection.

Not mapped: completions (``LLMCompletion*`` events), embeddings, query and chat
engines (their LLM and retriever calls still are), rerankers.

Auto-applied by ``struct.init()`` when ``llama-index-core`` is installed.
"""

from __future__ import annotations

import inspect
import json
import logging
import threading
import types
import weakref
from typing import TYPE_CHECKING, Any, Optional

import wrapt
from llama_index.core.instrumentation import get_dispatcher
from llama_index.core.instrumentation.dispatcher import Dispatcher
from llama_index.core.instrumentation.event_handlers import BaseEventHandler
from llama_index.core.instrumentation.span import BaseSpan
from llama_index.core.instrumentation.span_handlers import BaseSpanHandler
from opentelemetry import trace
from opentelemetry.trace import StatusCode

from struct_sdk._genai_content import (
    _contain,
    propagate_provider_to_parent,
    propagate_user_prompt_to_parent,
    safe_json,
    stamp_provider_once,
    truncate_and_serialize,
)
from struct_sdk._operation_details import record_content

if TYPE_CHECKING:
    from struct_sdk.core import StructSDK

logger = logging.getLogger("struct_sdk.llamaindex")

_TRACER_NAME = "struct-sdk-llamaindex"
_MAX_TOOL_FIELD = 8192
_MAX_QUERY = 4096

# ``llama_index.llms.<package>`` -> GenAI conventions' ``gen_ai.provider.name``
# (the current published registry uses ``mistral``).
_PROVIDER_NAMES = {
    "azure_openai": "azure.ai.openai",
    "azure_inference": "azure.ai.inference",
    "bedrock": "aws.bedrock",
    "bedrock_converse": "aws.bedrock",
    "vertex": "gcp.vertex_ai",
    "gemini": "gcp.gemini",
    "google_genai": "gcp.gemini",
    "mistralai": "mistral",
    "watsonx": "ibm.watsonx.ai",
}

# LlamaIndex ``MessageRole`` -> GenAI message role.
_ROLES = {
    "system": "system",
    "developer": "system",
    "user": "user",
    "assistant": "assistant",
    "model": "assistant",
    "chatbot": "assistant",
    "tool": "tool",
    "function": "tool",
}

_CHOICE_FINISH_REASONS = {
    "stop": "stop",
    "end_turn": "stop",
    "stop_sequence": "stop",
    "length": "length",
    "max_tokens": "length",
    "tool_calls": "tool_calls",
    "tool_use": "tool_calls",
    "function_call": "tool_calls",
    "content_filter": "content_filter",
}

# Exceptions LlamaIndex raises for control flow (a tool waiting for a human
# event), not failure. Matched by class name so no workflows import is needed.
_CONTROL_FLOW = {"WaitingForEvent"}


class _Open:
    """One mapped LlamaIndex span: its OTel span and, when made current, the token."""

    __slots__ = ("span", "kind", "session", "attach")

    def __init__(self, span: Any, kind: str, session: Optional[str]) -> None:
        self.span = span
        self.kind = kind
        self.session = session
        self.attach: Any = None


class _Chat:
    """One chat call, keyed by its LLM method's dispatcher span id."""

    __slots__ = ("span", "provider", "run_id", "window", "usage", "finish", "response_id", "response_model", "ended",
                 "finalizer", "stream")

    def __init__(self, span: Any, provider: str, run_id: Optional[str]) -> None:
        self.span = span
        self.provider = provider
        self.run_id = run_id
        self.window: Any = None  # (span token pair, suppression pair) while the provider call opens
        self.usage: dict[str, int] = {}
        self.finish: Optional[str] = None
        self.response_id: Optional[str] = None
        self.response_model: Optional[str] = None
        self.ended = False
        self.finalizer: Any = None
        self.stream: Any = None  # weak reference to the returned stream, until it ends


class _State:
    def __init__(self) -> None:
        # Weakref finalizers can re-enter bookkeeping during collection.
        self.lock = threading.RLock()
        self.parents: dict[str, Optional[str]] = {}
        self.mapped: dict[str, _Open] = {}
        self.chats: dict[str, _Chat] = {}
        self.llms: dict[str, Any] = {}
        self.tool_ids: dict[str, str] = {}
        self.streams: weakref.WeakKeyDictionary[Any, tuple[str, _Chat]] = weakref.WeakKeyDictionary()

    def clear(self) -> None:
        with self.lock:
            self.parents.clear()
            self.mapped.clear()
            self.chats.clear()
            self.llms.clear()
            self.tool_ids.clear()
            self.streams.clear()


_state = _State()
_sdk: Optional[StructSDK] = None
_tracer: Any = None
_handlers: list[Any] = []
_stream_factory: Any = None
_STREAM_METHODS = ("stream_chat", "astream_chat")



def _open_state() -> dict[str, int]:
    """Non-empty internal maps, for tests: every run must leave none behind."""
    with _state.lock:
        sizes = {
            "parents": len(_state.parents),
            "mapped": len(_state.mapped),
            "chats": len(_state.chats),
            "llms": len(_state.llms),
            "tool_ids": len(_state.tool_ids),
            "streams": len(_state.streams),
        }
    return {k: v for k, v in sizes.items() if v}


# ---------------------------------------------------------------------------
# Handlers
# ---------------------------------------------------------------------------


class StructSpanHandler(BaseSpanHandler[BaseSpan]):
    """Maps LlamaIndex dispatcher spans to GenAI spans."""

    @classmethod
    def class_name(cls) -> str:
        return "StructSpanHandler"

    def span_enter(self, id_: str, bound_args: inspect.BoundArguments, instance: Any = None,
                   parent_id: Optional[str] = None, tags: Optional[dict[str, Any]] = None, **kwargs: Any) -> None:
        from struct_sdk.core import _safe

        _safe(lambda: _enter(id_, bound_args, instance, parent_id), site="llamaindex.span_enter")

    def span_exit(self, id_: str, bound_args: inspect.BoundArguments, instance: Any = None,
                  result: Any = None, **kwargs: Any) -> None:
        from struct_sdk.core import _safe

        _safe(lambda: _exit(id_, result, None), site="llamaindex.span_exit")

    def span_drop(self, id_: str, bound_args: inspect.BoundArguments, instance: Any = None,
                  err: Optional[BaseException] = None, **kwargs: Any) -> None:
        from struct_sdk.core import _safe

        _safe(lambda: _exit(id_, None, err), site="llamaindex.span_drop")

    # The base class's bookkeeping is not used: Struct keeps its own maps.
    def new_span(self, id_: str, bound_args: inspect.BoundArguments, instance: Any = None,
                 parent_span_id: Optional[str] = None, tags: Optional[dict[str, Any]] = None,
                 **kwargs: Any) -> Optional[BaseSpan]:
        return None

    def prepare_to_exit_span(self, id_: str, bound_args: inspect.BoundArguments, instance: Any = None,
                             result: Any = None, **kwargs: Any) -> Optional[BaseSpan]:
        return None

    def prepare_to_drop_span(self, id_: str, bound_args: inspect.BoundArguments, instance: Any = None,
                             err: Optional[BaseException] = None, **kwargs: Any) -> Optional[BaseSpan]:
        return None


class StructEventHandler(BaseEventHandler):
    """Maps LlamaIndex LLM chat events to ``chat`` spans."""

    @classmethod
    def class_name(cls) -> str:
        return "StructEventHandler"

    def handle(self, event: Any, **kwargs: Any) -> None:
        from struct_sdk.core import _safe

        _safe(lambda: _on_event(event), site="llamaindex.event")


def patch(sdk: StructSDK) -> None:
    """Register Struct's handlers on LlamaIndex's root dispatcher. Raises
    ImportError if llama-index-core is not installed."""
    global _sdk, _tracer
    if _handlers:
        return
    _sdk = sdk
    _tracer = sdk.get_tracer(_TRACER_NAME)
    dispatcher = get_dispatcher()
    span_handler, event_handler = StructSpanHandler(), StructEventHandler()
    dispatcher.add_span_handler(span_handler)
    dispatcher.add_event_handler(event_handler)
    _handlers.extend([span_handler, event_handler])
    _install_stream_boundaries(type(dispatcher))


def unpatch() -> None:
    """Remove Struct's handlers. Primarily for tests."""
    global _sdk, _tracer
    if not _handlers:
        return
    dispatcher = get_dispatcher()
    dispatcher.span_handlers = [h for h in dispatcher.span_handlers if not any(h is o for o in _handlers)]
    dispatcher.event_handlers = [h for h in dispatcher.event_handlers if not any(h is o for o in _handlers)]
    _handlers.clear()
    _restore_stream_boundaries()
    _state.clear()
    _sdk = _tracer = None


# Stream return boundaries. LlamaIndex emits no event when a never-started
# generator is closed, so its public stream bindings need a close-aware facade.
# Dispatcher.span is the framework's own subclass-decoration boundary; it
# covers future providers without intercepting constructors or attribute reads.


def _llm_classes() -> list[type]:
    from llama_index.core.base.llms.base import BaseLLM

    pending, found = [BaseLLM], set()
    while pending:
        cls = pending.pop()
        if cls in found:
            continue
        found.add(cls)
        pending.extend(cls.__subclasses__())
    return list(found)


def _owned_stream_boundary(method: Any) -> bool:
    owner = getattr(method, "_self_struct_stream_owner", None)
    return isinstance(owner, weakref.ReferenceType) and owner() is method


def _install_stream_boundaries(dispatcher_type: type[Dispatcher]) -> None:
    global _stream_factory
    original = dispatcher_type.span

    @wrapt.decorator
    def factory(wrapped: Any, instance: Any, args: Any, kwargs: Any) -> Any:
        result = wrapped(*args, **kwargs)
        func = kwargs.get("func") if "func" in kwargs else args[-1] if args else None
        output = [result]
        if getattr(func, "__name__", None) in _STREAM_METHODS and _tracer is not None:
            _contain(lambda: output.__setitem__(0, _stream_boundary(result)), "llamaindex.decorate_stream")
        return output[0]

    installed = factory(original)
    setattr(dispatcher_type, "span", installed)
    _stream_factory = (dispatcher_type, original, installed)
    for cls in _llm_classes():
        for name in _STREAM_METHODS:
            method = cls.__dict__.get(name)
            if callable(method) and not getattr(method, "__isabstractmethod__", False):
                setattr(cls, name, _stream_boundary(method))


def _restore_stream_boundaries() -> None:
    global _stream_factory
    if _stream_factory is not None:
        cls, original, installed = _stream_factory
        if cls.__dict__.get("span") is installed:
            cls.span = original
        _stream_factory = None
    for cls in _llm_classes():
        for name in _STREAM_METHODS:
            method = cls.__dict__.get(name)
            if method is not None and _owned_stream_boundary(method):
                setattr(cls, name, method.__wrapped__)


def _stream_boundary(original: Any) -> Any:
    if _owned_stream_boundary(original):
        return original
    if inspect.iscoroutinefunction(original):
        @wrapt.decorator
        async def wrapper(wrapped: Any, instance: Any, args: Any, kwargs: Any) -> Any:
            result = await wrapped(*args, **kwargs)
            return _wrap_returned_stream(result)
    else:
        @wrapt.decorator
        def wrapper(wrapped: Any, instance: Any, args: Any, kwargs: Any) -> Any:
            result = wrapped(*args, **kwargs)
            return _wrap_returned_stream(result)
    installed: Any = wrapper(original)
    installed._self_struct_stream_owner = weakref.ref(installed)
    return installed


def _wrap_returned_stream(result: Any) -> Any:
    wrapped = [result]

    def wrap() -> None:
        if not isinstance(result, (types.GeneratorType, types.AsyncGeneratorType)):
            return
        with _state.lock:
            entry = _state.streams.get(result)
        if entry is None:
            return
        sid, chat = entry
        proxy = _AsyncChatStream(result, sid, chat) if isinstance(result, types.AsyncGeneratorType) else _ChatStream(result, sid, chat)
        finalizer = weakref.finalize(proxy, _abandoned_chat, sid)
        reference = weakref.ref(proxy)
        if chat.finalizer is not None:
            chat.finalizer.detach()
        chat.stream = reference
        chat.finalizer = finalizer
        with _state.lock:
            _state.streams.pop(result, None)
        wrapped[0] = proxy

    _contain(wrap, "llamaindex.wrap_stream")
    return wrapped[0]


def _abandoned_chat(sid: str) -> None:
    with _state.lock:
        chat = _state.chats.get(sid)
    if chat is not None:
        _contain(lambda: _end_chat(sid, chat, None, ok=False), "llamaindex.abandoned_stream")


def _hold_suppression(owner: Any = None) -> Any:
    """``struct.suppress_genai`` for one step of a returned stream.

    LlamaIndex's OpenAI stream opens its provider request lazily, on the first
    step, after the LLM method returned and the chat window closed; Struct's
    OpenAI patch would then add a second ``chat`` span for that request. The
    key is held only while the stream's own step runs, never across the
    caller's code between chunks, and is released on the same task. For an
    async Bedrock request, name its chat span even though it is no longer current."""
    from struct_sdk.core import suppress_genai_token

    pair: list[Any] = []
    _contain(lambda: pair.append(suppress_genai_token(owner=owner)), "llamaindex.stream_suppress")
    return pair[0] if pair else None


def _release_suppression(pair: Any) -> None:
    from struct_sdk.core import reset_genai

    if pair is not None:
        _contain(lambda: reset_genai(pair), "llamaindex.stream_release")


class _StreamState(wrapt.ObjectProxy):
    def __init__(self, stream: Any, sid: str, chat: _Chat) -> None:
        super().__init__(stream)
        self._self_sid = sid
        self._self_chat: Optional[_Chat] = chat

    def _finish(self, error: Optional[BaseException] = None) -> None:
        chat, self._self_chat = self._self_chat, None
        if chat is None:
            return
        failure = error if not isinstance(error, (StopIteration, StopAsyncIteration, GeneratorExit)) else None
        _contain(lambda: _end_chat(self._self_sid, chat, None, ok=False, error=failure), "llamaindex.stream_close")


class _ChatStream(_StreamState):
    def __iter__(self) -> Any:
        return self

    def _step(self, method: str, *args: Any) -> Any:
        pair = _hold_suppression()
        try:
            return getattr(self.__wrapped__, method)(*args)
        except BaseException as error:
            if _stream_closed(self.__wrapped__):
                self._finish(error)
            raise
        finally:
            _release_suppression(pair)

    def __next__(self) -> Any:
        return self._step("__next__")

    def send(self, value: Any) -> Any:
        return self._step("send", value)

    def throw(self, *args: Any) -> Any:
        return self._step("throw", *args)

    def close(self) -> Any:
        result = self._step("close")
        self._finish()
        return result


class _AsyncChatStream(_StreamState):
    def __aiter__(self) -> Any:
        return self

    async def _step(self, method: str, *args: Any) -> Any:
        chat = self._self_chat
        pair = _hold_suppression(chat.span if chat is not None else None)
        try:
            return await getattr(self.__wrapped__, method)(*args)
        except BaseException as error:
            if _stream_closed(self.__wrapped__):
                self._finish(error)
            raise
        finally:
            _release_suppression(pair)

    async def __anext__(self) -> Any:
        return await self._step("__anext__")

    async def asend(self, value: Any) -> Any:
        return await self._step("asend", value)

    async def athrow(self, *args: Any) -> Any:
        return await self._step("athrow", *args)

    async def aclose(self) -> Any:
        result = await self._step("aclose")
        self._finish()
        return result


# ---------------------------------------------------------------------------
# Span lifecycle
# ---------------------------------------------------------------------------


def _method(id_: str) -> str:
    """``"FunctionAgent.run-<uuid>"`` -> ``"run"``."""
    head = id_.split("-", 1)[0]
    return head.rsplit(".", 1)[-1]


def _nearest(parent_id: Optional[str], kind: Optional[str] = None) -> tuple[Optional[str], Optional[_Open]]:
    """The nearest mapped ancestor (of ``kind`` when given) along LlamaIndex's span tree."""
    seen = 0
    with _state.lock:
        while parent_id is not None and seen < 1000:
            record = _state.mapped.get(parent_id)
            if record is not None and (kind is None or record.kind == kind):
                return parent_id, record
            parent_id = _state.parents.get(parent_id)
            seen += 1
    return None, None


def _tool_call_id(parent_id: Optional[str]) -> Optional[str]:
    seen = 0
    with _state.lock:
        while parent_id is not None and seen < 1000:
            if parent_id in _state.tool_ids:
                return _state.tool_ids[parent_id]
            if parent_id in _state.mapped:
                return None  # stop at the nearest mapped span
            parent_id = _state.parents.get(parent_id)
            seen += 1
    return None


def _start(name: str, kind: Any, parent: Optional[_Open]) -> Any:
    context = trace.set_span_in_context(parent.span) if parent is not None else None
    return _tracer.start_span(name, kind=kind, context=context)


def _session(parent: Optional[_Open]) -> Optional[str]:
    from struct_sdk.core import _current_session_id

    if parent is not None and parent.session:
        return parent.session
    return _current_session_id.get(None)


def _enter(id_: str, bound_args: Any, instance: Any, parent_id: Optional[str]) -> None:
    if _tracer is None:
        return
    _end_closed_streams()
    with _state.lock:
        _state.parents[id_] = parent_id
    method = _method(id_)
    if method == "run" and _is_agent(instance):
        _start_agent(id_, bound_args, instance, parent_id)
    elif method in ("call", "acall") and _is_tool(instance):
        _start_tool(id_, bound_args, instance, parent_id)
    elif method in ("retrieve", "aretrieve") and _is_retriever(instance):
        _start_retrieval(id_, bound_args, instance, parent_id)
    elif method == "call_tool":
        tool_id = getattr(_arguments(bound_args).get("ev"), "tool_id", None)
        if isinstance(tool_id, str) and tool_id:
            with _state.lock:
                _state.tool_ids[id_] = tool_id
    elif _is_llm(instance):
        with _state.lock:
            _state.llms[id_] = instance


def _exit(id_: str, result: Any, err: Optional[BaseException]) -> None:
    with _state.lock:
        _state.parents.pop(id_, None)
        _state.tool_ids.pop(id_, None)
        _state.llms.pop(id_, None)
        record = _state.mapped.pop(id_, None)
        chat = _state.chats.get(id_)
    if chat is not None:
        _close_chat_window(id_, chat, result, err)
    if record is None:
        return
    span = record.span
    if record.attach is not None:
        from struct_sdk.core import _detach_current_span

        token, task = record.attach
        _contain(lambda: _detach_current_span(token, task), "llamaindex.detach")
    if record.kind == "agent":
        _sweep_chats(id_)
    if err is not None and type(err).__name__ not in _CONTROL_FLOW:
        _mark_error(span, err)
    else:
        from struct_sdk.core import _safe

        _safe(lambda: _finish(record, result), site="llamaindex.finish")
    _contain(span.end, "llamaindex.end")


def _mark_error(span: Any, err: BaseException) -> None:
    err_type = type(err).__name__
    _contain(lambda: span.set_attribute("error.type", err_type), "llamaindex.error_type")
    _contain(lambda: span.set_status(StatusCode.ERROR, err_type), "llamaindex.error_status")


def _finish(record: _Open, result: Any) -> None:
    span = record.span
    if record.kind == "tool":
        if _sdk is not None and _sdk.capture_content:
            value = _tool_result_value(result)
            if value is not None:
                span.set_attribute("gen_ai.tool.call.result", json.dumps(value, default=str)[:_MAX_TOOL_FIELD])
        if getattr(result, "is_error", False) is True:
            span.set_attribute("error.type", "tool_error")
            span.set_status(StatusCode.ERROR, "tool_error")
            return
    elif record.kind == "retrieval" and isinstance(result, list):
        span.set_attribute("struct.retrieval.document_count", len(result))
        if _sdk is not None and _sdk.capture_content:
            span.set_attribute("gen_ai.retrieval.documents", truncate_and_serialize(_documents(result)))
    span.set_status(StatusCode.OK)


def _tool_result_value(output: Any) -> Any:
    """The tool's own return value (``ToolOutput.raw_output``), serialized like the
    manual tool scope; the text LlamaIndex shows the model when a tool set its own."""
    content = getattr(output, "content", None)
    raw = getattr(output, "raw_output", None)
    if raw is not None and not isinstance(raw, str):
        try:
            rendered = str(raw)
        except Exception:  # noqa: BLE001 — a hostile __str__ falls back to the text
            rendered = None
        if content is None or content == rendered:
            return raw
    return content if content is not None else raw


def _documents(nodes: list[Any]) -> list[dict[str, Any]]:
    """``gen_ai.retrieval.documents``: one ``{"id", "score"}`` object per retrieved node."""
    documents = []
    for item in nodes:
        document: dict[str, Any] = {}
        node = getattr(item, "node", item)
        node_id = getattr(node, "node_id", None) or getattr(node, "id_", None)
        if isinstance(node_id, str) and node_id:
            document["id"] = node_id
        score = getattr(item, "score", None)
        if _number(score):
            document["score"] = score
        documents.append(document)
    return documents


def _arguments(bound_args: Any) -> dict[str, Any]:
    arguments = getattr(bound_args, "arguments", None)
    return arguments if isinstance(arguments, dict) else {}


def _isinstance(instance: Any, module: str, names: tuple[str, ...]) -> bool:
    if instance is None:
        return False
    try:
        mod = __import__(module, fromlist=list(names))
        classes = tuple(getattr(mod, n) for n in names if hasattr(mod, n))
        return bool(classes) and isinstance(instance, classes)
    except Exception:  # noqa: BLE001 — an unexpected LlamaIndex layout maps nothing
        return False


def _is_agent(instance: Any) -> bool:
    return _isinstance(instance, "llama_index.core.agent.workflow", ("BaseWorkflowAgent", "AgentWorkflow"))


def _is_tool(instance: Any) -> bool:
    return _isinstance(instance, "llama_index.core.tools.types", ("BaseTool",))


def _is_retriever(instance: Any) -> bool:
    return _isinstance(instance, "llama_index.core.base.base_retriever", ("BaseRetriever",))


def _is_llm(instance: Any) -> bool:
    return _isinstance(instance, "llama_index.core.base.llms.base", ("BaseLLM",))


def _start_agent(id_: str, bound_args: Any, instance: Any, parent_id: Optional[str]) -> None:
    _, parent = _nearest(parent_id)
    name = getattr(instance, "name", None) or getattr(instance, "root_agent", None) or type(instance).__name__
    name = str(name)
    session = _session(parent)
    span = _start(f"invoke_agent {name}", trace.SpanKind.INTERNAL, parent)
    with _state.lock:
        _state.mapped[id_] = _Open(span, "agent", session)

    def set_attrs() -> None:
        span.set_attribute("gen_ai.operation.name", "invoke_agent")
        span.set_attribute("gen_ai.agent.name", name)
        description = getattr(instance, "description", None)
        if isinstance(description, str) and description:
            span.set_attribute("gen_ai.agent.description", description)
        if session:
            span.set_attribute("gen_ai.conversation.id", session)
        if _sdk is not None and _sdk.capture_content:
            arguments = _arguments(bound_args)
            # Workflow runs carry it on the start event; older releases as a kwarg.
            user_msg = (
                arguments.get("user_msg")
                or _get(arguments.get("kwargs"), "user_msg")
                or _get(arguments.get("start_event"), "user_msg")
            )
            parts = _content_parts(user_msg)
            if parts:
                span.set_attribute("gen_ai.input.messages", truncate_and_serialize([{"role": "user", "parts": parts}]))
                propagate_user_prompt_to_parent(parts)

    from struct_sdk.core import _safe

    _safe(set_attrs, site="llamaindex.agent_attrs")


def _start_tool(id_: str, bound_args: Any, instance: Any, parent_id: Optional[str]) -> None:
    from struct_sdk.core import _attach_current_span, _safe

    _, parent = _nearest(parent_id)
    metadata = getattr(instance, "metadata", None)
    name = str(getattr(metadata, "name", None) or type(instance).__name__)
    session = _session(parent)
    call_id = _tool_call_id(parent_id)
    span = _start(f"execute_tool {name}", trace.SpanKind.INTERNAL, parent)
    record = _Open(span, "tool", session)

    def set_attrs() -> None:
        span.set_attribute("gen_ai.operation.name", "execute_tool")
        span.set_attribute("gen_ai.tool.name", name)
        description = getattr(metadata, "description", None)
        if isinstance(description, str) and description:
            span.set_attribute("gen_ai.tool.description", description[:_MAX_TOOL_FIELD])
        if call_id:
            span.set_attribute("gen_ai.tool.call.id", call_id)
        if session:
            span.set_attribute("gen_ai.conversation.id", session)
        if _sdk is not None and _sdk.capture_content:
            arguments = _arguments(bound_args)
            values: Any = dict(arguments.get("kwargs") or {})
            positional = arguments.get("args")
            if positional:
                values = {"args": list(positional), **values}
            if "input" in arguments and not values:
                values = arguments["input"]
            span.set_attribute("gen_ai.tool.call.arguments", json.dumps(values, default=str)[:_MAX_TOOL_FIELD])

    _safe(set_attrs, site="llamaindex.tool_attrs")
    if call_id:
        _safe(lambda: _consume_tool_call(name, call_id), site="llamaindex.consume_tool_call")

    def attach() -> None:
        record.attach = _attach_current_span(span)

    _contain(attach, "llamaindex.tool_attach")
    with _state.lock:
        _state.mapped[id_] = record


def _start_retrieval(id_: str, bound_args: Any, instance: Any, parent_id: Optional[str]) -> None:
    from struct_sdk.core import _attach_current_span, _safe

    _, parent = _nearest(parent_id)
    name = type(instance).__name__
    session = _session(parent)
    span = _start(f"retrieval {name}", trace.SpanKind.CLIENT, parent)
    record = _Open(span, "retrieval", session)

    def set_attrs() -> None:
        span.set_attribute("gen_ai.operation.name", "retrieval")
        span.set_attribute("gen_ai.data_source.id", name)
        top_k = getattr(instance, "similarity_top_k", None)
        if top_k is None:
            top_k = getattr(instance, "_similarity_top_k", None)
        if isinstance(top_k, int) and not isinstance(top_k, bool):
            span.set_attribute("gen_ai.retrieval.top_k", top_k)
        if session:
            span.set_attribute("gen_ai.conversation.id", session)
        if _sdk is not None and _sdk.capture_content:
            query = _arguments(bound_args).get("str_or_query_bundle")
            text = query if isinstance(query, str) else getattr(query, "query_str", None)
            if isinstance(text, str) and text:
                span.set_attribute("gen_ai.retrieval.query.text", text[:_MAX_QUERY])

    _safe(set_attrs, site="llamaindex.retrieval_attrs")

    def attach() -> None:
        record.attach = _attach_current_span(span)

    _contain(attach, "llamaindex.retrieval_attach")
    with _state.lock:
        _state.mapped[id_] = record


# ---------------------------------------------------------------------------
# Chat events
# ---------------------------------------------------------------------------


def _on_event(event: Any) -> None:
    from llama_index.core.instrumentation.events.exception import ExceptionEvent
    from llama_index.core.instrumentation.events.llm import (
        LLMChatEndEvent,
        LLMChatInProgressEvent,
        LLMChatStartEvent,
    )

    if _tracer is None:
        return
    _end_closed_streams()
    span_id = getattr(event, "span_id", None)
    if not isinstance(span_id, str):
        return
    if isinstance(event, LLMChatStartEvent):
        _start_chat(span_id, event)
        return
    with _state.lock:
        chat = _state.chats.get(span_id)
    if chat is None or chat.ended:
        return
    if isinstance(event, LLMChatInProgressEvent):
        _observe_raw(chat, getattr(getattr(event, "response", None), "raw", None))
    elif isinstance(event, LLMChatEndEvent):
        _end_chat(span_id, chat, getattr(event, "response", None))
    elif isinstance(event, ExceptionEvent):
        # A returned stream failed or was closed, after its dispatcher span
        # exited. The exception itself reaches the caller unchanged; closing
        # (GeneratorExit) is teardown, anything else marks the span.
        exception = getattr(event, "exception", None)
        failure = exception if isinstance(exception, BaseException) and not isinstance(exception, GeneratorExit) else None
        _end_chat(span_id, chat, None, ok=False, error=failure)


def _start_chat(span_id: str, event: Any) -> None:
    from struct_sdk.core import (
        _attach_current_span,
        _safe,
        is_genai_suppressed,
        suppress_genai_token,
    )

    with _state.lock:
        instance = _state.llms.get(span_id)
        known = span_id in _state.parents
        if span_id in _state.chats:
            return
    # Only chats inside a dispatcher span Struct saw open: that span's exit
    # releases the window opened here.
    if instance is None or not known or is_genai_suppressed():
        return
    with _state.lock:
        parent_id = _state.parents.get(span_id)
    _, parent = _nearest(parent_id)
    run_id, run = _nearest(parent_id, "agent")
    provider = _provider(instance)
    model = _model(instance, getattr(event, "model_dict", None))
    session = _session(parent)
    span = _start(f"chat {model}", trace.SpanKind.CLIENT, parent)
    chat = _Chat(span, provider, run_id)
    with _state.lock:
        _state.chats[span_id] = chat

    def set_attrs() -> None:
        span.set_attribute("gen_ai.operation.name", "chat")
        span.set_attribute("gen_ai.provider.name", provider)
        span.set_attribute("gen_ai.request.model", model)
        if session:
            span.set_attribute("gen_ai.conversation.id", session)
        _set_request_settings(span, instance, getattr(event, "additional_kwargs", None))
        capture = _sdk is not None and _sdk.capture_content
        messages = _messages(getattr(event, "messages", None), capture)
        span.set_attribute("struct.input.message_count", len(messages))
        if not capture:
            return
        # Record the chat history, including system messages, before the span ends.
        record_content(
            _sdk, span, "gen_ai.input.messages",
            truncate_and_serialize([{"role": r, "parts": p} for r, p in messages]),
        )
        tools = _tool_definitions(_get(getattr(event, "additional_kwargs", None), "tools"))
        if tools:
            record_content(_sdk, span, "gen_ai.tool.definitions", safe_json(tools))

    _safe(set_attrs, site="llamaindex.chat_attrs")
    if run is not None:
        _safe(lambda: stamp_provider_once(run.span, provider), site="llamaindex.stamp_provider")
    propagate_provider_to_parent(provider)

    def open_window() -> None:
        attached = _attach_current_span(span)
        chat.window = (attached, suppress_genai_token())

    _contain(open_window, "llamaindex.chat_window")


def _close_chat_window(span_id: str, chat: _Chat, result: Any, err: Optional[BaseException]) -> None:
    """The LLM method's dispatcher span ended: the provider call has opened (or failed)."""
    from struct_sdk.core import _detach_current_span, reset_genai

    if chat.window is not None:
        (token, task), suppression = chat.window
        chat.window = None
        _contain(lambda: reset_genai(suppression), "llamaindex.chat_reset_suppression")
        _contain(lambda: _detach_current_span(token, task), "llamaindex.chat_detach")
    if chat.ended:
        with _state.lock:
            _state.chats.pop(span_id, None)
        return
    if err is not None:
        _end_chat(span_id, chat, None, ok=False, error=err)
    elif isinstance(result, (types.GeneratorType, types.AsyncGeneratorType)):
        # Streamed: the end event arrives while the caller iterates. A stream
        # nobody finishes ends its span when it is collected.
        def abandoned(sid: str = span_id) -> None:
            with _state.lock:
                current = _state.chats.get(sid)
            if current is not None and not current.ended:
                _end_chat(sid, current, None, ok=False)

        try:
            chat.finalizer = weakref.finalize(result, abandoned)
            chat.stream = weakref.ref(result)
            with _state.lock:
                _state.streams[result] = (span_id, chat)
        except TypeError:
            _end_chat(span_id, chat, None, ok=False)
    else:
        _end_chat(span_id, chat, None, ok=False)


def _stream_closed(stream: Any) -> bool:
    """A generator closed or finished (its frame is gone) while its chat is still open:
    closing a stream before its first item emits no LlamaIndex event at all."""
    if stream is None:
        return False  # collected: its finalizer ends the chat
    frame = getattr(stream, "gi_frame", None) if isinstance(stream, types.GeneratorType) else getattr(stream, "ag_frame", None)
    return frame is None


def _end_closed_streams() -> None:
    # Normal returned facades leave this index immediately. Only raw streams
    # (for example from references cached before init) need the fallback sweep.
    with _state.lock:
        pending = [(stream, sid, chat) for stream, (sid, chat) in _state.streams.items()]
    for stream, sid, chat in pending:
        if not chat.ended and _stream_closed(stream):
            _end_chat(sid, chat, None, ok=False)


def _sweep_chats(run_id: str) -> None:
    with _state.lock:
        orphans = [(sid, c) for sid, c in _state.chats.items() if c.run_id == run_id and not c.ended]
    for sid, chat in orphans:
        _end_chat(sid, chat, None, ok=False)


def _end_chat(span_id: str, chat: _Chat, response: Any, ok: bool = True, error: Optional[BaseException] = None) -> None:
    from struct_sdk.core import _safe

    with _state.lock:
        if chat.ended:
            return
        chat.ended = True
        if chat.window is None:
            _state.chats.pop(span_id, None)
        stream = chat.stream() if chat.stream is not None else None
        if stream is not None:
            _state.streams.pop(stream, None)
    chat.stream = None
    if chat.finalizer is not None:
        _contain(chat.finalizer.detach, "llamaindex.finalizer_detach")
    span = chat.span
    if error is not None:
        _mark_error(span, error)
    if response is not None:
        _safe(lambda: _set_response_attrs(chat, response), site="llamaindex.chat_response")
        _safe(lambda: span.set_status(StatusCode.OK), site="llamaindex.chat_ok")
    elif ok is False:
        _safe(lambda: _set_partial_response(chat), site="llamaindex.chat_usage")
    _contain(span.end, "llamaindex.chat_end")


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


def _llm_package(instance: Any) -> Optional[str]:
    """The ``llama_index.llms.<package>`` of the nearest LlamaIndex LLM class in the
    instance's class hierarchy, so an app's own subclass keeps its provider."""
    for cls in type(instance).__mro__:
        parts = (getattr(cls, "__module__", None) or "").split(".")
        if len(parts) > 2 and parts[0] == "llama_index" and parts[1] == "llms":
            return parts[2]
    return None


def _provider(instance: Any) -> str:
    package = _llm_package(instance)
    if package is None:
        return "unknown"
    return _PROVIDER_NAMES.get(package, package)


def _is_openai_family(instance: Any) -> bool:
    """LlamaIndex's ``OpenAI`` LLM and its subclasses (Azure, OpenAI-like providers)."""
    return any(
        cls.__name__ == "OpenAI" and (getattr(cls, "__module__", None) or "").startswith("llama_index.llms.openai.")
        for cls in type(instance).__mro__
    )


def _model(instance: Any, model_dict: Any) -> str:
    for value in (getattr(instance, "model", None), _get(model_dict, "model"), _get(model_dict, "model_name")):
        if isinstance(value, str) and value:
            return value
    return "unknown"


_SETTINGS = ("temperature", "top_p", "top_k", "frequency_penalty", "presence_penalty", "max_tokens", "seed")


def _effective_settings(instance: Any, call_kwargs: Any) -> dict[str, Any]:
    """The request settings the LLM sends, in its own precedence. LlamaIndex's
    ``OpenAI._get_model_kwargs``: the call's kwargs over the instance's temperature,
    the instance's ``max_tokens`` over the call's, then ``additional_kwargs`` over
    everything. Anthropic's ``_get_all_kwargs`` and most other integrations: the
    instance's fields, then ``additional_kwargs``, then the call's kwargs."""
    fields = {key: getattr(instance, key, None) for key in _SETTINGS}
    fields = {key: value for key, value in fields.items() if value is not None}
    additional = _get(instance, "additional_kwargs")
    additional = dict(additional) if isinstance(additional, dict) else {}
    call = dict(call_kwargs) if isinstance(call_kwargs, dict) else {}
    if _is_openai_family(instance):
        merged = {"temperature": fields.get("temperature"), **call}
        if fields.get("max_tokens") is not None:
            merged["max_tokens"] = fields["max_tokens"]
        merged.update(additional)
    else:
        merged = {**fields, **additional, **call}
    if merged.get("max_tokens") is None and merged.get("max_completion_tokens") is not None:
        merged["max_tokens"] = merged["max_completion_tokens"]
    return merged


def _set_request_settings(span: Any, instance: Any, call_kwargs: Any) -> None:
    settings = _effective_settings(instance, call_kwargs)
    for key, attribute in (
        ("temperature", "gen_ai.request.temperature"),
        ("top_p", "gen_ai.request.top_p"),
        ("frequency_penalty", "gen_ai.request.frequency_penalty"),
        ("presence_penalty", "gen_ai.request.presence_penalty"),
    ):
        value = settings.get(key)
        if _number(value):
            span.set_attribute(attribute, value)
    for key, attribute in (
        ("max_tokens", "gen_ai.request.max_tokens"),
        ("top_k", "gen_ai.request.top_k"),
        ("seed", "gen_ai.request.seed"),
    ):
        value = settings.get(key)
        if isinstance(value, int) and not isinstance(value, bool):
            span.set_attribute(attribute, value)


def _observe_raw(chat: _Chat, raw: Any) -> None:
    """Merge one raw provider payload (a full response or one stream chunk)."""
    if raw is None:
        return
    message = _get(raw, "message")
    for usage in (_get(raw, "usage"), _get(message, "usage")):
        if usage is None:
            continue
        for key in ("prompt_tokens", "completion_tokens", "input_tokens", "output_tokens",
                    "cache_read_input_tokens", "cache_creation_input_tokens"):
            value = _int(_get(usage, key))
            if value:
                chat.usage[key] = max(chat.usage.get(key, 0), value)
        for details, key, name in (
            ("prompt_tokens_details", "cached_tokens", "cached"),
            ("input_tokens_details", "cached_tokens", "responses_cached"),
            ("completion_tokens_details", "reasoning_tokens", "reasoning"),
            ("output_tokens_details", "reasoning_tokens", "reasoning"),
        ):
            value = _int(_get(_get(usage, details), key))
            if value:
                chat.usage[name] = max(chat.usage.get(name, 0), value)
        if _get(usage, "input_tokens_details") is not None:
            chat.usage["responses_shape"] = 1
    for source in (raw, message):
        for key, attr in (("id", "response_id"), ("model", "response_model")):
            value = _get(source, key)
            if isinstance(value, str) and value and getattr(chat, attr) is None:
                setattr(chat, attr, value)
    choices = _get(raw, "choices")
    if isinstance(choices, list) and choices:
        reason = _get(choices[0], "finish_reason")
        if isinstance(reason, str) and reason:
            chat.finish = reason
    for reason in (_get(raw, "stop_reason"), _get(_get(raw, "delta"), "stop_reason")):
        if isinstance(reason, str) and reason:
            chat.finish = reason


def _set_partial_response(chat: _Chat) -> None:
    """What an unfinished or failed stream reported before it stopped."""
    _set_usage(chat)
    if chat.response_id:
        chat.span.set_attribute("gen_ai.response.id", chat.response_id)
    if chat.response_model:
        chat.span.set_attribute("gen_ai.response.model", chat.response_model)


def _set_usage(chat: _Chat) -> None:
    usage, span = chat.usage, chat.span
    if not usage:
        return
    cache_read = usage.get("cache_read_input_tokens", 0)
    cache_write = usage.get("cache_creation_input_tokens", 0)
    if "prompt_tokens" in usage or "completion_tokens" in usage:
        input_tokens, output_tokens = usage.get("prompt_tokens", 0), usage.get("completion_tokens", 0)
        cache_read = usage.get("cached", 0) or cache_read
    elif usage.get("responses_shape"):
        # OpenAI Responses: input_tokens already includes the cached tokens.
        input_tokens, output_tokens = usage.get("input_tokens", 0), usage.get("output_tokens", 0)
        cache_read = usage.get("responses_cached", 0)
    else:
        # Anthropic: input_tokens excludes cache reads and writes.
        input_tokens = usage.get("input_tokens", 0) + cache_read + cache_write
        output_tokens = usage.get("output_tokens", 0)
    span.set_attribute("gen_ai.usage.input_tokens", input_tokens)
    span.set_attribute("gen_ai.usage.output_tokens", output_tokens)
    if cache_read:
        span.set_attribute("gen_ai.usage.cache_read.input_tokens", cache_read)
    if cache_write:
        span.set_attribute("gen_ai.usage.cache_creation.input_tokens", cache_write)
    if usage.get("reasoning"):
        span.set_attribute("gen_ai.usage.reasoning.output_tokens", usage["reasoning"])


def _set_response_attrs(chat: _Chat, response: Any) -> None:
    span = chat.span
    _observe_raw(chat, _get(response, "raw"))
    additional = _get(response, "additional_kwargs")
    for key in ("prompt_tokens", "completion_tokens"):
        value = _int(_get(additional, key))
        if value and key not in chat.usage:
            chat.usage[key] = value
    _set_usage(chat)
    if chat.response_id:
        span.set_attribute("gen_ai.response.id", chat.response_id)
    if chat.response_model:
        span.set_attribute("gen_ai.response.model", chat.response_model)
    message = _get(response, "message")
    capture = _sdk is not None and _sdk.capture_content
    # Without capture only the tool calls' names and ids are read (structural).
    parts = _message_parts(message, "assistant", capture)
    if chat.finish is None and any(p.get("type") == "tool_call" for p in parts):
        chat.finish = "tool_calls"
    if chat.finish:
        span.set_attribute("gen_ai.response.finish_reasons", [chat.finish])
    _queue_tool_calls(parts)
    if not capture:
        return
    finish = _CHOICE_FINISH_REASONS.get(chat.finish or "", "stop")
    record_content(
        _sdk, span, "gen_ai.output.messages",
        truncate_and_serialize([{"role": "assistant", "parts": parts, "finish_reason": finish}]),
    )


def _tool_definitions(tools: Any) -> list[dict[str, Any]]:
    """The provider's tool specs in the conventions' flat shape
    (``{"type": "function", "name", "description", "parameters"}``): Chat
    Completions nests them under ``function``, Anthropic names the schema
    ``input_schema``."""
    if not isinstance(tools, (list, tuple)):
        return []
    definitions = []
    for tool in tools:
        if not isinstance(tool, dict):
            continue
        nested = tool.get("function")
        function: dict[str, Any] = nested if isinstance(nested, dict) else tool
        name = function.get("name")
        if not isinstance(name, str) or not name:
            continue
        definition: dict[str, Any] = {"type": "function", "name": name}
        if function.get("description") is not None:
            definition["description"] = function["description"]
        parameters = function.get("parameters", function.get("input_schema"))
        if parameters is not None:
            definition["parameters"] = parameters
        definitions.append(definition)
    return definitions


def _consume_tool_call(name: str, call_id: str) -> None:
    """The run executed this call itself: its queued id is spent, so a
    later ``struct.tool()`` cannot link to it."""
    from struct_sdk.core import _pending_tool_calls

    pending = _pending_tool_calls.get()
    if pending is not None:
        pending.consume(name, call_id)


def _queue_tool_calls(parts: list[dict[str, Any]]) -> None:
    """Queue tool-call ids for ``struct.tool()``."""
    from struct_sdk.core import _ambient_pending_tool_calls

    calls = [
        (p["name"], p["id"])
        for p in parts
        if p.get("type") == "tool_call" and isinstance(p.get("name"), str) and isinstance(p.get("id"), str) and p["id"]
    ]
    if not calls:
        return
    _ambient_pending_tool_calls().enqueue(calls)


# ---------------------------------------------------------------------------
# ChatMessage -> spec parts
# ---------------------------------------------------------------------------


def _arguments_value(raw: Any) -> Any:
    if isinstance(raw, str):
        try:
            return json.loads(raw) if raw else {}
        except (TypeError, ValueError):
            return raw
    return raw


def _block_part(block: Any, capture: bool = True) -> Optional[dict[str, Any]]:
    """One content block as a spec part; without ``capture`` only a tool call's
    name and id (structural, never content)."""
    kind = _get(block, "block_type")
    if kind == "tool_call":
        part: dict[str, Any] = {"type": "tool_call", "name": _get(block, "tool_name") or ""}
        if _get(block, "tool_call_id"):
            part["id"] = _get(block, "tool_call_id")
        if capture:
            part["arguments"] = _arguments_value(_get(block, "tool_kwargs"))
        return part
    if not capture:
        return None
    if kind == "text":
        text = _get(block, "text")
        return {"type": "text", "content": text} if text else None
    if kind == "image":
        url = _get(block, "url")
        if url:
            return {"type": "uri", "modality": "image", "uri": str(url)}
        return {"type": "blob", "modality": "image", "mime_type": _get(block, "image_mimetype")}
    if kind in ("thinking", "redacted_thinking"):
        return None  # reasoning is never emitted
    return {"type": kind if isinstance(kind, str) else "unknown"}


def _content_parts(content: Any, capture: bool = True) -> list[dict[str, Any]]:
    if content is None:
        return []
    if isinstance(content, str):
        return [{"type": "text", "content": content}] if content and capture else []
    blocks = _get(content, "blocks")
    if isinstance(blocks, list):
        return [p for p in (_block_part(b, capture) for b in blocks) if p is not None]
    return [{"type": "text", "content": str(content)}] if capture else []


def _message_parts(message: Any, role: str, capture: bool = True) -> list[dict[str, Any]]:
    """A message's spec parts; without ``capture`` only its tool calls' names and ids."""
    if role == "tool":
        if not capture:
            return []
        part: dict[str, Any] = {"type": "tool_call_response"}
        call_id = _get(_get(message, "additional_kwargs"), "tool_call_id")
        if isinstance(call_id, str) and call_id:
            part["id"] = call_id
        part["response"] = _get(message, "content")
        return [part]
    parts = _content_parts(message, capture)
    if role == "assistant" and not any(p.get("type") == "tool_call" for p in parts):
        for call in _get(_get(message, "additional_kwargs"), "tool_calls") or []:
            function = _get(call, "function")
            tool_call: dict[str, Any] = {"type": "tool_call", "name": _get(function, "name") or ""}
            if _get(call, "id"):
                tool_call["id"] = _get(call, "id")
            if capture:
                tool_call["arguments"] = _arguments_value(_get(function, "arguments"))
            parts.append(tool_call)
    return parts


def _messages(messages: Any, capture: bool = True) -> list[tuple[str, list[dict[str, Any]]]]:
    """``(role, parts)`` per mappable message; a message that fails to map is skipped.
    Without ``capture`` no message content is walked (the parts are empty)."""
    out: list[tuple[str, list[dict[str, Any]]]] = []
    if not isinstance(messages, list):
        return out
    for message in messages:
        try:
            raw_role = _get(message, "role")
            raw_role = getattr(raw_role, "value", raw_role)
            if not isinstance(raw_role, str):
                continue
            role = _ROLES.get(raw_role, raw_role)
            out.append((role, _message_parts(message, role) if capture else []))
        except Exception:  # noqa: BLE001 — a hostile message loses its content, not the call
            continue
    return out
