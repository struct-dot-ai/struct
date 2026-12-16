/**
 * Polls Struct's API for Observation configuration with the Python SDK's poller constants and wire contract
 * (`struct_sdk/_observations/poller.py`):
 *
 * - `GET {api}/api/observations/runtime/config?service=&environment=` answers a descriptor, or 304
 *   when the request names the held artifact (`X-Struct-Base-Artifact`) and its ETag
 *   (`If-None-Match`). A `disabled` descriptor is the client policy's withdrawal.
 * - `GET {api}/api/observations/runtime/artifacts/{artifactId}?service=&environment=` answers the
 *   package's gzip payload.
 * - Both carry the Bearer key and client/capability headers, plus native identity when available.
 *   Only configuration requests add `X-Struct-Delivery`, when there is status to report.
 *
 * Only the main thread polls, one request at a time, on `unref`'d timers. A failure of any kind
 * keeps the last configuration in force (freshness, in the runtime, decides whether it may still
 * capture) and backs off. Nothing here throws into the app.
 */
import { DEFAULT_OBSERVATION_POLL_INTERVAL_MS as POLL_INTERVAL_MS } from '../options.js';
import {
  byteLength,
  chain,
  matches,
  safe,
  saved,
  slice,
  startTimer,
  stopTimer,
  toJson,
  utf8,
} from './primordials.js';
import { HttpFailure, retryAfterMs, type HttpSend } from './http.js';
import type { Clocks } from './freshness.js';
import { INFLATE_BUSY, MAX_COMPRESSED_BYTES, MAX_DECODED_BYTES, resolveScopeId, SUPERSEDED } from './core/install.js';
import { sample, type ClockSample } from './core/temporary.js';

export const CONFIG_PATH = '/api/observations/runtime/config';
export const ARTIFACT_PATH = '/api/observations/runtime/artifacts/';
export const BASE_ARTIFACT_HEADER = 'X-Struct-Base-Artifact';
export const DELIVERY_HEADER = 'X-Struct-Delivery';

/** The Python SDK's `POLL_INTERVAL_SECONDS`, `POLL_JITTER` and `MAX_BACKOFF_SECONDS`. */
export { POLL_INTERVAL_MS };
export const POLL_JITTER = 0.2;
export const MAX_BACKOFF_MS = 30_000;
const MAX_TIMER_MS = 2_147_483_647;
const MAX_RETRY_AFTER_MS = 300_000;
const CONFIG_TIMEOUT_MS = 8_000;
const DOWNLOAD_TIMEOUT_MS = 60_000;
const MAX_DESCRIPTOR_BYTES = 64 * 1024;
const MAX_ERROR_BYTES = 4 * 1024;
const ARTIFACT_ID = /^[A-Za-z0-9_-]{1,64}$/;
const SENDABLE_ETAG = /^[\x21-\x7e]{1,256}$/;

export const CONFIGURATION_FORBIDDEN = 'configuration_forbidden';
export const CONFIGURATION_UNAVAILABLE = 'configuration_unavailable';

/** A full package, as the core's `init` takes it. */
export interface ConfigPackage {
  artifactId: string;
  revision: number;
  /** The descriptor's JSON, as received. */
  descriptor: Buffer;
  payload: Buffer;
  requestStarted: ClockSample | null;
}

export interface PolicyWithdrawal {
  code: string;
  message: string;
}

export interface ConfigClientOptions {
  clocks?: Clocks;
  /** The Struct API base URL. */
  apiUrl: string;
  apiKey: string;
  service: string;
  environment: string;
  /** `X-Struct-Client`, `X-Struct-Native`, `X-Struct-Capabilities`, and `User-Agent`. Replaced by `setIdentity`. */
  identity: Record<string, string>;
  send: HttpSend;
  /** A new package: the refusal's code, or null when it was applied. */
  onPackage(pkg: ConfigPackage): string | null | Promise<string | null>;
  onDisabled(withdrawal: PolicyWithdrawal): void;
  /** Any poll that kept or renewed the configuration, a 304 included. */
  onSuccess(): void | Promise<void>;
  onFailure(reason: string, code: string): void;
  /** `X-Struct-Delivery`'s value for the next request, if any. */
  deliveryStatus?: () => string | undefined;
  deliveryAnswered?: () => void;
  /** A contained fault in the scheduled poll, counted toward the runtime's fault limit. */
  onFault?: () => void;
  intervalMs?: number;
  random?: () => number;
}

