"""LangChain auto-instrumentation via the official BaseCallbackHandler API.

LangChain supplies a run ID and parent run ID with its callbacks. Struct uses
those IDs to connect spans for chains, models, tools and retrievers. This
preserves the run tree even when LangGraph schedules work in another task.

Auto-applied by ``struct.init()`` when ``langchain-core`` is installed.
"""

from __future__ import annotations

import contextvars
import copy
import functools
import json
import logging
import re
import sys
import uuid
from typing import TYPE_CHECKING, Any, Mapping, Optional, cast
from uuid import UUID

import wrapt
from opentelemetry import trace
from opentelemetry.trace import StatusCode

from struct_sdk._genai_content import (
    record_span_error,
    stamp_provider_once,
    truncate_and_serialize,
)
from struct_sdk._operation_details import record_content

if TYPE_CHECKING:
    from struct_sdk.core import StructSDK

logger = logging.getLogger("struct_sdk.langchain")



# ---------------------------------------------------------------------------
# Module state — handler + configure-wrapper bookkeeping
# ---------------------------------------------------------------------------

_STRUCT_WRAPPED = "_struct_wrapped_configure"
_active_handler: Optional["StructCallbackHandler"] = None
# (cls, original_classmethod) tuples so we can restore on unpatch.
_patched_configures: list[tuple[type, Any]] = []
# (cls, attribute, original) for the wrappers of _wrap_tool_runs, _wrap_model_starts and _wrap_chat_runs.
_patched_runs: list[tuple[type, str, Any]] = []
# The tool runs started under the innermost BaseTool.run / arun call, as
# (handler, run key, run state); see _wrap_tool_runs.
_tool_scope: contextvars.ContextVar[Optional[list[tuple[Any, str, Any]]]] = contextvars.ContextVar(
    "struct_langchain_tool_scope", default=None
)
# The chat runs started under the innermost BaseChatModel.agenerate call, as
# (handler, run ID); see _wrap_chat_runs.
_chat_scope: contextvars.ContextVar[Optional[list[tuple[Any, UUID]]]] = contextvars.ContextVar(
    "struct_langchain_chat_scope", default=None
)


def get_langchain_handler() -> Optional["StructCallbackHandler"]:
    """The currently-registered callback handler, or None if not initialized.

    Exported so callers can attach it explicitly via
    ``runnable.invoke(x, config={"callbacks": [struct_sdk.get_langchain_handler()]})``
    if global injection isn't in play for some reason.
    """
    return _active_handler


def patch(sdk: StructSDK) -> None:
    """Install a StructCallbackHandler as a global LangChain callback.

    Wraps ``CallbackManager.configure`` (and its async counterpart) so every
    invoke/stream/batch call picks up our handler as an inheritable
    callback.
    """
    global _active_handler

    import langchain_core
    from langchain_core.callbacks.manager import (
        AsyncCallbackManager,
        CallbackManager,
    )

    if getattr(langchain_core, "__struct_patched", False):
        _active_handler = _build_handler(sdk)
        return

    _active_handler = _build_handler(sdk)

    for target in (CallbackManager, AsyncCallbackManager):
        original_cm = target.__dict__.get("configure")
        if original_cm is None:
            continue
        # Marker lives on the underlying function so the classmethod wrapper
        # is transparent to the idempotency check.
        original_func = getattr(original_cm, "__func__", original_cm)
        if getattr(original_func, _STRUCT_WRAPPED, False):
            continue

        def _make_wrapper(orig_func: Any) -> Any:
            def wrapped(
                cls: Any,
                inheritable_callbacks: Any = None,
                local_callbacks: Any = None,
                *args: Any,
                **kwargs: Any,
            ) -> Any:
                # Our handler injection/stripping must NEVER break the host's
                # configure(). It runs on the invoke/stream/batch path and,
                # unlike the on_* callbacks, has no ``raise_error=False`` net.
                # _inject_handler / _strip_struct read ``h.name`` / ``.handlers``
                # on host-owned callback objects via ``getattr(..., default)``,
                # which swallows only AttributeError — a getter raising anything
                # else (hostile/lazy/proxy handler) would abort a host call that
                # LangChain's own configure (which never reads ``.name``) would
                # have completed. Degrade ATOMICALLY: on any failure fall through
                # with the ORIGINAL args (both rebind only if both succeed).
                # Mirrors langchain.ts's resolveConfigureHandlerArgs guard.
                try:
                    new_inheritable = _inject_handler(
                        inheritable_callbacks, _active_handler
                    )
                    new_local = _strip_struct(local_callbacks)
                    inheritable_callbacks, local_callbacks = new_inheritable, new_local
                except Exception:  # noqa: BLE001 — never break the host's configure()
                    pass
                return orig_func(
                    cls,
                    inheritable_callbacks,
                    local_callbacks,
                    *args,
                    **kwargs,
                )

            setattr(wrapped, _STRUCT_WRAPPED, True)
            return classmethod(wrapped)

        _patched_configures.append((target, original_cm))
        setattr(target, "configure", _make_wrapper(original_func))

    for wrap in (_wrap_tool_runs, _wrap_model_starts, _wrap_chat_runs):
        try:
            wrap()
        except Exception:  # noqa: BLE001 — spans still come from the callbacks
            logger.debug("Struct SDK could not apply %s", wrap.__name__, exc_info=True)

    langchain_core.__struct_patched = True  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]


def unpatch() -> None:
    """Restore the original CallbackManager.configure. Primarily for tests."""
    global _active_handler

    while _patched_configures:
        cls, original_cm = _patched_configures.pop()
        try:
            setattr(cls, "configure", original_cm)
        except Exception:  # noqa: BLE001
            pass
    while _patched_runs:
        cls, attribute, original = _patched_runs.pop()
        try:
            setattr(cls, attribute, original)
        except Exception:  # noqa: BLE001
            pass

    try:
        import langchain_core
    except ImportError:
        _active_handler = None
        return

    _active_handler = None
    langchain_core.__struct_patched = False  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]


def _build_handler(sdk: StructSDK) -> "StructCallbackHandler":
    return StructCallbackHandler(
        sdk,
        sdk.get_tracer("struct-sdk-langchain"),
        sdk.get_logger("struct-sdk-langchain") if sdk.emit_events else None,
    )


def _wrap_tool_runs() -> None:
    """Give every LangChain tool call a cleanup point that always runs.

    ``BaseTool.run`` and ``arun`` report ``Exception`` and ``KeyboardInterrupt``
    to the callbacks, but not ``asyncio.CancelledError`` (a timeout around
    ``tool.ainvoke()``, a client disconnect) or other ``BaseException``s:
    neither ``on_tool_end`` nor ``on_tool_error`` fires. The tool span, current
    since ``on_tool_start``, would then stay current in the surviving caller
    and never end. These wrappers only close what the callbacks left open, on
    the task that ran the tool's start callback; every span still comes from
    the callbacks."""
    from langchain_core.tools import BaseTool

    for attribute, make in (("run", _sync_tool_run), ("arun", _async_tool_run)):
        original = BaseTool.__dict__.get(attribute)
        if original is None or getattr(original, _STRUCT_WRAPPED, False):
            continue
        wrapper = make(original)
        setattr(wrapper, _STRUCT_WRAPPED, True)
        _patched_runs.append((BaseTool, attribute, original))
        setattr(BaseTool, attribute, wrapper)


def _sync_tool_run(original: Any) -> Any:
    @functools.wraps(original)
    def run(self: Any, *args: Any, **kwargs: Any) -> Any:
        scope, token = _open_tool_scope()
        try:
            result = original(self, *args, **kwargs)
        except BaseException as error:
            _close_tool_scope(scope, token, error)
            raise
        _close_tool_scope(scope, token, None)
        return result

    return run


def _async_tool_run(original: Any) -> Any:
    @functools.wraps(original)
    async def arun(self: Any, *args: Any, **kwargs: Any) -> Any:
        scope, token = _open_tool_scope()
        try:
            result = await original(self, *args, **kwargs)
        except BaseException as error:
            _close_tool_scope(scope, token, error)
            raise
        _close_tool_scope(scope, token, None)
        return result

    return arun


def _open_tool_scope() -> tuple[Optional[list[tuple[Any, str, Any]]], Any]:
    try:
        scope: list[tuple[Any, str, Any]] = []
        return scope, _tool_scope.set(scope)
    except Exception:  # noqa: BLE001 — never fail the host's tool call
        return None, None


def _close_tool_scope(
    scope: Optional[list[tuple[Any, str, Any]]], token: Any, error: Optional[BaseException]
) -> None:
    if scope is None:
        return
    from struct_sdk._genai_content import _contain

    for handler, key, state in reversed(scope):
        # Restore the host's context independently of telemetry finalization.
        # A broken cleanup must not leave a cancelled tool current in a caller
        # that catches cancellation and continues with fallback work.
        _contain(functools.partial(_release_run_context, state), site="langchain.restore_tool_context")
        _contain(
            functools.partial(handler._close_unreported_tool, key, state, error),
            site="langchain.close_tool_scope",
        )
    _contain(functools.partial(_tool_scope.reset, token), site="langchain.reset_tool_scope")


# What a callback manager is told when a model run starts, by event.
_MODEL_STARTS = {
    "on_chat_model_start": ("serialized", "messages", "run_id"),
    "on_llm_start": ("serialized", "prompts", "run_id"),
}


