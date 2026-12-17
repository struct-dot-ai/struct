import { MINUTE } from '../../redesign/timeWords';

/** The strip shows the last 24 hours as 48 half-hours, the current one last. */
export const RUN_SLOTS = 48;
export const SLOT = 30 * MINUTE;

/** Each run's result: 1 a pass, 0 a fail, on its check's id. */
const RUNS_METRIC = 'synthetic.monitor.success';
const RUNS_GROUP = 'resource.struct.synthetic.monitor_id';

/** One half-hour: a run in it failed, every run in it passed, or no run was made. */
export type RunSlot = 'failed' | 'passed' | 'none';

export type CheckRuns = {
  /** The first half-hour's start, epoch milliseconds. */
  start: number;
  /** Each check's 48 half-hours, oldest first, by check id. A check with no run has none. */
  byCheck: ReadonlyMap<string, readonly RunSlot[]>;
};

/** The first half-hour's start: 47 half-hours before the one `now` is in. */
export function runsStart(now: number): number {
  return Math.floor(now / SLOT) * SLOT - (RUN_SLOTS - 1) * SLOT;
}

/**
 * One query for every check: the least `synthetic.monitor.success` (1 a pass, 0 a fail) in
 * each half-hour, by the check's id. A half-hour with a failed run reads 0.
 */
export function runsDocument(start: number, now: number) {
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'time_series',
    step: '30m',
    range: { start: new Date(start).toISOString(), end: new Date(now).toISOString() },
    queries: [
      {
        name: 'runs',
        signal: 'metrics',
        metric: { metric: RUNS_METRIC, time: 'min', space: 'min' },
        groupBy: [RUNS_GROUP],
      },
    ],
  };
}

/** A point's check id: the server names its group "resource.struct.synthetic.monitor_id=<id>". */
function groupId(group: unknown): string | null {
  let text: string | null = null;
  if (typeof group === 'string') {
    text = group;
  } else if (Array.isArray(group) && typeof group[0] === 'string') {
    text = group[0];
  }
  if (!text) {
    return null;
  }
  const prefix = `${RUNS_GROUP}=`;
  return (text.startsWith(prefix) ? text.slice(prefix.length) : text) || null;
}

/**
 * The time series' points as each check's half-hours. A point outside the 48 is dropped; a
 * half-hour with no point is `none`; a value of 0 is a failed run, any other number a pass.
 */
export function readRunSlots(result: unknown, start: number): Map<string, RunSlot[]> {
  const byCheck = new Map<string, RunSlot[]>();
  const points =
    result && typeof result === 'object' && Array.isArray((result as { points?: unknown }).points)
      ? (result as { points: unknown[] }).points
      : [];
  for (const point of points) {
    if (!point || typeof point !== 'object') {
      continue;
    }
    const { bucket, group, value } = point as {
      bucket?: unknown;
      group?: unknown;
      value?: unknown;
    };
    const id = groupId(group);
    const bucketAt = typeof bucket === 'string' ? Date.parse(bucket) : Number.NaN;
    if (!id || !Number.isFinite(bucketAt) || typeof value !== 'number') {
      continue;
    }
    const slot = Math.floor((bucketAt - start) / SLOT);
    if (slot < 0 || slot >= RUN_SLOTS) {
      continue;
    }
    const slots = byCheck.get(id) ?? Array<RunSlot>(RUN_SLOTS).fill('none');
    if (slots[slot] !== 'failed') {
      slots[slot] = value === 0 ? 'failed' : 'passed';
    }
    byCheck.set(id, slots);
  }
  return byCheck;
}

/**
 * Whether the query was refused only because the workspace has no run stored yet: the server
 * checks a document's names against the last 7 days of metrics (remembering each answer for 5
 * minutes), so until a scheduled run is written it knows neither the runs' metric nor their
 * check id. That is no run, not a failure; any other refusal is one.
 */
export function noRunsYet(errors: readonly string[] | undefined): boolean {
  return (
    (errors ?? []).length > 0 &&
    (errors ?? []).every(
      (error) =>
        error.includes(`unknown metric '${RUNS_METRIC}'`) ||
        error.includes(`unknown field '${RUNS_GROUP}'`)
    )
  );
}

/** "Last 24 hours: 2 half-hours with a failed run, 40 with only passes, 6 with no run." */
export function runsLabel(slots: readonly RunSlot[] | undefined): string {
  const count = (kind: RunSlot) => (slots ?? []).filter((slot) => slot === kind).length;
  const failed = count('failed');
  const passed = count('passed');
  const none = RUN_SLOTS - failed - passed;
  if (passed + failed === 0) {
    return 'Last 24 hours: no run';
  }
  return `Last 24 hours: ${failed} ${failed === 1 ? 'half-hour' : 'half-hours'} with a failed run, ${passed} with only passes, ${none} with no run`;
}

/** A telemetry query's answer, as far as the runs read needs it. */
export type RunsAnswer = {
  ok: boolean;
  error?: string | null;
  errors?: string[] | null;
  result?: unknown;
};

/**
 * The runs from the answer to `runsDocument(start, now)`: none when the server knows no run yet,
 * an error for any other refusal or a query that could not run.
 */
export function runsOf(answer: RunsAnswer, start: number): CheckRuns {
  if (!answer.ok && noRunsYet(answer.errors ?? undefined)) {
    return { start, byCheck: new Map() };
  }
  // ok is false for a refused document; error is set when a valid one could not run.
  if (!answer.ok || answer.error) {
    throw new Error(answer.error ?? answer.errors?.join(' ') ?? 'The runs could not be read.');
  }
  return { start, byCheck: readRunSlots(answer.result, start) };
}
