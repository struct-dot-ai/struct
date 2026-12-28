---
covers:
  - sdks/python/src/struct_sdk/__init__.py
  - sdks/python/src/struct_sdk/_package_spans.py
  - sdks/python/src/struct_sdk/_genai_content.py
  - sdks/python/src/struct_sdk/_operation_details.py
  - sdks/python/src/struct_sdk/core.py
  - sdks/python/src/struct_sdk/ag2.py
  - sdks/python/src/struct_sdk/anthropic.py
  - sdks/python/src/struct_sdk/autogen.py
  - sdks/python/src/struct_sdk/claude_agent.py
  - sdks/python/src/struct_sdk/crewai.py
  - sdks/python/src/struct_sdk/google_genai.py
  - sdks/python/src/struct_sdk/langchain.py
  - sdks/python/src/struct_sdk/litellm.py
  - sdks/python/src/struct_sdk/llamaindex.py
  - sdks/python/src/struct_sdk/mcp.py
  - sdks/python/src/struct_sdk/openai.py
  - sdks/python/src/struct_sdk/openai_agents.py
  - sdks/python/src/struct_sdk/pydantic_ai.py
---

# Python agent and model instrumentation

An agent can call a framework that calls a model client. Trace the operations once, at the layer that knows their meaning. Decide which content may leave the process independently of who created a span.

## SDK-PY-5 — Each GenAI library is patched once, when the app imports it

Patch supported libraries already loaded at initialization and patch others when the application
imports them. Installing Struct must never import an unused AI library or wrap a call twice.

See the test `test_init_imports_no_genai_library_and_patches_each_when_the_app_imports_it`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-6 — A top-level manual agent without a session id is session-less

Use the explicit `session_id`, then the enclosing session. Leave `gen_ai.conversation.id` absent
when neither exists. A generated ID would make each standalone call look like a conversation.

The implementation is in `_AgentContext._start_span` in [core.py](../../sdks/python/src/struct_sdk/core.py).

Verified by: Gap — No isolated assertion checks that a manual root agent omits the conversation ID without a session.

## SDK-PY-7 — A different explicit session id breaks out into a new trace

An explicit session different from the enclosing one starts a new root with a link to the previous
trace. Reusing the same ID preserves nesting.

See the test `test_nested_different_explicit_id_breaks_out_new_trace_and_link`.

Verified by: [test_grouping.py](../../sdks/python/tests/test_grouping.py)

## SDK-PY-8 — LangChain sub-agents inherit the run's session

Inherit the parent agent’s conversation ID for sub-agents. A standalone LangChain model call without
a session stays ungrouped.

See the test `test_subagent_inherits_parent_conversation_id`.

Verified by: [test_langchain.py](../../sdks/python/tests/test_langchain.py)

## SDK-PY-9 — The agent span takes its provider from the first model call

Write `gen_ai.provider.name` once on a manual or LangChain agent. A second model call through
another platform must preserve the first recorded provider.

See the test `test_first_chat_call_wins_write_once`.

Verified by: [test_provider_detection.py](../../sdks/python/tests/test_provider_detection.py)

## SDK-PY-10 — Manual scopes take precedence over nested integrations

Prefer the enclosing manual agent, then LangChain, then direct provider instrumentation. Attach
children to the existing owner so a single invocation yields one span at each level.

A LangChain chat model's span covers the provider requests the model makes. A request the
application makes itself has its own span: from a callback, between the pieces of a streamed answer
or after the call. The call stack tells the two apart. It doesn't show who started a task or thread.
On one that inherited the LangChain call's context, a request with no LangChain code on its stack
counts as the model's until that call ends. Without that context, it is the application's. LangChain
runs an async call's callbacks in tasks of their own, unless they set `run_inline`. Requests from
those tasks, and from what they start, are the application's too.

