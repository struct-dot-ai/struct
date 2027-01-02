/**
 * Struct as one destination in an app's own OpenTelemetry setup.
 *
 * `structSpanProcessor()`, `structLogRecordProcessor()` and `structMetricReader()` go into the
 * app's `NodeSDK`, `registerOTel()` from `@vercel/otel`, or another vendor's setup. The app's
 * providers call them; Struct registers no global provider, context manager or propagator, and
 * adds no exit hook: the app's setup flushes and shuts them down.
 *
 * Their exporters come from `exporters.ts`, built with explicit settings so the app's
 * `OTEL_EXPORTER_OTLP_*` never reach Struct.
 *
 * The returned objects use only the public processor and reader interfaces, with no
 * `instanceof` checks, so a host provider from another copy or major of OpenTelemetry JS
 * (2 or 3, or one bundled into `@vercel/otel`) accepts them.
 */
import { TraceFlags, type Context } from "@opentelemetry/api";
import {
  BatchLogRecordProcessor,
  type LogRecordProcessor,
  type SdkLogRecord,
} from "@opentelemetry/sdk-logs";
import { ExportResultCode } from "@opentelemetry/core";
import type {
  CollectionResult,
  MetricReader,
  ResourceMetrics,
  ScopeMetrics,
} from "@opentelemetry/sdk-metrics";
import {
  BatchSpanProcessor,
  type ReadableSpan,
  type Span,
  type SpanProcessor,
} from "@opentelemetry/sdk-trace-base";

import {
  DEFAULT_ENDPOINT,
  defaultInternalLogger,
  firstFailureLogged,
  reportSuppressed,
  safe,
  type InternalLogger,
} from "./core.js";
import { closeExportAttempts } from "./export-attempts.js";
import {
  BATCH_SETTINGS,
  buildLogExporter,
  buildMetricExporter,
  buildSpanExporter,
  currentBatchExportTimeoutMs,
  EXPORT_CONNECTIONS,
  EXPORT_QUEUE,
  normalizeExportIdentity,
  sameExportIdentity,
  STRUCT_IDENTITY_SLOT,
  type ExportConnections,
  type ExportIdentitySlot,
  type ExportQueue,
  type IdentityBindStatus,
  type StructExportIdentity,
  type StructTarget,
} from "./exporters.js";
import { registerFlushable, requestEndFlushCap, scheduleRequestFlush, waitAtMost } from "./flush.js";
import { ownWorkIn } from "./own-work.js";
import otel from "./otel-bindings.cjs";

/** Options for `structSpanProcessor()`, `structLogRecordProcessor()` and `structMetricReader()`. */
export interface StructExporterOptions {
  /**
   * The workspace's ingest key, sent as `x-struct-ingest-key`. Defaults to the
   * `STRUCT_INGEST_KEY` environment variable. Without one, the factory returns a processor or
   * reader that does nothing, and logs one warning.
   */
  ingestKey?: string;
  /**
   * Struct's ingest URL, as in `struct.init()`. Defaults to the `STRUCT_INGEST_URL`
   * environment variable, then `https://ingest.struct.ai`. Trailing slashes are removed.
   */
  endpoint?: string;
  /**
   * Service name (`service.name`) written on Struct's exported copy of the resource.
   * Defaults to `serviceName` passed to `struct.init()` with supplied providers, else
   * preserves the host provider's `Resource`. Never mutates the host's `Resource`.
   */
  serviceName?: string;
  /**
   * Service version (`service.version`) written on Struct's exported copy of the resource.
   * Defaults to `serviceVersion` passed to `struct.init()` with supplied providers, else
   * preserves the host provider's `Resource`. Never mutates the host's `Resource`.
   */
  serviceVersion?: string;
  /**
   * Deployment environment (`deployment.environment.name` and `deployment.environment`)
   * written on Struct's exported copy of the resource. Defaults to `environment` passed to
   * `struct.init()` with supplied providers, else preserves the host provider's `Resource`.
   * Never mutates the host's `Resource`.
   */
  environment?: string;
}

/**
 * Matches a meter name (`InstrumentationScope.name`) or instrument name (`MetricDescriptor.name`).
 * String patterns match the full name and support `*` (zero or more characters) and `?` (one
 * character) wildcards; all other punctuation (including `.`) is literal. `RegExp` patterns test
 * the name directly (with stateful `g`/`y` flags stripped).
 */
export type MetricNamePattern = string | RegExp;

/**
 * One allowlist rule for `structMetricReader({ allow })`.
 * When both `meters` and `instruments` are provided, a metric must match both; omit either field
 * to match any value for it. An empty rule (`{}`) matches nothing.
 */
export interface StructMetricAllowRule {
  meters?: readonly MetricNamePattern[];
  instruments?: readonly MetricNamePattern[];
}

/** Options for `structMetricReader()`. */
export interface StructMetricReaderOptions extends StructExporterOptions {
  /**
   * Allowlist of metrics to export to Struct. Omit to export every metric from the app's
   * `MeterProvider`.
   *
   * Pass a single `{ meters?, instruments? }` rule or an array of rules (a metric is exported
   * if it matches any rule). An empty allowlist (`[]`, `{}`, or empty `meters`/`instruments`)
   * exports nothing. Other `MetricReader`s on the same `MeterProvider` are unaffected.
   */
  allow?: StructMetricAllowRule | readonly StructMetricAllowRule[];
}

/**
 * Batching for spans and log records: `init()`'s settings, plus an explicit 30 s per export call
 * (`BATCH_EXPORT_TIMEOUT_MS`) so the host's `OTEL_BSP_EXPORT_TIMEOUT` / `OTEL_BLRP_EXPORT_TIMEOUT`
 * don't apply.
 */
