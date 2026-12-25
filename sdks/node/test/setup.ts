import { afterEach, beforeEach, vi } from "vitest";

// The runtime loader is a synchronous require of the built `start.js`, which the sources don't
// have; here it is the source module. `test/observations/lazy-runtime.test.ts` checks the real
// loader against the built package.
vi.mock("../src/observations/runtime/load.js", async () => {
  const start = await import("../src/observations/runtime/start.js");
  return { loadRuntime: () => start };
});

// The load hook's lazy loads are synchronous requires of built files the sources don't have:
// here the transform is the source module and the transform thread runs the built entry.
// `test/observations/load-hook.test.ts` checks the real loads against the built package.
vi.mock("../src/observations/load-local.js", async () => {
  const transform = await import("../src/observations/load-transform.js");
  const { fileURLToPath } = await import("node:url");
  return {
    transformThreadEntry: () => fileURLToPath(
      new URL("../dist/esm/observations/transform-thread-entry.js", import.meta.url)
    ),
    loadTransformModule: () => transform,
  };
});

// Lazy imports — `import type`-only style. Statically importing the
// integrations module pulls anthropic.ts → core.ts into the global module
// graph BEFORE per-test-file `vi.mock` factories register, which defeats
// the OTLP/processor mocks in fault-isolation/init.test.ts. Resolving the
// SDK modules dynamically at hook time keeps mocks effective.
beforeEach(async () => {
  const { resetPatchedIntegrations } = await import(
    "../src/integrations/index.js"
  );
  const { unpatch: unpatchAnthropic } = await import(
    "../src/integrations/anthropic.js"
  );
  const { unpatch: unpatchLangchain } = await import(
    "../src/integrations/langchain.js"
  );
  resetPatchedIntegrations();
  await unpatchAnthropic();
  await unpatchLangchain();
});

afterEach(async () => {
  const { resetPatchedIntegrations } = await import(
    "../src/integrations/index.js"
  );
  const { unpatch: unpatchAnthropic } = await import(
    "../src/integrations/anthropic.js"
  );
  const { unpatch: unpatchLangchain } = await import(
    "../src/integrations/langchain.js"
  );
  resetPatchedIntegrations();
  await unpatchAnthropic();
  await unpatchLangchain();
});