LangChain doesn't report the end of a call that a callback refused or, before 1.9.2, was cancelled. It
is over once the application lets go of its error, unless a tracer keeps a refused one's ID, as LangSmith's
does. Struct looks at the last 100 open calls at most, so these don't slow down later calls. A request of
an older one can then count as the application's, unless the stack shows whose it is. On Python 3.11, with
150 streams in one task, read newest first, and two requests per answer, 49 calls count twice.

An async call to a text-only model can also have a provider span, the only one with its tokens.

Two kinds of custom model are exceptions. Some of their requests have spans of their own, and tokens
can count twice:

- A model that sends from a background task it keeps between calls, once the call that started the
  task has ended.
- A model that makes several requests for one streamed answer, when the application reads the pieces
  in separate contexts, such as on different threads, or finishes the answer after a span of its own
  that was open at the start has ended.

See the tests `test_struct_agent_wrap_yields_single_invoke_agent`,
`test_an_apps_own_call_is_recorded_next_to_langchains`,
`test_an_apps_own_call_from_a_callback_is_recorded`,
`test_a_langchain_models_request_is_recorded_once`,
`test_a_second_request_in_a_streamed_answer_is_langchains`,
`test_two_streamed_answers_at_once_are_two_calls` and
`test_a_models_own_worker_has_spans_of_its_own_once_that_call_has_ended`.

Verified by: [test_langchain.py](../../sdks/python/tests/test_langchain.py)

Verified by: [test_langchain_direct_calls.py](../../sdks/python/tests/test_langchain_direct_calls.py)

## SDK-PY-11 — The mode decides where message content goes

Route model messages to spans in `span_only`, to linked log events in `event_only`, to both in
`span_and_event` and to neither in `none`. Preserve usage counts independently.

See the test `test_span_only_mode_sets_content_attrs_and_no_events`.

Verified by: [test_openai_conformance.py](../../sdks/python/tests/test_openai_conformance.py)

## SDK-PY-12 — The agent's prompt preview is written only when content is captured

Only with capture enabled, copy the last user message of the first recorded model call to the agent
once. LangChain supplies its own preview for suppressed calls. Pydantic AI keeps its messages on the
model call or its event.

See the test `test_user_prompt_propagates_to_parent_agent_span`.

Verified by: [test_openai_conformance.py](../../sdks/python/tests/test_openai_conformance.py)

## SDK-PY-13 — A tool result with is_error or isError set to True marks a tool error

Treat a literal boolean true in `is_error` or `isError` as a tool failure even if the call returned
normally. A truthy string is insufficient. Preserve the result for the application.

See the test `test_tool_result_is_error_marks_tool_error`.

Verified by: [test_core.py](../../sdks/python/tests/test_core.py)

## SDK-PY-14 — Match tool call IDs in request order

Prefer an explicit tool call ID. Otherwise consume the oldest matching ID by name in the current
scope. If OpenAI would exceed 256 pending IDs, clear the queue and stop guessing in that context.
New agents start fresh and children cannot reuse inherited IDs after fork.

See the test `test_autofill_same_tool_twice_fifo`.

Verified by: [test_tool_call_id_autofill.py](../../sdks/python/tests/test_tool_call_id_autofill.py)

## SDK-PY-15 — One OpenAI span through stream completion

Trace synchronous and asynchronous Responses and Chat Completions calls once. Keep a streaming span
open through consumption and finish it once on exhaustion, close or error. Deliver the original
chunks and failures to the caller.

See the test `test_sync_chat_span_required_attrs`.

Verified by: [test_openai_chat_conformance.py](../../sdks/python/tests/test_openai_chat_conformance.py)

## SDK-PY-16 — The provider name follows the platform the call went through

Derive the provider from the platform handling the call, including client type and endpoint
overrides. For example, distinguish a Bedrock client from a direct Anthropic request even for the
same model.

See the test `test_base_url_host`.

Verified by: [test_provider_detection.py](../../sdks/python/tests/test_provider_detection.py)

