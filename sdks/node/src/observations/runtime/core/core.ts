/**
 * Node's capture core in JavaScript: configuration, selection and binding at guarded sites, the
 * captures at a site's enter and exit, open spans, metric tables, the record queue and the
 * batches the runtime drains. It keeps the seam the guard runtime calls (`configure`, `init`,
 * `registerModule`, `bind`, `enter`, `exit`, `terminal`, `tick`, `drain`, `health`), and
 * reads the call's live values directly.
 *
 * Everything a capture needs is decided when a definition binds: each read is a closure chain
 * (`values.ts`), each output knows its entry and its field slots. A capture reads values and
 * appends one fixed-shape record; format 2 encoding and compression run in the batcher.
 * Only the main thread calls it, and never reentrantly.
 */
import { append, blank, byteLength, hasOwn, lowerCase, matches, put, safe, saved, SavedSet, toJson, utf8, viewLength } from '../primordials.js';
import { systemClocks, type Clocks } from '../freshness.js';
import type { CutCredit } from '../delivery.js';
import { Health } from '../health.js';
import { type ClockSample, type Deadline, type Overlay, Ready, sample } from './temporary.js';
import { finishSteps, inTurns, inflate, MAX_DECODED_BYTES, resolveScopeId, SUPERSEDED } from './install.js';
import {
  type BatchContents,
  type BatchRecord,
  type Contribution,
  type Drained,
  type Entry,
  type Header,
  type ResourceValue,
  type SpanLink,
  Encoded,
  EventRecord,
  EXPONENTIAL_HISTOGRAM,
  FLOAT_GAUGE,
  FLOAT_SUM,
  INT_GAUGE,
  INT_SUM,
  NEW_SERIES,
  OVERFLOW_SERIES,
  PointRecord,
  SharedSpanIds,
  SpanRecord,
  type RefusalCounter,
  addOwners,
  encodeBatch,
  MAX_RECORDS,
  SEED_BYTES,
  SPAN_RANDOM_BYTES,
  SAMPLED,
  HAS_IS_REMOTE,
  IS_REMOTE,
  hexBytes,
} from './codec.js';
import { Exponential, MAX_SIZE as HISTOGRAM_BUCKETS } from './histogram.js';
import { MetricCut, type CutDelivery, type FundedFrame } from './metric-cut.js';
import { compileContext, compileLinks, contributionBytes, fieldBytes, statusBytes, type ReadContext, type ReadLink } from './links.js';
import { matchesRedaction, type Redaction } from './redaction.js';
import { PAIRS, SPAN_BYTES, START_BYTES } from '../worker-memory.js';
import type { Measured } from '../worker-metrics.js';
import {
  BOOL,
  FLOAT,
  INT,
  Issue,
  LongText,
  MISSING,
  REDACTED,
  type Condition,
  type Operand,
  type Read,
  Refusal,
  type Root,
  type Scope,
  STRING,
  WITHHELD,
  compileCondition,
  compilePath,
  typed,
} from './values.js';

export { WITHHELD };

export const TERMINAL_GUARD = 0x8000_0000;
export const TERMINAL_RESULT = 0x4000_0000;
/** A terminal that times its call: a sync duration-metrics pair, measured at its exit from the enter time alone. */
export const TERMINAL_TIMED = 0x2000_0000;
export const TERMINAL_ID_MAX = TERMINAL_TIMED - 1;
/** Paired invocations between their start and end, as the CPython lifecycle bounds them. */
export const MAX_INVOCATIONS = 1000;
const MAX_START_STORAGE = 4 << 20;
/** The record queue's bound, in estimated retained record bytes: all that one unbroken loop of captured calls can keep. */
const QUEUE_BYTES = 8 << 20;
/** Waiting bytes worth a batch however few the records: more than one batch holds. */
const BATCH_READY_BYTES = 2 << 20;
/** Drained slots a nonempty record queue may leave behind before it moves its records to the front. */
const QUEUE_COMPACT = 4096;
/** Metric points collect every minute, as on CPython. */
const COLLECTION_INTERVAL_NS = 60_000_000_000;
/** Series one instrument keeps; past it, measurements go to its overflow series. */
const MAX_SERIES = 2000;
/** Metric encodings whose diagnostics the core keeps, as Python native does. */
const MAX_COUNTER_ENCODINGS = 2000;
/** Contributions one span carries, as the codec takes them. */
const MAX_CONTRIBUTIONS = 256;
const MAX_SPAN_BYTES = 64 << 10;
const MAX_SPAN_STORAGE = 8 << 20;
const MAX_SPAN_AGE_NS = 3_600_000_000_000;
/** Characters of a status message the codec carries, cut at a code point. */
const MAX_STATUS_CHARS = 4096;
/** The encoding field a span update's `name` operand fills. */
const SPAN_NAME_FIELD = 'struct.span.name';
const CAPTURE_METADATA = ['code.function.name', 'code.file.path', 'code.line.number', 'struct.capture.metadata_version',
  'struct.capture.refs', 'struct.capture.field_states'];
const EVENT_METADATA = ['log.record.uid', 'struct.capture.enclosing_span_id'];
const SPAN_METADATA = ['struct.capture.completion', 'struct.capture.completion_reason'];
/** Collections without a measurement after which a series is forgotten. */
const IDLE_INTERVALS = 10;
const MAX_INSTRUMENTS = 1000;
const I64_MAX = 2n ** 63n - 1n;
const I64_MIN = -(2n ** 63n);
/** SIL's instrument kinds: delta for counters and histograms, cumulative for the others. */
const COUNTER = 0;
const UP_DOWN_COUNTER = 1;
export const GAUGE = 2;
export const HISTOGRAM = 3;
const KINDS = { __proto__: null, counter: COUNTER, up_down_counter: UP_DOWN_COUNTER, gauge: GAUGE, histogram: HISTOGRAM } as unknown as Record<string, number | undefined>;
const ENDED = 0;
const STOPPED = 1;
const EXPIRED = 2;
const DISCARD = -1;

/** The active span context as the app's OpenTelemetry API returns it, unvalidated, or null. */
export type TraceContextReader = () => unknown;

/** Where a worker thread's core puts what the main thread's core queues and counts for both. */
export interface PassOn {
  write(record: EventRecord | SpanRecord): void;
  /** Adds a measurement to its series, for the main thread's instrument. */
  measure(action: MetricAction, amount: number | bigint, fields: readonly unknown[], at: number): void;
  /** A refusal, of one definition when `id` (and the same in `hex`) names it. */
  refuse(reason: string, count: number, id?: Uint8Array, hex?: string): void;
}

/** Where a worker thread's core asks for room for what its open calls hold. */
export interface Room {
  /** Lets them hold `total` of `kind`. False when all workers together have no room for that. */
  hold(kind: number, total: number, limit: number): boolean;
}

export interface CoreSelection {
  observation: string;
  outcome: string;
  code: string | null;
  unbound?: string | null;
  candidates: { index: number; state: string; code: string | null; detail: string | null }[];
}

export interface CoreHealth {
  admitted: number;
  batches: number;
  faults: number;
  refused: Record<string, number>;
  bound_sites: number;
  plans: number;
  open_frames: number;
  open_spans: number;
  metric_bindings: number;
  selections: CoreSelection[];
}

interface Site {
  symbol: string;
  line: number | null;
  params: (string | null)[];
  async: boolean | null;
  kind: string;
}

interface Module {
  id: string;
  file: string | null;
  sites: Site[];
  unguarded: { symbol: string; reason: string }[];
  /** Only worker threads loaded it: it says what an Observation finds there, and nothing here calls it. */
  worker: boolean;
}

interface Definition {
  id: string;
  artifact: Record<string, unknown> | null;
  encodings: unknown[];
}

interface Observation {
  id: string;
  enabled: boolean;
  revision: number;
  offers: string[];
  incarnation: string;
  stopSerial: number;
  temporary?: { owner: string; offers: string[]; members: { token: string; retirement: number }[] };
}

interface PackageRecords {
  definitions: Record<string, Definition | undefined>;
  observations: Observation[];
  byId?: Record<string, Observation | undefined>;
  overlays?: Overlay[];
  ready?: Ready;
}

export interface PreparedPackage {
  owner: object;
  version: number;
  config: PackageRecords;
  sites: SiteBinding[];
  retired: Bound[];
  shadowed: SavedSet<Bound>;
  terminalBound: Record<number, Bound | undefined>;
  nextTerminal: number;
  register: Bound[];
  authorities: Authorities;
  moduleRefs: Record<number, Uint32Array | undefined>;
  selections: CoreSelection[];
  temporary?: LeaseSelection[];
}

interface EventAction {
  entry: Entry;
  /** Field index per encoding field, or null when the rule's fields are the record's. */
  map: OutputMap | null;
  requires: number[];
}

type OutputMap = number[] | ((fields: readonly unknown[]) => unknown[]);

/**
 * One series of one instrument: this interval's aggregate, and what outlives intervals (whether
 * a point of it was sent, the running total or last value of a cumulative instrument, idleness).
 */
interface Series {
  attributes: unknown[] | Encoded;
  touched: boolean;
  /** Its first measurement this interval, monotonic nanoseconds. */
  first: number;
  /** A sum's interval sum, or a gauge's last value. */
  value: number | bigint;
  float: boolean;
  count: number;
  sum: number;
  min: number;
  max: number;
  histogram: Exponential | null;
  sent: boolean;
  /** Its first measurement since it was remembered: a cumulative point's start. */
  start: number;
  /** When a gauge's last value was measured. */
  last: number;
  /** An up-down counter's running total, or a gauge's last value. */
  total: number | bigint;
  totalFloat: boolean;
  idle: number;
  historic: boolean;
}

interface Instrument {
  entry: Entry;
  /** How many metrics each Observation records into it. One that stops stays, at 0, until what it recorded is collected. */
  shares: Record<string, number>;
  /** Whether a call of a stopped Observation recorded into it since the last collection. */
  late: boolean;
  kind: number;
  name: string;
  unit: string;
  owners: number;
  drainingOwners: number;
  /** The series remembered across intervals, at most `MAX_SERIES`. */
  series: Record<string, Series | undefined>;
  count: number;
  /** This interval's delta series the memory had no room for: sent with their own attributes. */
  transient: Record<string, Series | undefined>;
  /** Distinct series measured this interval, at most `MAX_SERIES` (the overflow series aside). */
  measured: number;
  /** Measurements no series had room for: attributes all missing. */
  overflow: Series | null;
  attributes: number;
  /** Per encoding-field redaction mask, or null when no field is masked. */
  masked: readonly boolean[] | null;
  /** Its remembered series with no attributes (key ''), once it has one: no key to build or look up. */
  plain: Series | null;
  /** This interval's diagnostics by reason, counted into the core's per-definition counters at collection. */
  pending: Record<string, number>;
  generation: object;
  retiredOwners: number;
  historicCount: number;
  lostLateHistory: boolean;
}

/** One definition's diagnostic under one reason. */
interface MetricCount {
  id: Uint8Array;
  reason: string;
  epoch: number;
  count: number;
}

export interface MetricAction {
  instrument: Instrument | null;
  retired: object | undefined;
  key: string;
  entry: Entry;
  kind: number;
  name: string;
  unit: string;
  float: boolean;
  /** A field index, or -1 for the literal. */
  field: number;
  literal: number | bigint;
  attributes: number[];
  masked: readonly boolean[] | null;
  requires: number[];
  nonnegative: boolean;
  when: Condition | null;
  /** In a plain rule, what its value is: -1 the literal, 0 the duration in seconds, 1 in nanoseconds. */
  duration: number;
}

/** A rule's `span_update`: its contribution's fields, its target and the status it sets. */
interface UpdateAction {
  entry: Entry;
  /** The encoding ID, hex. */
  hex: string;
  /** Field index per encoding field. */
  map: OutputMap;
  /** Aimed at the pair's own span; otherwise at the current span, which on Node is never an Observation span. */
  observation: boolean;
  /** -1 no status, else OTLP's code: 0 unset, 1 ok, 2 error. */
  status: number;
  /** The description's field index, or -1 for the literal. */
  description: number;
  literal: string;
  links: ReadLink[] | null;
}

interface Rule {
  capture: (scope: Scope) => unknown[] | null;
  captureMetric: (scope: Scope, fields: unknown[], requires: readonly number[]) => void;
  when: Condition | null;
  cachePaths: boolean;
  events: EventAction[];
  metrics: MetricAction[];
  updates: UpdateAction[];
  /** Ungated metrics without attributes, over durations only: what a specialized pair end runs. */
  plain: boolean;
}

interface SpanPlan {
  open: (values: unknown[], at: number, publication?: number) => OpenSpan | null;
  close: (span: OpenSpan, at: number | null, completion?: number) => void;
}

export interface Bound {
  identity: string;
  live: boolean;
  authority: Authority | undefined;
  revision: number;
  open: number;
  deadline?: Deadline;
  overlayId?: string;
  draining?: boolean;
  cut?: number;
  paired: boolean;
  /** A point definition's rules at each event; a pair's rules at its end events. */
  enter: Rule[] | null;
  ret: Rule[] | null;
  unwind: Rule[] | null;
  /** A pair's start: its captures are the start values. */
  start: Rule | null;
  startOutputs: ((values: unknown[], at: number, span: OpenSpan | null, scope: Scope, publication?: number) => void) | null;
  span: SpanPlan | null;
  terminalRef: number;
  /** For the result-only terminal admission: null when it can't take one, else whether it reads the result. */
  resultOnly: boolean | null;
  sums: { count: Instrument; elapsed: Instrument; increment: number } | null;
  metrics: MetricAction[];
  registered: number;
  metricCondition?: string;
  metricRefusalReported?: boolean;
  outputs: number;
  /**
   * A pair with no span, no start values or start events, whose end rules are all `plain`:
   * its calls keep no receiver or arguments and run no generic interpreter.
   */
  fast: boolean;
}

interface Authority {
  id: string;
  incarnation: string;
  stopSerial: number;
  scope: string;
}

type Authorities = Record<string, Authority | undefined>;

interface LateSeries {
  key: string;
  series: Series;
  instrument: Instrument;
  ordinary: boolean;
}

interface FundedCut {
  credit: CutCredit;
  plan: MetricCut;
  ordinary: Map<Series, FundedFrame>;
  late: Record<string, LateSeries | undefined>;
  lateFrames: Record<string, FundedFrame | undefined>;
  idleMatches?: SavedSet<Series>;
}

interface FrozenCut {
  credit: CutCredit;
  frames: PointRecord[][];
  contents: BatchContents[];
  sequence: number;
  next: number;
}

interface Pair {
  start: unknown[];
  startBytes: number;
  startedAt: number;
  span: OpenSpan | null;
  publication?: number;
}

class OpenSpan {
  charged = 0;
  ids: SharedSpanIds | null = null;
  constructor(
    /** The caller's trace context as read, or null: checked, and the span's IDs drawn, at encode. */
    readonly traceId: string | null,
    readonly parentSpanId: string | null,
    readonly flags: number,
    readonly start: number,
    readonly contribution: Contribution,
    readonly traceState: string
  ) {}
  /** The span updates' contributions, after its own. */
  more: Contribution[] | null = null;
  status = 0;
  message = '';

  enclosing(): SharedSpanIds {
    return this.ids ??= new SharedSpanIds(this.traceId, this.parentSpanId, this.flags);
  }
}

/**
 * One guarded call the core holds, from its enter to its exit (or its promise's settlement). A
 * site with one binding keeps that binding's pair on the frame itself (`pairs` null).
 */
export class Frame implements Pair {
  /** Its values left the core (`withhold`): the call returned and its promise is pending. */
  parked = false;
  /** The single binding's pair: whether it started, its start values and its span. */
  paired = false;
  cancelled = false;
  publication?: number;
  start: unknown[] = EMPTY as unknown[];
  startBytes = 0;
  span: OpenSpan | null = null;
  pairs: Record<number, Pair | undefined> | null = null;
  constructor(
    readonly bound: Bound[],
    public self: unknown,
    public args: readonly unknown[],
    readonly async: boolean,
    readonly startedAt: number
  ) {}

  pairOf(index: number): Pair | null {
    if (this.pairs === null) return this.paired ? this : null;
    return this.pairs[index] ?? null;
  }

  clearPair(index: number): void {
    if (this.pairs === null) {
      this.paired = false;
      this.start = EMPTY as unknown[];
      this.startBytes = 0;
      this.span = null;
    } else delete this.pairs[index];
  }
}

interface Selected {
  report: CoreSelection;
  binding: Bound | null;
  module: number;
  site: number;
}

interface Checked {
  state: string;
  code: string | null;
  detail: string | null;
  module: number;
  site: number;
}

const UNREADABLE: Checked = { state: 'incompatible', code: 'install_failed', detail: "the definition couldn't be checked", module: -1, site: -1 };
const SUPPORTED_POINTS = { __proto__: null, enter: true, return: true, unwind: true } as unknown as Record<string, boolean | undefined>;
const INTERIOR_EVENTS = { __proto__: null, except: true, before: true, after: true, location: true } as unknown as Record<string, boolean | undefined>;
/** Bind refusals to report as `unbound` when no other offer binds. */
const BIND_REFUSALS = { __proto__: null, encoding_missing: true, encoding_refused: true, layout_refused: true, redaction_unenforceable: true } as unknown as Record<string, boolean | undefined>;

function incompatible(code: string, detail: string): Checked {
  return { state: 'incompatible', code, detail, module: -1, site: -1 };
}

/** The parameter names `args` reads bind to, anywhere in a definition. */
function argumentNames(value: unknown, out: string[]): void {
  if (saved.isArray(value)) {
    for (let i = 0; i < value.length; i++) argumentNames(value[i], out);
    return;
  }
  if (!isRecord(value)) return;
  if (value.root === 'args' && saved.isArray(value.steps) && value.steps.length > 0) {
    const first = value.steps[0];
    if (saved.isArray(first) && first[0] === 'key' && typeof first[1] === 'string') {
      let seen = false;
      for (let i = 0; !seen && i < out.length; i++) seen = out[i] === first[1];
      if (!seen) append(out, first[1]);
    }
  }
  const keys = saved.keys(value);
  for (let i = 0; i < keys.length; i++) argumentNames(value[keys[i]], out);
}

interface SiteBinding {
  module: number;
  site: number;
  /** An arrow function's calls read no `this`. */
  arrow: boolean;
  async: boolean;
  bound: Bound[];
  leases?: LeaseSelection[];
  /** Its one binding, when that binding is a duration-metrics pair: entered and ended by the specialized path. */
  fast: Bound | null;
}

interface LeaseSelection {
  active: boolean;
  site: number;
  binding: Bound;
  deadline: Deadline;
  report: CoreSelection;
  fallback?: { site: number; binding: Bound; report: CoreSelection };
}

const EMPTY: readonly unknown[] = Object.freeze([]);
const NO_RULES: Rule[] = [];

const hrtimeBigint = saved.hrtimeBigint;
/** Nanoseconds on the runtime's monotonic clock. */
export function now(): number {
  return saved.Number(hrtimeBigint());
}

/** Token space per core: a token is its core's base plus its frame slot plus one. */
export const TOKEN_SPAN = 2 ** 26;

function refused(code: string): never {
  throw new Refusal(code);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !saved.isArray(value);
}

function text(value: unknown): string {
  if (typeof value !== 'string') refused('invalid_plan');
  return value;
}

function list(value: unknown): unknown[] {
  if (!saved.isArray(value)) refused('invalid_plan');
  return value;
}

const TYPES: Record<string, number> = { __proto__: null, int: INT, float: FLOAT, bool: BOOL, string: STRING } as unknown as Record<string, number>;

function typeOf(value: unknown): number {
  const type = typeof value === 'string' ? TYPES[value] : undefined;
  if (type === undefined) refused('invalid_plan');
  return type;
}

