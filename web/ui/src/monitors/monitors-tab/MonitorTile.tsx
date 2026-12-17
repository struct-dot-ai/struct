import { useMonitors } from '../source';
import type { ReactNode } from 'react';
import { Link } from 'react-router-dom';
import { chartThresholdFor, readConditionSource } from '../condition/conditionDocument';
import { focusRing } from '../../redesign/classes';
import { cn } from '../../cn';
import { kindPill, monitorRuleText } from '../shared/monitor-facts';
import { SendsTo } from '../shared/SendsTo';
import { SeverityMark } from '../shared/SeverityMark';
import { StateWord } from '../shared/StateWord';
import { KindPill } from './KindPill';
import {
  formatValue,
  limitWords,
  limitY,
  linePath,
  TILE_BUCKET_SECONDS,
  TILE_WINDOW_SECONDS,
  tileLine,
} from './tile-line';
import type { MonitorView } from './monitors-tab-view';

export function MonitorTile({
  view,
  note,
  groupsById,
  menu,
}: {
  view: MonitorView;
  note: string | null;
  groupsById: ReadonlyMap<string, { name: string }>;
  menu: ReactNode;
}) {
  const { monitor, state } = view;
  // A condition with no single line (all or any, a share of groups, anomaly, forecast) has no one
  // value to set against one limit: its chart is not read, and the tile says so.
  const condition = readConditionSource(monitor);
  const doc = condition?.status === 'ok' ? condition.config.condition : null;
  const conditionLimit = doc ? chartThresholdFor(doc) : null;
  const charted = condition === null || conditionLimit !== null;
  const { useSeries, monitorOpenHref } = useMonitors();
  const series = useSeries(
    monitor.id,
    { window_seconds: TILE_WINDOW_SECONDS, bucket_seconds: TILE_BUCKET_SECONDS },
    charted
  );
  const read = charted ? series.data : undefined;
  const result = read && conditionLimit ? { ...read, threshold: conditionLimit } : read;
  const pending = charted && series.isPending;
  // A failed read, or a 200 whose query failed (empty buckets and a queryError), draws no line.
  const failed = charted && (series.isError || Boolean(result?.queryError));
  const line = result && !failed ? tileLine(result, series.dataUpdatedAt || Date.now()) : null;
  const unit = result?.unitLabel;
  const pill = kindPill(monitor);
  const rule = monitorRuleText(monitor);
  const limit = line ? limitY(line) : null;
  const lineLabel = charted
    ? [
        `${monitor.name} over the last 6 hours${limit !== null ? ', against its limit' : ''}.`,
        line?.shades.length ? 'The alert episodes are shaded.' : '',
        failed ? 'Its values could not be read.' : '',
      ]
        .filter(Boolean)
        .join(' ')
    : `${monitor.name} has no single line to chart.`;

  return (
    <article
      aria-label={monitor.name}
      className="border-edge flex min-w-0 flex-[1_1_320px] flex-col gap-3 rounded-[8px] border px-4 py-3.5"
    >
      <div className="flex items-center justify-between gap-3">
        <Link
          to={monitorOpenHref(monitor)}
          className={cn(
            'text-ink flex min-w-0 flex-auto items-baseline gap-2.5 rounded-[4px] hover:underline',
            focusRing
          )}
        >
          <span className="truncate font-medium">{monitor.name}</span>
          {pill ? <KindPill>{pill}</KindPill> : null}
        </Link>
        <span className="flex min-w-0 flex-[0_1_auto] items-center gap-1.5">
          <StateWord state={state} note={note} />
          {menu}
        </span>
      </div>
      <div className="flex min-h-[26px] items-baseline gap-2">
        <span className="text-ink text-[26px] font-medium tabular-nums leading-none tracking-[-0.02em]">
          {line?.now !== null && line?.now !== undefined ? formatValue(line.now, unit) : ''}
        </span>
        {line && line.limit !== null ? (
          <span className="text-ink-mid">{limitWords(line.limit, unit)}</span>
        ) : null}
      </div>
      <span aria-busy={pending} className="border-edge relative block h-16 border-b">
        {line?.shades.map((shade) => (
          <span
            key={`${shade.from}-${shade.to}`}
            aria-hidden="true"
            className="bg-status-tint-strong absolute inset-y-0"
            style={{
              left: `${(shade.from * 100).toFixed(1)}%`,
              width: `${((shade.to - shade.from) * 100).toFixed(1)}%`,
            }}
          />
        ))}
        <svg
          viewBox="0 0 600 34"
          preserveAspectRatio="none"
          role="img"
          aria-label={lineLabel}
          className="absolute inset-0 block size-full"
        >
          {limit !== null ? (
            <path
              d={`M0 ${limit.toFixed(1)} H600`}
              className="stroke-status fill-none"
              strokeWidth={1}
              strokeDasharray="3 3"
              vectorEffect="non-scaling-stroke"
            />
          ) : null}
          {line && line.points.length > 0 ? (
            <path
              d={linePath(line)}
              className="stroke-ink fill-none"
              strokeWidth={1.4}
              strokeLinejoin="round"
              vectorEffect="non-scaling-stroke"
            />
          ) : null}
        </svg>
        {pending ? (
          <span className="text-ink-mid absolute inset-0 flex items-center justify-center text-[11px]">
            Loading…
          </span>
        ) : null}
        {charted ? null : (
          <span className="text-ink-mid absolute inset-0 flex items-center justify-center text-[11px]">
            {doc ? 'This rule has no single line to chart.' : 'Its condition could not be read.'}
          </span>
        )}
        {line?.points.length === 0 ? (
          <span className="text-ink-mid absolute inset-0 flex items-center justify-center text-[11px]">
            No values in the last 6 hours.
          </span>
        ) : null}
        {failed ? (
          <span className="absolute inset-0 flex items-center justify-center gap-2 text-[11px]">
            <span title={result?.queryError ?? undefined} className="text-ink-mid">
              Could not read its values.
            </span>
            <button
              type="button"
              onClick={() => void series.refetch()}
              className={cn('text-ink rounded-[4px] font-medium hover:underline', focusRing)}
            >
              Try again
            </button>
          </span>
        ) : null}
      </span>
      <div className="grid grid-cols-[minmax(0,1.2fr)_minmax(0,1fr)] items-center gap-3 text-[11px] leading-4">
        <span title={rule ?? undefined} className="text-ink-mid truncate">
          {rule}
        </span>
        <span className="flex min-w-0 items-center gap-2">
          <SeverityMark severity={monitor.severity} />
          <SendsTo monitor={monitor} groupsById={groupsById} />
        </span>
      </div>
    </article>
  );
}