## SDK-PY-17 — Input tokens are always the inclusive total

Count cached tokens once. Add Anthropic and Amazon Bedrock cache reads and writes to uncached input.
For example, 20 uncached tokens plus 300 read from cache and 40 written total 360. OpenAI already
includes its cached count. Keep reasoning as a subcount of output, adding it to xAI Chat Completions
totals that exclude it.

For a Bedrock call through `boto3` or `aiobotocore`, take the counts that Bedrock sends: in the answer of `Converse`, in
the response headers of `InvokeModel` or in a stream's last event. Don't add to the count of
OpenTelemetry's instrumentation, because a later release can include the cached tokens itself. In an
application that sets up OpenTelemetry itself, Struct has only that count. Add the cached tokens that its
span names for the releases known to leave them out, and keep the count of any other release.

See the tests `test_early_break_then_close_ends_once_with_what_arrived` and
`test_an_apps_own_bedrock_call_has_its_provider_and_the_tokens_that_bedrock_counted`.

Verified by: [test_anthropic_raw_stream.py](../../sdks/python/tests/test_anthropic_raw_stream.py)
Verified by: [test_aws_client_operations.py](../../sdks/python/tests/test_aws_client_operations.py)

## SDK-PY-18 — Claude Agent telemetry environment

Merge OTLP HTTP/protobuf routing for traces, metrics and logs into `ClaudeAgentOptions.env`,
overriding conflicting export settings. Add prompt, tool content and raw body logging flags only
when capture is enabled. With capture off, this merge leaves any such caller-supplied flags intact.

The implementation is in `_build_otel_env` in [claude_agent.py](../../sdks/python/src/struct_sdk/claude_agent.py).

Verified by: Gap — The Claude Agent environment merge lacks a test of precedence and disabled content flags.

## SDK-PY-22 — Only the tool decorator records arguments and results

In content modes, the tool decorator serializes keyword arguments and non-None results as JSON, each
capped at 8,192 characters. Omit positional arguments. The context manager has no call arguments or
result to record.

The implementation is in `_ToolContext.__call__` in [core.py](../../sdks/python/src/struct_sdk/core.py).

Verified by: Gap — Decorator and context manager span tests do not compare positional arguments, keyword arguments and both serialized fields.

## SDK-PY-23 — A LangChain agent with no session signal gets a fresh UUID

A LangChain agent creates a UUID only when no ancestor, run metadata or enclosing manual scope
supplies a session. This groups its children without assigning a session to orphan model calls.

The implementation is in `_resolve_agent_session_id` in [langchain.py](../../sdks/python/src/struct_sdk/langchain.py).

Verified by: Gap — No direct test verifies a fresh UUID for an agent without any session source.

## SDK-PY-24 — A raw Anthropic stream's span lasts as long as the stream

Return the original Anthropic stream. Keep its span open until exhaustion, close or failure and
preserve every delivered event. The response header alone cannot establish final usage or outcome.

See the test `test_sync_span_stays_open_until_the_stream_is_exhausted`.

Verified by: [test_anthropic_raw_stream.py](../../sdks/python/tests/test_anthropic_raw_stream.py)

## SDK-PY-25 — Agent metadata reaches every span started inside the agent

Propagate enclosing `struct.metadata.*` attributes to spans started inside an agent. Scope the
values to that work so parallel requests cannot inherit one another’s metadata.

See the test `test_chat_and_tool_spans_inside_an_agent_carry_its_metadata`.

Verified by: [test_metadata_propagation.py](../../sdks/python/tests/test_metadata_propagation.py)

## SDK-PY-41 — pydantic-ai is traced by its own instrumentation on the provider Struct's GenAI spans use

Use Pydantic AI’s instrumentation on the selected provider when it still has its default settings.
Keep an application’s explicit configuration intact and parent the run to its active request.

See the test `test_run_emits_pydantic_ai_genai_spans_on_structs_provider`.

