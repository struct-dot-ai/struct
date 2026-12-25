import { subscribe, unsubscribe } from "node:diagnostics_channel";
import type { ClientRequest } from "node:http";
import { trace } from "@opentelemetry/api";
import type { LogRecord } from "@opentelemetry/api-logs";
import { LoggerProvider } from "@opentelemetry/sdk-logs";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { StructSDK, structLogRecordProcessor } from "../src/index.js";
import { Health, type HealthLogger } from "../src/observations/runtime/health.js";
import { decodeLogs, itemsOf, OtlpSink } from "./helpers/otlp-sink.js";

const settings = { ingestKey: "local", instrumentations: false, observations: false, consoleCapture: true } as const;
const instances: StructSDK[] = [];
const initial = Object.getOwnPropertyDescriptors(console);
let sink: OtlpSink;

function open(loggerProvider?: Parameters<StructSDK["init"]>[0]["loggerProvider"]) {
  const instance = new StructSDK();
  instances.push(instance);
  instance.init({ ...settings, endpoint: sink.endpoint, loggerProvider });
  return instance;
}

beforeEach(async () => { sink = await OtlpSink.start(); });
afterEach(async () => {
  for (const instance of instances.splice(0)) await instance.shutdown();
  Object.defineProperties(console, initial);
  await sink.close();
});

it("does not let a third logger bypass two competing app filters", async () => {
  const printed = vi.fn();
  console.log = printed;
  const emit = vi.fn();
  const getLogger = () => ({ emit, enabled: () => true });
  const a = open({ getLogger });
  console.log("first");
  const b = open({ getLogger });
  expect(console.log).toBe(printed);
  const other = open();
  console.log("local only");
  await b.shutdown();
  const another = open();
  console.log("still local");
  await other.shutdown();
  await another.shutdown();
  expect(sink.to("/v1/logs")).toHaveLength(0);
  expect(emit).toHaveBeenCalledTimes(1);
  expect(printed.mock.calls).toEqual([["first"], ["local only"], ["still local"]]);
  await a.shutdown();
  const fresh = open();
  console.log("allowed");
  await fresh.shutdown();
  expect(sink.to("/v1/logs").flatMap(r => itemsOf(decodeLogs(r.body)).map(log => log.body))).toEqual(["allowed"]);
});

it("passes arguments and outcomes through and ignores synchronous and asynchronous reentry", async () => {
  const failure = new Error("application error");
  const receiver = {};
  const token = {};
  const cyclic: unknown[] = [];
  cyclic.push(cyclic);
  const hostile = new Proxy({}, { get() { throw failure; } });
  const local = vi.fn(function(this: unknown, ...args: unknown[]) {
    if (args[0] === hostile) throw failure;
    return token;
  });
  console.info = local;
  const emit = vi.fn((record: LogRecord) => {
    if (record.body === "work") {
      console.info("diagnostic");
      queueMicrotask(() => console.info("later"));
      throw new Error("logger unavailable");
    }
  });
  const provider = { getLogger: () => ({ emit, enabled: () => true }) };
  const first = open(provider);
  const current = console.info;
  open(provider);
  expect(console.info).toBe(current);
  expect(current.call(receiver, "work", cyclic, hostile)).toBe(token);
  expect(local.mock.contexts[0]).toBe(receiver);
  expect(local.mock.calls[0]?.[1]).toBe(cyclic);
  expect(local.mock.calls[0]?.[2]).toBe(hostile);
  let thrown;
  try { console.info(hostile); } catch (error) { thrown = error; }
  expect(thrown).toBe(failure);
  await Promise.resolve();
  expect(local).toHaveBeenCalledTimes(4);
  expect(emit.mock.calls.map(([record]) => record.body)).toEqual(["work", undefined]);
  const replacement = vi.fn();
  console.info = replacement;
  await first.shutdown();
  expect(console.info).toBe(replacement);
  current("old wrapper");
  expect(emit).toHaveBeenCalledTimes(2);
});

it("does not read accessors or partially wrap the console when one method is unavailable", () => {
  const getter = vi.fn(() => { throw new Error("unavailable"); });
  Object.defineProperty(console, "warn", { configurable: true, get: getter });
  open();
  expect(console.log).toBe(initial.log.value);
  expect(getter).not.toHaveBeenCalled();
});

