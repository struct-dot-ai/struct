/**
 * The Observations guard runtime for Node.
 *
 * Installed on `globalThis[Symbol.for("struct.observations.runtime/1")]`. Transformed modules
 * register through its `module()`; modules that loaded before it left records in the lazy
 * registry's `modules`, which it adopts. Each record gets `enter`/`exit`, and the runtime writes a
 * nonzero value into a record's `slots[i]` while a definition is bound at site `i` and capture is
 * on. Guards call `enter` only for a nonzero slot.
 *
 * A guarded call goes: the core's `on_enter` (reserve, or complete), reads through the host
 * functions as the plan asks, the core's `on_exit`. Every callback runs inside one try/catch: a
 * fault is counted, and after `MAX_FAULTS` of them, or a trap, capture turns off for the process.
 *
 * The event loop serializes calls into the core: the controller tick runs on an `unref`'d timer on
 * the same loop. Only the main thread polls, sends and reports. A worker thread has a runtime of its
 * own (`worker-runtime.ts`) that captures and hands the rest to this one (`workers.ts`).
 */
import { isMainThread } from 'node:worker_threads';
import { gzipSync } from 'node:zlib';
import { createHash } from 'node:crypto';

import { getSharedObservationsState } from '../../global-state.js';
import { unchangedFiles } from '../transform/unchanged-files.js';
import { peekThreads } from '../worker-threads.js';
import { attachReaction, classifyAsyncReturn, Ending } from './async-ending.js';
import {
  append,
  chain,
  defineValue,
  indexOfItem,
  isObjectLike,
  keepAsyncContext,
  mapEntryList,
  mapValueList,
  matches,
  onNextPass,
  ownData,
  put,
  resolved,
  safe,
  saved,
  SavedSet,
  setItems,
  slice,
  startsWith,
  startTimer,
  stopTimer,
  toJson,
  utf8,
  viewLength,
} from './primordials.js';
import type { ConfigClient, PolicyWithdrawal } from './config-client.js';
import { Core, now, type Bound, type Frame, TERMINAL_GUARD, TERMINAL_ID_MAX, TOKEN_SPAN, TERMINAL_RESULT, TERMINAL_TIMED, WITHHELD, type CoreHealth, type PreparedPackage, type TraceContextReader } from './core/core.js';
import { MAX_RECORDS } from './core/codec.js';
import { finishSteps, inTurns, SUPERSEDED } from './core/install.js';
import type { ClockSample } from './core/temporary.js';
import type { Delivery, deliveryHeader } from './delivery.js';
import { Freshness, REUSE_NS, type Clocks } from './freshness.js';
import { Health, type HealthLogger } from './health.js';
import type { HttpSend } from './http.js';
import { CALLS, MAX_FAULTS } from './worker-memory.js';
import { Workers } from './workers.js';

export { MAX_FAULTS };

export const RUNTIME_SYMBOL = Symbol.for('struct.observations.runtime/1');
const STATE = Symbol('struct.observations.module');

/** Guarded functions one process registers; past it, the rest stay unguarded. Proposed. */
export const MAX_GUARDED_SITES = 100_000;
/**
 * Guarded calls open at once (entered, not yet exited) in one runtime. An async call suspended
 * in an `await` holds a core frame (with its receiver and arguments) until it exits, so a
 * call past this cap is not captured at all. Proposed; qualification may tune it.
 */
export const MAX_OPEN_CALLS = 4096;
const TICK_MS = 1_000;
const MAX_BATCHES_PER_TICK = 32;
/** How long an Observation's health shows lost records after the last one, so someone checking later sees it. */
const LOSS_SHOWN_MS = 5 * 60_000;
/** Why records were lost that `shutdown()` had no time or no working connection for, as Python names it. */
const ABANDONED = 'shutdown_abandoned';
const BATCH_RECORDS = 512;

export interface GuardSite {
  symbol: string;
  line?: number;
  column?: number;
  params: (string | null)[];
  async: boolean;
  kind: string;
}

export interface SkippedSite {
  symbol: string;
  reason: string;
}

interface ModuleState {
  /** The core's module reference; 0 until registered. */
  ref: number;
  /** How many of the module's sites were registered as guarded (the per-process cap). */
  guarded: number;
  plans: Record<number, number | TerminalSite> | null;
}

interface TerminalSite {
  epoch: number;
  reference: number;
  binding: Bound | null;
  enter(): number;
}

function guardSlot(plan: number | TerminalSite | undefined): number | TerminalSite {
  return typeof plan === 'object' && plan.binding === null ? plan.reference : plan ?? 0;
}

/** A configuration package, as the core takes it. */
export interface Package {
  descriptor: Uint8Array;
  payload: Uint8Array;
  requestStarted: ClockSample | null;
}

/** A transformed module's record (Seam A). */
export interface ModuleRecord {
  id: string;
  file: string;
  sites: GuardSite[];
  skipped: SkippedSite[];
  slots: (number | TerminalSite)[];
  enter?: (this: ModuleRecord, index: number, self: unknown, args: unknown[]) => number;
  exit?: (this: ModuleRecord, token: number, kind: number, value: unknown) => void;
  [STATE]?: ModuleState;
}


interface TerminalCall {
  reference: number;
  binding: Bound | null;
  enteredAt: number;
}

class OpenCalls implements TerminalCall {
  token = 0;
  reference = 0;
  binding: Bound | null = null;
  enteredAt = 0;
  nested = { __proto__: null } as unknown as Record<number, TerminalCall | undefined>;
  size = 0;
  next = -newEpoch() * TOKEN_SPAN;
  limit = this.next - TOKEN_SPAN;

  renewTokens(): void {
    this.next = -newEpoch() * TOKEN_SPAN;
    this.limit = this.next - TOKEN_SPAN;
  }

  clear(): void {
    this.token = 0;
    this.binding = null;
    this.nested = { __proto__: null } as unknown as Record<number, TerminalCall | undefined>;
    this.size = 0;
  }

  tokens(): number[] {
    const out = this.token === 0 ? [] : [this.token];
    const nested = saved.keys(this.nested);
    for (let i = 0; i < nested.length; i++) append(out, saved.Number(nested[i]));
    return out;
  }
}

export interface RuntimeOptions {
  apiUrl: string;
  apiKey: string;
  endpoint: string;
  service: string;
  environment: string;
  /** The process resource every batch carries. */
  resource: [string, string | number | boolean][];
  redaction?: import('./core/redaction.js').Redaction;
  sdkVersion: string;
  /** Struct's private logger, for health records. */
  logger: () => HealthLogger | undefined;
  /** Startup diagnostics (the SDK's internal logger). */
  log?: (message: string) => void;
  traceContext: TraceContextReader;
  /** What contacts Struct. A worker thread has none of it, so its capture code doesn't load it. */
  network?: { ConfigClient: typeof ConfigClient; Delivery: typeof Delivery; deliveryHeader: typeof deliveryHeader; send: HttpSend };
  clocks?: Clocks;
  intervalMs?: number;
  random?: () => number;
  /** Called after each capture, for Vercel's per-request flush. */
  onCapture?: () => void;
  /** For tests: the per-process cap on guarded functions. */
  maxGuardedSites?: number;
  /** For tests: the cap on calls open at once. */
  maxOpenCalls?: number;
}

export const CAPABILITIES = [
  'config:struct-config/1',
  'artifact:sil-definition/1',
  'package:full',
  'capture:ordinary-functions',
  'remote-disable',
];
/** Sent once the JS capture core started. */
export const NATIVE_CAPABILITY = 'native:node-js';
export const CLIENT_NAME = 'struct-sdk-node';
export const NATIVE_NAME = 'struct-observation-js';

/** The capability list, space-separated, built by index. */
function capabilities(coreLoaded: boolean): string {
  let out = '';
  for (let i = 0; i < CAPABILITIES.length; i++) out += (i > 0 ? ' ' : '') + CAPABILITIES[i];
  return coreLoaded ? `${out}${out === '' ? '' : ' '}${NATIVE_CAPABILITY}` : out;
}

/** The identity headers the config routes read (`X-Struct-Client`, `-Native`, `-Capabilities`). */
export function identityHeaders(sdkVersion: string, coreLoaded: boolean): Record<string, string> {
  const headers: Record<string, string> = {
    'user-agent': `${CLIENT_NAME}/${sdkVersion}`,
    'X-Struct-Client': `${CLIENT_NAME}/${sdkVersion}`,
    'X-Struct-Capabilities': capabilities(coreLoaded),
  };
  // The core is built from this package's source, so its version is the SDK's.
  if (coreLoaded) headers['X-Struct-Native'] = `${NATIVE_NAME}/${sdkVersion}; module=${sdkVersion}`;
  return headers;
}

function isGuardSite(value: unknown): value is GuardSite {
  if (!isObjectLike(value)) return false;
  const site = value as Partial<GuardSite>;
  return typeof site.symbol === 'string' && saved.isArray(site.params) && typeof site.kind === 'string';
}

/** A record's shape, checked before the runtime trusts it. */
function isModuleRecord(value: unknown): value is ModuleRecord {
  if (!isObjectLike(value) || saved.isProxy(value)) return false;
  const record = value as Partial<ModuleRecord>;
  return (
    typeof record.id === 'string' &&
    saved.isArray(record.sites) &&
    saved.isArray(record.slots) &&
    record.slots.length === record.sites.length &&
    allGuardSites(record.sites)
  );
}

/** Every element is a guard site, checked by index. */
function allGuardSites(sites: readonly unknown[]): boolean {
  for (let i = 0; i < sites.length; i++) if (!isGuardSite(sites[i])) return false;
  return true;
}

/** A module's skip reasons as `{ symbol, reason }`, well-formed ones only, by index. */
function skipReasons(list: unknown): { symbol: string; reason: string }[] {
  const out: { symbol: string; reason: string }[] = [];
  if (!saved.isArray(list)) return out;
  for (let i = 0; i < list.length; i++) {
    const skip = list[i] as SkippedSite;
    if (isObjectLike(skip) && typeof skip.symbol === 'string' && typeof skip.reason === 'string') append(out, { symbol: skip.symbol, reason: skip.reason });
  }
  return out;
}

