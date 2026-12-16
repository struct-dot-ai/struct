"""Agent over-promotion detection (Workstream C).

LangChain/LangGraph fires ``on_chain_start`` for every internal Runnable. Only
user-meaningful agent chains should be promoted to ``invoke_agent`` spans;
structured-output plumbing and bare output parsers must NOT — otherwise they
render as phantom agent runs (e.g. ``invoke_agent PydanticToolsParser`` /
``invoke_agent RunnableParallel<raw>`` orphans).

``with_structured_output(include_raw=True)``
emits ``RunnableParallel<raw>`` + ``RunnableAssign<parsed,parsing_error>``, and
the ``ProviderStrategy`` → tool-calling fallback invokes a ``PydanticToolsParser``
as a Runnable. In Python ``serialized`` is ``None`` for these, so detection
hinges on ``run_name``.
"""

from __future__ import annotations

from typing import Any

from struct_sdk.langchain import _is_agent_chain


def _serialized(cls: str) -> dict[str, Any]:
    return {"id": ["langchain", "schema", "runnable", cls], "name": cls}


class TestAgentOverPromotion:
    def test_parametrized_structured_output_runnables_not_promoted(self) -> None:
        # with_structured_output(include_raw=True) → parametrized Runnable names.
        # The denylist holds the BASE names; the parametrized variants
        # (``Base<...>``) must resolve to the same denied base, not fall through
        # to the user-named-chain catch-all.
        for name in (
            "RunnableParallel<raw>",
            "RunnableAssign<parsed,parsing_error>",
            "RunnableSequence<context,parser>",
            "RunnableParallel<raw,parsed,parsing_error>",
        ):
            assert _is_agent_chain(None, None, name, None) is False, (
                f"{name!r} (structured-output plumbing) must NOT be promoted to invoke_agent"
            )

    def test_bare_output_parsers_not_promoted(self) -> None:
        for name in ("PydanticToolsParser", "JsonOutputParser", "StrOutputParser"):
            assert _is_agent_chain(None, None, name, None) is False, (
                f"{name!r} (output parser) must NOT be promoted to invoke_agent"
            )

    def test_real_compiled_graph_is_promoted(self) -> None:
        # A genuine LangGraph agent (class identifies it) → invoke_agent.
        assert _is_agent_chain(_serialized("CompiledStateGraph"), None, "omni", None) is True

    def test_user_named_chain_still_promoted(self) -> None:
        # A genuinely user-named chain (not internal plumbing, no <...> params)
        # stays an agent boundary — don't over-correct.
        assert _is_agent_chain(None, None, "my_research_agent", None) is True
