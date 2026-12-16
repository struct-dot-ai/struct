/**
 * An export attempt that gets no answer is retried inside the export's 10 s budget.
 *
 * A local endpoint plays each request's part from a script, like an ingest replica behind the
 * ingress: "hang" reads the request and never answers (a replica that froze, which the ingress
 * waits 240 s for), "ok" answers 200, "ok:2.5" answers after 2.5 s, and "503:1" answers 503 with
 * `Retry-After: 1`. The SDK is a real `init()` with the production timings: at most 3 s per
 * attempt, inside the exporter's 10 s budget. Mirrors
 * `sdks/python/tests/test_export_retry.py`. The scenarios wait in real time, so
 * they run concurrently.
 */
import { createServer, type Server, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { afterAll, beforeAll, describe, it, vi, type MockInstance } from "vitest";

import { StructSDK } from "../src/core.js";

class ScriptedIngest {
  readonly arrivals: number[] = [];
  readonly answered: number[] = [];
  private readonly hung: ServerResponse[] = [];
  private server: Server | undefined;

  private constructor(
    private readonly actions: string[],
    private readonly then: string,
    private port: number
  ) {}

  get endpoint(): string {
    return `http://127.0.0.1:${this.port}`;
  }

  /** Answers request N with `actions[N]` and every later one with `then`. With
   * `listening: false` nothing listens on the port, so connections are refused, until `listen()`. */
  static async start(
    actions: string[],
    { then = "hang", listening = true }: { then?: string; listening?: boolean } = {}
  ): Promise<ScriptedIngest> {
    if (listening) {
      const ingest = new ScriptedIngest(actions, then, 0);
      await ingest.listen();
      return ingest;
    }
    const probe = createServer();
    await new Promise<void>((resolve) => probe.listen(0, "127.0.0.1", resolve));
    const port = (probe.address() as AddressInfo).port;
    await new Promise<void>((resolve) => probe.close(() => resolve()));
    return new ScriptedIngest(actions, then, port);
  }

  listen(): Promise<void> {
    this.server = createServer((req, res) => {
      req.resume();
      req.on("end", () => {
        this.arrivals.push(performance.now() / 1000);
        const action = this.actions.shift() ?? this.then;
        if (action === "hang") {
          this.hung.push(res);
          return;
        }
        const [kind, arg] = action.split(":");
        const answer = (): void => {
          const status = kind === "ok" ? 200 : Number(kind);
          this.answered.push(status); // Before the answer, so the exporter can't return first.
          res.writeHead(status, status === 503 && arg ? { "retry-after": arg } : {});
          res.end();
        };
        if (kind === "ok" && arg) setTimeout(answer, Number(arg) * 1000);
        else answer();
      });
    });
    const server = this.server;
    return new Promise((resolve) =>
      server.listen(this.port, "127.0.0.1", () => {
        this.port = (server.address() as AddressInfo).port;
        resolve();
      })
    );
  }

  gaps(): number[] {
    return this.arrivals.slice(1).map((at, i) => Math.round((at - this.arrivals[i]!) * 100) / 100);
  }

  async close(): Promise<void> {
    for (const res of this.hung) res.destroy();
    this.server?.closeAllConnections();
    await new Promise<void>((resolve) => (this.server ? this.server.close(() => resolve()) : resolve()));
  }
}

type Flushable = { forceFlush(): Promise<void> };

/** One span or log record through the exporters `init()` builds: how long the flush took, in s.
 * `exporting` runs just before the export starts. */
async function exportOne(
  signal: "traces" | "logs",
  endpoint: string,
  exporting: () => void = () => undefined
): Promise<number> {
  const sdk = new StructSDK();
  sdk.init({ ingestKey: "pk-test", endpoint, serviceName: "checkout" });
  await sdk.ready;
  const providers = sdk as unknown as { _tracerProvider: Flushable; _loggerProvider: Flushable };
  try {
    exporting();
    const started = performance.now();
    if (signal === "traces") {
      sdk.getTracer("checkout").startSpan("charge").end();
      await providers._tracerProvider.forceFlush().catch(() => undefined);
    } else {
      sdk.getLogger("checkout").emit({ body: "card declined" });
      await providers._loggerProvider.forceFlush().catch(() => undefined);
    }
    return (performance.now() - started) / 1000;
  } finally {
    await sdk.shutdown(100);
  }
}

describe.concurrent("an export attempt that gets no answer is retried inside the 10 s budget", () => {
  let warn: MockInstance;
  beforeAll(() => {
    warn = vi.spyOn(console, "warn");
  });
  afterAll(() => {
    // Retries stay out of the host's console.
    if (warn.mock.calls.length > 0) throw new Error(`console.warn: ${JSON.stringify(warn.mock.calls)}`);
    warn.mockRestore();
  });

  for (const signal of ["traces", "logs"] as const) {
    it(`${signal}: the first attempt gives up after 3 s, and the next one delivers the batch`, async ({ expect }) => {
      const ingest = await ScriptedIngest.start(["hang", "ok"]);
      try {
        const took = await exportOne(signal, ingest.endpoint);

        expect(ingest.answered).toEqual([200]);
        // 3 s, then the exporter's 0.8 to 1.2 s backoff.
        expect(ingest.gaps()[0]).toBeGreaterThanOrEqual(3.7);
        expect(ingest.gaps()[0]).toBeLessThanOrEqual(4.6);
        expect(took).toBeLessThan(5.5);
      } finally {
        await ingest.close();
      }
    }, 20_000);
  }

  it("an export that never gets an answer tries three times and ends within 10 s", async ({ expect }) => {
    const ingest = await ScriptedIngest.start([], { then: "hang" });
    try {
      const took = await exportOne("traces", ingest.endpoint);

      // 0 s, about 4 s and about 8.5 s: two attempts of 3 s and what the budget has left,
      // after backoffs of 0.8 to 1.2 s and 1.2 to 1.8 s.
      expect(ingest.answered).toEqual([]);
      expect(ingest.arrivals).toHaveLength(3);
      const [first, second] = ingest.gaps();
      expect(first).toBeGreaterThanOrEqual(3.7);
      expect(first).toBeLessThanOrEqual(4.6);
      expect(second).toBeGreaterThanOrEqual(4.1);
      expect(second).toBeLessThanOrEqual(5.2);
      expect(took).toBeLessThanOrEqual(10.4);
    } finally {
      await ingest.close();
    }
  }, 20_000);

  it("a 503 waits its Retry-After, and a later attempt with no answer is retried too", async ({ expect }) => {
    const ingest = await ScriptedIngest.start(["503:1", "hang", "ok"]);
    try {
      const took = await exportOne("traces", ingest.endpoint);

      expect(ingest.answered).toEqual([503, 200]);
      const [first, second] = ingest.gaps();
      expect(first).toBeGreaterThanOrEqual(0.95);
      expect(first).toBeLessThanOrEqual(1.5);
      // 3 s, then a backoff of 1.2 to 1.8 s.
      expect(second).toBeGreaterThanOrEqual(4.1);
      expect(second).toBeLessThanOrEqual(5.2);
      expect(took).toBeLessThan(7);
    } finally {
      await ingest.close();
    }
  }, 20_000);

  it("an answer that takes 2.5 s is waited for, not retried", async ({ expect }) => {
    const ingest = await ScriptedIngest.start(["hang", "ok:2.5"]);
    try {
      const took = await exportOne("traces", ingest.endpoint);

      expect(ingest.answered).toEqual([200]);
      expect(ingest.arrivals).toHaveLength(2);
      expect(took).toBeGreaterThanOrEqual(6.2);
      expect(took).toBeLessThan(7.5);
    } finally {
      await ingest.close();
    }
  }, 20_000);

  it("a refused connection is retried inside the same budget", async ({ expect }) => {
    const ingest = await ScriptedIngest.start(["hang", "ok"], { listening: false });
    let listening: Promise<void> = Promise.resolve();
    try {
      const took = await exportOne("traces", ingest.endpoint, () => {
        listening = new Promise((resolve) => setTimeout(() => void ingest.listen().then(resolve), 500));
      });

      // Refused; after a 0.8 to 1.2 s backoff the port listens, but that attempt gets no answer,
      // and the next one, 3 s and a 1.2 to 1.8 s backoff later, is answered.
      expect(ingest.answered).toEqual([200]);
      expect(ingest.arrivals).toHaveLength(2);
      expect(ingest.gaps()[0]).toBeGreaterThanOrEqual(4.1);
      expect(ingest.gaps()[0]).toBeLessThanOrEqual(5.2);
      expect(took).toBeGreaterThanOrEqual(4.9);
      expect(took).toBeLessThan(7);
    } finally {
      await listening;
      await ingest.close();
    }
  }, 20_000);

  it("shutting down while ingest never answers takes no longer than one export's 10 s", async ({ expect }) => {
    const ingest = await ScriptedIngest.start([], { then: "hang" });
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-test", endpoint: ingest.endpoint, serviceName: "checkout" });
    await sdk.ready;
    try {
      sdk.getTracer("checkout").startSpan("charge").end();
      // Past the export's budget: this is how long a process that exits waits for the export.
      const started = performance.now();
      await sdk.shutdown(20_000);
      const took = (performance.now() - started) / 1000;

      expect(ingest.arrivals).toHaveLength(3);
      expect(took).toBeLessThanOrEqual(10.4);
    } finally {
      await ingest.close();
    }
  }, 20_000);
});