/** The descriptor's `scope.incarnation`, or '' when it names none (the core took it, so it parses). */
export function incarnationOf(descriptor: Uint8Array): string {
  try {
    const parsed = saved.parseJson(utf8(descriptor)) as { scope?: { incarnation?: unknown } };
    const incarnation = parsed.scope?.incarnation;
    return typeof incarnation === 'string' ? incarnation : '';
  } catch {
    return '';
  }
}

/**
 * A full package with no records: what the core holds once the client policy withdraws it, the
 * configuration expires or shutdown begins. It names the incarnation the core holds, so the core
 * checks it as a later package of that scope and keeps what it holds for the checks to come.
 */
function emptyPackage(incarnation: string): { descriptor: Buffer; payload: Buffer } {
  const descriptor = {
    format: 'struct-config/1',
    scope: { incarnation },
    kind: 'full',
    compressedBytes: EMPTY_PAYLOAD_BYTES,
    decodedBytes: 0,
    payloadSha256: EMPTY_PAYLOAD_SHA256,
  };
  return { descriptor: saved.apply(saved.bufferFrom, undefined, [toJson(descriptor)]) as Buffer, payload: EMPTY_PAYLOAD };
}

// The empty payload and its hash depend on nothing: made once, at load.
const EMPTY_PAYLOAD = gzipSync(Buffer.alloc(0));
const EMPTY_PAYLOAD_BYTES = EMPTY_PAYLOAD.length;
const EMPTY_PAYLOAD_SHA256 = createHash('sha256').update(EMPTY_PAYLOAD).digest('hex');

const WeakRefCtor = (globalThis as { WeakRef?: WeakRefConstructor }).WeakRef;

/**
 * A lazy-registry entry's record: version 2 holds records through `WeakRef`s; version 1 holds them.
 * The saved `deref` is the brand check (no `instanceof`, so no `WeakRef[Symbol.hasInstance]` an app
 * adds after load runs): it throws for anything but a `WeakRef`, which is then a direct record.
 */
function derefEntry(entry: unknown): unknown {
  if (saved.weakRefDeref === undefined || !isObjectLike(entry) || saved.isProxy(entry)) return entry;
  try {
    return saved.apply(saved.weakRefDeref, entry, []);
  } catch {
    return entry;
  }
}

/** Holds a record the way the header does: weakly, when `WeakRef` exists. */
function weakEntry(record: object): unknown {
  return WeakRefCtor !== undefined ? new WeakRefCtor(record) : record;
}

/**
 * A registry the runtime creates when no module made one yet, in the header's own shape (version
 * 2), so modules that load after the runtime stops register in it. It holds no function: the
 * headers push to `modules` and write `skipped` themselves.
 */
function newRegistry(): Record<string, unknown> {
  return { v: 2, modules: [], skipped: { __proto__: null } };
}

/**
 * The lazy registry's `skipped` entries (`{ id, file, skipped }` per module ID): modules with
 * skipped functions, kept even when no guarded function keeps the module's record alive.
 */
function skippedEntries(registry: Record<string, unknown>): { id: string; file: unknown; skipped: unknown }[] {
  try {
    const map = registry.skipped;
    if (!isObjectLike(map) || saved.isProxy(map)) return [];
    const entries: { id: string; file: unknown; skipped: unknown }[] = [];
    const keys = saved.keys(map);
    for (let i = 0; i < keys.length; i++) {
      const key = keys[i];
      const found = ownData(map, key);
      const entry = found.found && !found.blocked ? found.value : undefined;
      if (!isObjectLike(entry) || saved.isProxy(entry)) continue;
      const id = ownData(entry, 'id');
      const file = ownData(entry, 'file');
      const skipped = ownData(entry, 'skipped');
      if (!id.found || id.blocked || id.value !== key) continue;
      append(entries, {
        id: key,
        file: file.found && !file.blocked ? file.value : '',
        skipped: skipped.found && !skipped.blocked ? skipped.value : [],
      });
    }
    return entries;
  } catch {
    return [];
  }
}

/** Whether two registrations of one module ID left the same functions unguarded, for the same reasons. */
function sameSkipped(a: unknown, b: unknown): boolean {
  // Sorted keys built by index and an insertion sort: registration runs no replaceable built-in.
  const normalized = (list: unknown): string[] => {
    const reasons = skipReasons(list);
    const keys: string[] = [];
    for (let i = 0; i < reasons.length; i++) {
      const key = `${reasons[i].symbol}\u0000${reasons[i].reason}`;
      let at = keys.length;
      while (at > 0 && keys[at - 1] > key) {
        put(keys, at, keys[at - 1]);
        at--;
      }
      put(keys, at, key);
    }
    return keys;
  };
  const x = normalized(a);
  const y = normalized(b);
  if (x.length !== y.length) return false;
  for (let i = 0; i < x.length; i++) if (x[i] !== y[i]) return false;
  return true;
}

/** Whether two registrations of one module ID describe the same guard sites. */
function sameSites(a: readonly GuardSite[], b: readonly GuardSite[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    const x = a[i];
    const y = b[i];
    if (
      x.symbol !== y.symbol ||
      x.line !== y.line ||
      x.column !== y.column ||
      x.kind !== y.kind ||
      (x.async === true) !== (y.async === true) ||
      x.params.length !== y.params.length
    ) {
      return false;
    }
    for (let p = 0; p < x.params.length; p++) if (x.params[p] !== y.params[p]) return false;
  }
  return true;
}

/** `Symbol.for` key of the load-time entry's status (`../load-hook.ts`), read without loading it. */
const LOAD_HOOK_STATUS = Symbol.for('struct.observations.load-hook/1');

const REFUSAL_CODE = /^[a-z_]{1,64}$/;

/** The load-time entry's refusal reason, when it ran in this process and installed nothing. */
function loadHookRefusal(): string | undefined {
  const status = (globalThis as unknown as Record<symbol, unknown>)[LOAD_HOOK_STATUS];
  if (!isObjectLike(status) || saved.isProxy(status)) return undefined;
  const installed = ownData(status, 'installed');
  const reason = ownData(status, 'reason');
  if (!installed.found || installed.blocked || installed.value !== false) return undefined;
  return reason.found && !reason.blocked && typeof reason.value === 'string' && matches(REFUSAL_CODE, reason.value)
    ? reason.value
    : 'install_error';
}

/** True when the load-time entry installed its hook in this process. */
function loadHookInstalled(): boolean {
  try {
    const status = (globalThis as unknown as Record<symbol, unknown>)[LOAD_HOOK_STATUS];
    if (!isObjectLike(status) || saved.isProxy(status)) return false;
    const installed = ownData(status, 'installed');
    return installed.found && !installed.blocked && installed.value === true;
  } catch {
    return false;
  }
}

type SharedCounters = { epoch: number; token: number };

function isCounters(value: unknown): value is SharedCounters {
  return (
    value !== null &&
    typeof value === 'object' &&
    typeof (value as SharedCounters).epoch === 'number' &&
    typeof (value as SharedCounters).token === 'number'
  );
}

/**
 * Ensures a durably cross-dialect-shared Observations state and `{ epoch, token }`
 * counter exist (on `globalThis[STRUCT_STATE_KEY].observations` or, when the state
 * root is frozen, on a non-enumerable slot of `globalThis[RUNTIME_SYMBOL]`).
 * Returns `undefined` if neither can hold writable shared accounting so `start()`
 * fails closed and leaves capture disabled.
 */
function ensureSharedCounters(): SharedCounters | undefined {
  const obs = getSharedObservationsState();
  if (obs === undefined) return undefined;
  try {
    const current = obs.counters;
    if (isCounters(current)) return current;
    const fresh: SharedCounters = { epoch: 0, token: 0 };
    defineValue(obs, 'counters', fresh);
    return fresh;
  } catch {
    return undefined;
  }
}

/**
 * Epochs are process-wide and never reused, kept in the shared Observations state
 * so the ESM and CommonJS copies of the SDK share them: a runtime takes a new epoch
 * when it starts, stops or fails, and each token table's base comes from one, so a
 * call suspended in an `await` across a restart (even one that hands the guards to
 * the other copy) exits with a token no later runtime handed out, and can't end
 * another call.
 */
function counters(): SharedCounters {
  const shared = ensureSharedCounters();
  if (shared !== undefined) return shared;
  return { epoch: 0, token: 0 };
}

export function newEpoch(): number {
  return ++counters().epoch;
}


/** Calls a diagnostic sink that the host may have made throw (`console.warn`, say). */
function quietly(log: ((message: string) => void) | undefined, message: string): void {
  try {
    log?.(message);
  } catch {
    // A diagnostic never changes what the runtime does.
  }
}

/** The first candidate's code that isn't null, by index. */
function firstCandidateCode(candidates: unknown): string | undefined {
  if (!saved.isArray(candidates)) return undefined;
  for (let i = 0; i < candidates.length; i++) {
    const code = (candidates[i] as { code?: string | null }).code;
    if (code !== null && code !== undefined) return code;
  }
  return undefined;
}

/**
 * A plain promise an async function returned settled. Module-level, so a pending reaction keeps
 * only its numbers (epoch, the core's token, the withheld handle numbers), never a runtime or its
 * core: a promise that never settles can't keep a stopped runtime alive.
 */
function settleReaction(epoch: number, coreToken: number, kind: 0 | 1, value: unknown): void {
  activeRuntime?.settle(epoch, coreToken, kind, value);
}

/**
 * Attaches the settlement reaction. Its own function, so the closures' scope holds only these
 * numbers, not the caller's locals (a closure keeps its whole enclosing scope alive in V8).
 */
function attachSettlement(promise: Promise<unknown>, epoch: number, coreToken: number): boolean {
  return attachReaction(
    promise,
    (value) => settleReaction(epoch, coreToken, 0, value),
    (reason) => settleReaction(epoch, coreToken, 1, reason)
  );
}

const EMPTY_ARGS: unknown[] = [];
/** `now()`'s clock, read in place on the guard's own paths. */
const hrtimeBigint = saved.hrtimeBigint;
const toNumber = saved.Number;
const dateNow = saved.dateNow;

/** The one runtime that captures in this process, or undefined. */
let activeRuntime: ObservationsRuntime | undefined;

