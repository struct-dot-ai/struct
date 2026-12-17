import { epochMicros } from '../charts/telemetry-chart-time';

export type LaidOutSpan = {
  id: string;
  parent: string;
  name: string;
  service: string;
  start: string;
  duration: number;
  status: string;
  offset: number;
  length: number;
  depth: number;
  orphan: boolean;
};

export type TraceLayout = { spans: LaidOutSpan[]; total: number };

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

/** A truncated trace result: `totalSpans` is how many spans the trace has, when the result says. */
export type TraceTruncation = { totalSpans?: number };

export function traceTruncation(result: unknown): TraceTruncation | undefined {
  if (!isRecord(result) || result.truncated !== true) {
    return undefined;
  }
  return typeof result.totalSpans === 'number' && Number.isSafeInteger(result.totalSpans)
    ? { totalSpans: result.totalSpans }
    : {};
}

export function traceLayout(result: unknown): TraceLayout | undefined {
  if (!isRecord(result) || !Array.isArray(result.spans)) {
    return undefined;
  }
  const parsed: Array<
    Omit<LaidOutSpan, 'offset' | 'length' | 'depth' | 'orphan'> & { at: bigint }
  > = [];
  for (const span of result.spans as unknown[]) {
    if (
      !isRecord(span) ||
      typeof span.id !== 'string' ||
      typeof span.parent !== 'string' ||
      typeof span.name !== 'string' ||
      typeof span.service !== 'string' ||
      typeof span.start !== 'string' ||
      typeof span.status !== 'string' ||
      typeof span.duration !== 'number' ||
      !Number.isFinite(span.duration) ||
      span.duration < 0
    ) {
      return undefined;
    }
    const at = epochMicros(span.start);
    if (at === undefined) {
      return undefined;
    }
    const { id, parent, name, service, start, duration, status } = span;
    parsed.push({ id, parent, name, service, start, duration, status, at });
  }
  if (!parsed.length) {
    return { spans: [], total: 0 };
  }
  const origin = parsed.reduce((min, span) => (span.at < min ? span.at : min), parsed[0].at);
  const depths = new Map<string, number>();
  const spans = parsed.map(({ at, ...span }) => {
    const parentDepth = span.parent ? depths.get(span.parent) : undefined;
    const depth = parentDepth === undefined ? 0 : parentDepth + 1;
    depths.set(span.id, depth);
    return {
      ...span,
      offset: Number(at - origin),
      length: span.duration * 1000,
      depth,
      orphan: !!span.parent && parentDepth === undefined,
    };
  });
  return {
    spans,
    total: spans.reduce((end, span) => Math.max(end, span.offset + span.length), 0),
  };
}

/**
 * The trace's critical path, from the spans already laid out: start at the root that ends last,
 * walk back from its end taking, each time, the child that ends last before the point reached (a
 * child running past it counts up to it), descend into that child the same way, then continue
 * before that child's start. Spans whose parent isn't in the trace are roots.
 */
export function criticalPath(spans: LaidOutSpan[]): Set<string> {
  const children = new Map<string, LaidOutSpan[]>();
  const roots: LaidOutSpan[] = [];
  for (const span of spans) {
    if (span.depth === 0) {
      roots.push(span);
    } else {
      const siblings = children.get(span.parent);
      if (siblings) {
        siblings.push(span);
      } else {
        children.set(span.parent, [span]);
      }
    }
  }
  const end = (span: LaidOutSpan) => span.offset + span.length;
  const root = roots.reduce<LaidOutSpan | undefined>(
    (last, span) => (last === undefined || end(span) > end(last) ? span : last),
    undefined
  );
  const path = new Set<string>();
  const pending = root ? [{ span: root, until: end(root) }] : [];
  for (let next = pending.pop(); next; next = pending.pop()) {
    const { span, until } = next;
    path.add(span.id);
    const siblings = children.get(span.id) ?? [];
    const latestFirst = siblings
      .map((_, i) => i)
      .sort((a, b) => end(siblings[b]) - end(siblings[a]));
    const reaching: number[] = [];
    const push = (index: number) => {
      let at = reaching.push(index) - 1;
      while (at > 0 && reaching[(at - 1) >> 1] > reaching[at]) {
        [reaching[at], reaching[(at - 1) >> 1]] = [reaching[(at - 1) >> 1], reaching[at]];
        at = (at - 1) >> 1;
      }
    };
    const pop = () => {
      const first = reaching[0];
      const last = reaching.pop();
      if (last !== undefined && reaching.length) {
        reaching[0] = last;
        for (let at = 0; ; ) {
          const smaller = [2 * at + 1, 2 * at + 2]
            .filter((child) => child < reaching.length)
            .reduce((low, child) => (reaching[child] < reaching[low] ? child : low), at);
          if (smaller === at) {
            break;
          }
          [reaching[at], reaching[smaller]] = [reaching[smaller], reaching[at]];
          at = smaller;
        }
      }
      return first;
    };
    let cursor = until;
    let taken = 0;
    for (;;) {
      while (taken < latestFirst.length && end(siblings[latestFirst[taken]]) >= cursor) {
        push(latestFirst[taken++]);
      }
      while (reaching.length && siblings[reaching[0]].offset >= cursor) {
        pop();
      }
      if (reaching.length === 0) {
        if (taken === latestFirst.length) {
          break;
        }
        const latest = end(siblings[latestFirst[taken]]);
        while (taken < latestFirst.length && end(siblings[latestFirst[taken]]) === latest) {
          push(latestFirst[taken++]);
        }
        continue;
      }
      const child = siblings[pop()];
      pending.push({ span: child, until: Math.min(end(child), cursor) });
      cursor = child.offset;
    }
  }
  return path;
}

export function flameRows(spans: LaidOutSpan[]) {
  const byDepth: LaidOutSpan[][] = [];
  for (const span of spans) {
    (byDepth[span.depth] ??= []).push(span);
  }
  const rows: Array<{ depth: number; spans: LaidOutSpan[] }> = [];
  byDepth.forEach((lane, depth) => {
    let size = 1;
    while (size < lane.length) {
      size *= 2;
    }
    const ends = new Array<number>(2 * size).fill(-Infinity);
    const band: LaidOutSpan[][] = [];
    for (const span of lane) {
      let node = 1;
      while (node < size) {
        node = ends[2 * node] <= span.offset ? 2 * node : 2 * node + 1;
      }
      (band[node - size] ??= []).push(span);
      ends[node] = Math.max(ends[node], span.offset + span.length);
      for (node >>= 1; node; node >>= 1) {
        ends[node] = Math.min(ends[2 * node], ends[2 * node + 1]);
      }
    }
    for (const row of band) {
      rows.push({ depth, spans: row });
    }
  });
  return rows;
}
const trim = (value: number) => Number(value.toFixed(3)).toString();

export function formatMicros(micros: number) {
  if (micros < 1000) {
    return `${trim(micros)} µs`;
  }
  if (micros < 1_000_000) {
    return `${trim(micros / 1000)} ms`;
  }
  return `${trim(micros / 1_000_000)} s`;
}
