/**
 * Sends the batches the core drains to the route Rust delivery uses for the Python SDK
 * (`struct_sdk/_observations/native_events.py`, `native/src/delivery/`): `POST
 * {endpoint}/v1/observations/batches`, the format 2 batch gzip'd once, `content-type:
 * application/octet-stream`, `content-encoding: gzip`, and the SDK key in `x-struct-ingest-key`.
 *
 * A transport failure, 408, 429 or 5xx is retried with full-jitter exponential backoff
 * from 1 s up to 30 s (a longer `Retry-After` is kept as asked) within
 * a 60 s budget per batch that starts at its first attempt, on the monotonic clock, and that no
 * attempt runs past; any other non-2xx status drops the batch (`rejected`), and so does an exhausted budget
 * (`retry_budget`). At most `MAX_QUEUED_BATCHES` batches or `MAX_QUEUED_BYTES` are admitted,
 * counting batches still being compressed; past either, a new batch is dropped (`queue_full`).
 * The runtime asks `hasRoom` first and leaves records in the core until there is some.
 * A dropped batch counts once per record, in `X-Struct-Delivery`'s `refused`.
 */
import { getObservationsState } from '../../global-state.js';
import {
  append,
  byteLength,
  chain,
  defineValue,
  indexOfItem,
  put,
  removeAt,
  resolved,
  safe,
  saved,
  SavedSet,
  startTimer,
  stopTimer,
  trimTrailingSlashes,
} from './primordials.js';
import { addOwners, MAX_BATCH_BYTES, type BatchContents, type Drained } from './core/codec.js';
import { HttpFailure, retryAfterMs, type HttpSend } from './http.js';

export const BATCH_PATH = '/v1/observations/batches';
const RETRY_BUDGET_MS = 60_000;
const INITIAL_BACKOFF_MS = 1_000;
const MAX_BACKOFF_MS = 30_000;
const ATTEMPT_TIMEOUT_MS = 10_000;
export const MAX_QUEUED_BATCHES = 64;
export const MAX_QUEUED_BYTES = 32 * 1024 * 1024;
/** Left free by `hasRoom`: more than gzip can add to a full queue of incompressible batches. */
const GZIP_GROWTH_BYTES = 64 * 1024;
const MAX_RESPONSE_BYTES = 64 * 1024;

/**
 * Batches being compressed in this process, across every delivery (runtime restarts, both SDK
 * copies): a stopped delivery can't cancel a gzip job, so its input stays reserved here until the
 * job ends, and a new delivery's admission counts it.
 */
interface SharedCompressions {
  batches: number;
  bytes: number;
}

function sharedCompressions(): SharedCompressions {
  const obs = getObservationsState();
  const current = obs.compressions;
  if (current !== undefined && typeof current.batches === 'number' && typeof current.bytes === 'number') return current;
  const fresh: SharedCompressions = { batches: 0, bytes: 0 };
  defineValue(obs, 'compressions', fresh);
  return fresh;
}

export interface DeliveryOptions {
  endpoint: string;
  ingestKey: string;
  userAgent: string;
  send: HttpSend;
  random?: () => number;
  /** Wall-clock milliseconds, for the status ages. */
  now?: () => number;
  /** Monotonic milliseconds, for retry budgets. */
  monotonic?: () => number;
  /** For tests: waits out a backoff. */
  sleep?: (ms: number) => Promise<void>;
  /** A batch was dropped: true when its records were counted, else this delivery's status counts them. */
  onLost?: (contents: BatchContents, reason: string) => boolean;
  /** A batch was compressed, sent or dropped, so another may fit. */
  onRoom?: () => void;
}

/** What `X-Struct-Delivery` reports. */
export interface DeliveryStatus {
  okAt?: number;
  failureAt?: number;
  failure?: string;
  /** The last finished attempt's outcome, kept explicitly: timestamps can tie or go backwards. */
  latest?: 'ok' | 'failure';
  refused: Record<string, number>;
}

/** One batch being compressed, the flush callers waiting for it, and the batch it became. */
interface Compression {
  waiting: SavedSet<(job: Compression) => void>;
  contents?: BatchContents;
  pending?: Pending;
  reserved: boolean;
}