const batchOptions = () => ({ ...BATCH_SETTINGS, exportTimeoutMillis: currentBatchExportTimeoutMs() });

/** The metric reader exports every 60 s, each export bounded by 30 s, as Python's. */
export const METRIC_EXPORT_INTERVAL_MS = 60_000;
export const METRIC_EXPORT_TIMEOUT_MS = 30_000;

const logger: InternalLogger = defaultInternalLogger;

/**
 * Where to export, from the options, else `STRUCT_INGEST_KEY` and `STRUCT_INGEST_URL`. Returns
 * nothing, after one warning, when the key is missing or the URL is not an http(s) URL.
 */
export function resolveTarget(
  options: StructExporterOptions | undefined,
  factory: string
): StructTarget | undefined {
  const given: StructExporterOptions = typeof options === "object" && options !== null ? options : {};
  const ingestKey = given.ingestKey ?? process.env.STRUCT_INGEST_KEY;
  if (typeof ingestKey !== "string" || ingestKey.trim() === "") {
    warn(`${factory}() is off: no ingest key (pass ingestKey or set STRUCT_INGEST_KEY)`);
    return undefined;
  }
  const rawEndpoint = given.endpoint ?? process.env.STRUCT_INGEST_URL ?? DEFAULT_ENDPOINT;
  const endpoint = typeof rawEndpoint === "string" ? rawEndpoint.replace(/\/+$/, "") : "";
  let protocol: string | undefined;
  try {
    protocol = new URL(endpoint).protocol;
  } catch {
    protocol = undefined;
  }
  if (protocol !== "http:" && protocol !== "https:") {
    warn(`${factory}() is off: endpoint ${JSON.stringify(rawEndpoint)} is not an http(s) URL`);
    return undefined;
  }
  return { endpoint, ingestKey };
}

function warn(message: string): void {
  try {
    logger.warn(message);
  } catch {
    /* a host's throwing console must not reach its OpenTelemetry setup */
  }
}

/**
 * How long one `forceFlush()` or `shutdown()` of a Struct component may take.
 * OpenTelemetry's batch log processor and periodic reader wait for the host resource's async
 * attributes outside their export timeouts, and a host's `NodeSDK.shutdown()` has no timeout of
 * its own, so a detector that never settles would otherwise hold the app's shutdown forever.
 */
export const FLUSH_TIMEOUT_MS = 30_000;
let flushTimeoutMs = FLUSH_TIMEOUT_MS;

/** Test-only: shorten `FLUSH_TIMEOUT_MS`. Not exported from the package. */
export function setFlushTimeoutForTests(ms: number = FLUSH_TIMEOUT_MS): void {
  flushTimeoutMs = ms;
}

/**
 * Resolves when `run`'s promise settles, whatever it does (a failure is logged like `safe()`),
 * or after `flushTimeoutMs` at the latest, calling `onExpire` then. The
 * work keeps running past the deadline; its later failure is still caught, never left unhandled,
 * and logged at debug only (after a shutdown deadline, Struct's own closed exporter refuses it).
 */
function bounded(
  run: (() => Promise<void>) | undefined,
  site: string,
  onExpire?: () => void
): Promise<void> {
  if (!run) return Promise.resolve();
  let expired = false;
  const work = Promise.resolve()
    .then(run)
    .then(
      () => undefined,
      (err: unknown) => {
        if (!expired) {
          reportSuppressed(err, site, logger);
          return;
        }
        try {
          logger.debug(`Struct SDK ${site} failed after its deadline`, err);
        } catch {
          /* never into the host */
        }
      }
    );
  return new Promise<void>((resolve) => {
    const timer = setTimeout(() => {
      expired = true;
      try {
        onExpire?.();
      } catch {
        /* never into the host */
      }
      try {
        logger.debug(`Struct SDK ${site} did not finish within ${flushTimeoutMs}ms`);
      } catch {
        /* never into the host */
      }
      resolve();
    }, flushTimeoutMs);
    // The deadline alone must not keep the app's process alive.
    timer.unref?.();
    void work.then(() => {
      clearTimeout(timer);
      resolve();
    });
  });
}

/**
 * One flush at a time for one component, so repeated flushes never pile up waits on the same
 * work. A caller while a flush runs shares one follow-up flush, which runs after it
 * and so includes what the caller recorded; that caller's wait is bounded from when it called.
 * Once a running flush has passed its deadline (a resource that never settles), callers return
 * at once instead of waiting on the same stuck work again.
 */
class SingleFlight {
  private _running:
    | { done: boolean; expired: boolean; waited: Promise<void>; finished: Promise<void> }
    | undefined;
  /** The one follow-up every caller during a running flush shares: it starts when that
   * flush's work has actually finished, never at its deadline, so stuck work never has more
   * than one flush and one follow-up waiting on it. */
  private _followUp: Promise<void> | undefined;

  constructor(private readonly _site: string) {}

  /** Whether a flush is still running. */
  get running(): boolean {
    return this._running !== undefined && !this._running.done;
  }

  /**
   * For shutdown: wait for the running flush and its follow-up to actually finish, past their
   * deadlines if need be, then run `work` once more. Unbounded; the caller bounds it.
   */
  drain(work: () => Promise<void>): Promise<void> {
    return this.idle().then(() => this._start(work).finished);
  }

  /** Resolves when the running flush and its follow-up, if any, have actually finished. */
  idle(): Promise<void> {
    const running = this._running;
    if (running === undefined || running.done) return Promise.resolve();
    return this._followUp ?? running.finished;
  }

