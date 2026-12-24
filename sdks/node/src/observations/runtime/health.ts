/**
 * Observation health conditions for Node.
 *
 * Node's capture core has no health output of its own, so every condition takes the
 * OpenTelemetry-logs path: one log record of the codec's built-in condition definition
 * (`struct.observations.health`) per due condition, through Struct's private logger provider,
 * with one stream ID per process. The fields and severities are the Python SDK's
 * (`struct_sdk/_observations/health.py`): a condition repeats every 60 s while it lasts, a cleared
 * one is sent once more as `recovered`, and `stopped`/`expired` are sent once. Every change of
 * state waits in order for the next collection: a condition that clears before it was
 * sent is sent and then recovered, not replaced. A condition reported for a time (lost records)
 * recovers by itself once that time passes without another report.
 */
import { getObservationsState, peekGlobalState } from '../../global-state.js';
import { append, defineValue, hex, mapEntryList, put, saved, startsWith, type SavedSet } from './primordials.js';

export const CONDITION_EVENT = 'struct.observations.health';
const PREFIX = 'struct.observations.';
const REPEAT_MS = 60_000;
export const MAX_CONDITIONS = 128;
/** Changes of state waiting for the next collection; past it, a condition sends its latest state. */
export const MAX_TRANSITIONS = 256;
/** In UTF-16 code units (JavaScript string length). */
export const MAX_TEXT = 4096;

const REASONS = new Set([
  'target_pending',
  'incompatible',
  'runtime_conflict',
  'capacity_rejected',
  'installation_failed',
  'configuration_forbidden',
  'configuration_unavailable',
  'stopped',
  'expired',
]);

/** Binding codes and the coarse reason each reports under, as Python's `_BIND_REASONS`. */
export const BIND_REASONS: Record<string, string> = {
  pending_import: 'target_pending',
  parameter_not_found: 'incompatible',
  source_required: 'incompatible',
  source_code_mismatch: 'incompatible',
  operation_ambiguous: 'incompatible',
  unsupported_capability: 'incompatible',
  span_conflict: 'runtime_conflict',
  install_failed: 'installation_failed',
  // Selected, but the core couldn't bind it: the artifact's records carry no encodings (the
  // server's snapshot encodings are off), or its encodings or event layout were refused.
  encoding_missing: 'incompatible',
  encoding_refused: 'incompatible',
  layout_refused: 'incompatible',
};

/** Selection codes that are no condition at all. */
const NO_CONDITION = new Set(['superseded_before_install', 'no_offered_version', 'superseded']);
const ONCE = new Set(['stopped', 'expired']);

/** Membership through the saved `Set.prototype.has`. */
function inSet(set: Set<string>, value: string): boolean {
  return saved.apply(saved.setHas, set, [value]) as boolean;
}

/** Where records go: Struct's private logger. */
export interface HealthLogger {
  emit(record: {
    eventName?: string;
    severityNumber?: number;
    severityText?: string;
    timestamp?: number;
    attributes?: Record<string, string | number>;
  }): void;
}

interface Condition {
  observationId: string;
  reason: string;
  code: string;
  cleared: boolean;
  /** When its state is next sent again, once no transition of it waits. */
  due: number;
  /** Its transitions waiting to be sent. */
  queued: number;
  /** A transition of it was dropped at the cap: its latest state is sent after those waiting. */
  dropped: boolean;
  /** When it recovers unless reported again; undefined for one that lasts until `recover`. */
  until: number | undefined;
}

/** One change of state, as it is sent: `reason` is `recovered` for a clearing. */
interface Transition {
  key: string;
  condition: Condition;
  observationId: string;
  reason: string;
  code: string;
}

/** This process's health stream ID, the same for every runtime start in the process. */
export function processStreamId(): string {
  const obs = getObservationsState();
  const current = obs.stream;
  if (typeof current === 'string') return current;
  const fresh = randomHex();
  defineValue(obs, 'stream', fresh);
  return fresh;
}

/** 16 random bytes as hex, from the saved `randomBytes`. */
function randomHex(): string {
  return hex(saved.apply(saved.randomBytes, undefined, [16]) as Uint8Array);
}

