/**
 * How long one export attempt may wait for an answer.
 *
 * OpenTelemetry's OTLP/HTTP exporters retry an attempt that timed out, was refused, or got
 * 429, 502, 503 or 504 (honouring `Retry-After`), while the export's budget lasts: the
 * exporter's `timeoutMillis`, 10 s by default. But the first attempt gets the whole budget,
 * so one request to an ingest replica that never answered used it up and the batch was
 * dropped. Struct passes each attempt at most `EXPORT_ATTEMPT_TIMEOUT_MS` and never more than
 * the export has left: the exporter hands a retry the time that was left before its backoff,
 * which would let the last attempt run past the budget. The HTTP transport applies that
 * timeout as Node's request timeout, which counts inactivity once connected: an attempt that
 * hears nothing for that long ends, while one whose answer trickles in can last longer.
 */

import { peekGlobalState } from "./global-state.js";
import { nodeRequire } from "./node-require.js";
import { httpModule } from "./observations/runtime/node-http.js";
import { untraced } from "./untraced.js";

/** How long an attempt waits without data from ingest. Ingest normally answers in milliseconds. */
export const EXPORT_ATTEMPT_TIMEOUT_MS = 3_000;

/** `ExportResponse` of `@opentelemetry/otlp-exporter-base`. */
type ExportResponse =
  | { status: "success"; data?: Uint8Array }
  | { status: "failure"; error: Error }
  | { status: "retryable"; retryInMillis?: number; error?: Error };

/** `IExporterTransport` of `@opentelemetry/otlp-exporter-base`. */
interface ExporterTransport {
  send(data: Uint8Array, timeoutMillis: number): Promise<ExportResponse>;
  shutdown(): void;
}

/** The HTTP transport, sending each attempt with a timeout of at most
 * `EXPORT_ATTEMPT_TIMEOUT_MS` and no more than its export has left, where the app's dd-trace
 * doesn't trace it (`untraced`). */
class AttemptTimeoutTransport implements ExporterTransport {
  /** Every attempt of one export sends the same body, so the body keys the export's deadline. */
  private readonly _deadlines = new WeakMap<Uint8Array, number>();
  private _closed = false;
  /** Retries waiting for their backoff, each with how to settle it. */
  private readonly _retries = new Map<ReturnType<typeof setTimeout>, (response: ExportResponse) => void>();

  constructor(
    private readonly _transport: ExporterTransport,
    private readonly _debug?: (message: string) => void,
    private readonly _preload = false
  ) {}

  /**
   * From now on no attempt is sent, retries included: each fails at once, not retryable. An
   * attempt on the wire that ends after this (its connection destroyed at shutdown) fails without
   * a retry too, so no retry timer outlives the shutdown.
   */
  close(): void {
    this._closed = true;
    // A retry waiting for its backoff (a 503's Retry-After can be seconds away) would keep the
    // process alive until then: cancel it and settle its export now.
    for (const [timer, settle] of this._retries) {
      clearTimeout(timer);
      settle({ status: "failure", error: new Error("Struct's exporter is shut down") });
    }
    this._retries.clear();
  }

  /**
   * The retrying transport's `retry()`: the same wait, then this transport's `send()`, but a
   * wait `close()` can cancel. Retries before the close are unchanged.
   */
  retry(data: Uint8Array, timeoutMillis: number, inMillis: number): Promise<ExportResponse> {
    return new Promise((resolve, reject) => {
      if (this._closed) {
        resolve({ status: "failure", error: new Error("Struct's exporter is shut down") });
        return;
      }
      const timer = setTimeout(() => {
        this._retries.delete(timer);
        this.send(data, timeoutMillis).then(resolve, reject);
      }, inMillis);
      if (this._preload) timer.unref();
      this._retries.set(timer, resolve);
    });
  }

  send(data: Uint8Array, timeoutMillis: number): Promise<ExportResponse> {
    if (this._closed) {
      return Promise.resolve({ status: "failure", error: new Error("Struct's exporter is shut down") });
    }
    const now = Date.now();
    let deadline = this._deadlines.get(data);
    if (deadline === undefined) {
      // The first attempt gets the whole budget, as the retrying transport counts it.
      deadline = now + timeoutMillis;
      this._deadlines.set(data, deadline);
    }
    const left = deadline - now;
    if (left <= 0) {
      // Node reads a timeout of 0 as none, so an attempt with nothing left is not sent.
      return Promise.resolve({ status: "retryable", error: new Error("Export budget used up") });
    }
    return untraced(() => this._transport.send(data, Math.min(EXPORT_ATTEMPT_TIMEOUT_MS, left)), this._debug).then((response) =>
      this._closed && response.status === "retryable"
        ? { status: "failure" as const, error: response.error ?? new Error("Struct's exporter is shut down") }
        : response
    );
  }