class PollFailure extends Error {
  constructor(
    readonly reason: string,
    readonly code: string,
    readonly retryAfter?: number
  ) {
    super(code);
  }
}

function header(value: string | string[] | undefined): string | undefined {
  return saved.isArray(value) ? value[0] : value;
}

const SHA256_HEX = /^[0-9a-f]{64}$/;

export class ConfigClient {
  private timer: NodeJS.Timeout | undefined;
  private running = false;
  private polling = false;
  /** The poll running now, so `pollNow` can wait for it. */
  private inflight: Promise<number> | undefined;
  private generation = 0;
  private failures = 0;
  private etag: string | undefined;
  private artifactId: string | undefined;
  private installedIdentity: string | undefined;
  private installedScopeId: string | undefined;
  private disabled = false;
  /**
   * The withdrawal last reported (code and message). An unchanged one is reported once, even when
   * a proxy strips the ETag and every poll answers a full `200`; a successful package clears it.
   */
  private withdrawn: string | undefined;
  /** A package refused by identity, so the same bytes aren't downloaded again every poll. */
  private refused: { identity: string; code: string } | undefined;
  /** The poll's requests in flight, cancelled by `stop`. */
  private active: AbortController | undefined;
  private readonly interval: number;
  private readonly random: () => number;

  constructor(private options: ConfigClientOptions) {
    this.interval = options.intervalMs ?? POLL_INTERVAL_MS;
    this.random = options.random ?? (() => saved.mathRandom());
  }

  /** Starts polling: the first poll after a random part of one interval, as Python's. */
  start(): void {
    if (this.running) return;
    this.running = true;
    this.generation++;
    this.schedule(this.random() * this.interval);
  }

  /**
   * New identity headers for every later request (the core stopped, say). The held validator and
   * base artifact are forgotten, so the next answer is a full one decided for this identity, not
   * a `304` kept from the previous one.
   */
  setIdentity(identity: Record<string, string>): void {
    this.options.identity = identity;
    this.etag = undefined;
    this.artifactId = undefined;
    this.installedIdentity = undefined;
    this.installedScopeId = undefined;
    this.disabled = false;
    this.refused = undefined;
  }

  stop(): void {
    this.running = false;
    this.generation++;
    stopTimer(this.timer);
    this.timer = undefined;
    // The request in flight (a descriptor, or an artifact download of up to 256 MiB) ends now:
    // its socket closes and nothing it held stays reachable. The generation check keeps its
    // failure from being reported or anything from being applied.
    const active = this.active;
    this.active = undefined;
    if (active !== undefined) saved.apply(saved.abortControllerAbort, active, []);
  }

  /**
   * Polls now, after the poll already running (if any) ends, so the answer is one requested after
   * this call. Resolves when this poll ends.
   */
  async pollNow(): Promise<void> {
    while (this.polling && this.inflight !== undefined) await safe(chain(this.inflight, () => undefined, () => undefined));
    stopTimer(this.timer);
    this.timer = undefined;
    const delay = await safe(this.startPoll(this.generation));
    if (this.running) this.schedule(delay);
  }

  private startPoll(generation: number): Promise<number> {
    const poll = safe(this.pollGuarded(generation));
    this.inflight = poll;
    return poll;
  }

  /**
   * The next poll, on an `unref`'d timer made with the saved timer functions: an app that replaces
   * `setTimeout` or `unref` after startup can't stop polling or make it throw.
   */
  private schedule(delay: number): void {
    if (!this.running) return;
    const generation = this.generation;
    const bounded = delay > MAX_TIMER_MS ? MAX_TIMER_MS : delay > 0 ? delay : 0;
    try {
      this.timer = startTimer(() => this.tick(generation), bounded);
    } catch {
      // The saved timer functions failed (never seen): polling stops rather than throwing.
      this.timer = undefined;
      this.fault();
    }
  }

