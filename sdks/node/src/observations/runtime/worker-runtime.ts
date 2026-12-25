/**
 * Capture in a worker thread: the main thread's runtime without what contacts Struct. The link
 * (`worker-link.ts`) starts it with the first call of a function that has an Observation, and hands
 * it every guarded call from then on. It has no timer: what the main thread published meanwhile
 * takes effect in the next such call. What it captures and refuses goes into the worker's block.
 */
import { SDK_VERSION } from '../../version.js';
import { loadTraceContext } from '../load-local.js';
import type { OwnOptions } from '../worker-threads.js';
import { Core, TOKEN_SPAN, type TraceContextReader } from './core/core.js';
import type { Redaction } from './core/redaction.js';
import type { ClockSample } from './core/temporary.js';
import { append, saved, setItems, toJson, utf8, viewLength } from './primordials.js';
import { incarnationOf, type ModuleRecord, newEpoch, ObservationsRuntime, type Package } from './runtime.js';
import type { WorkerLink } from './worker-link.js';
import { type Block, CALLS, MAX_FAULTS, PAIRS, type Publication, SPAN_BYTES, START_BYTES } from './worker-memory.js';
import { RecordWriter } from './worker-records.js';

/** Tries at copying a publication the main thread keeps replacing. */
const COPY_ATTEMPTS = 10;
const NO_CORE = { noCore: true };
const NOT_TAKEN = { notTaken: true };
/** Where every copy of `@opentelemetry/api` in the thread keeps what the app registered with it. */
const OTEL_API = Symbol.for('opentelemetry.js.api.1');

export class WorkerRuntime extends ObservationsRuntime {
  private readonly records: RecordWriter;
  /** The publication this captures by, what `struct.init()` in this worker had asked for then, and whether later ones couldn't be taken. */
  private version = 0;
  private own: OwnOptions | undefined;
  private failed = false;
  /** What the core masks, as JSON. */
  private masks = '';
  /** The active span's context. There is none until the app registers with OpenTelemetry, so its API loads only then. */
  private readonly readActive: TraceContextReader = () => {
    if (!(OTEL_API in globalThis)) return null;
    this.readTrace = loadTraceContext().activeTraceContext;
    return this.readTrace();
  };
  private readTrace: TraceContextReader = this.readActive;
  /** Async endings the reaction cap refused, as far as counted. */
  private capped = 0;

  constructor(private readonly link: WorkerLink, private readonly block: Block) {
    super({
      traceContext: () => this.readTrace(),
      sdkVersion: SDK_VERSION,
      // Nothing is polled, sent or reported from here.
      apiUrl: '', apiKey: '', endpoint: '', service: '', environment: '', resource: [], logger: () => undefined,
    });
    const { memory } = link;
    this.records = new RecordWriter(block, () => memory.callMain());
    const core = new Core(() => this.readTrace(), newEpoch() * TOKEN_SPAN);
    core.passOn = this.records;
    core.room = { hold: (kind, total, limit) => memory.hold(block, kind, total, limit) };
    if (core.configure({ resource: [] }) !== null) throw NO_CORE;
    this.core = core;
    this.activate();
    link.each((record) => this.add(record));
  }

  /** Takes a module. Its record keeps the link's `enter` and `exit`, which call `enterCall` and `exitCall`. */
  add(record: ModuleRecord): void {
    const { enter, exit } = record;
    this.attach(record);
    record.enter = enter;
    record.exit = exit;
  }

  enterCall(record: ModuleRecord, slots: Int32Array, index: number, self: unknown, args: unknown[]): number {
    // From inside a capture (a trace context reader, say).
    if (this.inCore) return 0;
    this.look();
    let token = 0;
    // Undefined until the main thread's first poll, and once configuration went stale.
    if (this.freshness.wallAt !== undefined) {
      token = saved.apply(ObservationsRuntime.enterGuard, record, [index, self, args]);
      this.giveBack();
    }
    if (token === 0 && !this.expired && !this.planned(record, index)) this.link.memory.rest(slots, index, this.version);
    return token;
  }

  exitCall(record: ModuleRecord, token: number, kind: number, value: unknown): void {
    if (!this.inCore) this.look();
    saved.apply(ObservationsRuntime.exitGuard, record, [token, kind, value]);
    this.giveBack();
  }

  override settle(epoch: number, coreToken: number, kind: 0 | 1, value: unknown): void {
    if (!this.inCore) this.look();
    super.settle(epoch, coreToken, kind, value);
    this.giveBack();
  }

  /** Catches up with the main thread. */
  private look(): void {
    try {
      const { memory, threads } = this.link;
      const polled = memory.renew(this.freshness);
      if ((memory.version() !== this.version || threads.own !== this.own) && (polled || !this.failed)) this.update();
      if (polled) this.renewed();
    } catch {
      // What is bound may be what was just turned off. So this captures nothing, as with stale
      // configuration, until the next poll. Then it tries again.
      this.failed = true;
      this.freshness.expire();
      this.fault();
    }
  }