def _wrap_model_starts() -> None:
    """Tell Struct's handler about a model run last when it starts, and first
    from then on.

    In between, a provider request in the run's context is LangChain's own.
    The app's callbacks run in that context too, and a model call they make is
    the app's. This order also leaves no run open when a callback refuses the
    call (``raise_error``), and hides Struct's inline handler from
    ``AsyncCallbackManager.on_llm_start``, which skips every handler that is
    not inline once there is one that is."""
    from langchain_core.callbacks.manager import AsyncCallbackManager, CallbackManager

    for cls, make in ((CallbackManager, _sync_model_start), (AsyncCallbackManager, _async_model_start)):
        for event in _MODEL_STARTS:
            original = cls.__dict__.get(event)
            if original is None or getattr(original, _STRUCT_WRAPPED, False):
                continue
            wrapper = make(original, event)
            setattr(wrapper, _STRUCT_WRAPPED, True)
            _patched_runs.append((cls, event, original))
            setattr(cls, event, wrapper)


def _sync_model_start(original: Any, event: str) -> Any:
    @functools.wraps(original)
    def start(self: Any, *args: Any, **kwargs: Any) -> Any:
        app, ours = _split_handlers(self)
        runs = original(app, *args, **kwargs)
        _start_model_runs(ours, runs, event, args, kwargs)
        return runs

    return start


def _async_model_start(original: Any, event: str) -> Any:
    @functools.wraps(original)
    async def start(self: Any, *args: Any, **kwargs: Any) -> Any:
        app, ours = _split_handlers(self)
        runs = await original(app, *args, **kwargs)
        _start_model_runs(ours, runs, event, args, kwargs)
        return runs

    return start


def _split_handlers(manager: Any) -> tuple[Any, list[Any]]:
    """A callback manager with the app's handlers only, and Struct's handlers."""
    try:
        ours = [h for h in manager.handlers if isinstance(h, StructCallbackHandler)]
        if not ours:
            return manager, ours
        app = copy.copy(manager)
        app.handlers = [h for h in manager.handlers if not isinstance(h, StructCallbackHandler)]
        return app, ours
    except Exception:  # noqa: BLE001 — LangChain then runs the handlers in its own order
        return manager, []


def _start_model_runs(ours: list[Any], runs: Any, event: str, args: tuple, kwargs: dict) -> None:
    from struct_sdk._genai_content import _contain
    from struct_sdk.core import _OwnedCall

    def start() -> None:
        names = _MODEL_STARTS[event]
        # One for all prompts: LangChain reports the first end once every request was made.
        call: dict[str, Any] = {**dict(zip(names, args)), **kwargs, "struct_owned_call": _OwnedCall()}
        serialized, inputs, _ = (call.pop(name, None) for name in names)
        for run, run_input in zip(runs, inputs):
            run.handlers = [*ours, *run.handlers]
            for handler in ours:
                getattr(handler, event)(
                    serialized,
                    [run_input],
                    run_id=run.run_id,
                    parent_run_id=run.parent_run_id,
                    tags=run.tags,
                    metadata=run.metadata,
                    **call,
                )

    _contain(start, site="langchain.start_model_runs")


# What a model class for LangChain implements. It makes its provider requests in these.
_MODEL_METHODS = {
    *("_generate", "_agenerate", "_stream", "_astream", "_call", "_acall"),
    *("_stream_chat_model_events", "_astream_chat_model_events"),
}


def _model_is_asking() -> bool:
    """Whether a LangChain model makes the current call, and not the app: its callback, or
    its code between the pieces of a streamed answer, where the model's method is suspended."""
    try:
        from langchain_core.language_models import BaseLanguageModel

        frame: Any = sys._getframe(1)
        while frame is not None and frame.f_globals.get("__name__") != "langchain_core.callbacks.manager":
            if frame.f_code.co_name in _MODEL_METHODS and isinstance(frame.f_locals.get("self"), BaseLanguageModel):
                return True
            frame = frame.f_back
    except Exception:  # noqa: BLE001 — never fail the host's call
        pass
    return False


def _wrap_chat_runs() -> None:
    """End the chat runs that a cancelled ``BaseChatModel.agenerate`` abandons.

    Before langchain-core 1.9.2, a timeout around ``model.ainvoke()`` or a
    client disconnect fires neither ``on_llm_end`` nor ``on_llm_error``. The
    chat span would never end, and the run would keep owning the model calls
    the surviving caller makes, such as a fallback.

    Waits for the app to import the chat models: they load much more of
    LangChain and, before 1.7, ``transformers`` if it is installed."""
    from struct_sdk._genai_content import _contain

    wrapt.register_post_import_hook(
        lambda module: _contain(lambda: _wrap_agenerate(module.BaseChatModel), site="langchain.wrap_chat_runs"),
        "langchain_core.language_models.chat_models",
    )


def _wrap_agenerate(chat_model: Any) -> None:
    from struct_sdk._genai_content import _contain

    original = chat_model.__dict__.get("agenerate")
    unpatched = _active_handler is None
    if unpatched or original is None or getattr(original, _STRUCT_WRAPPED, False):
        return

    @functools.wraps(original)
    async def agenerate(self: Any, *args: Any, **kwargs: Any) -> Any:
        runs: list[tuple[Any, UUID]] = []
        token = _chat_scope.set(runs)
        try:
            return await original(self, *args, **kwargs)
        except BaseException as error:
            for handler, run_id in runs:
                # Does nothing for a run whose end LangChain reported.
                _contain(
                    functools.partial(handler.on_llm_error, error, run_id=run_id),
                    site="langchain.end_abandoned_chat",
                )
            raise
        finally:
            _contain(functools.partial(_chat_scope.reset, token), site="langchain.reset_chat_scope")

    setattr(agenerate, _STRUCT_WRAPPED, True)
    _patched_runs.append((chat_model, "agenerate", original))
    chat_model.agenerate = agenerate


def _strip_struct(cbs: Any) -> Any:
    """Remove any handler named 'struct' from a local callbacks list.

    Called by the configure wrapper after injecting our handler as inheritable,
    so a user-supplied ``config={"callbacks": [get_langchain_handler()]}`` does
    not end up with the handler in BOTH the inheritable and local lists — which
    would cause every ``on_*`` callback to fire twice.
    """
    if isinstance(cbs, list):
        return [h for h in cbs if getattr(h, "name", None) != "struct"]
    return cbs


def _inject_handler(existing: Any, handler: Optional["StructCallbackHandler"]) -> Any:
    """Merge our handler into the inheritable_handlers argument, with de-dup."""
    if handler is None:
        return existing
    if existing is None:
        return [handler]
    if isinstance(existing, list):
        if any(getattr(h, "name", None) == "struct" for h in existing):
            return existing
        return [*existing, handler]
    add = getattr(existing, "add_handler", None)
    handlers = getattr(existing, "handlers", []) or []
    if callable(add) and not any(
        getattr(h, "name", None) == "struct" for h in handlers
    ):
        try:
            add(handler, True)
        except Exception:  # noqa: BLE001
            pass
    return existing


# ---------------------------------------------------------------------------
# Provider / model detection
# ---------------------------------------------------------------------------
# Values MUST be `gen_ai.provider.name` well-known values from the OTel GenAI
# registry. The attribute MOVED repositories: it now lives in
# open-telemetry/semantic-conventions-genai, and the old core-repo path
# (semantic-conventions/model/gen-ai/registry.yaml) returns HTTP 404 — verified
# 2026-11-30, along with the live file (56,285 bytes).
#
# RE-READ AGAINST THE LIVE REGISTRY 2026-11-30. It defines exactly SEVENTEEN
# members: openai, gcp.gen_ai, gcp.vertex_ai, gcp.gemini, anthropic, cohere,
# azure.ai.inference, azure.ai.openai, ibm.watsonx.ai, aws.bedrock, perplexity,
# x_ai, deepseek, groq, mistral, moonshot_ai, ollama.
#
# Two corrections to what this comment used to assert, both verified at source:
#   * `mistral_ai` IS NOT a registry value and never appears in the live file;
#     the registry value for this vendor is `mistral` (`- id: mistral` /
#     `value: "mistral"`). The 2026-09-30 note below had it exactly backwards,
#     and it is the origin of the `mistral_ai` mappings in this module.
#   * `ollama` IS a registry value now, so calling it an open-enum extension is
#     stale. `fireworks` and `together` remain genuine extensions.
#
# ⚠️ THE MAPPINGS BELOW STILL EMIT `mistral_ai`, DELIBERATELY. Only the false
# claim is corrected here, not the emitted value: renaming it retires a live
# GenAiProvider rollup series, which needs a human and a migration.
#
# Historical note, kept because it explains the mapping's provenance: on
# 2026-09-30 `gcp.generative_ai` was corrected to `gcp.gemini`
# (ChatGoogleGenerativeAI targets generativelanguage.googleapis.com, which is
# exactly when the spec says gcp.gemini) — that correction was right and
# stands. The `mistral -> mistral_ai` correction made at the same time was
# wrong, as above.
_PROVIDER_MAP: dict[str, str] = {
    "ChatOpenAI": "openai",
    "AzureChatOpenAI": "azure.ai.openai",
    "ChatAnthropic": "anthropic",
    "ChatGoogleGenerativeAI": "gcp.gemini",
    "ChatVertexAI": "gcp.vertex_ai",
    "ChatCohere": "cohere",
    "ChatMistralAI": "mistral_ai",
    "ChatGroq": "groq",
    "ChatBedrock": "aws.bedrock",
    "ChatBedrockConverse": "aws.bedrock",
    "BedrockChat": "aws.bedrock",
    "ChatFireworks": "fireworks",
    "ChatTogether": "together",
    "ChatOllama": "ollama",
    "ChatDeepSeek": "deepseek",
}