function sha256Hex(bytes: Uint8Array): string {
  const hash = saved.createHash('sha256');
  saved.apply(saved.hashUpdate, hash, [bytes]);
  return saved.apply(saved.hashDigest, hash, ['hex']) as string;
}

/** A resource value as the codec carries it: a scalar, or an array of one scalar type. */
function resourceValue(value: unknown): ResourceValue | null {
  if (typeof value === 'string') return { tag: STRING, value };
  if (typeof value === 'boolean') return { tag: BOOL, value };
  if (typeof value === 'number') {
    if (!saved.numberIsFinite(value)) return null;
    return { tag: saved.numberIsSafeInteger(value) ? INT : FLOAT, value };
  }
  if (saved.isArray(value)) {
    const values: unknown[] = [];
    let element = -1;
    for (let i = 0; i < value.length; i++) {
      const item = resourceValue(value[i]);
      if (item === null || item.tag === 4) return null;
      if (element >= 0 && item.tag !== element) return null;
      element = item.tag;
      append(values, (item as { value: unknown }).value);
    }
    return { tag: 4, element: element < 0 ? STRING : element, values };
  }
  return null;
}

export class Core {
  private header: Header | undefined;
  private redaction: Redaction | undefined;
  private batchRecords = 1000;
  /** Unix nanoseconds at the monotonic clock's zero. */
  private wallBase = 0n;
  private readonly traceContext: TraceContextReader;
  private config: PackageRecords = { definitions: { __proto__: null } as unknown as PackageRecords['definitions'], observations: [], ready: undefined };
  private ready?: Ready;
  private heldObservations?: PackageRecords['byId'];
  private temporary?: PreparedPackage['temporary'];
  private temporaryDirty = false;
  private modules: Module[] = [];
  private readonly moduleIds = { __proto__: null } as unknown as Record<string, number | undefined>;
  private moduleRefs = { __proto__: null } as unknown as PreparedPackage['moduleRefs'];
  private bindingVersion = 0;
  private readonly planner = {};
  private sites: SiteBinding[] = [];
  /** The bound terminals by their number (the reference's low bits). */
  terminalBound: Record<number, Bound | undefined> = { __proto__: null } as unknown as Record<number, Bound | undefined>;
  private nextTerminal = 1;
  /** Frames by slot; a slot is reused once its call exits. */
  private frames: Record<number, Frame | undefined> = { __proto__: null } as unknown as Record<number, Frame | undefined>;
  private slotCount = 0;
  private freeSlots: Record<number, number> = { __proto__: null } as unknown as Record<number, number>;
  private freeCount = 0;
  private readonly tokenBase: number;
  private frameCount = 0;
  private parkedCount = 0;
  /** Calls between their enter and their exit (frames whose promise is pending aside). */
  openCalls = 0;
  openPairs = 0;
  startBytes = 0;
  private openSpans = 0;
  spanBytes = 0;
  /** Records waiting for the batcher, by queue position, and their charged bytes. Never deleted from: a slot is cleared, and both start over once empty. */
  private queue = { __proto__: null } as unknown as Record<number, EventRecord | SpanRecord | undefined>;
  private queueCharges = { __proto__: null } as unknown as Record<number, number | undefined>;
  private queueHead = 0;
  private queueTail = 0;
  private queueBytes = 0;
  /** Called when a record leaves enough waiting for a batch of its own; the runtime sends it soon after. */
  onBatchReady: (() => void) | undefined;
  /** In a worker thread, both are set for good before anything binds. */
  passOn: PassOn | undefined;
  room: Room | undefined;
  /** What the last batch drained carries. */
  contents: BatchContents | undefined;
  /** Whose records were lost since `takeLosses` last asked, by reason. */
  private losses = { __proto__: null } as unknown as Record<string, SavedSet<string> | undefined>;
  private instruments: Record<string, Instrument | undefined> = { __proto__: null } as unknown as Record<string, Instrument | undefined>;
  private instrumentCount = 0;
  private readonly retiredInstruments = { __proto__: null } as unknown as Record<string, Instrument | undefined>;
  private retiredCount = 0;
  private readonly retiredBindings = new SavedSet<Bound>();
  private readonly draining = new SavedSet<Bound>();
  private authorities: Authorities = { __proto__: null } as unknown as Authorities;
  private paidCut: FundedCut | undefined;
  private frozenCut: FrozenCut | undefined;
  private readonly instrumentNames = { __proto__: null } as unknown as Record<string, { kind: number; unit: string; count: number } | undefined>;
  private retry: Bound[] = [];
  private metricBindings = 0;
  private intervalStart = 0;
  private points: PointRecord[] = [];
  private pointsHead = 0;
  /** Metric intervals collected, the last one a flush asked for, and the events admitted by the last collection. */
  intervals = 0;
  wanted = 0;
  private collected = 0;
  private sequence = 0;
  private selections: CoreSelection[] = [];
  private refusedCounts: Record<string, number> = { __proto__: null } as unknown as Record<string, number>;
  private admitted = 0;
  private batches = 0;
  /** Each definition's diagnostics, by encoding (hex) and reason, as Python native keeps them. */
  private metricCounts: Record<string, MetricCount | undefined> = { __proto__: null } as unknown as Record<string, MetricCount | undefined>;
  /** When each counted encoding last grew, by a clock that rises with every addition. */
  private counterTouched: Record<string, number | undefined> = { __proto__: null } as unknown as Record<string, number | undefined>;
  /** Each counted encoding's epoch. */
  private counterEpochs: Record<string, number | undefined> = { __proto__: null } as unknown as Record<string, number | undefined>;
  private counterEncodings = 0;
  private counterClock = 0;
  private nextEpoch = 0;
  /** Where the next trailer's counters start: it moves by the number each batch carried. */
  private counterCursor = 0;
  /** Rule runs so far: the runtime schedules the per-request flush only after one. */
  ran = 0;
  private readonly scope: Scope = { self: undefined, args: EMPTY, result: undefined, raised: undefined, start: null, elapsedNs: 0 };

  /** `tokenBase`: a multiple of `TOKEN_SPAN` no other core in the process uses. */
  constructor(traceContext: TraceContextReader, tokenBase = 0, private readonly clocks: Clocks = systemClocks,
    private readonly cutDelivery?: CutDelivery, private readonly cutBatchLimit = 32,
    private readonly registrationHealth?: Health) {
    this.traceContext = traceContext;
    this.tokenBase = tokenBase;
  }

  /** Sets the runtime's options and starts the stream and metric interval. A failure reason or null. */
  configure(options: { resource: [string, unknown][]; schema_url?: string; redaction?: Redaction; batch_records?: number }): string | null {
    if (this.header !== undefined) return 'already_configured';
    if (!isRecord(options) || !saved.isArray(options.resource)) return 'invalid_options';
    const resource: [string, ResourceValue][] = [];
    for (let i = 0; i < options.resource.length; i++) {
      const pair = options.resource[i];
      if (!saved.isArray(pair) || typeof pair[0] !== 'string') return 'invalid_resource';
      const value = resourceValue(pair[1]);
      if (value === null) return 'invalid_resource';
      append(resource, [pair[0], value] as [string, ResourceValue]);
    }
    const stream = new saved.Uint8Array(16);
    try {
      saved.randomFillSync(stream);
    } catch {
      return 'no_random_source';
    }
    const records = options.batch_records;
    if (typeof records === 'number' && records >= 1) this.batchRecords = records < 10_000 ? records : 10_000;
    const at = now();
    this.wallBase = saved.BigInt(saved.dateNow()) * 1_000_000n - saved.BigInt(saved.round(at));
    this.intervalStart = at;
    this.header = { stream, resource, schemaUrl: typeof options.schema_url === 'string' ? options.schema_url : '' };
    this.redaction = options.redaction;
    this.rebind();
    return null;
  }

  /** A full `struct-config/1` package: its descriptor (JSON) and gzip'd payload. The refusal's code, or null. `preparePackage` and `publishPrepared` in one go. */
  init(descriptorBytes: Uint8Array, payload: Uint8Array, started?: ClockSample | null): string | null {
    const header = packageHeader(descriptorBytes, payload);
    if (typeof header === 'string') return header;
    const ready = started === undefined ? undefined : this.readyFor(header.descriptor);
    if (typeof ready === 'string') return ready;
    let decoded: Buffer;
    try {
      decoded = saved.apply(saved.gunzipSync, undefined, [payload]) as Buffer;
    } catch {
      return 'invalid_payload';
    }
    if (byteLength(decoded) !== header.size) return 'size_mismatch';
    const previous = this.previousTo(ready);
    const config = finishSteps(readRecords(decoded, previous === undefined ? undefined : this.heldObservations));
    if (typeof config === 'string') return config;
    if (ready !== undefined) {
      const refusal = finishSteps(ready.stage(config.overlays ?? [], previous, header.descriptor.serverNow, started ?? null, sample(this.clocks)));
      if (refusal !== null) return refusal;
      config.ready = ready;
    }
    this.publishPrepared(finishSteps(this.bindingSteps(config)));
    return null;
  }

  /** The state a package's descriptor starts, or its refusal's code. */
  private readyFor(descriptor: Record<string, unknown>): Ready | string {
    const { scope, result, payloadSha256 } = descriptor;
    const scopeId = isRecord(scope) ? resolveScopeId(scope) : null;
    if (!isRecord(scope) || scopeId === null || !isRecord(result) || !counter(result.revision) || typeof payloadSha256 !== 'string' ||
        typeof scope.service !== 'string' || typeof scope.environment !== 'string' ||
        typeof scope.incarnation !== 'string' || scope.incarnation === '') return 'invalid_descriptor';
    const key = toJson([scopeId, scope.service, scope.environment, scope.incarnation]);
    return new Ready(key, result.revision, payloadSha256, this.ready?.scope === key ? this.ready : undefined);
  }

  /** What is held now, when `ready` continues it. */
  private previousTo(ready: Ready | undefined): Ready | undefined {
    return ready !== undefined && this.ready?.scope === ready.scope ? this.ready : undefined;
  }

  /** Forgets which package is held, so the next one isn't checked against it. */
  forget(): void {
    this.ready = undefined;
    this.heldObservations = undefined;
  }

  /** What bindings compiled from now on mask. Set while nothing is bound. */
  setRedaction(redaction: Redaction | undefined): void {
    this.redaction = redaction;
  }

  async preparePackage(descriptor: Uint8Array, payload: Uint8Array, current: () => boolean, started?: ClockSample | null): Promise<PreparedPackage | string> {
    if (!current()) return SUPERSEDED;
    const header = packageHeader(descriptor, payload);
    if (typeof header === 'string') return header;
    const ready = started === undefined ? undefined : this.readyFor(header.descriptor);
    if (typeof ready === 'string') return ready;
    const previous = this.previousTo(ready);
    const decoded = await safe(inflate(payload, header.size));
    if (!current()) return SUPERSEDED;
    if (typeof decoded === 'string') return decoded;
    const config = await safe(inTurns(readRecords(decoded, previous === undefined ? undefined : this.heldObservations), current));
    if (typeof config === 'string') return config;
    if (ready !== undefined) {
      const refusal = await safe(inTurns(ready.stage(config.overlays ?? [], previous, header.descriptor.serverNow, started ?? null, sample(this.clocks)), current));
      if (refusal !== null) return refusal;
      config.ready = ready;
    }
    return safe(inTurns(this.bindingSteps(config), current));
  }

  publishPrepared(plan: PreparedPackage): boolean {
    if (this.planner !== plan.owner || this.bindingVersion !== plan.version) return false;
    if (plan.config.ready !== undefined) {
      plan.config.ready.publish();
      this.ready = plan.config.ready;
      this.heldObservations = plan.config.byId;
    }
    this.authorities = plan.authorities;
    if (this.retiredBindings.size > 0) {
      const held = this.retiredBindings.items();
      for (let i = 0; i < held.length; i++) if (!this.canFinishRetired(held[i])) this.releaseRetired(held[i]);
    }
    this.retireForPublication(plan);
    this.retry = plan.register;
    this.config = plan.config;
    this.temporary = plan.temporary;
    this.sites = plan.sites;
    this.moduleRefs = plan.moduleRefs;
    this.terminalBound = plan.terminalBound;
    this.nextTerminal = plan.nextTerminal;
    this.selections = plan.selections;
    this.temporaryDirty = false;
    if (this.temporary !== undefined) this.expireLeases(this.temporary);
    this.registerMetrics(true);
    this.bindingVersion++;
    return true;
  }

  /** Registers a transformed module's sites. Its reference (index + 1), or 0. */
  registerModule(id: string, registration: { file?: unknown; sites: unknown[]; unguarded?: unknown[] }): number {
    const reference = this.addModule(id, registration, false);
    if (reference !== 0) this.rebind();
    return reference;
  }

  hasMetric(id: string): boolean {
    return this.instruments[id] !== undefined;
  }

  /** Registers modules that worker threads loaded, unless this thread did too. */
  registerWorkerModules(modules: readonly { id: string; file: string; sites: unknown[]; unguarded: unknown[] }[]): void {
    let added = false;
    for (let i = 0; i < modules.length; i++) if (this.addModule(modules[i].id, modules[i], true) !== 0) added = true;
    if (added) this.rebind();
  }

  private addModule(id: string, registration: { file?: unknown; sites: unknown[]; unguarded?: unknown[] }, worker: boolean): number {
    const known = this.moduleIds[id];
    if (known !== undefined && !this.modules[known].worker) return 0;
    const sites: Site[] = [];
    const symbols = { __proto__: null } as unknown as Record<string, boolean>;
    for (let i = 0; i < registration.sites.length; i++) {
      const raw = registration.sites[i] as Record<string, unknown>;
      const symbol = raw.symbol;
      if (typeof symbol !== 'string' || symbols[symbol]) return 0;
      symbols[symbol] = true;
      const params: (string | null)[] = [];
      const rawParams = saved.isArray(raw.params) ? raw.params : [];
      for (let p = 0; p < rawParams.length; p++) append(params, typeof rawParams[p] === 'string' ? (rawParams[p] as string) : null);
      append(sites, {
        symbol,
        line: typeof raw.line === 'number' ? raw.line : null,
        params,
        async: typeof raw.async === 'boolean' ? raw.async : null,
        kind: typeof raw.kind === 'string' ? raw.kind : '',
      });
    }
    const unguarded: { symbol: string; reason: string }[] = [];
    const rawUnguarded = saved.isArray(registration.unguarded) ? registration.unguarded : [];
    for (let i = 0; i < rawUnguarded.length; i++) {
      const item = rawUnguarded[i] as { symbol?: unknown; reason?: unknown };
      if (typeof item.symbol === 'string' && typeof item.reason === 'string') append(unguarded, { symbol: item.symbol, reason: item.reason });
    }
    const module: Module = { id, file: typeof registration.file === 'string' ? registration.file : null, sites, unguarded, worker };
    if (known !== undefined && worker) {
      // Another version of a file, in a newer worker.
      put(this.modules, known, module);
      return known + 1;
    }
    // One this thread loads after a worker did takes a reference of its own: the sites may differ.
    this.moduleIds[id] = this.modules.length;
    append(this.modules, module);
    return this.modules.length;
  }

  /** Each site's guard slot: 0 dormant, a plan reference, or a tagged terminal binding. */
  bind(moduleRef: number, count: number): Uint32Array {
    const refs = new saved.Uint32Array(count);
    const active = this.moduleRefs[moduleRef - 1];
    if (active !== undefined) {
      const len = viewLength(active);
      // primordials: a new Uint32Array's indexed elements cannot be inherited setters
      for (let i = 0; i < count && i < len; i++) refs[i] = active[i];
    }
    return refs;
  }

  /**
   * A guarded call starts at `at` (`now()`): the token of the frame the core holds for it until
   * its exit, or 0 when nothing waits for it.
   */
  enter(planRef: number, receiver: unknown, args: readonly unknown[], at: number): number {
    const site = this.sites[planRef - 1];
    if (site === undefined) return 0;
    if (site.leases !== undefined) this.expireLeases(site.leases);
    if (site.fast !== null) return this.enterFast(site, at);
    const self = site.arrow ? undefined : receiver;
    const async = site.async;
    const bound = site.bound;
    const count = bound.length;
    let frame: Frame | null = null;
    const scope = this.scope;
    scope.self = self;
    scope.args = args;
    try {
      for (let i = 0; i < count; i++) {
        const binding = bound[i];
        if (binding.deadline !== undefined && !binding.deadline.permits(sample(this.clocks))) continue;
        if (!binding.paired) {
          if (binding.enter !== null) this.run(binding.enter, scope, at, null);
          if (frame === null && (binding.ret !== null || binding.unwind !== null)) frame = new Frame(bound, self, args, async, at);
          continue;
        }
        const start = binding.start as Rule;
        if (!this.allowsPair()) {
          this.refuse('invocation_limit');
          continue;
        }
        const inputs = ruleScope(start, scope);
        const values = start.capture(inputs);
        if (values === null) continue;
        const startBytes = fieldBytes(values);
        if (!this.allows(START_BYTES, this.startBytes + startBytes, MAX_START_STORAGE)) {
          this.refuse('invocation_limit');
          continue;
        }
        this.startBytes += startBytes;
        this.openPairs++;
        binding.open++;
        const publication = binding.deadline === undefined ? undefined : this.ready?.revision;
        const span = binding.span === null ? null : binding.span.open(values, at, publication);
        if (binding.startOutputs !== null) binding.startOutputs(values, at, span, inputs, publication);
        if (frame === null) frame = new Frame(bound, self, args, async, at);
        if (count === 1) {
          frame.paired = true;
          frame.start = values;
          frame.startBytes = startBytes;
          frame.span = span;
          frame.publication = publication;
        } else {
          const pairs = frame.pairs ??= { __proto__: null } as unknown as Record<number, Pair | undefined>;
          pairs[i] = { start: values, startBytes, startedAt: at, span, publication };
        }
      }
      if (frame === null) return 0;
      const slot = this.freeCount > 0 ? this.freeSlots[--this.freeCount] : this.slotCount++;
      this.frames[slot] = frame;
      this.frameCount++;
      this.openCalls++;
      return this.tokenBase + slot + 1;
    } finally {
      this.clearScope();
    }
  }

  /** Whether open calls may hold `total` of `kind`: on the main thread up to `limit`, whatever workers hold. */
  allows(kind: number, total: number, limit: number): boolean {
    return this.room === undefined ? total <= limit : this.room.hold(kind, total, limit);
  }

  private allowsPair(): boolean {
    return this.allows(PAIRS, this.openPairs + 1, MAX_INVOCATIONS);
  }

  /** A duration-metrics pair starts: a frame with its start time only. */
  private enterFast(site: SiteBinding, at: number): number {
    if (!this.allowsPair()) {
      this.refuse('invocation_limit');
      return 0;
    }
    this.openPairs++;
    (site.fast as Bound).open++;
    const frame = new Frame(site.bound, undefined, EMPTY, site.async, at);
    frame.paired = true;
    const slot = this.freeCount > 0 ? this.freeSlots[--this.freeCount] : this.slotCount++;
    this.frames[slot] = frame;
    this.frameCount++;
    this.openCalls++;
    return this.tokenBase + slot + 1;
  }

  /** A timed terminal's call starts: the binding it measures against, or null when it isn't admitted. */
  admitTimed(reference: number): Bound | null {
    const binding = this.terminalBound[reference & TERMINAL_ID_MAX];
    if (binding === undefined || binding.terminalRef !== reference || !binding.live) {
      this.refuse('binding_stopped');
      return null;
    }
    if (!this.allowsPair()) {
      this.refuse('invocation_limit');
      return null;
    }
    this.openPairs++;
    binding.open++;
    return binding;
  }

  abandonTimed(binding: Bound): void {
    this.openPairs--;
    this.releasePair(binding);
  }

