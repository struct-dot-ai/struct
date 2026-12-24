/**
 * What `struct.shutdown()` still has to send. OpenTelemetry's log processor sends the batches of its
 * last flush one at a time, so thousands of waiting records took as many answers as they had
 * batches. Struct's exporters take them all at once and send them ten requests at a time, several
 * batches to a request (`ExportQueue.drain()`).
 */
import { ExportResultCode, loggingErrorHandler, setGlobalErrorHandler } from "@opentelemetry/core";
import { afterEach, describe, expect, it, vi } from "vitest";

import { StructSDK } from "../src/core.js";
import { EXPORT_QUEUE, limitConcurrentExports, MAX_CONCURRENT_EXPORTS, type ExportQueue } from "../src/exporters.js";
import { decodeLogs, decodeTraces, itemsOf, OtlpSink } from "./helpers/otlp-sink.js";

afterEach(() => {
  vi.useRealTimers();
  setGlobalErrorHandler(loggingErrorHandler());
});

const KIB = 1024;
const logsIn = (requests: { body: Buffer }[]) =>
  requests.map((r) => itemsOf(decodeLogs(r.body)).map((l) => Number(String(l.body).split(" ")[1])));
const spansIn = (requests: { body: Buffer }[]) =>
  requests.map((r) => itemsOf(decodeTraces(r.body)).map((s) => Number(s.name.split(" ")[1])));
const upTo = (count: number) => Array.from({ length: count }, (_, i) => i);
const sorted = (records: number[][]) => records.flat().sort((a, b) => a - b);

const emit = (sdk: StructSDK, records: number[], padding = "") => {
  for (const i of records) sdk.getLogger().emit({ body: `record ${i} ${padding}` });
};

/** An initialized SDK that sends to `sink`, with `count` log records waiting. */
function withLogs(sink: OtlpSink, count: number, padding?: string): StructSDK {
  const sdk = new StructSDK();
  sdk.init({ ingestKey: "pk-test", endpoint: sink.endpoint });
  emit(sdk, upTo(count), padding);
  return sdk;
}

describe("struct.shutdown() with thousands of records waiting", () => {
  it("sends the logs and then the spans, several batches to a request, each record once", async () => {
    const sink = await OtlpSink.start({ then: "ok:0.2" });
    try {
      const sdk = withLogs(sink, 3_000);
      for (const i of upTo(3_000)) sdk.getTracer().startSpan(`span ${i}`).end();

      const started = performance.now();
      await sdk.shutdown(10_000);
      // The logs alone took 30 answers, 6 s, when each batch waited for the one before.
      expect(performance.now() - started).toBeLessThan(3_000);

      const logs = sink.to("/v1/logs");
      const spans = sink.to("/v1/traces");
      expect(sorted(logsIn(logs))).toEqual(upTo(3_000));
      expect(sorted(spansIn(spans))).toEqual(upTo(3_000));
      for (const records of [...logsIn(logs), ...spansIn(spans)]) expect(records).toEqual(sorted([records]));
      expect(logs.length + spans.length).toBeLessThan(20); // 60 batches
      // Until the logs are answered, spans leave as they did before, a batch of 100 at a time.
      const lastLogAnswer = Math.max(...logs.map((r) => r.answeredAt!));
      const finalSpans = spans.filter((r) => spansIn([r])[0]!.length > 100);
      expect(finalSpans.length).toBeGreaterThan(0);
      for (const request of finalSpans) expect(request.at).toBeGreaterThanOrEqual(lastLogAnswer);
    } finally {
      await sink.close();
    }
  });

  it("sends the rest while a batch already on its way is unanswered, and waits for its answer", async () => {
    const sink = await OtlpSink.start();
    try {
      const release = sink.hold("/v1/logs");
      const sdk = withLogs(sink, 100);
      await sink.waitFor("/v1/logs");
      emit(sdk, upTo(300).slice(100));
      let finished = false;
      const shutdown = sdk.shutdown(10_000).then(() => (finished = true));

      await sink.waitFor("/v1/logs", 2);
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(sorted(logsIn(sink.to("/v1/logs")))).toEqual(upTo(300));
      expect(finished).toBe(false);
      release();
      await shutdown;
      expect(sink.to("/v1/logs").every((r) => r.answeredAt !== undefined)).toBe(true);
    } finally {
      await sink.close();
    }
  });

  it("while a flush runs: every record still arrives once", async () => {
    const sink = await OtlpSink.start({ then: "ok:0.05" });
    try {
      const sdk = withLogs(sink, 1_000);
      const flush = sdk.flush(10_000);
      await sdk.shutdown(10_000);
      await flush;
      expect(sorted(logsIn(sink.to("/v1/logs")))).toEqual(upTo(1_000));
    } finally {
      await sink.close();
    }
  });

  it("sends a refused request again, and reports a rejected one, which loses only its own records", async () => {
    const errors: unknown[] = [];
    setGlobalErrorHandler((error) => errors.push(error));
    // A batch of these records is over 100 KiB, so each of the first ten requests holds one.
    const sink = await OtlpSink.start({ actions: ["ok", "503:1", "400"] });
    try {
      const sdk = withLogs(sink, 1_100, "x".repeat(1_100));
      await sdk.shutdown(10_000);

      const answered = logsIn(sink.to("/v1/logs"));
      const [refused, rejected] = [answered[1]!, answered[2]!];
      expect(rejected).toHaveLength(100);
      expect(answered.filter((records) => records[0] === refused[0])).toHaveLength(2);
      expect(sorted(answered.filter((records) => records !== refused))).toEqual(upTo(1_100));
      expect(errors).toHaveLength(1);
    } finally {
      await sink.close();
    }
  });
});

