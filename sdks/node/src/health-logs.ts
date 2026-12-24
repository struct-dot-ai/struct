import type { LogRecordProcessor, ReadableLogRecord } from "@opentelemetry/sdk-logs";
import { EXPORT_ATTEMPT_TIMEOUT_MS } from "./export-attempts.js";
import {
  BATCH_SETTINGS,
  EXPORT_CONNECTIONS,
  ExportConnections,
  encodeHealthLog,
  healthLogTransport,
  type StructTarget,
} from "./exporters.js";
import { DEFAULT_FLUSH_TIMEOUT_MS } from "./flush.js";
import { systemClocks } from "./observations/runtime/freshness.js";
import { HttpFailure, nodeHttp, retryAfterMs, type HttpSend } from "./observations/runtime/http.js";
import {
  SavedSet, append, byteLength, chain, indexOfItem, removeAt, resolved, saved, startTimer, stopTimer,
} from "./observations/runtime/primordials.js";

const RETRY_WINDOW = 60_000;
const MAX_RECORDS = 512;
const MAX_BYTES = 4 * 1024 * 1024;

interface Batch {
  id: number;
  records: Uint8Array[];
  bytes: number;
  due: number;
  deadline?: number;
  backoff: number;
}

export class HealthLogProcessor implements LogRecordProcessor {
  private readonly connections = new ExportConnections();
  readonly [EXPORT_CONNECTIONS] = { close: () => this.close() };
  private readonly transport;
  private readonly queue: Batch[] = [];
  private readonly waits = new SavedSet<() => void>();
  private records = 0;
  private bytes = 0;
  private nextId = 0;
  private timer?: NodeJS.Timeout;
  private active?: AbortController;
  private lastWasRetry = true;
  private closed = false;

  constructor(
    target: StructTarget,
    private readonly send: HttpSend = nodeHttp,
    private readonly now = systemClocks.monotonic
  ) {
    this.transport = healthLogTransport(target, this.connections);
  }

  onEmit(record: ReadableLogRecord): void {
    if (this.closed || this.records >= MAX_RECORDS) return;
    const encoded = encodeHealthLog(record);
    if (!encoded) return;
    const size = byteLength(encoded);
    if (this.bytes + size > MAX_BYTES) return;
    let batch = this.queue[this.queue.length - 1];
    if (!batch || batch.deadline !== undefined || batch.due === 0) {
      batch = {
        id: ++this.nextId, records: [], bytes: 0,
        due: this.now() + BATCH_SETTINGS.scheduledDelayMillis, backoff: 1_000,
      };
      append(this.queue, batch);
    }
    append(batch.records, encoded);
    batch.bytes += size;
    this.bytes += size;
    this.records++;
    if (batch.records.length === BATCH_SETTINGS.maxExportBatchSize) batch.due = 0;
    if (batch.records.length === 1 || batch.due === 0) this.pump();
  }

  private nextBatch(now: number): Batch | undefined {
    let fresh: Batch | undefined;
    let retry: Batch | undefined;
    for (let i = 0; i < this.queue.length; i++) {
      const batch = this.queue[i];
      if (batch.deadline === undefined) fresh ??= batch;
      else if (!retry || batch.due < retry.due) retry = batch;
    }
    if (!fresh || !retry) return fresh ?? retry;
    if (fresh.due <= now && retry.due <= now) return this.lastWasRetry ? fresh : retry;
    return fresh.due < retry.due ? fresh : retry;
  }

  private pump(): void {
    if (this.closed || this.active) return;
    stopTimer(this.timer);
    this.timer = undefined;
    const now = this.now();
    const batch = this.nextBatch(now);
    if (!batch) return;
    const delay = batch.due - now;
    if (delay > 0) {
      this.timer = startTimer(() => this.pump(), delay);
      return;
    }
    const controller = new saved.AbortController();
    this.active = controller;
    this.lastWasRetry = batch.deadline !== undefined;
    const deadline = (batch.deadline ??= now + RETRY_WINDOW);
    const finish = (retryAfter?: number): void => {
      if (this.closed) return;
      this.active = undefined;
      const now = this.now();
      const room = deadline - now - 1_000;
      if (retryAfter !== undefined && room > 0 && retryAfter <= room) {
        const delay = batch.backoff * (0.5 + saved.mathRandom() / 2);
        batch.due = now + saved.min(room, saved.max(retryAfter, delay));
        batch.backoff = saved.min(30_000, batch.backoff * 2);
      } else {
        this.records -= batch.records.length;
        this.bytes -= batch.bytes;
        removeAt(this.queue, indexOfItem(this.queue, batch));
      }
      this.notify();
      this.pump();
    };
    void chain(this.attempt(batch, deadline, controller), finish, () => finish(0));
  }

  private async attempt(batch: Batch, deadline: number, controller: AbortController): Promise<number | undefined> {
    const { url, agentFactory, headers } = this.transport;
    const protocol = saved.apply(saved.urlProtocol, new saved.URL(url), []) as string;
    const agent = await agentFactory(protocol);
    const fields = await headers();
    const remaining = deadline - this.now();
    if (this.closed || remaining <= 0) return;
    try {
      const response = await this.send({
        method: "POST", url, agent, headers: fields,
        body: saved.bufferConcat(batch.records, batch.bytes),
        maxBytes: 64 * 1024,
        timeoutMs: saved.min(EXPORT_ATTEMPT_TIMEOUT_MS, remaining),
        signal: saved.apply(saved.abortControllerSignal, controller, []) as AbortSignal,
      });
      const status = response.status;
      if (status === 429 || status === 502 || status === 503 || status === 504) {
        return retryAfterMs(response.headers["retry-after"], Infinity) ?? 0;
      }
      return;
    } catch (error) {
      if (error instanceof HttpFailure && (error.code === "invalid_request" || error.code === "invalid_url")) return;
      return 0;
    }
  }

  flushWithin(timeoutMs: number): Promise<boolean> {
    if (!this.queue.length) return resolved(true);
    const through = this.nextId;
    const limit = this.now() + timeoutMs;
    for (let i = 0; i < this.queue.length; i++) {
      if (this.queue[i].deadline === undefined) this.queue[i].due = 0;
    }
    return new saved.SafePromise<boolean>((resolve) => {
      const check = () => {
        let dueLater = false;
        for (let i = 0; i < this.queue.length && this.queue[i].id <= through; i++) {
          if (this.queue[i].due <= limit) return;
          dueLater = true;
        }
        stopTimer(timer);
        this.waits.delete(check);
        resolve(!dueLater && !this.closed);
      };
      const timer = startTimer(() => {
        this.waits.delete(check);
        resolve(false);
      }, timeoutMs, { unref: false });
      this.waits.add(check);
      this.pump();
      check();
    });
  }

  private notify(): void {
    const waits = this.waits.items();
    for (let i = 0; i < waits.length; i++) waits[i]();
  }

  forceFlush(): Promise<void> {
    return chain(this.flushWithin(DEFAULT_FLUSH_TIMEOUT_MS), () => undefined);
  }

  close(): void {
    if (this.closed) return;
    this.closed = true;
    stopTimer(this.timer);
    this.queue.length = 0;
    this.notify();
    if (this.active) saved.apply(saved.abortControllerAbort, this.active, []);
    this.connections.close();
  }

  async shutdown(): Promise<void> {
    this.close();
  }
}
