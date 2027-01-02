# Struct Python SDK

Collect logs, metrics, and traces from your Python services. Once the SDK is
running, publish **Observations** to add telemetry without editing application
code or redeploying. For example, capture the order ID and payment provider
when checkout fails.

## Install

```bash
pip install "struct-sdk[auto]"
```

The SDK requires Python 3.10 or later. Observations require the native runtime on
CPython 3.12, 3.13, or 3.14 (3.14.5 or later); free-threaded builds aren't supported.

## Quickstart

Create an ingest key and set it as `STRUCT_INGEST_KEY` in your service's
environment. Call `struct.init()` once at process startup, before importing
the libraries you want to instrument.

```python
import os
from struct_sdk import struct

struct.init(
    ingest_key=os.environ["STRUCT_INGEST_KEY"],
    service_name="checkout-api",
    environment="production",
)
```

On supported CPython builds, leave Observations on at startup so you can add
a signal later without restarting the service. Omit the `observations` argument.
If a service intentionally sets `STRUCT_OBSERVATIONS=off` or passes
`observations=False`, ordinary traces can still arrive while live capture is off.

The setup guide covers ingest keys, automatic instrumentation, and checking
which signals reached Struct. [Python setup guide](https://docs.struct.ai/observability/instrumentation/python)

## Add telemetry to a running service

An Observation specifies which function to watch, when to capture, and which
values to send as a structured event, span, or metric. Ask your coding agent
to publish an Observation or use the Struct CLI. After the running SDK picks
up the configuration, it captures data on subsequent calls to the function.

Use a signed ingest key with access to the service and environment to read
Observation configuration. To verify live capture, exercise the target after
publication and run `struct observations verify <scope-id> --since 15m --json`
with the scope ID from publication to check delivery and health. Then use
`struct telemetry query` to inspect fresh events, spans or metric samples
and check the expected values. [Observations guide](https://docs.struct.ai/observability/observations/overview)

## AI agent tracing

The SDK also uses OpenTelemetry to trace agent runs, model calls, and tool
calls, with token usage for supported providers. Install the libraries your
application uses.

```bash
pip install anthropic
pip install openai
pip install pydantic-ai-slim
pip install openai-agents
pip install mcp
pip install google-genai
pip install "litellm[mcp]"   # LiteLLM needs mcp for calls with tools
pip install claude-agent-sdk
pip install langchain-core langgraph
pip install llama-index-core llama-index-llms-openai   # or the provider integration you use
```

Use `struct.agent()` and `struct.tool()` to define agent and tool boundaries
when using an LLM client directly.

```python
import os
from struct_sdk import struct

struct.init(
    ingest_key=os.environ["STRUCT_INGEST_KEY"],  # or pass the string directly
    service_name="my-agent",
    environment="production",
)

import anthropic
client = anthropic.AsyncAnthropic()

# Decorate each tool — auto-captures arguments + result + tool_call_id.
@struct.tool()
async def search(query: str):
    ...

async with struct.agent(name="checkout"):
    msg = await client.messages.create(
        model="claude-3-5-sonnet-20241022",
        max_tokens=1024,
        messages=[{"role": "user", "content": "plan my checkout flow"}],
    )
    result = await search(query="...")
```

For JavaScript and TypeScript services, see
[`@struct-ai/sdk`](https://www.npmjs.com/package/@struct-ai/sdk).

## What gets traced

| Library | Span type | Notes |
|---|---|---|
| `anthropic` | `chat {model}` | Cache-token accounting; streaming chats with tool-use reconstruction. Bedrock and Vertex variants supported if installed. |
| `openai` (Responses and Chat Completions) | `chat {model}` | `responses.create` and `chat.completions.create` on sync and async clients, streaming or not, including the `.stream()` helpers (Azure and OpenAI-compatible clients such as vLLM, Groq, DeepSeek and xAI included). Raw `create(stream=True)` spans end exactly once on exhaustion, `close()`, `with` exit, error, cancellation or garbage collection; every loop over a stream shares one iteration (LiteLLM starts one per chunk), so a `break` ends the span when it releases the stream. Helper streams that exit early end when the helper is released. Chat Completions streamed usage is recorded when you pass `stream_options={"include_usage": True}`; Responses records terminal usage without that option. The SDK never changes your request. Cached-token accounting from the usage details. Message-content capture at parity with the Anthropic integration: in event modes, one `gen_ai.client.inference.operation.details` record per call (one output message per choice; for a stream, written when the stream ends); in span modes, `gen_ai.input.messages` / `gen_ai.output.messages` on the span. Reasoning items are skipped (`encrypted_content` is never emitted). Non-streaming `chat.completions.parse()` and the older `beta.chat.completions.parse()` entry point are traced on sync and async clients, including Azure. `responses.parse()` is not traced. |
| `pydantic_ai` | `invoke_agent {agent}`, `chat {model}`, `execute_tool {tool}` | pydantic-ai's own instrumentation, turned on with the tracer provider Struct's GenAI spans use. See [pydantic-ai](#pydantic-ai). |
| `agents` (OpenAI Agents SDK) | `invoke_agent {workflow}`, `invoke_agent {agent}`, `chat {model}`, `execute_tool {tool}` | A `TracingProcessor` added next to the host's: every run, agent, model call (Responses, Chat Completions and LiteLLM models, streamed or not), function tool and handoff. See [OpenAI Agents SDK](#openai-agents-sdk). |
| `mcp` (`ClientSession.call_tool`) | `tools/call {tool}` | One CLIENT span per MCP tool call (`gen_ai.operation.name = execute_tool`), with the trace context sent in `params._meta`. See [MCP](#mcp). |
| `google.genai` | `generate_content {model}` | `client.models.generate_content` and `client.aio.models.generate_content` (Gemini API → `gcp.gemini`, Vertex AI → `gcp.vertex_ai`), usage with cached and thinking tokens. Streams pass through untraced. Google ADK's own spans own its model calls. See [Gemini and Google ADK](#gemini-and-google-adk). |
| `litellm` | `chat {model}` | Non-streaming `litellm.completion` / `litellm.acompletion`, including each `Router` attempt. Model without LiteLLM's `provider/` prefix; `gen_ai.provider.name` in GenAI naming (`aws.bedrock`, `gcp.vertex_ai`, `azure.ai.openai`, …). Usage with cache reads, cache writes and reasoning tokens. Streams get no LiteLLM span (on LiteLLM's OpenAI provider the `openai` patch traces them). See [LiteLLM](#litellm). |
| `llama_index` | `invoke_agent`, `chat`, `execute_tool`, `retrieval` | Workflow agent runs (`FunctionAgent`, `ReActAgent`, `AgentWorkflow`), LLM chats (sync, async, streamed), tool calls and retrievers, through LlamaIndex's instrumentation dispatcher. The provider SDK span under a LlamaIndex chat is suppressed. See [LlamaIndex](#llamaindex). |
| `crewai` (1.15.13+) | `invoke_agent`, `chat`, `execute_tool` | Crew kickoffs and agent executions, model calls (native providers or LiteLLM) and tool calls, from CrewAI's event bus. The provider SDK span under a CrewAI model call is suppressed. See [CrewAI](#crewai). |
| `autogen_ext` (AutoGen 0.7+) | `chat {model}` | AutoGen traces its own agents and tools; Struct adds a `chat` span for each non-streaming call through the OpenAI-family clients (`OpenAIChatCompletionClient`, Azure, OpenAI-compatible endpoints). In owned full-app mode, Struct also stamps the `struct.agent()` session on AutoGen's spans. AutoGen's Anthropic client is covered by the `anthropic` integration. See [AutoGen](#autogen). |
| `autogen` (AG2 0.x) | `chat {model}`, `execute_tool {name}` | Every `OpenAIWrapper.create` model call and `ConversableAgent` tool execution. AG2's own instrumentation, when you turn it on, owns those calls instead. See [AG2](#ag2). |
| `claude_agent_sdk` | Claude Code's own `claude_code.*` spans | Telemetry comes from Claude Code itself in the subprocess; ingest credentials are propagated to it via `ClaudeAgentOptions`. Subagents inherit the configuration. Struct stores these spans, logs and metrics as Claude Code emits them: they keep their `claude_code.*` names and carry no `gen_ai.*` attributes. |
| `langchain_core` `BaseChatModel` | `chat {model}` | When the underlying provider SDK is also instrumented (e.g. `ChatAnthropic` + `anthropic`), the provider's span is suppressed, so there is a single span. See [LangChain `BaseChatModel`](#langchain-basechatmodel-no-agentgraph) for the exceptions. |
| `langchain_core` `BaseTool` | `execute_tool {name}` | `tool_call_id` extracted from the LangChain ToolCall when present. |
| `langchain_core` `BaseRetriever` | `retrieval {name}` | |
| `langgraph` `Pregel` | `invoke_agent {name}` | Covers `create_react_agent`, `langchain.agents.create_agent`, and custom graphs. Reads conversation id from any of: `configurable.thread_id` (LangGraph canonical), or `metadata.{thread_id, session_id, conversation_id}`. For multi-turn HTTP-style threading, wrap your entry point in [`struct.agent(session_id=conv_id)`](#recommended-pattern-wrap-langchain-entry-points-in-structagent). |

## Framework integration

`struct.init()` takes the same parameters regardless of which framework
you're instrumenting. Required: `ingest_key` (get one at
[app.struct.ai/settings?tab=ingest-keys](https://app.struct.ai/settings?tab=ingest-keys)).
Recommended: `service_name`, `environment`.

What you need to do beyond `init()` depends on whether you're using an
**agent framework** (which has built-in concepts of agents and tools) or
an **LLM SDK directly** (which only knows about chat completions). The
SDK auto-instruments both, but only agent frameworks get full agent +
tool spans for free — when you call an LLM SDK directly, you have to
tell the SDK where the agent and tool boundaries are.

Call `init()` once, as early as possible, *before* the instrumented
libraries are imported.

### Agent frameworks — fully auto-instrumented

For these, calling `struct.init()` is the only setup. Agent, tool, chat,
and retrieval spans all emit automatically.

#### Claude Agent SDK

```python
from struct_sdk import struct
struct.init(ingest_key="pk-...", service_name="claude-agent")

from claude_agent_sdk import ClaudeAgentOptions, query
# Telemetry is generated by Claude Code itself in the subprocess and
# exported directly via OTLP under Claude Code's own `claude_code.*` names.
# struct.init() configures the ingest credentials on ClaudeAgentOptions;
# subagents inherit them automatically.
```

#### pydantic-ai

```python
from struct_sdk import struct
struct.init(ingest_key="pk-...", service_name="support-agent")

from pydantic_ai import Agent
agent = Agent("openai:gpt-5.5", name="support")
result = await agent.run("Refund order 42", conversation_id="thread-42")
```

pydantic-ai already emits OpenTelemetry GenAI spans; `struct.init()` turns
that on for every agent (`Agent.instrument_all`) with Struct's tracer
provider, unless you already set your own default. You get pydantic-ai's
`invoke_agent`, `chat` and `execute_tool`
spans, with one `chat` span per model call (Struct's OpenAI and Anthropic
patches stay out of the way for pydantic-ai's own provider calls; model
calls your code makes while reading a stream keep their spans). During agent
runs, Struct guards telemetry faults and caps content. Realtime sessions and
direct `InstrumentedModel` exception recording are outside this guarantee.

- **Content:** in event modes, each chat call's messages go to one
  `operation.details` event. Span modes keep chat content on spans. Tool
  arguments and results remain on `execute_tool` spans in every mode but `none`.
  Through Struct's settings, `none` keeps messages, tool definitions and run
  history off spans, including pydantic-ai's message structure. Host-configured
  pydantic-ai instrumentation keeps its own capture behavior.
- **Sessions:** through Struct's settings, a `struct.agent(session_id=...)`
  around the run wins; otherwise pydantic-ai's `conversation_id` is used.
  Instrumentation configured on your own provider keeps its conversation IDs.
- **Turn it off** with
  `struct.init(..., instrumentation_options={"pydantic_ai": {"enabled": False}})`,
  or for one agent with `agent.instrument = False`. An
  `Agent.instrument_all(False)` before `struct.init()` is pydantic-ai's
  initial value, so it does not keep pydantic-ai off.

#### OpenAI Agents SDK

```python
from struct_sdk import struct
struct.init(ingest_key="pk-...", service_name="support-agents")

from agents import Agent, Runner, RunConfig
result = await Runner.run(triage_agent, "Refund order 42",
                          run_config=RunConfig(group_id=conversation_id))
```

`struct.init()` adds a tracing processor to the Agents SDK
(`add_trace_processor`), so OpenAI's own trace upload keeps working. Each
run is one trace:

```
invoke_agent Agent workflow          # the run (RunConfig.workflow_name)
├── invoke_agent Triage              # each agent that ran
│   ├── chat gpt-5.4-mini            # each model call, with usage
│   ├── execute_tool get_weather     # each function tool, with its call id
│   └── execute_tool transfer_to_billing   # a handoff is a tool call
└── invoke_agent Billing
    └── chat gpt-5.4-mini
```

- **Sessions.** `RunConfig(group_id=...)` becomes `gen_ai.conversation.id`.
  Wrapping the run in `struct.agent(session_id=...)` makes that span the
  run's root instead (no separate `invoke_agent Agent workflow`) and its
  session wins.
- **One span per model call.** The processor owns `chat` spans, including
  streamed runs; the OpenAI patch makes no span of its own while it does,
  only recording the requested model, which the Agents SDK's Responses
  spans do not carry. Non-streamed Chat Completions and LiteLLM model spans
  have no response id or model (the Agents SDK records only the message).
- **Nesting.** While a tool or model call runs, its span is the current
  OpenTelemetry span, so your own spans inside a tool (and HTTP client
  spans in full-app mode) nest under it.
- **Content** needs both switches on: the Agents SDK's
  `trace_include_sensitive_data` (on by default) and a Struct
  `content_capture` mode other than `none`. Usage is always recorded.
- **Turning Agents tracing off** (`OPENAI_AGENTS_DISABLE_TRACING=1`,
  `RunConfig(tracing_disabled=True)`) also removes Struct's agent and tool
  spans; only the OpenAI patch's `chat` spans for non-streamed calls
  remain. To stop only the upload to OpenAI, replace the processor list
  and keep Struct's:

  ```python
  from agents import set_trace_processors
  from struct_sdk.openai_agents import get_tracing_processor
  set_trace_processors([get_tracing_processor()])  # after struct.init()
  ```

#### Gemini and Google ADK

```python
from struct_sdk import struct
struct.init(ingest_key="pk-...", service_name="planner")

from google import genai
client = genai.Client()  # or genai.Client(vertexai=True, project=..., location=...)
response = client.models.generate_content(model="gemini-3.1-flash-lite", contents="Plan my day")
```

Each `generate_content` call (sync or `client.aio`) is a
`generate_content {model}` span. Wrap your loop in `struct.agent()` and
your tools in `struct.tool()` as for the other LLM SDKs.

Google ADK traces itself (agents, tools and model calls) through the
global OpenTelemetry provider, which Struct owns or attaches to in the
default full-app mode, so ADK runs need no extra setup; Struct adds no
second span for a model call ADK already traces. With
`auto_instrument=False` and no host OpenTelemetry, Struct sees ADK's
model calls but not its agent and tool spans. ADK puts message content in its spans by default; set
ADK's own `ADK_CAPTURE_MESSAGE_CONTENT_IN_SPANS=false` to stop that.

If you install `opentelemetry-instrumentation-google-genai` yourself,
Struct leaves google-genai to it. Default full-app mode also leaves Datadog-owned
google-genai bindings alone; explicit AI-only mode retains Struct’s isolated
instrumentation.

#### LlamaIndex

```python
from struct_sdk import struct
struct.init(ingest_key="pk-...", service_name="my-agent")

from llama_index.core.agent.workflow import FunctionAgent
from llama_index.llms.openai import OpenAI

llm = OpenAI(
    model="gpt-4.1-mini",
    # Streamed calls report token usage only when asked to.
    additional_kwargs={"stream_options": {"include_usage": True}},
)
agent = FunctionAgent(name="weather", tools=[...], llm=llm)
result = await agent.run(user_msg="Weather in Paris?")
```

Each run is an `invoke_agent` span with its model calls (`chat`), tool
calls (`execute_tool`) and retrievals (`retrieval`) under it, even though
LlamaIndex runs workflow steps on separate tasks. Wrap the run in
`struct.agent(session_id=...)` to group runs into a conversation.
Completions, embeddings and query engines are not spans of their own;
their LLM and retriever calls are.

#### CrewAI

```python
from struct_sdk import struct
struct.init(ingest_key="pk-...", service_name="my-crew")

from crewai import Agent, Crew, Task
crew = Crew(name="weather-crew", agents=[...], tasks=[...])
with struct.agent(name="support", session_id=conversation_id):
    crew.kickoff()
```

The crew and each agent execution are `invoke_agent` spans, with the
agent's model calls (`chat`) and tool calls (`execute_tool`) under it,
across the threads CrewAI runs agents and async tasks on. Agent spans are
named by the role as configured; the resolved goal (with kickoff inputs)
is recorded only when content is captured. A cancelled `akickoff()` (or an
interrupted `kickoff()`) ends the run's spans as errors. Requires
CrewAI 1.15.13 or later (older releases are left alone); there is no
`struct-sdk[crewai]` extra. Install CrewAI separately as you already do;
the SDK activates the integration when it is present.

#### AutoGen

```python
from struct_sdk import struct
struct.init(ingest_key="pk-...", service_name="my-agent")  # full-app mode, the default

from autogen_agentchat.agents import AssistantAgent
from autogen_ext.models.openai import OpenAIChatCompletionClient

agent = AssistantAgent(name="weather", model_client=OpenAIChatCompletionClient(model="gpt-4.1-mini"), tools=[...])
async with struct.agent(name="support", session_id=conversation_id):
    await agent.run(task="Weather in Paris?")
```

AutoGen (0.7+) traces its agents and tools through the global
OpenTelemetry provider, which Struct owns or attaches to in the default
full-app mode; with `auto_instrument=False` only Struct's `chat` spans
arrive. In full-app mode the `struct.agent()` session reaches AutoGen's own
spans on the shared provider. Streamed model calls
(`model_client_stream=True`) get no AutoGen span; the `openai` integration
traces them. This is Microsoft AutoGen (`autogen-agentchat`), not AG2.

#### AG2

```python
from struct_sdk import struct
struct.init(ingest_key="pk-...", service_name="my-agents")

from autogen import ConversableAgent
with struct.agent(name="support", session_id=conversation_id):
    user.initiate_chat(assistant, message="Weather in Paris?")
```

AG2 0.x (`pip install "ag2[openai]<1"`, imported as `autogen`) gets a
`chat` span per model call and an `execute_tool` span per tool call;
wrap the conversation in `struct.agent()` for an agent span and a
session. The `chat` span describes the request AG2 actually sent (the
client that answered, its merged config, instantiated templates), for
streamed calls and the V2 clients too; Anthropic and OpenAI (Responses
and Chat Completions) calls that are not streamed keep the provider's
cache counts. Async chats (`a_initiate_chat`)
run model calls on an executor thread. OTel thread instrumentation carries
trace parentage; the wrapper can recover the session from a carried current
Struct span. Owned full-app mode enables that instrumentor when installed;
a host can also supply it. Without thread-context propagation, model spans
start new traces without the session. AG2's own
OpenTelemetry (`autogen.opentelemetry` in 0.x, `TelemetryMiddleware` in
1.x) also works: pass it `trace.get_tracer_provider()` (Struct's in owned
mode, yours when Struct attaches to it) and Struct stamps the session on
its spans and adds no duplicates under them.

#### LangChain / LangGraph (with an agent or graph)

```python
from struct_sdk import struct
struct.init(ingest_key="pk-...", service_name="my-graph")

from langgraph.prebuilt import create_react_agent
# Pregel / CompiledStateGraph / AgentExecutor invocations get invoke_agent
# spans. BaseChatModel calls get chat spans. BaseTool.invoke gets
# execute_tool spans. BaseRetriever.invoke gets retrieval spans.
```

- Sub-graphs and `create_agent` sub-agents nest under their parent graph;
  `configurable.thread_id` is the session, so a run resumed after an
  `interrupt()` stays in the same session.
- `interrupt()` and `Command(graph=Command.PARENT)` are control flow: the
  tool or graph span is not marked as an error.
- While a tool runs, its `execute_tool` span is the current span: your own
  spans inside the tool, and full-app database/HTTP spans, nest under it.
  Cancellation restores the caller’s context even when LangChain skips its
  end/error callbacks. Plain function nodes get no Struct span; their work
  inherits existing host or `struct.agent()` context. Automatic graph spans
  end on interrupt; resume starts a separate trace only without an enclosing span.

##### Recommended pattern: wrap LangChain entry points in `struct.agent`

For multi-turn HTTP-style usage (every request continues the same
conversation), wrap your request handler in
`struct.agent(session_id=conversation_id)`. The wrapper handles two things for each request.

1. **Group turns in a conversation.** Nested LangChain calls inherit the
   conversation ID, so you can set it once at the request boundary.
2. **Trace a request.** `struct.agent` creates an OpenTelemetry span for
   the request. Nested calls share its trace. Without an enclosing span,
   separate invocations can start separate traces.

Reuse the same conversation ID across turns.

```python
async with struct.agent(session_id=conversation_id):
    await orchestrator.ainvoke(inputs, config=config)
```

Also works as a sync context manager (`with struct.agent(...)`) for
non-async handlers.

### LLM SDKs used directly — manual agent + tool scopes required

When you call an LLM SDK directly (no agent framework wrapping it), only
`chat` spans emit automatically. You need to wrap your agent loop in
`struct.agent()` and each tool execution in `struct.tool()` so the SDK
knows where to put the agent and tool boundaries — otherwise you'll see
free-floating chat spans with no agent or tool context around them.

#### Anthropic SDK (raw)

```python
from struct_sdk import struct
struct.init(ingest_key="pk-...", service_name="checkout-agent")

import anthropic
client = anthropic.AsyncAnthropic()

# Recommended: define each tool as a function and DECORATE it. The decorator
# auto-captures the tool's arguments + result on the execute_tool span and
# auto-fills tool_call_id from the preceding Anthropic response — no manual
# bookkeeping.
@struct.tool()
async def search(query: str):
    ...

# Required: wrap the agent loop yourself.
async with struct.agent(name="checkout"):
    msg = await client.messages.create(
        model="claude-3-5-sonnet-20241022",
        max_tokens=1024,
        messages=[...],
    )
    # Dispatching a decorated tool inside the agent emits a fully-populated
    # execute_tool span (name, id, arguments, result):
    result = await search(query="...")
```

For **dynamic dispatch** (the LLM picks a tool from a registry at runtime),
apply the decorator at runtime — still automatic, just bind the name when you
wrap the callable:

```python
registry = {t.name: struct.tool(name=t.name)(t.execute) for t in tools}
result = await registry[block.name](**block.input)   # arguments + result captured
```

> `struct.tool()` can also be used as a context manager
> (`async with struct.tool(name=...): ...`) to instrument an arbitrary block of
> code as a tool span. That form is a **manual escape hatch** — it does NOT
> auto-capture arguments/result (a `with` block can't see the body's return
> value), so prefer the decorator for actual tool calls. See
> [Parallel tool calls](#parallel-tool-calls--pass-tool_call_id-explicitly) for
> the one runtime value (`tool_call_id`) you must supply under concurrency.

`anthropic.Anthropic`, `anthropic.AsyncAnthropic`, and the bedrock/vertex
clients are all auto-instrumented for chat spans.

From version 1.14.0 the `anthropic` package also makes its own OpenTelemetry span for each API
call. In [full-app mode](#full-app-mode) Struct receives it next to the `chat` span from Struct
or a framework, and normally counts the call once: only one of the two has the operation, provider,
model and token fields. That is the `chat` span. If it ends before the token counts are known, for
example when your app reads a streamed raw response later, it is the package's span, or both if the
`chat` span has some of the tokens. So find model calls by `gen_ai.operation.name = 'chat'`, not by
span name. Your other OpenTelemetry exporters receive both spans as they were made. A call Struct
doesn't trace, such as `messages.parse()`, arrives as the package's `anthropic.messages.create` span
with all of its fields. See [the calls that still count twice or not at all](https://docs.struct.ai/observability/instrumentation/python#anthropic-calls-that-count-twice).

#### MCP

```python
from struct_sdk import struct
struct.init(ingest_key="pk-...", service_name="support-agent")

from mcp import ClientSession
async with struct.agent(name="support", session_id=conversation_id):
    result = await session.call_tool("get_weather", {"city": "Paris"})
```

Every `ClientSession.call_tool` (mcp 1.x and 2.x, including the OpenAI
Agents SDK's MCP servers) becomes a `tools/call get_weather` CLIENT span
with `mcp.method.name`, `gen_ai.operation.name = execute_tool` and the
request's `jsonrpc.request.id`. Its trace context is added
to the request's `params._meta` (`traceparent`, `tracestate`, `baggage`),
so an instrumented MCP server continues the same trace. On mcp 1.x, trace
keys you pass in `meta` win; mcp 2.x writes the trace keys again itself on
every transport but its in-process `Client`, from its own `MCP send`
span when your global tracer provider records (that span is a child of
Struct's, so the server stays in the trace). mcp before 1.19 has no `meta`
parameter: those calls get the span without propagation.

On mcp 2.x your own code, such as client middleware, can send several
requests during one call. The id is then that of the last attempt at the
call. The first `tools/call` is an attempt. A later one is too if it asks
for the same tool in the same session, with the arguments of your call or of
the attempt before it. Other requests leave the id alone. So if your code
sends a call twice and returns the first answer, the span has the second
request's id.

The first MCP call inside a `struct.tool()` scope is recorded on that tool
span, including its outcome; later calls get child spans. An `isError`
result is `error.type = tool_error`; a JSON-RPC error records its code in
`error.type` and `rpc.response.status_code`.

#### Parallel tool calls — pass `tool_call_id` explicitly

When you execute an assistant turn's tool calls **sequentially** — one
`await` at a time, in the order the `tool_use` blocks appear — `struct.tool()`
auto-fills `gen_ai.tool.call.id` by matching each span to the next pending
`tool_use` of the same tool name. Nothing extra to do.

When you execute them **concurrently** (e.g. `asyncio.gather`), that
name-and-order matching is ambiguous: two `struct.tool(name="search")` spans
can start in any order, so the auto-fill may attach the wrong id (and thus the
wrong arguments/result) to a call. In that case **pass `tool_call_id`
explicitly** from the originating `tool_use` block — an explicit id always
overrides the auto-linkage:

```python
async def run_one(block):
    # The id from THIS block overrides the name/order auto-fill.
    async with struct.tool(name=block.name, tool_call_id=block.id):
        return await dispatch(block.name, **block.input)

# Concurrent execution — each tool span still carries the correct id.
results = await asyncio.gather(*[run_one(b) for b in tool_use_blocks])
```

Rule of thumb: **serial tool execution → automatic; concurrent tool execution
→ provide `tool_call_id=` yourself.** (Auto-instrumented frameworks such as
LangChain read the id from the framework's `ToolCall`, so this only applies
when you drive the tool loop directly against an LLM SDK.)

#### LangChain `BaseChatModel` (no agent/graph)

If you call `ChatAnthropic.invoke(...)` (or any other `BaseChatModel`)
without wrapping it in an `AgentExecutor` or LangGraph, only the chat
span emits automatically. Same rule as raw Anthropic — wrap your agent
loop in `struct.agent()` and tool execution in `struct.tool()`.

```python
from struct_sdk import struct
struct.init(ingest_key="pk-...", service_name="my-agent")

from langchain_anthropic import ChatAnthropic
llm = ChatAnthropic(model="claude-3-5-sonnet-20241022")

async with struct.agent(name="my-agent"):
    response = await llm.ainvoke([("user", "...")])
    async with struct.tool(name="search"):
        ...
```

When you do use `ChatAnthropic` *and* have the `anthropic` SDK installed,
the chat span comes from the LangChain layer (single span); the Anthropic
instrumentation skips its own to avoid duplicates. A model call that your own
code makes has its own span, also between the pieces of a streamed LangChain
answer and in a LangChain callback.

Struct can miss a call you make on a new task or thread that inherits the context of an
unfinished LangChain call. `asyncio.gather`, `asyncio.to_thread` and, before Python 3.12,
`asyncio.wait_for` pass it on. So does the threading instrumentation of `struct-sdk[auto]`,
to any new thread. This happens between the pieces of a streamed answer, in callbacks that
set `run_inline` and, on threads, in callbacks of a sync method such as `invoke`. Calls from
other callbacks, and on threads without that context, have a span. A LangChain call stays
unfinished until your app lets go of the error if a callback refuses it or, before
`langchain-core` 1.9.2, if it is cancelled. LangSmith's tracer keeps a refused call open.

Two kinds of custom LangChain model can have more than one span for a call, and
their tokens can count twice:

- A model that sends its requests from a background task it keeps between calls.
- A model that makes several requests for one streamed answer, if your app reads
  the pieces on different threads, or starts the stream inside one of its own
  spans and finishes it after that span has ended.
  On Python 3.11, also if your app opens over 100 streams on one task and reads the newest first.

#### LiteLLM

```python
from struct_sdk import struct
struct.init(ingest_key="pk-...", service_name="my-agent")

import litellm  # after init(), which wraps it on import

async with struct.agent(name="my-agent"):
    response = await litellm.acompletion(model="anthropic/claude-sonnet-5", messages=[...])
    async with struct.tool(name="search"):
        ...
```

Each call is one `chat {model}` span, whichever provider LiteLLM routes
to. A framework that owns the call (LangChain, pydantic-ai, the OpenAI
Agents SDK) keeps its own span and LiteLLM adds none. LiteLLM's own
`litellm.callbacks = ["otel"]` would add a second, LiteLLM-shaped span;
leave it off when Struct is on. `struct.init()` does not import LiteLLM
(its import fetches the model cost map over the network): it wraps
`litellm.completion` and `litellm.acompletion` when your code imports
`litellm`. A `completion` imported before `init()` bypasses that wrapper: the
OpenAI integration can still record the calls LiteLLM sends through the
`openai` package, but calls to other providers are not traced.
`pip install "struct-sdk[litellm]"` installs LiteLLM with its
`mcp` extra, which recent LiteLLM releases need for calls that pass `tools`.

## Content capture

The SDK supports four capture modes controlling how prompt/response
content is emitted.

```python
from struct_sdk import struct, ContentCaptureMode

struct.init(
    ingest_key=...,
    content_capture=ContentCaptureMode.EVENT_ONLY,  # opt in; the default is NONE
    # or ContentCaptureMode.SPAN_ONLY, SPAN_AND_EVENT
)
```

- **`EVENT_ONLY`**: each model call's content lands on one OTel log record,
  `gen_ai.client.inference.operation.details` (input and output messages,
  system instructions, tool definitions, as structured values). Spans carry
  metadata only.
- **`SPAN_ONLY`**: content on span attributes (`gen_ai.input.messages`,
  `gen_ai.output.messages`).
- **`SPAN_AND_EVENT`**: both.
- **`NONE`** (default since 0.3.0): no content captured, including the
  user prompt on the agent span and tool arguments and results. Token
  counts, tool call IDs, finish reasons, and other metadata still flow.

`capture_content=False` is a shorthand for `ContentCaptureMode.NONE`, and
`capture_content=True` for `EVENT_ONLY`. Enabling content capture emits a
one-time `UserWarning` (contained so `init()` never raises).

## Manual scopes

`struct.agent()` and `struct.tool()` create `invoke_agent` and
`execute_tool` spans. Use them when you call an LLM SDK directly; you
don't need them when an agent framework (LangGraph, AgentExecutor,
Claude Agent SDK) is already creating those spans for you.

```python
async with struct.agent(
    name="onboarding",
    session_id=conversation_id,
    metadata={"tenant": "acme"},
):
    async with struct.tool(name="fetch-profile"):
        return await fetch_profile()
```

Decorator form:

```python
@struct.agent(name="checkout")
async def run_checkout(order_id: str):
    @struct.tool(name="charge-card")
    async def charge():
        return await stripe.charge(order_id)

    return await charge()
```

Sub-agents (e.g. a `create_agent` graph invoked from inside another
agent's tool body) record their parent via the
`struct.agent.parent_session_id` attribute on the inner `invoke_agent`
span. This powers the UI's "Spawned by" backlink, which works for any
nested invocation.

The parent's "Subagents" forward list — the inverse direction —
additionally requires that the nested invoke shares the outer agent's
trace. This works automatically when the outer tool is built with the
`@tool` decorator (or any callback-aware wrapping) since the nested
invoke inherits the parent's run state. Bare `Tool(...)` constructors
that bypass the callback chain can break the forward link; the
backlink still renders.

## Semantic conventions

Emits attributes per the OTel GenAI semantic conventions:

- `gen_ai.operation.name` — `chat`, `execute_tool`, `invoke_agent`, `retrieval`
- `gen_ai.provider.name` — the GenAI provider on inference spans (`anthropic`, `openai`, …); platform-routed calls report the platform value (`aws.bedrock`, `gcp.vertex_ai`, `azure.ai.openai`) when detectable from the client. `invoke_agent` spans inherit the provider from their first child inference call (omitted when no model is reached); `execute_tool`/`retrieval` spans carry no provider.
- `gen_ai.request.{model, max_tokens, temperature, top_p, top_k, stop_sequences}`
- `gen_ai.response.{model, id, finish_reasons}`
- `gen_ai.usage.{input_tokens, output_tokens, cache_read.input_tokens, cache_creation.input_tokens, reasoning.output_tokens}`
- `gen_ai.conversation.id`
- `gen_ai.tool.{name, call.id, call.arguments, call.result}`
- `error.type` + `StatusCode.ERROR` on failures

### `error.type` values emitted

The OTel conventions ask instrumentations to document the error values
they report ("Instrumentations SHOULD document the list of errors they
report"). This SDK emits exactly five kinds of value, all alongside
span `StatusCode.ERROR`:

| Value | When | Meaning |
| --- | --- | --- |
| exception class name (e.g. `RuntimeError`, `httpx.ConnectError`) | the instrumented call raised | We failed to execute the request. Also records an OTel exception event. |
| `tool_error` | an `execute_tool` span whose result signalled failure **in band** — Anthropic `tool_result` blocks with `is_error: true`, MCP `CallToolResult.isError` (also on MCP `tools/call` spans), or a LangChain `ToolMessage` with `status="error"` | The tool ran and reported a failure back to the model (bad arguments, a domain "no"), so the model can self-correct. No exception object exists, so no class name is available. |
| the `anthropic` package's error name (e.g. `api_error`) | a `chat` span that was still open when a streamed call failed and only the package saw it (`anthropic` 1.14.0 or later), for example because the server cut the stream short | Your app may have seen no exception, so there may be no class name. |
| JSON-RPC error code (e.g. `-32602`) | an MCP `tools/call` span whose request got a JSON-RPC error response | Also in `rpc.response.status_code`; the status carries the error's message (MCP semantic conventions). |
| `_OTHER` | an OpenAI Agents SDK span the Agents SDK marked as failed (a model call, tool, agent or the whole run), or one still open when its trace ended | The Agents SDK reports the failure as a message, not an exception, so no class name is available. `_OTHER` is the semantic conventions' fallback value. The message goes in the span status. |

`tool_error` groups tool failures under one stable value. For example,
an MCP tool can return `isError: true` without raising an exception.

The distinction is what lets a monitor page on genuine execution
failures while excluding failures the model already saw and can recover
from.

Note: `gen_ai.usage.input_tokens` for Anthropic is the true total — the
SDK adds back `cache_read_input_tokens` and
`cache_creation_input_tokens`, which Anthropic's raw response excludes
from `input_tokens`.

When a model declines and a fallback model answers, the counts add up every
attempt, under the name of the model that answered. A cost worked out from
them is an estimate: Anthropic doesn't bill every declined attempt, and the
models can have different prices. This works with `create()`,
`create(stream=True)` and `client.beta.messages.stream()`. With
`client.messages.stream()`, Anthropic's helper drops the list of attempts, so
you get only the answering model's tokens, under the name of the model that
declined.

Thinking tokens are part of the output tokens. With either `stream()` they
need `anthropic` 0.122.0 or later.

## Configuration

```python
struct.init(
    ingest_key="pk-...",                # required
    service_name="my-agent",            # default: OTEL_SERVICE_NAME, else "default-agent"
    service_version="1.2.3",            # default: from OTEL_RESOURCE_ATTRIBUTES, else "0.0.0"
    environment="production",           # default: from OTEL_RESOURCE_ATTRIBUTES, else "development"
    endpoint="https://ingest.struct.ai", # default; override for self-hosted
    shutdown_timeout_seconds=5.0,        # default: 5.0
    content_capture=ContentCaptureMode.EVENT_ONLY,  # default: NONE
    auto_instrument=True,                # default; False = AI libraries only
    instrumentation_options=None,        # per-library settings (incl. {"genai": {"enabled": False}})
    redact_attributes=["*.password"],    # default: STRUCT_REDACT_ATTRIBUTES
    observations=None,                   # default: enabled unless STRUCT_OBSERVATIONS=off|false|0
    observations_poll_interval_seconds=None,  # default: STRUCT_OBSERVATIONS_POLL_INTERVAL_SECONDS, else 2.0
)
```

With `auto_instrument=False` the SDK uses an isolated `TracerProvider` and
`LoggerProvider` and instruments only the AI libraries; your existing OTel
setup is unaffected. The default is [full-app mode](#full-app-mode).

Service identity follows the standard OpenTelemetry variables when you don't
pass it: `OTEL_SERVICE_NAME`, and `service.version` and
`deployment.environment.name` in `OTEL_RESOURCE_ATTRIBUTES`. Arguments to `init()`
win. The resource carries the environment as `deployment.environment.name` and
as the deprecated `deployment.environment`. Either key in
`OTEL_RESOURCE_ATTRIBUTES` fills the other when it is missing or empty; different
values are kept, and Struct reads the standard key. The resource also carries host,
runtime and (with the `[auto]` extra)
container metadata, plus the commit when `STRUCT_GIT_COMMIT_SHA` and
`STRUCT_GIT_REPOSITORY_URL` are set. On Azure Container Apps it also carries
`cloud.platform`, `container_app`, `container_app_revision` and `replica`, read
from the variables the platform sets; when Struct attaches to your
OpenTelemetry setup, Struct's copy of your spans and logs, and the metrics
Struct's own readers export, get them too, while your own resource stays as
it is. It includes a
`service.instance.id` so replicas stay distinguishable; an ID from
`OTEL_RESOURCE_ATTRIBUTES` is preserved.

In pre-fork servers (for example `gunicorn --preload`), save options with
`struct.init(..., defer_start=True)` in the master before it imports decorated
code, and call `struct.start()` in each worker (`post_fork`), after its host OTel
setup. Deferred configuration creates no telemetry resources; repeated `init()`
does not activate it. Call `struct.shutdown()` from the worker's exit hook. On SIGTERM
or a reload, Uvicorn workers end before Gunicorn runs that hook, so an app they serve
also calls it at the end of its lifespan.
Agent/tool decorators applied after the deferred `init()` activate when the worker
starts; decorators applied before any `init()` stay no-ops. An app created in the
master before `start()` needs its framework instrumentor applied in the worker (for
example `FlaskInstrumentor.instrument_app(app)`). Calling `struct.init()` in each
worker instead also works when the worker imports the decorated code and creates the
app after it.

Forking an already-active telemetry pipeline is not a supported recovery mode:
child `init()`/`start()` leaves Observations inactive and does not repair inherited
host provider locks. Active inherited frames can retain objects until exit. The
first ordinary export from an inherited provider keeps its existing INFO diagnostic.
In such a child, the exit hook and `struct.shutdown()` flush none of its spans, logs
or metrics, so it loses what it still holds when it exits. A process that started
Struct (`init()` without `defer_start=True`, or `start()`) must not fork workers that
are expected to send, and zero-code launches of a forking server start Struct in the
process that forks. A deferred `init()` before the fork is safe. Gunicorn, Celery
(`worker_process_init` / `worker_process_shutdown`) and RQ (a `Worker` subclass that
starts and shuts down Struct around `perform_job`) setups are in the
[Python instrumentation guide](../../docs/observability/instrumentation/python.mdx#servers-that-fork-workers).

### Redaction

`redact_attributes` takes glob patterns, matched case-insensitively. Span,
span-event and log attributes whose keys match leave the process as
`[REDACTED]`, for example `["http.request.header.authorization", "*.password"]`.
`STRUCT_REDACT_ATTRIBUTES` (comma-separated) sets them without code. Only what
Struct sends is changed; your own exporters still see the real values.
Observation events, spans, and metric labels are also masked (matched metric
labels are dropped from series keys and emitted as redacted, and matching
static metric attributes are refused). Ordinary OpenTelemetry metrics, log
bodies, and span names are not redacted.

## Full-app mode

Full-app mode is the default since 0.3.0: `struct.init()` adds APM-style
telemetry for the whole service, like an OpenTelemetry distro: HTTP servers and
clients, databases, caches, queues, app logs and process metrics, built on the
OpenTelemetry contrib instrumentors. Every supported library you have installed
is instrumented, Django once its settings exist (see below); turn individual ones
off below. To keep the 0.2 behavior
(AI libraries only, isolated providers), pass `auto_instrument=False`.

```bash
pip install "struct-sdk[auto]"           # needs opentelemetry-sdk 1.30+; add [azure] for Azure SDK tracing,
                                         # [structlog] for structlog (opentelemetry-sdk 1.44+),
                                         # [exceptions] for uncaught exceptions (1.43+)
```

```python
import fastapi
from struct_sdk import struct

struct.init(ingest_key="pk-...", service_name="checkout-api")

app = fastapi.FastAPI()  # resolve the class after init()
```

Framework instrumentors replace the framework's class when `init()` runs, so
they miss a class your app imported earlier: with `from flask import Flask`
above `struct.init()`, the app sends no server spans. Import framework classes
after `init()`, or reference them through the module as above. For an app
created before `init()`, call the contrib instrumentor directly (for example
`FastAPIInstrumentor.instrument_app(app)`). In pre-fork servers, run
`init()` in each worker, as described above.

After 0.5.35, the FastAPI instrumentor records one span per request. Up to 0.5.35,
it also records a small span for every HTTP message the app receives or sends for
that request, such as `GET /items/{item_id} http send`: two for an ordinary GET,
three for a POST with a body. The request's span, logs and metrics are the same
without them, and WebSocket messages keep their spans. To keep the small HTTP
spans, for example because a dashboard uses them or to see when each part of a
streamed response was sent, set `exclude_spans` to an empty list:

```python
struct.init(
    ingest_key="pk-...",
    instrumentation_options={"fastapi": {"exclude_spans": []}},
)
```

For a zero-code start, set `OTEL_PYTHON_ASGI_EXCLUDE_SPANS=none`. An
`exclude_spans` list you pass takes precedence over that OpenTelemetry variable,
and either one replaces Struct's default: `["receive", "send"]`, or `receive,send`
in the variable, leaves out WebSocket message spans as well.

Struct's default keeps the spans your `client_request_hook` or `client_response_hook`
works on. Explicit exclusions take precedence: excluding `receive` stops the request
hook, and excluding `send` stops the response hook. This also applies if you set
`OTEL_PYTHON_ASGI_EXCLUDE_SPANS` on versions of OpenTelemetry's FastAPI instrumentor
before 0.67b0, which previously ignored the variable.

An app you instrument with `FastAPIInstrumentor.instrument_app(app)` follows
OpenTelemetry's own `exclude_spans` and environment settings, not Struct's default.

FastAPI 0.142.0 and later traces itself when the contrib instrumentor isn't on
the app, for example because the class was imported or the app created before
`init()`, or because you turned `fastapi` off. Struct then receives FastAPI's own
spans and metrics. A request has one span for itself and one each for resolving
dependencies, running the endpoint and serializing the response. Names follow
newer OpenTelemetry conventions, such as `http.request.method` instead of
`http.method`, and `http.server.request.duration` in seconds instead of
`http.server.duration` in milliseconds.

`instrumentation_options["fastapi"]`, including `excluded_urls`, has no effect on
FastAPI's own telemetry. Configure it on the app instead:
`FastAPI(telemetry={"operation_spans": False})` keeps only the request span, and
`FastAPI(telemetry={"tracing": False, "metrics": False, "logs": False})` turns
it off.

Django's instrumentor reads the app's settings when `init()` turns it on. Set
`DJANGO_SETTINGS_MODULE` in the process environment before the app starts, for
example `DJANGO_SETTINGS_MODULE=mysite.settings python manage.py runserver`, or
call `django.conf.settings.configure()` before `init()`. Django's generated
`manage.py`, `wsgi.py` and `asgi.py` set the variable only once they run, which is
too late for a zero-code start. If you call `init()` in one of those files, put it
below the line that sets the variable.

Up to 0.5.34, starting Struct before Django has settings breaks the app: Django
runs on its default settings, so every request returns a 500 error and
`manage.py runserver` exits. From 0.5.35, Struct leaves Django untraced instead,
so the app keeps its own settings, and logs one warning on the `struct_sdk.auto`
logger. You see it only if the app sets up logging before Struct starts, so never
with a zero-code start. If Django requests are missing in Struct, check the
variable first. Setting it after `init()` does not turn Django tracing on; restart
the process with it set. `manage.py runserver` with auto-reload is traced without
it, because the process that answers requests gets it from the one that started it.

| Signal | Coverage |
|---|---|
| Traces | Django, FastAPI, Flask, Starlette, Tornado, Falcon, Pyramid, aiohttp (client and server), requests, httpx, urllib, urllib3, gRPC, psycopg2, psycopg, aiopg, asyncpg, PyMySQL, MySQL Connector, mysqlclient, pymssql, sqlite3, PyMongo, Cassandra, Redis, pymemcache, Tortoise ORM, Celery, botocore, aiobotocore, Kafka (confluent-kafka, aiokafka, kafka-python), RabbitMQ (pika, aio-pika), Jinja2, Azure SDK. Work handed to threads and `ThreadPoolExecutor` stays in the caller's trace. SQLAlchemy is off by default because its query spans duplicate the database driver's; enable it with `{"sqlalchemy": {"enabled": True}}` if you prefer ORM-level spans. |
| Logs | Python `logging` records that reach the root logger, with trace context. The SDK's own and OpenTelemetry's records are excluded. With the `[structlog]` extra, structlog events that structlog writes itself (its default) are exported with their fields as attributes; events structlog hands to `logging` (`structlog.stdlib.LoggerFactory`) are exported once, through the `logging` bridge. Extras and structlog fields OpenTelemetry can't take as-is are exported as strings: dicts and mixed-type lists as JSON, everything else (UUIDs, datetimes, `None`, bytes) as its `str()`. Your other handlers still see the original values. With the `[exceptions]` extra, uncaught exceptions (main thread, other threads, asyncio) are exported as log records. If your app configures no logging, its warnings still print to stderr as they would without Struct. This is separate from `content_capture`, which only governs LLM content; disable `{"logging": {"enabled": False}}` and `{"structlog": {"enabled": False}}` (which also stops copies of your logs when Struct attaches to your OpenTelemetry setup), or redact attributes, if application logs can carry sensitive data. |
| Metrics | Instrumentor metrics (for example `http.server.duration`) and process metrics (`process.cpu.*`, `process.memory.*`, threads, file descriptors, GC). In a container, CPU and memory against the container's limits (`container.cpu.time`, `container.cpu.usage`, `container.memory.usage`, `container.memory.working_set`, `container.memory.available`, `struct.container.cpu.limit`, `struct.container.memory.limit`). For asyncio apps, the largest event-loop delay per minute (`struct.asyncio.eventloop.delay.max`). For SQLAlchemy, each connection pool's used and idle connections, limits and checkout time (`db.client.connection.count`, `.max`, `.idle.max`, `.use_time`), from SQLAlchemy's own pool events. Counters and histograms use delta temporality. Turn Struct's own metrics off with `{"metrics": {"enabled": False}}`. |

AWS calls through boto3/botocore or aiobotocore become one span per API
operation (for example `S3.PutObject`), retries included, and carry the X-Ray
header AWS services propagate. When your OpenTelemetry setup owns traces, Struct
turns on no trace instrumentor, so AWS operation spans reach Struct only if your
setup instruments botocore itself.

Each instrumentor activates only when its library is installed.
`instrumentation_options` disables or configures one by name; other keys are
passed to that instrumentor:

```python
struct.init(
    ingest_key="pk-...",
    instrumentation_options={
        "fastapi": {"excluded_urls": "health,ready"},
        "logging": {"enabled": False},
    },
)
```

As with `opentelemetry-instrument` and the Azure Monitor distro, the standard
`OTEL_PYTHON_DISABLED_INSTRUMENTATIONS` environment variable also turns
libraries off (`OTEL_PYTHON_DISABLED_INSTRUMENTATIONS=requests,urllib3`, or
`*` for all of them). An explicit `instrumentation_options` entry takes
precedence over it.

Full-app mode decides each signal on its own. For a signal the process already
configured (Azure Monitor, your own SDK setup), Struct adds its exporter to your
SDK provider, or one metric reader to your SDK meter provider, and instruments
nothing for that signal: your setup keeps ownership of its instrumentation,
sampling and shutdown. Struct's own
container, event-loop and connection-pool metrics run on a meter provider of
Struct's that is never global, so they add nothing to your own backend.

A signal you left unset is Struct's: with a tracer provider but no logger
provider, for example, Struct installs its logger provider and your app logs
reach Struct. Set up your own OpenTelemetry before `struct.init()` for any signal
you want to keep, because OpenTelemetry refuses a second provider.

Struct's GenAI spans use your SDK tracer provider, so they join your traces, reach your
backend and carry your resource, and your sampler and span processors apply to them: a
background agent run that starts its own trace can be sampled out of Struct too. Captured content is off by default.
In span-content modes it reaches every exporter on your provider; in `event_only`, chat messages
stay in Struct's logs, while agent prompt previews and tool arguments and results can reach your
backend. Filter span content in your pipeline; `redact_attributes` applies only to Struct's copy.

Adding a reader to an existing meter provider needs opentelemetry-sdk 1.43 or
later. On an older SDK, Struct logs one warning and your metrics are not sent
to Struct unless you pass its reader when you build your provider:

```python
import struct_sdk
from azure.monitor.opentelemetry import configure_azure_monitor

configure_azure_monitor(metric_readers=[struct_sdk.metric_reader(ingest_key="pk-...")])
struct_sdk.struct.init(ingest_key="pk-...")  # sees the reader and adds no second one
```

### Datadog ddtrace

Under `ddtrace-run`, Struct leaves the libraries ddtrace patches to it, and
`urllib3` beneath `requests` or `botocore`, to avoid duplicate spans and
conflicting trace headers, and logs one INFO line listing them. AWS clients
are the exception: Struct still records every botocore and aiobotocore
operation, and the AWS instrumentors it turns on propagate nothing (no trace
header, nothing in SNS message attributes or Lambda payloads), so Datadog's
propagation is unchanged. An AWS instrumentor your own setup turns on keeps its
propagator, and because both clients share botocore's request hook, its HTTP
headers reach the other client's requests too. Logs, process metrics, thread
context, and the AI calls and libraries ddtrace doesn't patch still go to Struct.
From 0.5.35, a log record that Struct's root log bridge or
`get_logging_handler()` translates while no OpenTelemetry span is open carries the
IDs of ddtrace's current span (or of the context ddtrace continued),
if ddtrace was tracing when that handler was created, so it links to the Datadog
request. Records that reach Struct through your own OpenTelemetry
`LoggerProvider` keep the IDs they already have. ddtrace records none of Struct's own requests
and adds no trace headers to them; with ddtrace's opt-in `urllib3` integration, that holds
from ddtrace 4.17.0. With `DD_TRACE_OTEL_ENABLED=true`,
ddtrace's OpenTelemetry provider isn't the OpenTelemetry SDK, so Struct attaches no
span exporter to it. AI spans go to Struct on Struct's own provider, and Struct installs
its provider for metrics and logs if you left those unset.

For a zero-code start, put `opentelemetry-instrument` first:
`opentelemetry-instrument ddtrace-run python app.py`. In the other order ddtrace
never starts, and Datadog gets no traces from the app. Up to 0.5.34, don't start
Struct this way: even in the right order, both tracers instrument the same
libraries. Call `init()` in the app instead, and start it with `ddtrace-run`. From
0.5.35, Struct leaves those libraries to ddtrace in this start too.

Struct records no spans for AI calls that ddtrace patches, for example OpenAI's. To
record them, turn off ddtrace's integration (`DD_TRACE_OPENAI_ENABLED=false`), or pass
`auto_instrument=False` to `init()` to send only AI calls, which ddtrace then still
traces too.

`DD_TRACE_OTEL_ENABLED`, `DD_LOGS_OTEL_ENABLED` and `DD_METRICS_OTEL_ENABLED` need
ddtrace 4.1.0 or later. With earlier releases, `DD_TRACE_OTEL_ENABLED` makes Struct
drop the `struct.tool()` spans inside `struct.agent()`, and the logs or metrics setting
can make some app HTTP requests fail with
`AttributeError: 'int' object has no attribute 'sampled'` (seen with 3.19.9 and
4.0.4). When your code starts ddtrace itself, `import ddtrace.auto` (or
`ddtrace.patch_all()`) must come before `struct.init()`, or before `struct.start()`
after a deferred `init()`; in the other order both tracers instrument the same
libraries.

### Zero-code activation

```bash
OTEL_PYTHON_DISTRO=struct \
STRUCT_INGEST_KEY=pk-... \
OTEL_SERVICE_NAME=checkout-api \
opentelemetry-instrument python app.py
```

`opentelemetry-instrument` comes with `[auto]`. Struct calls `struct.init()`
before your app starts, with `STRUCT_INGEST_URL` as the endpoint when set.
Message content stays off; call `struct.init()` in code to turn it on.
Installing the SDK never changes another distro: Struct's distro is used only
when `OTEL_PYTHON_DISTRO=struct`. When selected, it also keeps other installed
configurators (such as `opentelemetry-distro`'s) from installing competing
providers, unless you set `OTEL_PYTHON_CONFIGURATOR` yourself. If you already run another distro, call
`struct.init()` in code instead and Struct attaches to its providers.

### Temporal

```bash
pip install "struct-sdk[temporal]"
```

```python
from temporalio.client import Client
from temporalio.runtime import Runtime
from struct_sdk import struct, temporal

struct.init(ingest_key="pk-...", service_name="billing-worker")
runtime = Runtime(telemetry=temporal.telemetry_config(global_tags={"replica": replica_id}))
client = await Client.connect(
    "temporal:7233",
    runtime=runtime,
    interceptors=[temporal.tracing_interceptor()],
)
```

`telemetry_config()` exports Temporal Core metrics (task slots,
schedule-to-start latency, poll results, sticky cache) to Struct. Core's own
log lines, at Temporal's default levels, go to the Python logger
`temporalio.core` instead of Core's console, so they follow your logging setup
and reach Struct through its log bridge (full-app mode adds one; when Struct
attaches to your OpenTelemetry, your own bridge carries them); failed metric
exports are not logged. Pass
`forward_core_logs=False` to keep Core's console output, or `core_logger=` to
choose the logger. If you build your own `TelemetryConfig`, pass
`logging=temporal.logging_config()` for the same logging. `tracing_interceptor()` (temporalio 1.11+) traces
workflows and activities on the same provider as Struct's GenAI spans. On Struct's
provider a failing span processor never blocks a Temporal call or replaces its
exception; on yours, your processors run as they do for any library.
Temporal server metrics are a Prometheus endpoint; scrape them with an
OpenTelemetry Collector and export OTLP/HTTP to your Struct ingest endpoint
with the `x-struct-ingest-key` header.

### Google Cloud clients

```python
from struct_sdk import gcp, struct

struct.init(ingest_key="pk-...", service_name="monitor-worker")
gcp.instrument()  # once at startup, before creating Google clients
```

Released gRPC Google clients (Cloud Logging, Cloud Monitoring, Secret Manager,
Pub/Sub admin and the other generated libraries) emit no OpenTelemetry spans.
`gcp.instrument()` (no extra needed) gives each unary RPC attempt one CLIENT
span, `google.monitoring.v3.MetricService/ListTimeSeries`, with `rpc.service`,
`rpc.method`, `rpc.grpc.status_code` and `server.address`; a retried call shows
one span per attempt. Streaming RPCs are passed through untouched. Your
metadata keeps repeated keys; the trace headers of your configured
propagator replace any copies of its fields, and trace fields gRPC would
reject are dropped. A failure in Struct's tracing never affects the call. Spans go to the global tracer provider (Struct's, or yours
when Struct attaches to your OpenTelemetry setup, so your exporter gets them
too), or to `tracer_provider=` if you pass one. Channels already traced by
contrib's gRPC instrumentor keep its provider and behavior. `struct.init()` never calls it
for you. Clients created before the call, and transports you give your own
`channel`, are left alone. `OTEL_PYTHON_DISABLED_INSTRUMENTATIONS=gcp` turns it
off and `OTEL_PYTHON_GRPC_EXCLUDED_SERVICES` excludes services; under a ddtrace
that patches `grpc` it steps aside.

Other Google libraries trace themselves: `google-cloud-bigquery` emits its own
`BigQuery.*` spans whenever `opentelemetry-instrumentation` is installed (its
`path` and `db.name` attributes carry project, dataset and table names, never
query text). `google-cloud-storage` needs `ENABLE_GCS_PYTHON_CLIENT_OTEL_TRACES=True`
set before it is imported, and the Pub/Sub publisher and subscriber need
`enable_open_telemetry_tracing=True` in their options. `google-api-python-client`
(discovery) calls get only the HTTP spans of an instrumented transport.

## Reliability

The SDK is designed never to break your application. Instrumentation
hooks, span exports, and shutdown all swallow exceptions internally and log
at DEBUG on the `struct_sdk` logger, with a traceback for the first failure
at each site.
Process exit is bounded by `shutdown_timeout_seconds` and runs in a
background thread, so a slow or unreachable ingest endpoint cannot hang
shutdown.

When SIGTERM stops Uvicorn 0.29.0 or later, the process ends before Struct's exit
hook runs, and the last data is lost. A single Uvicorn process running as a
container's main process is the exception. Call `struct.shutdown()` at the end of the
app's lifespan, which is safe either way. See
[Apps on Uvicorn](../../docs/observability/instrumentation/python.mdx#apps-on-uvicorn).

## Troubleshooting

- **Spans missing after instrumenting:** Call `struct.init()` *before*
  importing the instrumented libraries, so the SDK can wire up
  instrumentation before any instance is constructed.
- **No message log records appearing:** they only emit when the capture
  mode is `EVENT_ONLY` or `SPAN_AND_EVENT`. The default is `NONE`.
- **Duplicate chat spans:** When an LLM provider SDK and a wrapping
  framework are both instrumented (e.g. `ChatAnthropic` calling through
  to `anthropic`), the provider-level chat span is skipped and the
  framework's is kept.

## License

[MIT License](LICENSE)