  /**
   * A duration-metrics pair ends (a timed terminal, or a frame of its own): its end rules'
   * measurements, with no generic interpreter.
   */
  exitTimed(binding: Bound, kind: number, startedAt: number, at: number, allowRetired = true): void {
    this.openPairs--;
    const draining = binding.draining === true && allowRetired;
    if (!binding.live && !draining) {
      const rules = kind === 1 ? binding.unwind : binding.ret;
      try {
        if (allowRetired && kind === 0 && rules !== null && this.canFinishRetired(binding)) {
          const scope = this.scope;
          scope.self = scope.result = scope.raised = undefined;
          scope.args = EMPTY;
          scope.start = null;
          scope.elapsedNs = at - startedAt;
          this.finishRetired(rules, scope, at);
        }
      } finally {
        this.clearScope();
        this.releasePair(binding);
      }
      this.refuse('binding_stopped');
      return;
    }
    try {
      this.measureTimed(binding, kind, startedAt, at);
    } finally {
      this.releasePair(binding);
    }
  }

  private measureTimed(binding: Bound, kind: number, startedAt: number, at: number): void {
    const rules = kind === 1 ? binding.unwind : binding.ret;
    if (rules === null) return;
    this.ran++;
    const elapsedNs = at - startedAt;
    for (let r = 0; r < rules.length; r++) {
      const metrics = rules[r].metrics;
      for (let m = 0; m < metrics.length; m++) {
        const action = metrics[m];
        const instrument = action.instrument;
        if (instrument === null && this.passOn === undefined) continue;
        const amount = action.duration < 0 ? action.literal : action.duration === 0 ? elapsedNs / 1e9 : saved.round(elapsedNs);
        if (action.nonnegative && amount < 0) {
          this.refuseMeasurement(action);
          continue;
        }
        if (instrument === null) {
          this.passOn!.measure(action, amount, EMPTY, at);
          continue;
        }
        // A sum goes into its remembered series in place; anything else is the general record.
        const series = instrument.plain;
        if (series !== null && series.touched && this.paidCut?.late[action.key]?.ordinary !== false &&
            (instrument.kind === COUNTER || instrument.kind === UP_DOWN_COUNTER)) {
          const sum = series.value;
          if (typeof sum === 'number' && typeof amount === 'number') {
            const next = sum + amount;
            if (action.float || series.float || saved.numberIsSafeInteger(next)) {
              series.value = next;
              if (action.float) series.float = true;
              continue;
            }
          }
        }
        this.record(instrument, action, amount, EMPTY, at);
      }
    }
  }

  private slotOf(token: number): number {
    const slot = token - this.tokenBase - 1;
    return slot >= 0 && slot < this.slotCount ? slot : -1;
  }

  canFastMeasure(): boolean {
    return this.paidCut === undefined;
  }

  /**
   * The call's values leave the core: an ending that waits on a promise keeps no app values, so
   * its exit reads `this` and the arguments as blocked.
   */
  withhold(token: number): void {
    const slot = this.slotOf(token);
    const frame = slot < 0 ? undefined : this.frames[slot];
    if (frame === undefined || frame.parked) return;
    frame.parked = true;
    this.parkedCount++;
    this.openCalls--;
    if (frame.self !== undefined) frame.self = WITHHELD;
    const args: unknown[] = [];
    for (let i = 0; i < frame.args.length; i++) put(args, i, frame.args[i] === undefined ? undefined : WITHHELD);
    frame.args = args;
  }

  /** The frame of a call still between its enter and its exit, if the core holds one. */
  open(token: number): Frame | undefined {
    const slot = this.slotOf(token);
    const frame = slot < 0 ? undefined : this.frames[slot];
    return frame === undefined || frame.parked ? undefined : frame;
  }


  /** The tokens of the frames held, those of pending promises only with `parked`. */
  tokens(parked: boolean): number[] {
    const out: number[] = [];
    for (let slot = 0; slot < this.slotCount; slot++) {
      const frame = this.frames[slot];
      if (frame !== undefined && (parked || !frame.parked)) append(out, this.tokenBase + slot + 1);
    }
    return out;
  }

  /** A guarded call ends at `at`: `kind` 0 returned `value`, 1 threw it. */
  exit(token: number, kind: number, value: unknown, at: number, allowRetired = true): void {
    const slot = this.slotOf(token);
    const frame = slot < 0 ? undefined : this.frames[slot];
    if (frame === undefined) return;
    this.frames[slot] = undefined;
    this.freeSlots[this.freeCount++] = slot;
    this.frameCount--;
    if (frame.parked) this.parkedCount--;
    else this.openCalls--;
    if (frame.cancelled) return;
    const bound = frame.bound;
    if (frame.pairs === null && frame.paired && bound[0].fast) {
      this.exitTimed(bound[0], kind, frame.startedAt, at, allowRetired);
      return;
    }
    const scope = this.scope;
    try {
      let retired: number[] | undefined;
      for (let i = 0; i < bound.length; i++) {
        const binding = bound[i];
        const pair = frame.pairOf(i);
        if (pair !== null) {
          this.openPairs--;
          this.startBytes -= pair.startBytes;
        }
        const expired = binding.deadline !== undefined && !binding.deadline.permits(sample(this.clocks));
        const draining = binding.draining === true && allowRetired && pair !== null;
        if ((!binding.live && !draining) || expired || binding.cut !== undefined) {
          this.refuse('binding_stopped');
          if (pair !== null && pair.span !== null) {
            (binding.span as SpanPlan).close(pair.span, expired && allowRetired && binding.cut === undefined ? at : null, EXPIRED);
          }
          if (pair !== null) {
            if (allowRetired && kind === 0 && this.canFinishRetired(binding)) append(retired ??= [], i);
            else this.releasePair(binding);
          }
          continue;
        }
        if (binding.paired && pair === null) continue;
        const rules = kind === 1 ? binding.unwind : binding.ret;
        try {
          if (rules !== null) {
            scope.self = frame.self;
            scope.args = frame.args;
            scope.result = kind === 1 ? undefined : value;
            scope.raised = kind === 1 ? value : undefined;
            scope.start = pair === null ? null : pair.start;
            scope.elapsedNs = pair === null ? 0 : at - pair.startedAt;
            this.run(rules, scope, at, pair === null ? null : pair.span, pair?.publication);
          }
          if (pair !== null && pair.span !== null) {
            // A pair whose end events don't include this one leaves its span unwritten.
            (binding.span as SpanPlan).close(pair.span, rules !== null ? at : null);
          }
        } finally {
          if (pair !== null) this.releasePair(binding);
        }
      }
      if (retired === undefined) return;
      try {
        for (let i = 0; i < retired.length; i++) {
          const index = retired[i], binding = bound[index], pair = frame.pairOf(index) as Pair;
          const rules = kind === 1 ? binding.unwind : binding.ret;
          if (rules === null) continue;
          scope.self = frame.self;
          scope.args = frame.args;
          scope.result = kind === 1 ? undefined : value;
          scope.raised = kind === 1 ? value : undefined;
          scope.start = pair.start;
          scope.elapsedNs = at - pair.startedAt;
          this.finishRetired(rules, scope, at);
        }
      } finally {
        for (let i = 0; i < retired.length; i++) this.releasePair(bound[retired[i]]);
      }
    } finally {
      this.clearScope();
    }
  }

  /** Finishes a result-only admission against the binding it entered with. */
  terminal(reference: number, kind: number, value: unknown, at: number): void {
    const binding = this.terminalBound[reference & TERMINAL_ID_MAX];
    if (binding === undefined || binding.terminalRef !== reference || !binding.live) {
      this.refuse('binding_stopped');
      return;
    }
    const rules = binding.ret;
    if (kind !== 0 || rules === null) return;
    if (this.canFastMeasure() && allPlain(rules)) {
      this.measureTimed(binding, 0, at, at);
      return;
    }
    const scope = this.scope;
    scope.self = undefined;
    scope.args = EMPTY;
    scope.result = (reference & TERMINAL_RESULT) !== 0 ? value : undefined;
    scope.raised = undefined;
    scope.start = null;
    scope.elapsedNs = 0;
    try {
      this.run(rules, scope, at, null);
    } finally {
      this.clearScope();
    }
  }

  private clearScope(): void {
    const scope = this.scope;
    scope.self = scope.result = scope.raised = undefined;
    scope.args = EMPTY;
    scope.start = null;
    scope.elapsedNs = 0;
  }

  /** Writes an ended pair's span: its own contribution, then its updates'. */
  private readonly closeSpan = (open: OpenSpan, at: number | null, completion = ENDED): void => {
    this.openSpans--;
    this.spanBytes -= open.charged;
    if (at === null) return;
    open.contribution.completion = completion;
    const contributions: Contribution[] = [open.contribution];
    const more = open.more;
    if (more !== null) {
      for (let i = 0; i < more.length; i++) append(contributions, more[i]);
    }
    this.offer(new SpanRecord(open.traceId, open.parentSpanId, open.flags, open.start, at - open.start, completion, open.status, open.message, contributions, open.ids, open.traceState), open.charged);
  };

  /** A pair's events at its start, from its start values, with the caller and its own span. */
  private startEvents(events: EventAction[], values: unknown[], at: number, span: OpenSpan | null, publication?: number): void {
    const context = this.readTrace();
    for (let e = 0; e < events.length; e++) {
      const event = events[e];
      if (!hasAll(values, event.requires)) continue;
      const fields = event.map === null ? values : outputFields(values, event.map);
      const enclosing = span?.enclosing() ?? null;
      this.offer(new EventRecord(overlayEntry(event.entry, publication), at, context === null ? null : context.traceId, context === null ? null : context.spanId, context === null ? 0 : context.flags, fields, enclosing), (enclosing === null ? 24 : 32) + (context === null ? 0 : 48) + fieldBytes(fields));
    }
  }

  /**
   * One span update: a contribution to the pair's span, and its status with OpenTelemetry's
   * precedence (unset ignored, ok final, the last error wins with its message). One aimed at the
   * current span finds none: no Observation span is ever current on Node.
   */
  private readonly update = (action: UpdateAction, fields: unknown[], span: OpenSpan | null): void => {
    if (!action.observation || span === null) {
      this.refuseFor(action.entry.id, action.hex, 'no_open_span');
      return;
    }
    const refuse = (why: string) => this.refuseFor(action.entry.id, action.hex, why);
    const links = this.readLinks(action.links, fields, refuse);
    if (span.more !== null && span.more.length + 1 >= MAX_CONTRIBUTIONS) {
      refuse('contribution_limit');
      return;
    }
    const charge = (bytes: number): boolean => {
      const record = span.charged + bytes;
      if (record > MAX_SPAN_BYTES || !this.allows(SPAN_BYTES, this.spanBytes + bytes, MAX_SPAN_STORAGE)) {
        refuse(record > MAX_SPAN_BYTES ? 'record_too_large' : 'span_storage_full');
        return false;
      }
      this.spanBytes += bytes;
      span.charged = record;
      return true;
    };
    const contribution = { entry: overlayEntry(action.entry, span.contribution.entry.revision), completion: ENDED, values: outputFields(fields, action.map) };
    if (!charge(contributionBytes(contribution))) return;
    append(span.more ??= [], contribution);
    if (action.status > 0 && span.status !== 1) {
      const message = action.status === 2 ? bounded(action.description < 0 ? action.literal : fields[action.description]) : '';
      if (charge(statusBytes(message) - statusBytes(span.message))) {
        span.status = action.status;
        span.message = message;
      }
    }
    if (links !== null) {
      const kept = span.contribution.links ??= [];
      for (let i = 0; i < links.length; i++) {
        if (kept.length >= 4) refuse('link_limit');
        else if (charge(links[i].bytes)) append(kept, links[i]);
      }
    }
  };

  private readLinks(plans: ReadLink[] | null, fields: unknown[], refuse: (why: string) => void): SpanLink[] | null {
    if (plans === null) return null;
    const links: SpanLink[] = [];
    for (let i = 0; i < plans.length; i++) {
      const link = plans[i](fields);
      if (link === null) refuse('invalid_link');
      else append(links, link);
    }
    return links;
  }

  /** Runs one event's rules: each gate, then its outputs. A pair's end rules update its span. */
  private run(rules: Rule[], scope: Scope, at: number, span: OpenSpan | null, publication?: number): void {
    this.ran++;
    let traceRead = false;
    let traceId: string | null = null;
    let spanId: string | null = null;
    let flags = 0;
    for (let r = 0; r < rules.length; r++) {
      const rule = rules[r];
      const inputs = ruleScope(rule, scope);
      const fields = rule.capture(inputs);
      if (fields === null) continue;
      const events = rule.events;
      for (let e = 0; e < events.length; e++) {
        const event = events[e];
        if (!hasAll(fields, event.requires)) continue;
        if (!traceRead) {
          traceRead = true;
          const context = this.readTrace();
          if (context !== null) {
            traceId = context.traceId;
            spanId = context.spanId;
            flags = context.flags;
          }
        }
        const values = event.map === null ? fields : outputFields(fields, event.map);
        const enclosing = span?.enclosing() ?? null;
        const entry = overlayEntry(event.entry, publication ?? this.ready?.revision);
        if (publication === undefined) event.entry = entry;
        this.offer(new EventRecord(entry, at, traceId, spanId, flags, values, enclosing), (enclosing === null ? 24 : 32) + (traceId === null ? 0 : 48) + fieldBytes(values));
      }
      const metrics = rule.metrics;
      for (let m = 0; m < metrics.length; m++) this.measure(metrics[m], fields, inputs, at);
      const updates = rule.updates;
      for (let u = 0; u < updates.length; u++) {
        const action = updates[u];
        this.update(action, fields, span);
      }
    }
  }

  /** The last trace and span ID copies `readTrace` made. */
  private ownTrace = '';
  private ownSpan = '';

  /** The caller's span context, read through own data only; its remoteness only for a span (`remote`). */
  private readTrace(remote = false): { traceId: string; spanId: string; flags: number; remote: boolean } | null {
    let active: unknown;
    try {
      active = this.traceContext();
    } catch {
      return null;
    }
    if (active === null || typeof active !== 'object' || saved.isProxy(active)) return null;
    const traceId = own(active, 'traceId');
    const spanId = own(active, 'spanId');
    const flags = own(active, 'traceFlags');
    if (typeof traceId !== 'string' || traceId.length !== 32 || typeof spanId !== 'string' || spanId.length !== 16 || typeof flags !== 'number') return null;
    // Calls in one request share IDs: an ID equal to the last copy reuses it, and no app string is kept.
    if (traceId !== this.ownTrace) this.ownTrace = copyId(traceId);
    if (spanId !== this.ownSpan) this.ownSpan = copyId(spanId);
    return { traceId: this.ownTrace, spanId: this.ownSpan, flags, remote: remote && own(active, 'isRemote') === true };
  }

  /** Adds one measurement to its series, as OpenTelemetry's Python SDK aggregates. */
  private measure(action: MetricAction, fields: unknown[], scope: Scope, at: number): void {
    const instrument = action.instrument;
    if (instrument === null && this.passOn === undefined) return;
    if (action.when !== null && action.when(fields, scope) !== true) return;
    if (!hasAll(fields, action.requires)) return;
    const amount = action.field < 0 ? action.literal : (fields[action.field] as number | bigint);
    if (action.nonnegative && amount < 0) this.refuseMeasurement(action);
    else if (instrument === null) this.passOn!.measure(action, amount, fields, at);
    else this.record(instrument, action, amount, fields, at);
  }

  private canFinishRetired(binding: Bound): boolean {
    const authority = binding.authority;
    return binding.deadline === undefined && authority !== undefined && this.authorities[authority.id] === authority;
  }

  private releasePair(binding: Bound): void {
    if (--binding.open !== 0 || binding.live) return;
    if (binding.draining) this.endDrain(binding);
    if (this.retiredBindings.delete(binding)) this.releaseRetired(binding);
  }

  private releaseRetired(binding: Bound): void {
    this.retiredBindings.delete(binding);
    for (let i = 0; i < binding.metrics.length; i++) {
      const action = binding.metrics[i];
      const old = action.retired;
      if (old === undefined) continue;
      action.retired = undefined;
      const instrument = this.instruments[action.key] ?? this.retiredInstruments[action.key] ?? this.paidCut?.late[action.key]?.instrument;
      if (instrument?.generation === old && --instrument.retiredOwners === 0 && this.retiredInstruments[action.key] === instrument &&
          this.paidCut?.late[action.key] === undefined) this.forgetRetired(action.key);
    }
  }

  private finishRetired(rules: Rule[], scope: Scope, at: number): void {
    if (this.passOn !== undefined) {
      // The main thread adds it if the metric is still there.
      for (let r = 0; r < rules.length; r++) {
        const inputs = ruleScope(rules[r], scope), fields = rules[r].capture(inputs), metrics = rules[r].metrics;
        for (let m = 0; fields !== null && m < metrics.length; m++) this.measure(metrics[m], fields, inputs, at);
      }
      return;
    }
    const delivery = this.cutDelivery, header = this.header;
    if (delivery === undefined || header === undefined || !delivery.canReserveCut() || this.queueTail !== this.queueHead ||
        this.pointsHead < this.points.length || this.frozenCut !== undefined) return;
    const before = this.paidCut;
    const candidates: { rule: Rule; action: MetricAction; instrument: Instrument }[] = [];
    for (let r = 0; r < rules.length; r++) {
      const rule = rules[r];
      for (let m = 0; m < rule.metrics.length; m++) {
        const action = rule.metrics[m], old = action.retired;
        if (old === undefined) continue;
        const instrument = this.instruments[action.key] ?? this.retiredInstruments[action.key];
        if (instrument?.generation !== old || (instrument.lostLateHistory && action.attributes.length !== 0)) continue;
        append(candidates, { rule, action, instrument });
      }
    }
    if (candidates.length === 0) return;
    const plan = new MetricCut(header, this.batchRecords, this.cutBatchLimit);
    const ordinary = new saved.Map<Series, FundedFrame>();
    const late = before?.late ?? { __proto__: null } as unknown as FundedCut['late'];
    const lateFrames = { __proto__: null } as unknown as FundedCut['lateFrames'];
    const keys = saved.keys(this.instruments);
    for (let k = 0; k < keys.length; k++) {
      const key = keys[k], instrument = this.instruments[key] as Instrument;
      const cumulative = instrument.owners > instrument.drainingOwners && (instrument.kind === GAUGE || instrument.kind === UP_DOWN_COUNTER);
      if (instrument.measured === 0 && !instrument.overflow?.touched && !cumulative) continue;
      const claim = late[key];
      if (!this.fundSeries(plan, ordinary, instrument, claim, cumulative)) return;
    }
    const alreadyLate = saved.keys(late);
    for (let i = 0; i < alreadyLate.length; i++) {
      const key = alreadyLate[i], kept = late[key] as LateSeries;
      const frame = plan.include(kept.instrument.entry, kept.instrument.kind === HISTOGRAM ? HISTOGRAM_BUCKETS : 0, kept.series.attributes);
      if (frame === undefined) return;
      lateFrames[key] = frame;
    }
    for (let i = 0; i < candidates.length; i++) {
      const { action, instrument } = candidates[i];
      if (lateFrames[action.key] !== undefined) continue;
      const frame = plan.include(instrument.entry, instrument.kind === HISTOGRAM ? HISTOGRAM_BUCKETS : 0);
      if (frame === undefined) return;
      lateFrames[action.key] = frame;
    }
    const credit = delivery.reserveCut(plan.sizes());
    if (credit === undefined) return;
    const funded: FundedCut = { credit, plan, ordinary, late, lateFrames, idleMatches: before?.idleMatches };
    this.paidCut = funded;
    let used = false, active: Rule | undefined, fields: unknown[] = [], passed: boolean | undefined, inputs = scope;
    try {
      for (let i = 0; i < candidates.length; i++) {
        const { rule, action, instrument } = candidates[i];
        if (rule !== active) {
          active = rule;
          fields = [];
          passed = undefined;
          inputs = ruleScope(rule, scope);
        }
        if (passed === false) continue;
        rule.captureMetric(inputs, fields, action.attributes);
        if (!hasAll(fields, action.attributes)) continue;
        const key = metricKey(fields, action.attributes, action.masked);
        const current = instrument.series[key] ?? instrument.transient[key];
        const match = current !== undefined && saved.apply(saved.mapHas, ordinary, [current]);
        const kept = late[action.key];
        if (!match && kept !== undefined && kept.key !== key) continue;
        if (passed === undefined) {
          passed = rule.when === null || rule.when(fields, inputs) === true;
        }
        if (!passed) continue;
        if (action.when !== null && action.when(fields, inputs) !== true) continue;
        rule.captureMetric(inputs, fields, action.requires);
        if (!hasAll(fields, action.requires)) continue;
        const amount = action.field < 0 ? action.literal : fields[action.field] as number | bigint;
        if (action.nonnegative && amount < 0) {
          this.refuseMetric(instrument, 'invalid_measurement');
          continue;
        }
        let series: Series;
        if (current !== undefined && match) {
          series = current;
          if (!series.touched) (funded.idleMatches ??= new SavedSet<Series>()).add(series);
        } else {
          series = kept?.series ?? current ?? newSeries(instrument,
            seriesAttributes(instrument.masked, fields, action.attributes), at);
          if (kept === undefined) late[action.key] = { key, instrument, series, ordinary: false };
        }
        this.addMeasurement(instrument, series, action, amount, at);
        instrument.late = true;
        this.share(instrument, 0, action.entry);
        this.ran++;
        used = true;
      }
    } finally {
      if (!used) {
        if (before === undefined) delivery.releaseCut(credit);
        else delivery.reserveCut(before.plan.sizes());
        this.paidCut = before;
      }
    }
  }