  /** Captures by the last publication, and by what `struct.init()` in this worker asked for. */
  private update(): void {
    const { memory, threads } = this.link;
    const own = threads.own;
    let version = 0, next: Publication | undefined;
    for (let i = 0; i < COPY_ATTEMPTS && next === undefined; i++) {
      version = memory.version();
      next = memory.published(version);
    }
    if (next === undefined) throw NOT_TAKEN;
    this.readTrace = own?.traceContext === undefined ? this.readActive : loadTraceContext().hostTraceContext(own.traceContext);
    if (viewLength(next.payload) === 0 || own?.off === true) {
      this.capturing = false;
      this.configApplied = false;
      this.lastPackage = undefined;
      this.unbindAll();
    } else {
      const extras = saved.parseJson(utf8(next.extras)) as { started: ClockSample | null; redaction?: Redaction };
      const redaction = joined(extras.redaction, own?.redaction);
      const masks = redaction === undefined ? '' : toJson(redaction);
      if (masks !== this.masks) {
        // Bindings keep what they were compiled with, so all of them go first.
        if (!this.unbindAll()) throw NOT_TAKEN;
        this.core?.setRedaction(redaction);
        this.masks = masks;
      }
      this.install({ descriptor: next.descriptor, payload: next.payload, requestStarted: extras.started });
    }
    this.version = version;
    this.own = own;
    this.failed = false;
  }

  private install(pkg: Package): void {
    const core = this.core;
    if (core === undefined) return;
    this.lastPackage = pkg;
    this.inCore = true;
    let refusal: string | null;
    try {
      refusal = core.init(pkg.descriptor, pkg.payload, pkg.requestStarted);
      if (refusal !== null) {
        // The main thread's core took it: what this one holds came from an earlier runtime there.
        core.forget();
        refusal = core.init(pkg.descriptor, pkg.payload, pkg.requestStarted);
      }
    } finally {
      this.leaveCore();
    }
    if (refusal !== null) {
      this.unbindAll();
      this.fault();
      return;
    }
    this.configApplied = true;
    this.incarnation = incarnationOf(pkg.descriptor);
    this.keepEmptyPackage();
    for (let i = 0; i < this.modules.length; i++) this.refresh(this.modules[i]);
    this.expired = false;
    this.setCapturing(true);
  }

  /** The main thread polled since the last call. What its timer does there is due here too. */
  private renewed(): void {
    const core = this.core;
    if (core === undefined) return;
    if (this.expired && this.lastPackage !== undefined) this.install(this.lastPackage);
    this.inCore = true;
    try {
      if (core.cutTemporary()) {
        const bound = setItems(this.bound);
        for (let i = 0; i < bound.length; i++) this.refresh(bound[i]);
      }
      core.tick(false);
    } finally {
      this.leaveCore();
    }
    const capped = this.reactionsCapped();
    if (capped > this.capped) this.records.refuse('reaction_cap', capped - this.capped);
    this.capped = capped;
  }

  /** Leaves other workers the room that this one's open calls no longer take, and counts the calls that found none. */
  private giveBack(): void {
    const { core } = this;
    this.keep(CALLS, this.invocations.size + (core?.openCalls ?? 0));
    this.keep(PAIRS, core?.openPairs ?? 0);
    this.keep(START_BYTES, core?.startBytes ?? 0);
    this.keep(SPAN_BYTES, core?.spanBytes ?? 0);
    if (this.openCallsRefused === 0) return;
    this.records.refuse('open_call_limit', this.openCallsRefused);
    this.openCallsRefused = 0;
  }

  private keep(kind: number, total: number): void {
    if (this.block.held(kind) !== total) this.block.setHeld(kind, total);
  }

  /** The limit on errors in the SDK is one for all workers. */
  protected override fault(): void {
    const { link } = this;
    if (link.memory.faults(1) < MAX_FAULTS) return;
    link.runtime = undefined;
    this.fail('repeated_faults');
    link.memory.callMain();
  }

  /** The main thread sets every slot when something changed, and `enterCall` clears those with nothing to do. */
  protected override writeSlots(): void {}
  protected override zeroAllSlots(): void {}
}

export function startWorkerRuntime(link: WorkerLink, block: Block): WorkerRuntime {
  return new WorkerRuntime(link, block);
}

/** The fields either list masks. Null, with which nothing is captured, when either can't be used. */
function joined(a: Redaction | undefined, b: Redaction | undefined): Redaction | undefined {
  if (a === undefined || b === undefined) return a === undefined ? b : a;
  if (a === null || b === null) return null;
  const all: string[] = [];
  for (let i = 0; i < a.length; i++) append(all, a[i]);
  for (let i = 0; i < b.length; i++) append(all, b[i]);
  return all;
}