Verified by: [test_pydantic_ai.py](../../sdks/python/tests/test_pydantic_ai.py)

## SDK-PY-42 — pydantic-ai owns its model calls' chat spans

A recording Pydantic AI chat span reaching Struct owns its provider request. Suppress the nested
provider patch to avoid duplicate model calls and token counts.

See the test `test_one_chat_span_per_model_call_with_the_openai_patch_installed`.

Verified by: [test_pydantic_ai.py](../../sdks/python/tests/test_pydantic_ai.py)

## SDK-PY-43 — A struct.agent() session wins on pydantic-ai spans

A surrounding manual agent’s session takes precedence on Pydantic AI spans. Preserve the framework
conversation ID when no manual session exists.

See the test `test_struct_agent_session_wins_on_every_pydantic_ai_span`.

Verified by: [test_pydantic_ai.py](../../sdks/python/tests/test_pydantic_ai.py)

## SDK-PY-44 — instrumentation_options and OTEL_PYTHON_DISABLED_INSTRUMENTATIONS turn GenAI integrations off

Honor disabled AI integrations from explicit options and the OpenTelemetry disabled-instrumentations
list, including lazy imports. Excluding a library must prevent its patch.

See the test `test_instrumentation_options_turn_the_integration_off`.

Verified by: [test_pydantic_ai.py](../../sdks/python/tests/test_pydantic_ai.py)

## SDK-PY-45 — One operation.details record per model call

In event modes emit one DEBUG `gen_ai.client.inference.operation.details` record per recorded model
call with captured messages. Link it with the span and trace IDs and use the span end time so the
event joins the right call.

See the test `test_anthropic_create_writes_one_linked_event_with_structured_content`.

Verified by: [test_operation_details.py](../../sdks/python/tests/test_operation_details.py)

## SDK-PY-46 — pydantic-ai content goes to the call's operation.details record

In event modes move Pydantic AI chat content to the linked operation record. In `none`, remove the
message content before export even when the framework collected it.

See the test `test_pydantic_ai_event_only_moves_chat_content_to_one_event_per_request`.

Verified by: [test_operation_details.py](../../sdks/python/tests/test_operation_details.py)

## SDK-PY-47 — A failed span carries the error's text only in span-content modes

Only span-content modes may attach error text to spans Struct marks failed. Preserve the failure
indication without exporting potentially sensitive exception text in `none` or `event_only`.

See the test `test_outside_span_content_modes_a_protocol_error_leaves_its_text_off_the_span`.

Verified by: [test_mcp.py](../../sdks/python/tests/test_mcp.py)

## SDK-PY-50 — An OpenAI Agents run is one invoke_agent tree under the host's span

Map an OpenAI Agents workflow to one `invoke_agent` tree under the span current at trace start. Keep
its agent, model and tool calls within that tree.

See the test `test_run_emits_agent_chat_and_tool_spans`.

Verified by: [test_openai_agents.py](../../sdks/python/tests/test_openai_agents.py)

## SDK-PY-51 — The Agents processor owns each Agents model call's chat span

Use the Agents processor’s response or generation span for each model call, including streaming. The
direct OpenAI patch must yield to this owner.

See the test `test_exactly_one_chat_span_per_model_call_with_openai_patch_installed`.

Verified by: [test_openai_agents.py](../../sdks/python/tests/test_openai_agents.py)

## SDK-PY-52 — An Agents run's session is the struct.agent() session, else its group_id

Prefer the enclosing Struct agent session. Otherwise use the Agents trace’s `group_id` as the
conversation ID when present.

See the test `test_group_id_is_the_conversation_id`.

Verified by: [test_openai_agents.py](../../sdks/python/tests/test_openai_agents.py)

## SDK-PY-53 — Agents content needs the Agents SDK's sensitive-data setting and a Struct mode

Export message content only if the Agents SDK recorded sensitive data and the Struct capture mode
allows it. An enabled exporter cannot restore data withheld by the framework.

