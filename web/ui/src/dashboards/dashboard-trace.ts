import { durationSeconds, epochMicros } from '../charts/telemetry-chart-time';
import type { DashboardQueryDoc, TraceFlamegraphPanel, TraceWaterfallPanel } from './dashboard-v1';
import type { TelemetryQueryRequest } from './models';

export { flameRows, formatMicros, traceLayout } from '../traces/trace-layout';

export type TracePanel = TraceWaterfallPanel | TraceFlamegraphPanel;
export type TracePickRule = NonNullable<TracePanel['pick']>;

export type TracePick =
  | { traceId: string; candidates: number }
  | { empty: true }
  | { undecided: true; field: string };

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);
const traceIdPattern = /^[A-Za-z0-9_-]{1,128}$/;
const storedFields = { duration: 'Duration', timestamp: 'Timestamp' };

export function outputSubquery(query: DashboardQueryDoc) {
  let outputs = typeof query.output === 'string' ? [query.output] : query.output;
  if (!outputs?.length) {
    outputs = query.formulas?.length
      ? [query.formulas[query.formulas.length - 1].name]
      : query.queries?.slice(0, 1).map(({ name }) => name);
  }
  if (outputs?.length !== 1) {
    return undefined;
  }
  return query.queries?.find(({ name }) => name === outputs[0]);
}

export function pickTrace(
  query: DashboardQueryDoc,
  pick: TracePickRule,
  result: unknown
): TracePick | undefined {
  if (!isRecord(result) || !Array.isArray(result.rows)) {
    return undefined;
  }
  const sub = outputSubquery(query);
  const every = sub?.select?.length === 1 && sub.select[0] === '*';
  const idField = every ? 'TraceId' : 'trace_id';
  const rankBy = pick === 'slowest' ? 'duration' : 'timestamp';
  const rankField = every ? storedFields[rankBy] : rankBy;
  const candidates = (result.rows as unknown[]).flatMap((row) => {
    const fields = isRecord(row) && isRecord(row.fields) ? row.fields : undefined;
    const traceId = fields?.[idField];
    if (typeof traceId !== 'string' || !traceIdPattern.test(traceId)) {
      return [];
    }
    const value = fields?.[rankField];
    let rank: number | bigint | undefined;
    if (pick === 'slowest' && typeof value === 'number' && Number.isFinite(value)) {
      rank = value;
    } else if (pick === 'latest' && typeof value === 'string') {
      rank = epochMicros(value);
    }
    return [{ traceId, rank }];
  });
  if (!candidates.length) {
    return { empty: true };
  }
  const found = (traceId: string) => ({ traceId, candidates: candidates.length });
  if (pick === 'first') {
    return found(candidates[0].traceId);
  }
  const ranked = candidates.flatMap(({ traceId, rank }) =>
    rank === undefined ? [] : [{ traceId, rank }]
  );
  const lead = sub && (sub.order?.[0] ?? { by: 'timestamp', direction: 'desc' });
  const ordered = lead?.by === rankBy && (rankBy !== 'duration' || sub?.signal === 'traces');
  const ascending = ordered && lead.direction === 'asc';
  if (ranked.length === candidates.length) {
    const top = ranked.reduce((max, { rank }) => (rank > max ? rank : max), ranked[0].rank);
    const tied = ranked.filter(({ rank }) => rank === top);
    return found(tied[ascending ? tied.length - 1 : 0].traceId);
  }
  if (ordered) {
    return found(candidates[lead.direction === 'asc' ? candidates.length - 1 : 0].traceId);
  }
  if (new Set(candidates.map(({ traceId }) => traceId)).size === 1) {
    return found(candidates[0].traceId);
  }
  return { undecided: true, field: rankBy };
}

const isoMicros = (micros: bigint) => {
  const fraction = ((micros % 1_000_000n) + 1_000_000n) % 1_000_000n;
  const stamp = new Date(Number((micros - fraction) / 1000n)).toISOString();
  return `${stamp.slice(0, 19)}.${fraction.toString().padStart(6, '0')}Z`;
};
const ceilMicros = (value: string) => {
  const micros = epochMicros(value);
  return micros === undefined || !/\.\d{6}\d*[1-9]/.test(value) ? micros : micros + 1n;
};

export function traceRequest(
  base: TelemetryQueryRequest,
  traceId: string,
  shift: string | undefined,
  evalTime: string | undefined
): TelemetryQueryRequest | undefined {
  const range = base.document.range as { last?: string; start?: string; end?: string } | undefined;
  const shiftSeconds = shift ? durationSeconds(shift) : 0;
  if (!range || !Number.isFinite(shiftSeconds)) {
    return undefined;
  }
  const back = BigInt(shiftSeconds) * 1_000_000n;
  const read = (window: { start?: string; end?: string; last?: string }) => ({
    document: { kind: 'query', result: 'trace', traceId, range: window },
  });
  if (range.last === undefined) {
    const start = epochMicros(range.start ?? '');
    const end = ceilMicros(range.end ?? '');
    if (start === undefined || end === undefined) {
      return undefined;
    }
    return read(back ? { start: isoMicros(start - back), end: isoMicros(end - back) } : range);
  }
  const at = epochMicros(evalTime ?? '');
  const last = durationSeconds(range.last);
  if (at === undefined || !Number.isFinite(last)) {
    return undefined;
  }
  const end = at - back;
  return read({ start: isoMicros(end - BigInt(last) * 1_000_000n), end: isoMicros(end + 1n) });
}
