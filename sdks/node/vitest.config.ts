import { defineConfig } from 'vitest/config';

export default defineConfig({
  test: {
    provide: { openaiMajor: 6 },
    include: ['test/**/*.test.ts'],
    // Opt-in suites: test:live (real providers), test:vendors (Sentry and dd-trace hosts) and
    // test:next (every supported Next.js release line).
    exclude: ['test/live/**', 'test/otel-vendors/**', 'test/next-versions/**'],
    setupFiles: ['./test/setup.ts'],
    pool: 'forks',
    fileParallelism: false,
    testTimeout: 10000,
  },
});
