#!/usr/bin/env python3
"""Interactive LangGraph agent demo with Struct observability.

Uses LangGraph's prebuilt create_react_agent, which works with both
langchain 0.3+ and langchain 1.x. Tests BaseChatModel, BaseTool, and
CompiledStateGraph instrumentation.

Demonstrates a SUBAGENT pattern:
- Orchestrator agent has tools: calculator + delegate_to_research
- delegate_to_research invokes an inner ResearchAgent (another create_react_agent)
- ResearchAgent has its own tools: search + get_weather

When you ask the orchestrator something that requires research, you'll see
a nested span hierarchy in the UI:

    invoke_agent Orchestrator (session_id=A)
      ├── chat gpt-4o-mini
      ├── execute_tool delegate_to_research
      │   └── invoke_agent ResearchAgent (session_id=B, parent_session_id=A)
      │       ├── chat gpt-4o-mini
      │       └── execute_tool get_weather
      └── chat gpt-4o-mini

Usage:
    # Set env vars directly or in .env file:
    export STRUCT_INGEST_KEY=pk-...
    export OPENAI_API_KEY=sk-...
    # Optional:
    export STRUCT_ENDPOINT=https://ingest.struct.ai  # defaults to prod

    uv sync --extra demo
    uv run python tests/demo_langchain_agent.py
"""

from __future__ import annotations

import os
import sys
import uuid


def main() -> None:
    # Load .env if present
    try:
        from dotenv import load_dotenv
        load_dotenv()
    except ImportError:
        pass

    ingest_key = os.environ.get("STRUCT_INGEST_KEY")
    if not ingest_key:
        print("Error: STRUCT_INGEST_KEY not set. Set it in env or .env file.")
        sys.exit(1)

    has_openai = bool(os.environ.get("OPENAI_API_KEY"))
    has_anthropic = bool(os.environ.get("ANTHROPIC_API_KEY"))
    if not has_openai and not has_anthropic:
        print("Error: set OPENAI_API_KEY or ANTHROPIC_API_KEY.")
        sys.exit(1)

    endpoint = os.environ.get("STRUCT_ENDPOINT", "https://ingest.struct.ai")

    # Initialize Struct SDK — auto-instruments langchain_core + langgraph
    import struct_sdk
    struct_sdk.struct.init(
        ingest_key=ingest_key,
        service_name="langchain-demo-agent",
        environment="development",
        endpoint=endpoint,
    )
    print(f"Struct SDK initialized: endpoint={endpoint}")

    # Import LangChain AFTER struct.init() so patches are applied
    from langchain_core.tools import tool
    from langgraph.prebuilt import create_react_agent
    from langgraph.checkpoint.memory import MemorySaver

    if has_anthropic:
        from langchain_anthropic import ChatAnthropic
        model = ChatAnthropic(model="claude-haiku-4-5-20251001", temperature=0)
        print("Using ChatAnthropic (claude-haiku-4-5-20251001)")
    else:
        from langchain_openai import ChatOpenAI
        model = ChatOpenAI(model="gpt-4o-mini", temperature=0)
        print("Using ChatOpenAI (gpt-4o-mini)")

    # Conversation history persistence. Without a checkpointer the agent has
    # no memory across turns — each .invoke() sees only the new user message.
    # MemorySaver keys history by the `thread_id` passed in config, so every
    # turn of this interactive session accumulates into one conversation.
    checkpointer = MemorySaver()

    # ---------------------------------------------------------------
    # Inner (sub)agent: ResearchAgent — has its own search + weather tools
    # ---------------------------------------------------------------

    @tool
    def search(query: str) -> str:
        """Search for information. Returns mock results for demo purposes."""
        return f"Search results for '{query}': (mock) This would query a real search API."

    @tool
    def get_weather(city: str) -> str:
        """Get the current weather for a city."""
        data = {
            "new york": "72°F, Sunny",
            "london": "58°F, Cloudy",
            "tokyo": "68°F, Clear",
            "paris": "65°F, Partly Cloudy",
        }
        return data.get(city.lower(), f"Weather data not available for {city}")

    research_agent = create_react_agent(
        model=model,
        tools=[search, get_weather],
        prompt=(
            "You are a research specialist. Use the search and weather tools "
            "to gather information. Return a concise factual summary."
        ),
        name="ResearchAgent",
        checkpointer=checkpointer,
    )

    # ---------------------------------------------------------------
    # Outer orchestrator agent tools: calculator + delegate_to_research
    # ---------------------------------------------------------------

    @tool
    def calculator(expression: str) -> str:
        """Evaluate a mathematical expression. Supports basic arithmetic."""
        try:
            # NOTE: demo only — eval is unsafe. Don't use in production.
            result = eval(expression, {"__builtins__": {}}, {})
            return str(result)
        except Exception as e:
            return f"Error: {e}"

    @tool
    def delegate_to_research(research_question: str) -> str:
        """Delegate a research/information-gathering question to the ResearchAgent.

        Use this whenever you need to search for information or look up weather.
        Pass a specific natural-language question. Returns the agent's findings.
        """
        # Invoking the inner graph triggers a NESTED invoke_agent span.
        # Its session_id is new; struct.agent.parent_session_id links it
        # back to the orchestrator's session.
        # Use a fresh thread_id per delegation so the research agent starts
        # from a clean slate for each question (subagent history is scoped
        # to one research task, not the outer conversation).
        sub_thread_id = f"research-{uuid.uuid4()}"
        result = research_agent.invoke(
            {"messages": [("user", research_question)]},
            config={"configurable": {"thread_id": sub_thread_id}},
        )
        return result["messages"][-1].content

    orchestrator = create_react_agent(
        model=model,
        tools=[calculator, delegate_to_research],
        prompt=(
            "You are an orchestrator. You have a calculator and can delegate "
            "research questions (search, weather) to a specialist agent via "
            "delegate_to_research. Plan multi-step answers by combining both."
        ),
        name="Orchestrator",
        checkpointer=checkpointer,
    )

    # One thread_id for the whole interactive session — the Struct SDK uses
    # LangGraph's thread_id as gen_ai.conversation.id, so all turns share one session
    # and one trace hierarchy in the UI. Change thread_id to start a new
    # conversation.
    thread_id = f"demo-{uuid.uuid4()}"
    config = {"configurable": {"thread_id": thread_id}}

    print("\n--- LangGraph Orchestrator + ResearchAgent Demo ---")
    print(f"Conversation thread_id: {thread_id}")
    print("Type your message (or 'quit' to exit):")
    print("Single-agent: 'What is 42 * 17?'")
    print("Subagent:    'What's the weather in Tokyo?' (delegates to ResearchAgent)")
    print("Both:        'Look up the weather in Tokyo, then compute 150% of that temperature.'\n")

    while True:
        try:
            user_input = input("You: ").strip()
        except (EOFError, KeyboardInterrupt):
            print("\nGoodbye!")
            break

        if not user_input:
            continue
        if user_input.lower() in ("quit", "exit", "q"):
            print("Goodbye!")
            break

        try:
            result = orchestrator.invoke(
                {"messages": [("user", user_input)]},
                config=config,
            )
            final = result["messages"][-1]
            print(f"Agent: {final.content}\n")
        except Exception as e:
            print(f"Error: {e}\n")


if __name__ == "__main__":
    main()