  run(work: () => Promise<void>): Promise<void> {
    const running = this._running;
    if (running !== undefined && !running.done) {
      if (running.expired) return Promise.resolve();
      if (this._followUp === undefined) {
        this._followUp = running.finished.then(() => {
          this._followUp = undefined;
          return this._start(work).finished;
        });
      }
      const followUp = this._followUp;
      // Each caller's wait is bounded from its own call.
      return bounded(() => followUp, this._site);
    }
    return this._start(work).waited;
  }

  private _start(work: () => Promise<void>): { waited: Promise<void>; finished: Promise<void> } {
    let finish!: () => void;
    const flight = {
      done: false,
      expired: false,
      waited: Promise.resolve(),
      finished: new Promise<void>((resolve) => {
        finish = resolve;
      }),
    };
    this._running = flight;
    flight.waited = bounded(
      async () => {
        try {
          await work();
        } finally {
          flight.done = true;
          if (this._running === flight) this._running = undefined;
          finish();
        }
      },
      this._site,
      () => {
        flight.expired = true;
      }
    );
    return flight;
  }
}

/**
 * Makes `exporter.export` refuse every batch once the returned function runs, and stops every
 * later attempt beneath the exporter's retries (`closeExportAttempts`), so work a timed-out
 * shutdown left behind never sends after the app's shutdown has finished; batches still waiting
 * for an export slot (`limitConcurrentExports`) fail at once, and the exporter's own connections
 * are destroyed (`ExportConnections`). The exporter is Struct's own object.
 */
export function closeableExports(exporter: {
  export(items: never, resultCallback: (result: { code: number; error?: Error }) => void): void;
}): () => void {
  const send = exporter.export.bind(exporter);
  let closed = false;
  exporter.export = (items, resultCallback) => {
    if (closed) {
      resultCallback({ code: ExportResultCode.FAILED, error: new Error("Struct's exporter is shut down") });
      return;
    }
    send(items, resultCallback);
  };
  return () => {
    closed = true;
    const own = exporter as { [EXPORT_QUEUE]?: ExportQueue; [EXPORT_CONNECTIONS]?: ExportConnections };
    own[EXPORT_QUEUE]?.failWaiting();
    closeExportAttempts(exporter);
    // A response that never ends would otherwise hold a socket, and the process, open.
    own[EXPORT_CONNECTIONS]?.close();
  };
}

/**
 * Most spans, or log records, one component holds while their resource's async attributes are
 * pending; later ones are dropped, with one warning.
 */
export const MAX_PENDING_RESOURCE_ITEMS = 10_000;
let maxPendingResourceItems = MAX_PENDING_RESOURCE_ITEMS;

/** Test-only: lower `MAX_PENDING_RESOURCE_ITEMS`. Not exported from the package. */
export function setPendingResourceLimitForTests(limit: number = MAX_PENDING_RESOURCE_ITEMS): void {
  maxPendingResourceItems = limit;
}

interface AsyncResource {
  asyncAttributesPending?: boolean;
  waitForAsyncAttributes?: () => Promise<void>;
}

/**
 * One observer per pending resource, shared by every gate holding items for it. A gate subscribes
 * and, when it closes, unsubscribes: the host's pending promise then holds only this small entry,
 * never a closed processor, however many providers come and go against one resource that never
 * settles.
 */
const resourceObservers = new WeakMap<AsyncResource, Set<() => void>>();

function observeResource(resource: AsyncResource, onSettled: () => void): () => void {
  let subscribers = resourceObservers.get(resource);
  if (subscribers === undefined) {
    const created = new Set<() => void>();
    subscribers = created;
    resourceObservers.set(resource, created);
    const notify = () => {
      resourceObservers.delete(resource);
      const pending = [...created];
      created.clear();
      for (const subscriber of pending) safe(subscriber, "otel.resource_gate.settled", logger);
    };
    const wait = resource.waitForAsyncAttributes!.bind(resource);
    void Promise.resolve().then(wait).then(notify, notify);
  }
  const own = subscribers;
  own.add(onSettled);
  return () => {
    own.delete(onSettled);
  };
}

/** A flush or shutdown waiting for some held resources: woken when the last has settled. */
interface ResourceWaiter {
  remaining: number;
  wake: () => void;
}

/**
 * Holds spans or log records whose resource still has async attributes pending, so
 * OpenTelemetry's batch processors only ever see settled resources. Those processors take a batch
 * off their queue and wait for its resource with the batch attached, beyond `maxQueueSize` and,
 * for logs, beyond the export timeout: with a resource that never settles, every batch would
 * stay in memory. Here one observer per resource waits, at most `maxPendingResourceItems` are
 * held across resources, and items over that are dropped, not kept. When a resource settles,
 * its items go to the batch processor in order, `afterRelease` drains it, and the flushes waiting
 * on that resource count it done. A flush that stops waiting detaches, so flushes against a
 * resource that never settles leave nothing behind.
 */
class ResourceGate<T extends { resource?: unknown }> {
  private readonly _held = new Map<
    AsyncResource,
    { items: T[]; waiters: Set<ResourceWaiter>; unsubscribe: () => void }
  >();
  private _count = 0;
  private _closed = false;

  constructor(
    private readonly _release: (item: T) => void,
    private readonly _site: string,
    private readonly _afterRelease: () => Promise<void>
  ) {}

  /** The number of items held now. */
  get held(): number {
    return this._count;
  }

  /** The number of resources with items held now. */
  get resources(): number {
    return this._held.size;
  }