  /**
   * One scheduled poll. Its top level and each continuation are contained: a fault in any of them
   * is counted toward the runtime's fault limit and polling goes on at the backoff ceiling until
   * stop, so nothing here throws into the timer or leaves a rejection unhandled. Its promises are
   * `SafePromise`s, so an app that replaces `Promise.prototype.constructor` or
   * `Promise[Symbol.species]` after startup isn't consulted.
   */
  private tick(generation: number): void {
    try {
      this.timer = undefined;
      const polled = chain(
        this.startPoll(generation),
        (next) => next,
        () => {
          this.fault();
          return MAX_BACKOFF_MS;
        }
      );
      const scheduled = chain(polled, (next) => {
        try {
          if (generation === this.generation) this.schedule(next);
        } catch {
          this.fault();
          this.retryLater(generation);
        }
      });
      void chain(
        chain(scheduled, undefined, () => {
          this.fault();
          this.retryLater(generation);
        }),
        undefined,
        () => this.fault()
      );
    } catch {
      this.fault();
      this.retryLater(generation);
    }
  }

  /** After a contained fault: the next poll at the backoff ceiling, unless stopped or restarted. */
  private retryLater(generation: number): void {
    try {
      if (generation === this.generation) this.schedule(MAX_BACKOFF_MS);
    } catch {
      this.fault();
    }
  }

  private fault(): void {
    try {
      this.options.onFault?.();
    } catch {
      // Counting failed: the fault itself is still contained.
    }
  }

  private async pollGuarded(generation: number): Promise<number> {
    this.polling = true;
    try {
      await safe(this.poll(generation));
      if (generation !== this.generation) return this.interval;
      this.failures = 0;
      try {
        const ready = this.options.onSuccess();
        if (ready !== undefined) await safe(ready);
      } catch {
        // A callback fault must not end polling.
      }
      const next = this.interval * (1 - POLL_JITTER + this.random() * 2 * POLL_JITTER);
      return next > MAX_TIMER_MS ? MAX_TIMER_MS : next;
    } catch (error) {
      const failure =
        error instanceof PollFailure
          ? error
          : error instanceof HttpFailure
            ? new PollFailure(CONFIGURATION_UNAVAILABLE, error.code)
            : new PollFailure(CONFIGURATION_UNAVAILABLE, 'internal_error');
      this.failures++;
      if (generation === this.generation) safely(() => this.options.onFailure(failure.reason, failure.code));
      const doublings = this.failures < 16 ? this.failures : 16;
      const grown = this.interval * 2 ** doublings;
      const ceiling = grown < MAX_BACKOFF_MS ? grown : MAX_BACKOFF_MS;
      const delay = this.random() * ceiling;
      return failure.retryAfter === undefined || failure.retryAfter < delay ? delay : failure.retryAfter;
    } finally {
      this.polling = false;
    }
  }

  private url(path: string): string {
    const query = `service=${saved.encodeURIComponent(this.options.service)}&environment=${saved.encodeURIComponent(this.options.environment)}`;
    return `${this.options.apiUrl}${path}?${query}`;
  }

  private headers(): Record<string, string> {
    return {
      authorization: `Bearer ${this.options.apiKey}`,
      'accept-encoding': 'identity',
      ...this.options.identity,
    };
  }

  private async poll(generation: number): Promise<void> {
    const controller = new saved.AbortController();
    this.active = controller;
    try {
      await safe(this.pollWith(generation, saved.apply(saved.abortControllerSignal, controller, []) as AbortSignal));
    } finally {
      if (this.active === controller) this.active = undefined;
    }
  }