export class ObservationsRuntime {
  protected core: Core | undefined;
  private coreFailure: string | undefined;
  private epoch = newEpoch();
  protected readonly modules: ModuleRecord[] = [];
  /** The record kept for each module ID: a reloaded module registers only once. */
  private readonly byId: Map<string, ModuleRecord> = new saved.Map<string, ModuleRecord>();
  /**
   * Other records of a kept module ID with the same sites, left in the lazy registry by a module
   * evaluated again before the runtime started: their guards share the kept record's state and
   * get the same slot values.
   */
  private readonly aliases: Map<ModuleRecord, unknown[]> = new saved.Map<ModuleRecord, unknown[]>();
  /** Modules that loaded during a core call, registered when it ends. */
  private readonly waitingRegistrations: ModuleRecord[] = [];
  /** Work that can't enter the core during a core call, run when it ends (in this order). */
  private unbindWhenOut = false;
  private readonly afterCore: (() => void)[] = [];
  private registering = false;
  protected bound: Set<ModuleRecord> = new saved.Set<ModuleRecord>();
  private installation: object | undefined;
  private publishedSelections: CoreHealth['selections'] | undefined;
  private pendingSelections: CoreHealth['selections'] | undefined;
  private guardedSites = 0;
  protected readonly invocations = new OpenCalls();
  private readonly maxOpenCalls: number;
  /** Calls that may be open here whatever other threads have open. */
  protected ownCalls: number;
  /** Calls not captured because `MAX_OPEN_CALLS` were open. */
  protected openCallsRefused = 0;
  /** The last applied package, to load again when stale configuration is renewed. */
  protected lastPackage: Package | undefined;
  /** True while the core holds no bindings because configuration went stale. */
  protected expired = false;
  protected capturing = false;
  protected configApplied = false;
  /** The incarnation of the last package the core took, for the empty package that unbinds. */
  protected incarnation = '';
  /** The empty package for this incarnation, made when a package applies: unbinding builds nothing. */
  private empty: { incarnation: string; descriptor: Buffer; payload: Buffer } | undefined;
  private withdrawn = false;
  private stopped = false;
  private quiesced = false;
  protected inCore = false;
  private faults = 0;
  private tickTimer: NodeJS.Timeout | undefined;
  /** Expires configuration at the freshness window's end, so an untimed call's enter reads a field instead of a clock. */
  private freshnessTimer: NodeJS.Timeout | undefined;
  private continuation: NodeJS.Timeout | undefined;
  /** A batch is to be sent on the next pass of the event loop. */
  private waking = false;
  /** The last tick asked for everything waiting to go, however little. */
  private due = false;
  /** The Observations `reportUnsent` last found with records unsent. */
  private unsent = new SavedSet<string>();
  /** Runs an early send outside the captured call that made it ready: nothing it starts inherits that request's context. */
  private readonly inOwnContext = keepAsyncContext();
  protected readonly freshness: Freshness;
  readonly health: Health;
  private client: ConfigClient | undefined;
  /** The main thread's only: nothing that uses it runs in a worker thread. */
  private delivery!: Delivery;
  /** Capture in worker threads, once the core exists. */
  private workers: Workers | undefined;
  private readonly reportedFiles: Set<string> = new saved.Set<string>();
  private readonly selections: Map<string, string> = new saved.Map<string, string>();
  private refusedAnswered: Record<string, number> = {};
  private refusedSent: Record<string, number> = {};
  /** Resolves once the core loaded or failed to. */
  ready: Promise<void>;

  protected constructor(private readonly options: RuntimeOptions) {
    this.maxOpenCalls = options.maxOpenCalls ?? MAX_OPEN_CALLS;
    this.ownCalls = this.maxOpenCalls / 2;
    this.freshness = new Freshness(options.clocks);
    this.health = Health.shared(options.logger);
    if (options.network !== undefined) this.delivery = new options.network.Delivery({
      endpoint: options.endpoint,
      ingestKey: options.apiKey,
      userAgent: `${CLIENT_NAME}/${options.sdkVersion}`,
      send: options.network.send,
      random: options.random,
      onLost: (contents, reason) => {
        if (this.core === undefined) return false;
        this.core.loseBatch(contents, reason);
        return true;
      },
      onRoom: () => this.wake(),
    });
    // Loading starts once the runtime owns the guards (`start`); until then it is ready at once.
    this.ready = resolved(undefined);
  }

  /**
   * Installs the runtime on the global symbol and starts it, unless this is a worker thread or
   * another runtime already owns the process. Never throws.
   */
  static start(options: RuntimeOptions): ObservationsRuntime | undefined {
    try {
      // A worker thread's runtime starts by itself (`worker-link.ts`), and `startObservations` already
      // declined there: this only guards a direct start.
      if (!isMainThread) return undefined;
      // One owner per process: a second `struct.init()` (another StructSDK, or the other copy of
      // the SDK) gets no runtime, so shutting it down can't stop the first one's Observations.
      if (activeRuntime !== undefined && !activeRuntime.stopped) {
        quietly(options.log, 'Observations: already running in this process; this init() does not start them again');
        return undefined;
      }
      const holder = globalThis as unknown as Record<symbol, unknown>;
      let registry = holder[RUNTIME_SYMBOL] as Record<string, unknown> | undefined;
      if (registry !== undefined && (!isObjectLike(registry) || saved.isProxy(registry))) {
        quietly(options.log, 'Observations: the guard runtime symbol holds something else; not starting');
        return undefined;
      }
      if (registry !== undefined && typeof registry.module === 'function') {
        // A runtime (this copy's or the other copy's) owns the guards in this process.
        quietly(options.log, 'Observations: another Struct SDK runtime owns the guards in this process');
        return undefined;
      }
      if (registry === undefined) {
        registry = newRegistry();
        defineValue(globalThis, RUNTIME_SYMBOL, registry);
      }
      if (ensureSharedCounters() === undefined) {
        quietly(options.log, 'Observations: shared epoch counters could not be initialized; not starting');
        return undefined;
      }
      const runtime = new ObservationsRuntime(options);
      const installed = registry;
      const added: string[] = [];
      try {
        defineValue(installed, 'owner', runtime);
        append(added, 'owner');
        defineValue(installed, 'module', (id: unknown, file: unknown, sites: unknown, skipped: unknown) => runtime.module(id, file, sites, skipped));
        append(added, 'module');
      } catch {
        // A frozen or locked registry: take back only what this runtime added, and start nothing
        // (no load, no timer, no polling), so a later start can succeed once it is fixed.
        for (let i = 0; i < added.length; i++) {
          try {
            delete installed[added[i]];
          } catch {
            // Nothing more to undo.
          }
        }
        runtime.stopped = true;
        runtime.health.release(options.logger);
        quietly(options.log, 'Observations: the guard registry could not be installed; not starting');
        return undefined;
      }
      try {
        activeRuntime = runtime;
        const lazy = registry.modules;
        // Version 2 holds records through WeakRefs; a collected one is gone with its module.
        if (saved.isArray(lazy)) {
          for (let i = 0; i < lazy.length; i++) {
            const record = derefEntry(lazy[i]);
            if (record !== undefined) runtime.adopt(record);
          }
        }
        // Modules whose skip reasons outlived their record (or that guard nothing) register with no
        // sites, so a definition naming a skipped function gets its reason, not a missing target.
        const known = new SavedSet<string>();
        for (let i = 0; i < runtime.modules.length; i++) known.add(runtime.modules[i].id);
        const entries = skippedEntries(registry);
        for (let i = 0; i < entries.length; i++) {
          if (!known.has(entries[i].id)) runtime.module(entries[i].id, entries[i].file, [], entries[i].skipped);
        }
        // Adopted records stay reachable through the runtime; the lazy list is no longer needed.
        if (saved.isArray(lazy)) lazy.length = 0;
        runtime.tickTimer = startTimer(() => runtime.tick(), TICK_MS, { repeat: true });
      } catch {
        // Anything after installing failed (a frozen lazy list, a record that throws): take back
        // ownership and what adoption attached, keep the lazy records, and start nothing.
        runtime.rollBack(installed);
        runtime.health.release(options.logger);
        quietly(options.log, 'Observations: the guard registry could not be adopted; not starting');
        return undefined;
      }
      // Never rejects: a failure inside is contained and reported, and nobody awaits it at startup.
      runtime.ready = chain(runtime.load(), undefined, () => undefined);
      return runtime;
    } catch {
      return undefined;
    }
  }

  private async load(): Promise<void> {
    // Capture already turned off for the process (faults counted while the lazy modules were
    // adopted, before the core existed): the core stays unused, and the client polls without the
    // native capability.
    if (this.coreFailure === undefined) {
      try {
        const core = new Core(this.options.traceContext, newEpoch() * TOKEN_SPAN, this.options.clocks, this.delivery, MAX_BATCHES_PER_TICK, this.health);
        core.onBatchReady = () => this.wake();
        const failure = core.configure({ resource: this.options.resource, schema_url: '', redaction: this.options.redaction, batch_records: BATCH_RECORDS });
        if (failure !== null) {
          this.coreFailed(failure);
        } else {
          this.core = core;
          // A failure an earlier runtime reported in this process has ended.
          this.health.recover('process:core');
          for (let i = 0; i < this.modules.length; i++) this.register(this.modules[i]);
          const threads = peekThreads();
          if (threads !== undefined) {
            this.workers = new Workers(threads, core, () => this.readWorkers());
            this.readWorkers();
          }
        }
      } catch {
        if (this.coreFailure === undefined) this.coreFailed('core_load_failed');
      }
    }
    const { network } = this.options;
    if (this.stopped || this.quiesced || network === undefined) return;
    // Without a core the client still polls, without the native capability, so the server's
    // policy denies it and Struct can see why.
    this.client = new network.ConfigClient({
      clocks: this.options.clocks,
      apiUrl: this.options.apiUrl,
      apiKey: this.options.apiKey,
      service: this.options.service,
      environment: this.options.environment,
      identity: identityHeaders(this.options.sdkVersion, this.core !== undefined),
      send: network.send,
      intervalMs: this.options.intervalMs,
      random: this.options.random,
      onPackage: (pkg) => this.applyPackage(pkg),
      onDisabled: (withdrawal) => this.withdraw(withdrawal),
      onSuccess: () => this.polled(),
      onFailure: (reason, code) => this.health.report('configuration', code, reason),
      onFault: () => this.fault(),
      deliveryStatus: () => this.deliveryStatus(),
      deliveryAnswered: () => {
        this.refusedAnswered = this.refusedSent;
      },
    });
    this.client.start();
  }