  private fundSeries(plan: MetricCut, ordinary: Map<Series, FundedFrame>, instrument: Instrument, claim: LateSeries | undefined, cumulative: boolean): boolean {
    const add = (series: Series, idle: boolean): boolean => {
      if (claim?.series === series || (!series.touched && (!idle || series.historic || series.idle + 1 >= IDLE_INTERVALS))) return true;
      const frame = plan.include(instrument.entry, instrument.kind === HISTOGRAM ? HISTOGRAM_BUCKETS : 0, series.attributes);
      if (frame === undefined) return false;
      saved.apply(saved.mapSet, ordinary, [series, frame]);
      return true;
    };
    const overflow = instrument.overflow;
    const names = saved.keys(instrument.series);
    for (let i = 0; i < names.length; i++) if (!add(instrument.series[names[i]] as Series, cumulative)) return false;
    if (overflow !== null && !add(overflow, cumulative)) return false;
    const transient = saved.keys(instrument.transient);
    for (let i = 0; i < transient.length; i++) if (!add(instrument.transient[transient[i]] as Series, false)) return false;
    return true;
  }

  /** Adds an admitted measurement to its series, as OpenTelemetry's Python SDK aggregates. */
  private record(instrument: Instrument, action: MetricAction, amount: number | bigint, fields: readonly unknown[], at: number): void {
    const key = metricKey(fields, action.attributes, action.masked);
    this.addMeasurement(instrument, this.seriesFor(instrument, action.key, key, fields, action.attributes, at, 1), action, amount, at);
  }

  /** Adds what a worker thread measured in one series, as if it had been measured here. */
  measureWorkers(measured: Measured): void {
    const { metric, count, first, last, value, histogram } = measured;
    const instrument = this.instruments[metric];
    if (instrument === undefined || (instrument.kind === HISTOGRAM) !== (histogram !== null)) {
      this.refuseWorkers('metric_unregistered', count, hexBytes(metric, 32) ?? undefined);
      return;
    }
    const series = this.seriesFor(instrument, metric, measured.key, measured.attributes, EMPTY as number[], first, count);
    if (instrument.kind === GAUGE && last < series.last) {
      // Another thread measured the gauge later. If that was in an interval already sent, it is this one's value too.
      if (!series.touched) {
        series.touched = true;
        series.value = series.total;
        series.float = series.totalFloat;
      }
      return;
    }
    if (!series.touched || first < series.first) series.first = first;
    if (!series.sent && first < series.start) series.start = first;
    series.touched = true;
    if (instrument.kind === GAUGE) {
      series.value = value;
      series.float = measured.float;
      series.last = last;
    } else if (histogram === null) {
      this.addSum(instrument, series, value, measured.float);
    } else {
      series.count += count;
      series.sum += value as number;
      series.min = saved.min(series.min, histogram.min);
      series.max = saved.max(series.max, histogram.max);
      const own = series.histogram as Exponential;
      own.zero += histogram.zero;
      own.merge(histogram.scale, histogram.offset, histogram.length, histogram.counts);
    }
  }

  /** The series with this key that `count` measurements go to, the first at `at`: one there is, a new one with these fields, or the overflow series. */
  private seriesFor(instrument: Instrument, metric: string, key: string, fields: readonly unknown[] | Encoded, attributes: readonly number[], at: number, count: number): Series {
    let series = (key === '' ? instrument.plain : null) ?? instrument.series[key] ?? instrument.transient[key] ?? null;
    const paid = this.paidCut;
    const reserved = paid?.late[metric];
    const matching = reserved?.key === key && reserved.instrument.generation === instrument.generation ? reserved : undefined;
    if (matching !== undefined) series = matching.series;
    if (series === null || !series.touched || series.historic ||
        (matching !== undefined && !matching.ordinary) || paid?.idleMatches?.has(series)) {
      if (instrument.measured >= MAX_SERIES) {
        series = this.overflowOf(instrument, at, count);
      } else {
        if (series === null || (matching !== undefined && instrument.series[key] === undefined && instrument.transient[key] === undefined)) {
          const values = fields instanceof Encoded ? fields : seriesAttributes(instrument.masked, fields, attributes);
          if (instrument.count < MAX_SERIES) {
            if (instrument.count + instrument.historicCount >= MAX_SERIES) this.evictHistoric(instrument);
            series ??= newSeries(instrument, values, at);
            instrument.series[key] = series;
            instrument.count++;
            if (key === '') instrument.plain = series;
          } else if (instrument.kind === COUNTER || instrument.kind === HISTOGRAM) {
            // A delta series loses only its continuous start time.
            series ??= newSeries(instrument, values, at);
            instrument.transient[key] = series;
          } else {
            series = this.overflowOf(instrument, at, count);
          }
        }
        if (series !== instrument.overflow) {
          if (series.historic) {
            series.historic = false;
            instrument.historicCount--;
            instrument.count++;
          }
          instrument.measured++;
          if (matching !== undefined) matching.ordinary = true;
          paid?.idleMatches?.delete(series);
        }
      }
    }
    return series;
  }

  private addMeasurement(instrument: Instrument, series: Series, action: MetricAction, amount: number | bigint, at: number): void {
    if (!series.touched) {
      series.touched = true;
      series.first = at;
    }
    switch (instrument.kind) {
      case GAUGE:
        series.float = action.float;
        series.value = amount;
        series.last = at;
        return;
      case HISTOGRAM: {
        const measured = saved.Number(amount);
        series.count++;
        series.sum += measured;
        if (measured < series.min) series.min = measured;
        if (measured > series.max) series.max = measured;
        const histogram = series.histogram as Exponential;
        if (measured === 0) histogram.zero++;
        else histogram.record(measured);
        return;
      }
      default:
        this.addSum(instrument, series, amount, action.float);
    }
  }

  private evictHistoric(instrument: Instrument): void {
    const names = saved.keys(instrument.series);
    for (let i = 0; i < names.length; i++) {
      const name = names[i], series = instrument.series[name] as Series;
      if (!series.historic) continue;
      if (instrument.plain === series) instrument.plain = null;
      delete instrument.series[name];
      instrument.historicCount--;
      instrument.lostLateHistory = true;
      return;
    }
  }

  private overflowOf(instrument: Instrument, at: number, count: number): Series {
    this.refuseMetric(instrument, 'series_limit', count);
    if (instrument.overflow === null) {
      const missing: unknown[] = [];
      for (let i = 0; i < instrument.attributes; i++) append(missing, MISSING);
      instrument.overflow = newSeries(instrument, missing, at);
    }
    return instrument.overflow;
  }

  /**
   * A sum in arrival order, as Python adds: a float sum, or an int sum that becomes the float of
   * the exact sum, rounded once, when it would leave 64 bits (`integer_overflow`).
   */
  private addSum(instrument: Instrument, series: Series, amount: number | bigint, float: boolean, cumulative = false): void {
    let sum = cumulative ? series.total : series.value;
    float ||= cumulative ? series.totalFloat : series.float;
    if (float) {
      sum = typeof sum === 'number' && typeof amount === 'number' ? sum + amount : saved.Number(sum) + saved.Number(amount);
    } else {
      const next = typeof sum === 'number' && typeof amount === 'number' ? sum + amount : NaN;
      if (saved.numberIsSafeInteger(next)) sum = next;
      else {
        const wide = saved.BigInt(sum) + saved.BigInt(amount);
        if (wide > I64_MAX || wide < I64_MIN) {
          this.refuseMetric(instrument, 'integer_overflow');
          float = true;
          sum = saved.Number(wide);
        } else sum = wide;
      }
    }
    if (cumulative) {
      series.total = sum;
      series.totalFloat = float;
    } else {
      series.value = sum;
      series.float = float;
    }
  }

  /** Queues a record, charged as `bytes`, or counts it as lost. */
  offer(record: EventRecord | SpanRecord, bytes: number): void {
    if (this.passOn !== undefined) {
      this.passOn.write(record);
      return;
    }
    if (this.queueBytes + bytes > QUEUE_BYTES) {
      this.lose(entryOf(record), 'queue_full', 1);
      return;
    }
    this.queue[this.queueTail] = record;
    this.queueCharges[this.queueTail++] = bytes;
    this.queueBytes += bytes;
    this.admitted++;
    if (this.batchReady(false)) this.onBatchReady?.();
  }

  /** Whether a record of a worker thread's goes in now. It can wait in the worker's memory, so half of the queue is left for this thread's own. */
  get hasRoom(): boolean {
    return this.queueBytes < QUEUE_BYTES / 2;
  }

  /** Counts records and measurements a worker thread lost, of `entry` when it could say whose. A metric's are of all with a share in it. */
  loseWorkers(entry: Entry | undefined, reason: string, count: number): void {
    if (entry === undefined) this.refuse(reason, count);
    else this.lose(this.instruments[hexOf32(entry.id)]?.entry ?? entry, reason, count);
  }

  /** Counts what a worker thread refused. */
  refuseWorkers(reason: string, count: number, id: Uint8Array | undefined): void {
    this.refuse(reason, count);
    if (id !== undefined) this.countDefinition(id, hexOf32(id), reason, count);
  }

  /** Events, spans and metric points waiting for a batch. */
  get waiting(): number {
    return this.queueTail - this.queueHead + this.points.length - this.pointsHead;
  }

  get drained(): Drained {
    return { events: this.admitted - (this.queueTail - this.queueHead), intervals: this.intervals - (this.pointsHead < this.points.length ? 1 : 0) };
  }

  /** For a flush: asks for the current metric interval, and tells by what was `drained` before a batch whether it holds that, or anything from before now. */
  mark(): (drained: Drained) => boolean {
    const events = this.admitted, wanted = (this.wanted = this.intervals + 1);
    return (drained) => drained.events < events || drained.intervals < wanted;
  }

  /**
   * Whether enough waits for a batch of its own: a usual one, or a full one while the sender is
   * `behind`. Metric points never wait for more: the next interval isn't collected until they go.
   */
  batchReady(behind: boolean): boolean {
    return this.pointsHead < this.points.length ||
      this.queueTail - this.queueHead >= (behind ? MAX_RECORDS : this.batchRecords) || this.queueBytes >= BATCH_READY_BYTES;
  }

  private refuse(cause: string, count = 1): void {
    if (this.passOn !== undefined) this.passOn.refuse(cause, count);
    else this.refusedCounts[cause] = (this.refusedCounts[cause] ?? 0) + count;
  }

  /** Counts captured records that will never arrive, and keeps whose they were for `takeLosses`. */
  private lose(entry: Entry, reason: string, count: number): void {
    this.refuse(reason, count);
    this.countDefinition(entry.id, hexOf32(entry.id), reason, count);
    addOwners(this.losses[reason] ??= new SavedSet<string>(), entry);
  }

  /** `lose` for every record of a batch. */
  loseBatch({ records }: BatchContents, reason: string): void {
    for (let i = 0; i < records.length; i++) this.lose(records[i].entry, reason, records[i].count);
  }

  /** The Observations that lost records since the last call, by reason. */
  takeLosses(): Record<string, SavedSet<string> | undefined> {
    const losses = this.losses;
    this.losses = { __proto__: null } as unknown as typeof losses;
    return losses;
  }

  /** Adds each Observation with something still here, the current metric interval included. */
  addUnsent(owners: SavedSet<string>): void {
    this.collect(now());
    for (let i = this.queueHead; i < this.queueTail; i++) addOwners(owners, entryOf(this.queue[i]!));
    for (let i = this.pointsHead; i < this.points.length; i++) addOwners(owners, this.points[i].entry);
  }

  /** A definition's refusal: in the reason's total and in its own diagnostic. */
  private refuseFor(id: Uint8Array, hex: string, cause: string): void {
    if (this.passOn !== undefined) {
      this.passOn.refuse(cause, 1, id, hex);
      return;
    }
    this.refuse(cause);
    this.countDefinition(id, hex, cause, 1);
  }

  /** A metric instrument's refusal: in the reason's total now, and in its own diagnostic at the next collection. */
  private refuseMetric(instrument: Instrument, cause: string, count = 1): void {
    this.refuse(cause, count);
    instrument.pending[cause] = (instrument.pending[cause] ?? 0) + count;
  }

  /** A measurement its instrument can't take. */
  private refuseMeasurement(action: MetricAction): void {
    if (action.instrument === null) this.refuseFor(action.entry.id, action.key, 'invalid_measurement');
    else this.refuseMetric(action.instrument, 'invalid_measurement');
  }

  /**
   * Adds to one definition's diagnostic, cumulative within the epoch the encoding took when first
   * counted. At most `MAX_COUNTER_ENCODINGS` encodings are kept: past that the least recently
   * counted goes, and one that comes back starts a new epoch.
   */
  private countDefinition(id: Uint8Array, hex: string, reason: string, count: number): void {
    const key = hex + '/' + reason;
    let epoch = this.counterEpochs[hex];
    if (epoch === undefined) {
      epoch = ++this.nextEpoch;
      this.counterEpochs[hex] = epoch;
      this.counterEncodings++;
    }
    let kept = this.metricCounts[key];
    if (kept === undefined) {
      kept = { id, reason, epoch, count: 0 };
      this.metricCounts[key] = kept;
    }
    kept.count += count;
    this.counterTouched[hex] = ++this.counterClock;
    while (this.counterEncodings > MAX_COUNTER_ENCODINGS) {
      const touched = saved.keys(this.counterTouched);
      let oldest = touched[0];
      for (let i = 1; i < touched.length; i++) if ((this.counterTouched[touched[i]] as number) < (this.counterTouched[oldest] as number)) oldest = touched[i];
      delete this.counterTouched[oldest];
      delete this.counterEpochs[oldest];
      this.counterEncodings--;
      const keys = saved.keys(this.metricCounts);
      for (let i = 0; i < keys.length; i++) if (hexOf32((this.metricCounts[keys[i]] as MetricCount).id) === oldest) delete this.metricCounts[keys[i]];
    }
  }

  /** The counters a trailer offers, in encoding and reason order, starting at the cursor. */
  private trailerCounters(reasons: readonly [string, number][]): RefusalCounter[] {
    const keys = saved.keys(this.metricCounts);
    sortStrings(keys);
    const items: RefusalCounter[] = [];
    for (let i = 0; i < keys.length; i++) {
      const kept = this.metricCounts[keys[i]] as MetricCount;
      let reason = -1;
      for (let r = 0; r < reasons.length && reason < 0; r++) if (reasons[r][0] === kept.reason) reason = r;
      if (reason >= 0) append(items, { id: kept.id, epoch: kept.epoch, reason, count: kept.count });
    }
    if (items.length === 0) return items;
    const start = this.counterCursor % items.length;
    const rotated: RefusalCounter[] = [];
    for (let i = 0; i < items.length; i++) append(rotated, items[(start + i) % items.length]);
    return rotated;
  }

  /** The controller's tick: collects the metric interval every minute (now, with `force`), and when a flush asked for it. Points go before
   * events, so a flush's wait until all that waited at the last collection has gone: they hold up no earlier flush. True when points wait. */
  tick(force: boolean, at = now()): boolean {
    if (this.openSpans !== 0) this.clearCutPairs(at, true);
    const due = force || at - this.intervalStart >= COLLECTION_INTERVAL_NS;
    if (due || (this.wanted > this.intervals && this.drained.events >= this.collected)) {
      if (this.pointsHead === this.points.length) this.collect(at);
      else if (due) this.refuse('metric_collection_skipped');
    }
    if (this.retry.length > 0) this.registerMetrics();
    return this.pointsHead < this.points.length || this.frozenCut !== undefined;
  }

  /**
   * One point per series measured in the interval, and one per remembered series of a cumulative
   * instrument; a series idle for `IDLE_INTERVALS` collections is forgotten (`series_evicted`).
   */
  private collect(at: number): void {
    const paid = this.paidCut, before = this.drained;
    this.intervals = before.intervals + 1;
    this.collected = this.admitted;
    const keys = saved.keys(this.instruments);
    for (let k = 0; k < keys.length; k++) {
      const instrument = this.instruments[keys[k]] as Instrument;
      const names = saved.keys(instrument.series);
      for (let s = 0; s < names.length; s++) {
        const forgotten = instrument.series[names[s]] as Series;
        if (!this.fold(instrument, forgotten, at, 0)) continue;
        if (instrument.plain === forgotten) instrument.plain = null;
        delete instrument.series[names[s]];
        if (forgotten.historic) instrument.historicCount--;
        else instrument.count--;
        this.refuseMetric(instrument, 'series_evicted');
      }
      if (instrument.overflow !== null && this.fold(instrument, instrument.overflow, at, OVERFLOW_SERIES)) instrument.overflow = null;
      const transient = saved.keys(instrument.transient);
      for (let s = 0; s < transient.length; s++) this.fold(instrument, instrument.transient[transient[s]] as Series, at, 0);
      if (transient.length > 0) instrument.transient = { __proto__: null } as unknown as Record<string, Series | undefined>;
      instrument.measured = 0;
      const reasons = saved.keys(instrument.pending);
      for (let r = 0; r < reasons.length; r++) {
        this.countDefinition(instrument.entry.id, hexOf32(instrument.entry.id), reasons[r], instrument.pending[reasons[r]]);
        delete instrument.pending[reasons[r]];
      }
      if (instrument.owners === 0) {
        delete this.instruments[keys[k]];
        this.instrumentCount--;
        if (instrument.retiredOwners > 0) {
          this.retiredInstruments[keys[k]] = instrument;
          this.retiredCount++;
        }
      }
    }
    if (paid !== undefined) {
      const keys = saved.keys(paid.late);
      for (let i = 0; i < keys.length; i++) {
        const key = keys[i], claim = paid.late[key] as LateSeries;
        if (claim.series.touched) this.fold(claim.instrument, claim.series, at, 0);
        const instrument = this.instruments[key] ?? this.retiredInstruments[key];
        if (instrument?.generation === claim.instrument.generation && instrument.series[claim.key] === undefined) {
          if (instrument.count + instrument.historicCount < MAX_SERIES) {
            claim.series.historic = true;
            instrument.series[claim.key] = claim.series;
            if (claim.key === '') instrument.plain = claim.series;
            instrument.historicCount++;
          } else instrument.lostLateHistory = true;
        }
        if (instrument?.retiredOwners === 0) this.forgetRetired(key);
      }
      this.paidCut = undefined;
      const frames: PointRecord[][] = [], indices: number[] = [], contents: BatchContents[] = [];
      for (let i = 0; i < paid.plan.frames.length; i++) {
        const { points } = paid.plan.frames[i];
        if (points.length === 0) continue;
        append(frames, points);
        append(indices, i);
        append(contents, contentsOf(points, points.length, before));
      }
      this.cutDelivery?.publishCut(paid.credit, indices, contents);
      if (frames.length > 0) {
        this.frozenCut = { credit: paid.credit, frames, contents, sequence: this.sequence, next: 0 };
        this.sequence += frames.length;
      }
    }
    const kept = { ...this.instruments, ...this.retiredInstruments }, all = saved.keys(kept);
    for (let k = 0; k < all.length; k++) {
      kept[all[k]]!.late = false;
      this.share(kept[all[k]]!);
    }
    this.intervalStart = at;
  }