  private async pollWith(generation: number, signal: AbortSignal): Promise<void> {
    const headers = this.headers();
    let delivery: string | undefined;
    try {
      delivery = this.options.deliveryStatus?.();
    } catch {
      delivery = undefined;
    }
    if (delivery) headers[DELIVERY_HEADER] = delivery;
    let sentEtag = false;
    if (this.etag !== undefined && (this.artifactId !== undefined || this.disabled)) {
      // Disabled holds no base: the validator alone keeps "still disabled" cheap.
      if (this.artifactId !== undefined) headers[BASE_ARTIFACT_HEADER] = this.artifactId;
      headers['if-none-match'] = this.etag;
      sentEtag = true;
    }
    const requestStarted = sample(this.options.clocks);
    const response = await safe(this.options.send({
      method: 'GET',
      url: this.url(CONFIG_PATH),
      headers,
      timeoutMs: CONFIG_TIMEOUT_MS,
      maxBytes: MAX_DESCRIPTOR_BYTES,
      signal,
    }));
    if (delivery && (response.status === 200 || response.status === 304)) safely(() => this.options.deliveryAnswered?.());
    if (generation !== this.generation) return;
    if (response.status === 304 && sentEtag) return;
    if (response.status !== 200) throw failureFrom(response.status, response.body, response.headers['retry-after']);
    if (response.overflow) throw new PollFailure(CONFIGURATION_UNAVAILABLE, 'invalid_descriptor');
    const etagHeader = header(response.headers.etag);
    const etag = etagHeader !== undefined && matches(SENDABLE_ETAG, etagHeader) ? etagHeader : undefined;
    const descriptor = parseDescriptor(response.body, this.options.service, this.options.environment);
    if (this.installedScopeId !== undefined && descriptor.scopeId !== this.installedScopeId) {
      throw invalid('wrong_scope');
    }
    if (descriptor.kind === 'disabled') {
      this.disabled = true;
      this.artifactId = undefined;
      this.installedIdentity = undefined;
      this.installedScopeId = undefined;
      this.refused = undefined;
      this.etag = etag;
      const withdrawal = descriptor.scopeId + '\n' + descriptor.code + '\n' + descriptor.message;
      if (withdrawal === this.withdrawn) return;
      this.withdrawn = withdrawal;
      safely(() => this.options.onDisabled({ code: descriptor.code, message: descriptor.message }));
      return;
    }
    if (descriptor.artifactId === this.artifactId && !this.disabled) {
      if (descriptor.proof !== this.installedIdentity) throw invalid('stale_response');
      this.etag = etag;
      return;
    }
    const identity = descriptorIdentity(response.body);
    if (this.refused?.identity === identity) throw new PollFailure(CONFIGURATION_UNAVAILABLE, this.refused.code);
    const artifact = await safe(this.options.send({
      method: 'GET',
      url: this.url(ARTIFACT_PATH + saved.encodeURIComponent(descriptor.artifactId)),
      headers: this.headers(),
      timeoutMs: DOWNLOAD_TIMEOUT_MS,
      maxBytes: descriptor.compressedBytes,
      signal,
    }));
    if (generation !== this.generation) return;
    if (artifact.status !== 200) throw failureFrom(artifact.status, artifact.body, artifact.headers['retry-after']);
    if (artifact.overflow || byteLength(artifact.body) !== descriptor.compressedBytes) {
      throw new PollFailure(CONFIGURATION_UNAVAILABLE, 'size_mismatch');
    }
    const installing = this.options.onPackage({
      artifactId: descriptor.artifactId,
      revision: descriptor.revision,
      descriptor: response.body,
      payload: artifact.body,
      requestStarted,
    });
    const refusal = installing === null || typeof installing === 'string' ? installing : await safe(installing);
    if (generation !== this.generation) return;
    if (refusal !== null) {
      if (refusal !== 'hash_mismatch' && refusal !== SUPERSEDED && refusal !== INFLATE_BUSY) this.refused = { identity, code: refusal };
      throw new PollFailure(CONFIGURATION_UNAVAILABLE, refusal);
    }
    this.disabled = false;
    this.withdrawn = undefined;
    this.refused = undefined;
    this.artifactId = descriptor.artifactId;
    this.installedIdentity = descriptor.proof;
    this.installedScopeId = descriptor.scopeId;
    this.etag = etag;
  }
}