_MODULE_PROVIDER_MAP: dict[str, str] = {
    "openai": "openai",
    "anthropic": "anthropic",
    # Order matters: first matching segment wins. langchain_google_vertexai
    # splits into [langchain, google, vertexai], so "vertexai" must precede
    # "google" or Vertex traffic is labelled gcp.gemini (the AI Studio endpoint).
    "vertexai": "gcp.vertex_ai",
    "google": "gcp.gemini",
    "cohere": "cohere",
    # The partner package is langchain_mistralai, whose segment is "mistralai".
    "mistralai": "mistral_ai",
    "mistral": "mistral_ai",
    "groq": "groq",
    "bedrock": "aws.bedrock",
    "fireworks": "fireworks",
    "together": "together",
    "ollama": "ollama",
    "deepseek": "deepseek",
}


def _detect_provider_from_serialized(serialized: Optional[dict[str, Any]]) -> str:
    if not isinstance(serialized, dict):
        return "langchain"
    cls_name = _extract_class_name(serialized)
    if cls_name in _PROVIDER_MAP:
        return _PROVIDER_MAP[cls_name]
    ids = serialized.get("id")
    module_path = ids[0] if isinstance(ids, list) and ids else ""
    # SEGMENT-exact matching, scoped to langchain partner packages — plain
    # substring classified lookalikes (``langchain_notopenai`` -> openai,
    # ``my_google_proxy`` -> google), and the value now gets write-once
    # stamped onto agent spans, so a false positive is sticky.
    if module_path == "langchain" or module_path.startswith(("langchain_", "langchain.")):
        segments = [seg for seg in re.split(r"[._]", module_path) if seg]
        for key, provider in _MODULE_PROVIDER_MAP.items():
            if key in segments:
                return provider
    return "langchain"


def _extract_class_name(serialized: Optional[dict[str, Any]]) -> str:
    """Last segment of ``serialized['id']`` is the class name. Handles None."""
    if not isinstance(serialized, dict):
        return ""
    ids = serialized.get("id")
    if isinstance(ids, list) and ids:
        last = ids[-1]
        if isinstance(last, str):
            return last
    name = serialized.get("name")
    return name if isinstance(name, str) else ""


_AGENT_CLASSES = {
    "AgentExecutor",
    "CompiledStateGraph",
    "CompiledGraph",
    "Pregel",
    "LangGraph",
}

# LangChain/LangGraph fires chain-start for every internal Runnable. In Python,
# ``serialized`` is usually ``None`` for these, so we filter on run_name via a
# denylist.
_INTERNAL_RUN_NAMES = {
    # Runnable wiring/plumbing
    "RunnableSequence",
    "RunnableLambda",
    "RunnablePassthrough",
    "RunnableParallel",
    "RunnableBinding",
    "RunnableMap",
    "RunnableAssign",
    "RunnableBranch",
    "RunnableWithFallbacks",
    "RunnableEach",
    "RunnablePick",
    "RunnableGenerator",
    # Prompt templates
    "Prompt",
    "ChatPromptTemplate",
    "PromptTemplate",
    # langchain.agents (1.x) / legacy create_react_agent internal node names
    "agent",
    "tools",
    "call_model",
    "should_continue",
    "__start__",
    "__end__",
    # Output parsers — invoked as Runnables but not agents. LangChain's
    # ``langchain.agents.create_agent`` with ``ToolStrategy`` (or fallback
    # from ``ProviderStrategy`` on models without native structured output)
    # invokes these as a separate step and they fire on_chain_start.
    "PydanticToolsParser",
    "PydanticOutputParser",
    "JsonOutputParser",
    "JsonOutputToolsParser",
    "JsonOutputKeyToolsParser",
    "StrOutputParser",
    "OutputParser",
    "BaseOutputParser",
    "OpenAIToolsAgentOutputParser",
    "OpenAIFunctionsAgentOutputParser",
}

_INTERNAL_RUN_NAME_PREFIXES = (
    "ChannelWrite<",
    "Branch<",
    "RunnableSequence<",
)


# Threading-id metadata keys, in resolution order.
#
# Prefer the LangGraph checkpoint key. Accept session_id and conversation_id
# when the caller supplies a conversation identifier through run metadata.
_THREAD_KEYS: tuple[str, ...] = ("thread_id", "session_id", "conversation_id")


def _checkpoint_ns(metadata: Optional[dict[str, Any]]) -> Optional[str]:
    """LangGraph stamps a unique ``langgraph_checkpoint_ns`` (``tools:<uuid>``)
    on each tool-call branch, and the SAME value on the sub-agent graph that the
    tool triggers — even across parallel same-named tool calls. We use it to
    re-parent a sub-agent's ``invoke_agent`` span under its triggering
    ``execute_tool`` span. Returns the namespace, or ``None`` if absent.
    """
    # Guard on ``isinstance`` (not just truthiness): LangChain normally passes a
    # dict, but a truthy non-dict would make ``.get`` raise. This runs inside the
    # callback handler in the customer's process, so it must never throw.
    if not isinstance(metadata, dict):
        return None
    ns = metadata.get("langgraph_checkpoint_ns")
    if isinstance(ns, str) and ns:
        return ns
    return None


def _metadata_thread_id(metadata: Optional[dict[str, Any]]) -> Optional[str]:
    """Pull the conversation/thread id from a LangChain ``metadata`` dict.

    Reads ``thread_id`` first (LangGraph canonical), then falls back to
    ``session_id`` and ``conversation_id``. Returns
    ``None`` if none are present as non-empty strings, so callers can chain
    to their own fallbacks (ambient ``_current_session_id``, fresh UUID).
    """
    if not metadata:
        return None
    for key in _THREAD_KEYS:
        v = metadata.get(key)
        if isinstance(v, str) and v:
            return v
    return None


def _is_agent_chain(
    serialized: Optional[dict[str, Any]],
    run_type: Optional[str],
    run_name: Optional[str],
    metadata: Optional[dict[str, Any]] = None,
) -> bool:
    """Only promote user-meaningful chains to ``invoke_agent`` spans.

    Decision order:

    1. Explicit ``run_type='agent'`` (legacy AgentExecutor) → agent.
    2. ``serialized`` class identifies a Pregel/CompiledStateGraph → agent.
    3. ``metadata['langgraph_node'] == run_name`` → INTERNAL Pregel node
       (every internal step of a ``create_agent`` Pregel fires on_chain_start
       with metadata.langgraph_node set to its node name; for real top-level
       agents or sub-agents the names differ or langgraph_node is absent).
    4. Known LangChain plumbing run names (denylist) → not agent.
    5. Otherwise, if there's a run_name → agent (user-named chain).
    """
    if run_type == "agent":
        return True
    cls = _extract_class_name(serialized)
    if cls in _AGENT_CLASSES:
        return True
    # Internal Pregel node detection: LangGraph populates metadata with
    # ``langgraph_node`` (and ``langgraph_step``) on every internal node
    # callback. The run_name of an internal node matches its langgraph_node;
    # for the top-level Pregel invocation, langgraph_node is absent; for a
    # sub-agent invoked from a tool body, langgraph_node may be set BUT
    # contains the *parent's* node name (e.g. "tools"), which differs from
    # the sub-agent's own run_name. So equality is the discriminator.
    if metadata and run_name:
        lg_node = metadata.get("langgraph_node")
        if isinstance(lg_node, str) and lg_node and lg_node == run_name:
            return False
    if run_name:
        # LangChain names parametrized runnables ``Base<...>`` — e.g.
        # ``RunnableParallel<raw>`` and ``RunnableAssign<parsed,parsing_error>``
        # from ``with_structured_output(include_raw=True)``. Strip the ``<...>``
        # so the base class matches the denylist instead of falling through to
        # the user-named-chain promotion below.
        base_name = run_name.split("<", 1)[0]
        if base_name in _INTERNAL_RUN_NAMES:
            return False
        if any(run_name.startswith(p) for p in _INTERNAL_RUN_NAME_PREFIXES):
            return False
        return True
    return False


def _forced_tool_name(invocation: Optional[dict[str, Any]]) -> Optional[str]:
    """Return the tool name a forced ``tool_choice`` pins, else None.

    ``with_structured_output`` forces the model to call a single schema-tool, so
    a tool_call matching this name is structured output (a forced extraction
    LangChain parses into the Pydantic object) — never executed, so it must not
    be treated as an agentic tool call. Grounded in a real
    ``ChatAnthropic.with_structured_output`` probe:
      Anthropic: ``tool_choice = {"type": "tool", "name": X}``
      OpenAI:    ``tool_choice = {"type": "function", "function": {"name": X}}``
    """
    if not isinstance(invocation, dict):
        return None
    tc = invocation.get("tool_choice")
    if not isinstance(tc, dict):
        return None
    if tc.get("type") == "tool" and isinstance(tc.get("name"), str):
        return tc["name"]
    if tc.get("type") == "function":
        fn = tc.get("function")
        if isinstance(fn, dict) and isinstance(fn.get("name"), str):
            return fn["name"]
    return None


# ---------------------------------------------------------------------------
# Message conversion helpers — LangChain message → OTel GenAI parts
# ---------------------------------------------------------------------------

_LANGCHAIN_FINISH_REASON_MAP = {
    "end_turn": "stop",
    "stop_sequence": "stop",
    "max_tokens": "length",
    "tool_use": "tool_calls",
    "tool_calls": "tool_calls",
    "function_call": "tool_calls",
}