See the test `test_content_follows_the_capture_mode`.

Verified by: [test_openai_agents.py](../../sdks/python/tests/test_openai_agents.py)

## SDK-PY-54 — Agents processor faults stay out of the run, and every span ends once

End each started span once. A broken tracer or attribute writer must leave the Agents run intact and
keep diagnostics at DEBUG.

See the test `test_a_raising_tracer_never_breaks_the_run`.

Verified by: [test_openai_agents.py](../../sdks/python/tests/test_openai_agents.py)

## SDK-PY-55 — An MCP tool call is one execute_tool client span

Record `ClientSession.call_tool` as one CLIENT span named `tools/call {tool}` with method and tool
identity. Retain the caller’s current span as its parent.

See the test `test_call_tool_is_an_execute_tool_client_span`.

Verified by: [test_mcp.py](../../sdks/python/tests/test_mcp.py)

## SDK-PY-56 — An MCP call carries its trace context in params._meta

Inject the call context through the configured propagators into `params._meta`. Preserve unrelated
metadata so trace propagation does not replace application fields.

See the test `test_trace_context_reaches_the_server_in_meta`.

Verified by: [test_mcp.py](../../sdks/python/tests/test_mcp.py)

## SDK-PY-57 — An enclosing Struct tool span records the MCP call instead of a second span

Enrich a recording enclosing Struct tool span on its first MCP call. Avoid a duplicate tool span for
that call while retaining separate visibility for subsequent calls.

See the test `test_an_enclosing_struct_tool_span_is_enriched_not_duplicated`.

Verified by: [test_mcp.py](../../sdks/python/tests/test_mcp.py)

## SDK-PY-58 — MCP telemetry faults stay out of the call, and each call span ends once

Keep the MCP result or original exception intact when telemetry fails. Finish any started span
exactly once even when annotating it fails.

See the test `test_a_raising_tracer_never_breaks_the_call`.

Verified by: [test_mcp.py](../../sdks/python/tests/test_mcp.py)

## SDK-PY-63 — LangGraph interrupts and parent-graph commands are not errors

Treat LangGraph interrupts and parent commands as control flow. Preserve the session across resume
and avoid marking the tool as failed solely because execution paused.

See the test `test_an_interrupt_in_a_tool_is_not_an_error_and_resume_continues_the_session`.

Verified by: [test_langgraph.py](../../sdks/python/tests/test_langgraph.py)

## SDK-PY-64 — A LangChain tool span is the current span while the tool runs

Make `execute_tool` current between LangChain’s start and end or error callbacks. An operation
inside a synchronous or asynchronous tool should appear beneath that tool.

See the test `test_spans_inside_a_tool_nest_under_its_execute_tool_span`.

Verified by: [test_langgraph.py](../../sdks/python/tests/test_langgraph.py)

## SDK-PY-65 — A google-genai generate_content call is one generate_content client span

Trace synchronous and asynchronous Google Gen AI `generate_content` calls with a CLIENT span named
for the requested model and record supported generation settings.

See the test `test_generate_content_span_shape`.

Verified by: [test_google_genai.py](../../sdks/python/tests/test_google_genai.py)

## SDK-PY-66 — google-genai content follows the capture mode

Map contents and system instructions into the selected content destinations. Exclude thought parts
even with full message capture enabled.

See the test `test_content_follows_the_capture_mode`.

Verified by: [test_google_genai.py](../../sdks/python/tests/test_google_genai.py)

## SDK-PY-67 — An owning framework's or library's inference span means no google-genai span

Pass the call through without an extra Google Gen AI span when the suppression flag is set or
another recording inference owner handles it.

See the test `test_a_framework_that_owns_the_call_suppresses_the_span`.

Verified by: [test_google_genai.py](../../sdks/python/tests/test_google_genai.py)

## SDK-PY-68 — google-genai telemetry faults stay out of the call