interface Pending {
  body: Buffer | undefined;
  contents?: BatchContents;
  /** The gzip'd size, read once through the saved getter. */
  size: number;
  prepared?: () => void;
  /** When this batch's first attempt started, on the monotonic clock: its retry budget starts there. */
  firstAttempt?: number;
  /** Monotonic time before which the server asked not to be sent this batch again. */
  notBefore?: number;
  /** Flush callers waiting for this batch to be sent or dropped. */
  waiting?: SavedSet<() => void>;
}

export interface CutCredit {
  sizes: readonly number[];
  next: number;
  pending?: Pending[];
}

/** Gzip off the caller's stack, through the saved `node:zlib` export. */
function gzipAsync(data: Uint8Array): Promise<Buffer> {
  return new saved.SafePromise<Buffer>((resolve, reject) =>
    saved.apply(saved.gzip, undefined, [data, (error: Error | null, out: Buffer) => (error ? reject(error) : resolve(out))])
  );
}

const monotonicNow = (): number => saved.apply(saved.performanceNow, saved.performance, []) as number;
const dateNow = (): number => saved.dateNow();

export class Delivery {
  private readonly queue: Pending[] = [];
  private cut: CutCredit | undefined;
  /** Batches admitted and not yet sent or dropped: queued, or still being compressed. */
  private admitted = 0;
  /** Their bytes: the uncompressed size while compressing, the gzip'd size once queued. */
  private admittedBytes = 0;
  private sending: Promise<void> | undefined;
  /** Batches being compressed, each with the flush callers waiting for it. */
  private readonly compressed = new SavedSet<Compression>();
  /** Their uncompressed bytes. */
  private compressingBytes = 0;
  private readonly url: string;
  private readonly random: () => number;
  private readonly now: () => number;
  private readonly monotonic: () => number;
  /** Each flush caller's `finish`, so `stop` can end them all. */
  private readonly flushers = new SavedSet<() => void>();
  /** Flush callers waiting for the running send to end; each leaves the set when it finishes. */
  private readonly sendEnded = new SavedSet<() => void>();
  private wait: NodeJS.Timeout | undefined;
  private wake: (() => void) | undefined;
  /** Flushes someone awaits: while any runs, attempts keep the process alive and skip backoff. */
  private flushing = 0;
  /** The timers that keep the process alive while a flush runs; `stop` clears them. */
  private readonly keepAlives = new SavedSet<NodeJS.Timeout>();
  /** The attempt in flight, which `stop` cancels. */
  private active: AbortController | undefined;
  private stopped = false;
  readonly status: DeliveryStatus = { refused: {} };

  constructor(private readonly options: DeliveryOptions) {
    this.url = `${trimTrailingSlashes(options.endpoint)}${BATCH_PATH}`;
    this.random = options.random ?? (() => saved.mathRandom());
    this.now = options.now ?? dateNow;
    this.monotonic = options.monotonic ?? monotonicNow;
  }

  private refuse(reason: string, contents?: BatchContents): void {
    let records = 1;
    if (contents !== undefined) {
      if (this.options.onLost?.(contents, reason) === true) return;
      records = 0;
      for (let i = 0; i < contents.records.length; i++) records += contents.records[i].count;
    }
    this.status.refused[reason] = (this.status.refused[reason] ?? 0) + records;
  }

  /** Whether this delivery's queue, plus every batch being compressed in the process, leaves room for `size` bytes. */
  private admits(size: number): boolean {
    const shared = sharedCompressions();
    const queued = this.admitted - this.compressed.size;
    const queuedBytes = this.admittedBytes - this.compressingBytes;
    return queued + shared.batches < MAX_QUEUED_BATCHES && queuedBytes + shared.bytes + size <= MAX_QUEUED_BYTES;
  }

  /** Whether any batch the core can make would be admitted now, and never dropped for room later. During a flush
   * batches compress one by one, so that no later one overtakes the flush's. */
  hasRoom(): boolean {
    return !this.stopped && (this.flushing === 0 || this.compressed.size === 0) && this.admits(MAX_BATCH_BYTES + GZIP_GROWTH_BYTES);
  }