def _message_to_role_and_parts(msg: Any) -> tuple[str, list[dict[str, Any]]]:
    if isinstance(msg, dict):
        role = msg.get("role", "user")
        parts: list[dict[str, Any]] = []
        content = msg.get("content")
        if content:
            parts.append({"type": "text", "content": str(content)})
        return role, parts

    cls_name = type(msg).__name__
    parts = []

    if cls_name == "ToolMessage":
        tool_call_id = getattr(msg, "tool_call_id", "") or ""
        content = getattr(msg, "content", "") or ""
        parts.append({
            "type": "tool_call_response",
            "id": tool_call_id,
            "response": content if isinstance(content, str) else str(content),
        })
        return "tool", parts

    if cls_name == "SystemMessage":
        role = "system"
    elif cls_name == "HumanMessage":
        role = "user"
    elif cls_name in ("AIMessage", "AIMessageChunk"):
        role = "assistant"
    else:
        role = getattr(msg, "role", None) or "user"

    content = getattr(msg, "content", None)
    if isinstance(content, str) and content:
        parts.append({"type": "text", "content": content})
    elif isinstance(content, list):
        for block in content:
            if isinstance(block, str):
                parts.append({"type": "text", "content": block})
            elif isinstance(block, dict):
                bt = block.get("type")
                if bt == "text":
                    parts.append({"type": "text", "content": block.get("text", "")})
                elif bt == "image_url":
                    url = block.get("image_url", {})
                    if isinstance(url, dict):
                        u = url.get("url")
                        if isinstance(u, str):
                            parts.append({"type": "uri", "modality": "image", "uri": u})
                    elif isinstance(url, str):
                        parts.append({"type": "uri", "modality": "image", "uri": url})

    if role == "assistant":
        tool_calls = getattr(msg, "tool_calls", None) or []
        for tc in tool_calls:
            part: dict[str, Any] = {"type": "tool_call", "name": tc.get("name", "")}
            if tc.get("id"):
                part["id"] = tc["id"]
            if tc.get("args") is not None:
                part["arguments"] = tc["args"]
            parts.append(part)

    return role, parts


# The shared helpers: field caps, then whole leading entries under the 128 KiB
# aggregate cap, so the JSON stays valid (an oversized multipart prompt keeps its
# leading parts instead of being cut mid-structure and dropped).
_truncate_and_serialize = truncate_and_serialize


def _last_user_parts(messages: list[Any]) -> Optional[list[dict[str, Any]]]:
    for msg in reversed(messages):
        role, parts = _message_to_role_and_parts(msg)
        if role == "user":
            return parts
    return None


# ---------------------------------------------------------------------------
# StructCallbackHandler
# ---------------------------------------------------------------------------

try:
    from langchain_core.callbacks.base import BaseCallbackHandler
except ImportError:  # pragma: no cover
    class BaseCallbackHandler:  # type: ignore[no-redef]
        """Placeholder so struct_sdk imports cleanly when langchain-core is absent."""


