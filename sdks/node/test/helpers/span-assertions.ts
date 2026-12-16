import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
  type ReadableSpan,
} from "@opentelemetry/sdk-trace-base";
import {
  InMemoryLogRecordExporter,
  SimpleLogRecordProcessor,
  type ReadableLogRecord,
} from "@opentelemetry/sdk-logs";
import { StructSDK } from "../../src/core.js";

export interface TestHarness {
  sdk: StructSDK;
  spanExporter: InMemorySpanExporter;
  logExporter: InMemoryLogRecordExporter;
}

/** Create a freshly initialized SDK with in-memory exporters attached. */
export function createTestHarness(
  options: { contentCapture?: import("../../src/content-capture.js").ContentCaptureMode } = {}
): TestHarness {
  const sdk = new StructSDK();
  sdk.init({
    ingestKey: "pk-test",
    serviceName: "test-agent",
    endpoint: "http://localhost:4318",
    contentCapture: options.contentCapture,
  });
  const spanExporter = new InMemorySpanExporter();
  sdk.addSpanProcessor(new SimpleSpanProcessor(spanExporter));
  const logExporter = new InMemoryLogRecordExporter();
  sdk.addLogRecordProcessor(new SimpleLogRecordProcessor({ exporter: logExporter }));
  return { sdk, spanExporter, logExporter };
}

export function findSpan(
  exporter: InMemorySpanExporter,
  nameOrPrefix: string
): ReadableSpan | undefined {
  return exporter
    .getFinishedSpans()
    .find((s) => s.name === nameOrPrefix || s.name.startsWith(nameOrPrefix));
}

export function findSpans(
  exporter: InMemorySpanExporter,
  nameOrPrefix: string
): ReadableSpan[] {
  return exporter
    .getFinishedSpans()
    .filter((s) => s.name === nameOrPrefix || s.name.startsWith(nameOrPrefix));
}

export function getAttr(span: ReadableSpan, key: string): unknown {
  return span.attributes[key];
}

export function findLog(
  exporter: InMemoryLogRecordExporter,
  eventName: string
): ReadableLogRecord | undefined {
  return exporter
    .getFinishedLogRecords()
    .find((l) => l.attributes["event.name"] === eventName);
}

export function findLogs(
  exporter: InMemoryLogRecordExporter,
  eventName: string
): ReadableLogRecord[] {
  return exporter
    .getFinishedLogRecords()
    .filter((l) => l.attributes["event.name"] === eventName);
}

/**
 * Read the structured JSON payload string from a log record.
 *
 * Post the OTel logs "body-flip" convention: the top-level `body` field
 * holds the event-tag string and the structured JSON payload lives on
 * `attributes.body`. Tests should use this helper instead of reading
 * `log.body` directly when they want to parse the payload.
 */
export function getLogBody(log: ReadableLogRecord): string {
  const value = log.attributes["body"];
  if (typeof value !== "string") {
    throw new Error(
      `log record attributes.body is missing or not a string (got: ${typeof value})`
    );
  }
  return value;
}

export function toolCallIds(
  exporter: InMemorySpanExporter,
  prefix = "execute_tool"
): (string | undefined)[] {
  return findSpans(exporter, prefix).map(
    (s) => s.attributes["gen_ai.tool.call.id"] as string | undefined
  );
}