it("uses only the selected logger's text and field filters, without taking its lifecycle", async () => {
  const local = vi.fn();
  console.log = local;
  const exporter = structLogRecordProcessor({ ...settings, endpoint: sink.endpoint });
  const shutdown = vi.fn(() => exporter.shutdown());
  const forceFlush = vi.fn(() => exporter.forceFlush());
  const loggerProvider = new LoggerProvider({ processors: [{
    onEmit(log, context) {
      log.body = String(log.body).replace(/item=\S+/, "item=filtered");
      delete log.attributes["user.id"];
      exporter.onEmit(log, context);
    },
    shutdown, forceFlush,
  }] });
  try {
    const sdk = open(loggerProvider);
    console.log("item=example-value");
    loggerProvider.getLogger("app").emit({ body: "ordinary", attributes: { "user.id": "example-id" } });
    await sdk.shutdown();
    expect(console.log).toBe(local);
    expect(local).toHaveBeenCalledWith("item=example-value");
    expect(shutdown).not.toHaveBeenCalled();
    expect(forceFlush).not.toHaveBeenCalled();
    await loggerProvider.forceFlush();
    const posts = sink.to("/v1/logs");
    expect(posts.flatMap(r => itemsOf(decodeLogs(r.body)).map(log => log.body))).toEqual(["item=filtered", "ordinary"]);
    expect(Buffer.concat(posts.map(r => r.body)).toString()).not.toMatch(/example-value|example-id/);
  } finally {
    await loggerProvider.shutdown();
  }
});

it("keeps lines printed by health sends, retries, flushes and cutoffs out of the app's logs", async () => {
  const printed = vi.fn();
  console.info = printed;
  const emit = vi.fn();
  open({ getLogger: () => ({ emit, enabled: () => true }) });
  const sender = new StructSDK();
  instances.push(sender);
  sender.init({ ...settings, consoleCapture: false, endpoint: sink.endpoint });
  const health = new Health(() => (sender as unknown as { _healthLogger(): HealthLogger })._healthLogger());
  let stage = "send";
  const requested = (message: unknown) => {
    const at = stage;
    console.info(at);
    (message as { request: ClientRequest }).request.once("error", () => console.info(at + " cut off"));
  };
  subscribe("http.client.request.start", requested);
  try {
    sink.setThen("503:1");
    health.report("configuration", "http_503", "configuration_unavailable");
    health.collect();
    await sink.waitFor("/v1/logs");
    stage = "retry";
    sink.setThen("ok");
    await sink.waitFor("/v1/logs", 2);
    await sender.flush();
    stage = "flush";
    sink.setThen("hang");
    health.recover("configuration");
    health.collect();
    await sender.flush(100);
    await sink.waitFor("/v1/logs", 3);
    await sender.shutdown(50);
    await vi.waitFor(() => expect(printed).toHaveBeenCalledWith("flush cut off"));
    console.info("app line");
  } finally {
    unsubscribe("http.client.request.start", requested);
  }
  expect(printed.mock.calls.flat()).toEqual(["send", "retry", "flush", "flush cut off", "app line"]);
  expect(emit.mock.calls.map(([record]) => record.body)).toEqual(["app line"]);
});

it("does not invent a log route when only a tracer is supplied", async () => {
  const sdk = new StructSDK();
  instances.push(sdk);
  sdk.init({ ...settings, endpoint: sink.endpoint, tracerProvider: trace.getTracerProvider() });
  expect(console.log).toBe(initial.log.value);
  await sdk.shutdown();
  expect(sink.to("/v1/logs")).toHaveLength(0);
});

it("bounds message text without stringifying values or leaking the SDK's own warnings", async () => {
  const terminal = vi.fn();
  console.warn = terminal;
  const sdk = open();
  const boundary = "🚲".repeat(512);
  console.warn(boundary);
  console.warn(boundary + "!");
  console.warn({ toString: () => "not message text" }, "later");
  sdk.init({ ...settings, endpoint: sink.endpoint });
  await sdk.shutdown();
  expect(terminal).toHaveBeenCalledTimes(4);
  expect(sink.to("/v1/logs").flatMap(r => itemsOf(decodeLogs(r.body)).map(l => l.body))).toEqual([
    boundary, "[console message omitted: too long]", undefined,
  ]);
});