class StructCallbackHandler(BaseCallbackHandler):  # type: ignore[misc]  # ty: ignore[unsupported-base]
    """LangChain callback handler that emits OTel spans + log events.

    Parent-child span linkage is built from LangChain's ``run_id`` /
    ``parent_run_id`` — NOT from OTel's active context. That makes us robust
    to LangGraph's internal task scheduling (which drops the active context
    across microtasks).

    thread_id vs gen_ai.conversation.id
    -----------------------------------

    * ``config.configurable.thread_id`` (LangGraph) — checkpoint identifier.
      Keys a conversation's state in the checkpointer (MemorySaver,
      PostgresSaver). Multiple turns of the SAME conversation reuse one
      thread_id so history accumulates.
    * ``gen_ai.conversation.id`` (OTel GenAI spec) — the spec-blessed name
      for the conversation/thread identifier. We emit this on every span as
      the canonical session identifier.

    We used to also emit ``session.id`` (generic OTel); that's been dropped
    in favour of the GenAI-spec name.

    For SUBAGENTS (an agent invoked from inside another's tool body) we
    INHERIT the parent's ``gen_ai.conversation.id`` so that the entire run
    shares one id. If a subagent supplies its own ``thread_id`` in metadata,
    that value is recorded as the non-grouping ``struct.agent.thread_id``
    attribute — it is NOT used as the conversation grouping key. The
    structural parent→child relationship is recorded via
    ``struct.agent.parent_session_id``.

    End-user guidance:
      * Use thread_id per conversation; multi-turn chats reuse it.
      * A subagent's thread_id (if any) is preserved as ``struct.agent.thread_id``
        and does not split the run into a new session.
    """

    name = "struct"
    ignore_llm = False
    ignore_chain = False
    ignore_agent = False
    ignore_retriever = False
    ignore_chat_model = False
    ignore_custom_event = True
    raise_error = False
    run_inline = True

    def __init__(self, sdk: StructSDK, tracer: trace.Tracer, otel_logger: Any) -> None:
        super().__init__()
        self._sdk = sdk
        self._tracer = tracer
        self._logger = otel_logger
        self._runs: dict[str, _RunState] = {}
        # LangChain agent-as-tool correlation: index live ``execute_tool`` spans
        # by their ``langgraph_checkpoint_ns`` so a sub-agent graph triggered
        # inside a tool (a SIBLING in the run tree, sharing that exact ns) can
        # re-parent its ``invoke_agent`` span under the tool. ``_tool_ns_by_run``
        # lets on_tool_end / on_tool_error remove the index entry.
        self._tool_spans_by_ns: dict[str, trace.Span] = {}
        self._tool_ns_by_run: dict[str, str] = {}

    # ── Chain / Agent ───────────────────────────────────────────────────────

    def on_chain_start(
        self,
        serialized: dict[str, Any],
        inputs: dict[str, Any],
        *,
        run_id: UUID,
        parent_run_id: Optional[UUID] = None,
        tags: Optional[list[str]] = None,
        metadata: Optional[dict[str, Any]] = None,
        **kwargs: Any,
    ) -> None:
        from struct_sdk.core import _safe

        run_type = kwargs.get("run_type")
        run_name = kwargs.get("name")
        key = str(run_id)
        parent_key = str(parent_run_id) if parent_run_id else None

        if not _is_agent_chain(serialized or {}, run_type, run_name, metadata):
            # Skipped chain — record entry so descendants can walk the parent
            # chain and find the nearest agent ancestor's session id.
            effective_parent = self._resolve_parent(parent_key).span
            session_id = self._resolve_session_id(parent_key, metadata)
            self._runs[key] = _RunState(
                span=None,
                effective_parent_span=effective_parent,
                session_id=session_id,
                nearest_agent_session_id=self._inherited_agent_session_id(parent_key),
                nearest_agent_span=self._inherited_agent_span(parent_key),
                kind="skipped-chain",
            )
            return

        # For the parent_session_id linkage we need the NEAREST AGENT ancestor,
        # not just the immediate parent (which might be a tool / llm / skipped
        # chain). Use the cached nearest_agent_session_id field.
        parent_agent_session_id = self._inherited_agent_session_id(parent_key)
        session_id = self._resolve_agent_session_id(metadata, parent_agent_session_id)
        parent = self._resolve_parent(parent_key)

        # Suppress twin invoke_agent: when struct.agent() already owns this top-level
        # run (parent_key is None, manual ownership contextvar is set), record the
        # run pointing at the manual span so descendants parent under it — but emit
        # NO new invoke_agent span.
        if parent_key is None:
            from struct_sdk.core import _current_session_id, _manual_agent_active
            manual_span = _manual_agent_active.get(None)
            if manual_span is not None:
                manual_session = _current_session_id.get(None) or session_id
                self._runs[key] = _RunState(
                    span=manual_span,
                    effective_parent_span=manual_span,
                    session_id=manual_session,
                    nearest_agent_session_id=manual_session,
                    nearest_agent_span=manual_span,
                    kind="suppressed-twin",
                )
                return

        agent_name: str = "agent"
        span: Optional[trace.Span] = None

        # LangChain agent-as-tool: a sub-agent graph runs as a SIBLING of its
        # triggering execute_tool (parent_run_id points at the ToolNode, not the
        # tool), so normal resolution would emit this invoke_agent as a sibling.
        # But LangGraph stamps the tool branch and its sub-agent with the same
        # ``langgraph_checkpoint_ns`` — unique even across parallel same-named
        # calls — so re-parent under the matching live execute_tool span to nest
        # natively (the UI's direct-tool-child path). Falls back to the resolved
        # parent when there is no tool match (native struct-sdk / non-tool chains).
        delegating_tool_span = self._tool_spans_by_ns.get(_checkpoint_ns(metadata) or "")

        def create_span() -> None:
            nonlocal span, agent_name
            agent_name = (
                run_name
                or _extract_class_name(serialized or {})
                or (inputs.get("name") if isinstance(inputs, dict) else None)
                or "agent"
            )
            ctx_span = delegating_tool_span or parent.span
            parent_ctx = trace.set_span_in_context(ctx_span) if ctx_span else None
            span = self._tracer.start_span(
                f"invoke_agent {agent_name}",
                kind=trace.SpanKind.INTERNAL,
                context=parent_ctx,
            )

        _safe(create_span, site="langchain.on_chain_start.create_span")

        if span is None:
            # No telemetry; record run_state without a span so end/error callbacks
            # can find it and cleanly skip span operations. Descendants still
            # get the inherited nearest-agent ancestry from the parent.
            self._runs[key] = _RunState(
                span=None,
                effective_parent_span=parent.span,
                session_id=session_id,
                nearest_agent_session_id=self._inherited_agent_session_id(parent_key),
                nearest_agent_span=self._inherited_agent_span(parent_key),
                kind="chain",
            )
            return

        def set_attrs() -> None:
            assert span is not None
            span.set_attribute("gen_ai.operation.name", "invoke_agent")
            # gen_ai.provider.name is stamped later by the first chat run under
            # this agent (write-once) — "langchain" is a framework, not a
            # provider, and the real one isn't known at chain start.
            span.set_attribute("gen_ai.agent.name", str(agent_name))
            # Don't set gen_ai.agent.id from session_id — the spec uses agent.id
            # for a stable agent-definition identifier, not per-invocation.
            if session_id:
                span.set_attribute("gen_ai.conversation.id", session_id)
            # Always set parent_session_id when there's a parent agent — even
            # if it matches our own session_id (which happens when the SDK's
            # ambient ``_current_session_id`` propagates through nested
            # invoke_agent spans, e.g. ``struct.agent(session_id=conv_id)``
            # wrapping multiple inner agents).
            #
            # The attribute encodes "this span has a parent agent" as
            # structural information — the UI uses it to decide whether to
            # inline a subagent under its triggering tool call vs render it
            # as a top-level turn. When the values match, this signals an
            # *intentionally inlined* subagent; when they differ, the UI's
            # existing "View sub-agent →" drill-in flow kicks in.
            if parent_agent_session_id:
                span.set_attribute("struct.agent.parent_session_id", parent_agent_session_id)
            # If the caller supplied a local thread_id that differs from the
            # inherited conversation id, preserve it as a non-grouping attribute.
            # This lets downstream consumers see the subagent's own thread
            # identity without splitting the run into separate sessions.
            local_thread = _metadata_thread_id(metadata)
            if local_thread and local_thread != session_id:
                span.set_attribute("struct.agent.thread_id", local_thread)

        _safe(set_attrs, site="langchain.on_chain_start.start_attrs")

        self._runs[key] = _RunState(
            span=span,
            effective_parent_span=span,
            session_id=session_id,
            nearest_agent_session_id=session_id,  # self is the nearest agent for descendants
            nearest_agent_span=span,              # same — this span IS the agent
            kind="chain",
        )

    def on_chain_end(
        self,
        outputs: Any,
        *,
        run_id: UUID,
        parent_run_id: Optional[UUID] = None,
        **kwargs: Any,
    ) -> None:
        from struct_sdk.core import _safe

        r = self._runs.pop(str(run_id), None)
        if not r or not r.span:
            return
        if r.kind == "suppressed-twin":
            # The span is the manual struct.agent() span owned by core.py's
            # _AgentContext.__aexit__. Do not end it here.
            return
        span = r.span
        _safe(lambda: span.set_status(StatusCode.OK),
              site="langchain.on_chain_end.set_status")
        _safe(span.end, site="langchain.on_chain_end.span_end")

    def on_chain_error(
        self,
        error: BaseException,
        *,
        run_id: UUID,
        parent_run_id: Optional[UUID] = None,
        **kwargs: Any,
    ) -> None:
        from struct_sdk.core import _safe

        r = self._runs.pop(str(run_id), None)
        if not r or not r.span:
            return
        if r.kind == "suppressed-twin":
            # The span is the manual struct.agent() span owned by core.py's
            # _AgentContext.__aexit__. Do not end or record error here.
            return
        span = r.span
        if not _is_control_flow(error):
            _safe(lambda: _record_error(span, error, self._sdk),
                  site="langchain.on_chain_error.record_error")
        _safe(span.end, site="langchain.on_chain_error.span_end")

    # ── LLM / Chat model ────────────────────────────────────────────────────

    def on_chat_model_start(
        self,
        serialized: dict[str, Any],
        messages: list[list[Any]],
        *,
        run_id: UUID,
        parent_run_id: Optional[UUID] = None,
        tags: Optional[list[str]] = None,
        metadata: Optional[dict[str, Any]] = None,
        **kwargs: Any,
    ) -> None:
        from struct_sdk.core import _safe

        key = str(run_id)
        parent_key = str(parent_run_id) if parent_run_id else None
        chat_runs = _chat_scope.get()
        if chat_runs is not None:
            chat_runs.append((self, run_id))
        provider = _detect_provider_from_serialized(serialized or {})

        invocation = kwargs.get("invocation_params") or {}
        model = (
            invocation.get("model")
            or invocation.get("model_name")
            or kwargs.get("name")
            or "unknown"
        )

        parent = self._resolve_parent(parent_key)
        session_id = self._resolve_session_id(parent_key, metadata)

        # CLASS RULE: detection => propagation BEFORE any child-span telemetry
        # — a throwing tracer or failing chat-span write must not leave the
        # healthy ancestor agent provider-less. ("langchain" is the
        # unknown-model fallback sentinel, never propagated.)
        def stamp_ancestor() -> None:
            ancestor = parent.span if parent.is_agent else self._find_agent_ancestor(parent_key)
            if ancestor is not None and provider != "langchain":
                stamp_provider_once(ancestor, provider)

        _safe(stamp_ancestor, site="langchain.on_chat_model_start.stamp_provider")

        span: Optional[trace.Span] = None

        def create_span() -> None:
            nonlocal span
            parent_ctx = trace.set_span_in_context(parent.span) if parent.span else None
            span = self._tracer.start_span(
                f"chat {model}",
                kind=trace.SpanKind.CLIENT,
                context=parent_ctx,
            )

        _safe(create_span, site="langchain.on_chat_model_start.create_span")

        if span is None:
            self._runs[key] = _RunState(
                span=None,
                effective_parent_span=parent.span,
                session_id=session_id,
                nearest_agent_session_id=self._inherited_agent_session_id(parent_key),
                nearest_agent_span=self._inherited_agent_span(parent_key),
                kind="llm",
            )
            return

        def set_attrs() -> None:
            assert span is not None
            span.set_attribute("gen_ai.operation.name", "chat")
            span.set_attribute("gen_ai.provider.name", provider)
            span.set_attribute("gen_ai.request.model", str(model))
            if session_id:
                span.set_attribute("gen_ai.conversation.id", session_id)

            _set_request_attrs(span, invocation)

            ancestor_agent = parent.span if parent.is_agent else self._find_agent_ancestor(parent_key)

            flat = [m for seq in messages for m in seq]
            if flat:
                span.set_attribute("struct.input.message_count", len(flat))
                if self._sdk.capture_content:
                    record_content(self._sdk, span, "gen_ai.input.messages", _to_input_messages(flat))
                if ancestor_agent is not None and (self._sdk.emit_events or self._sdk.emit_span_content):
                    _propagate_user_prompt(ancestor_agent, flat)

        _safe(set_attrs, site="langchain.on_chat_model_start.start_attrs")

        # Attach the OTel suppression key so any provider-SDK instrumentation
        # (anthropic, etc.) running under LangChain skips creating a duplicate
        # span — the handler already owns the ``chat <model>`` span.
        # The token is saved on the RunState so on_llm_end / on_llm_error can
        # detach it via reset_genai().
        from struct_sdk.core import suppress_genai_token
        enrich_token = None
        try:
            enrich_token = suppress_genai_token(call=kwargs.get("struct_owned_call"))
        except Exception:  # noqa: BLE001 — never fail the host call on instrumentation
            enrich_token = None

        self._runs[key] = _RunState(
            span=span,
            effective_parent_span=span,
            session_id=session_id,
            nearest_agent_session_id=self._inherited_agent_session_id(parent_key),
            nearest_agent_span=self._inherited_agent_span(parent_key),
            kind="llm",
            enrich_token=enrich_token,
            forced_tool_name=_forced_tool_name(invocation),
        )

    def on_llm_start(
        self,
        serialized: dict[str, Any],
        prompts: list[str],
        *,
        run_id: UUID,
        parent_run_id: Optional[UUID] = None,
        tags: Optional[list[str]] = None,
        metadata: Optional[dict[str, Any]] = None,
        **kwargs: Any,
    ) -> None:
        messages = [[{"role": "user", "content": p}] for p in prompts]
        self.on_chat_model_start(
            serialized,
            messages,
            run_id=run_id,
            parent_run_id=parent_run_id,
            tags=tags,
            metadata=metadata,
            **kwargs,
        )

    def on_llm_new_token(self, token: Any, *, run_id: UUID, **kwargs: Any) -> None:
        """From here on the app's own code can run in this context too: in its callbacks, and
        between the pieces of a streamed answer. A model call it makes is its own."""
        run = self._runs.get(str(run_id))
        if run is not None and run.enrich_token is not None:
            run.enrich_token.call.framework_is_asking = _model_is_asking

    def on_stream_event(self, event: Any, *, run_id: UUID, **kwargs: Any) -> None:
        self.on_llm_new_token(event, run_id=run_id)

    def on_llm_end(
        self,
        response: Any,
        *,
        run_id: UUID,
        parent_run_id: Optional[UUID] = None,
        **kwargs: Any,
    ) -> None:
        from struct_sdk.core import _safe, reset_genai

        r = self._runs.pop(str(run_id), None)
        if not r or not r.span:
            # Even if the span was never created (telemetry-disabled fallback),
            # we still need to detach the suppression token so it doesn't
            # leak into the next operation in this task.
            if r is not None and r.enrich_token is not None:
                _safe(
                    lambda: reset_genai(r.enrich_token),
                    site="langchain.on_llm_end.reset_suppress",
                )
            return
        span = r.span

        # Detach the OTel suppression key BEFORE ending the span so the
        # provider-SDK window is cleanly closed before we finalize the span.
        if r.enrich_token is not None:
            _safe(
                lambda: reset_genai(r.enrich_token),
                site="langchain.on_llm_end.reset_suppress",
            )

        def set_response_attrs() -> None:
            generations = getattr(response, "generations", None) or []
            first = generations[0][0] if generations and generations[0] else None
            message = getattr(first, "message", None) if first is not None else None
            if message is None:
                return
            provider = span.attributes.get("gen_ai.provider.name") if hasattr(span, "attributes") else None  # type: ignore[union-attr]
            _set_llm_response_attrs(
                span, self._sdk, self._logger, message, provider, r.session_id
            )

        def push_pending_tool_calls() -> None:
            generations = getattr(response, "generations", None) or []
            first = generations[0][0] if generations and generations[0] else None
            message = getattr(first, "message", None) if first is not None else None
            if message is None:
                return
            tool_calls = getattr(message, "tool_calls", None) or []
            if not tool_calls:
                return
            # A tool_call matching a forced tool_choice is structured output
            # (with_structured_output) — never executed, so it must NOT become a
            # pending tool-call (that would dangle in the waterfall as a tool with
            # no execution). Mark the chat output as structured (json) instead.
            forced = r.forced_tool_name
            real = []
            structured_seen = False
            for tc in tool_calls:
                if forced and tc.get("name") == forced:
                    structured_seen = True
                    continue
                real.append(tc)
            if structured_seen:
                span.set_attribute("gen_ai.output.type", "json")
            pairs = [
                (tc.get("name", ""), tc.get("id", ""))
                for tc in real
                if tc.get("name") and tc.get("id")
            ]
            if pairs:
                _push_pending_tool_calls(pairs)

        _safe(set_response_attrs, site="langchain.on_llm_end.set_response_attrs")
        _safe(push_pending_tool_calls,
              site="langchain.on_llm_end.record_pending_tool_calls")
        _safe(lambda: span.set_status(StatusCode.OK),
              site="langchain.on_llm_end.set_status")
        _safe(span.end, site="langchain.on_llm_end.span_end")

    def on_llm_error(
        self,
        error: BaseException,
        *,
        run_id: UUID,
        parent_run_id: Optional[UUID] = None,
        **kwargs: Any,
    ) -> None:
        from struct_sdk.core import _safe, reset_genai

        r = self._runs.pop(str(run_id), None)
        if not r:
            return
        # Always detach the suppression token, even when there's no span —
        # leaving it attached would suppress the provider's span for the next
        # operation in this task.
        if r.enrich_token is not None:
            _safe(
                lambda: reset_genai(r.enrich_token),
                site="langchain.on_llm_error.reset_suppress",
            )
        if not r.span:
            return
        span = r.span
        _safe(lambda: _record_error(span, error, self._sdk),
              site="langchain.on_llm_error.record_error")
        _safe(span.end, site="langchain.on_llm_error.span_end")

    # ── Tool ────────────────────────────────────────────────────────────────

    def on_tool_start(
        self,
        serialized: dict[str, Any],
        input_str: str,
        *,
        run_id: UUID,
        parent_run_id: Optional[UUID] = None,
        tags: Optional[list[str]] = None,
        metadata: Optional[dict[str, Any]] = None,
        inputs: Optional[dict[str, Any]] = None,
        **kwargs: Any,
    ) -> None:
        from struct_sdk.core import _safe

        key = str(run_id)
        parent_key = str(parent_run_id) if parent_run_id else None

        tool_name = (
            kwargs.get("name")
            or (serialized.get("name") if isinstance(serialized, dict) else None)
            or _extract_class_name(serialized or {})
            or "tool"
        )

        parent = self._resolve_parent(parent_key)
        session_id = self._resolve_session_id(parent_key, metadata)

        span: Optional[trace.Span] = None

        def create_span() -> None:
            nonlocal span
            parent_ctx = trace.set_span_in_context(parent.span) if parent.span else None
            span = self._tracer.start_span(
                f"execute_tool {tool_name}",
                kind=trace.SpanKind.INTERNAL,
                context=parent_ctx,
            )

        _safe(create_span, site="langchain.on_tool_start.create_span")

        if span is None:
            self._runs[key] = _RunState(
                span=None,
                effective_parent_span=parent.span,
                session_id=session_id,
                nearest_agent_session_id=self._inherited_agent_session_id(parent_key),
                nearest_agent_span=self._inherited_agent_span(parent_key),
                kind="tool",
            )
            self._join_tool_scope(key)
            return

        def set_attrs() -> None:
            assert span is not None
            span.set_attribute("gen_ai.operation.name", "execute_tool")
            # No gen_ai.provider.name: the spec's execute_tool span does not
            # define that attribute.
            span.set_attribute("gen_ai.tool.name", str(tool_name))

            tool_call_id = (
                kwargs.get("tool_call_id")
                or _extract_tool_call_id_from_inputs(inputs)
                or _pop_pending_tool_call_id(str(tool_name))
            )
            if tool_call_id:
                span.set_attribute("gen_ai.tool.call.id", tool_call_id)

            if session_id:
                span.set_attribute("gen_ai.conversation.id", session_id)

            if self._sdk.capture_content and input_str:
                span.set_attribute(
                    "gen_ai.tool.call.arguments",
                    json.dumps(input_str, default=str)[:8192],
                )

        _safe(set_attrs, site="langchain.on_tool_start.start_attrs")

        self._runs[key] = _RunState(
            span=span,
            effective_parent_span=span,
            session_id=session_id,
            nearest_agent_session_id=self._inherited_agent_session_id(parent_key),
            nearest_agent_span=self._inherited_agent_span(parent_key),
            kind="tool",
            # The tool body's own spans (customer code, HTTP, MCP calls) nest
            # under this span, as under struct.tool().
            context_token=_make_current(span),
        )
        self._join_tool_scope(key)

        # Index by checkpoint ns so a sub-agent graph triggered inside this tool
        # (sharing this exact ns) re-parents its invoke_agent span under us.
        tool_ns = _checkpoint_ns(metadata)
        if tool_ns is not None:
            self._tool_spans_by_ns[tool_ns] = span
            self._tool_ns_by_run[key] = tool_ns

    def on_tool_end(
        self,
        output: Any,
        *,
        run_id: UUID,
        parent_run_id: Optional[UUID] = None,
        **kwargs: Any,
    ) -> None:
        from struct_sdk.core import _safe

        ns = self._tool_ns_by_run.pop(str(run_id), None)
        if ns is not None:
            self._tool_spans_by_ns.pop(ns, None)
        r = self._runs.pop(str(run_id), None)
        if r is not None:
            _release_run_context(r)
        if not r or not r.span:
            return
        span = r.span

        def set_result_attr() -> None:
            if self._sdk.capture_content and output is not None:
                span.set_attribute(
                    "gen_ai.tool.call.result",
                    json.dumps(output, default=str)[:8192],
                )

        _safe(set_result_attr, site="langchain.on_tool_end.set_result")

        def set_final_status() -> None:
            if _tool_output_signals_error(output):
                span.set_attribute("error.type", "tool_error")
                span.set_status(StatusCode.ERROR, "tool returned an error result")
            else:
                span.set_status(StatusCode.OK)

        _safe(set_final_status, site="langchain.on_tool_end.set_status")
        _safe(span.end, site="langchain.on_tool_end.span_end")

    def on_tool_error(
        self,
        error: BaseException,
        *,
        run_id: UUID,
        parent_run_id: Optional[UUID] = None,
        **kwargs: Any,
    ) -> None:
        from struct_sdk.core import _safe

        ns = self._tool_ns_by_run.pop(str(run_id), None)
        if ns is not None:
            self._tool_spans_by_ns.pop(ns, None)
        r = self._runs.pop(str(run_id), None)
        if r is not None:
            _release_run_context(r)
        if not r or not r.span:
            return
        span = r.span
        # An interrupt() or a Command to a parent graph is LangGraph control
        # flow (human-in-the-loop pause, handoff), not a tool failure.
        if not _is_control_flow(error):
            _safe(lambda: _record_error(span, error, self._sdk),
                  site="langchain.on_tool_error.record_error")
        _safe(span.end, site="langchain.on_tool_error.span_end")

    def _join_tool_scope(self, key: str) -> None:
        """Let the enclosing BaseTool.run / arun wrapper close this run if
        LangChain never reports its end (``_wrap_tool_runs``)."""
        from struct_sdk.core import _safe

        def join() -> None:
            scope = _tool_scope.get()
            state = self._runs.get(key)
            if scope is not None and state is not None:
                scope.append((self, key, state))

        _safe(join, site="langchain.on_tool_start.join_scope")

    def _close_unreported_tool(
        self, key: str, state: "_RunState", error: Optional[BaseException]
    ) -> None:
        """Close a tool run whose end LangChain never reported: restore the
        caller's context, end the span once (ERROR with the exception's type,
        such as ``CancelledError``) and drop the run."""
        from struct_sdk.core import _safe

        _release_run_context(state)
        if self._runs.get(key) is not state:
            return  # on_tool_end / on_tool_error already closed it
        self._runs.pop(key, None)
        ns = self._tool_ns_by_run.pop(key, None)
        if ns is not None:
            self._tool_spans_by_ns.pop(ns, None)
        span = state.span
        if span is None:
            return
        if error is not None and not _is_control_flow(error):
            _safe(lambda: _record_error(span, error, self._sdk),
                  site="langchain.close_unreported_tool.record_error")
        _safe(span.end, site="langchain.close_unreported_tool.span_end")

    # ── Retriever ───────────────────────────────────────────────────────────

    def on_retriever_start(
        self,
        serialized: dict[str, Any],
        query: str,
        *,
        run_id: UUID,
        parent_run_id: Optional[UUID] = None,
        tags: Optional[list[str]] = None,
        metadata: Optional[dict[str, Any]] = None,
        **kwargs: Any,
    ) -> None:
        from struct_sdk.core import _safe

        key = str(run_id)
        parent_key = str(parent_run_id) if parent_run_id else None

        name = (
            kwargs.get("name")
            or (serialized.get("name") if isinstance(serialized, dict) else None)
            or _extract_class_name(serialized or {})
            or "retriever"
        )

        parent = self._resolve_parent(parent_key)
        session_id = self._resolve_session_id(parent_key, metadata)

        span: Optional[trace.Span] = None

        def create_span() -> None:
            nonlocal span
            parent_ctx = trace.set_span_in_context(parent.span) if parent.span else None
            span = self._tracer.start_span(
                f"retrieval {name}",
                kind=trace.SpanKind.INTERNAL,
                context=parent_ctx,
            )

        _safe(create_span, site="langchain.on_retriever_start.create_span")

        if span is None:
            self._runs[key] = _RunState(
                span=None,
                effective_parent_span=parent.span,
                session_id=session_id,
                nearest_agent_session_id=self._inherited_agent_session_id(parent_key),
                nearest_agent_span=self._inherited_agent_span(parent_key),
                kind="retriever",
            )
            return

        def set_attrs() -> None:
            assert span is not None
            span.set_attribute("gen_ai.operation.name", "retrieval")
            # No gen_ai.provider.name: not an inference span, and "langchain"
            # isn't a provider.
            span.set_attribute("gen_ai.data_source.id", str(name))
            if session_id:
                span.set_attribute("gen_ai.conversation.id", session_id)
            if self._sdk.capture_content and query:
                span.set_attribute("gen_ai.retrieval.query.text", str(query)[:4096])

        _safe(set_attrs, site="langchain.on_retriever_start.start_attrs")

        self._runs[key] = _RunState(
            span=span,
            effective_parent_span=span,
            session_id=session_id,
            nearest_agent_session_id=self._inherited_agent_session_id(parent_key),
            nearest_agent_span=self._inherited_agent_span(parent_key),
            kind="retriever",
        )

    def on_retriever_end(
        self,
        documents: Any,
        *,
        run_id: UUID,
        parent_run_id: Optional[UUID] = None,
        **kwargs: Any,
    ) -> None:
        from struct_sdk.core import _safe

        r = self._runs.pop(str(run_id), None)
        if not r or not r.span:
            return
        span = r.span

        def set_doc_count() -> None:
            if isinstance(documents, list):
                span.set_attribute("gen_ai.retrieval.documents", len(documents))

        _safe(set_doc_count, site="langchain.on_retriever_end.set_doc_count")
        _safe(lambda: span.set_status(StatusCode.OK),
              site="langchain.on_retriever_end.set_status")
        _safe(span.end, site="langchain.on_retriever_end.span_end")

    def on_retriever_error(
        self,
        error: BaseException,
        *,
        run_id: UUID,
        parent_run_id: Optional[UUID] = None,
        **kwargs: Any,
    ) -> None:
        from struct_sdk.core import _safe

        r = self._runs.pop(str(run_id), None)
        if not r or not r.span:
            return
        span = r.span
        _safe(lambda: _record_error(span, error, self._sdk),
              site="langchain.on_retriever_error.record_error")
        _safe(span.end, site="langchain.on_retriever_error.span_end")

    # ── Internals ───────────────────────────────────────────────────────────

    def _resolve_parent(self, parent_run_id: Optional[str]) -> "_ParentInfo":
        if parent_run_id:
            p = self._runs.get(parent_run_id)
            if p is not None:
                return _ParentInfo(
                    span=p.effective_parent_span,
                    is_agent=p.kind == "chain",
                    span_session_id=p.session_id,
                )
        from struct_sdk.core import _current_agent_span, _current_session_id

        span = _current_agent_span.get(None)
        return _ParentInfo(
            span=span,
            is_agent=span is not None,
            span_session_id=_current_session_id.get(None),
        )

    def _find_agent_ancestor(self, parent_run_id: Optional[str]) -> Optional[trace.Span]:
        """Nearest ``invoke_agent`` ancestor span.

        Used by the chat/LLM handler to propagate the user's most-recent
        message onto the enclosing agent span's ``gen_ai.input.messages`` so
        the waterfall UI can show the prompt at the agent level. Reads from
        the cached ``nearest_agent_span`` populated at RunState creation — the
        same pattern as ``_inherited_agent_session_id``, O(1) per lookup.
        """
        if parent_run_id:
            r = self._runs.get(parent_run_id)
            if r is not None and r.nearest_agent_span is not None:
                return r.nearest_agent_span
        from struct_sdk.core import _current_agent_span
        return _current_agent_span.get(None)

    def _inherited_agent_span(self, parent_run_id: Optional[str]) -> Optional[trace.Span]:
        """Nearest ``invoke_agent`` ancestor span — O(1) lookup.

        Mirrors ``_inherited_agent_session_id`` for the span pointer. Cached
        at every RunState creation so descendants can reach the ancestor
        without walking a parent chain (which we don't retain).
        """
        if not parent_run_id:
            return None
        p = self._runs.get(parent_run_id)
        return p.nearest_agent_span if p else None

    def _inherited_agent_session_id(self, parent_run_id: Optional[str]) -> Optional[str]:
        """Nearest ``invoke_agent`` ancestor's gen_ai.conversation.id — O(1) lookup.

        Every run records ``nearest_agent_session_id`` at creation (its own
        session if it IS an agent, else inherited from parent). A subagent's
        chain-start uses this to set ``struct.agent.parent_session_id`` on
        the new agent span even when the immediate parent is a tool / LLM /
        filtered chain.
        """
        if not parent_run_id:
            return None
        p = self._runs.get(parent_run_id)
        return p.nearest_agent_session_id if p else None

    def _resolve_session_id(
        self,
        parent_run_id: Optional[str],
        metadata: Optional[dict[str, Any]],
    ) -> Optional[str]:
        """For chat/tool/retriever spans — inherit from parent so everything rolls up.

        Returns None when there is no session signal (no parent, no thread_id, no
        ambient struct.agent) — the span is left session-less so the backend groups
        it by trace, rather than fabricating a per-run uuid that renders as its own
        degenerate session. Never fabricate gen_ai.conversation.id."""
        if parent_run_id:
            p = self._runs.get(parent_run_id)
            if p and p.session_id:
                return p.session_id
        thread_id = _metadata_thread_id(metadata)
        if thread_id:
            return thread_id
        from struct_sdk.core import _current_session_id
        ambient = _current_session_id.get(None)
        if ambient:
            return ambient
        return None

    def _resolve_agent_session_id(
        self,
        metadata: Optional[dict[str, Any]],
        parent_agent_session_id: Optional[str] = None,
    ) -> Optional[str]:
        """Agent spans INHERIT the nearest-agent ancestor's conversation id so a
        whole run shares one id. A locally-supplied thread_id is preserved by the
        caller as ``struct.agent.thread_id`` (non-grouping) — it never splits the run.
        """
        if parent_agent_session_id:
            return parent_agent_session_id
        thread_id = _metadata_thread_id(metadata)
        if thread_id:
            return thread_id
        from struct_sdk.core import _current_session_id
        ambient = _current_session_id.get(None)
        if ambient:
            return ambient
        # A standalone agent run with no session signal is still a coherent
        # session; mint a per-run id so its sub-spans group. (Orphan leaf
        # tool/chat spans stay session-less — see _resolve_session_id.)
        return str(uuid.uuid4())