Preserve Google Gen AI errors and results through instrumentation faults. Mark a failed call when
possible and re-raise the original error.

See the test `test_api_errors_re_raise_unchanged_and_mark_the_span`.

Verified by: [test_google_genai.py](../../sdks/python/tests/test_google_genai.py)

## SDK-PY-69 — A LiteLLM completion is one chat client span

Emit one chat CLIENT span per non-streaming LiteLLM completion or asynchronous completion.
Distinguish separate attempts made by a router.

See the test `test_completion_span_shape`.

Verified by: [test_litellm.py](../../sdks/python/tests/test_litellm.py)

## SDK-PY-70 — LiteLLM content follows the capture mode

Apply the selected capture mode to LiteLLM messages, including tool calls, tool results and
multimodal parts. Keep usage independently of message capture.

See the test `test_content_follows_the_capture_mode`.

Verified by: [test_litellm.py](../../sdks/python/tests/test_litellm.py)

## SDK-PY-71 — LiteLLM owns its model calls unless a framework already does

Hold the provider suppression flag during a LiteLLM call. Yield to an enclosing framework that
already owns that call and restore the prior flag on exit.

See the test `test_provider_call_runs_with_genai_suppressed_sync`.

Verified by: [test_litellm.py](../../sdks/python/tests/test_litellm.py)

## SDK-PY-72 — LiteLLM telemetry faults stay out of the call

Return the original LiteLLM response or exception on telemetry failure. For example, rate limiting
must reach the caller as the same provider error.

See the test `test_api_errors_re_raise_unchanged_and_mark_the_span`.

Verified by: [test_litellm.py](../../sdks/python/tests/test_litellm.py)

## SDK-PY-73 — LlamaIndex agent runs, model calls, tool calls and retrievals are GenAI spans

Map LlamaIndex workflow agents, chat, tools and retrievals through its root dispatcher. Keep one
handler of each kind to avoid duplicate trees.

See the test `test_function_agent_run_is_an_agent_tree`.

Verified by: [test_llamaindex.py](../../sdks/python/tests/test_llamaindex.py)

## SDK-PY-74 — LlamaIndex content follows the capture mode

Route LlamaIndex message and tool content by mode. Preserve image references without including raw
image bytes in blob parts.

See the test `test_content_follows_the_capture_mode`.

Verified by: [test_llamaindex.py](../../sdks/python/tests/test_llamaindex.py)

## SDK-PY-75 — LlamaIndex owns its model calls

Keep the LlamaIndex chat span current while the provider call opens. Suppress nested inference spans
and finish unfinished stream spans during cleanup.

See the test `test_anthropic_llm_owns_its_call_and_counts_cache_tokens`.

Verified by: [test_llamaindex.py](../../sdks/python/tests/test_llamaindex.py)

## SDK-PY-76 — LlamaIndex telemetry faults stay out of the app and leave nothing behind

Keep instrumentation failures outside the LlamaIndex workflow. A tool failure marks its span while
the framework decides whether the run continues.

See the test `test_a_failing_tool_marks_its_span_and_the_run_goes_on`.

Verified by: [test_llamaindex.py](../../sdks/python/tests/test_llamaindex.py)

## SDK-PY-77 — CrewAI crews, agents, model calls and tool calls are GenAI spans

On supported CrewAI versions, observe events after the bus assigns IDs. Build the crew, agent, model
and tool hierarchy using those IDs.

See the test `test_a_crew_run_is_an_agent_tree`.

Verified by: [test_crewai.py](../../sdks/python/tests/test_crewai.py)

## SDK-PY-78 — CrewAI content follows the capture mode

Map CrewAI input messages and completed responses by capture mode. Keep system messages distinct and
protect tool inputs and results when content is off.

See the test `test_content_follows_the_capture_mode`.

Verified by: [test_crewai.py](../../sdks/python/tests/test_crewai.py)

## SDK-PY-79 — CrewAI spans are current while they run