  /** Flushes waiting on held resources, counted once per resource (for tests). */
  get watchers(): number {
    let count = 0;
    for (const entry of this._held.values()) count += entry.waiters.size;
    return count;
  }

  /** Passes `item` on now when its resource is settled; otherwise holds or drops it. */
  offer(item: T): void {
    const resource = item.resource as AsyncResource | undefined;
    if (
      typeof resource !== "object" ||
      resource === null ||
      resource.asyncAttributesPending !== true ||
      typeof resource.waitForAsyncAttributes !== "function"
    ) {
      this._release(item);
      return;
    }
    if (this._closed) return;
    if (this._count >= maxPendingResourceItems) {
      warnOnce(
        `${this._site}.resource_pending_dropped`,
        `Struct's ${this._site} dropped telemetry: more than ${maxPendingResourceItems} items are waiting for the app's resource attributes to settle`
      );
      return;
    }
    let entry = this._held.get(resource);
    if (entry === undefined) {
      entry = { items: [], waiters: new Set(), unsubscribe: observeResource(resource, () => this._settle(resource)) };
      this._held.set(resource, entry);
    }
    entry.items.push(item);
    this._count += 1;
  }

  /**
   * Waits for every resource held now to settle and its items to be drained; `detach()` stops
   * waiting and leaves nothing attached to those resources.
   */
  watch(): { done: Promise<void>; detach: () => void } {
    const entries = [...this._held.values()];
    if (entries.length === 0) return { done: Promise.resolve(), detach: () => undefined };
    let wake!: () => void;
    const done = new Promise<void>((resolve) => {
      wake = resolve;
    });
    const waiter: ResourceWaiter = { remaining: entries.length, wake };
    for (const entry of entries) entry.waiters.add(waiter);
    return {
      done,
      detach: () => {
        for (const entry of entries) entry.waiters.delete(waiter);
      },
    };
  }

  /** Drops what is held, waking every waiter; later items with pending resources are dropped too. */
  close(): void {
    this._closed = true;
    for (const entry of this._held.values()) {
      entry.unsubscribe();
      wakeAll(entry.waiters);
    }
    this._held.clear();
    this._count = 0;
  }

  private _settle(resource: AsyncResource): void {
    const entry = this._held.get(resource);
    if (entry === undefined) return;
    this._held.delete(resource);
    this._count -= entry.items.length;
    if (this._closed) {
      wakeAll(entry.waiters);
      return;
    }
    for (const item of entry.items) safe(() => this._release(item), `${this._site}.release`, logger);
    // Passed on: the batch processor holds them now, within its own queue limit.
    entry.items.length = 0;
    void Promise.resolve()
      .then(this._afterRelease)
      .catch((err: unknown) => debugSuppressed(`${this._site}.after_release`, err))
      .then(() => wakeAll(entry.waiters));
  }
}

function wakeAll(waiters: Set<ResourceWaiter>): void {
  for (const waiter of waiters) {
    waiter.remaining -= 1;
    if (waiter.remaining === 0) waiter.wake();
  }
  waiters.clear();
}

/** An export failure OpenTelemetry already reports through `diag`: logged at debug only. */
function debugSuppressed(site: string, err: unknown): void {
  try {
    logger.debug(`Struct SDK ${site} failed`, err);
  } catch {
    /* never into the host */
  }
}

/** Runs a component's `closeExports`, if it has one, once, without letting it throw. */
function closeExportsOf(component: { closeExports?: () => void }): void {
  const run = component.closeExports;
  component.closeExports = undefined;
  if (run) safe(run, "otel.close_exports", logger);
}

/** Runs a component's `unregisterFlush`, if it has one, once, without letting it throw. */
function unregister(component: { unregisterFlush?: () => void }, site: string): void {
  const run = component.unregisterFlush;
  component.unregisterFlush = undefined;
  if (run) safe(run, site, logger);
}

const UNEXPORTABLE_SPAN =
  "structSpanProcessor() skips spans without OpenTelemetry SDK span fields (resource, " +
  "instrumentationScope, attributes): their tracer provider is not OpenTelemetry's SDK " +
  "(dd-trace's TracerProvider, for one), so Struct can't export them";

/**
 * Whether `span` has what OTLP export reads. Spans from OpenTelemetry's SDK, in any copy or
 * major, do. dd-trace's `TracerProvider` hands its processors bridge spans that keep their
 * attributes, events and status inside the Datadog span, with no resource or scope; queued,
 * they would fail every export they were batched into.
 */
function isExportableSpan(span: unknown): span is ReadableSpan {
  if (typeof span !== "object" || span === null) return false;
  const candidate = span as Partial<Record<keyof ReadableSpan, unknown>>;
  return (
    typeof candidate.spanContext === "function" &&
    typeof candidate.resource === "object" && candidate.resource !== null &&
    typeof candidate.instrumentationScope === "object" && candidate.instrumentationScope !== null &&
    typeof candidate.attributes === "object" && candidate.attributes !== null
  );
}

/** WARN once per `site`, then DEBUG, as `safe()` does for faults. */
function warnOnce(site: string, message: string): void {
  try {
    if (firstFailureLogged.has(site)) {
      logger.debug(message);
    } else {
      firstFailureLogged.add(site);
      logger.warn(message);
    }
  } catch {
    /* a host's throwing console must not reach its OpenTelemetry setup */
  }
}

/**
 * The flush and shutdown lifecycle the span and log processors share: the held
 * queue for records whose resource is pending, one drain at a time for public flushes, every
 * drain of the component serialized (OpenTelemetry's batch log processor returns at once from a
 * flush started while another runs), and one shutdown shared by every caller. A drain never
 * waits for a resource, so a resource that never settles can't keep later flushes from draining;
 * a flush waits for held resources separately, within its own deadline, and detaches after it.
 */