  private keepPoint(instrument: Instrument, series: Series, point: PointRecord): void {
    const paid = this.paidCut;
    if (paid !== undefined) {
      const key = hexOf32(instrument.entry.id);
      const frame = paid.late[key]?.series === series
        ? paid.lateFrames[key] : saved.apply(saved.mapGet, paid.ordinary, [series]) as FundedFrame | undefined;
      if (frame !== undefined) {
        append(frame.points, point);
        return;
      }
    }
    append(this.points, point);
  }

  /** The series' point for the interval, if it has one. True when the series is forgotten. */
  private fold(instrument: Instrument, series: Series, at: number, overflow: number): boolean {
    const kind = instrument.kind;
    // An int sum past 64 bits is the float of the exact sum, as Python sends it.
    const sumOf = (value: number | bigint, float: boolean): number => (float || (typeof value === 'number' && !saved.numberIsSafeInteger(value)) ? FLOAT_SUM : INT_SUM);
    if (!series.touched) {
      if (instrument.owners === instrument.drainingOwners || series.historic) return false;
      series.idle++;
      if (series.idle >= IDLE_INTERVALS) return true;
      // A cumulative instrument sends every series it remembers, measured or not.
      if (kind === UP_DOWN_COUNTER) this.keepPoint(instrument, series, new PointRecord(instrument.entry, series.attributes, at, series.start, overflow, sumOf(series.total, series.totalFloat), series.total, null));
      else if (kind === GAUGE) this.keepPoint(instrument, series, new PointRecord(instrument.entry, series.attributes, at, null, overflow, series.totalFloat ? FLOAT_GAUGE : INT_GAUGE, series.total, null));
      return false;
    }
    const flags = (series.sent ? 0 : NEW_SERIES) | overflow;
    // Delta: the first interval starts at the first measurement, later ones at the previous collection.
    const deltaStart = series.sent ? this.intervalStart : series.first;
    let point: PointRecord;
    if (kind === COUNTER) {
      point = new PointRecord(instrument.entry, series.attributes, at, deltaStart, flags, sumOf(series.value, series.float), series.value, null);
    } else if (kind === UP_DOWN_COUNTER) {
      this.addSum(instrument, series, series.value, series.float, true);
      point = new PointRecord(instrument.entry, series.attributes, at, series.start, flags, sumOf(series.total, series.totalFloat), series.total, null);
    } else if (kind === GAUGE) {
      series.total = series.value;
      series.totalFloat = series.float;
      point = new PointRecord(instrument.entry, series.attributes, at, null, flags, series.float ? FLOAT_GAUGE : INT_GAUGE, series.value, null);
    } else {
      const histogram = series.histogram as Exponential;
      const summary = {
        count: series.count,
        sum: series.sum,
        min: series.min,
        max: series.max,
        zero: histogram.zero,
        scale: histogram.reportedScale(),
        offset: histogram.offset,
        counts: histogram.counts(),
      };
      point = new PointRecord(instrument.entry, series.attributes, at, deltaStart, flags, EXPONENTIAL_HISTOGRAM, 0, summary);
      histogram.reset();
      series.count = 0;
      series.sum = 0;
      series.min = Infinity;
      series.max = -Infinity;
    }
    this.keepPoint(instrument, series, point);
    series.value = 0;
    series.float = false;
    series.touched = false;
    series.sent = true;
    series.idle = 0;
    return false;
  }

  get paidFrames(): number {
    const cut = this.frozenCut;
    return cut === undefined ? 0 : cut.frames.length - cut.next;
  }

  cancelPaid(): void {
    const credit = (this.frozenCut ?? this.paidCut)?.credit;
    this.frozenCut = this.paidCut = undefined;
    if (credit !== undefined) this.cutDelivery?.releaseCut(credit);
  }

  drainPaid(): boolean {
    const cut = this.frozenCut, header = this.header, delivery = this.cutDelivery;
    if (cut === undefined || header === undefined || delivery === undefined) return false;
    const points = cut.frames[cut.next];
    let body: Uint8Array | null = null;
    try {
      const seed = drawRandom(0);
      if (seed !== null) {
        const reasons = this.reasons();
        const batch = encodeBatch(header, cut.sequence + cut.next, seed, this.wallBase, points, points.length,
          { reasons, counters: this.trailerCounters(reasons) });
        if (batch !== null && batch.taken === points.length && byteLength(batch.bytes) > 0) {
          body = batch.bytes;
          this.counterCursor += batch.carried;
          this.batches++;
        }
      }
    } finally {
      if (body === null) this.loseBatch(cut.contents[cut.next], 'encode_failed');
      delivery.offerCut(cut.credit, body);
      points.length = 0;
      if (++cut.next === cut.frames.length) this.frozenCut = undefined;
    }
    return true;
  }

  /** The next uncompressed batch, and its `contents`: metric points first, then up to `limit` events and spans in order; or null. */
  drain(limit = this.batchRecords): Uint8Array | null {
    const header = this.header;
    if (header === undefined) return null;
    if (this.pointsHead < this.points.length) {
      const seed = drawRandom(0);
      if (seed === null) return null;
      const waiting = this.points.length - this.pointsHead;
      const take = waiting < this.batchRecords ? waiting : this.batchRecords;
      const records: BatchRecord[] = [];
      for (let i = 0; i < take; i++) put(records, i, this.points[this.pointsHead + i]);
      const reasons = this.reasons();
      const batch = encodeBatch(header, this.sequence, seed, this.wallBase, records, take, { reasons, counters: this.trailerCounters(reasons) });
      if (batch === null) return null;
      this.contents = contentsOf(records, batch.taken, this.drained);
      this.pointsHead += batch.taken;
      if (this.pointsHead === this.points.length) {
        this.points = [];
        this.pointsHead = 0;
      }
      if (saved.apply(saved.typedArrayLength, batch.bytes, []) === 0) {
        this.loseBatch(this.contents, 'encode_failed');
        return this.drain(limit);
      }
      this.counterCursor += batch.carried;
      this.sequence++;
      this.batches++;
      return batch.bytes;
    }
    const waiting = this.queueTail - this.queueHead;
    if (waiting === 0) return null;
    const take = waiting < limit ? waiting : limit;
    const records: BatchRecord[] = [];
    let spans = 0;
    let shared: SavedSet<SharedSpanIds> | null = null;
    for (let i = 0; i < take; i++) {
      const record = this.queue[this.queueHead + i]!;
      put(records, i, record);
      const ids = record instanceof SpanRecord ? record.ids : record instanceof EventRecord ? record.enclosing : null;
      if (ids !== null && ids.span === null) (shared ??= new SavedSet<SharedSpanIds>()).add(ids);
      else if (record instanceof SpanRecord && ids === null) spans++;
    }
    const random = drawRandom(spans + (shared?.size ?? 0));
    if (random === null) return null;
    if (shared !== null) {
      const items = shared.items();
      for (let i = 0; i < items.length; i++) items[i].assign(random, SEED_BYTES + (spans + i) * SPAN_RANDOM_BYTES);
    }
    const reasons = this.reasons();
    const batch = encodeBatch(header, this.sequence, random, this.wallBase, records, take, { reasons, counters: this.trailerCounters(reasons) });
    if (batch === null) return null;
    this.contents = contentsOf(records, batch.taken, this.drained);
    for (let i = 0; i < batch.taken; i++) {
      this.queueBytes -= this.queueCharges[this.queueHead]!;
      this.queue[this.queueHead] = undefined;
      this.queueCharges[this.queueHead++] = undefined;
    }
    const left = this.queueTail - this.queueHead;
    if (left === 0 || (this.queueHead >= QUEUE_COMPACT && this.queueHead >= left)) {
      const queue = { __proto__: null } as unknown as Record<number, EventRecord | SpanRecord | undefined>;
      const charges = { __proto__: null } as unknown as Record<number, number | undefined>;
      for (let i = 0; i < left; i++) {
        queue[i] = this.queue[this.queueHead + i];
        charges[i] = this.queueCharges[this.queueHead + i];
      }
      this.queue = queue;
      this.queueCharges = charges;
      this.queueHead = 0;
      this.queueTail = left;
    }
    if (saved.apply(saved.typedArrayLength, batch.bytes, []) === 0) {
      this.loseBatch(this.contents, 'encode_failed');
      return this.drain(limit);
    }
    this.counterCursor += batch.carried;
    this.sequence++;
    this.batches++;
    return batch.bytes;
  }

  /** Reason totals, in name order, for a batch's trailer. */
  private reasons(): [string, number][] {
    const names = saved.keys(this.refusedCounts);
    sortStrings(names);
    const out: [string, number][] = [];
    for (let i = 0; i < names.length; i++) append(out, [names[i], this.refusedCounts[names[i]]] as [string, number]);
    return out;
  }

  /** Calls `visit` with each function an enabled Observation names. */
  eachTarget(visit: (module: string, symbol: string) => void): void {
    const { definitions, observations } = this.config;
    for (let o = 0; o < observations.length; o++) {
      const { enabled, offers, temporary } = observations[o];
      const lists = enabled ? [offers, temporary?.offers ?? []] : [];
      for (let l = 0; l < lists.length; l++) {
        for (let i = 0; i < lists[l].length; i++) {
          const body = definitions[lists[l][i]]?.artifact?.definition;
          const target = isRecord(body) ? body.target : undefined;
          if (isRecord(target) && typeof target.module === 'string' && typeof target.symbol === 'string') visit(target.module, target.symbol);
        }
      }
    }
  }

  /** The core's counters and selection outcomes. */
  health(): CoreHealth {
    const refusedOut = {} as Record<string, number>;
    const names = saved.keys(this.refusedCounts);
    sortStrings(names);
    for (let i = 0; i < names.length; i++) refusedOut[names[i]] = this.refusedCounts[names[i]];
    let boundSites = 0;
    let plans = 0;
    for (let i = 0; i < this.sites.length; i++) {
      if (this.sites[i].bound.length > 0) boundSites++;
      for (let b = 0; b < this.sites[i].bound.length; b++) plans += this.sites[i].bound[b].outputs;
    }
    return {
      admitted: this.admitted,
      batches: this.batches,
      faults: 0,
      refused: refusedOut,
      bound_sites: boundSites,
      plans,
      open_frames: this.frameCount,
      open_spans: this.openSpans,
      metric_bindings: this.metricBindings,
      selections: this.selections,
    };
  }

  // -----------------------------------------------------------------------------------------
  // Selection and binding

  /** Selects every Observation again against the registered modules and binds what selects. */
  private rebind(): void {
    this.publishPrepared(finishSteps(this.bindingSteps(this.config)));
  }

  cutTemporary(): boolean {
    const leases = this.temporary;
    if (leases !== undefined) {
      this.expireLeases(leases);
      let keep = 0;
      for (let i = 0; i < leases.length; i++) if (leases[i].active) put(leases, keep++, leases[i]);
      leases.length = keep;
      if (keep === 0) this.temporary = undefined;
    }
    if (this.draining.size !== 0) {
      const at = sample(this.clocks);
      const draining = this.draining.items();
      let cut = false;
      for (let i = 0; i < draining.length; i++) {
        const binding = draining[i];
        if (binding.deadline !== undefined && !binding.deadline.permits(at)) {
          binding.cut = EXPIRED;
          this.endDrain(binding);
          cut = true;
        }
      }
      if (cut) this.clearCutPairs();
    }
    const changed = this.temporaryDirty;
    this.temporaryDirty = false;
    return changed;
  }

  private expireLeases(leases: LeaseSelection[]): void {
    const at = sample(this.clocks);
    let changed: Record<number, Bound[]> | undefined;
    let cut = false;
    for (let i = 0; i < leases.length; i++) {
      const item = leases[i];
      if (!item.active || item.deadline.permits(at)) continue;
      item.active = false;
      item.binding.cut = EXPIRED;
      cut ||= item.binding.open > 0;
      this.retire(item.binding);
      item.report.outcome = 'stopped';
      changed ??= { __proto__: null } as unknown as Record<number, Bound[]>;
      changed[item.site] ??= [];
      const fallback = item.fallback;
      if (fallback === undefined) continue;
      item.report.outcome = fallback.report.outcome;
      item.report.code = fallback.report.code;
      item.report.unbound = fallback.report.unbound;
      item.report.candidates = fallback.report.candidates;
      append(changed[fallback.site] ??= [], fallback.binding);
      if (fallback.binding.registered < fallback.binding.metrics.length) append(this.retry, fallback.binding);
    }
    if (changed === undefined) return;
    if (cut) this.clearCutPairs();
    const keys = saved.keys(changed);
    for (let i = 0; i < keys.length; i++) {
      const index = saved.Number(keys[i]), site = this.sites[index], bound: Bound[] = [];
      for (let b = 0; b < site.bound.length; b++) if (site.bound[b].live) append(bound, site.bound[b]);
      const fallbacks = changed[index];
      for (let b = 0; b < fallbacks.length; b++) append(bound, fallbacks[b]);
      site.bound = bound;
      if (site.leases !== undefined) {
        const pending: LeaseSelection[] = [];
        for (let p = 0; p < site.leases.length; p++) if (site.leases[p].active) append(pending, site.leases[p]);
        site.leases = pending.length === 0 ? undefined : pending;
      }
      const only = bound.length === 1 ? bound[0] : undefined;
      site.fast = only?.fast ? only : null;
      const refs = this.moduleRefs[site.module];
      if (refs !== undefined) refs[site.site] = site.leases !== undefined ? index + 1 : bound.length === 0 ? 0 : only?.terminalRef || index + 1;
    }
    this.registerMetrics(true);
    this.temporaryDirty = true;
    this.bindingVersion++;
  }

  private *bindingSteps(config: PackageRecords): Generator<void, PreparedPackage, void> {
    const version = this.bindingVersion;
    const kept = { __proto__: null } as unknown as Record<string, Bound | undefined>;
    const siteIndex = { __proto__: null } as unknown as Record<string, number | undefined>;
    const previous = this.sites;
    const sites: SiteBinding[] = [];
    for (let i = 0; i < previous.length; i++) {
      if ((i & 31) === 31) yield;
      const site = previous[i];
      siteIndex[`${site.module}:${site.site}`] = i;
      append(sites, { module: site.module, site: site.site, arrow: site.arrow, async: site.async, bound: [], fast: null });
      for (let b = 0; b < site.bound.length; b++) kept[site.bound[b].identity] = site.bound[b];
    }
    const plan: PreparedPackage = {
      owner: this.planner, version, config, sites, retired: [], shadowed: new SavedSet(), selections: [], register: [],
      authorities: { __proto__: null } as unknown as Authorities, nextTerminal: this.nextTerminal, temporary: undefined,
      terminalBound: { __proto__: null } as unknown as PreparedPackage['terminalBound'],
      moduleRefs: { __proto__: null } as unknown as PreparedPackage['moduleRefs'],
    };
    const wanted = { __proto__: null } as unknown as Record<string, boolean>;
    const noKept = { __proto__: null } as unknown as typeof kept;
    const addSite = (selection: Selected): number => {
      const key = `${selection.module}:${selection.site}`;
      let index = siteIndex[key];
      if (index === undefined) {
        index = sites.length;
        const info = this.modules[selection.module].sites[selection.site];
        append(sites, { module: selection.module, site: selection.site, arrow: info.kind === 'arrow', async: info.async === true, bound: [], fast: null });
        siteIndex[key] = index;
      }
      return index;
    };
    const count = this.header === undefined ? 0 : config.observations.length;
    for (let o = 0; o < count; o++) {
      if ((o & 7) === 7) yield;
      const observation = config.observations[o];
      const owner = observation.temporary === undefined ? undefined : config.ready?.owners[observation.temporary.owner];
      const scope = config.ready?.scope;
      if (scope !== undefined && observation.enabled &&
          ((observation.revision > 0 && observation.offers.length > 0) || observation.temporary !== undefined) &&
          observation.incarnation !== '') {
        const old = this.authorities[observation.id];
        plan.authorities[observation.id] = old !== undefined && old.scope === scope &&
          old.incarnation === observation.incarnation && old.stopSerial === observation.stopSerial
          ? old : { id: observation.id, scope, incarnation: observation.incarnation, stopSerial: observation.stopSerial };
      }
      const authority = plan.authorities[observation.id];
      const temporary = owner !== undefined && owner.deadline.permits(sample(this.clocks))
        ? this.select(observation, kept, config, authority, owner) : undefined;
      const selection = temporary?.binding
        ? temporary : observation.offers.length !== 0 || observation.temporary === undefined
          ? this.select(observation, kept, config, authority) : temporary;
      if (selection === undefined) continue;
      if (temporary !== undefined && temporary !== selection) {
        const candidates = temporary.report.candidates;
        for (let i = 0; i < selection.report.candidates.length; i++) append(candidates, selection.report.candidates[i]);
        selection.report.candidates = candidates;
      } else if (temporary?.binding) {
        const candidates = temporary.report.candidates;
        const offset = observation.temporary?.offers.length ?? 0;
        for (let i = 0; i < observation.offers.length; i++) {
          append(candidates, { index: offset + i, state: 'not_considered', code: null, detail: null });
        }
      }
      append(plan.selections, selection.report);
      const binding = selection.binding;
      if (binding === null) continue;
      wanted[binding.identity] = true;
      if (binding.registered < binding.metrics.length) append(plan.register, binding);
      const index = addSite(selection);
      append(sites[index].bound, binding);
      if (binding.deadline !== undefined) {
        const item: LeaseSelection = { active: true, site: index, binding, deadline: binding.deadline, report: selection.report };
        append(plan.temporary ??= [], item);
        append(sites[index].leases ??= [], item);
        if (observation.offers.length > 0) {
          const standby = this.select(observation, noKept, config, authority);
          if (standby.binding !== null) {
            const shadowed = kept[standby.binding.identity];
            if (shadowed !== undefined && shadowed.open > 0) plan.shadowed.add(shadowed);
            const fallbackSite = addSite(standby);
            item.fallback = { site: fallbackSite, binding: standby.binding, report: standby.report };
            if (fallbackSite !== index) append(sites[fallbackSite].leases ??= [], item);
          }
        }
      }
    }
    const keptIds = saved.keys(kept);
    for (let i = 0; i < keptIds.length; i++) {
      if ((i & 63) === 63) yield;
      if (!wanted[keptIds[i]]) append(plan.retired, kept[keptIds[i]] as Bound);
    }
    for (let i = 0; i < sites.length; i++) {
      if ((i & 31) === 31) yield;
      const site = sites[i];
      if (site.bound.length === 0 && site.leases === undefined) continue;
      for (let b = 0; b < site.bound.length; b++) {
        const binding = site.bound[b];
        if (kept[binding.identity] === undefined && binding.terminalRef === 0 && (binding.resultOnly !== null || binding.fast) && this.modules[site.module].sites[site.site].async === false && plan.nextTerminal <= TERMINAL_ID_MAX) {
          const reference = (TERMINAL_GUARD | (binding.resultOnly ? TERMINAL_RESULT : 0) | (binding.fast ? TERMINAL_TIMED : 0) | plan.nextTerminal++) >>> 0;
          binding.terminalRef = reference;
        }
        if (binding.terminalRef !== 0) plan.terminalBound[binding.terminalRef & TERMINAL_ID_MAX] = binding;
      }
      const only = site.bound.length === 1 ? site.bound[0] : null;
      site.fast = only?.fast ? only : null;
      const refs = plan.moduleRefs[site.module] ??= new saved.Uint32Array(this.modules[site.module].sites.length);
      // primordials: a new Uint32Array's indexed elements cannot be inherited setters
      refs[site.site] = site.leases === undefined && only !== null && only.terminalRef !== 0 ? only.terminalRef : i + 1;
    }
    return plan;
  }