# ---------------------------------------------------------------------------
# Internal dataclasses + shared helpers
# ---------------------------------------------------------------------------


class _RunState:
    """Per-runId bookkeeping used by StructCallbackHandler."""

    __slots__ = (
        "span",
        "effective_parent_span",
        "session_id",
        "nearest_agent_session_id",
        "nearest_agent_span",
        "kind",
        # Only set on LLM / chat runs. Holds what ``suppress_genai_token()``
        # returned so on_llm_end / on_llm_error can end it via
        # ``reset_genai()``. The suppression key tells
        # provider-SDK instrumentations (anthropic, openai, etc.)
        # "a framework layer owns the chat span — skip creating a duplicate."
        "enrich_token",
        # On chat runs: the tool name a forced ``tool_choice`` pins (i.e.
        # ``with_structured_output``). A tool_call matching it is structured
        # output, not an agentic tool call. See _forced_tool_name.
        "forced_tool_name",
        # On tool runs: the ``(token, task)`` pair of the tool span made
        # current while the tool runs, so spans the tool body creates nest
        # under it. LangChain calls a tool's start and end callbacks on the
        # task that runs the tool; a node's start and end callbacks are not
        # on one task, so node runs get no current span.
        "context_token",
    )

    def __init__(
        self,
        *,
        span: Optional[trace.Span],
        effective_parent_span: Optional[trace.Span],
        session_id: Optional[str],
        nearest_agent_session_id: Optional[str],
        nearest_agent_span: Optional[trace.Span],
        kind: str,
        enrich_token: Any = None,
        forced_tool_name: Optional[str] = None,
        context_token: Any = None,
    ) -> None:
        self.span = span
        self.effective_parent_span = effective_parent_span
        self.session_id = session_id
        self.nearest_agent_session_id = nearest_agent_session_id
        self.nearest_agent_span = nearest_agent_span
        self.kind = kind
        self.enrich_token = enrich_token
        self.forced_tool_name = forced_tool_name
        self.context_token = context_token


