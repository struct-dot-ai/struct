import { describe, expect, it } from 'vitest';
import { chartSpec } from '../charts/telemetry-chart';
import { eventMarks, eventProjection } from '../charts/telemetry-chart-events';
import type { ChartPanel, DashboardQueryDoc, EventLayer } from './dashboard-v1';
import { chartSources } from './dashboard-chart';

const marker = { mark: 'event', query: 'events', label: 'Releases' } satisfies EventLayer;
const timestamp = '2026-11-27T10:20:00.123456Z';
const t = Date.parse(timestamp);
const query = {
  kind: 'query',
  result: 'raw',
  output: ['release'],
  queries: [
    { name: 'other', signal: 'logs', select: ['body'] },
    {
      name: 'release',
      signal: 'logs',
      select: ['timestamp', 'body', 'attributes.end'],
      filter: 'service.name = $svc',
    },
  ],
} satisfies DashboardQueryDoc;
const window = { from: '2026-11-27T10:10:00.000001Z', to: '2026-11-27T10:30:00.000001Z' };
const row = (end: unknown, body = 'Deployment') => ({
  fields: { timestamp, body, 'attributes.end': end },
});

describe('Dashboard query-backed chart events', () => {
  it('resolves only the effective projection and reuses authored range and bindings once', () => {
    expect(eventProjection(query)).toEqual({
      label: 'body',
      end: 'attributes.end',
      duration: false,
    });
    expect(eventProjection({ ...query, output: 'other' })).toBeUndefined();
    const panel: ChartPanel = { type: 'chart', layers: [marker, marker] };
    const choices = [{ name: 'svc', field: 'service.name', value: 'cart' }];
    const sources = chartSources(panel, { events: query }, window, choices);
    expect(sources?.layers.map(({ index }) => index)).toEqual([0, 1]);
    expect([...(sources?.requests.values() ?? [])]).toEqual([
      {
        document: { ...query, range: { start: window.from, end: window.to } },
        variables: choices,
      },
    ]);
    expect(
      chartSources(
        { ...panel, layers: [marker, { ...marker, ...{ from: 'deployments' } }] },
        { events: query },
        window,
        choices
      )
    ).toBeUndefined();
  });

  it('draws zoned intervals clipped to the shared window and treats equal or empty ends as points', () => {
    const projection = { label: 'body', end: 'attributes.end', duration: false };
    const result = eventMarks(
      marker,
      projection,
      [
        row('2026-11-27T02:20:01.123456-08:00', 'Span'),
        row('2026-11-27T02:20:00.123456-08:00', 'Equal end'),
        row(null, 'Point'),
        row('', 'Point'),
      ],
      {},
      t - 1000,
      t + 500
    );
    expect(result?.layers).toMatchObject([
      { mark: { type: 'rect', clip: true }, data: { values: [{ label: 'Span', x2: t + 500 }] } },
      {
        mark: { type: 'rule', color: 'gray-strong' },
        data: { values: [{ label: 'Equal end' }, { label: 'Point' }, { label: 'Point' }] },
      },
    ]);
    expect(
      eventMarks(marker, projection, [row('2026-11-27T10:20:00.123455Z')], {}, 0, Infinity)
    ).toBeNull();
    expect(
      eventMarks(marker, projection, [row(null), row(null, '  ')], {}, 0, Infinity)
    ).toBeNull();
    expect(
      eventMarks(
        marker,
        projection,
        [{ fields: { timestamp, body: 'Missing end' } }],
        {},
        0,
        Infinity
      )
    ).toBeNull();
  });

  it('keeps fractional trace milliseconds and zero durations distinct; rejects non-numeric duration', () => {
    const projection = { label: 'span.name', end: 'duration', duration: true };
    const span = (duration: unknown) => ({
      fields: { timestamp, 'span.name': 'deploy', duration },
    });
    const result = eventMarks(marker, projection, [span(23.5), span(0)], {}, t, t + 60_000);
    const [range] = result?.layers as Array<{ data: { values: Array<{ x: number; x2: number }> } }>;
    expect(range.data.values[0].x2 - range.data.values[0].x).toBe(23.5);
    expect(result?.layers).toHaveLength(2);
    expect(eventMarks(marker, projection, [span('23.5')], {}, t, t + 60_000)).toBeNull();
  });

  it('keeps fixed rule and point order, displays truncated markers, and errors on any malformed row', () => {
    const rule = { mark: 'rule', y: 5 } as const;
    const panel: ChartPanel = { type: 'chart', layers: [rule, marker, rule] };
    const sources = chartSources(panel, { events: query }, window, []);
    if (!sources) {
      throw new Error('Missing sources');
    }
    const key = sources.layers[0].key;
    const plot = (rows: unknown[]) =>
      chartSpec(
        panel,
        'Fixture',
        window,
        sources.layers,
        new Map([[key, { result: { rows, truncated: true } }]])
      );
    expect(plot([row(null)])).toMatchObject({
      state: 'ready',
      eventsTruncated: true,
      legend: [{ title: 'Releases' }],
      spec: {
        layer: [
          { data: { values: [{ y: 5 }] } },
          { data: { values: [{ label: 'Deployment' }] } },
          { data: { values: [{ y: 5 }] } },
        ],
      },
    });
    expect(plot([])).toMatchObject({ state: 'ready', emptySeries: true });
    expect(plot([row(null), {}])).toEqual({ state: 'error' });
  });
});