  private coreFailed(code: string): void {
    this.coreFailure = code;
    quietly(this.options.log, `Observations: the capture core could not start (${code}); guards stay dormant`);
    this.health.report('process:core', code, 'installation_failed');
  }

  // ---------------------------------------------------------------------------------------------
  // Seam A

  /** Undoes a start that failed after installing: ownership, attached state and the timer. */
  private rollBack(registry: Record<string, unknown>): void {
    this.stopped = true;
    if (activeRuntime === this) activeRuntime = undefined;
    stopTimer(this.tickTimer, true);
    this.tickTimer = undefined;
    stopTimer(this.freshnessTimer);
    this.freshnessTimer = undefined;
    const all = this.allRecords();
    for (let r = 0; r < all.length; r++) {
      const record = all[r];
      try {
        // primordials: the header's own slot elements already exist, so no inherited setter runs
        for (let i = 0; i < record.slots.length; i++) record.slots[i] = 0;
        delete record[STATE];
        delete (record as { enter?: unknown }).enter;
        delete (record as { exit?: unknown }).exit;
      } catch {
        // A record that can't be changed stays dormant: its slots are zero or unwritable.
      }
    }
    const keys = ['module', 'owner'];
    for (let i = 0; i < keys.length; i++) {
      const key = keys[i];
      try {
        if (key === 'module' || registry.owner === this) delete registry[key];
      } catch {
        // Nothing more to undo.
      }
    }
  }

  /** A transformed module registers (header code). Returns its record, or undefined. */
  module(id: unknown, file: unknown, sites: unknown, skipped: unknown): ModuleRecord | undefined {
    try {
      // Saved operations and index loops throughout: a module that loads after the app replaced
      // built-ins registers without running any of them.
      if (typeof id !== 'string' || !saved.isArray(sites) || !allGuardSites(sites)) return undefined;
      const known = saved.apply(saved.mapGet, this.byId, [id]) as ModuleRecord | undefined;
      if (known !== undefined) return this.reloaded(known, typeof file === 'string' ? file : '', sites as GuardSite[], skipped);
      const slots: number[] = [];
      for (let i = 0; i < sites.length; i++) put(slots, i, 0);
      const record: ModuleRecord = {
        id,
        file: typeof file === 'string' ? file : '',
        sites: sites as GuardSite[],
        skipped: saved.isArray(skipped) ? (skipped as SkippedSite[]) : [],
        slots,
      };
      this.keepSkipReasons(record);
      this.attach(record);
      return record;
    } catch {
      this.fault();
      return undefined;
    }
  }

  /** A record a module left in the lazy registry before the runtime started. */
  private adopt(record: unknown): void {
    try {
      if (!isModuleRecord(record) || record[STATE] !== undefined) return;
      // A module evaluated again before the runtime started: one core registration per module
      // ID; an equivalent copy shares it, a changed one stays dormant and is reported.
      const known = saved.apply(saved.mapGet, this.byId, [record.id]) as ModuleRecord | undefined;
      if (known !== undefined) {
        if (!saved.isArray(record.skipped)) record.skipped = [];
        if (typeof record.file !== 'string') record.file = '';
        this.alias(known, record);
        return;
      }
      if (!saved.isArray(record.skipped)) record.skipped = [];
      if (typeof record.file !== 'string') record.file = '';
      this.attach(record);
    } catch {
      this.fault();
    }
  }

  protected attach(record: ModuleRecord): void {
    saved.defineProperty(record, 'enter', { __proto__: null, value: ObservationsRuntime.enterGuard, writable: true, configurable: true, enumerable: false } as PropertyDescriptor);
    saved.defineProperty(record, 'exit', { __proto__: null, value: ObservationsRuntime.exitGuard, writable: true, configurable: true, enumerable: false } as PropertyDescriptor);
    record[STATE] = { ref: 0, guarded: 0, plans: null };
    append(this.modules, record);
    saved.apply(saved.mapSet, this.byId, [record.id, record]);
    this.health.recover('process:transform');
    if (this.core !== undefined) this.register(record);
  }

  private register(record: ModuleRecord): void {
    // A module that loads during a core call (from a trace context reader, say) registers once
    // that call ends: the core refuses re-entry, and the outer call's state must stay.
    if (this.inCore) {
      if (indexOfItem(this.waitingRegistrations, record) < 0) append(this.waitingRegistrations, record);
      return;
    }
    const core = this.core;
    const state = record[STATE];
    if (core === undefined || state === undefined || state.ref !== 0) return;
    const count = record.sites.length;
    const cap = this.options.maxGuardedSites ?? MAX_GUARDED_SITES;
    const guarded = saved.max(0, saved.min(count, cap - this.guardedSites));
    const sites: unknown[] = [];
    for (let i = 0; i < guarded; i++) {
      const site = record.sites[i];
      append(sites, { symbol: site.symbol, line: site.line, column: site.column, params: site.params, async: site.async === true, kind: site.kind });
    }
    const unguarded = skipReasons(record.skipped);
    // Past the per-process cap: a definition naming one gets `unsupported_capability`.
    for (let i = guarded; i < count; i++) append(unguarded, { symbol: record.sites[i].symbol, reason: 'unsupported_capability' });
    this.inCore = true;
    try {
      state.ref = core.registerModule(record.id, { file: record.file, sites, unguarded });
      state.guarded = guarded;
    } finally {
      this.leaveCore();
    }
    if (state.ref !== 0) this.guardedSites += guarded;
    this.reconcileGuardCap();
    // Registering rebinds: this module's references, and those of every module already bound.
    this.refresh(record);
    const bound = setItems(this.bound);
    for (let i = 0; i < bound.length; i++) if (bound[i] !== record) this.refresh(bound[i]);
  }

  /**
   * A module ID already registered loads again (a cleared CommonJS cache, a hot reload). The
   * same guard sites share the kept record, so retained state doesn't grow; changed sites stay
   * dormant (the core binds one version of a module) and are reported for that file.
   */
  private reloaded(known: ModuleRecord, file: string, sites: GuardSite[], skipped: unknown): ModuleRecord | undefined {
    if (sameSites(known.sites, sites) && sameSkipped(known.skipped, skipped)) return known;
    this.health.report(`transform:${file || known.file}`, 'duplicate_module', 'incompatible');
    return undefined;
  }

  /** `process:guard_cap` holds while any registered module has sites past the cap. */
  private reconcileGuardCap(): void {
    let over = false;
    for (let i = 0; i < this.modules.length; i++) {
      const state = this.modules[i][STATE];
      if (state !== undefined && state.ref !== 0 && state.guarded < this.modules[i].sites.length) over = true;
    }
    if (over) this.health.report('process:guard_cap', 'guard_cap_exceeded', 'capacity_rejected');
    else this.health.recover('process:guard_cap');
  }

  /** Expires stale configuration; a fault here never escapes a guard's callback. */
  private expireIfStale(at?: number, enteredAt?: number): void {
    try {
      if (!this.freshness.fresh(at, enteredAt)) this.expire();
    } catch {
      this.fault();
    }
  }

  /** Whether a site has a definition bound. */
  protected planned(record: ModuleRecord, index: number): boolean {
    return record[STATE]?.plans?.[index] !== undefined;
  }

  /** Makes this the runtime the guards call. */
  protected activate(): void {
    activeRuntime = this;
  }

  /** Reads a module's plan references again and writes its slots. */
  protected refresh(record: ModuleRecord): void {
    const core = this.core;
    const state = record[STATE];
    if (core === undefined || state === undefined || state.ref === 0) return;
    const plans = this.plansFor(state, core.bind(state.ref, state.guarded), core.terminalBound);
    state.plans = plans;
    if (plans !== null) saved.apply(saved.setAdd, this.bound, [record]);
    else saved.apply(saved.setDelete, this.bound, [record]);
    this.writeSlots(record);
  }

  private plansFor(state: ModuleState, refs: Uint32Array | undefined, terminals: Core['terminalBound']): ModuleState['plans'] {
    if (refs === undefined) return null;
    let plans: ModuleState['plans'] = null;
    const count = viewLength(refs);
    for (let i = 0; i < count; i++) {
      const reference = refs[i];
      if (reference === 0) continue;
      plans ??= { __proto__: null } as unknown as Record<number, number | TerminalSite>;
      if ((reference & TERMINAL_GUARD) === 0) {
        plans[i] = reference;
      } else {
        const old = state.plans?.[i];
        plans[i] = typeof old === 'object' && old.reference === reference ? old : {
          epoch: this.epoch,
          reference,
          binding: (reference & TERMINAL_TIMED) !== 0 ? terminals[reference & TERMINAL_ID_MAX] ?? null : null,
          enter: ObservationsRuntime.enterTerminal,
        };
      }
    }
    return plans;
  }

  /** Writes a record's slots and its aliases', through saved built-ins and index loops only. */
  protected writeSlots(record: ModuleRecord): void {
    const state = record[STATE];
    if (state === undefined) return;
    const on = this.capturing;
    // primordials: the header's own slot elements already exist, so no inherited setter runs
    for (let i = 0; i < record.slots.length; i++) record.slots[i] = on ? guardSlot(state.plans?.[i]) : 0;
    const aliases = this.liveAliases(record);
    for (let a = 0; a < aliases.length; a++) {
      const holder = aliases[a];
      // primordials: the header's own slot elements already exist, so no inherited setter runs
      for (let i = 0; i < holder.slots.length; i++) holder.slots[i] = on ? guardSlot(state.plans?.[i]) : 0;
    }
  }

