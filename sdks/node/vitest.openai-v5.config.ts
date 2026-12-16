import { createRequire } from 'node:module';
import { defineConfig } from 'vitest/config';

import base from './vitest.config.js';

// Keep the real v5 client in an isolated package: its optional Zod 3 helper
// integration is not used by Responses instrumentation. Binding the SDK's
// Zod 4 development dependency to that v5 peer would be incompatible.
const legacyRequire = createRequire(
  new URL('./test/fixtures/openai-v5/package.json', import.meta.url)
);

export default defineConfig({
  ...base,
  resolve: {
    alias: [{ find: /^openai$/, replacement: legacyRequire.resolve('openai') }],
  },
  test: {
    ...base.test,
    name: 'openai-v5',
    provide: { openaiMajor: 5 },
  },
});