class BatchLifecycle<T extends { resource?: unknown }, B extends { forceFlush(): Promise<void>; shutdown(): Promise<void> }> {
  /** Set once the factory built Struct's batch processor. */
  batch: B | undefined;
  /** Removes the component from a flush registry; run once, at shutdown. */
  unregisterFlush: (() => void) | undefined;
  /** Stops the exporter sending, once shutdown has finished or timed out. */
  closeExports: (() => void) | undefined;
  /** Struct's exporter's queue beneath the batch processor: what it is sending, and a wait for it. */
  exportQueue: ExportQueue | undefined;
  /** Set when shutdown starts: later records are not taken, and flushes do nothing. */
  closed = false;
  /** Holds records until their resource's async attributes settle. */
  readonly pending: ResourceGate<T>;

  private readonly _flights: SingleFlight;
  /** The last drain or batch shutdown queued; each new one runs after it. */
  private _batchTail: Promise<void> = Promise.resolve();
  private _shutdown: Promise<void> | undefined;
  private _finished = false;
  /** The drain queued for settled resources and not started yet: later settlements share it. */
  private _settleDrainQueued: Promise<void> | undefined;
  private _queued = 0;

  /** Drains and batch shutdowns queued or running (for tests). */
  get queued(): number {
    return this._queued;
  }

  constructor(
    release: (item: T, batch: B) => void,
    private readonly _site: "span_processor" | "log_processor",
    gateName: string
  ) {
    this.pending = new ResourceGate<T>(
      (item) => {
        if (this.batch) release(item, this.batch);
      },
      gateName,
      // Records a resource released are exported now, flush or shutdown alike.
      () => this._settleDrain()
    );
    this._flights = new SingleFlight(`otel.${_site}.force_flush`);
  }

  /** Exports what is queued, and held records as their resources settle, within the deadline. */
  forceFlush(): Promise<void> {
    // Once shutdown starts it does the flushing.
    if (!this.batch || this.closed) return Promise.resolve();
    const held = this.pending.watch();
    return bounded(
      async () => {
        await this._flights.run(() => this._drain());
        await held.done;
      },
      `otel.${this._site}.force_flush`,
      held.detach
    );
  }

  /** One shutdown for every caller: the same drain, deadline and cleanup. */
  shutdown(): Promise<void> {
    this._shutdown ??= this._shutdownOnce();
    return this._shutdown;
  }

  private async _shutdownOnce(): Promise<void> {
    unregister(this, `otel.${this._site}.unregister`);
    this.closed = true;
    const batch = this.batch;
    const held = this.pending.watch();
    await bounded(
      batch &&
        (async () => {
          // Drain now and as each held resource settles, then shut the batch down.
          await this._drain();
          await held.done;
          await this._queue(() => batch.shutdown());
        }),
      `otel.${this._site}.shutdown`,
      held.detach
    );
    this._finished = true;
    this.pending.close();
    closeExportsOf(this);
  }

  /** One batch drain, after every drain queued before it. */
  private _drain(): Promise<void> {
    return this._queue(() => this._drainNow());
  }

  /**
   * A drain for resources that settled: one queued at a time, shared by every resource settling
   * before it starts (their records are in the batch processor by then), so steadily settling
   * resources never pile up drains.
   */
  private _settleDrain(): Promise<void> {
    if (this._finished) return Promise.resolve();
    this._settleDrainQueued ??= this._queue(() => {
      this._settleDrainQueued = undefined;
      return this._drainNow();
    });
    return this._settleDrainQueued;
  }

  /**
   * Flushes the batch processor and waits for the exports it started and those already running,
   * but not for exports started later (the batch processor's own timer, or the batch log
   * processor sending a later full batch as its flush ends). A failed batch never ends the
   * drain: the other exports are still awaited.
   */
  private async _drainNow(): Promise<void> {
    const batch = this.batch;
    if (!batch) return;
    let flushing: Promise<void>;
    try {
      flushing = batch.forceFlush();
    } catch (err) {
      flushing = Promise.reject(err);
    }
    // The batch span processor hands every batch to the exporter synchronously within its flush.
    const mine = this.exportQueue?.pending() ?? [];
    try {
      await flushing;
    } catch (err) {
      debugSuppressed(`otel.${this._site}.batch_flush`, err);
    } finally {
      await this.exportQueue
        ?.waitFor(mine)
        .catch((err: unknown) => debugSuppressed(`otel.${this._site}.exporter_flush`, err));
    }
  }

  /** Runs `step` after every drain or shutdown queued before it. */
  private _queue(step: () => Promise<void>): Promise<void> {
    this._queued += 1;
    const next = this._batchTail.then(step, step).finally(() => {
      this._queued -= 1;
    });
    this._batchTail = next.catch(() => undefined);
    return next;
  }
}

/**
 * The span processor a factory returns: OpenTelemetry's batch processor behind `safe()`, so a
 * fault in it (or a span shape it can't read) never reaches the host's `span.end()`. Without a
 * batch processor (no ingest key, an invalid URL, a constructor that threw) it does nothing.
 */
class StructSpanProcessor implements SpanProcessor {
  readonly life = new BatchLifecycle<ReadableSpan, SpanProcessor>(
    (span, batch) => batch.onEnd(span),
    "span_processor",
    "span processor"
  );

  /** The held queue (for tests). */
  get pending(): BatchLifecycle<ReadableSpan, SpanProcessor>["pending"] {
    return this.life.pending;
  }