  /**
   * The version an Observation selects, as `selection.rs` selects for one runtime: the first offer
   * for Node whose target is one loaded guarded function with every parameter it reads, and whose
   * outputs Node can capture. If none binds, retain the first site's bind refusal.
   */
  private select(observation: Observation, kept: Record<string, Bound | undefined>, config: PackageRecords, authority: Authority | undefined, owner?: NonNullable<Ready['owners'][string]>): Selected {
    const report: CoreSelection = { observation: observation.id, outcome: 'unavailable', code: null, unbound: null, candidates: [] };
    const none: Selected = { report, binding: null, module: -1, site: -1 };
    if (!observation.enabled) {
      report.outcome = 'stopped';
      return none;
    }
    const temporary = owner === undefined ? undefined : observation.temporary;
    const offers = temporary?.offers ?? observation.offers;
    const offset = temporary === undefined ? observation.temporary?.offers.length ?? 0 : 0;
    if (offers.length === 0) {
      report.outcome = 'no_offered_version';
      return none;
    }
    let pending = false;
    let firstUnbound: CoreSelection['candidates'][number] | undefined;
    for (let i = 0; i < offers.length; i++) {
      const definition = config.definitions[offers[i]];
      const checked = definition === undefined ? UNREADABLE : this.check(definition);
      if (checked.state !== 'selected') {
        if (checked.state === 'pending') pending = true;
        append(report.candidates, { index: offset + i, state: checked.state, code: checked.code, detail: checked.detail });
        continue;
      }
      const module = this.modules[checked.module];
      const baseline = `${config.ready?.scope ?? ''}\u0000${observation.id}\u0000${(definition as Definition).id}\u0000${observation.revision}\u0000${observation.incarnation}\u0000${observation.stopSerial}\u0000${checked.module}:${checked.site}`;
      const identity = temporary === undefined ? baseline : toJson([config.ready?.scope, observation.id, observation.incarnation,
        observation.stopSerial, (definition as Definition).id, temporary.owner, temporary.members[i], owner?.generation, checked.module, checked.site]);
      let binding = kept[identity];
      if (binding === undefined) {
        try {
          binding = this.compile(observation, definition as Definition, module, module.sites[checked.site], identity, temporary?.owner, config.ready?.revision);
          binding.authority = authority;
          if (this.registrationHealth !== undefined && authority !== undefined && binding.metrics.length > 0) {
            binding.metricCondition = `metric-registration:${observation.id}:${(definition as Definition).id}`;
          }
          if (owner !== undefined) {
            binding.deadline = owner.deadline;
            binding.overlayId = temporary?.owner;
            binding.resultOnly = null;
            binding.fast = false;
          }
        } catch (error) {
          const code = error instanceof Refusal ? error.code : 'encoding_refused';
          if (BIND_REFUSALS[code] === true) {
            const failed = { index: offset + i, state: 'incompatible', code, detail: null };
            firstUnbound ??= failed;
            append(report.candidates, failed);
          } else {
            const detail = `this runtime can't capture the definition's outputs yet (${code})`;
            append(report.candidates, { index: offset + i, state: 'incompatible', code: 'unsupported_capability', detail });
          }
          continue;
        }
      }
      append(report.candidates, { index: offset + i, state: 'selected', code: null, detail: null });
      for (let lower = i + 1; lower < offers.length; lower++) {
        append(report.candidates, { index: offset + lower, state: 'not_considered', code: null, detail: null });
      }
      report.outcome = 'selected';
      return { report, binding, module: checked.module, site: checked.site };
    }
    if (firstUnbound !== undefined) {
      report.outcome = 'selected';
      report.unbound = firstUnbound.code;
      firstUnbound.state = 'selected';
      firstUnbound.code = null;
    } else if (pending) {
      report.outcome = 'pending';
      report.code = 'pending_import';
    } else {
      report.code = report.candidates.length > 0 ? report.candidates[0].code : null;
    }
    return none;
  }

  /** One offered version against the registered modules, as `selection.rs` checks a candidate. */
  private check(definition: Definition): Checked {
    const artifact = definition.artifact;
    const body = artifact === null ? undefined : artifact.definition;
    const target = isRecord(body) ? body.target : undefined;
    const requirements = artifact === null ? undefined : artifact.requirements;
    const runtime = isRecord(requirements) ? requirements.runtime : undefined;
    if (!isRecord(target) || typeof target.module !== 'string' || typeof target.symbol !== 'string') return UNREADABLE;
    if (runtime !== undefined && typeof runtime !== 'string') return UNREADABLE;
    // An artifact that names no runtime is Python's.
    const runsOn = runtime ?? 'python';
    if (runsOn !== 'node') return incompatible('unsupported_capability', `the definition is for runtime ${runsOn}, not node`);
    const points = isRecord(requirements) ? list(requirements.points) : [];
    let interior = false;
    let unsupported: unknown = null;
    for (let i = 0; i < points.length; i++) {
      const point = text(points[i]);
      if (INTERIOR_EVENTS[point] === true) interior = true;
      else if (SUPPORTED_POINTS[point] !== true && unsupported === null) unsupported = point;
    }
    if (!interior && unsupported !== null) {
      return incompatible('unsupported_capability', `execution point ${text(unsupported)} needs source proof, which this release doesn't have`);
    }
    const index = this.moduleIds[target.module];
    if (index === undefined) return { state: 'pending', code: 'pending_import', detail: `${target.module} is not loaded`, module: -1, site: -1 };
    const found = this.modules[index];
    for (let i = 0; i < found.unguarded.length; i++) {
      if (found.unguarded[i].symbol !== target.symbol) continue;
      const code = found.unguarded[i].reason === 'operation_ambiguous' ? 'operation_ambiguous' : 'unsupported_capability';
      return incompatible(code, `${target.symbol} is not guarded`);
    }
    let site = -1;
    let matches = 0;
    for (let i = 0; i < found.sites.length; i++) {
      if (found.sites[i].symbol !== target.symbol) continue;
      site = i;
      matches++;
    }
    if (matches !== 1) {
      return { state: 'pending', code: 'pending_import', detail: `${target.symbol} has no guarded site in ${target.module}`, module: -1, site: -1 };
    }
    const guarded = found.sites[site];
    const wanted: string[] = [];
    argumentNames(body, wanted);
    for (let i = 0; i < wanted.length; i++) {
      const name = wanted[i];
      let known = name === 'this' && guarded.kind !== 'arrow';
      for (let p = 0; !known && p < guarded.params.length; p++) known = guarded.params[p] === name;
      if (!known) return incompatible('parameter_not_found', `${target.symbol} has no parameter ${name}`);
    }
    if (interior) return incompatible('unsupported_capability', 'interior pairs require lifetime support');
    return { state: 'selected', code: null, detail: null, module: index, site };
  }

  /** Compiles one selected definition at its site: every read, gate and output. */
  private compile(observation: Observation, definition: Definition, module: Module, site: Site, identity: string, overlayId?: string, publication?: number): Bound {
    const artifact = definition.artifact as Record<string, unknown>;
    const body = artifact.definition as Record<string, unknown>;
    const outputs = list(artifact.outputs);
    const outputIds = { __proto__: null } as unknown as Record<string, string>;
    for (let i = 0; i < outputs.length; i++) {
      const output = outputs[i] as Record<string, unknown>;
      outputIds[text(output.action_path)] = text(output.output_id);
    }
    const encodings = { __proto__: null } as unknown as Record<string, { id: string; definition: Record<string, unknown> }>;
    for (let i = 0; i < definition.encodings.length; i++) {
      const item = definition.encodings[i] as Record<string, unknown>;
      if (!isRecord(item) || !isRecord(item.definition)) refused('encoding_missing');
      encodings[text(item.output)] = { id: text(item.id), definition: item.definition };
    }
    const code = {
      functionName: `${module.id}.${site.symbol}`,
      filePath: module.file,
      line: site.line,
    };
    const encodingFor = (path: string): { id: string; definition: Record<string, unknown> } => {
      const output = outputIds[path];
      const found = output === undefined ? undefined : encodings[output];
      if (found === undefined) refused('encoding_missing');
      return found;
    };
    const redaction = this.redaction;
    const redact = (name: string): boolean => {
      if (redaction === undefined) return false;
      if (redaction === null) return refused('redaction_unenforceable');
      const match = matchesRedaction(redaction, name);
      if (match === null) return refused('redaction_unenforceable');
      return match;
    };
    const refuseIfMatched = (name: string) => {
      if (redact(name)) refused('redaction_unenforceable');
    };
    const linkKey = redaction === undefined ? undefined : refuseIfMatched;
    const entryFor = (path: string, kind: number, binding: boolean): { entry: Entry; fields: { name: string; type: number; masked: boolean }[] } => {
      const encoding = encodingFor(path);
      const raw = list(encoding.definition.fields);
      if (redaction === null) refused('redaction_unenforceable');
      if (redaction !== undefined) {
        if (kind !== 2) {
          for (let i = 0; i < CAPTURE_METADATA.length; i++) refuseIfMatched(CAPTURE_METADATA[i]);
          const metadata = kind === 0 ? EVENT_METADATA : SPAN_METADATA;
          for (let i = 0; i < metadata.length; i++) refuseIfMatched(metadata[i]);
        }
        const statics = list(encoding.definition.static);
        for (let i = 0; i < statics.length; i++) refuseIfMatched(text((statics[i] as Record<string, unknown>).name));
      }
      const fields: { name: string; type: number; masked: boolean }[] = [];
      const signature: number[] = [];
      for (let i = 0; i < raw.length; i++) {
        const field = raw[i] as Record<string, unknown>;
        const name = text(field.name);
        const masked = redaction !== undefined && redact(name);
        if (masked && kind === 1 && name === SPAN_NAME_FIELD) refused('redaction_unenforceable');
        append(fields, { name, type: typeOf(field.type), masked });
        append(signature, typeOf(field.type));
      }
      const id = hexBytes(encoding.id, 32);
      if (id === null) refused('encoding_refused');
      const entry: Entry = binding
        ? { key: '', kind, id, signature, observationId: observation.id, observations: [observation.id], revision: overlayId === undefined ? observation.revision : publication ?? 0, overlayId, functionName: code.functionName, filePath: code.filePath, line: code.line }
        : { key: '', kind, id, signature, observationId: '', observations: [observation.id], revision: 0, overlayId: undefined, functionName: null, filePath: null, line: null };
      entry.key = entry.overlayId === undefined
        ? `${encoding.id}\u0000${entry.observationId}\u0000${entry.revision}\u0000${entry.functionName ?? ''}\u0000${entry.filePath ?? ''}\u0000${entry.line ?? ''}`
        : entryKey(entry, entry.revision);
      return { entry, fields };
    };
    const paired = isRecord(body.start);
    const startNames: string[] = [];
    const startTypes: number[] = [];
    const rootFor = (rootName: string, first: string | null, event: string): { root: Root; skip: number } => {
      switch (rootName) {
        case 'args': {
          if (first === null) refused('invalid_plan');
          if (first === 'this') return { root: site.kind === 'arrow' ? { kind: 'absent' } : { kind: 'this' }, skip: 1 };
          for (let p = 0; p < site.params.length; p++) if (site.params[p] === first) return { root: { kind: 'arg', index: p }, skip: 1 };
          return { root: { kind: 'absent' }, skip: 1 };
        }
        case 'start': {
          if (!paired || event === 'enter' || first === null) refused('invalid_plan');
          for (let s = 0; s < startNames.length; s++) if (startNames[s] === first) return { root: { kind: 'start', slot: s }, skip: 1 };
          return refused('invalid_plan');
        }
        case 'result':
          if (event !== 'return') refused('invalid_plan');
          return { root: { kind: 'result' }, skip: 0 };
        case 'duration_s':
        case 'duration_ns':
          if (!paired || event === 'enter') refused('invalid_plan');
          return { root: { kind: rootName }, skip: 0 };
        case 'exception': {
          if (event !== 'unwind') refused('invalid_plan');
          if (first !== 'type' && first !== 'message' && first !== 'stacktrace' && first !== 'is_cancellation') return refused('unsupported_capability');
          return { root: { kind: 'exception', field: first }, skip: 1 };
        }
        default:
          return refused('unsupported_capability');
      }
    };
    let readsOnlyResult = true;
    let reads = 0;
    const rule = (node: Record<string, unknown>, event: string, prefix: string, isStart: boolean, emitNode: Record<string, unknown> | null = null, emitPrefix: string = prefix): Rule => {
      const capture = isRecord(node.capture) ? node.capture : ({} as Record<string, unknown>);
      const names = saved.keys(capture);
      const count = names.length;
      let durationsOnly = true;
      let choices = false;
      const durations: number[] = [];
      const readers: Read[] = [];
      const types: number[] = [];
      for (let i = 0; i < count; i++) {
        const field = capture[names[i]];
        if (!isRecord(field) || !isRecord(field.read)) refused('invalid_plan');
        const read = field.read;
        const type = typeOf(field.type);
        append(types, type);
        choices ||= hasOwn(read, 'if');
        if (read.root !== 'duration_s' && read.root !== 'duration_ns') durationsOnly = false;
        append(durations, read.root === 'duration_s' && type === FLOAT ? 0 : read.root === 'duration_ns' && (type === INT || type === FLOAT) ? 1 : -1);
        if (isStart) {
          append(startNames, names[i]);
          append(startTypes, type);
        }
      }
      let cachePaths = choices;
      let pathCount = 0;
      const paths = { __proto__: null } as unknown as Record<string, Read | undefined>;
      const pathFor = (read: unknown): Read => {
        if (!isRecord(read) || typeof read.root !== 'string') return refused('invalid_plan');
        const steps = list(read.steps);
        const key = cachePaths ? toJson([read.root, steps]) : '';
        if (cachePaths && paths[key] !== undefined) return paths[key];
        const first = steps.length > 0 ? text((steps[0] as unknown[])[1]) : null;
        const root = rootFor(read.root as string, first, event);
        if (steps.length - root.skip > 4) return refused('invalid_plan');
        const path: { name: string; keyed: boolean }[] = [];
        for (let s = root.skip; s < steps.length; s++) {
          const pair = list(steps[s]);
          const stepKind = text(pair[0]);
          if (stepKind !== 'key' && stepKind !== 'stored') refused('invalid_plan');
          append(path, { name: text(pair[1]), keyed: stepKind === 'key' });
        }
        reads++;
        if (read.root !== 'result') readsOnlyResult = false;
        const lowered = compilePath(root.root, path);
        if (!cachePaths) return lowered;
        const slot = pathCount++;
        return paths[key] = scope => {
          const values = scope.reads as unknown[];
          if (!hasOwn(values, slot)) put(values, slot, lowered(scope));
          return values[slot];
        };
      };
      let startRefs = false;
      // A pair's end rule also names its start values, after its own captures.
      const fieldIndex = (name: string): number => {
        for (let i = 0; i < names.length; i++) if (names[i] === name) return i;
        if (paired && !isStart) {
          for (let s = 0; s < startNames.length; s++) {
            if (startNames[s] !== name) continue;
            startRefs = true;
            return names.length + s;
          }
        }
        return refused('invalid_plan');
      };
      const readField = (fields: unknown[], scope: Scope, index: number): unknown => {
        if (!hasOwn(fields, index)) {
          put(fields, index, index < count ? readers[index](scope, fields) : scope.start?.[index - count] ?? MISSING);
        }
        return fields[index];
      };
      const operandAt = (index: number): Operand => (fields, scope) => readField(fields, scope, index);
      const field = (name: string): Operand => operandAt(fieldIndex(name));
      const conditionPath = (read: unknown): Read => {
        cachePaths = true;
        return pathFor(read);
      };
      const when = node.when === undefined ? null : compileCondition(node.when, field, conditionPath);
      const events: EventAction[] = [];
      const metrics: MetricAction[] = [];
      const emit = emitNode !== null ? emitNode : isRecord(node.emit) ? node.emit : ({} as Record<string, unknown>);
      const updates: UpdateAction[] = [];
      if (emit.span_update !== undefined) {
        if (!isRecord(emit.span_update)) refused('invalid_plan');
        const update = emit.span_update;
        const links = compileLinks(update.links, name => {
          const index = fieldIndex(name);
          return { index, type: index < names.length ? typeOf((capture[names[index]] as Record<string, unknown>).type) : startTypes[index - names.length] };
        }, linkKey);
        if (update.target !== 'observation' && update.target !== 'current') refused('invalid_plan');
        const encoding = encodingFor(emitPrefix + '/emit/span_update');
        const { entry, fields } = entryFor(emitPrefix + '/emit/span_update', 1, true);
        const attributes = isRecord(update.attributes) ? update.attributes : ({} as Record<string, unknown>);
        const map: number[] = [];
        for (let i = 0; i < fields.length; i++) {
          const name = fields[i].name;
          const operand = (saved.apply(saved.hasOwnProperty, attributes, [name]) ? attributes[name] : name === SPAN_NAME_FIELD ? update.name : undefined) as { field?: unknown };
          if (!isRecord(operand) || typeof operand.field !== 'string') refused('encoding_refused');
          const index = fieldIndex(operand.field);
          append(map, fields[i].masked ? -1 : index);
        }
        let status = -1;
        let description = -1;
        let literal = '';
        if (update.status !== undefined) {
          if (!isRecord(update.status)) refused('invalid_plan');
          const code = update.status.code;
          status = code === 'unset' ? 0 : code === 'ok' ? 1 : code === 'error' ? 2 : refused('invalid_plan');
          const described = update.status.description as unknown;
          if (typeof described === 'string') literal = described;
          else if (isRecord(described) && typeof described.field === 'string') description = fieldIndex(described.field);
          else if (isRecord(described) && typeof described.literal === 'string') literal = described.literal;
          else if (described !== undefined) refused('invalid_plan');
        }
        append(updates, { entry, hex: encoding.id, map: redaction === undefined ? map : outputMap(map), observation: update.target === 'observation', status, description, literal, links });
      }
      if (isRecord(emit.event)) {
        const path = emitPrefix + '/emit/event';
        const { entry, fields } = entryFor(path, 0, true);
        const attributes = isRecord(emit.event.attributes) ? emit.event.attributes : ({} as Record<string, unknown>);
        const map: number[] = [];
        let identity = fields.length === names.length;
        for (let i = 0; i < fields.length; i++) {
          const operand = attributes[fields[i].name] as { field?: unknown };
          if (!isRecord(operand) || typeof operand.field !== 'string') refused('encoding_refused');
          const source = fieldIndex(operand.field);
          const index = fields[i].masked ? -1 : source;
          if (index !== i) identity = false;
          append(map, index);
        }
        const requires: number[] = [];
        const rawRequires = saved.isArray(emit.event.requires) ? emit.event.requires : [];
        for (let i = 0; i < rawRequires.length; i++) {
          const required = rawRequires[i] as { field?: unknown } | string;
          append(requires, fieldIndex(typeof required === 'string' ? required : text((required as { field?: unknown }).field)));
        }
        append(events, { entry, map: identity ? null : redaction === undefined ? map : outputMap(map), requires });
      }
      if (emit.metrics !== undefined) {
        const items = list(emit.metrics);
        const fieldType = (index: number) => index < names.length ? types[index] : startTypes[index - names.length];
        const gate = (raw: unknown) => compileCondition(raw, field, conditionPath);
        for (let i = 0; i < items.length; i++) append(metrics, this.metric(items[i] as Record<string, unknown>, `${emitPrefix}/emit/metrics/${i}`, entryFor, fieldIndex, fieldType, gate));
      }
      const visiting: boolean[] = [];
      const readExpr = (raw: unknown, type: number, dependency: (name: string) => Operand, depth = 0): Read => {
        if (depth > 16 || !isRecord(raw)) return refused('invalid_plan');
        if (hasOwn(raw, 'root')) return typed(pathFor(raw), type);
        if (hasOwn(raw, 'literal')) {
          const value = typed(() => raw.literal, type)(this.scope);
          if (Issue.is(value)) return refused('invalid_plan');
          return () => value;
        }
        if (!hasOwn(raw, 'if')) return refused('invalid_plan');
        const test = compileCondition(raw.if, dependency, conditionPath, depth + 2);
        const yes = readExpr(raw.then, type, dependency, depth + 1);
        const no = readExpr(raw.else, type, dependency, depth + 1);
        return (scope, fields) => {
          const result = test(fields as unknown[], scope);
          return typeof result === 'boolean' ? (result ? yes : no)(scope, fields) :
            result.present === undefined ? result : new Issue(result.state, undefined);
        };
      };
      const lower = (index: number): void => {
        if (hasOwn(readers, index)) return;
        if (hasOwn(visiting, index) && visiting[index]) refused('invalid_plan');
        put(visiting, index, true);
        const source = capture[names[index]] as Record<string, unknown>;
        const compiled = readExpr(source.read, types[index], name => {
          const needed = fieldIndex(name);
          if (needed < count) lower(needed);
          return operandAt(needed);
        });
        put(readers, index, compiled);
        put(visiting, index, false);
      };
      for (let i = 0; i < count; i++) lower(i);
      const captureAll: (scope: Scope, fields?: unknown[]) => unknown[] = !cachePaths
        ? (startRefs ? withStart(captureOf(readers, count), count) : captureOf(readers, count))
        : (scope, fields = []) => {
          const total = count + (startRefs ? scope.start?.length ?? 0 : 0);
          for (let i = 0; i < total; i++) readField(fields, scope, i);
          return fields;
        };
      const gatedCapture = when === null ? captureAll : (scope: Scope) => {
        const fields = cachePaths ? [] : captureAll(scope);
        if (when(fields, scope) !== true) return null;
        return cachePaths ? captureAll(scope, fields) : fields;
      };
      let plain = durationsOnly && !startRefs && when === null && events.length === 0 && updates.length === 0;
      for (let i = 0; i < metrics.length; i++) {
        const action = metrics[i];
        if (action.attributes.length > 0 || action.when !== null) plain = false;
        else if (action.field >= 0) {
          const duration = durations[action.field] ?? -1;
          if (duration < 0) plain = false;
          else action.duration = duration;
        }
      }
      return { capture: gatedCapture, when, cachePaths, events, metrics, updates, plain,
        captureMetric: (scope, fields, requires) => {
          for (let i = 0; i < requires.length; i++) readField(fields, scope, requires[i]);
        },
      };
    };
    let enter: Rule[] | null = null;
    let ret: Rule[] | null = null;
    let unwind: Rule[] | null = null;
    let start: Rule | null = null;
    let span: SpanPlan | null = null;
    let startOutputs: Bound['startOutputs'] = null;
    let outputsCount = 0;
    if (paired) {
      const startNode = body.start as Record<string, unknown>;
      if (!isRecord(startNode.at) || startNode.at.event !== 'enter') refused('unsupported_capability');
      const top = isRecord(body.emit) ? body.emit : ({} as Record<string, unknown>);
      const first = rule(startNode, 'enter', '/start', true, top, '');
      start = first;
      if (first.events.length > 0) startOutputs = (values, at, open, _scope, publication) => this.startEvents(first.events, values, at, open, publication);
      if (first.metrics.length > 0 || first.updates.length > 0) {
        startOutputs = (values, at, open, scope, publication) => {
          this.ran++;
          if (first.events.length > 0) this.startEvents(first.events, values, at, open, publication);
          for (let i = 0; i < first.metrics.length; i++) this.measure(first.metrics[i], values, scope, at);
          for (let i = 0; i < first.updates.length; i++) {
            const action = first.updates[i];
            this.update(action, values, open);
          }
        };
      }
      const end = isRecord(body.end) ? list(body.end.events) : [];
      const on = body.on === undefined ? [] : list(body.on);
      const at = (event: string): Rule[] | null => {
        let found = false;
        for (let i = 0; i < end.length; i++) if (end[i] === event) found = true;
        if (!found) return null;
        const rules: Rule[] = [];
        for (let i = 0; i < on.length; i++) {
          const node = on[i] as Record<string, unknown>;
          if (isRecord(node.at) && node.at.event === event) append(rules, rule(node, event, `/on/${i}`, false));
        }
        return rules.length === 0 ? NO_RULES : rules;
      };
      for (let i = 0; i < on.length; i++) {
        const node = on[i] as Record<string, unknown>;
        const event = isRecord(node.at) ? node.at.event : undefined;
        if (event !== 'return' && event !== 'unwind') refused('unsupported_capability');
      }
      ret = at('return');
      unwind = at('unwind');
      if (isRecord(top.span)) {
        const parent = top.span.parent;
        if (parent !== 'current' && parent !== 'root' && !isRecord(parent)) refused('unsupported_capability');
        const { entry, fields } = entryFor('/emit/span', 1, true);
        const attributes = isRecord(top.span.attributes) ? top.span.attributes : ({} as Record<string, unknown>);
        const startField = (name: string): { index: number; type: number } => {
          for (let s = 0; s < startNames.length; s++) if (startNames[s] === name) return { index: s, type: startTypes[s] };
          return refused('invalid_plan');
        };
        const map: number[] = [];
        for (let i = 0; i < fields.length; i++) {
          const operand = attributes[fields[i].name] as { field?: unknown };
          if (!isRecord(operand) || typeof operand.field !== 'string') refused('encoding_refused');
          const index = startField(operand.field).index;
          append(map, fields[i].masked ? -1 : index);
        }
        const links = compileLinks(top.span.links, startField, linkKey);
        const readParent = typeof parent === 'string' ? parent : compileContext(parent.context, startField).read;
        span = this.spanPlan(readParent, entry, redaction === undefined ? map : outputMap(map), links);
        outputsCount++;
      }
    } else {
      if (!isRecord(body.at)) refused('unsupported_capability');
      const event = body.at.event;
      const rules = [rule(body, text(event), '', false)];
      if (event === 'enter') enter = rules;
      else if (event === 'return') ret = rules;
      else if (event === 'unwind') unwind = rules;
      else refused('unsupported_capability');
    }
    const all = rulesOf(start, enter, ret, unwind);
    let events = 0;
    const metrics: MetricAction[] = [];
    let updates = 0;
    for (let i = 0; i < all.length; i++) {
      events += all[i].events.length;
      for (let m = 0; m < all[i].metrics.length; m++) append(metrics, all[i].metrics[m]);
      updates += all[i].updates.length;
    }
    outputsCount += events + metrics.length + updates;
    if (outputsCount === 0) refused('unsupported_capability');
    const resultOnly = !paired && ret !== null && enter === null && unwind === null && events + metrics.length > 0 && updates === 0 && span === null && readsOnlyResult ? reads > 0 : null;
    let fast = paired && span === null && startNames.length === 0 && metrics.length > 0 && events === 0 && updates === 0;
    if (fast) {
      const startRule = start as Rule;
      if (startRule.when !== null || startRule.events.length > 0 || startRule.metrics.length > 0) fast = false;
      const ends = rulesOf(null, null, ret, unwind);
      for (let i = 0; i < ends.length; i++) if (!ends[i].plain) fast = false;
    }
    return { identity, live: true, authority: undefined, revision: observation.revision, open: 0, deadline: undefined, paired, enter, ret, unwind, start, startOutputs, span, terminalRef: 0, resultOnly, outputs: outputsCount, fast, sums: null,
      // A worker thread has no instruments of its own.
      metrics: this.passOn === undefined ? metrics : [], registered: 0 };
  }