Activate CrewAI spans while their work runs. Let the framework own its model requests so the
underlying client cannot count the same usage twice.

See the test `test_anthropic_provider_owns_its_call_and_counts_cache_tokens`.

Verified by: [test_crewai.py](../../sdks/python/tests/test_crewai.py)

## SDK-PY-80 — CrewAI telemetry faults stay out of the crew and leave nothing behind

Preserve the event bus return value and propagate CrewAI exceptions unchanged. Close the affected
spans and release tracking state after failure.

See the test `test_a_failing_llm_marks_the_tree_and_re_raises`.

Verified by: [test_crewai.py](../../sdks/python/tests/test_crewai.py)

## SDK-PY-81 — AutoGen model calls are chat spans under AutoGen's own agent spans

Keep AutoGen’s own agent and tool spans. Add model chat spans beneath them so the SDK does not
reconstruct a second agent tree.

See the test `test_an_agent_run_gets_chat_spans_under_autogens_agent_span`.

Verified by: [test_autogen.py](../../sdks/python/tests/test_autogen.py)

## SDK-PY-82 — AutoGen content follows the capture mode

Translate AutoGen system, user, assistant and tool messages into the configured content
destinations. Omit them when capture is off.

See the test `test_content_follows_the_capture_mode`.

Verified by: [test_autogen.py](../../sdks/python/tests/test_autogen.py)

## SDK-PY-83 — AutoGen calls hold the suppression key

Hold and release the suppression flag around each wrapped AutoGen call, including exceptional exits.
Carry the current session through the framework’s spans.

See the test `test_the_call_runs_with_the_key_held_and_released`.

Verified by: [test_autogen.py](../../sdks/python/tests/test_autogen.py)

## SDK-PY-84 — AutoGen telemetry faults stay out of the call

Preserve AutoGen API failures and responses across telemetry faults. Close the chat span and restore
context before control returns.

See the test `test_api_errors_re_raise_unchanged_and_mark_the_span`.

Verified by: [test_autogen.py](../../sdks/python/tests/test_autogen.py)

## SDK-PY-85 — AG2 0.x model calls and tool calls are GenAI spans

For AG2 0.x, trace each `OpenAIWrapper.create` once, including when it assembles a streamed
response. Trace the associated tool calls.

See the test `test_an_openai_wrapper_call_is_one_chat_span`.

Verified by: [test_ag2.py](../../sdks/python/tests/test_ag2.py)

## SDK-PY-86 — AG2 content follows the capture mode

Use the instantiated AG2 messages and the actual response for content capture. Apply the configured
mode once per call so templates are never mistaken for the final prompt.

See the test `test_content_follows_the_capture_mode`.

Verified by: [test_ag2.py](../../sdks/python/tests/test_ag2.py)

## SDK-PY-87 — A framework's own recording inference span owns the provider call under it

Defer to an enclosing recording inference span that already owns the provider call. Continue running
the provider request exactly once.

See the test `test_an_ag2_inference_span_owns_the_provider_call_under_it`.

Verified by: [test_ag2.py](../../sdks/python/tests/test_ag2.py)

## SDK-PY-88 — AG2 telemetry faults stay out of the chat

Keep AG2 model and tool operations independent of telemetry failures. Preserve the original result
or exception and clean up context on exit.

See the test `test_api_errors_re_raise_unchanged_and_mark_the_span`.

Verified by: [test_ag2.py](../../sdks/python/tests/test_ag2.py)

## SDK-PY-117 — A model call counts once when its package traces it too