  onStart(span: Span, parentContext: Context): void {
    const batch = this.life.batch;
    if (!batch) return;
    safe(
      () => {
        // On Vercel with withStruct's marker, the request's first span schedules Struct's flush.
        scheduleRequestFlush();
        batch.onStart(span, parentContext);
      },
      "otel.span_processor.on_start",
      logger
    );
  }

  onEnd(span: ReadableSpan): void {
    if (!this.life.batch || this.life.closed) return;
    safe(
      () => {
        if (!isExportableSpan(span)) {
          warnOnce("otel.span_processor.unexportable_span", UNEXPORTABLE_SPAN);
          return;
        }
        // The batch processor drops unsampled spans; they must not take room in the held queue.
        if ((span.spanContext().traceFlags & TraceFlags.SAMPLED) === 0) return;
        this.life.pending.offer(span);
      },
      "otel.span_processor.on_end",
      logger
    );
  }

  forceFlush(): Promise<void> {
    const flush = this.life.forceFlush();
    // At the end of a Vercel request with withStruct's per-request flush on, the app's flush
    // (`@vercel/otel` in `waitUntil`) waits at most 2 s; the export keeps its own budget.
    const cap = requestEndFlushCap();
    return cap === undefined ? flush : waitAtMost(flush, cap);
  }

  shutdown(): Promise<void> {
    return this.life.shutdown();
  }
}

type HeldLogRecord = { resource?: unknown; logRecord: SdkLogRecord; context?: Context };

/** The log record processor a factory returns; see `StructSpanProcessor`. */
class StructLogRecordProcessor implements LogRecordProcessor {
  readonly life = new BatchLifecycle<HeldLogRecord, LogRecordProcessor>(
    (held, batch) => batch.onEmit(held.logRecord, held.context),
    "log_processor",
    "log processor"
  );

  /** The held queue (for tests). */
  get pending(): BatchLifecycle<HeldLogRecord, LogRecordProcessor>["pending"] {
    return this.life.pending;
  }

  onEmit(logRecord: SdkLogRecord, context?: Context): void {
    if (!this.life.batch || this.life.closed) return;
    safe(
      () => {
        scheduleRequestFlush();
        this.life.pending.offer({ resource: (logRecord as { resource?: unknown } | null)?.resource, logRecord, context });
      },
      "otel.log_processor.on_emit",
      logger
    );
  }

  forceFlush(): Promise<void> {
    return this.life.forceFlush();
  }

  shutdown(): Promise<void> {
    return this.life.shutdown();
  }
}

type MetricAllowPredicate = (meterName: string, instrumentName: string) => boolean;

const FAIL_CLOSED_METRICS: MetricAllowPredicate = () => false;

function globToRegExp(pattern: string): RegExp {
  let body = "";
  for (let i = 0; i < pattern.length; i++) {
    const ch = pattern[i]!;
    if (ch === "*") body += "[\\s\\S]*";
    else if (ch === "?") body += "[\\s\\S]";
    else if ("\\^$.|+()[]{}".includes(ch)) body += `\\${ch}`;
    else body += ch;
  }
  return new RegExp(`^${body}(?![\\s\\S])`);
}

function compilePattern(pattern: unknown): RegExp | undefined {
  if (typeof pattern === "string") return globToRegExp(pattern);
  if (pattern instanceof RegExp) {
    // Always construct a fresh built-in RegExp (stripping stateful g/y flags) so caller-overridden
    // `test`/`exec` methods on RegExp subclasses never run during metric collection.
    const flags = pattern.flags.replace(/[gy]/g, "");
    return new RegExp(pattern.source, flags);
  }
  return undefined;
}

/** Returns compiled matchers, or `null` when the list or any element is malformed. */
function compilePatternList(list: unknown, field: "meters" | "instruments"): RegExp[] | null {
  if (!Array.isArray(list)) {
    warnOnce(
      `otel.metric_reader.invalid_allow_${field}`,
      `structMetricReader() allow.${field} must be an array of string or RegExp patterns; exporting no metrics`
    );
    return null;
  }
  const compiled: RegExp[] = [];
  for (let i = 0; i < list.length; i++) {
    const matcher = compilePattern(list[i]);
    if (!matcher) {
      warnOnce(
        "otel.metric_reader.invalid_allow_pattern",
        "structMetricReader() allow contains a non-string, non-RegExp pattern; exporting no metrics"
      );
      return null;
    }
    compiled.push(matcher);
  }
  return compiled;
}

/**
 * Returns a rule predicate, `undefined` for a valid empty rule (matches nothing), or `null` for
 * malformed input so the whole allowlist fails closed atomically.
 */
function compileRule(rule: unknown): MetricAllowPredicate | undefined | null {
  if (typeof rule !== "object" || rule === null || Array.isArray(rule)) {
    warnOnce(
      "otel.metric_reader.invalid_allow_rule",
      "structMetricReader() allow rules must be { meters?, instruments? } objects; exporting no metrics"
    );
    return null;
  }
  const candidate = rule as { meters?: unknown; instruments?: unknown };
  const hasMeters = candidate.meters !== undefined;
  const hasInstruments = candidate.instruments !== undefined;
  if (!hasMeters && !hasInstruments) return undefined;
  const meters = hasMeters ? compilePatternList(candidate.meters, "meters") : undefined;
  if (meters === null) return null;
  const instruments = hasInstruments ? compilePatternList(candidate.instruments, "instruments") : undefined;
  if (instruments === null) return null;
  if ((meters !== undefined && meters.length === 0) || (instruments !== undefined && instruments.length === 0)) {
    return undefined;
  }
  return (meterName: string, instrumentName: string): boolean => {
    if (meters !== undefined && !meters.some((re) => re.test(meterName))) return false;
    if (instruments !== undefined && !instruments.some((re) => re.test(instrumentName))) return false;
    return true;
  };
}