export class Health {
  private readonly conditions: Map<string, Condition> = new saved.Map<string, Condition>();
  private transitions: Transition[] = [];
  private sequence = 0;
  private overflow = 0;
  /** A collection is sending; one asked for meanwhile runs once it ends. */
  private collecting = false;
  private collectAgain = false;
  readonly streamId = processStreamId();

  constructor(
    private logger: () => HealthLogger | undefined,
    private readonly now: () => number = () => saved.dateNow()
  ) {}

  /**
   * The process's one condition table, shared by every runtime start and both SDK copies: the
   * stream ID is per process, so its sequence and its conditions are too, and a condition a
   * stopped runtime reported can still recover. The latest start's logger is used.
   */
  static shared(logger: () => HealthLogger | undefined): Health {
    const obs = getObservationsState();
    const current = obs.health as Health | undefined;
    if (current !== undefined && typeof current.report === 'function') {
      current.logger = logger;
      return current;
    }
    const fresh = new Health(logger);
    defineValue(obs, 'health', fresh);
    return fresh;
  }

  /** For tests: forget the process's condition table. */
  static resetSharedForTests(): void {
    const obs = peekGlobalState()?.observations;
    if (obs !== undefined && typeof obs === 'object') delete obs.health;
  }

  private condition(key: string): Condition | undefined {
    return saved.apply(saved.mapGet, this.conditions, [key]) as Condition | undefined;
  }

  /**
   * The logger goes back to none when the runtime that set it stops, after its final flush: the
   * process-wide table keeps its conditions and sequence, but no longer keeps that SDK and its
   * providers reachable. A newer start's logger is never detached.
   */
  release(logger: () => HealthLogger | undefined): void {
    if (this.logger === logger) this.logger = () => undefined;
  }

  /** Queues a condition's change of state for the next `collect`, or counts it past the cap. */
  private enqueue(key: string, condition: Condition, reason: string): void {
    if (this.transitions.length >= MAX_TRANSITIONS) {
      this.overflow++;
      condition.dropped = true;
      condition.due = this.now();
      return;
    }
    condition.dropped = false;
    condition.queued++;
    append(this.transitions, { key, condition, observationId: condition.observationId, reason, code: condition.code });
  }

  /**
   * Keeps a condition; the next `collect` sends it. Unchanged conditions keep their schedule. With
   * `lastsMs`, it recovers by itself that long after its last report.
   */
  report(key: string, code: string, reason?: string, observationId = '', lastsMs?: number): void {
    if (inSet(NO_CONDITION, code)) return;
    const coarse = BIND_REASONS[code] ?? reason ?? code;
    if (!inSet(REASONS, coarse)) return;
    if (key.length > MAX_TEXT || code.length > MAX_TEXT || observationId.length > MAX_TEXT) {
      this.overflow++;
      return;
    }
    const previous = this.condition(key);
    const until = lastsMs === undefined ? undefined : this.now() + lastsMs;
    if (previous !== undefined) previous.until = until;
    if (
      previous !== undefined &&
      !previous.cleared &&
      previous.code === code &&
      previous.reason === coarse &&
      previous.observationId === observationId
    ) {
      return;
    }
    if (previous === undefined && (saved.apply(saved.mapSize, this.conditions, []) as number) >= MAX_CONDITIONS) {
      this.overflow++;
      return;
    }
    const condition: Condition = previous ?? { observationId, reason: coarse, code, cleared: false, due: 0, queued: 0, dropped: false, until };
    condition.observationId = observationId;
    condition.reason = coarse;
    condition.code = code;
    condition.cleared = false;
    if (previous === undefined) saved.apply(saved.mapSet, this.conditions, [key, condition]);
    this.enqueue(key, condition, coarse);
  }

  /** Clears a condition: it is sent once more as `recovered`. Nothing for an unknown key. */
  recover(key: string): void {
    const previous = this.condition(key);
    if (previous === undefined || previous.cleared) return;
    previous.cleared = true;
    this.enqueue(key, previous, 'recovered');
  }

  /** Every condition key held, cleared ones included. */
  keys(): string[] {
    const entries = mapEntryList(this.conditions);
    const keys: string[] = [];
    for (let i = 0; i < entries.length; i++) put(keys, i, entries[i][0]);
    return keys;
  }