  /**
   * Keeps a module's skip reasons as plain data in the registry's `skipped` map, as a header does
   * when no runtime owns the registry: the runtime hands records back weakly when it stops, and a
   * module with no guarded function keeps no record alive, so the next runtime reads them here.
   * A module with no skipped function clears an older copy's reasons.
   */
  private keepSkipReasons(record: ModuleRecord): void {
    try {
      const registry = (globalThis as unknown as Record<symbol, Record<string, unknown> | undefined>)[RUNTIME_SYMBOL];
      if (registry === undefined || registry.owner !== this) return;
      let map = registry.skipped;
      if (!isObjectLike(map) || saved.isProxy(map)) {
        if (record.skipped.length === 0) return;
        map = { __proto__: null };
        registry.skipped = map;
      }
      const reasons = skipReasons(record.skipped);
      if (reasons.length > 0) (map as Record<string, unknown>)[record.id] = { id: record.id, file: record.file, skipped: reasons };
      else delete (map as Record<string, unknown>)[record.id];
    } catch {
      // The reasons stay with the record while this runtime runs.
    }
  }

  /** Leaves a core call, then registers modules that loaded during it. */
  protected leaveCore(): void {
    this.inCore = false;
    if (this.registering || (this.waitingRegistrations.length === 0 && !this.unbindWhenOut && this.afterCore.length === 0)) return;
    this.registering = true;
    try {
      while (this.waitingRegistrations.length > 0 && !this.inCore) {
        const record = saved.apply(saved.arrayShift, this.waitingRegistrations, []) as ModuleRecord;
        this.register(record);
      }
      // Shutdown began inside that call (a trace context callback, say): every binding goes now,
      // before the guarded call that was running reaches its exit.
      if (this.unbindWhenOut && !this.inCore) {
        this.unbindWhenOut = false;
        this.unbindAll();
      }
      while (this.afterCore.length > 0 && !this.inCore) {
        const next = saved.apply(saved.arrayShift, this.afterCore, []) as () => void;
        try {
          next();
        } catch {
          // Each deferred step contains its own faults.
        }
      }
    } finally {
      this.registering = false;
    }
  }

  /** Every record whose slots the runtime writes: kept records and their live aliases. */
  private allRecords(): ModuleRecord[] {
    const all: ModuleRecord[] = [];
    for (let i = 0; i < this.modules.length; i++) {
      append(all, this.modules[i]);
      const aliases = this.liveAliases(this.modules[i]);
      for (let a = 0; a < aliases.length; a++) append(all, aliases[a]);
    }
    return all;
  }

  /**
   * A kept record's aliases still alive, pruning those collected. Aliases are held as the header
   * holds records, weakly: an older copy of a module stays only while its own code does, so
   * reloading the same file across restarts doesn't grow this list.
   */
  private liveAliases(known: ModuleRecord): ModuleRecord[] {
    const entries = saved.apply(saved.mapGet, this.aliases, [known]) as unknown[] | undefined;
    if (entries === undefined) return [];
    const live: ModuleRecord[] = [];
    const kept: unknown[] = [];
    for (let i = 0; i < entries.length; i++) {
      const record = derefEntry(entries[i]) as ModuleRecord | undefined;
      if (record === undefined) continue;
      append(live, record);
      append(kept, entries[i]);
    }
    if (kept.length === 0) saved.apply(saved.mapDelete, this.aliases, [known]);
    else if (kept.length !== entries.length) saved.apply(saved.mapSet, this.aliases, [known, kept]);
    return live;
  }

  /** For tests: each kept record's aliases, as held (weakly where `WeakRef` exists). */
  aliasEntries(): unknown[][] {
    return mapValueList(this.aliases) as unknown[][];
  }

  /** Zeroes every slot. Capture is already off; a failure here leaves capture off. */
  protected zeroAllSlots(): void {
    try {
      const all = this.allRecords();
      for (let r = 0; r < all.length; r++) {
        // primordials: the header's own slot elements already exist, so no inherited setter runs
        for (let i = 0; i < all[r].slots.length; i++) all[r].slots[i] = 0;
      }
    } catch {
      // A guard that still sees a nonzero slot finds capture off and returns at once.
    }
  }

  private alias(known: ModuleRecord, record: ModuleRecord): void {
    if (!sameSites(known.sites, record.sites) || !sameSkipped(known.skipped, record.skipped)) {
      this.health.report(`transform:${record.file || known.file}`, 'duplicate_module', 'incompatible');
      return;
    }
    defineValue(record, 'enter', ObservationsRuntime.enterGuard);
    defineValue(record, 'exit', ObservationsRuntime.exitGuard);
    record[STATE] = known[STATE];
    // Collected copies go first, so reloading a file many times within one runtime keeps the
    // list to the copies still alive.
    this.liveAliases(known);
    const list = (saved.apply(saved.mapGet, this.aliases, [known]) as unknown[] | undefined) ?? [];
    append(list, weakEntry(record));
    saved.apply(saved.mapSet, this.aliases, [known, list]);
    this.writeSlots(known);
  }

  protected setCapturing(on: boolean): void {
    const next =
      on &&
      this.coreFailure === undefined &&
      this.core !== undefined &&
      this.configApplied &&
      !this.withdrawn &&
      !this.expired &&
      !this.quiesced &&
      !this.stopped;
    if (next === this.capturing) return;
    this.capturing = next;
    const nested = this.inCore;
    this.inCore = true;
    try {
      const bound = setItems(this.bound);
      for (let i = 0; i < bound.length; i++) this.writeSlots(bound[i]);
    } catch (error) {
      this.abortPublication();
      throw error;
    } finally {
      if (!nested) this.leaveCore();
    }
  }

  static enterGuard(this: ModuleRecord, index: number, self: unknown, args: unknown[]): number {
    const runtime = activeRuntime;
    const plan = this[STATE]?.plans?.[index];
    if (runtime === undefined || plan === undefined) return 0;
    return typeof plan === 'object' ? plan.enter() : runtime.enter(plan, self, args);
  }

  static enterTerminal(this: TerminalSite): number {
    const runtime = activeRuntime;
    if (runtime === undefined || runtime.epoch !== this.epoch) return 0;
    const planRef = this.reference;
    const core = runtime.core;
    if (!runtime.capturing || runtime.inCore || core === undefined) return 0;
    const binding = this.binding;
    const freshness = runtime.freshness;
    let at = -1;
    let fresh: boolean;
    if (binding === null) {
      // An untimed call reads no clock here: the runtime's timer clears `wallAt` at the window's
      // end, and the exit, where rules run, checks the clocks before anything is captured.
      fresh = freshness.system ? freshness.wallAt !== undefined : freshness.fresh();
    } else if (freshness.system) {
      // Freshness with the system clocks, as `fresh(at)` decides it when it holds.
      at = toNumber(hrtimeBigint());
      const wallAt = freshness.wallAt;
      const wall = dateNow();
      fresh = wallAt !== undefined && at / 1e6 - freshness.monotonicAt <= freshness.windowMs &&
        wall >= freshness.wallSeen && wall - wallAt <= freshness.windowMs;
      if (fresh) freshness.wallSeen = wall;
      else freshness.expire();
    } else {
      at = toNumber(hrtimeBigint());
      fresh = freshness.fresh(at);
    }
    if (!fresh) {
      // Stale configuration fails closed until a poll succeeds.
      runtime.expireIfStale();
      return 0;
    }
    const calls = runtime.invocations;
    const open = calls.size + core.openCalls;
    if (open >= runtime.ownCalls && !core.allows(CALLS, open + 1, runtime.maxOpenCalls)) {
      // Admission before any value is held.
      runtime.openCallsRefused++;
      return 0;
    }
    try {
      if (binding !== null) {
        if (binding.live && core.openPairs < core.ownPairs) {
          core.openPairs++;
          binding.open++;
        } else if (core.admitTimed(planRef) === null) return 0;
      }
      if (calls.next === calls.limit) calls.renewTokens();
      const token = --calls.next;
      if (calls.token === 0) {
        calls.token = token;
        calls.reference = planRef;
        calls.binding = binding;
        calls.enteredAt = at;
      } else {
        calls.nested[token] = { reference: planRef, binding, enteredAt: at };
      }
      calls.size++;
      return token;
    } catch {
      runtime.fault();
      return 0;
    }
  }

  /**
   * A module record's `exit`: a guarded call ends, `kind` 0 returned `value`, 1 threw it. Exactly
   * once per token. A terminal call's slot is freed and its rules run here; a core frame's exit
   * goes to `exit`.
   */
  static exitGuard(this: ModuleRecord, token: number, kind: number, value: unknown): void {
    const runtime = activeRuntime;
    if (runtime === undefined) return;
    if (token >= 0) {
      runtime.exit(token, kind, value);
      return;
    }
    // A terminal call's slot is freed exactly once; a token this table never gave finds nothing.
    const calls = runtime.invocations;
    let reference: number, binding: Bound | null, enteredAt: number;
    if (token === calls.token) {
      reference = calls.reference;
      binding = calls.binding;
      enteredAt = calls.enteredAt;
      calls.token = 0;
      calls.binding = null;
    } else {
      const call = calls.nested[token];
      if (call === undefined) return;
      reference = call.reference;
      binding = call.binding;
      enteredAt = call.enteredAt;
      delete calls.nested[token];
    }
    calls.size--;
    const core = runtime.core;
    if (core === undefined) return;
    const at = toNumber(hrtimeBigint());
    if (runtime.inCore) {
      if (binding !== null) core.abandonTimed(binding);
      return;
    }
    const freshness = runtime.freshness;
    if (binding === null) {
      if (!(freshness.system ? freshness.untimedFresh(at) : freshness.fresh())) {
        runtime.expireIfStale();
        if (runtime.core !== core) return;
      }
    } else {
      // Freshness as `fresh(at, enteredAt)` decides it from the enter's check when it holds;
      // anything else asks `fresh`, and expiring is contained.
      const wallAt = freshness.wallAt;
      const elapsed = at - enteredAt;
      const fresh = freshness.system && wallAt !== undefined && at / 1e6 - freshness.monotonicAt <= freshness.windowMs &&
        elapsed >= 0 && elapsed < REUSE_NS && freshness.wallSeen + elapsed / 1e6 - wallAt <= freshness.windowMs;
      if (!fresh) {
        if (!freshness.fresh(at, enteredAt)) runtime.expireIfStale(at, enteredAt);
        if (runtime.core !== core) return;
      }
    }
    const elapsed = at - enteredAt;
    if (binding !== null && binding.live && kind === 0 && elapsed >= 0 && binding.sums !== null && core.canFastMeasure()) {
      const sums = binding.sums;
      const count = sums.count.plain, duration = sums.elapsed.plain;
      if (count !== null && count.touched && duration !== null && duration.touched &&
          typeof count.value === 'number' && typeof duration.value === 'number') {
        const next = count.value + sums.increment;
        if (next <= 9007199254740991) {
          core.openPairs--;
          binding.open--;
          core.ran++;
          count.value = next;
          duration.value += elapsed / 1e9;
          duration.float = true;
          try {
            runtime.options.onCapture?.();
          } catch {}
          return;
        }
      }
    }
    runtime.inCore = true;
    try {
      // A timed call measures as the generic pair does: its own ending, whatever capture is now.
      if (binding !== null) core.exitTimed(binding, kind === 1 ? 1 : 0, enteredAt, at, runtime.capturing);
      else {
        const returns = kind !== 1 && runtime.capturing;
        core.terminal(reference, returns ? 0 : 1, returns && (reference & TERMINAL_RESULT) !== 0 ? value : undefined, at);
      }
    } catch {
      runtime.fault();
    } finally {
      // `afterCapture()`, with its per-request hook called in place.
      runtime.inCore = false;
      if (runtime.waitingRegistrations.length !== 0 || runtime.unbindWhenOut || runtime.afterCore.length !== 0) runtime.afterCapture(false);
      try {
        runtime.options.onCapture?.();
      } catch {
        // The per-request flush is best effort.
      }
    }
  }