function compileMetricAllowlist(allow: unknown): MetricAllowPredicate | undefined {
  if (allow === undefined) return undefined;
  if (Array.isArray(allow)) {
    const rules: MetricAllowPredicate[] = [];
    for (let i = 0; i < allow.length; i++) {
      const compiled = compileRule(allow[i]);
      if (compiled === null) return FAIL_CLOSED_METRICS;
      if (compiled !== undefined) rules.push(compiled);
    }
    if (rules.length === 0) return FAIL_CLOSED_METRICS;
    return (meterName: string, instrumentName: string) =>
      rules.some((rule) => rule(meterName, instrumentName));
  }
  if (typeof allow === "object" && allow !== null) {
    const compiled = compileRule(allow);
    return compiled ?? FAIL_CLOSED_METRICS;
  }
  warnOnce(
    "otel.metric_reader.invalid_allow",
    "structMetricReader() allow option must be a rule object or array of rules; exporting no metrics"
  );
  return FAIL_CLOSED_METRICS;
}

function filterResourceMetrics(
  resourceMetrics: ResourceMetrics,
  allow: MetricAllowPredicate
): ResourceMetrics {
  const filteredScopes: ScopeMetrics[] = [];
  for (let i = 0; i < resourceMetrics.scopeMetrics.length; i++) {
    const scopeMetrics = resourceMetrics.scopeMetrics[i]!;
    const meterName = scopeMetrics.scope?.name ?? "";
    const matched = scopeMetrics.metrics.filter((metric) =>
      allow(meterName, metric.descriptor?.name ?? "")
    );
    if (matched.length > 0) {
      filteredScopes.push({ scope: scopeMetrics.scope, metrics: matched });
    }
  }
  return {
    resource: resourceMetrics.resource,
    scopeMetrics: filteredScopes,
  };
}

const SLOT_IDENTITY_CONFLICT = Symbol("struct.slotIdentityConflict");

/**
 * Per-factory resource identity slot stored directly on the factory instance (`STRUCT_IDENTITY_SLOT`).
 * Keyed per provider `Resource` (`byResource`) so a single processor/reader shared across multiple
 * providers with distinct `Resource`s preserves each provider's own export identity without
 * collision, and detects conflicting overrides when two providers share both the same factory and
 * the exact same `Resource` instance (returning `"conflict"` and refusing to misattribute either).
 * Explicit factory options always win per field.
 */
function createFactoryIdentitySlot(options: StructExporterOptions | undefined): ExportIdentitySlot {
  const given = typeof options === "object" && options !== null ? options : undefined;
  const explicit = normalizeExportIdentity(given);
  const byResource = new WeakMap<object, StructExportIdentity | typeof SLOT_IDENTITY_CONFLICT>();
  return {
    bind(resource: object, next: StructExportIdentity): IdentityBindStatus {
      const effective = explicit ? { ...next, ...explicit } : next;
      const existing = byResource.get(resource);
      if (existing === SLOT_IDENTITY_CONFLICT) return "conflict";
      if (existing !== undefined && !sameExportIdentity(existing, effective)) {
        byResource.set(resource, SLOT_IDENTITY_CONFLICT);
        return "conflict";
      }
      byResource.set(resource, effective);
      return "bound";
    },
    resolve(resource: object | undefined) {
      const entry = resource && typeof resource === "object" ? byResource.get(resource) : undefined;
      const inherited = entry === SLOT_IDENTITY_CONFLICT ? undefined : entry;
      if (!explicit && !inherited) return undefined;
      if (!inherited) return explicit;
      if (!explicit) return inherited;
      return { ...inherited, ...explicit };
    },
  };
}

function attachIdentitySlot(target: object, slot: ExportIdentitySlot): void {
  Object.defineProperty(target, STRUCT_IDENTITY_SLOT, {
    value: slot,
    enumerable: false,
    configurable: false,
    writable: false,
  });
}

function initMetricReaders() {
  const { MetricReader, PeriodicExportingMetricReader } = otel.loadMetricSdk();

  /** The metric reader a factory returns when it has an ingest key and a valid URL. */
  class StructMetricReader extends PeriodicExportingMetricReader {
    /** Removes this reader from a flush registry; run once, at shutdown. */
    unregisterFlush: (() => void) | undefined;
    /** Stops the exporter sending, once shutdown has finished or timed out. */
    closeExports: (() => void) | undefined;
    /** Optional allowlist filter applied on collection, leaving sibling readers untouched. */
    allowFilter: MetricAllowPredicate | undefined;

    /** One flush at a time (`SingleFlight`). */
    readonly flights = new SingleFlight("otel.metric_reader.force_flush");

    override async collect(options?: Parameters<MetricReader["collect"]>[0]): Promise<CollectionResult> {
      const result = await super.collect(options);
      const allow = this.allowFilter;
      if (!allow) return result;
      return {
        ...result,
        resourceMetrics: filterResourceMetrics(result.resourceMetrics, allow),
      };
    }

    /**
     * One flush at a time. OpenTelemetry's `forceFlush({ timeoutMillis })` still rejects at the
     * caller's own timeout, as it always does.
     */
    protected override onForceFlush(): Promise<void> {
      // During shutdown, every flush (the inherited `onShutdown()`'s own and any public caller's)
      // shares one bounded wait: for a flush past its deadline to actually finish (its collected
      // metrics may still be waiting on the resource), then for one more collection.
      if (this._shuttingDown) {
        this._shutdownFlush ??= bounded(
          () => this.flights.drain(() => super.onForceFlush()),
          "otel.metric_reader.shutdown_flush"
        );
        return this._shutdownFlush;
      }
      return this.flights.run(() => super.onForceFlush());
    }

    private _shuttingDown = false;
    private _shutdownFlush: Promise<void> | undefined;

    protected override async onShutdown(): Promise<void> {
      unregister(this, "otel.metric_reader.unregister");
      this._shuttingDown = true;
      // The periodic timer stops before the first await of `super.onShutdown()`, which then
      // calls `this.onForceFlush()`.
      await bounded(() => super.onShutdown(), "otel.metric_reader.shutdown");
      closeExportsOf(this);
    }
  }

  /** The reader returned when the metric reader can't be built: bound to a provider, it never exports. */
  class InertMetricReader extends MetricReader {
    protected onForceFlush(): Promise<void> {
      return Promise.resolve();
    }

    protected onShutdown(): Promise<void> {
      return Promise.resolve();
    }
  }

  return { StructMetricReader, InertMetricReader };
}