  has(key: string): boolean {
    const found = this.condition(key);
    return found !== undefined && !found.cleared;
  }

  static stopMetricRegistrationsExcept(health: Health, pending: SavedSet<string> | undefined): void {
    const entries = mapEntryList(health.conditions);
    for (let i = 0; i < entries.length; i++) {
      const key = entries[i][0];
      const condition = entries[i][1];
      if (startsWith(key, 'metric-registration:') && !condition.cleared && condition.reason === 'installation_failed' &&
          pending?.has(key) !== true) {
        health.report(key, condition.code, 'stopped', condition.observationId);
      }
    }
  }

  /**
   * Sends every waiting change of state in order, then each condition due to repeat, or whose latest
   * state is owed after a dropped change. A collection asked for while one sends (a logger that
   * flushes from inside `emit`) runs once, after it. Never throws.
   */
  collect(): void {
    if (this.collecting) {
      this.collectAgain = true;
      return;
    }
    this.collecting = true;
    try {
      this.collectAgain = false;
      this.collectOnce();
      if (this.collectAgain) {
        this.collectAgain = false;
        this.collectOnce();
      }
    } finally {
      this.collecting = false;
    }
  }

  private collectOnce(): void {
    let logger: HealthLogger | undefined;
    try {
      logger = this.logger();
    } catch {
      logger = undefined;
    }
    if (logger === undefined) return;
    const now = this.now();
    const held = mapEntryList(this.conditions);
    for (let i = 0; i < held.length; i++) {
      const until = held[i][1].until;
      if (until !== undefined && until <= now) this.recover(held[i][0]);
    }
    const transitions = this.transitions;
    this.transitions = [];
    for (let i = 0; i < transitions.length; i++) {
      const transition = transitions[i];
      const condition = transition.condition;
      condition.queued--;
      if (condition.queued === 0) this.settle(transition.key, condition, now);
      this.send(logger, now, transition.key, transition.observationId, transition.reason, transition.code);
    }
    // Walked through the saved Map iterator, by index: no app-replaceable built-in runs.
    const entries = mapEntryList(this.conditions);
    for (let i = 0; i < entries.length; i++) {
      const key = entries[i][0];
      const condition = entries[i][1];
      if (condition.queued > 0 || condition.due > now) continue;
      condition.dropped = false;
      const observationId = condition.observationId;
      const reason = condition.cleared ? 'recovered' : condition.reason;
      const code = condition.code;
      this.settle(key, condition, now);
      this.send(logger, now, key, observationId, reason, code);
    }
  }

  /**
   * Before a condition's latest state is sent, so a collection the logger starts from inside the send
   * doesn't send it again: a cleared or one-shot condition is dropped from the table, another repeats
   * in 60 s. One with a dropped change stays due, for the pass above.
   */
  private settle(key: string, condition: Condition, now: number): void {
    if (condition.dropped) {
      condition.due = now;
      return;
    }
    if (condition.cleared || inSet(ONCE, condition.reason)) {
      if (this.condition(key) === condition) saved.apply(saved.mapDelete, this.conditions, [key]);
    } else {
      condition.due = now + REPEAT_MS;
    }
  }

  /** Emits one record; a logger fault loses this record only. */
  private send(logger: HealthLogger, now: number, key: string, observationId: string, reason: string, code: string): void {
    this.sequence++;
    const warn = !(reason === 'recovered' || inSet(ONCE, reason));
    try {
      logger.emit({
        eventName: CONDITION_EVENT,
        severityNumber: warn ? 13 : 9,
        severityText: warn ? 'WARN' : 'INFO',
        timestamp: now,
        attributes: {
          [`${PREFIX}observation_id`]: observationId,
          [`${PREFIX}condition_key`]: key,
          [`${PREFIX}reason`]: reason,
          [`${PREFIX}code`]: code,
          [`${PREFIX}process_sequence`]: this.sequence,
          [`${PREFIX}overflow_count`]: this.overflow,
          [`${PREFIX}stream_id`]: this.streamId,
          'log.record.uid': randomHex(),
        },
      });
    } catch {
      // A logger fault loses this record only.
    }
  }
}