Two sources have their own span for each API call: `anthropic` from 1.14.0, and OpenTelemetry's
instrumentation of `botocore` and `aiobotocore` for Amazon Bedrock. When a `chat` span from Struct or a framework covers
the call, send Struct both spans, each when it ends and under its own ID. Normally only one keeps the
labels that count a model call: `gen_ai.operation.name`, `gen_ai.provider.name`, `gen_ai.system`,
`gen_ai.request.model`, `gen_ai.response.model` and `gen_ai.usage.*`. That is the `chat` span, with the
package's token counts if that span ended first. It also gets the provider, the models and, if it failed,
the kind of error that it doesn't name itself. Several requests under one `chat` span are one call with
their tokens added, but each failed try of a pydantic-ai fallback model is a call of its own, on the
package's span. The application's other exporters receive every span unchanged.

If the `chat` span ends first, the package's span keeps the labels for the input and output tokens that
the `chat` span leaves out. It gets that span's provider and models, and its session and agent's name. If
the `chat` span has no tokens, the package's also gets its failure, unless it already names the kind of error. If it has some,
the request is two counted calls. If it has all, missing cached tokens or a later failure aren't counted.
A span that nothing ends goes out once the application drops it, or at shutdown if its other span was
sent. A call isn't counted if the process is killed between the two ends or the second span ends during
the shutdown. A span whose pairing fails goes out unchanged.

A framework's `chat` span covers only the requests that the framework itself makes. A call that no
`chat` span covers keeps the package's span. Struct's copy of a Bedrock one has the provider as
`gen_ai.provider.name` too, because the instrumentation has only the older `gen_ai.system`. Strands
Agents doesn't tell Struct that it makes a call. For Bedrock, the nearest code of its own on the call
stack shows it: one of its models, not the application's hook or middleware. Each prompt of a LangChain
batch gets its own request's token counts, or LangChain's if nothing shows which prompt a request is for.

The instrumentation of `botocore` ends a stream's span only at the last event of a model that it knows, at
an error event or when the application closes the stream. For any other stream that the application reads
itself, send Struct's copy of the span when the stream ends or breaks off. If the application stops reading,
send it once the application drops the stream or shuts down. It then ends when the application stopped. The
instrumentation can still end the span later, but the call goes out only once. In an application that sets
up OpenTelemetry itself, Struct doesn't see the stream end. Send the copy of an
`InvokeModelWithResponseStream` call once the application drops it, with what the instrumentation
recorded. An unpaired `ConverseStream` call is sent only if the instrumentation ends it. Without the
response hook or a pair, Struct can't distinguish a missing record from a framework's call on a
thread that didn't get the call's context.

The instrumentation doesn't name the kind of error for a stream that breaks off without an error event, or
for a call that gets no answer. Struct's copy does, unless the application sets up OpenTelemetry itself.

When Struct installs the `aiobotocore` instrumentation, add the model and operation to its copy of a
generic AWS span for `Converse`, `InvokeModel` or their streaming forms. Pair it with any framework
span that covers the call. For a stream, hold Struct's copy until the stream is over or dropped, even
though the instrumentation sends its own span after the headers. If the instrumentation already
names the model operation, use that span as it is instead of synthesizing these fields.

Calls through Google ADK, Strands Agents' other models or a custom LangChain model that doesn't name its
model still count twice. So does a Bedrock call on a thread that doesn't get OpenTelemetry's context,
such as LlamaIndex's async streams in an application that sets up OpenTelemetry itself. The
instrumentation of `botocore` guesses the tokens of Cohere and Mistral models that are called through
`InvokeModel`. Struct sends Bedrock's own counts instead (SDK-PY-17), unless the application sets up
OpenTelemetry itself. A guess never replaces the counts of a `chat` span.

See the tests `test_every_form_of_call_counts_once`,
`test_an_apps_own_bedrock_stream_counts_once_when_it_is_over` and
`test_aiobotocore_bedrock_counts_once_with_bedrocks_usage`.

Verified by: [test_anthropic_own_spans.py](../../sdks/python/tests/test_anthropic_own_spans.py)
Verified by: [test_anthropic_versions.py](../../sdks/python/tests/test_anthropic_versions.py)
Verified by: [test_aws_client_operations.py](../../sdks/python/tests/test_aws_client_operations.py)
