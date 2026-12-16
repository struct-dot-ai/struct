"""Integration conformance tests for struct-sdk-python.

These tests make REAL API calls to Anthropic and/or OpenAI. They are gated
by environment variables so that default CI (no keys exported) skips all of
them automatically — no mocks, no network stubs.

Scenarios
---------
A  LangChain parallel fan-out → distinct tool.call.ids (no collision), one chat per response.id
B  struct.agent() wrap → exactly ONE invoke_agent (no twin)
C  ChatAnthropic under LangChain → ONE chat span + provider ``msg_`` response.id + no suppressed exception
D  Subagent conversation.id == parent conversation.id
E  Native Anthropic standalone → one chat span via the provider patch
F  background worker pattern: manual struct.agent + native Anthropic returning tool_use + struct.tool
   → one invoke_agent, one native chat span (struct-sdk-anthropic, msg_ id),
     execute_tool with the CORRECT native tool.call.id, uniform conv
G  Customer's exact path: OpenAI omni via create_agent + ProviderStrategy + sub_agent_as_tool
   → one invoke_agent omni_agent (twin-suppressed), uniform conv, distinct tool ids,
     one chat per response.id

How to run
----------
Export keys, then:

    export ANTHROPIC_API_KEY=sk-ant-...
    export OPENAI_API_KEY=sk-...          # only needed for scenario G
    uv run --extra demo pytest tests/test_integration_conformance.py -m integration -q

Skip check (no keys):

    uv run --extra demo pytest -q          # integration tests skipped, rest green

Optional overrides:

    OMNI_MODEL   OpenAI model for scenario G (default: gpt-5.2)
"""

from __future__ import annotations

import asyncio
import logging
import os
import threading
from collections import Counter
from typing import Any, Sequence

import pytest
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import (
    SimpleSpanProcessor,
    SpanExporter,
    SpanExportResult,
)

from struct_sdk.core import StructSDK, _patched_integrations

try:
    from langchain_core.runnables import RunnableConfig
except ImportError:
    RunnableConfig = Any  # type: ignore[assignment,misc]

# ---------------------------------------------------------------------------
# Env-key guards
# ---------------------------------------------------------------------------

_HAS_ANTHROPIC_KEY = bool(os.environ.get("ANTHROPIC_API_KEY"))
_HAS_OPENAI_KEY = bool(os.environ.get("OPENAI_API_KEY"))

_NEEDS_ANTHROPIC = pytest.mark.skipif(
    not _HAS_ANTHROPIC_KEY,
    reason="ANTHROPIC_API_KEY not set — skipping integration test",
)
_NEEDS_BOTH_KEYS = pytest.mark.skipif(
    not (_HAS_ANTHROPIC_KEY and _HAS_OPENAI_KEY),
    reason="ANTHROPIC_API_KEY and/or OPENAI_API_KEY not set — skipping integration test",
)

ANTH_MODEL = "claude-haiku-4-5-20251001"
OMNI_MODEL = os.environ.get("OMNI_MODEL", "gpt-5.2")

# ---------------------------------------------------------------------------
# In-memory span exporter
# ---------------------------------------------------------------------------