  private spanPlan(parent: 'root' | 'current' | ReadContext, entry: Entry, map: OutputMap, links: ReadLink[] | null): SpanPlan {
    const hex = hexOf32(entry.id);
    const refuse = (why: string) => this.refuseFor(entry.id, hex, why);
    const open = (values: unknown[], at: number, publication?: number): OpenSpan | null => {
      const authored = typeof parent === 'function' ? parent(values) : undefined;
      if (authored === null) {
        refuse('invalid_parent');
        return null;
      }
      const ambient = parent === 'current' ? this.readTrace(true) : null;
      const context = authored ?? ambient;
      const flags = authored !== undefined ? SAMPLED | (authored.flags & (HAS_IS_REMOTE | IS_REMOTE)) :
        ambient === null ? SAMPLED | HAS_IS_REMOTE : (ambient.flags & 0xff) | SAMPLED | HAS_IS_REMOTE | (ambient.remote ? IS_REMOTE : 0);
      const contribution: Contribution = {
        entry: overlayEntry(entry, publication),
        completion: ENDED,
        values: outputFields(values, map),
      };
      const kept = this.readLinks(links, values, refuse);
      const traceState = authored?.traceState ?? '';
      let bytes = 96 + contributionBytes(contribution) + traceState.length;
      if (kept !== null) {
        contribution.links = kept;
        for (let i = 0; i < kept.length; i++) bytes += kept[i].bytes;
      }
      if (bytes > MAX_SPAN_BYTES || !this.allows(SPAN_BYTES, this.spanBytes + bytes, MAX_SPAN_STORAGE)) {
        refuse(bytes > MAX_SPAN_BYTES ? 'record_too_large' : 'span_limit');
        return null;
      }
      const made = new OpenSpan(context === null ? null : context.traceId, context === null ? null : context.spanId, flags, at, contribution, traceState);
      this.spanBytes += bytes;
      this.openSpans++;
      made.charged = bytes;
      return made;
    };
    return { open, close: this.closeSpan };
  }

  private metric(
    node: Record<string, unknown>,
    path: string,
    entryFor: (path: string, kind: number, binding: boolean) => { entry: Entry; fields: { name: string; type: number; masked: boolean }[] },
    fieldIndex: (name: string) => number,
    fieldType: (index: number) => number,
    gate: (node: unknown) => Condition
  ): MetricAction {
    const kind = KINDS[text(node.type)];
    if (kind === undefined) refused('invalid_plan');
    const { entry, fields } = entryFor(path, 2, false);
    const value = node.value;
    let field = -1;
    let literal: number | bigint = 0;
    let float: boolean;
    const requires: number[] = [];
    if (value instanceof FloatLiteral) {
      literal = value.value;
      float = true;
    } else if (isRecord(value)) {
      field = fieldIndex(text(value.field));
      append(requires, field);
      const declared = fieldType(field);
      if (declared !== INT && declared !== FLOAT) refused('invalid_plan');
      float = declared === FLOAT;
    } else if (typeof value === 'bigint') {
      if (value < I64_MIN || value > I64_MAX) refused('invalid_plan');
      literal = value;
      float = false;
    } else {
      if (typeof value !== 'number' || !saved.numberIsFinite(value)) refused('invalid_plan');
      literal = value;
      float = !saved.numberIsSafeInteger(value);
    }
    const attributes = isRecord(node.attributes) ? node.attributes : ({} as Record<string, unknown>);
    const attributeFields: number[] = [];
    let masked: boolean[] | null = null;
    for (let i = 0; i < fields.length; i++) {
      const operand = attributes[fields[i].name] as { field?: unknown };
      if (!isRecord(operand) || typeof operand.field !== 'string') refused('encoding_refused');
      const index = fieldIndex(operand.field);
      if (fields[i].masked) {
        if (masked === null) {
          masked = [];
          for (let j = 0; j < fields.length; j++) put(masked, j, false);
        }
        put(masked, i, true);
      } else {
        append(attributeFields, index);
        append(requires, index);
      }
    }
    const when = node.when === undefined ? null : gate(node.when);
    return { instrument: null, retired: undefined, entry, key: hexOf32(entry.id), kind, name: lowerCase(text(node.name)), unit: text(node.unit), float,
      field, literal, attributes: attributeFields, masked, requires, nonnegative: kind === COUNTER || kind === HISTOGRAM, when, duration: -1 };
  }

  private retireForPublication(plan: PreparedPackage): void {
    const config = plan.config;
    const at = this.temporary !== undefined || this.draining.size > 0 ? sample(this.clocks) : null;
    let cut = false;
    const draining = this.draining.items();
    for (let i = 0; i < draining.length; i++) {
      const binding = draining[i];
      const reason = this.pairCut(binding, config, at);
      const revised = binding.deadline === undefined && config.byId?.[binding.authority?.id ?? '']?.revision !== binding.revision;
      if (reason === undefined && !revised) continue;
      binding.cut = reason;
      this.endDrain(binding, config);
      cut ||= reason !== undefined;
    }
    for (let i = 0; i < plan.retired.length; i++) {
      const binding = plan.retired[i];
      const wasOverlay = binding.deadline !== undefined;
      const related = wasOverlay || this.config.byId?.[binding.authority?.id ?? '']?.temporary !== undefined || plan.shadowed.has(binding);
      if (related && binding.paired && binding.open > 0) {
        const reason = this.pairCut(binding, config, at);
        if (reason !== undefined) {
          binding.cut = reason;
          cut = true;
        } else if (wasOverlay || plan.shadowed.has(binding)) {
          this.beginDrain(binding);
          continue;
        }
      }
      this.retire(binding, config);
    }
    if (cut) this.clearCutPairs();
  }

  private pairCut(binding: Bound, config: PackageRecords, at: ClockSample | null): number | undefined {
    const authority = binding.authority;
    if (authority === undefined || config.ready?.scope !== authority.scope) return DISCARD;
    if (binding.deadline !== undefined) {
      const owner = binding.overlayId === undefined ? undefined : config.ready.owners[binding.overlayId];
      if (owner !== undefined && owner.deadline !== binding.deadline) binding.deadline.cap(owner.deadline);
      if (!binding.deadline.permits(at)) return EXPIRED;
    }
    const observation = config.byId?.[authority.id];
    if (observation === undefined) return binding.revision === 0 ? undefined : STOPPED;
    if (!observation.enabled || observation.incarnation !== authority.incarnation || observation.stopSerial !== authority.stopSerial) return STOPPED;
    return undefined;
  }

  private beginDrain(binding: Bound): void {
    binding.live = false;
    binding.draining = true;
    this.draining.add(binding);
    for (let i = 0; i < binding.metrics.length; i++) {
      const instrument = binding.metrics[i].instrument;
      if (instrument !== null) instrument.drainingOwners++;
    }
  }

  private endDrain(binding: Bound, config?: PackageRecords): void {
    binding.draining = false;
    this.draining.delete(binding);
    for (let i = 0; i < binding.metrics.length; i++) {
      const instrument = binding.metrics[i].instrument;
      if (instrument !== null) instrument.drainingOwners--;
    }
    this.retire(binding, config);
  }

  private clearCutPairs(at = now(), ageSpans = false): void {
    for (let f = 0; f < this.slotCount; f++) {
      const frame = this.frames[f];
      if (frame === undefined || frame.cancelled) continue;
      let removed = false, remaining = false;
      for (let i = 0; i < frame.bound.length; i++) {
        const binding = frame.bound[i];
        const pair = frame.pairOf(i);
        const aged = ageSpans && pair?.span != null && at - pair.startedAt > MAX_SPAN_AGE_NS;
        const reason = binding.cut ?? (aged ? binding.live || binding.draining ? EXPIRED : DISCARD : undefined);
        if (pair !== null && reason !== undefined) {
          if (pair.span !== null) (binding.span as SpanPlan).close(pair.span, reason === DISCARD ? null : at, reason);
          this.startBytes -= pair.startBytes;
          frame.clearPair(i);
          this.openPairs--;
          this.releasePair(binding);
          removed = true;
          if (reason !== DISCARD) this.ran++;
        } else if (pair !== null || (!binding.paired && binding.live && (binding.ret !== null || binding.unwind !== null))) {
          remaining = true;
        }
      }
      if (removed && !remaining) {
        frame.cancelled = true;
        frame.self = undefined;
        frame.args = EMPTY;
      }
    }
  }

  private retire(binding: Bound, config?: PackageRecords): void {
    binding.live = false;
    if (binding.registered === 0) return;
    const authority = binding.authority;
    const next = authority === undefined ? undefined : config?.byId?.[authority.id];
    const terminal = binding.open > 0 && next !== undefined && next.revision > binding.revision &&
      this.canFinishRetired(binding) ? binding.ret : null;
    for (let i = 0; i < binding.metrics.length; i++) {
      const action = binding.metrics[i], instrument = action.instrument;
      if (instrument === null) continue;
      this.share(instrument, -1, action.entry);
      action.instrument = null;
      let keep = false;
      if (terminal !== null) {
        for (let r = 0; r < terminal.length && !keep; r++) {
          const metrics = terminal[r].metrics;
          for (let m = 0; m < metrics.length && !keep; m++) keep = metrics[m] === action;
        }
      }
      if (keep) {
        action.retired = instrument.generation;
        instrument.retiredOwners++;
        this.retiredBindings.add(binding);
      }
      if (--instrument.owners !== 0) continue;
      const name = this.instrumentNames[action.name];
      if (name !== undefined && --name.count === 0) delete this.instrumentNames[action.name];
    }
    binding.sums = null;
    binding.registered = 0;
    this.metricBindings--;
  }

  private forgetRetired(key: string): void {
    const instrument = this.retiredInstruments[key];
    if (instrument === undefined) return;
    delete this.retiredInstruments[key];
    this.retiredCount--;
  }

  /** Counts a metric of the entry's Observation in or out, and gives the points made from now on to all with a share. */
  private share(instrument: Instrument, change = 0, entry?: Entry): void {
    const shares = instrument.shares;
    if (entry !== undefined) shares[entry.observations[0]] = (shares[entry.observations[0]] ?? 0) + change;
    const ids = saved.keys(shares), collected = instrument.measured === 0 && !instrument.overflow?.touched && !instrument.late;
    for (let i = 0; i < ids.length; i++) if (collected && shares[ids[i]] === 0) delete shares[ids[i]];
    instrument.entry = { ...instrument.entry, observations: saved.keys(shares) };
  }

