/**
 * OpenAI version-compatibility smoke — the patch attaches to
 * `OpenAI.Responses.prototype.create`, a version-sensitive export. This asserts
 * that surface exists across the declared peer range's tested versions. The
 * primary `openai` is v6 by default and the real isolated v5 client in the
 * second full-suite run; `openai-v6` always exercises v6. Older v4
 * releases without the Responses API are handled by `collectResponsesClasses`
 * returning `[]` (graceful no-op — instrumentation degrades, never crashes),
 * covered by the last case.
 *
 * The transport assertion also proves each matrix run uses the selected real
 * client, not a second pass through the default dependency. HTTP stays mocked.
 */
import OpenAI from 'openai';
import { describe, expect, inject, it } from 'vitest';

import { _collectResponsesClassesForTest } from '../../src/integrations/openai.js';
import { responsesApiBody } from '../helpers/mock-openai.js';

declare module 'vitest' {
  export interface ProvidedContext {
    openaiMajor: number;
  }
}

describe('OpenAI version compatibility — patch surface', () => {
  it('sends a Responses request through the selected real client version', async () => {
    let version: string | null = null;
    const client = new OpenAI({
      apiKey: 'offline-test-key',
      maxRetries: 0,
      fetch: async (_url, init) => {
        version = new Headers(init?.headers).get('x-stainless-package-version');
        return new Response(JSON.stringify(responsesApiBody()), {
          headers: { 'content-type': 'application/json' },
        });
      },
    });
    const response = await client.responses.create({ model: 'test-model', input: 'hello' });
    expect(response.id).toBe('resp_abc123');
    expect(version).toMatch(new RegExp(`^${inject('openaiMajor')}\\.`));
  });

  it('primary client: OpenAI.Responses.prototype.create is discoverable + patchable', async () => {
    const mod = (await import('openai')) as Record<string, unknown>;
    const classes = _collectResponsesClassesForTest(mod);
    expect(classes).toHaveLength(1);
    expect(typeof classes[0].prototype.create).toBe('function');
  });

  it('v6 (openai-v6): OpenAI.Responses.prototype.create is discoverable + patchable', async () => {
    const mod = (await import('openai-v6')) as Record<string, unknown>;
    const classes = _collectResponsesClassesForTest(mod);
    expect(classes).toHaveLength(1);
    expect(typeof classes[0].prototype.create).toBe('function');
  });

  it('gracefully returns [] when no Responses static is present (pre-Responses SDK)', () => {
    class FakeOpenAINoResponses {}
    expect(_collectResponsesClassesForTest({ default: FakeOpenAINoResponses })).toEqual([]);
    expect(_collectResponsesClassesForTest({ OpenAI: FakeOpenAINoResponses })).toEqual([]);
    expect(_collectResponsesClassesForTest({})).toEqual([]);
  });
});
