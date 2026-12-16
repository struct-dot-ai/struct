export const GEN_AI = {
  OPERATION_NAME: "gen_ai.operation.name",
  PROVIDER_NAME: "gen_ai.provider.name",
  SYSTEM: "gen_ai.system",
  AGENT_NAME: "gen_ai.agent.name",
  AGENT_ID: "gen_ai.agent.id",
  AGENT_VERSION: "gen_ai.agent.version",
  CONVERSATION_ID: "gen_ai.conversation.id",
  REQUEST_MODEL: "gen_ai.request.model",
  REQUEST_MAX_TOKENS: "gen_ai.request.max_tokens",
  REQUEST_TEMPERATURE: "gen_ai.request.temperature",
  REQUEST_TOP_P: "gen_ai.request.top_p",
  REQUEST_TOP_K: "gen_ai.request.top_k",
  REQUEST_FREQUENCY_PENALTY: "gen_ai.request.frequency_penalty",
  REQUEST_PRESENCE_PENALTY: "gen_ai.request.presence_penalty",
  REQUEST_STOP_SEQUENCES: "gen_ai.request.stop_sequences",
  RESPONSE_MODEL: "gen_ai.response.model",
  RESPONSE_FINISH_REASONS: "gen_ai.response.finish_reasons",
  RESPONSE_ID: "gen_ai.response.id",
  USAGE_INPUT_TOKENS: "gen_ai.usage.input_tokens",
  USAGE_OUTPUT_TOKENS: "gen_ai.usage.output_tokens",
  USAGE_CACHE_READ_INPUT_TOKENS: "gen_ai.usage.cache_read.input_tokens",
  USAGE_CACHE_CREATION_INPUT_TOKENS: "gen_ai.usage.cache_creation.input_tokens",
  USAGE_REASONING_OUTPUT_TOKENS: "gen_ai.usage.reasoning.output_tokens",
  INPUT_MESSAGES: "gen_ai.input.messages",
  OUTPUT_MESSAGES: "gen_ai.output.messages",
  SYSTEM_INSTRUCTIONS: "gen_ai.system_instructions",
  TOOL_DEFINITIONS: "gen_ai.tool.definitions",
  TOOL_NAME: "gen_ai.tool.name",
  TOOL_CALL_ID: "gen_ai.tool.call.id",
  TOOL_CALL_ARGUMENTS: "gen_ai.tool.call.arguments",
  TOOL_CALL_RESULT: "gen_ai.tool.call.result",
  DATA_SOURCE_ID: "gen_ai.data_source.id",
  RETRIEVAL_QUERY_TEXT: "gen_ai.retrieval.query.text",
  RETRIEVAL_DOCUMENTS: "gen_ai.retrieval.documents",
  MESSAGE_INDEX: "gen_ai.message.index",
  OUTPUT_TYPE: "gen_ai.output.type",
} as const;

export const STRUCT = {
  METADATA_PREFIX: "struct.metadata.",
  AGENT_PARENT_SESSION_ID: "struct.agent.parent_session_id",
  AGENT_THREAD_ID: "struct.agent.thread_id",
  INPUT_MESSAGE_COUNT: "struct.input.message_count",
} as const;

export const LANGCHAIN = {
  /**
   * LangChain's own run-scoped message id (e.g. `run-...` / `lc_run--...`),
   * recorded only when it diverges from `gen_ai.response.id` (the provider's
   * `msg_...`/`chatcmpl-...` id, which wins as the canonical fingerprint).
   * Parity: python `langchain.run.id` (langchain.py:1567-1575).
   */
  RUN_ID: "langchain.run.id",
} as const;

export const EVENT_NAME = "event.name";
export const ERROR_TYPE = "error.type";

export const EVENT_NAMES = {
  USER_MESSAGE: "gen_ai.user.message",
  ASSISTANT_MESSAGE: "gen_ai.assistant.message",
  SYSTEM_MESSAGE: "gen_ai.system.message",
  TOOL_MESSAGE: "gen_ai.tool.message",
  CHOICE: "gen_ai.choice",
} as const;

export const ROLE_TO_EVENT_NAME: Record<string, string> = {
  user: EVENT_NAMES.USER_MESSAGE,
  assistant: EVENT_NAMES.ASSISTANT_MESSAGE,
  system: EVENT_NAMES.SYSTEM_MESSAGE,
  tool: EVENT_NAMES.TOOL_MESSAGE,
};

export const ANTHROPIC_FINISH_REASON_MAP: Record<string, string> = {
  end_turn: "stop",
  stop_sequence: "stop",
  max_tokens: "length",
  tool_use: "tool_call",
};

export const LANGCHAIN_FINISH_REASON_MAP: Record<string, string> = {
  end_turn: "stop",
  stop_sequence: "stop",
  max_tokens: "length",
  tool_use: "tool_calls",
  tool_calls: "tool_calls",
  function_call: "tool_calls",
};