  /** A call `enterGuard` doesn't take starts: one the core holds a frame for. */
  private enter(planRef: number, self: unknown, args: unknown[]): number {
    if (!this.capturing || this.inCore) return 0;
    const core = this.core;
    if (core === undefined) return 0;
    const at = toNumber(hrtimeBigint());
    if (!this.freshness.fresh(at)) {
      // Stale configuration fails closed until a poll succeeds.
      this.expireIfStale();
      return 0;
    }
    const open = this.invocations.size + core.openCalls;
    if (open >= this.ownCalls && !core.allows(CALLS, open + 1, this.maxOpenCalls)) {
      // Admission before any value is held or the core is entered.
      this.openCallsRefused++;
      return 0;
    }
    this.inCore = true;
    const ran = core.ran;
    try {
      return core.enter(planRef, self, saved.isArray(args) ? args : EMPTY_ARGS, at);
    } catch {
      this.fault();
      return 0;
    } finally {
      // The per-request flush is scheduled when rules ran: at the exit, or here for enter rules.
      this.afterCapture(core.ran !== ran);
    }
  }

  /** A core frame's call ends (through `exitGuard`): `kind` 0 returned `value`, 1 threw it. */
  exit(token: number, kind: number, value: unknown): void {
    const core = this.core;
    if (core === undefined) return;
    const frame: Frame | undefined = core.open(token);
    if (frame === undefined) return;
    const at = now();
    if (this.inCore) {
      core.exit(token, 0, WITHHELD, at, false);
      return;
    }
    // A call that outlived its configuration's freshness: the core drops every binding first, so
    // its exit makes no reads and releases its frame.
    this.expireIfStale(at, frame.startedAt);
    this.inCore = true;
    try {
      let reported: unknown = value;
      if (kind === 0 && frame.async && !frame.cancelled) {
        const ending = classifyAsyncReturn(value);
        if (ending === Ending.Promise) {
          if (attachSettlement(value as Promise<unknown>, this.epoch, token)) {
            // The reaction holds numbers only: the call's values leave the core now.
            core.withhold(token);
            return;
          }
          reported = WITHHELD;
        } else if (ending === Ending.Blocked) {
          reported = WITHHELD;
        }
      }
      core.exit(token, kind === 1 ? 1 : 0, reported, at, this.capturing);
    } catch {
      this.fault();
    } finally {
      this.afterCapture();
    }
  }

  /** A plain promise an async function returned settled (through `settleReaction`). */
  settle(epoch: number, coreToken: number, kind: 0 | 1, value: unknown): void {
    const core = this.core;
    if (core === undefined || epoch !== this.epoch) return;
    const at = now();
    if (this.inCore) {
      core.exit(coreToken, 0, WITHHELD, at, false);
      return;
    }
    this.expireIfStale(at);
    this.inCore = true;
    try {
      // A fulfillment with an object or function isn't necessarily final: the implicit promise
      // adopts it again, and Struct never adopts it itself.
      core.exit(coreToken, kind, kind === 0 && isObjectLike(value) ? WITHHELD : value, at, this.capturing);
    } catch {
      this.fault();
    } finally {
      this.afterCapture();
    }
  }

  /**
   * The end of every capture callback: leave the core (registering modules that loaded during
   * it), check the core, and run the per-request hook. Each step is contained, so nothing they
   * reach escapes into the guarded call, and the call's own cleanup has already run.
   */
  private afterCapture(ran = true): void {
    this.inCore = false;
    if (this.waitingRegistrations.length !== 0 || this.unbindWhenOut || this.afterCore.length !== 0) {
      try {
        this.leaveCore();
      } catch {
        this.inCore = false;
        this.fault();
      }
    }
    if (!ran) return;
    try {
      this.options.onCapture?.();
    } catch {
      // The per-request flush is best effort.
    }
  }

  protected fault(): void {
    this.faults++;
    if (this.faults + (this.workers?.faults ?? 0) < MAX_FAULTS) return;
    try {
      this.fail('repeated_faults');
    } catch {
      // `fail` turns capture off before anything else it does.
    }
  }

  protected fail(code: string): void {
    if (this.coreFailure !== undefined) return;
    this.coreFailure = code;
    this.workers?.stop();
    this.epoch = newEpoch();
    this.invocations.clear();
    // Capture is off before any collection is walked: a guard that still sees a nonzero slot
    // finds no core and returns at once.
    this.capturing = false;
    this.cancelContinuation();
    this.core = undefined;
    this.lastPackage = undefined;
    this.zeroAllSlots();
    quietly(this.options.log, `Observations: the capture core stopped (${code}); guards stay dormant`);
    this.health.report('process:core', code, 'installation_failed');
    // The client no longer has a native core: it says so, and asks for a full answer, so no
    // cached 304 keeps the policy decision made for a client that had one.
    this.client?.setIdentity(identityHeaders(this.options.sdkVersion, false));
  }

  // ---------------------------------------------------------------------------------------------
  // Configuration

  private *prepareSlots(plan: PreparedPackage): Generator<void, { bound: Set<ModuleRecord>; changes: { record: ModuleRecord; state: ModuleState; plans: ModuleState['plans'] }[] }, void> {
    const bound = new saved.Set<ModuleRecord>();
    const changes: { record: ModuleRecord; state: ModuleState; plans: ModuleState['plans'] }[] = [];
    for (let i = 0; i < this.modules.length; i++) {
      if ((i & 15) === 15) yield;
      const record = this.modules[i], state = record[STATE];
      if (state === undefined || state.ref === 0) continue;
      const plans = this.plansFor(state, plan.moduleRefs[state.ref - 1], plan.terminalBound);
      if (plans !== null) saved.apply(saved.setAdd, bound, [record]);
      if (plans !== null || state.plans !== null) append(changes, { record, state, plans });
    }
    return { bound, changes };
  }

  private async applyPackage(pkg: Package): Promise<string | null> {
    const core = this.core;
    if (core === undefined) return this.coreFailure ?? 'core_unavailable';
    const ticket = {};
    this.installation = ticket;
    const current = () => {
      if (this.installation !== ticket || this.core !== core || this.stopped || this.quiesced) return false;
      if (!this.configApplied || !this.capturing || this.freshness.fresh()) return true;
      this.expire();
      return false;
    };
    try {
      while (current()) {
        const plan = await safe(core.preparePackage(pkg.descriptor, pkg.payload, current, pkg.requestStarted));
        if (typeof plan === 'string') return plan;
        const slots = await safe(inTurns(this.prepareSlots(plan), current));
        if (slots === SUPERSEDED || !current()) return SUPERSEDED;
        this.inCore = true;
        try {
          if (!core.publishPrepared(plan)) continue;
          this.configApplied = true;
          this.withdrawn = false;
          this.expired = false;
          this.lastPackage = pkg;
          this.incarnation = incarnationOf(pkg.descriptor);
          this.keepEmptyPackage();
          this.bound = slots.bound;
          for (let i = 0; i < slots.changes.length; i++) {
            const change = slots.changes[i];
            change.state.plans = change.plans;
            this.writeSlots(change.record);
          }
        } catch (error) {
          this.abortPublication();
          throw error;
        } finally {
          this.leaveCore();
        }
        if (!current()) return SUPERSEDED;
        this.workers?.publish(pkg, this.options.redaction);
        this.health.recover('client_policy');
        this.pendingSelections = plan.selections;
        return null;
      }
      return SUPERSEDED;
    } finally {
      if (this.installation === ticket) this.installation = undefined;
    }
  }

  private abortPublication(): void {
    this.workers?.stop();
    this.capturing = false;
    this.expired = true;
    this.installation = undefined;
    this.pendingSelections = undefined;
    this.unbindWhenOut = true;
    this.zeroAllSlots();
  }

  private withdraw(withdrawal: PolicyWithdrawal): void {
    this.installation = undefined;
    this.pendingSelections = undefined;
    this.withdrawn = true;
    this.lastPackage = undefined;
    this.setCapturing(false);
    this.workers?.stop();
    this.health.report('client_policy', withdrawal.code, 'stopped');
    if (this.unbindAll()) this.configApplied = false;
  }

  /**
   * Drops every binding in the core (an empty full package), so a call already open reports
   * nothing at its exit and its frame, pair invocation and open span are released. True when the
   * core took it.
   */
  protected unbindAll(): boolean {
    const core = this.core;
    if (core === undefined || this.inCore) return false;
    if (this.empty === undefined || this.empty.incarnation !== this.incarnation) this.keepEmptyPackage();
    const empty = this.empty;
    if (empty === undefined) return false;
    this.inCore = true;
    let refusal: string | null;
    try {
      refusal = core.init(empty.descriptor, empty.payload);
    } finally {
      this.leaveCore();
    }
    if (refusal !== null) return false;
    // The core holds no binding now: that is what stops terminal reads. Rewriting the records'
    // references and slots follows, and a failure there changes nothing the core does.
    try {
      const bound = setItems(this.bound);
      for (let i = 0; i < bound.length; i++) this.refresh(bound[i]);
    } catch {
      this.zeroAllSlots();
    }
    return true;
  }

