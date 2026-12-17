import type { DashboardQueryDoc, EventLayer } from '../dashboards/dashboard-v1';
import { roleColors } from './telemetry-chart-colors';
import { epochMicros } from './telemetry-chart-time';

export type EventProjection = {
  label: string;
  end?: string;
  duration: boolean;
};

export function eventProjection(query: DashboardQueryDoc): EventProjection | undefined {
  const output = typeof query.output === 'string' ? [query.output] : query.output;
  const name = output?.length
    ? output[0]
    : (query.formulas?.[query.formulas.length - 1]?.name ?? query.queries?.[0]?.name);
  const sub = query.queries?.find((entry) => entry.name === name);
  const fields = sub?.select;
  if (
    query.result !== 'raw' ||
    (output?.length ?? 0) > 1 ||
    (sub?.signal !== 'logs' && sub?.signal !== 'traces') ||
    !fields ||
    (fields.length !== 2 && fields.length !== 3) ||
    fields[0] !== 'timestamp' ||
    new Set(fields).size !== fields.length ||
    fields.some((field) => !field || field === '*' || field === 'attributes')
  ) {
    return undefined;
  }
  return {
    label: fields[1],
    end: fields[2],
    duration: sub.signal === 'traces' && fields[2] === 'duration',
  };
}

function markerTime(value: unknown) {
  if (typeof value !== 'string' || !/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d/i.test(value)) {
    return undefined;
  }
  return epochMicros(value.toUpperCase().replace(/(\.\d{6})\d+(?=Z|[+-])/, '$1'));
}

export function eventMarks(
  layer: EventLayer,
  projection: EventProjection,
  rows: unknown,
  x: object,
  start: number,
  stop: number
) {
  if (!Array.isArray(rows)) {
    return null;
  }
  const points = [];
  const ranges = [];
  const bounded = Number.isFinite(start) && stop > start;
  for (const row of rows as Array<{ fields?: Record<string, unknown> } | null>) {
    const fields = row?.fields;
    if (!fields || typeof fields !== 'object' || Array.isArray(fields)) {
      return null;
    }
    const timestamp = fields.timestamp;
    const at = markerTime(timestamp);
    const label = fields[projection.label];
    if (at === undefined || typeof label !== 'string' || !label.trim()) {
      return null;
    }
    const time = Number(at) / 1000;
    let end = time;
    let span = false;
    let endLabel: string | undefined;
    if (projection.end) {
      if (!Object.prototype.hasOwnProperty.call(fields, projection.end)) {
        return null;
      }
      const rawEnd = fields[projection.end];
      if (rawEnd !== '' && rawEnd !== null) {
        if (projection.duration) {
          if (typeof rawEnd !== 'number' || !Number.isFinite(rawEnd) || rawEnd < 0) {
            return null;
          }
          end += rawEnd;
          span = rawEnd > 0;
          endLabel = `${rawEnd} ms`;
        } else if (typeof rawEnd === 'string') {
          const until = markerTime(rawEnd);
          if (until === undefined || until < at) {
            return null;
          }
          end = Number(until) / 1000;
          span = until > at;
          endLabel = rawEnd;
        } else {
          return null;
        }
      }
    }
    if (bounded && (end < start || time > stop)) {
      continue;
    }
    const marker = { x: bounded ? Math.max(time, start) : time, label, timestamp, endLabel };
    if (span) {
      ranges.push({ ...marker, x2: bounded ? Math.min(end, stop) : end });
    } else {
      points.push(marker);
    }
  }
  const color = roleColors[layer.role ?? 'event'];
  const strokeDash = [4, 3];
  const extent = {
    x,
    y: { value: 0 },
    y2: { value: 'height' },
    description: { field: 'label', type: 'nominal' },
  };
  const tooltip = [
    { field: 'label', type: 'nominal', title: 'Event' },
    { field: 'timestamp', type: 'nominal', title: 'Timestamp' },
  ];
  const layers: object[] = [];
  if (ranges.length) {
    layers.push({
      data: { values: ranges },
      mark: {
        type: 'rect',
        fill: color,
        fillOpacity: 0.18,
        stroke: color,
        strokeOpacity: 0.65,
        clip: true,
      },
      encoding: {
        ...extent,
        x2: { field: 'x2' },
        tooltip: [
          ...tooltip,
          { field: 'endLabel', type: 'nominal', title: projection.duration ? 'Duration' : 'End' },
        ],
      },
    });
  }
  if (points.length) {
    layers.push({
      data: { values: points },
      mark: { type: 'rule', color, strokeDash, clip: true },
      encoding: { ...extent, tooltip },
    });
  }
  return { layers, color, strokeDash };
}
