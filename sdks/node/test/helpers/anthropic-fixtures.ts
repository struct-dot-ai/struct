import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import nock, { type Scope } from "nock";

const __dirname = dirname(fileURLToPath(import.meta.url));
const FIXTURE_DIR = join(__dirname, "..", "fixtures", "anthropic");

export function loadFixture(name: string): string {
  return readFileSync(join(FIXTURE_DIR, name), "utf8");
}

export function loadJsonFixture<T = unknown>(name: string): T {
  return JSON.parse(loadFixture(name)) as T;
}

export interface MockCall {
  scope: Scope;
  requestBody?: Record<string, unknown>;
}

/**
 * Mock POST /v1/messages → JSON response. Captures the request body for later assertion.
 */
export function mockAnthropicJson(fixtureName: string, status = 200): MockCall {
  const body = loadFixture(fixtureName);
  const captured: { body?: Record<string, unknown> } = {};
  const scope = nock("https://api.anthropic.com")
    .post("/v1/messages", (bodyParam: Record<string, unknown>) => {
      captured.body = bodyParam;
      return true;
    })
    .reply(status, body, { "content-type": "application/json" });
  return {
    scope,
    get requestBody() {
      return captured.body;
    },
  };
}

/**
 * Mock POST /v1/messages → SSE streaming response.
 */
export function mockAnthropicSse(fixtureName: string): MockCall {
  const body = loadFixture(fixtureName);
  const captured: { body?: Record<string, unknown> } = {};
  const scope = nock("https://api.anthropic.com")
    .post("/v1/messages", (bodyParam: Record<string, unknown>) => {
      captured.body = bodyParam;
      return true;
    })
    .reply(200, body, { "content-type": "text/event-stream" });
  return {
    scope,
    get requestBody() {
      return captured.body;
    },
  };
}

export function clearMocks(): void {
  nock.cleanAll();
}