class _ParentInfo:
    __slots__ = ("span", "is_agent", "span_session_id")

    def __init__(
        self,
        *,
        span: Optional[trace.Span],
        is_agent: bool,
        span_session_id: Optional[str],
    ) -> None:
        self.span = span
        self.is_agent = is_agent
        self.span_session_id = span_session_id


def _is_control_flow(error: BaseException) -> bool:
    """LangGraph raises ``GraphBubbleUp`` subclasses (``GraphInterrupt`` from
    ``interrupt()``, ``ParentCommand`` from ``Command(graph=Command.PARENT)``)
    to pause or redirect a run; they are not failures. Matched against
    LangGraph's own class, read from ``sys.modules`` so langgraph is never
    imported here: one of its errors can only exist once it is loaded, and a
    customer exception that happens to share the name stays an error."""
    try:
        errors = sys.modules.get("langgraph.errors")
        bubble_up = getattr(errors, "GraphBubbleUp", None)
        return isinstance(bubble_up, type) and isinstance(error, bubble_up)
    except Exception:  # noqa: BLE001
        return False


def _make_current(span: trace.Span) -> Any:
    """Make ``span`` the current OTel span; returns the ``(token, task)`` pair
    for ``_release_current``, or None when attaching failed."""
    from struct_sdk import core

    try:
        return core._attach_current_span(span)
    except Exception:  # noqa: BLE001 — never fail the host run on instrumentation
        logger.debug("Struct SDK could not make a span current", exc_info=True)
        return None


