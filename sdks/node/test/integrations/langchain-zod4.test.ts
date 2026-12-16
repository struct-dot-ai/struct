import { ChatAnthropic } from '@langchain/anthropic';
import { ChatOpenAI } from '@langchain/openai';
import { expect, it, vi } from 'vitest';
import { z } from 'zod';

import { setupLangChainOnly } from '../helpers/e2e-setup.js';
import { findSpans, getAttr } from '../helpers/span-assertions.js';

vi.mock('../../src/exporters.js', async (importOriginal) => {
  const { InMemorySpanExporter } = await import('@opentelemetry/sdk-trace-base');
  const { InMemoryLogRecordExporter } = await import('@opentelemetry/sdk-logs');
  return {
    ...(await importOriginal<typeof import('../../src/exporters.js')>()),
    buildSpanExporter: () => new InMemorySpanExporter(),
    buildLogExporter: () => new InMemoryLogRecordExporter(),
  };
});

// Exercise the actual provider adapters and Zod conversion/parser, with only
// provider HTTP and collector exporters replaced. BaseChatModel fakes cannot
// detect a broken Zod major migration.
it.each(['anthropic', 'openai'] as const)(
  '%s validates Zod 4 structured output and retains a single inference span',
  async (provider) => {
    const { sdk, spanExporter } = await setupLangChainOnly();
    const schema = z.object({ category: z.enum(['operations', 'billing']) });
    const requests: Record<string, unknown>[] = [];
    let category = 'operations';
    const fetch: typeof globalThis.fetch = async (_url, init) => {
      requests.push(JSON.parse(String(init?.body)) as Record<string, unknown>);
      const body =
        provider === 'anthropic'
          ? {
              id: 'msg_structured',
              type: 'message',
              role: 'assistant',
              model: 'claude-sonnet-4-6',
              content: [
                { type: 'tool_use', id: 'toolu_structured', name: 'classify', input: { category } },
              ],
              stop_reason: 'tool_use',
              stop_sequence: null,
              usage: { input_tokens: 12, output_tokens: 3 },
            }
          : {
              id: 'chatcmpl_structured',
              object: 'chat.completion',
              created: 1,
              model: 'gpt-4o',
              choices: [
                {
                  index: 0,
                  finish_reason: 'tool_calls',
                  message: {
                    role: 'assistant',
                    content: null,
                    tool_calls: [
                      {
                        id: 'call_structured',
                        type: 'function',
                        function: { name: 'classify', arguments: JSON.stringify({ category }) },
                      },
                    ],
                  },
                },
              ],
              usage: { prompt_tokens: 12, completion_tokens: 3, total_tokens: 15 },
            };
      return new Response(JSON.stringify(body), {
        headers: { 'content-type': 'application/json' },
      });
    };
    const model =
      provider === 'anthropic'
        ? new ChatAnthropic({
            apiKey: 'offline-test-key',
            model: 'claude-sonnet-4-6',
            maxRetries: 0,
            clientOptions: { fetch },
          })
        : new ChatOpenAI({
            apiKey: 'offline-test-key',
            model: 'gpt-4o',
            maxRetries: 0,
            configuration: { fetch },
          });
    const structured = model.withStructuredOutput(schema, {
      name: 'classify',
      method: 'functionCalling',
    });
    try {
      expect(await structured.invoke('Classify a synthetic incident')).toEqual({
        category: 'operations',
      });
      expect(requests).toHaveLength(1);
      const jsonSchema = {
        type: 'object',
        properties: { category: { type: 'string', enum: ['operations', 'billing'] } },
        required: ['category'],
      };
      const tool =
        provider === 'anthropic'
          ? { name: 'classify', input_schema: jsonSchema }
          : { type: 'function', function: { name: 'classify', parameters: jsonSchema } };
      expect(requests[0].tools).toMatchObject([tool]);
      const spans = findSpans(spanExporter, 'chat ');
      expect(spans).toHaveLength(1);
      expect(getAttr(spans[0], 'gen_ai.provider.name')).toBe(provider);
      expect(getAttr(spans[0], 'gen_ai.usage.input_tokens')).toBe(12);

      category = 'invalid-category';
      await expect(structured.invoke('Reject a synthetic invalid category')).rejects.toThrow();
      expect(requests).toHaveLength(2);
    } finally {
      await sdk.shutdown();
    }
  }
);