  /** Builds this incarnation's empty package ahead of need; contained (unbinding then waits). */
  protected keepEmptyPackage(): void {
    try {
      const built = emptyPackage(this.incarnation);
      this.empty = { incarnation: this.incarnation, descriptor: built.descriptor, payload: built.payload };
    } catch {
      // The previous empty package stays: a failed rebuild never takes away the stop fence.
    }
  }

  /**
   * Configuration went stale: capture stops and every binding goes until a poll succeeds. The core
   * is unbound before any slot is written, so open calls make no terminal reads whatever else fails.
   */
  private expire(): void {
    this.pendingSelections = undefined;
    if (!this.expired && this.configApplied) this.installation = undefined;
    this.capturing = false;
    if (!this.expired && this.configApplied && this.unbindAll()) this.expired = true;
    this.zeroAllSlots();
  }

  private async polled(): Promise<void> {
    if (this.configApplied && this.capturing && !this.freshness.fresh()) this.expire();
    this.freshness.renew();
    this.workers?.polled(this.freshness);
    stopTimer(this.freshnessTimer);
    this.freshnessTimer = startTimer(() => {
      if (this.configApplied && !this.expired) this.expireIfStale();
    }, this.freshness.windowMs + 1);
    this.health.recover('configuration');
    if (this.expired && this.lastPackage !== undefined && this.core !== undefined) {
      const refusal = await safe(this.applyPackage(this.lastPackage));
      if (refusal !== null) return;
    }
    this.setCapturing(true);
    const pending = this.pendingSelections;
    if (pending !== undefined) {
      await safe(inTurns(this.selectionHealth(pending, true), () => this.pendingSelections === pending && !this.quiesced));
      if (this.pendingSelections === pending) this.pendingSelections = undefined;
    }
  }

  // ---------------------------------------------------------------------------------------------
  // Controller tick, delivery and health

  private tick(): void {
    try {
      if (this.configApplied && !this.expired && !this.freshness.fresh()) this.expire();
      this.readWorkers();
      if (this.workers !== undefined && this.workers.faults + this.faults >= MAX_FAULTS) this.fail('repeated_faults');
      this.drain();
      this.reportProcess();
      this.health.collect();
    } catch {
      this.fault();
    }
  }

  /**
   * Takes what worker threads captured, refused and loaded into the core, as far as the queue has
   * room, or `everything`. True when nothing is left.
   */
  private readWorkers(everything = false): boolean {
    const workers = this.workers;
    if (workers === undefined || this.core === undefined) return true;
    if (this.inCore) return false;
    this.inCore = true;
    try {
      const empty = workers.read(everything);
      if (workers.register()) {
        this.health.recover('process:transform');
        const bound = setItems(this.bound);
        for (let i = 0; i < bound.length; i++) this.refresh(bound[i]);
      }
      workers.readMetrics();
      return empty;
    } catch {
      this.fault();
      return true;
    } finally {
      this.leaveCore();
    }
  }

  /** Ticks the core (metric intervals, expired spans), then drains one batch into delivery and leaves
   * the rest to `wake`. `force` collects the current metric interval now: for a flush, before an
   * instance may freeze. True when an interval was collected. */
  private drain(force = false): boolean {
    const core = this.core;
    if (core === undefined || this.inCore) return false;
    let collected: boolean;
    this.inCore = true;
    try {
      if (core.cutTemporary()) {
        this.publishedSelections = undefined;
        const bound = setItems(this.bound);
        for (let i = 0; i < bound.length; i++) this.refresh(bound[i]);
      }
      collected = core.tick(force);
      const ownsCut = this.continuation === undefined;
      this.due = core.waiting > 0;
      let prepared = this.shouldSend(core) && this.sendOne(core) ? 1 : 0;
      if (ownsCut) {
        while (prepared < MAX_BATCHES_PER_TICK && core.drainPaid()) prepared++;
        if (core.paidFrames > 0) this.continuation = startTimer(() => this.finishContinuation(core), 0);
      }
    } finally {
      this.leaveCore();
    }
    this.wake();
    return collected;
  }

  /**
   * Whether a batch goes now: the send queue has room for it, and either enough waits for one or
   * the tick asked for what there is. While another batch already waits to be sent, only a full
   * one goes: a slow server gets fewer, larger requests, and the send queue holds more records.
   */
  private shouldSend(core: Core): boolean {
    const behind = this.delivery.behind;
    return (core.batchReady(behind) || (this.due && !behind && core.waiting > 0)) && this.delivery.hasRoom();
  }

  /** Drains one batch into the send queue. False when the core had none. */
  private sendOne(core: Core): boolean {
    const batch = core.drain(MAX_RECORDS);
    if (core.waiting === 0) this.due = false;
    if (batch === null) return false;
    this.delivery.offer(batch, core.contents);
    return true;
  }

  /**
   * Sends a batch on the next pass of the event loop, when one should go: captures call this once
   * enough waits, and delivery once a batch is sent. One batch a pass, so requests the app is
   * serving run in between.
   */
  private wake(): void {
    const core = this.core;
    if (this.waking || core === undefined || this.stopped || !this.shouldSend(core)) return;
    this.waking = true;
    onNextPass(() => this.inOwnContext(() => this.pass()));
  }

  private pass(): void {
    this.waking = false;
    const core = this.core;
    if (core === undefined || this.stopped || this.inCore || !this.shouldSend(core)) return;
    this.readWorkers();
    let sent = false;
    this.inCore = true;
    try {
      sent = this.sendOne(core);
    } catch {
      this.fault();
    } finally {
      this.leaveCore();
    }
    if (sent) this.wake();
  }

  private finishContinuation(core: Core): void {
    this.continuation = undefined;
    if (this.core !== core || this.stopped) return;
    this.inCore = true;
    try {
      for (let i = 0; i < MAX_BATCHES_PER_TICK; i++) if (!core.drainPaid()) break;
    } catch {
      core.cancelPaid();
      this.fault();
    } finally {
      this.leaveCore();
    }
  }

  private cancelContinuation(): void {
    stopTimer(this.continuation);
    this.continuation = undefined;
    this.core?.cancelPaid();
  }

  /**
   * Binding conditions from the core's selections. After a package applied in full
   * (`authoritative`), a `binding:` condition in the process-wide table for an Observation the
   * package no longer carries is over, whichever runtime reported it.
   */
  private *selectionHealth(selections: CoreHealth['selections'], authoritative = false): Generator<void, void, void> {
    // Index loops and saved Set and Map operations throughout: this runs on every poll and flush.
    const seen = new SavedSet<string>();
    if (!authoritative && this.publishedSelections === selections) return;
    for (let s = 0; s < selections.length; s++) {
      if ((s & 63) === 63) yield;
      const selection = selections[s];
      const id = selection.observation;
      seen.add(id);
      const unbound = typeof selection.unbound === 'string' && selection.unbound !== '' ? selection.unbound : null;
      const code =
        selection.outcome === 'selected'
          ? (unbound ?? '')
          : selection.outcome === 'stopped'
            ? 'observation_stopped'
            : selection.code ?? firstCandidateCode(selection.candidates) ?? '';
      if (saved.apply(saved.mapGet, this.selections, [id]) === code) continue;
      saved.apply(saved.mapSet, this.selections, [id, code]);
      const key = `binding:${id}`;
      if (code === '') this.health.recover(key);
      else if (code === 'observation_stopped') this.health.report(key, code, 'stopped', id);
      // A selected version that didn't bind captures nothing: say so, never stay silent.
      else if (code === unbound) this.health.report(key, code, 'installation_failed', id);
      else this.health.report(key, code, undefined, id);
    }
    const known = mapEntryList(this.selections);
    for (let i = 0; i < known.length; i++) {
      const id = known[i][0];
      if (seen.has(id)) continue;
      saved.apply(saved.mapDelete, this.selections, [id]);
      this.health.recover(`binding:${id}`);
    }
    this.publishedSelections = selections;
    if (!authoritative) return;
    const keys = this.health.keys();
    for (let i = 0; i < keys.length; i++) {
      const key = keys[i];
      if (startsWith(key, 'binding:') && !seen.has(slice(key, 'binding:'.length)) && this.health.has(key)) this.health.recover(key);
    }
  }

  /** Conditions the tick finds: Observations that lost records, no transform active, files the transform failed on. */
  private reportProcess(): void {
    const losses = this.core?.takeLosses() ?? {};
    const reasons = saved.keys(losses);
    for (let i = 0; i < reasons.length; i++) this.reportLost(losses[reasons[i]]!, reasons[i]);
    if (this.workers !== undefined && this.workers.takeUnserved() > 0) {
      this.health.report('process:worker_threads', 'worker_threads_not_captured', 'capacity_rejected', '', LOSS_SHOWN_MS);
    }
    if (this.configApplied && this.modules.length === 0 && this.workers?.loaded !== true && !loadHookInstalled()) {
      // No module registered and no load-time transform installed: no transform ran here. When
      // the load-time entry ran and refused, its reason is the code (`unsupported_node`,
      // `unavailable`, `install_error`, ...). With the hook installed, no module yet only means no
      // first-party module with functions has loaded.
      const refused = loadHookRefusal();
      this.health.report(
        'process:transform',
        refused ?? 'no_transform_active',
        refused === 'install_error' ? 'installation_failed' : 'incompatible'
      );
    }
    let failures: ReturnType<typeof unchangedFiles>;
    try {
      failures = unchangedFiles();
    } catch {
      return;
    }
    const files = saved.isArray(failures.files) ? failures.files : [];
    for (let i = 0; i < files.length; i++) {
      const failure = files[i];
      const key = `transform:${failure.file}`;
      if (saved.apply(saved.setHas, this.reportedFiles, [key])) continue;
      saved.apply(saved.setAdd, this.reportedFiles, [key]);
      this.health.report(key, failure.reason, 'installation_failed');
    }
    if (failures.dropped > 0) this.health.report('transform:dropped', 'unchanged_files_dropped', 'installation_failed');
  }