type Descriptor =
  | { kind: 'disabled'; scopeId: string; code: string; message: string }
  | {
      kind: 'full';
      scopeId: string;
      artifactId: string;
      revision: number;
      compressedBytes: number;
      payloadSha256: string;
      proof: string;
    };

function object(value: unknown): Record<string, unknown> {
  if (value === null || typeof value !== 'object' || saved.isArray(value)) throw invalid();
  return value as Record<string, unknown>;
}

function text(record: Record<string, unknown>, key: string): string {
  const value = record[key];
  if (typeof value !== 'string') throw invalid();
  return value;
}

function count(record: Record<string, unknown>, key: string): number {
  const value = record[key];
  if (typeof value !== 'number' || !saved.numberIsSafeInteger(value) || value < 0) throw invalid();
  return value;
}

function invalid(code = 'invalid_descriptor'): PollFailure {
  return new PollFailure(CONFIGURATION_UNAVAILABLE, code);
}

/** The descriptor's fields this client checks; the core checks the package itself. */
export function parseDescriptor(body: Buffer, service: string, environment: string): Descriptor {
  let record: Record<string, unknown>;
  try {
    record = object(saved.parseJson(utf8(body)));
  } catch {
    throw invalid();
  }
  if (record.format !== 'struct-config/1') throw invalid('unsupported_format');
  const scope = object(record.scope);
  const scopeId = resolveScopeId(scope);
  if (scopeId === null) throw invalid();
  if (text(scope, 'service') !== service || text(scope, 'environment') !== environment) throw invalid('wrong_scope');
  if (record.kind === 'disabled') {
    const reason = object(record.reason);
    return { kind: 'disabled', scopeId, code: text(reason, 'code'), message: slice(text(reason, 'message'), 0, 1024) };
  }
  // The server sends full packages only; the core takes nothing else.
  if (record.kind !== 'full') throw invalid('unsupported_capability');
  const result = object(record.result);
  const artifactId = text(result, 'artifactId');
  if (!matches(ARTIFACT_ID, artifactId)) throw invalid();
  const compressedBytes = count(record, 'compressedBytes');
  const decodedBytes = count(record, 'decodedBytes');
  if (compressedBytes > MAX_COMPRESSED_BYTES || decodedBytes > MAX_DECODED_BYTES) throw invalid('payload_too_large');
  const payloadSha256 = text(record, 'payloadSha256');
  if (!matches(SHA256_HEX, payloadSha256)) throw invalid();
  const revision = count(result, 'revision');
  const proof = toJson([scopeId, scope.service, scope.environment, scope.incarnation, revision, compressedBytes, decodedBytes, payloadSha256]);
  return { kind: 'full', scopeId, artifactId, revision, compressedBytes, payloadSha256, proof };
}

/**
 * What a refused package is remembered by: the descriptor as sent, but its `serverNow`, so a
 * corrected descriptor (another decoded size or incarnation for the same artifact) is tried again
 * and an unchanged one isn't.
 */
function descriptorIdentity(body: Buffer): string {
  try {
    const record = saved.parseJson(utf8(body)) as Record<string, unknown>;
    delete record.serverNow;
    return toJson(record);
  } catch {
    return utf8(body);
  }
}

function failureFrom(status: number, body: Buffer, retryAfter: string | string[] | undefined): PollFailure {
  let code = `http_${status}`;
  try {
    if (byteLength(body) <= MAX_ERROR_BYTES) {
      const detail = (saved.parseJson(utf8(body)) as { detail?: { code?: unknown } }).detail;
      if (detail && typeof detail.code === 'string') code = detail.code;
    }
  } catch {
    // Detail only; the status already says what happened.
  }
  // 401 and 403 are about the key or its grant; everything else says nothing about permission.
  const reason = status === 401 || status === 403 ? CONFIGURATION_FORBIDDEN : CONFIGURATION_UNAVAILABLE;
  return new PollFailure(reason, code, retryAfterMs(retryAfter, MAX_RETRY_AFTER_MS));
}

function safely(body: () => void): void {
  try {
    body();
  } catch {
    // A later stage's fault must not end polling.
  }
}