let metricReaders: ReturnType<typeof initMetricReaders> | undefined;

/**
 * A span processor that batches the app's spans to Struct's `/v1/traces`, for the app's own
 * OpenTelemetry setup: `new NodeSDK({ spanProcessors: [structSpanProcessor()] })`.
 * Never throws; without an ingest key or with an invalid endpoint it does nothing.
 */
export function structSpanProcessor(options?: StructExporterOptions): SpanProcessor {
  const processor = new StructSpanProcessor();
  safe(
    () => {
      const target = resolveTarget(options, "structSpanProcessor");
      if (!target) return;
      const identity = createFactoryIdentitySlot(options);
      const exporter = buildSpanExporter(target, logger, { resolveResourceIdentity: identity.resolve });
      processor.life.exportQueue = (exporter as { [EXPORT_QUEUE]?: ExportQueue })[EXPORT_QUEUE];
      processor.life.closeExports = closeableExports(exporter);
      processor.life.batch = new BatchSpanProcessor(exporter, batchOptions());
      attachIdentitySlot(processor, identity);
      ownWorkIn(processor.life.batch, "onEnd");
      // struct.flush() flushes it; the per-request flush leaves it to the app's setup (@vercel/otel).
      processor.life.unregisterFlush = registerFlushable(processor, "span");
    },
    "otel.span_processor.create",
    logger
  );
  return processor;
}

/**
 * A log record processor that batches the app's log records to Struct's `/v1/logs`, for the
 * app's own OpenTelemetry setup: `new NodeSDK({ logRecordProcessors: [structLogRecordProcessor()] })`.
 * Never throws; without an ingest key or with an invalid endpoint it does nothing.
 */
export function structLogRecordProcessor(options?: StructExporterOptions): LogRecordProcessor {
  const processor = new StructLogRecordProcessor();
  safe(
    () => {
      const target = resolveTarget(options, "structLogRecordProcessor");
      if (!target) return;
      const identity = createFactoryIdentitySlot(options);
      const exporter = buildLogExporter(target, logger, { resolveResourceIdentity: identity.resolve });
      processor.life.exportQueue = (exporter as { [EXPORT_QUEUE]?: ExportQueue })[EXPORT_QUEUE];
      processor.life.closeExports = closeableExports(exporter);
      processor.life.batch = new BatchLogRecordProcessor({ exporter, ...batchOptions() });
      attachIdentitySlot(processor, identity);
      ownWorkIn(processor.life.batch, "onEmit", "forceFlush");
      processor.life.unregisterFlush = registerFlushable(processor, "log");
    },
    "otel.log_processor.create",
    logger
  );
  return processor;
}

/**
 * A metric reader that exports the app's metrics to Struct's `/v1/metrics` every 60 s, with
 * delta temporality for counters and histograms, for the app's own OpenTelemetry setup:
 * `new NodeSDK({ metricReaders: [structMetricReader()] })`. Pass `allow` to restrict which
 * meters or instruments are exported to Struct. Never throws; without an ingest key or
 * with an invalid endpoint it returns a reader that never exports.
 */
export function structMetricReader(options?: StructMetricReaderOptions): MetricReader {
  const { StructMetricReader, InertMetricReader } = (metricReaders ??= initMetricReaders());
  let reader: InstanceType<typeof StructMetricReader> | undefined;
  safe(
    () => {
      const target = resolveTarget(options, "structMetricReader");
      if (!target) return;
      const given = typeof options === "object" && options !== null ? options : undefined;
      const allowFilter = compileMetricAllowlist(given?.allow);
      const identity = createFactoryIdentitySlot(given);
      const exporter = buildMetricExporter(target, logger, { resolveResourceIdentity: identity.resolve });
      const closeExports = closeableExports(exporter);
      reader = new StructMetricReader({
        exporter,
        exportIntervalMillis: METRIC_EXPORT_INTERVAL_MS,
        exportTimeoutMillis: METRIC_EXPORT_TIMEOUT_MS,
      });
      reader.allowFilter = allowFilter;
      reader.closeExports = closeExports;
      attachIdentitySlot(reader, identity);
      ownWorkIn(reader, "_runOnce"); // each collection, for the timer or a flush
      reader.unregisterFlush = registerFlushable(reader, "metric");
    },
    "otel.metric_reader.create",
    logger
  );
  return reader ?? new InertMetricReader();
}