  private registerMetrics(reconcile = false): void {
    const health = this.registrationHealth;
    let pending: SavedSet<string> | undefined;
    let waiting = 0;
    for (let b = 0; b < this.retry.length; b++) {
      const binding = this.retry[b];
      if (!binding.live || binding.registered === binding.metrics.length) continue;
      for (let i = 0; i < binding.metrics.length; i++) {
        const action = binding.metrics[i];
        if (action.instrument !== null) continue;
        let name = this.instrumentNames[action.name];
        if (name !== undefined && (name.kind !== action.kind || name.unit !== action.unit)) continue;
        let instrument = this.instruments[action.key];
        if (instrument === undefined) {
          if (this.instrumentCount >= MAX_INSTRUMENTS) continue;
          const series = { __proto__: null } as unknown as Instrument['series'];
          const transient = { __proto__: null } as unknown as Instrument['transient'];
          instrument = this.retiredInstruments[action.key];
          if (instrument !== undefined) this.forgetRetired(action.key);
          else {
            const cached = this.retiredCount + this.instrumentCount;
            if (cached === MAX_INSTRUMENTS) {
              const key = saved.keys(this.retiredInstruments)[0], old = this.retiredInstruments[key];
              const claim = this.paidCut?.late[key];
              if (old !== undefined && claim?.instrument === old) {
                claim.instrument = { ...old, series: { __proto__: null } as unknown as Instrument['series'],
                  transient: { __proto__: null } as unknown as Instrument['transient'], plain: null, overflow: null };
              }
              this.forgetRetired(key);
            }
            const funded = this.paidCut?.late[action.key];
            instrument = { entry: funded?.instrument.entry ?? action.entry, kind: action.kind, name: action.name, unit: action.unit, owners: 0, drainingOwners: 0, series, count: 0, transient, measured: 0, overflow: null, attributes: action.entry.signature.length, masked: action.masked, plain: null, pending: { __proto__: null } as unknown as Record<string, number>, shares: { __proto__: null, ...funded?.instrument.shares } as unknown as Record<string, number>, late: funded !== undefined, generation: funded?.instrument.generation ?? {}, retiredOwners: funded?.instrument.retiredOwners ?? 0, historicCount: 0, lostLateHistory: funded !== undefined };
            if (funded !== undefined) funded.instrument = instrument;
          }
          this.instruments[action.key] = instrument;
          this.instrumentCount++;
        } else if (instrument.kind !== action.kind || instrument.name !== action.name || instrument.unit !== action.unit) continue;
        if (instrument.owners++ === 0) {
          name ??= this.instrumentNames[action.name] = { kind: action.kind, unit: action.unit, count: 0 };
          name.count++;
        }
        action.instrument = instrument;
        this.share(instrument, 1, action.entry);
        if (binding.registered++ === 0) this.metricBindings++;
      }
      if (binding.registered < binding.metrics.length) {
        this.refuse('metric_unregistered');
        if (waiting !== b) put(this.retry, waiting, binding);
        waiting++;
        const key = binding.metricCondition;
        if (key !== undefined && binding.authority !== undefined && health !== undefined) {
          if (reconcile) (pending ??= new SavedSet<string>()).add(key);
          if (!binding.metricRefusalReported) {
            binding.metricRefusalReported = true;
            health.report(key, 'metric_unregistered', 'installation_failed', binding.authority.id);
          }
        }
      } else if (binding.metricCondition !== undefined) {
        health?.recover(binding.metricCondition);
      }
      const ret = binding.ret;
      if (binding.fast && ret?.length === 1 && ret[0].metrics.length === 2) {
        const first = ret[0].metrics[0], second = ret[0].metrics[1];
        const count = first.duration < 0 ? first : second;
        const elapsed = count === first ? second : first;
        if (count.instrument !== null && elapsed.instrument !== null && count.duration < 0 && typeof count.literal === 'number' && count.literal >= 0 &&
            count.kind === COUNTER && !count.float && elapsed.duration === 0 && elapsed.kind === COUNTER && elapsed.float) {
          binding.sums = { count: count.instrument, elapsed: elapsed.instrument, increment: count.literal };
        }
      }
    }
    this.retry.length = waiting;
    if (reconcile && this.config.ready !== undefined && health !== undefined) {
      Health.stopMetricRegistrationsExcept(health, pending);
    }
  }
}

function newSeries(instrument: Instrument, attributes: unknown[] | Encoded, at: number): Series {
  return {
    attributes,
    touched: false,
    first: at,
    value: 0,
    float: false,
    count: 0,
    sum: 0,
    min: Infinity,
    max: -Infinity,
    histogram: instrument.kind === HISTOGRAM ? new Exponential() : null,
    sent: false,
    start: at,
    last: at,
    total: 0,
    totalFloat: false,
    idle: 0,
    historic: false,
  };
}

/** Every rule of a binding, by index: no spread or iterator runs. */
function rulesOf(start: Rule | null, enter: Rule[] | null, ret: Rule[] | null, unwind: Rule[] | null): Rule[] {
  const out: Rule[] = [];
  if (start !== null) append(out, start);
  const lists = [enter, ret, unwind];
  for (let l = 0; l < 3; l++) {
    const rules = lists[l];
    if (rules !== null) for (let i = 0; i < rules.length; i++) append(out, rules[i]);
  }
  return out;
}

/**
 * A new string with a 16- or 32-unit ID's code units: exact for any content, and cheaper than
 * `ownText`'s UTF-8 round trip, which allocates two buffers.
 */
function copyId(id: string): string {
  const at = saved.uncurriedCharCodeAt;
  const first = saved.fromCharCode(at(id, 0), at(id, 1), at(id, 2), at(id, 3), at(id, 4), at(id, 5), at(id, 6), at(id, 7),
    at(id, 8), at(id, 9), at(id, 10), at(id, 11), at(id, 12), at(id, 13), at(id, 14), at(id, 15));
  if (id.length === 16) return first;
  return first + saved.fromCharCode(at(id, 16), at(id, 17), at(id, 18), at(id, 19), at(id, 20), at(id, 21), at(id, 22), at(id, 23),
    at(id, 24), at(id, 25), at(id, 26), at(id, 27), at(id, 28), at(id, 29), at(id, 30), at(id, 31));
}

function allPlain(rules: Rule[]): boolean {
  for (let i = 0; i < rules.length; i++) if (!rules[i].plain) return false;
  return true;
}

function ruleScope(rule: Rule, scope: Scope): Scope {
  return rule.cachePaths ? { ...scope, reads: [] } : scope;
}

/** The capture of a rule's fields, specialized for the common small counts. */
function captureOf(readers: Read[], count: number): (scope: Scope) => unknown[] {
  if (count === 0) return () => EMPTY as unknown[];
  const r0 = readers[0];
  if (count === 1) return (scope) => [r0(scope)];
  const r1 = readers[1];
  if (count === 2) return (scope) => [r0(scope), r1(scope)];
  const r2 = readers[2];
  if (count === 3) return (scope) => [r0(scope), r1(scope), r2(scope)];
  return (scope) => {
    const out = blank(count);
    // primordials: blank() made every element an own data property, so no inherited setter runs
    for (let i = 0; i < count; i++) out[i] = readers[i](scope);
    return out;
  };
}

/** An end rule's fields that name start values: its captures, then the pair's start values. */
function withStart(capture: (scope: Scope) => unknown[], count: number): (scope: Scope) => unknown[] {
  return (scope) => {
    const own = capture(scope);
    const start = scope.start;
    const out = blank(count + (start === null ? 0 : start.length));
    // primordials: blank() made every element an own data property, so no inherited setter runs
    for (let i = 0; i < count; i++) out[i] = own[i];
    // primordials: blank() made every element an own data property, so no inherited setter runs
    if (start !== null) for (let s = 0; s < start.length; s++) out[count + s] = start[s];
    return out;
  };
}

function remap(fields: readonly unknown[], map: readonly number[]): unknown[] {
  const count = map.length;
  if (count === 1) return [fields[map[0]]];
  if (count === 2) return [fields[map[0]], fields[map[1]]];
  const out = blank(count);
  // primordials: blank() made every element an own data property, so no inherited setter runs
  for (let i = 0; i < count; i++) out[i] = fields[map[i]];
  return out;
}

export function seriesAttributes(masked: readonly boolean[] | null, fields: readonly unknown[], attributes: readonly number[]): unknown[] {
  if (masked === null) return attributes.length === 0 ? EMPTY as unknown[] : remap(fields, attributes);
  const out = blank(masked.length);
  let k = 0;
  // primordials: blank() made every element an own data property, so no inherited setter runs
  for (let i = 0; i < masked.length; i++) out[i] = masked[i] ? REDACTED : fields[attributes[k++]];
  return out;
}

function outputMap(map: number[]): OutputMap {
  for (let i = 0; i < map.length; i++) {
    if (map[i] >= 0) continue;
    return fields => {
      const out = blank(map.length);
      // primordials: blank() made every element an own data property, so no inherited setter runs
      for (let f = 0; f < map.length; f++) out[f] = map[f] < 0 ? REDACTED : fields[map[f]];
      return out;
    };
  }
  return map;
}

function outputFields(fields: readonly unknown[], map: OutputMap): unknown[] {
  return typeof map === 'function' ? map(fields) : remap(fields, map);
}

function hasAll(fields: readonly unknown[], required: readonly number[]): boolean {
  for (let i = 0; i < required.length; i++) if (fields[required[i]] instanceof Issue) return false;
  return true;
}

/** Names a series in its metric, by its attributes' values. Also by which are masked: a worker thread can mask more of them. */
export function metricKey(fields: readonly unknown[], attributes: readonly number[], masked: readonly boolean[] | null): string {
  if (attributes.length === 0) return '';
  let key = '';
  if (masked !== null) for (let i = 0; i < masked.length; i++) key += masked[i] ? 'x' : '-';
  for (let i = 0; i < attributes.length; i++) {
    const value = fields[attributes[i]];
    if (typeof value === 'string') key += `s${value.length}:${value}`;
    else if (typeof value === 'boolean') key += value ? 't' : 'f';
    else key += `n${value as number | bigint};`;
  }
  return key;
}

/** An own data property's value, or undefined; never a getter or a trap. */
function own(object: object, key: string): unknown {
  let descriptor: PropertyDescriptor | undefined;
  try {
    descriptor = saved.getOwnPropertyDescriptor(object, key);
  } catch {
    return undefined;
  }
  return descriptor === undefined ? undefined : descriptor.value;
}

/**
 * One batch's random bytes from one OS draw: its seed, then each span's ID and root trace ID, none
 * all zero. Null without a random source.
 */
export function drawRandom(spans: number): Uint8Array | null {
  const bytes = new saved.Uint8Array(SEED_BYTES + spans * SPAN_RANDOM_BYTES);
  for (let attempt = 0; attempt < 4; attempt++) {
    try {
      saved.randomFillSync(bytes);
    } catch {
      return null;
    }
    let zero = false;
    for (let s = 0; s < spans && !zero; s++) {
      const at = SEED_BYTES + s * SPAN_RANDOM_BYTES;
      zero = allZero(bytes, at, 8) || allZero(bytes, at + 8, 16);
    }
    if (!zero) return bytes;
  }
  return null;
}

function allZero(bytes: Uint8Array, at: number, count: number): boolean {
  for (let i = 0; i < count; i++) if (bytes[at + i] !== 0) return false;
  return true;
}

const HEX = '0123456789abcdef';

/** A status description as the codec carries it: a string, at most `MAX_STATUS_CHARS` code points. */
function bounded(value: unknown): string {
  if (value instanceof LongText) return value.prefix;
  if (typeof value !== 'string') return '';
  if (value.length <= MAX_STATUS_CHARS) return value;
  let points = 0;
  for (let i = 0; i < value.length; i++) {
    if (points === MAX_STATUS_CHARS) return saved.apply(saved.stringSlice, value, [0, i]) as string;
    const unit = saved.uncurriedCharCodeAt(value, i);
    if (unit >= 0xd800 && unit <= 0xdbff && i + 1 < value.length) {
      const next = saved.uncurriedCharCodeAt(value, i + 1);
      if (next >= 0xdc00 && next <= 0xdfff) i++;
    }
    points++;
  }
  return value;
}

function entryOf(record: BatchRecord): Entry {
  return record instanceof SpanRecord ? record.contributions[0].entry : record.entry;
}

/** The first `taken` records, counted by definition entry. */
function contentsOf(records: readonly BatchRecord[], taken: number, before: Drained): BatchContents {
  const out: { entry: Entry; count: number }[] = [];
  const known = { __proto__: null } as unknown as Record<string, { entry: Entry; count: number } | undefined>;
  let last: { entry: Entry; count: number } | undefined;
  for (let i = 0; i < taken; i++) {
    const entry = entryOf(records[i]);
    if (last?.entry !== entry) {
      last = known[entry.key];
      if (last?.entry !== entry) append(out, (last = known[entry.key] = { entry, count: 0 }));
    }
    last.count++;
  }
  return { records: out, before };
}

function hexOf32(bytes: Uint8Array): string {
  let out = '';
  for (let i = 0; i < 32; i++) out += HEX[bytes[i] >> 4] + HEX[bytes[i] & 15];
  return out;
}

function entryKey(entry: Entry, revision: number): string {
  return toJson([hexOf32(entry.id), entry.observationId, entry.overlayId, revision, entry.functionName, entry.filePath, entry.line]);
}

function overlayEntry(entry: Entry, revision: number | undefined): Entry {
  return entry.overlayId === undefined || revision === undefined || revision === entry.revision
    ? entry : { ...entry, key: entryKey(entry, revision), revision };
}

function counter(value: unknown): value is number {
  return typeof value === 'number' && saved.numberIsSafeInteger(value) && value >= 0;
}

function packageHeader(descriptorBytes: Uint8Array, payload: Uint8Array): { size: number; descriptor: Record<string, unknown> } | string {
  let descriptor: unknown;
  try {
    descriptor = saved.parseJson(utf8(descriptorBytes));
  } catch {
    return 'invalid_descriptor';
  }
  if (!isRecord(descriptor) || !isRecord(descriptor.scope) || typeof descriptor.scope.incarnation !== 'string') return 'invalid_descriptor';
  if (descriptor.format !== 'struct-config/1') return 'unsupported_format';
  if (descriptor.kind !== 'full') return 'unsupported_capability';
  if (byteLength(payload) !== descriptor.compressedBytes) return 'size_mismatch';
  if (sha256Hex(payload) !== descriptor.payloadSha256) return 'hash_mismatch';
  const size = descriptor.decodedBytes;
  if (!counter(size)) return 'size_mismatch';
  return size <= MAX_DECODED_BYTES ? { size, descriptor } : 'payload_too_large';
}

const EXACT_NUMBER_FIELD = /[:[,]\s*-?[1-9][0-9]{15,18}\s*(?=[,}\]])|"value"\s*:\s*-?[0-9]+[.eE]/;
const INTEGER_TOKEN = /^-?[0-9]+$/;

class FloatLiteral {
  constructor(readonly value: number) {}
}

function silNumber(this: unknown, key: string, value: unknown, context?: { source?: string }): unknown {
  const source = context?.source;
  if (typeof value !== 'number' || typeof source !== 'string') return value;
  const metric = key === 'value' && isRecord(this) && typeof this.type === 'string' && KINDS[this.type] !== undefined;
  if (saved.numberIsSafeInteger(value)) {
    return metric && !matches(INTEGER_TOKEN, source) ? new FloatLiteral(value) : value;
  }
  return (key === 'literal' || metric || saved.isArray(this)) && matches(INTEGER_TOKEN, source) ? saved.BigInt(source) : value;
}

function* readRecords(decoded: Buffer, previous?: PackageRecords['byId']): Generator<void, PackageRecords | string, void> {
  const seen = { __proto__: null } as unknown as Record<string, Observation | undefined>;
  const config: PackageRecords = { definitions: { __proto__: null } as unknown as PackageRecords['definitions'], observations: [], byId: seen, overlays: undefined, ready: undefined };
  const length = byteLength(decoded);
  let cursor = decoded[0] === 0xef && decoded[1] === 0xbb && decoded[2] === 0xbf ? 3 : 0;
  for (let n = 0; cursor < length; n++) {
    if ((n & 15) === 15) yield;
    const next = saved.apply(saved.bufferIndexOf, decoded, [10, cursor]) as number;
    const start = cursor, end = next < 0 ? length : next;
    cursor = end + 1;
    if (start === end) continue;
    let record: unknown;
    try {
      const line = saved.apply(saved.bufferToString, decoded, ['utf8', start, end]) as string;
      record = matches(EXACT_NUMBER_FIELD, line) ? saved.parseJson(line, silNumber) : saved.parseJson(line);
    } catch {
      return 'invalid_record';
    }
    if (!isRecord(record)) return 'invalid_record';
    if (record.kind === 'definition') {
      const artifact = record.artifact;
      if (!isRecord(artifact) || typeof artifact.definition_id !== 'string') return 'invalid_record';
      config.definitions[artifact.definition_id] = loadDefinition(artifact.definition_id, artifact, record.encodings);
    } else if (record.kind === 'observation') {
      const observation = loadObservation(record);
      if (observation === null || seen[observation.id]) return 'invalid_record';
      seen[observation.id] = observation;
      const prior = previous?.[observation.id], temp = observation.temporary;
      if (prior !== undefined && prior.incarnation === observation.incarnation) {
        if (observation.stopSerial < prior.stopSerial || observation.revision < prior.revision) return 'stale_response';
        const known = prior.temporary;
        if (temp !== undefined && known !== undefined) {
          for (let i = 0; i < temp.members.length; i++) {
            for (let j = 0; j < known.members.length; j++) {
              if (temp.members[i].token !== known.members[j].token) continue;
              if (known.owner !== temp.owner || known.offers[j] !== temp.offers[i]) return 'immutable_id_mutated';
              if (temp.members[i].retirement < known.members[j].retirement) return 'stale_response';
            }
          }
        }
      }
      append(config.observations, observation);
    } else if (record.kind === 'overlay') {
      const { overlayId, revision, expiryGeneration, expiresAt } = record;
      if (typeof overlayId !== 'string' || !overlayId || !counter(revision) || !counter(expiryGeneration)) return 'invalid_record';
      if (revision > 0 && expiryGeneration > 0 && (!hasOwn(record, 'endedAt') || record.endedAt === null)) {
        append(config.overlays ??= [], { id: overlayId, revision, generation: expiryGeneration, expiresAt });
      }
    }
  }
  return config;
}

/** An insertion sort through comparisons only: no `Array.prototype.sort` runs. */
function sortStrings(names: string[]): void {
  for (let i = 1; i < names.length; i++) {
    const name = names[i];
    let j = i - 1;
    while (j >= 0 && names[j] > name) {
      put(names, j + 1, names[j]);
      j--;
    }
    put(names, j + 1, name);
  }
}

function loadDefinition(id: string, artifact: Record<string, unknown>, encodings: unknown): Definition {
  return { id, artifact, encodings: saved.isArray(encodings) ? encodings : [] };
}

function loadObservation(record: Record<string, unknown>): Observation | null {
  const id = record.observationId;
  if (typeof id !== 'string' || typeof record.enabled !== 'boolean' || !saved.isArray(record.memberships)) return null;
  const offers: string[] = [];
  let owner: string | undefined;
  let joined = counter(record.baselineRevision) && typeof record.incarnation === 'string' && record.incarnation.length > 0 && counter(record.stopSerial);
  let extra: string[] | undefined, members: { token: string; retirement: number }[] | undefined;
  for (let i = 0; i < record.memberships.length; i++) {
    const membership = record.memberships[i] as Record<string, unknown>;
    if (isRecord(membership) && isRecord(membership.owner) && membership.owner.kind === 'baseline' && typeof membership.definitionId === 'string') {
      append(offers, membership.definitionId);
      continue;
    }
    if (joined && isRecord(membership) && isRecord(membership.owner) && membership.owner.kind === 'overlay' &&
        typeof membership.owner.overlayId === 'string' && membership.owner.overlayId !== '' && (owner === undefined || owner === membership.owner.overlayId) &&
        typeof membership.definitionId === 'string' && typeof membership.token === 'string' && membership.token !== '' && counter(membership.retirementGeneration)) {
      owner = membership.owner.overlayId;
      append(extra ??= [], membership.definitionId);
      const list = members ??= [];
      for (let m = 0; m < list.length; m++) if (list[m].token === membership.token) return null;
      append(list, { token: membership.token, retirement: membership.retirementGeneration });
    } else joined = false;
  }
  return {
    id,
    enabled: record.enabled,
    revision: typeof record.baselineRevision === 'number' ? record.baselineRevision : 0,
    offers,
    temporary: joined && owner !== undefined && extra !== undefined && members !== undefined ? { owner, offers: extra, members } : undefined,
    incarnation: typeof record.incarnation === 'string' ? record.incarnation : '',
    stopSerial: typeof record.stopSerial === 'number' ? record.stopSerial : 0,
  };
}