  /** Whether a batch already waits behind the one being sent. A cut's reservation is no batch until it is published. */
  get behind(): boolean {
    const cut = this.cut;
    return this.admitted - (cut !== undefined && cut.pending === undefined ? cut.sizes.length : 0) > 1;
  }

  reserveCut(sizes: readonly number[]): CutCredit | undefined {
    const old = this.cut;
    if (!this.canReserveCut()) return undefined;
    let bytes = 0;
    for (let i = 0; i < sizes.length; i++) bytes += sizes[i];
    if (sizes.length > MAX_QUEUED_BATCHES || bytes > MAX_QUEUED_BYTES) return undefined;
    const credit = old ?? { sizes, next: 0, pending: undefined };
    credit.sizes = sizes;
    this.cut = credit;
    this.admitted = sizes.length;
    this.admittedBytes = bytes;
    return credit;
  }

  canReserveCut(): boolean {
    const old = this.cut;
    return !this.stopped && this.admitted === (old?.sizes.length ?? 0) &&
      old?.pending === undefined && sharedCompressions().batches === 0;
  }

  publishCut(credit: CutCredit, indices: readonly number[], contents?: readonly BatchContents[]): void {
    if (this.cut !== credit || credit.pending !== undefined) return;
    const pending: Pending[] = [];
    let kept = 0;
    for (let i = 0; i < credit.sizes.length; i++) {
      const size = credit.sizes[i];
      if (kept >= indices.length || indices[kept] !== i) {
        this.release(size);
        continue;
      }
      kept++;
      const slot: Pending = { body: undefined, contents: contents?.[kept - 1], size, prepared: undefined };
      append(pending, slot);
      append(this.queue, slot);
    }
    credit.pending = pending;
    if (pending.length === 0) this.cut = undefined;
  }

  releaseCut(credit: CutCredit): void {
    if (this.cut !== credit) return;
    this.cut = undefined;
    const pending = credit.pending;
    if (pending === undefined) {
      for (let i = 0; i < credit.sizes.length; i++) this.release(credit.sizes[i]);
    } else {
      for (let i = credit.next; i < pending.length; i++) this.drop(pending[i]);
    }
  }

  offerCut(credit: CutCredit, batch: Uint8Array | null): void {
    const pending = credit.pending;
    if (this.cut !== credit || pending === undefined || credit.next >= pending.length) return;
    const slot = pending[credit.next++];
    const charge = slot.size;
    if (credit.next === pending.length) this.cut = undefined;
    if (batch === null || byteLength(batch) > charge) {
      this.drop(slot, batch === null ? undefined : 'encode_failed');
      return;
    }
    this.compress(batch, charge, sharedCompressions(), slot);
  }

  /**
   * Queues one uncompressed batch. Admission comes first, counting batches still being
   * compressed, so pending gzip work and its input can't grow past the queue's bounds while
   * libuv's workers are busy. Compression runs off the caller's stack.
   */
  offer(batch: Uint8Array, contents?: BatchContents): void {
    if (this.stopped) return;
    const size = byteLength(batch);
    if (!this.admits(size)) {
      this.refuse('queue_full', contents);
      return;
    }
    this.admitted++;
    this.admittedBytes += size;
    this.compress(batch, size, sharedCompressions(), undefined, contents);
  }

