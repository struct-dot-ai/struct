import { defineConfig } from 'vitest/config';

export default defineConfig({
  test: {
    provide: { openaiMajor: 6 },
    include: ['test/**/*.test.ts'],
    // Opt-in suites: test:live (real providers) and test:vendors (Sentry and dd-trace hosts).
    exclude: ['test/live/**', 'test/otel-vendors/**'],
    setupFiles: ['./test/setup.ts'],
    pool: 'forks',
    fileParallelism: false,
    testTimeout: 10000,
  },
});
