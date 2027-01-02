/**
 * `limitExportAttempts`: where it puts its transport, and the time each attempt gets.
 * `export-retry.test.ts` runs the same transport against a local endpoint in real time.
 */
import { OTLPLogExporter } from "@opentelemetry/exporter-logs-otlp-proto";
import { OTLPTraceExporter } from "@opentelemetry/exporter-trace-otlp-proto";
import { afterEach, describe, expect, it, vi } from "vitest";

import { EXPORT_ATTEMPT_TIMEOUT_MS, limitExportAttempts } from "../src/export-attempts.js";
import { OtlpSink } from "./helpers/otlp-sink.js";

type Send = (data: Uint8Array, timeoutMillis: number) => Promise<unknown>;

function fakeExporter(): { exporter: object; timeouts: number[]; http: { send: Send; shutdown: () => void } } {
  const timeouts: number[] = [];
  const http = {
    send: async (_data: Uint8Array, timeoutMillis: number) => {
      timeouts.push(timeoutMillis);
      return { status: "retryable" };
    },
    shutdown: vi.fn(),
  };
  return { exporter: { _delegate: { _transport: { _transport: http } } }, timeouts, http };
}

function sendThrough(exporter: object): Send {
  const transport = (exporter as { _delegate: { _transport: { _transport: { send: Send } } } })._delegate._transport
    ._transport;
  return transport.send.bind(transport);
}

describe("limitExportAttempts", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("finds the HTTP transport of the OTLP/HTTP exporters the SDK builds", () => {
    // Pins the fields it follows: a dependency update that moves them fails here, not silently.
    expect(limitExportAttempts(new OTLPTraceExporter({ url: "http://127.0.0.1:9/v1/traces" }))).toBe(true);
    expect(limitExportAttempts(new OTLPLogExporter({ url: "http://127.0.0.1:9/v1/logs" }))).toBe(true);
  });

  it("leaves an exporter of another shape as it is", () => {
    const exporter = { _delegate: { _transport: {} } };
    expect(limitExportAttempts(exporter)).toBe(false);
    expect(exporter).toEqual({ _delegate: { _transport: {} } });
    expect(limitExportAttempts({})).toBe(false);
  });

  it("gives each attempt 3 s at most, and never more than its export has left", async () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(0);
    const { exporter, timeouts, http } = fakeExporter();
    expect(limitExportAttempts(exporter)).toBe(true);
    const send = sendThrough(exporter);
    const body = new Uint8Array([1]);

    await send(body, 10_000); // The first attempt: the export's deadline is 10 s away.
    vi.setSystemTime(4_000);
    await send(body, 7_000); // The retrying transport passes what was left before its backoff.
    vi.setSystemTime(8_500);
    await send(body, 2_800);
    await send(new Uint8Array([2]), 10_000); // Another export has a deadline of its own.

    expect(timeouts).toEqual([EXPORT_ATTEMPT_TIMEOUT_MS, 3_000, 1_500, 3_000]);
    expect(http.shutdown).not.toHaveBeenCalled();
  });

  it("sends nothing once its export's budget is used up", async () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(0);
    const { exporter, timeouts } = fakeExporter();
    limitExportAttempts(exporter);
    const send = sendThrough(exporter);
    const body = new Uint8Array([1]);

    await send(body, 10_000);
    vi.setSystemTime(10_000);
    const answer = await send(body, 1_000);

    // Node would read a timeout of 0 as no timeout at all.
    expect(answer).toMatchObject({ status: "retryable" });
    expect(timeouts).toEqual([3_000]);
  });

  it("passes shutdown on to the HTTP transport", () => {
    const { exporter, http } = fakeExporter();
    limitExportAttempts(exporter);
    (exporter as { _delegate: { _transport: { _transport: { shutdown(): void } } } })._delegate._transport._transport.shutdown();
    expect(http.shutdown).toHaveBeenCalledTimes(1);
  });

  it("keeps the HTTP transport's own import once undici is loaded", async () => {
    // As in an ES module app with OpenTelemetry's HTTP instrumentation, which replaces the CommonJS
    // `request` only: through that one, the app's own metrics would count Struct's requests.
    const http = await import("node:http");
    const replaced = vi.spyOn(http.default, "request");
    const sink = await OtlpSink.start();
    try {
      const exporter = new OTLPTraceExporter({ url: `${sink.endpoint}/v1/traces` });
      limitExportAttempts(exporter);
      await sendThrough(exporter)(new Uint8Array([1]), 1_000);
      expect(sink.to("/v1/traces")).toHaveLength(1);
      expect(replaced).not.toHaveBeenCalled();
    } finally {
      replaced.mockRestore();
      await sink.close();
    }
  });

  it.each([
    ["it sends to https://", { _parameters: { url: "https://ingest.example.com/v1/traces", agentFactory: vi.fn() } }],
    ["its URL has moved", { _parameters: { agentFactory: vi.fn() } }],
    ["its agent factory has moved", { _parameters: { url: "http://127.0.0.1:9/v1/traces" } }],
    ["its parameters have moved", { _parameters: undefined }],
    ["its cache has moved", { _utils: undefined }],
    ["its import has moved", { _loadUtils: undefined }],
  ])("leaves the HTTP transport's own import alone if %s", (_case, fields) => {
    const { exporter, http } = fakeExporter();
    const parameters = { url: "http://127.0.0.1:9/v1/traces", agentFactory: vi.fn() };
    Object.assign(http, { _utils: null, _loadUtils: vi.fn(), _parameters: parameters, ...fields });
    const before = { ...http };
    expect(limitExportAttempts(exporter)).toBe(true);
    expect(http).toEqual(before);
  });
});