class _MemExporter(SpanExporter):
    """Thread-safe in-memory span collector."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.spans: list[ReadableSpan] = []

    def export(self, spans: Sequence[ReadableSpan]) -> SpanExportResult:
        with self._lock:
            self.spans.extend(spans)
        return SpanExportResult.SUCCESS

    def clear(self) -> None:
        with self._lock:
            self.spans = []

    def shutdown(self) -> None:
        pass


# ---------------------------------------------------------------------------
# Suppressed-exception capture (mirrors /tmp/live_validate.py)
# ---------------------------------------------------------------------------


class _SuppressedCatcher(logging.Handler):
    """Captures any 'Struct SDK suppressed exception' or cross-context messages."""

    def __init__(self) -> None:
        super().__init__()
        self.messages: list[str] = []

    def emit(self, record: logging.LogRecord) -> None:
        msg = record.getMessage()
        if "suppressed exception" in msg.lower() or "different Context" in msg:
            self.messages.append(msg)

    def clear(self) -> None:
        self.messages = []


# ---------------------------------------------------------------------------
# Shared fixtures
# ---------------------------------------------------------------------------


@pytest.fixture(scope="module")
def sdk_and_exporter():
    """One SDK + exporter shared across all scenarios in this module.

    The SDK must be initialised exactly once (it guards against re-init).
    Each test clears the exporter before running.
    """
    _patched_integrations.clear()
    sdk = StructSDK()
    sdk.init(
        ingest_key="pk-test",
        service_name="integration-conformance",
        environment="test",
        endpoint="http://localhost:9",  # unreachable — we use SimpleSpanProcessor
    )
    exp = _MemExporter()
    assert sdk.ai_tracer_provider is not None
    sdk.ai_tracer_provider.add_span_processor(SimpleSpanProcessor(exp))
    return sdk, exp


@pytest.fixture(scope="module")
def suppressed_catcher():
    catcher = _SuppressedCatcher()
    logging.getLogger().addHandler(catcher)
    return catcher


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def _spans_named(exp: _MemExporter, prefix: str) -> list[ReadableSpan]:
    return [s for s in exp.spans if s.name.startswith(prefix)]


def _scope(s: ReadableSpan) -> str:
    return s.instrumentation_scope.name if s.instrumentation_scope else "?"


def _attr(s: ReadableSpan, k: str) -> object:
    return s.attributes.get(k) if s.attributes else None


# ---------------------------------------------------------------------------
# Scenario A — LangChain parallel fan-out
# ---------------------------------------------------------------------------


@pytest.mark.integration
@_NEEDS_ANTHROPIC
@pytest.mark.asyncio(loop_scope="module")
async def test_A_parallel_fanout_distinct_tool_ids(sdk_and_exporter):  # noqa: N802
    """Parallel fan-out should produce distinct tool.call.ids with no collisions."""
    from langchain_anthropic import ChatAnthropic
    from langchain_core.messages import HumanMessage
    from langchain_core.tools import tool
    from langchain.agents import create_agent

    sdk, exp = sdk_and_exporter
    exp.clear()

    def _model():
        return ChatAnthropic(model=ANTH_MODEL, temperature=0, max_tokens=512)

    @tool("read_module_file", description="Read a module file and return its contents.")
    async def read_module_file(path: str) -> str:
        await asyncio.sleep(0.005)
        return f"<contents of {path}>"

    mods = ["productGrid", "richText", "banner", "heroHeader", "testimonial", "GeneralAccordions"]
    agents = {
        m: create_agent(model=_model(), tools=[read_module_file], name=f"module_agent_module/{m}")
        for m in mods
    }

    async def _run(m: str) -> None:
        async for _ in agents[m].astream(
            {
                "messages": [
                    HumanMessage(
                        f"Read these 3 files with read_module_file: {m}/a.tsx, {m}/b.tsx, {m}/c.tsx"
                        " — one call each, then say done."
                    )
                ]
            },
            stream_mode=["updates"],
        ):
            pass

    async with sdk.agent(name="omni_agent", session_id="A"):
        await asyncio.gather(*[_run(m) for m in mods])

    tools = _spans_named(exp, "execute_tool read_module_file")
    ids = [_attr(s, "gen_ai.tool.call.id") for s in tools]
    non_none = [i for i in ids if i]
    dups = {k: v for k, v in Counter(non_none).items() if v > 1}

    assert tools, "expected at least one tool span"
    assert not dups, f"duplicate tool.call.ids detected: {dups}"
    assert len(set(non_none)) == len(non_none), f"tool.call.ids not distinct: {non_none}"

    # one chat per response.id — no duplicate response ids
    chats = _spans_named(exp, "chat ")
    rids = [_attr(s, "gen_ai.response.id") for s in chats]
    rdups = {k: v for k, v in Counter([r for r in rids if r]).items() if v > 1}
    assert not rdups, f"duplicate response.ids across chat spans: {rdups}"


# ---------------------------------------------------------------------------
# Scenario B — struct.agent twin suppression
# ---------------------------------------------------------------------------


@pytest.mark.integration
@_NEEDS_ANTHROPIC
@pytest.mark.asyncio(loop_scope="module")
async def test_B_struct_agent_no_twin(sdk_and_exporter):  # noqa: N802
    """struct.agent() wrap should produce exactly ONE invoke_agent span (no twin)."""
    from langchain_anthropic import ChatAnthropic
    from langchain_core.messages import HumanMessage
    from langchain_core.tools import tool
    from langchain.agents import create_agent

    sdk, exp = sdk_and_exporter
    exp.clear()

    @tool("read_module_file", description="Read a module file.")
    async def read_module_file(path: str) -> str:
        await asyncio.sleep(0.005)
        return f"<contents of {path}>"

    a = create_agent(
        model=ChatAnthropic(model=ANTH_MODEL, temperature=0, max_tokens=512),
        tools=[read_module_file],
        name="omni_agent",
    )

    async with sdk.agent(name="omni_agent", session_id="B"):
        await a.ainvoke(
            {"messages": [HumanMessage("Read omni/x.tsx with read_module_file then say done.")]}
        )

    agents = _spans_named(exp, "invoke_agent omni_agent")
    assert len(agents) == 1, (
        f"expected exactly 1 invoke_agent omni_agent, got {len(agents)}: "
        f"scopes={[_scope(s) for s in agents]}"
    )

    convs = {_attr(s, "gen_ai.conversation.id") for s in exp.spans if _attr(s, "gen_ai.conversation.id")}
    assert convs == {"B"}, f"expected uniform conversation.id 'B', got {convs}"


# ---------------------------------------------------------------------------
# Scenario C — ChatAnthropic under LangChain
# ---------------------------------------------------------------------------


@pytest.mark.integration
@_NEEDS_ANTHROPIC
@pytest.mark.asyncio(loop_scope="module")
async def test_C_chat_suppression_and_provider_id(sdk_and_exporter, suppressed_catcher):  # noqa: N802
    """ChatAnthropic under LangChain → ONE chat span with provider msg_ id, no exception."""
    from langchain_anthropic import ChatAnthropic
    from langchain_core.messages import HumanMessage
    from langchain.agents import create_agent

    sdk, exp = sdk_and_exporter
    exp.clear()
    suppressed_catcher.clear()

    a = create_agent(
        model=ChatAnthropic(model=ANTH_MODEL, temperature=0, max_tokens=512),
        tools=[],
        name="solo",
    )

    async with sdk.agent(name="solo", session_id="C"):
        await a.ainvoke({"messages": [HumanMessage("Reply with one word: hello")]})

    chats = _spans_named(exp, "chat ")
    assert len(chats) == 1, (
        f"expected exactly 1 chat span, got {len(chats)}: scopes={[_scope(s) for s in chats]}"
    )

    rid = _attr(chats[0], "gen_ai.response.id")
    assert rid and str(rid).startswith("msg_"), f"response.id should be provider msg_ id, got {rid!r}"

    assert not suppressed_catcher.messages, (
        f"unexpected suppressed exceptions: {suppressed_catcher.messages[:2]}"
    )


# ---------------------------------------------------------------------------
# Scenario D — subagent conversation.id == parent
# ---------------------------------------------------------------------------


@pytest.mark.integration
@_NEEDS_ANTHROPIC
@pytest.mark.asyncio(loop_scope="module")
async def test_D_subagent_conv_id_equals_parent(sdk_and_exporter):  # noqa: N802
    """Subagent conversation.id must equal the parent conversation.id."""
    from langchain_anthropic import ChatAnthropic
    from langchain_core.messages import HumanMessage
    from langchain_core.tools import tool
    from langchain.agents import create_agent

    sdk, exp = sdk_and_exporter
    exp.clear()

    @tool("read_module_file", description="Read a module file.")
    async def read_module_file(path: str) -> str:
        await asyncio.sleep(0.005)
        return f"<contents of {path}>"

    bi = create_agent(
        model=ChatAnthropic(model=ANTH_MODEL, temperature=0, max_tokens=400),
        tools=[read_module_file],
        name="bi_agent",
    )

    @tool("bi", description="Delegate to the bi sub-agent.")
    async def bi_tool(query: str, config: RunnableConfig) -> str:
        await bi.ainvoke({"messages": [HumanMessage(query)]}, config=config)
        return "bi done"

    omni = create_agent(
        model=ChatAnthropic(model=ANTH_MODEL, temperature=0, max_tokens=512),
        tools=[bi_tool],
        name="omni_agent",
    )

    async with sdk.agent(name="omni_agent", session_id="D"):
        await omni.ainvoke(
            {"messages": [HumanMessage("Call the bi tool with 'read d/x.tsx'.")]}
        )

    subs = [
        s
        for s in _spans_named(exp, "invoke_agent")
        if _attr(s, "gen_ai.agent.name") in ("bi_agent",)
    ]
    assert subs, "expected at least one bi_agent invoke_agent span"
    sub_convs = {_attr(s, "gen_ai.conversation.id") for s in subs}
    assert sub_convs == {"D"}, (
        f"bi_agent spans should all have conversation.id='D', got {sub_convs}"
    )


# ---------------------------------------------------------------------------
# Scenario E — native Anthropic standalone (SYNC)
# ---------------------------------------------------------------------------


@pytest.mark.integration
@_NEEDS_ANTHROPIC
def test_E_native_anthropic_standalone(sdk_and_exporter):  # noqa: N802
    """Native Anthropic client (no LangChain) → exactly one chat span via the provider patch."""
    import anthropic

    sdk, exp = sdk_and_exporter
    exp.clear()

    with sdk.agent(name="native", session_id="E"):
        anthropic.Anthropic().messages.create(
            model=ANTH_MODEL,
            max_tokens=32,
            messages=[{"role": "user", "content": "Reply with one word: hi"}],
        )

    chats = _spans_named(exp, "chat ")
    assert len(chats) == 1, (
        f"expected exactly 1 chat span, got {len(chats)}: "
        f"scopes={[_scope(s) for s in chats]}, "
        f"response.id={_attr(chats[0], 'gen_ai.response.id') if chats else None}"
    )


# ---------------------------------------------------------------------------
# Scenario F — background worker pattern (SYNC)
# ---------------------------------------------------------------------------


@pytest.mark.integration
@_NEEDS_ANTHROPIC
def test_F_worker_native_flow(sdk_and_exporter):  # noqa: N802
    """background worker style: manual struct.agent + native Anthropic tool_use + struct.tool.

    Assertions:
    - exactly one invoke_agent persistent_agent
    - exactly one chat span scoped to struct-sdk-anthropic with a msg_ response.id
    - execute_tool span's tool.call.id matches the tool_use.id from the API response
    - all spans share the same conversation.id
    """
    import anthropic

    sdk, exp = sdk_and_exporter
    exp.clear()

    client = anthropic.Anthropic()
    tools_def = [
        {
            "name": "get_weather",
            "description": "Get weather",
            "input_schema": {
                "type": "object",
                "properties": {"city": {"type": "string"}},
                "required": ["city"],
            },
        }
    ]

    tu_id: str | None = None
    with sdk.agent(name="persistent_agent", session_id="W"):
        resp = client.messages.create(
            model=ANTH_MODEL,
            max_tokens=256,
            tools=tools_def,
            messages=[{"role": "user", "content": "Use get_weather for SF."}],
        )
        tu = next((b for b in resp.content if getattr(b, "type", None) == "tool_use"), None)
        tu_id = getattr(tu, "id", None)
        with sdk.tool(name="get_weather"):
            pass

    agents = _spans_named(exp, "invoke_agent persistent_agent")
    assert len(agents) == 1, (
        f"expected exactly 1 invoke_agent persistent_agent, got {len(agents)}: "
        f"scopes={[_scope(s) for s in agents]}"
    )

    chats = _spans_named(exp, "chat ")
    assert len(chats) == 1, f"expected exactly 1 chat span, got {len(chats)}"
    chat_scope = _scope(chats[0])
    assert chat_scope == "struct-sdk-anthropic", (
        f"chat span should be scoped to struct-sdk-anthropic, got {chat_scope!r}"
    )
    rid = _attr(chats[0], "gen_ai.response.id")
    assert rid and str(rid).startswith("msg_"), (
        f"chat span response.id should be a provider msg_ id, got {rid!r}"
    )

    tools_sp = _spans_named(exp, "execute_tool get_weather")
    assert tools_sp, "expected at least one execute_tool get_weather span"
    tid = _attr(tools_sp[0], "gen_ai.tool.call.id")
    if tu_id is not None:
        assert tid == tu_id, (
            f"execute_tool tool.call.id={tid!r} does not match tool_use.id={tu_id!r}"
        )
    else:
        assert tid is not None, "execute_tool span has no tool.call.id"

    convs = {
        _attr(s, "gen_ai.conversation.id")
        for s in exp.spans
        if _attr(s, "gen_ai.conversation.id")
    }
    assert convs == {"W"}, f"expected uniform conversation.id='W', got {convs}"


# ---------------------------------------------------------------------------
# Scenario G — customer's exact OpenAI + ProviderStrategy path
# ---------------------------------------------------------------------------


@pytest.mark.integration
@_NEEDS_BOTH_KEYS
@pytest.mark.asyncio(loop_scope="module")
async def test_G_customer_openai_providerstrategy(sdk_and_exporter):  # noqa: N802
    """Customer's exact path: OpenAI omni via create_agent + ProviderStrategy + sub_agent_as_tool.

    Skips/xfails gracefully if the OpenAI model id is unavailable.
    """
    try:
        from langchain.agents.structured_output import ProviderStrategy  # type: ignore[import]
    except Exception as exc:
        pytest.skip(f"ProviderStrategy not available: {exc}")

    from langchain_anthropic import ChatAnthropic
    from langchain_openai import ChatOpenAI
    from langchain_core.messages import HumanMessage
    from langchain_core.tools import tool
    from langchain.agents import create_agent
    from pydantic import BaseModel

    sdk, exp = sdk_and_exporter
    exp.clear()

    class AgentResponse(BaseModel):
        answer: str

    @tool("read_module_file", description="Read a module file.")
    async def read_module_file(path: str) -> str:
        await asyncio.sleep(0.005)
        return f"<{path}>"

    bi = create_agent(
        model=ChatAnthropic(model=ANTH_MODEL, temperature=0, max_tokens=400),
        tools=[read_module_file],
        name="bi_agent",
    )

    @tool("bi", description="Delegate to bi sub-agent.")
    async def bi_tool(query: str, config: RunnableConfig) -> str:
        await bi.ainvoke({"messages": [HumanMessage(query)]}, config=config)
        return "bi done"

    try:
        omni = create_agent(
            model=ChatOpenAI(model=OMNI_MODEL, temperature=0),
            tools=[bi_tool, read_module_file],
            name="omni_agent",
            response_format=ProviderStrategy(AgentResponse),
        )
    except Exception as exc:
        pytest.skip(f"Could not create omni agent with model {OMNI_MODEL!r}: {exc}")
        return

    try:
        async with sdk.agent(name="omni_agent", session_id="G"):
            async for _ in omni.astream(
                {
                    "messages": [
                        HumanMessage(
                            "Read g/x.tsx with read_module_file, then call bi with"
                            " 'read g/y.tsx', then answer."
                        )
                    ]
                },
                stream_mode=["updates"],
            ):
                pass
    except Exception as exc:
        pytest.xfail(
            f"OpenAI model {OMNI_MODEL!r} unavailable or errored: {type(exc).__name__}: {exc}"
            " (set OMNI_MODEL env to a valid model)"
        )

    # assertions
    omni_spans = _spans_named(exp, "invoke_agent omni_agent")
    assert len(omni_spans) == 1, (
        f"expected exactly 1 invoke_agent omni_agent (twin suppressed), got {len(omni_spans)}: "
        f"scopes={[_scope(s) for s in omni_spans]}"
    )

    convs = {
        _attr(s, "gen_ai.conversation.id")
        for s in exp.spans
        if _attr(s, "gen_ai.conversation.id")
    }
    assert convs == {"G"}, f"expected uniform conversation.id='G', got {convs}"

    tools_sp = _spans_named(exp, "execute_tool read_module_file")
    ids = [_attr(s, "gen_ai.tool.call.id") for s in tools_sp]
    non_none = [i for i in ids if i]
    dups = {k: v for k, v in Counter(non_none).items() if v > 1}
    assert not dups, f"duplicate tool.call.ids in G: {dups}"

    chats = _spans_named(exp, "chat ")
    rids = [_attr(s, "gen_ai.response.id") for s in chats]
    rdups = {k: v for k, v in Counter([r for r in rids if r]).items() if v > 1}
    assert not rdups, f"duplicate response.ids in G: {rdups}"


# ---------------------------------------------------------------------------
# Scenario H — REVISION R1: explicit break-out + inline grouping model
# ---------------------------------------------------------------------------


@pytest.mark.integration
@_NEEDS_ANTHROPIC
def test_H_r1_breakout_grouping_model(sdk_and_exporter):  # noqa: N802
    """REVISION R1 grouping model:

    1. persistent agent (session_id="P") wrapping a native Anthropic call.
    2. Nested investigation agent (session_id="INV", DIFFERENT id):
       - Must be a DIFFERENT TraceId (new root trace)
       - conversation.id == "INV"
       - carries a spawned-by Link to the persistent agent span
       - struct.agent.parent_session_id == "P"
       - its own native chat shares its trace (not "P"'s trace)
    3. Inline counterpart nested inside "P" with session_id="P":
       - Must share the SAME TraceId as the persistent agent
       - conversation.id == "P"
    """
    import anthropic

    sdk, exp = sdk_and_exporter
    exp.clear()

    client = anthropic.Anthropic()

    with sdk.agent(name="persistent", session_id="P"):
        # Own native call under P
        client.messages.create(
            model=ANTH_MODEL,
            max_tokens=16,
            messages=[{"role": "user", "content": "Reply with one word: alpha"}],
        )
        # Break-out: investigation with a DIFFERENT explicit session id
        with sdk.agent(name="investigation", session_id="INV"):
            client.messages.create(
                model=ANTH_MODEL,
                max_tokens=16,
                messages=[{"role": "user", "content": "Reply with one word: beta"}],
            )
        # Inline: same id as outer → stays in same trace
        with sdk.agent(name="inline_sub", session_id="P"):
            pass

    # ── Collect spans ──────────────────────────────────────────────────────
    persistent_spans = _spans_named(exp, "invoke_agent persistent")
    investigation_spans = _spans_named(exp, "invoke_agent investigation")
    inline_spans = _spans_named(exp, "invoke_agent inline_sub")

    assert persistent_spans, "expected invoke_agent persistent span"
    assert investigation_spans, "expected invoke_agent investigation span"
    assert inline_spans, "expected invoke_agent inline_sub span"

    p_span = persistent_spans[0]
    inv_span = investigation_spans[0]
    inline_span = inline_spans[0]

    # ── 1. Break-out assertions ────────────────────────────────────────────
    p_trace = p_span.context.trace_id
    inv_trace = inv_span.context.trace_id

    assert p_trace != inv_trace, (
        f"investigation must be in a NEW trace (different TraceId); "
        f"both have trace_id={hex(p_trace)}"
    )
    assert _attr(inv_span, "gen_ai.conversation.id") == "INV", (
        f"investigation conversation.id should be 'INV', got {_attr(inv_span, 'gen_ai.conversation.id')!r}"
    )
    assert _attr(inv_span, "struct.agent.parent_session_id") == "P", (
        f"investigation parent_session_id should be 'P', got {_attr(inv_span, 'struct.agent.parent_session_id')!r}"
    )

    # spawned-by Link from investigation span → persistent agent span
    link_targets = [lnk.context.span_id for lnk in (inv_span.links or [])]
    assert p_span.context.span_id in link_targets, (
        f"investigation span must carry a Link to the persistent agent span; "
        f"links={link_targets!r}, persistent span_id={hex(p_span.context.span_id)}"
    )

    # ── 2. Chat co-location — each session's chat stays in its own trace ──
    # persistent's chat (alpha) must be in trace P
    p_chats = [s for s in _spans_named(exp, "chat ") if s.context.trace_id == p_trace]
    assert p_chats, (
        f"expected at least one chat span in the persistent agent's trace ({hex(p_trace)}); "
        f"all chat traces={[hex(s.context.trace_id) for s in _spans_named(exp, 'chat ')]}"
    )

    # investigation's chat (beta) must be in trace INV
    inv_chats = [s for s in _spans_named(exp, "chat ") if s.context.trace_id == inv_trace]
    assert inv_chats, (
        f"expected at least one chat span in the investigation trace ({hex(inv_trace)})"
    )

    # ── 3. Inline subagent shares persistent's trace ──────────────────────
    assert inline_span.context.trace_id == p_trace, (
        f"inline_sub (session_id='P') must share trace with persistent; "
        f"inline trace={hex(inline_span.context.trace_id)}, persistent trace={hex(p_trace)}"
    )
    assert _attr(inline_span, "gen_ai.conversation.id") == "P", (
        f"inline_sub conversation.id should be 'P', got {_attr(inline_span, 'gen_ai.conversation.id')!r}"
    )