describe("the final send's requests", () => {
  /** An exporter with `batches` of `bytes` each to send at shutdown, whose requests wait for `answer()`. */
  function finalSend(batches: number, bytes: number) {
    const requests: Array<{ size: number; answer: () => void }> = [];
    const exporter = {
      export(body: Uint8Array, done: (result: { code: number }) => void) {
        requests.push({ size: body.length, answer: () => done({ code: ExportResultCode.SUCCESS }) });
      },
      forceFlush: () => Promise.resolve(),
      shutdown: () => Promise.resolve(),
    };
    limitConcurrentExports(exporter as never, () => new Uint8Array(bytes));
    (exporter as unknown as { [EXPORT_QUEUE]: ExportQueue })[EXPORT_QUEUE].drain();
    for (let i = 0; i < batches; i += 1) exporter.export([] as never, () => undefined);
    const finished = exporter.shutdown();
    /** Answers the running requests after `ms`, and returns the sizes of those that follow. */
    const answerAfter = (ms: number): number[] => {
      vi.advanceTimersByTime(ms);
      for (const { answer } of requests.splice(0, requests.length)) answer();
      return requests.map(({ size }) => size);
    };
    return { sizes: () => requests.map(({ size }) => size), answerAfter, finished };
  }
  const ten = (size: number) => Array.from({ length: MAX_CONCURRENT_EXPORTS }, () => size);

  it("double after each answer within a second, from 100 KiB up to 1 MiB", async () => {
    vi.useFakeTimers();
    const { sizes, answerAfter, finished } = finalSend(1_000, 25 * KIB);
    expect(sizes()).toEqual(ten(100 * KIB));
    expect(answerAfter(999)).toEqual(ten(200 * KIB));
    expect(answerAfter(999)).toEqual(ten(400 * KIB));
    expect(answerAfter(999)).toEqual(ten(800 * KIB));
    expect(answerAfter(999)).toEqual(ten(1_000 * KIB));
    expect(answerAfter(999)).toEqual([]);
    await finished;
  });

  it("keep their size after a slower answer, and send a larger batch alone", () => {
    vi.useFakeTimers();
    const slow = finalSend(100, 25 * KIB);
    expect(slow.answerAfter(1_000)).toEqual(ten(100 * KIB));
    const large = finalSend(20, 300 * KIB);
    expect(large.sizes()).toEqual(ten(300 * KIB));
    expect(large.answerAfter(999)).toEqual(ten(300 * KIB));
  });
});