  private compress(batch: Uint8Array, size: number, shared: SharedCompressions, reserved?: Pending, contents = reserved?.contents): void {
    this.compressingBytes += size;
    shared.batches++;
    shared.bytes += size;
    const job: Compression = { waiting: new SavedSet(), contents, reserved: reserved !== undefined };
    this.compressed.add(job);
    const compressed = chain(
      gzipAsync(batch),
      (body) => {
        if (this.stopped) {
          this.release(size);
          return;
        }
        const bodySize = byteLength(body);
        // Gzip can grow incompressible input: never past the byte cap, counted as admission
        // counts (this queue, plus every other compression in the process).
        const queuedHere = this.admittedBytes - this.compressingBytes;
        if (reserved === undefined ? queuedHere + bodySize + (shared.bytes - size) > MAX_QUEUED_BYTES : bodySize > size) {
          if (reserved === undefined) {
            this.release(size);
            this.refuse('queue_full', contents);
          } else this.drop(reserved, 'encode_failed');
          return;
        }
        this.admittedBytes += bodySize - size;
        if (reserved !== undefined) {
          reserved.body = body;
          reserved.size = bodySize;
          reserved.prepared?.();
          reserved.prepared = undefined;
        } else {
          const pending: Pending = { body, contents, size: bodySize, prepared: undefined };
          append(this.queue, pending);
          job.pending = pending;
        }
        this.kick();
      },
      () => {
        if (reserved === undefined) {
          this.release(size);
          this.refuse('encode_failed', contents);
        } else this.drop(reserved, 'encode_failed');
      }
    );
    const settle = (): void => {
      // Plain arithmetic only: no built-in the app may have replaced runs here, and the
      // reservation is released whatever else fails.
      {
        shared.batches = shared.batches > 0 ? shared.batches - 1 : 0;
        shared.bytes = shared.bytes > size ? shared.bytes - size : 0;
        this.compressingBytes = this.compressingBytes > size ? this.compressingBytes - size : 0;
        this.compressed.delete(job);
        const waiting = job.waiting.items();
        job.waiting.clear();
        for (let i = 0; i < waiting.length; i++) {
          try {
            waiting[i](job);
          } catch {
            // One caller's fault ends no other caller's wait.
          }
        }
        this.options.onRoom?.();
      }
    };
    void chain(chain(compressed, settle, settle), undefined, () => undefined);
  }

  private release(bytes: number): void {
    this.admitted = this.admitted > 0 ? this.admitted - 1 : 0;
    this.admittedBytes = this.admittedBytes > bytes ? this.admittedBytes - bytes : 0;
    this.options.onRoom?.();
  }

  /**
   * Sends the batches queued or compressing when it starts; later batches don't extend its wait.
   * It resolves when those are sent or dropped, or an attempt failed. It takes over a background
   * send already running: no backoff is waited out while a flush runs,
   * and the process stays alive until the flush ends (an awaited flush with nothing else to do
   * would otherwise let Node exit with the batch unsent). `stop` ends that hold at once.
   */
  flush(): Promise<void> {
    return chain(this.flushWait().done, () => undefined);
  }