def _release_run_context(state: "_RunState") -> None:
    """Release a run's current-span pair once, whichever path gets there first."""
    pair, state.context_token = state.context_token, None
    _release_current(pair)


def _release_current(pair: Any) -> None:
    """Detach a ``_make_current`` pair — only on the asyncio task that
    attached it (``core._detach_current_span``)."""
    if pair is None:
        return
    from struct_sdk.core import _detach_current_span, _safe

    token, enter_task = pair
    _safe(lambda: _detach_current_span(token, enter_task), site="langchain.release_current")


def _record_error(span: trace.Span, err: BaseException, sdk: Any) -> None:
    record_span_error(span, err, sdk, "langchain.error")


def _tool_output_signals_error(output: Any) -> bool:
    """Whether a LangChain tool OUTPUT signals in-band failure: a
    ToolMessage with status "error", or an MCP-style is_error/isError
    boolean-True flag. Each supported key is probed independently
    (``_safe_probe``) so a hostile getter on one cannot mask a readable
    sibling. The hook-free identity checks run FIRST, and the status
    comparison is guarded on its own: ``==`` against an untrusted value
    can itself raise (hostile ``__eq__``), and that must neither mask
    the boolean aliases nor escape to the caller. Mirrors TS
    ``toolOutputSignalsError`` — keep in lockstep (TS needs no eq
    guard: ``===`` has no user hooks)."""
    from struct_sdk.core import _safe_probe

    if output is None:
        return False
    if (
        _safe_probe(output, "is_error") is True
        or _safe_probe(output, "isError") is True
    ):
        return True
    status = _safe_probe(output, "status")
    # Exact-type pin BEFORE comparing: ``==`` dispatches to the untrusted
    # object's ``__eq__``, which could raise, return a truthy fabrication
    # (falsely classifying a successful span as tool_error), or return an
    # object whose ``__bool__`` raises later. With ``type() is str``
    # pinned, the comparison is C-level ``str.__eq__`` — total and
    # honest. LangChain's ToolMessage.status is a plain str literal;
    # mirrors TS's strict ``=== "error"``.
    return type(status) is str and status == "error"


def _set_request_attrs(span: trace.Span, invocation: dict[str, Any]) -> None:
    mapping = [
        ("temperature", "gen_ai.request.temperature"),
        ("max_tokens", "gen_ai.request.max_tokens"),
        ("maxTokens", "gen_ai.request.max_tokens"),
        ("top_p", "gen_ai.request.top_p"),
        ("topP", "gen_ai.request.top_p"),
        ("top_k", "gen_ai.request.top_k"),
        ("topK", "gen_ai.request.top_k"),
        ("frequency_penalty", "gen_ai.request.frequency_penalty"),
        ("presence_penalty", "gen_ai.request.presence_penalty"),
    ]
    for src, dst in mapping:
        val = invocation.get(src)
        if isinstance(val, (int, float)):
            span.set_attribute(dst, val)
    stop = invocation.get("stop") or invocation.get("stop_sequences")
    if isinstance(stop, list) and stop:
        span.set_attribute("gen_ai.request.stop_sequences", stop)


def _set_llm_response_attrs(
    span: trace.Span,
    sdk: StructSDK,
    otel_logger: Any,
    message: Any,
    provider: Optional[str],
    session_id: Optional[str],
) -> None:
    usage = getattr(message, "usage_metadata", None) or {}
    if isinstance(usage, dict):
        if isinstance(usage.get("input_tokens"), int):
            span.set_attribute("gen_ai.usage.input_tokens", usage["input_tokens"])
        if isinstance(usage.get("output_tokens"), int):
            span.set_attribute("gen_ai.usage.output_tokens", usage["output_tokens"])
        details = usage.get("input_token_details") or {}
        cr = details.get("cache_read")
        cc = details.get("cache_creation")
        if isinstance(cr, int) and cr > 0:
            span.set_attribute("gen_ai.usage.cache_read.input_tokens", cr)
        if isinstance(cc, int) and cc > 0:
            span.set_attribute("gen_ai.usage.cache_creation.input_tokens", cc)

    resp_meta = getattr(message, "response_metadata", None) or {}
    resp_model = resp_meta.get("model_name") or resp_meta.get("model")
    if isinstance(resp_model, str):
        span.set_attribute("gen_ai.response.model", resp_model)

    finish = resp_meta.get("finish_reason") or resp_meta.get("stop_reason")
    if isinstance(finish, str):
        mapped = _LANGCHAIN_FINISH_REASON_MAP.get(finish, finish)
        span.set_attribute("gen_ai.response.finish_reasons", [mapped])

    # Prefer the provider message id (``msg_…`` / ``chatcmpl-…``) from
    # response_metadata over LangChain's generated run id (``run-…`` /
    # ``lc_run--…``).  ChatAnthropic (and most LangChain chat model adapters)
    # place the real API-level id in ``response_metadata["id"]`` while
    # ``message.id`` carries a LangChain-internal run UUID.  We use
    # gen_ai.response.id as the duplicate-detection fingerprint, so the
    # provider id must take priority.  The LangChain run id is preserved
    # under ``langchain.run.id`` for joining back to LangChain
    # run data.
    provider_id = resp_meta.get("id")
    lc_run_id = getattr(message, "id", None)
    resp_id = provider_id or lc_run_id
    if isinstance(resp_id, str):
        span.set_attribute("gen_ai.response.id", resp_id)
        # When the LangChain run id differs from the provider id, record
        # it separately so consumers can still join on the run UUID.
        if isinstance(lc_run_id, str) and lc_run_id != resp_id:
            span.set_attribute("langchain.run.id", lc_run_id)

    if sdk.capture_content:
        record_content(sdk, span, "gen_ai.output.messages", _to_output_messages(message))


def _extract_tool_call_id_from_inputs(inputs: Optional[dict[str, Any]]) -> Optional[str]:
    if not isinstance(inputs, dict):
        return None
    id_val = inputs.get("id")
    if isinstance(id_val, str) and id_val:
        return id_val
    return None


def _push_pending_tool_calls(pairs: list[tuple[str, str]]) -> None:
    from struct_sdk.core import _ambient_pending_tool_calls
    _ambient_pending_tool_calls().enqueue(pairs)


def _pop_pending_tool_call_id(name: str) -> Optional[str]:
    from struct_sdk.core import _pending_tool_calls
    pending = _pending_tool_calls.get(None)
    return pending.consume(name) if pending is not None else None


def _propagate_user_prompt(agent_span: trace.Span, messages: list[Any]) -> None:
    try:
        existing = None
        if hasattr(agent_span, "attributes"):
            existing = cast("Mapping[str, Any]", agent_span.attributes).get("gen_ai.input.messages")
        if existing:
            return
        parts = _last_user_parts(messages)
        if parts is None:
            return
        agent_span.set_attribute(
            "gen_ai.input.messages",
            _truncate_and_serialize([{"role": "user", "parts": parts}]),
        )
    except Exception:  # noqa: BLE001
        pass


def _to_input_messages(messages: list[Any]) -> str:
    try:
        out = [{"role": role, "parts": parts} for role, parts in (_message_to_role_and_parts(m) for m in messages)]
        return _truncate_and_serialize(out)
    except Exception:  # noqa: BLE001
        return "[]"


def _to_output_messages(message: Any) -> str:
    try:
        _role, parts = _message_to_role_and_parts(message)
        resp_meta = getattr(message, "response_metadata", None) or {}
        finish = resp_meta.get("finish_reason") or resp_meta.get("stop_reason")
        msg: dict[str, Any] = {"role": "assistant", "parts": parts}
        if isinstance(finish, str):
            msg["finish_reason"] = _LANGCHAIN_FINISH_REASON_MAP.get(finish, finish)
        return _truncate_and_serialize([msg])
    except Exception:  # noqa: BLE001
        return "[]"
