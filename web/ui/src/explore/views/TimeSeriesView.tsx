import { useMemo, useState } from 'react';
import { chartSpec, type SeriesPoint } from '../../charts/telemetry-chart';
import { TelemetryChartFigure } from '../../charts/TelemetryChartFigure';
import type { PlotOverlay } from '../source';
import { Button } from '../../redesign/button';
import type { BarLayer, LineLayer } from '../../dashboards/dashboard-v1';
import { isExploreRange, type ExploreDocument } from '../../telemetry/explore-document';

/**
 * Red is the colour of status: a group whose value says it failed (an error, fatal or critical
 * status or level, in lower, title or upper case) is drawn in red, and other groups use the series palette.
 */
const failedGroups = Object.fromEntries([
  ...['error', 'Error', 'ERROR', 'STATUS_CODE_ERROR'].map((value) => [value, 'error'] as const),
  ...['fatal', 'Fatal', 'FATAL', 'critical', 'Critical', 'CRITICAL'].map(
    (value) => [value, 'critical'] as const
  ),
]);
/**
 * The failure role of each group: a group whose value, or one of its `field=value` parts when the
 * query groups by several fields (`kind=server|status=error`), is a failure value.
 */
function failureRoles(points: SeriesPoint[]) {
  const roles: Record<string, 'error' | 'critical'> = {};
  for (const { group } of points) {
    if (group in roles) {
      continue;
    }
    // StructQL escapes `\\`, `|` and `=` in names and values: split on the unescaped ones only.
    const unescape = (text: string) => text.replace(/\\(.)/g, '$1');
    const pairs = group.split(/(?<!\\)\|/);
    const parts = [
      unescape(group),
      ...pairs.map((pair) =>
        unescape(
          pair
            .split(/(?<!\\)=/)
            .slice(1)
            .join('=') || pair
        )
      ),
    ];
    const role = parts
      .map((part) =>
        Object.prototype.hasOwnProperty.call(failedGroups, part) ? failedGroups[part] : undefined
      )
      .find(Boolean);
    if (role) {
      roles[group] = role;
    }
  }
  return roles;
}
const loading = <p role="status">Drawing chart…</p>;

export function TimeSeriesView({
  document,
  points,
  evalTime,
  title = 'Query time series',
  height = 'm',
  mark = 'line',
  plotOverlay,
}: {
  document: ExploreDocument;
  points: SeriesPoint[];
  evalTime?: string | null;
  title?: string;
  height?: 's' | 'm';
  mark?: 'line' | 'bar';
  plotOverlay?: PlotOverlay;
}) {
  const roles = useMemo(() => failureRoles(points), [points]);
  const layer = useMemo(
    () =>
      mark === 'bar'
        ? ({ mark: 'bar', query: 'explore', role: 'series', roles } satisfies BarLayer)
        : ({ mark: 'line', query: 'explore', role: 'series', roles } satisfies LineLayer),
    [mark, roles]
  );
  const [showPoints, setShowPoints] = useState(false);
  const chart = useMemo(() => {
    if (typeof document.step !== 'string' || !isExploreRange(document.range)) {
      return null;
    }
    const range =
      'last' in document.range
        ? { range: document.range.last }
        : { from: document.range.start, to: document.range.end };
    return chartSpec(
      { layers: [layer], height },
      title,
      range,
      [{ index: 0, key: 'result', layer, query: { step: document.step } }],
      new Map([['result', { result: { points }, evalTime }]])
    );
  }, [document, points, evalTime, title, height, layer]);

  if (!points.length) {
    return <p className="text-muted-foreground text-sm">No points in this window.</p>;
  }
  const canDraw = chart?.state === 'ready';
  const outputNames = [...new Set(points.flatMap(({ values }) => Object.keys(values)))];
  return (
    <div className="space-y-2">
      {canDraw ? (
        <div className="flex justify-end gap-1" role="group" aria-label="Result view">
          <Button
            variant={showPoints ? 'ghost' : 'secondary'}
            size="sm"
            aria-pressed={!showPoints}
            onClick={() => setShowPoints(false)}
          >
            Chart
          </Button>
          <Button
            variant={showPoints ? 'secondary' : 'ghost'}
            size="sm"
            aria-pressed={showPoints}
            onClick={() => setShowPoints(true)}
          >
            Points
          </Button>
        </div>
      ) : (
        <p className="text-muted-foreground text-sm">
          {chart?.state === 'overflow'
            ? 'There are too many series to chart without combining them. Showing points instead.'
            : 'Explore could not draw these points. Showing the returned values.'}
        </p>
      )}
      {canDraw && !showPoints ? (
        <TelemetryChartFigure
          spec={chart.spec}
          legend={chart.legend}
          loading={loading}
          plotOverlay={plotOverlay}
          failed={
            <Button variant="outline" size="sm" onClick={() => setShowPoints(true)}>
              Chart unavailable. Show points
            </Button>
          }
        />
      ) : (
        <div className="overflow-x-auto">
          <table className="w-full text-left text-xs">
            <caption className="sr-only">{title}</caption>
            <thead>
              <tr className="border-border border-b">
                <th scope="col" className="px-3 py-1.5">
                  Bucket (UTC)
                </th>
                <th scope="col" className="px-3 py-1.5">
                  Group
                </th>
                {outputNames.map((name) => (
                  <th scope="col" className="px-3 py-1.5" key={name}>
                    {name}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {points.map(({ bucket, group, values }) => (
                <tr
                  key={JSON.stringify([bucket, group])}
                  className="border-border border-b font-mono"
                >
                  <td className="px-3 py-1.5">{bucket}</td>
                  <td className="px-3 py-1.5">{group || '—'}</td>
                  {outputNames.map((name) => (
                    <td key={name} className="px-3 py-1.5">
                      {values[name] ?? '—'}
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}