  /**
   * `flush()`, with a `drop` for the caller's deadline. A flush waits only for the batches queued
   * when it starts (later ones don't extend it), and ends when they are sent or dropped, when the
   * send it took over stops (a failure, or a server's `Retry-After`), or when its caller drops
   * it. Each caller's process hold and wait end exactly once, whichever comes first; other
   * callers' stay. Requests never hold the process themselves; these holds do. `done` tells
   * whether there were batches to wait for and all of them were sent or dropped. For a caller with
   * `more` to send, while an earlier runtime's compressions take the room, it is true after 10 ms.
   * `covers` tells by what was drained before a batch whether this caller waits for it.
   */
  flushWait(more = false, covers: (before: Drained) => boolean = () => true): { done: Promise<boolean>; drop: () => void } {
    if (this.stopped) return { done: resolved(false), drop: () => undefined };
    this.flushing++;
    // Holds the process (not `unref`'d) until this caller's wait ends; saved timer functions.
    const keepAlive = startTimer(() => undefined, 1 << 30, { repeat: true, unref: false });
    this.keepAlives.add(keepAlive);
    let resolve!: (all: boolean) => void;
    const done = new saved.SafePromise<boolean>((r) => (resolve = r));
    // This flush's batches: those queued now, and those its compressions still running become.
    // Later offers are not this flush's. Every subscription below is one the caller leaves.
    const watched: Pending[] = [];
    const mine = ({ contents }: Pending | Compression) => contents === undefined || covers(contents.before);
    const jobs = this.compressed.items(), compressing: Compression[] = [];
    for (let i = 0; i < jobs.length; i++) if (!jobs[i].reserved && mine(jobs[i])) append(compressing, jobs[i]);
    const crowded = more && this.admitted === 0 && !this.hasRoom();
    const any = crowded || this.queue.length + compressing.length > 0;
    let compressLeft = compressing.length;
    let left = 0;
    let finished = false;
    const finish = (all = left <= 0 && compressLeft === 0): void => {
      if (finished) return;
      finished = true;
      stopTimer(keepAlive, true);
      this.keepAlives.delete(keepAlive);
      this.flushers.delete(finish);
      this.sendEnded.delete(finish);
      for (let i = 0; i < compressing.length; i++) compressing[i].waiting.delete(compressed);
      for (let i = 0; i < watched.length; i++) watched[i].waiting?.delete(settled);
      // Nothing of this caller's stays reachable: not its batches, not its callbacks.
      watched.length = 0;
      compressing.length = 0;
      this.flushing--;
      resolve(any && all);
      // A batch a failed flush left behind goes back to the background schedule.
      if (this.flushing === 0 && this.queue.length > 0) this.kick();
    };
    const settled = (): void => {
      left--;
      if (left <= 0 && compressLeft === 0) finish();
    };
    const watch = (pending: Pending): void => {
      (pending.waiting ??= new SavedSet()).add(settled);
      append(watched, pending);
      left++;
    };
    // Once no compression of this flush is left: done if its batches are, else it follows the send.
    const followSend = (): void => {
      if (finished) return;
      if (left <= 0) {
        finish();
        return;
      }
      this.interruptWait();
      this.kick();
      if (this.sending !== undefined) this.sendEnded.add(finish);
      else finish();
    };
    const compressed = (job: Compression): void => {
      if (finished) return;
      if (job.pending !== undefined && indexOfItem(this.queue, job.pending) >= 0) watch(job.pending);
      compressLeft--;
      if (compressLeft === 0) followSend();
    };
    this.flushers.add(finish);
    for (let i = 0; i < this.queue.length; i++) if (mine(this.queue[i])) watch(this.queue[i]);
    for (let i = 0; i < compressing.length; i++) compressing[i].waiting.add(compressed);
    if (crowded) startTimer(finish, 10);
    else if (compressLeft === 0) {
      followSend();
    } else {
      // Batches already queued go now, while the rest are still compressing.
      this.interruptWait();
      this.kick();
    }
    return { done, drop: () => finish(false) };
  }

  /** Flush callers still waiting, or subscribed to the running send's end or to a compression (for tests). */
  get flushersNow(): number {
    let compressionWaiters = 0;
    const jobs = this.compressed.items();
    for (let i = 0; i < jobs.length; i++) compressionWaiters += jobs[i].waiting.size;
    return this.flushers.size + this.sendEnded.size + compressionWaiters;
  }

  /**
   * Stops sending: the attempt in flight is cancelled, every process hold a flush took is
   * released, and queued batches are dropped, so nothing keeps the process alive after shutdown.
   */
  stop(): void {
    this.stopped = true;
    const finishes = this.flushers.items();
    for (let i = 0; i < finishes.length; i++) finishes[i]();
    const active = this.active;
    this.active = undefined;
    if (active !== undefined) saved.apply(saved.abortControllerAbort, active, []);
    const keepAlives = this.keepAlives.items();
    for (let i = 0; i < keepAlives.length; i++) stopTimer(keepAlives[i], true);
    this.keepAlives.clear();
    this.interruptWait();
    if (this.cut !== undefined) this.releaseCut(this.cut);
    for (let i = 0; i < this.queue.length; i++) {
      const pending = this.queue[i];
      if (pending.body !== undefined) this.release(pending.size);
      pending.prepared?.();
      pending.prepared = undefined;
    }
    this.queue.length = 0;
  }

  /** Adds each Observation with records in a batch not yet sent or dropped. */
  addUnsent(owners: SavedSet<string>): void {
    const batches: { contents?: BatchContents }[] = this.compressed.items();
    for (let i = 0; i < this.queue.length; i++) append(batches, this.queue[i]);
    for (let i = 0; i < batches.length; i++) {
      const records = batches[i].contents?.records;
      if (records !== undefined) for (let r = 0; r < records.length; r++) addOwners(owners, records[r].entry);
    }
  }