  private reportLost(observations: SavedSet<string>, reason: string): void {
    const ids = observations.items();
    for (let i = 0; i < ids.length; i++) this.health.report(`lost:${reason}:${ids[i]}`, reason, 'capacity_rejected', ids[i], LOSS_SHOWN_MS);
  }

  private deliveryStatus(): string | undefined {
    const refused: Record<string, number> = { ...this.delivery.status.refused };
    const core = this.core;
    if (core !== undefined && !this.inCore) {
      this.inCore = true;
      let health: CoreHealth | null;
      try {
        health = core.health();
      } finally {
        this.leaveCore();
      }
      const coreRefused = (health?.refused ?? {}) as Record<string, number>;
      const reasons = saved.keys(coreRefused);
      for (let i = 0; i < reasons.length; i++) refused[reasons[i]] = (refused[reasons[i]] ?? 0) + coreRefused[reasons[i]];
      if (health !== null) finishSteps(this.selectionHealth(health.selections));
    }
    if (this.reactionsCapped() > 0) refused.reaction_cap = this.reactionsCapped();
    if (this.openCallsRefused > 0) refused.open_call_limit = this.openCallsRefused;
    this.refusedSent = refused;
    const since: Record<string, number> = {};
    const refusedReasons = saved.keys(refused);
    for (let i = 0; i < refusedReasons.length; i++) {
      const reason = refusedReasons[i];
      const count = refused[reason];
      const delta = count - (this.refusedAnswered[reason] ?? 0);
      if (delta > 0) since[reason] = delta;
    }
    return this.options.network?.deliveryHeader(this.delivery.status, since, saved.dateNow());
  }

  protected reactionsCapped(): number {
    return getSharedObservationsState()?.reactions?.capped ?? 0;
  }

  /** Drains the core and sends what is queued; for `struct.flush()` and the per-request flush. */
  forceFlush(): Promise<void> {
    return chain(this.forceFlushWait().done, () => undefined);
  }

  /**
   * The flush registry's deadline-aware flush: this caller's wait and process hold end at its
   * deadline at the latest. Resolves whether the flush finished in time.
   */
  flushWithin(timeoutMs: number): Promise<boolean> {
    const wait = this.forceFlushWait();
    let late = false;
    const deadline = startTimer(() => {
      late = true;
      wait.drop();
    }, timeoutMs);
    return chain(
      wait.done,
      () => {
        stopTimer(deadline);
        return !late;
      },
      () => {
        stopTimer(deadline);
        return false;
      }
    );
  }

  /** `forceFlush`, with a `drop` that ends this caller's process hold at its deadline. */
  forceFlushWait(): { done: Promise<void>; drop: () => void } {
    if (this.inCore) {
      // A flush that starts inside a core call drains once the call ends, so nothing in the ring
      // is skipped and the core is never entered again from within itself.
      let inner: { done: Promise<void>; drop: () => void } | undefined;
      let dropped = false;
      const done = new saved.SafePromise<void>((resolve) => {
        append(this.afterCore, () => {
          if (dropped) {
            resolve();
            return;
          }
          inner = this.forceFlushWait();
          void chain(inner.done, () => resolve(), () => resolve());
        });
      });
      return {
        done,
        drop: () => {
          dropped = true;
          inner?.drop();
        },
      };
    }
    this.prepareFlush();
    const core = this.core;
    let wait!: { done: Promise<boolean>; drop: () => void };
    let dropped = false;
    // Whether all this flush covers has left the core. Set once the current metric interval is
    // collected, after the last one's points have gone; what is captured later doesn't extend it.
    let left: (() => boolean) | undefined;
    // Each round waits for the batches queued by then. The flush ends with the round that has the
    // last of what it covers, or when a request fails.
    const round = (): Promise<void> => {
      let more = core !== undefined && this.core === core && !this.stopped;
      try {
        // What worker threads passed on by now is part of it: the mark waits until all of that is read.
        const read = left !== undefined || this.readWorkers();
        if (more && this.drain(left === undefined && read) && read) left ??= core!.mark();
        more &&= left?.() !== true;
      } catch {
        this.fault();
      }
      wait = this.delivery.flushWait(more);
      return chain(wait.done, (sent) => (sent && more && !dropped ? round() : undefined));
    };
    const done = round();
    return {
      done,
      drop: () => {
        dropped = true;
        wait.drop();
      },
    };
  }

  /**
   * Sends due health records to the logger. The flush registry calls this on every component
   * before any flushes, so a condition reported since the last tick is in the logger's flush
   * (a short serverless request, or shutdown, may never see another tick).
   */
  prepareFlush(): void {
    try {
      this.readWorkers();
      this.reportProcess();
      this.health.collect();
    } catch {
      // Health is best effort.
    }
  }

  /**
   * `prepareFlush` for shutdown's last health flush: also reports each Observation with records not
   * sent yet. Asked again, it clears those whose records have gone since. True while any are left.
   */
  reportUnsent(): boolean {
    if (this.stopped) return false;
    const unsent = new SavedSet<string>();
    try {
      this.readWorkers(true);
      this.core?.addUnsent(unsent);
      this.delivery.addUnsent(unsent);
      const before = this.unsent.items();
      for (let i = 0; i < before.length; i++) if (!unsent.has(before[i])) this.health.recover(`lost:${ABANDONED}:${before[i]}`);
      this.unsent = unsent;
      this.reportLost(unsent, ABANDONED);
    } catch {
      // Health is best effort.
    }
    this.prepareFlush();
    return unsent.size > 0;
  }

  /**
   * Stops capture, polling and the controller timer, and leaves every slot dormant, but keeps the
   * core and delivery so a final `forceFlush` can still drain and send. `shutdown()` calls this
   * first, so a slow ingest can't leave capture running past its deadline.
   */
  quiesce(): void {
    if (this.quiesced) return;
    this.quiesced = true;
    this.installation = undefined;
    this.capturing = false;
    this.workers?.stop();
    // Calls still open capture nothing more: every binding goes first, so their exits make no
    // reads and release their frames, pair invocations and open spans, whatever fails after.
    // Records already in the ring stay for the final drain. Inside a core call that waits until
    // the call ends.
    if (this.inCore) this.unbindWhenOut = true;
    else {
      try {
        this.unbindAll();
      } catch {
        // `unbindAll` contains its own steps; capture is off either way.
      }
    }
    this.zeroAllSlots();
    try {
      this.client?.stop();
    } catch {
      // The client contains its own stop.
    }
    stopTimer(this.tickTimer, true);
    this.tickTimer = undefined;
    stopTimer(this.freshnessTimer);
    this.freshnessTimer = undefined;
  }

  /** Stops polling, capture and delivery. Records already drained are flushed by `forceFlush`. */
  stop(): void {
    if (this.stopped) return;
    this.quiesce();
    this.stopped = true;
    this.endOpen();
    this.epoch = newEpoch();
    this.invocations.clear();
    this.cancelContinuation();
    this.workers?.close();
    this.delivery.stop();
    // The final flush has run: the shared health table lets go of this SDK's logger (and so of
    // the SDK and its providers), unless a newer start already set its own.
    try {
      this.health.release(this.options.logger);
    } catch {
      // Best effort.
    }
    if (activeRuntime === this) activeRuntime = undefined;
    const holder = globalThis as unknown as Record<symbol, Record<string, unknown> | undefined>;
    const registry = holder[RUNTIME_SYMBOL];
    if (registry !== undefined && registry.owner === this) {
      // Modules that load later go back to the lazy list, for a runtime started again.
      // Held as the header holds them, so a module unloaded meanwhile can still go.
      const lazy: unknown[] = [];
      const all = this.allRecords();
      for (let i = 0; i < all.length; i++) {
        delete all[i][STATE];
        append(lazy, weakEntry(all[i]));
      }
      registry.modules = lazy;
      delete registry.module;
      delete registry.owner;
    }
  }

  /**
   * Ends what is still open when the runtime stops: calls suspended inside it, and returned
   * promises whose settlement hasn't come. Their bindings are gone (`quiesce`), so the core only
   * closes their frames. A later exit or settlement finds nothing
   * (a new epoch) and returns, so nothing they hold outlives the runtime.
   */
  private endOpen(): void {
    const core = this.core;
    if (core === undefined) return;
    const ends = core.tokens(true);
    // Only with the bindings gone: then an exit makes no reads and captures nothing.
    const close = !this.inCore && !this.unbindWhenOut;
    for (let i = 0; i < ends.length; i++) {
      if (!close) continue;
      this.inCore = true;
      try {
        core.exit(ends[i], 0, WITHHELD, now(), false);
      } catch {
        this.fault();
      } finally {
        this.inCore = false;
      }
    }
  }

  // ---------------------------------------------------------------------------------------------
  // Test and health views

  /** For tests: whether capture is on. */
  get capturingNow(): boolean {
    return this.capturing;
  }

  /** For tests: whether capture and polling were stopped, and whether the runtime ended. */
  get quiescedNow(): boolean {
    return this.quiesced;
  }

  get stoppedNow(): boolean {
    return this.stopped;
  }

  /** For tests: the core's counters. */
  coreHealth(): CoreHealth | null {
    return this.core?.health() ?? null;
  }

  /** For tests: calls waiting for their exit, and the core's open frames. */
  /** For tests: the tokens of the calls open in this runtime now. */
  openTokens(): number[] {
    const tokens = this.invocations.tokens();
    const frames = this.core?.tokens(false) ?? [];
    for (let i = 0; i < frames.length; i++) append(tokens, frames[i]);
    return tokens;
  }

  retained(): { invocations: number; frames: number } {
    return {
      invocations: this.invocations.size + (this.core?.openCalls ?? 0),
      frames: this.core?.health()?.open_frames ?? 0,
    };
  }

  /** For tests: poll now. */
  pollNow(): Promise<void> {
    return this.client === undefined ? resolved(undefined) : safe(this.client.pollNow());
  }

  /** For tests: one controller tick now. */
  tickNow(): void {
    this.tick();
  }
}
