/**
 * A local OTLP/HTTP receiver for the factory tests, and a small protobuf reader for what it gets.
 *
 * `OtlpSink` records each request's path, headers, body and arrival time, and answers from a
 * script: "ok" answers 200, "ok:0.7" answers 200 after 0.7 s, "400" (any three digits) answers
 * that status, "503:9" answers 503 with `Retry-After: 9`, "hang" reads the request and never answers
 * (until `close()`), "reset" destroys the socket, "trickle" answers 200 and then sends a byte
 * every second without ending (until `close()`). `hold(path)` keeps the next answer to `path`
 * until released; `delay(path, ms)` answers each request to `path` after `ms`.
 * `decodeTraces`, `decodeLogs` and `decodeMetrics` read the OTLP request messages by field
 * number (the opentelemetry-proto collector services), enough to check what Struct received.
 */
import { createServer, type IncomingHttpHeaders, type Server, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";

export interface SinkRequest {
  path: string;
  headers: IncomingHttpHeaders;
  body: Buffer;
  at: number;
  /** When the sink answered it, in seconds; unset while it hasn't. */
  answeredAt?: number;
  socketClosedAt?: number;
}

export class OtlpSink {
  readonly requests: SinkRequest[] = [];
  private readonly hung: ServerResponse[] = [];
  private readonly trickling: ServerResponse[] = [];
  private readonly waiters: Array<() => void> = [];
  private readonly holds: Array<{ path: string; released: Promise<void> }> = [];
  private readonly delays = new Map<string, number>();
  /** Trickling responses whose connection has closed. */
  closedTrickles = 0;

  private constructor(
    private readonly server: Server,
    private readonly actions: string[],
    private then: string
  ) {}

  /** Answers later requests with `action` instead. */
  setThen(action: string): void {
    this.then = action;
  }

  /** Ends every trickling response still open, as a completed 200. */
  finishTrickles(): void {
    for (const res of this.trickling.splice(0)) {
      if (!res.writableEnded && !res.destroyed) res.end();
    }
  }

  static async start({ actions = [], then = "ok" }: { actions?: string[]; then?: string } = {}): Promise<OtlpSink> {
    let sink: OtlpSink | undefined;
    const server = createServer((req, res) => {
      const chunks: Buffer[] = [];
      req.on("data", (chunk: Buffer) => chunks.push(chunk));
      req.on("end", () => sink!.receive(req.url ?? "", req.headers, Buffer.concat(chunks), res));
    });
    sink = new OtlpSink(server, [...actions], then);
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    return sink;
  }

  get endpoint(): string {
    return `http://127.0.0.1:${(this.server.address() as AddressInfo).port}`;
  }

  /** Requests to `path` (for example `/v1/traces`), whatever their query string. */
  to(path: string): SinkRequest[] {
    return this.requests.filter((r) => r.path === path || r.path.startsWith(`${path}?`));
  }

  /** Resolves once `count` requests to `path` arrived, or rejects after `timeoutMs`. */
  async waitFor(path: string, count = 1, timeoutMs = 10_000): Promise<SinkRequest[]> {
    const deadline = Date.now() + timeoutMs;
    while (this.to(path).length < count) {
      if (Date.now() > deadline) {
        throw new Error(`expected ${count} request(s) to ${path}, got ${this.to(path).length}`);
      }
      await new Promise<void>((resolve) => {
        this.waiters.push(resolve);
        setTimeout(resolve, 50);
      });
    }
    return this.to(path);
  }

  /** Keeps the answer to the next request to `path` until the returned function is called. */
  hold(path: string): () => void {
    let release: () => void = () => {};
    this.holds.push({ path, released: new Promise<void>((resolve) => (release = resolve)) });
    return () => release();
  }

  /** Answers each request to `path` after `ms`. */
  delay(path: string, ms: number): void {
    this.delays.set(path, ms);
  }

  async close(): Promise<void> {
    for (const res of this.hung) res.destroy();
    this.server.closeAllConnections();
    await new Promise<void>((resolve) => this.server.close(() => resolve()));
  }

  private receive(path: string, headers: IncomingHttpHeaders, body: Buffer, res: ServerResponse): void {
    const request: SinkRequest = { path, headers, body, at: performance.now() / 1000 };
    this.requests.push(request);
    for (const wake of this.waiters.splice(0)) wake();
    const action = this.actions.shift() ?? this.then;
    if (action === "reset" || action === "trickle") {
      res.socket!.once("close", () => { request.socketClosedAt = performance.now() / 1000; });
    }
    if (action === "reset") {
      res.socket!.destroy();
      return;
    }
    if (action === "hang") {
      this.hung.push(res);
      return;
    }
    if (action === "trickle") {
      // Headers now, then a byte every second, never ending: the client's inactivity timeouts
      // never fire, so the export stays open until `close()`.
      res.writeHead(200, { "content-type": "application/x-protobuf" });
      const timer = setInterval(() => res.write(Buffer.from([0])), 1_000);
      res.on("close", () => {
        clearInterval(timer);
        this.closedTrickles += 1;
      });
      this.hung.push(res);
      this.trickling.push(res);
      return;
    }
    // "400" (any three digits) answers that status at once; "503:9" adds `Retry-After: 9`.
    const statusAction = /^(\d{3})(?::(\d+))?$/.exec(action);
    const status = statusAction ? Number(statusAction[1]) : 200;
    const answerHeaders: Record<string, string> = { "content-type": "application/x-protobuf" };
    if (statusAction?.[2] !== undefined) answerHeaders["retry-after"] = statusAction[2];
    const answer = () => {
      if (res.destroyed) return;
      request.answeredAt = performance.now() / 1000;
      res.writeHead(status, answerHeaders);
      res.end();
    };
    // "ok:0.7" answers 200 after 0.7 s; `delay(path, ms)` and `hold(path)` hold it too.
    const scripted = action.startsWith("ok:") ? Number(action.slice(3)) * 1000 : 0;
    const delay = Math.max(scripted, this.delays.get(path) ?? 0);
    const index = this.holds.findIndex((h) => h.path === path);
    if (index < 0 && delay === 0) {
      answer();
      return;
    }
    this.hung.push(res);
    const held = index >= 0 ? this.holds.splice(index, 1)[0]!.released : Promise.resolve();
    void held
      .then(() => (delay > 0 ? new Promise<void>((resolve) => setTimeout(resolve, delay)) : undefined))
      .then(answer);
  }
}

// ── Protobuf wire format ─────────────────────────────────────────────────────

type Field = { field: number; wire: number; value: bigint | Buffer };

function readVarint(buf: Buffer, offset: number): [bigint, number] {
  let result = 0n;
  let shift = 0n;
  for (;;) {
    const byte = buf[offset++]!;
    result |= BigInt(byte & 0x7f) << shift;
    if ((byte & 0x80) === 0) return [result, offset];
    shift += 7n;
  }
}

export function readFields(buf: Buffer): Field[] {
  const fields: Field[] = [];
  let offset = 0;
  while (offset < buf.length) {
    const [key, next] = readVarint(buf, offset);
    offset = next;
    const field = Number(key >> 3n);
    const wire = Number(key & 7n);
    if (wire === 0) {
      const [value, after] = readVarint(buf, offset);
      fields.push({ field, wire, value });
      offset = after;
    } else if (wire === 1) {
      fields.push({ field, wire, value: buf.subarray(offset, offset + 8) });
      offset += 8;
    } else if (wire === 2) {
      const [length, after] = readVarint(buf, offset);
      fields.push({ field, wire, value: buf.subarray(after, after + Number(length)) });
      offset = after + Number(length);
    } else if (wire === 5) {
      fields.push({ field, wire, value: buf.subarray(offset, offset + 4) });
      offset += 4;
    } else {
      throw new Error(`unsupported wire type ${wire}`);
    }
  }
  return fields;
}

function all(buf: Buffer, field: number): Array<bigint | Buffer> {
  return readFields(buf).filter((f) => f.field === field).map((f) => f.value);
}

function messages(buf: Buffer, field: number): Buffer[] {
  return all(buf, field) as Buffer[];
}

function message(buf: Buffer, field: number): Buffer | undefined {
  return messages(buf, field)[0];
}

function str(buf: Buffer | undefined, field: number): string | undefined {
  const value = buf && message(buf, field);
  return value?.toString("utf8");
}

function int(buf: Buffer | undefined, field: number): number | undefined {
  const value = buf && all(buf, field)[0];
  if (value === undefined) return undefined;
  return typeof value === "bigint" ? Number(value) : Number(value.readBigInt64LE(0));
}

export type AttrValue = string | number | boolean | undefined;

/** `AnyValue`: string, bool, int and double; other kinds read as undefined. */
function anyValue(buf: Buffer | undefined): AttrValue {
  if (!buf) return undefined;
  for (const f of readFields(buf)) {
    if (f.field === 1) return (f.value as Buffer).toString("utf8");
    if (f.field === 2) return f.value === 1n;
    if (f.field === 3) return Number(f.value as bigint);
    if (f.field === 4) return (f.value as Buffer).readDoubleLE(0);
  }
  return undefined;
}

/** Repeated `KeyValue` (key 1, value 2) at `field`, as a record. */
function attributes(buf: Buffer, field: number): Record<string, AttrValue> {
  const out: Record<string, AttrValue> = {};
  for (const kv of messages(buf, field)) out[str(kv, 1)!] = anyValue(message(kv, 2));
  return out;
}

export interface ScopeBatch<T> {
  resource: Record<string, AttrValue>;
  scope: string | undefined;
  items: T[];
}

/** Resource-level then scope-level batches of an export request. */
function batches<T>(body: Buffer, read: (item: Buffer) => T): Array<ScopeBatch<T>> {
  const out: Array<ScopeBatch<T>> = [];
  for (const resourceLevel of messages(body, 1)) {
    const resourceMsg = message(resourceLevel, 1);
    const resource = resourceMsg ? attributes(resourceMsg, 1) : {};
    for (const scopeLevel of messages(resourceLevel, 2)) {
      out.push({ resource, scope: str(message(scopeLevel, 1), 1), items: messages(scopeLevel, 2).map(read) });
    }
  }
  return out;
}

export interface DecodedSpanLink {
  traceId: string;
  spanId: string;
  traceState: string;
}

export interface DecodedSpan {
  traceId: string;
  spanId: string;
  /** Empty for a root span. */
  parentSpanId: string;
  traceState: string;
  name: string;
  attributes: Record<string, AttrValue>;
  links: DecodedSpanLink[];
  /** `Status.code`: 0 unset, 1 ok, 2 error. */
  statusCode: number;
}

/** `ExportTraceServiceRequest`. */
export function decodeTraces(body: Buffer): Array<ScopeBatch<DecodedSpan>> {
  return batches(body, (span) => ({
    traceId: message(span, 1)!.toString("hex"),
    spanId: message(span, 2)!.toString("hex"),
    traceState: str(span, 3) ?? "",
    parentSpanId: message(span, 4)?.toString("hex") ?? "",
    name: str(span, 5)!,
    attributes: attributes(span, 9),
    links: messages(span, 13).map((link) => ({
      traceId: message(link, 1)?.toString("hex") ?? "",
      spanId: message(link, 2)?.toString("hex") ?? "",
      traceState: str(link, 3) ?? "",
    })),
    statusCode: int(message(span, 15), 3) ?? 0,
  }));
}

export interface DecodedLog {
  eventName: string | undefined;
  severityText: string | undefined;
  body: AttrValue;
  attributes: Record<string, AttrValue>;
}

/** `ExportLogsServiceRequest`. */
export function decodeLogs(body: Buffer): Array<ScopeBatch<DecodedLog>> {
  return batches(body, logFields);
}

function logFields(record: Buffer): DecodedLog {
  return {
    eventName: str(record, 12),
    severityText: str(record, 3),
    body: anyValue(message(record, 5)),
    attributes: attributes(record, 6),
  };
}

export function correlatedLogs(body: Buffer) {
  return batches(body, (record) => ({
    ...logFields(record),
    time: int(record, 1),
    level: int(record, 2),
    trace: message(record, 9)?.toString("hex"),
    span: message(record, 10)?.toString("hex"),
  }));
}

/** OTLP `AggregationTemporality`: 1 is delta, 2 is cumulative. */
export const OTLP_DELTA = 1;
export const OTLP_CUMULATIVE = 2;

export interface DecodedMetric {
  name: string;
  kind: "gauge" | "sum" | "histogram" | "exponential_histogram" | "other";
  temporality: number | undefined;
  /** Sum values (int or double), or histogram counts. */
  values: number[];
}

/** `ExportMetricsServiceRequest`. */
export function decodeMetrics(body: Buffer): Array<ScopeBatch<DecodedMetric>> {
  return batches(body, (metric) => {
    const name = str(metric, 1)!;
    const sum = message(metric, 7);
    if (sum) {
      const values = messages(sum, 1).map((point) => {
        const asInt = all(point, 6)[0] as Buffer | undefined;
        const asDouble = all(point, 4)[0] as Buffer | undefined;
        return asInt ? Number(asInt.readBigInt64LE(0)) : asDouble ? asDouble.readDoubleLE(0) : NaN;
      });
      return { name, kind: "sum" as const, temporality: int(sum, 2), values };
    }
    const histogram = message(metric, 9);
    if (histogram) {
      const values = messages(histogram, 1).map((point) => Number((all(point, 4)[0] as Buffer).readBigUInt64LE(0)));
      return { name, kind: "histogram" as const, temporality: int(histogram, 2), values };
    }
    if (message(metric, 10)) return { name, kind: "exponential_histogram" as const, temporality: undefined, values: [] };
    if (message(metric, 5)) return { name, kind: "gauge" as const, temporality: undefined, values: [] };
    return { name, kind: "other" as const, temporality: undefined, values: [] };
  });
}

/** Every item of every batch. */
export function itemsOf<T>(decoded: Array<ScopeBatch<T>>): T[] {
  return decoded.flatMap((b) => b.items);
}
