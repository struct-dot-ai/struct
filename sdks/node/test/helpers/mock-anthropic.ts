/**
 * Plain Anthropic SDK mocks used by tests that exercise the SDK's Anthropic
 * integration without hitting the network.
 *
 * Mirrors `tests/mock_anthropic.py` in the Python SDK.
 */

export interface MockAnthropicUsage {
  input_tokens: number;
  output_tokens: number;
  cache_read_input_tokens?: number;
  cache_creation_input_tokens?: number;
}

/** Minimal stand-in for Anthropic's `Message` type. */
export class MockAnthropicResponse {
  id: string;
  model: string;
  stop_reason: string | null;
  content: unknown[];
  usage: MockAnthropicUsage;

  constructor(
    options: {
      id?: string;
      model?: string;
      stopReason?: string | null;
      content?: unknown[];
      usage?: MockAnthropicUsage;
    } = {}
  ) {
    this.id = options.id ?? "msg_test_123";
    this.model = options.model ?? "claude-3-5-sonnet-20241022";
    this.stop_reason = options.stopReason ?? "end_turn";
    this.content = options.content ?? [];
    this.usage = options.usage ?? { input_tokens: 10, output_tokens: 20 };
  }
}

export interface MockAnthropicMessagesOptions {
  response?: MockAnthropicResponse;
  raises?: Error;
}

/** Stand-in for `client.messages` — `create()` returns the configured response. */
export class MockAnthropicMessages {
  readonly createCalls: Array<Record<string, unknown>> = [];
  private readonly response: MockAnthropicResponse;
  private readonly raises: Error | undefined;

  constructor(options: MockAnthropicMessagesOptions = {}) {
    this.response = options.response ?? new MockAnthropicResponse();
    this.raises = options.raises;
  }

  create(params: Record<string, unknown>): MockAnthropicResponse {
    this.createCalls.push(params);
    if (this.raises) {
      throw this.raises;
    }
    return this.response;
  }
}

/** Minimal stand-in for `anthropic.Anthropic`. */
export class MockAnthropicClient {
  readonly messages: MockAnthropicMessages;

  constructor(options: MockAnthropicMessagesOptions = {}) {
    this.messages = new MockAnthropicMessages(options);
  }
}

/**
 * Stand-in for the `MessageStream` returned by Anthropic's
 * `client.messages.stream(...)`.
 *
 * The instrumentation wrapper hooks `.on("finalMessage" | "error" | "end")`
 * and `[Symbol.asyncIterator]`. Tests drive these via `emitFinal()`,
 * `emitError()`, and the iterator surface. Mirrors `FakeStreamManager` in
 * the Python SDK's `tests/test_fault_isolation.py`.
 */
export class MockAnthropicStream {
  private readonly listeners: Record<string, Array<(arg?: unknown) => void>> = {
    finalMessage: [],
    error: [],
    end: [],
  };
  private readonly events: unknown[];
  private finalMessageValue: MockAnthropicResponse | undefined;

  constructor(
    options: {
      events?: unknown[];
      finalMessage?: MockAnthropicResponse;
    } = {}
  ) {
    this.events = options.events ?? [];
    this.finalMessageValue = options.finalMessage;
  }

  on(event: string, cb: (arg?: unknown) => void): this {
    (this.listeners[event] ??= []).push(cb);
    return this;
  }

  /** Trigger the `finalMessage` listeners (once). */
  emitFinal(msg: MockAnthropicResponse | undefined = this.finalMessageValue): void {
    for (const cb of this.listeners.finalMessage ?? []) cb(msg);
  }

  /** Trigger the `error` listeners (once). */
  emitError(err: unknown): void {
    for (const cb of this.listeners.error ?? []) cb(err);
  }

  /** Trigger the `end` listeners (once). */
  emitEnd(): void {
    for (const cb of this.listeners.end ?? []) cb();
  }

  [Symbol.asyncIterator](): AsyncIterator<unknown> {
    let i = 0;
    const events = this.events;
    return {
      next: async () => {
        if (i >= events.length) return { value: undefined, done: true };
        return { value: events[i++], done: false };
      },
    };
  }
}
