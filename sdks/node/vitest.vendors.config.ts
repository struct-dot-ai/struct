import { defineConfig } from 'vitest/config';

// Opt-in suite: Struct's OpenTelemetry factories inside Sentry 10's custom setup and dd-trace's
// TracerProvider, and dd-trace 6.25 to 6.27 next to the plain Node preload. Their npm fixtures
// (test/fixtures/otel-vendors, about 87 MB installed, and test/fixtures/dd-trace-6.2x.0) are
// too heavy to download on every default run; `pnpm run test:vendors` installs them and runs this.
export default defineConfig({
  test: {
    include: ['test/otel-vendors/**/*.test.ts'],
    setupFiles: ['./test/setup.ts'],
    pool: 'forks',
    fileParallelism: false,
    testTimeout: 30_000,
  },
});