  /** Batches admitted and not yet sent or dropped, and their bytes. */
  get queued(): { batches: number; bytes: number } {
    return { batches: this.admitted, bytes: this.admittedBytes };
  }

  private interruptWait(): void {
    stopTimer(this.wait);
    this.wait = undefined;
    const wake = this.wake;
    this.wake = undefined;
    wake?.();
  }

  private kick(): void {
    if (this.sending !== undefined || this.stopped || this.queue.length === 0) return;
    const ran = chain(this.run(), undefined, () => {
      // Not expected: the sender reads only saved clocks and contained sends. Whatever it was,
      // the queued batches are dropped and counted, so none is stranded and nothing rejects.
      const queued: Pending[] = [];
      for (let i = 0; i < this.queue.length; i++) if (this.queue[i].body !== undefined) append(queued, this.queue[i]);
      for (let i = 0; i < queued.length; i++) this.drop(queued[i], 'sender_failed');
    });
    const ended = (): void => {
      this.sending = undefined;
      // Flushes that took over this send end with it (a failure, or a server's Retry-After).
      const finishes = this.sendEnded.items();
      for (let i = 0; i < finishes.length; i++) finishes[i]();
    };
    this.sending = chain(ran, ended, ended);
  }

  private async run(): Promise<void> {
    let backoff = INITIAL_BACKOFF_MS;
    while (!this.stopped && this.queue.length > 0) {
      const next = this.queue[0];
      const body = next.body;
      if (body === undefined) {
        await safe(new saved.SafePromise<void>((resolve) => { next.prepared = resolve; }));
        continue;
      }
      // The budget starts at this batch's first attempt, not when it was queued, and an attempt
      // never runs past it.
      next.firstAttempt ??= this.monotonic();
      const remaining = RETRY_BUDGET_MS - (this.monotonic() - next.firstAttempt);
      if (remaining <= 0) {
        this.drop(next, 'retry_budget');
        continue;
      }
      // The server's Retry-After holds across flushes: a flush leaves the batch queued rather
      // than send before it; the background schedule waits it out.
      const notYet = next.notBefore !== undefined ? next.notBefore - this.monotonic() : 0;
      if (notYet > 0) {
        if (this.flushing > 0) return;
        await safe(this.sleep(notYet));
        continue;
      }
      const outcome = await safe(this.attempt(body, saved.min(ATTEMPT_TIMEOUT_MS, remaining)));
      if (this.stopped) return;
      if (outcome.done) {
        this.drop(next, outcome.lost);
        backoff = INITIAL_BACKOFF_MS;
        continue;
      }
      // A server's Retry-After is kept as asked: one the budget can't honor drops the batch.
      const delay = saved.max(outcome.retryAfter ?? 0, this.random() * backoff);
      if (this.monotonic() - next.firstAttempt + delay > RETRY_BUDGET_MS) {
        this.drop(next, 'retry_budget');
        continue;
      }
      backoff = saved.min(MAX_BACKOFF_MS, backoff * 2);
      if (outcome.retryAfter !== undefined) next.notBefore = this.monotonic() + outcome.retryAfter;
      // A flush never waits out a backoff; the background schedule retries after it.
      if (this.flushing > 0) return;
      await safe(this.sleep(delay));
    }
  }

  private drop(pending: Pending, reason?: string): void {
    const index = indexOfItem(this.queue, pending);
    if (index >= 0) removeAt(this.queue, index);
    this.release(pending.size);
    pending.prepared?.();
    pending.prepared = undefined;
    if (reason !== undefined) this.refuse(reason, pending.contents);
    const waiting = pending.waiting;
    pending.waiting = undefined;
    if (waiting === undefined) return;
    const settledList = waiting.items();
    for (let i = 0; i < settledList.length; i++) settledList[i]();
  }

  private sleep(delay: number): Promise<void> {
    if (this.options.sleep !== undefined) return this.options.sleep(delay);
    return new saved.SafePromise<void>((resolve) => {
      this.wake = resolve;
      this.wait = startTimer(() => {
        this.wait = undefined;
        this.wake = undefined;
        resolve();
      }, delay);
    });
  }