  shutdown(): void {
    this._transport.shutdown();
  }
}

/** What the HTTP transport sends with, and the fields it keeps that in (0.220 to 0.222). */
type HttpUtils = { agent: unknown; request: unknown };
interface HttpTransport {
  _utils?: HttpUtils | null;
  _loadUtils?: () => Promise<HttpUtils>;
  _parameters?: { url?: unknown; agentFactory?: unknown };
}

/**
 * Keeps the first send to an `http://` URL from loading undici, Node's web client, which holds the
 * app up for tens of milliseconds. The transport takes `request` from `import("http")`, and on
 * Node 22 and later that reads three exports that load undici. `httpModule` has the same `request`
 * and reads none of them. It is still taken at the first send, so tracing libraries can replace it
 * before then.
 *
 * The transport keeps its own import on a Node without those exports, if an update moved its
 * fields, and once undici is loaded. The import is quick then, and its `request` can be another
 * one: it is what the app's first ES module import of `http` found, and OpenTelemetry may have
 * replaced only the CommonJS one since. With that one, the app's own metrics would count Struct's
 * requests.
 */
function sendWithoutUndici(transport: HttpTransport): void {
  const load = transport._loadUtils;
  const { url, agentFactory } = transport._parameters ?? {};
  if (!("WebSocket" in httpModule) || typeof url !== "string" || !url.startsWith("http:")) return;
  if (transport._utils !== null || typeof load !== "function" || typeof agentFactory !== "function") return;
  transport._loadUtils = async () => {
    const { moduleLoadList } = process as { moduleLoadList?: string[] };
    if (transport._utils === null && moduleLoadList?.some((name) => name.includes("/undici/")) === false) {
      // If the app loaded `http` before Struct's preload, this load starts tracing it, as the import did.
      if (peekGlobalState()?.register?.esmHook) nodeRequire("node:http");
      transport._utils = { agent: await agentFactory("http:"), request: httpModule.request };
    }
    return load.call(transport);
  };
}

/**
 * Puts `AttemptTimeoutTransport` beneath the exporter's retries, and says whether it could.
 *
 * `@opentelemetry/otlp-exporter-base` gives an OTLP/HTTP exporter no way to take a transport,
 * so this follows its fields (0.220): exporter → `_delegate` (the export delegate) →
 * `_transport` (the retrying transport) → `_transport` (the HTTP transport). Without them the
 * exporter keeps OpenTelemetry's own timing.
 */
export function limitExportAttempts(exporter: object, debug?: (message: string) => void, preload = false): boolean {
  const retrying = (exporter as { _delegate?: { _transport?: { _transport?: unknown } } })._delegate
    ?._transport;
  const http = retrying?._transport as Partial<ExporterTransport> | undefined;
  if (!retrying || typeof http?.send !== "function" || typeof http.shutdown !== "function") {
    return false;
  }
  const attempts = new AttemptTimeoutTransport(http as ExporterTransport, debug, preload);
  retrying._transport = attempts;
  // Its backoff waits go through `attempts`, so closing them cancels a scheduled retry.
  if (typeof (retrying as { retry?: unknown }).retry === "function") {
    (retrying as { retry: AttemptTimeoutTransport["retry"] }).retry = (data, timeoutMillis, inMillis) =>
      attempts.retry(data, timeoutMillis, inMillis);
  }
  sendWithoutUndici(http as HttpTransport);
  return true;
}

/**
 * Stops every later attempt of `exporter`, retries of exports already running included, when
 * `limitExportAttempts` put its transport beneath the retries. Says whether it could. An attempt
 * already on the wire keeps its inactivity timeout and may last longer if data keeps arriving,
 * until its connection is destroyed (`ExportConnections`); it then ends without a retry.
 */
export function closeExportAttempts(exporter: object): boolean {
  const transport = (exporter as { _delegate?: { _transport?: { _transport?: unknown } } })._delegate
    ?._transport?._transport;
  if (!(transport instanceof AttemptTimeoutTransport)) return false;
  transport.close();
  return true;
}
