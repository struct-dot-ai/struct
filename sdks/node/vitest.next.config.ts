import { defineConfig } from 'vitest/config';

// Opt-in suite: a real Next.js app on every release line withStruct supports. Installing them all
// (test/fixtures/next-versions, about 3.5 GB) and building the app is too heavy for every default
// run; `npm run test:next` installs them and runs this.
export default defineConfig({
  test: {
    include: ['test/next-versions/**/*.test.ts'],
    setupFiles: ['./test/setup.ts'],
    pool: 'forks',
    fileParallelism: false,
    testTimeout: 30_000,
  },
});