  private async attempt(body: Buffer, timeoutMs: number): Promise<{ done: boolean; lost?: string; retryAfter?: number }> {
    const controller = new saved.AbortController();
    this.active = controller;
    try {
      const response = await safe(this.options.send({
        method: 'POST',
        url: this.url,
        headers: {
          'content-type': 'application/octet-stream',
          'content-encoding': 'gzip',
          'x-struct-ingest-key': this.options.ingestKey,
          'user-agent': this.options.userAgent,
        },
        body,
        timeoutMs,
        maxBytes: MAX_RESPONSE_BYTES,
        signal: saved.apply(saved.abortControllerSignal, controller, []) as AbortSignal,
      }));
      if (response.status >= 200 && response.status < 300) {
        this.status.okAt = this.now();
        this.status.latest = 'ok';
        return { done: true };
      }
      this.status.failureAt = this.now();
      this.status.failure = `http_${response.status}`;
      this.status.latest = 'failure';
      const retryable = response.status === 408 || response.status === 429 || response.status >= 500;
      if (!retryable) return { done: true, lost: 'rejected' };
      return { done: false, retryAfter: retryAfterMs(response.headers['retry-after'], Infinity) };
    } catch (error) {
      this.status.failureAt = this.now();
      this.status.failure = error instanceof HttpFailure ? error.code : 'transport_error';
      this.status.latest = 'failure';
      return { done: false };
    } finally {
      if (this.active === controller) this.active = undefined;
    }
  }
}

/** `X-Struct-Delivery`'s value: `key=value` pairs separated by `; `, at most 512 characters. */
export function deliveryHeader(status: DeliveryStatus, refusedSince: Record<string, number>, now: number): string | undefined {
  // Plain arithmetic, string concatenation and index loops over saved `Object.keys`: no array
  // iterator, `Math` function, `toFixed`, `RegExp` method, `sort`, `join` or `push` the app may
  // have replaced runs while a poll builds its headers.
  let value = 'v=1';
  const okAge = ageText(status.okAt, now);
  const failureAge = ageText(status.failureAt, now);
  if (okAge !== undefined) value += `; ok_age=${okAge}`;
  if (failureAge !== undefined) value += `; failure_age=${failureAge}`;
  if (status.failure !== undefined && isCode(status.failure)) value += `; failure=${status.failure}`;
  if (status.latest !== undefined) value += `; latest=${status.latest}`;
  // Reasons with a count, sorted by an insertion sort.
  const keys = saved.keys(refusedSince);
  const reasons: string[] = [];
  for (let i = 0; i < keys.length; i++) {
    const reason = keys[i];
    if (!(refusedSince[reason] > 0) || !isCode(reason)) continue;
    let at = reasons.length;
    while (at > 0 && reasons[at - 1] > reason) {
      put(reasons, at, reasons[at - 1]);
      at--;
    }
    put(reasons, at, reason);
  }
  if (reasons.length > 0) {
    let list = '';
    for (let i = 0; i < reasons.length; i++) list += `${i > 0 ? ',' : ''}${reasons[i]}:${refusedSince[reasons[i]]}`;
    value += `; refused=${list}`;
  }
  if (value === 'v=1') return undefined;
  return value.length <= 512 ? value : undefined;
}

/** Seconds since `at`, to one decimal, clamped to [0, 1e9]; undefined when there is no time. */
function ageText(at: number | undefined, now: number): string | undefined {
  if (at === undefined) return undefined;
  let seconds = (now - at) / 1000;
  if (!(seconds > 0)) seconds = 0;
  if (seconds > 1e9) seconds = 1e9;
  const tenths = saved.round(seconds * 10);
  const whole = (tenths - (tenths % 10)) / 10;
  return `${whole}.${tenths % 10}`;
}

/** `^[a-z0-9_]{1,64}$`, checked through the saved `charCodeAt`. */
function isCode(text: string): boolean {
  if (text.length < 1 || text.length > 64) return false;
  for (let i = 0; i < text.length; i++) {
    const c = saved.apply(saved.charCodeAt, text, [i]) as number;
    if (!((c >= 97 && c <= 122) || (c >= 48 && c <= 57) || c === 95)) return false;
  }
  return true;
}
