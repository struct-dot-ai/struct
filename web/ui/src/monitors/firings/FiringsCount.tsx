import type { MonitorFiringSummary } from '../models';
import { useCallback, useRef, useState } from 'react';
import { focusRing } from '../../redesign/classes';
import { RangeBrush } from '../../redesign/RangeChart';
import { ErrorState } from '../../redesign/states';
import { DAY, formatUtcTime, type TimeWindow } from '../../redesign/timeWords';
import type { TimeRangeControl } from '../../redesign/useTimeRange';
import { cn } from '../../cn';
import { brushedWindow } from './firings-view';

const HEIGHT = 60;
const QUICK_RANGES = ['24h', '7d'] as const;

/**
 * The width of whichever chart element is mounted now: a callback ref measures and observes each
 * element as it mounts (the chart comes back after a failed count is retried) and stops
 * observing it when it goes.
 */
function useWidth() {
  const [width, setWidth] = useState(0);
  const observer = useRef<ResizeObserver | null>(null);
  const ref = useCallback((node: HTMLDivElement | null) => {
    observer.current?.disconnect();
    observer.current = null;
    if (!node) {
      return;
    }
    setWidth(node.getBoundingClientRect().width);
    if (typeof ResizeObserver !== 'undefined') {
      observer.current = new ResizeObserver(([entry]) => setWidth(entry.contentRect.width));
      observer.current.observe(node);
    }
  }, []);
  return [ref, width] as const;
}

function tickText(at: number, span: number, last: boolean): string {
  const text = span > DAY ? formatUtcTime(at) : formatUtcTime(at).slice(-5);
  return last ? `${text} UTC` : text;
}

export function FiringsCount({
  time,
  summary,
  error,
  retrying,
  onRetry,
}: {
  time: TimeRangeControl;
  summary: MonitorFiringSummary | undefined;
  /** The counts' read failed; without counts to show, the chart's place says so. */
  error: unknown;
  retrying: boolean;
  onRetry: () => void;
}) {
  const [ref, width] = useWidth();
  const { window } = time;
  const span = Math.max(1, window.to - window.from);
  const rangeText = `${formatUtcTime(window.from)} – ${formatUtcTime(window.to)} UTC`;
  const select = (picked: TimeWindow) => time.setWindow(brushedWindow(picked, window));

  const buckets = summary?.buckets ?? [];
  const peak = Math.max(1, ...buckets.map((bucket) => bucket.total));
  const slice = ((summary?.bucketSeconds ?? 0) * 1000) / span;
  const bars = buckets.flatMap((bucket) => {
    if (bucket.total <= 0) {
      return [];
    }
    const x = (Date.parse(bucket.start) - window.from) / span;
    const open = Math.min(bucket.open, bucket.total);
    return [
      {
        key: bucket.start,
        x: Math.max(0, x + slice * 0.15) * 1000,
        width: Math.max(slice * 0.7 * 1000, 1),
        ended: ((bucket.total - open) / peak) * (HEIGHT - 4),
        open: (open / peak) * (HEIGHT - 4),
      },
    ];
  });

  return (
    <div className="mb-4">
      {error && !summary ? (
        <div className="border-edge rounded-[8px] border">
          <ErrorState
            error={error}
            size="panel"
            title="Could not count firings"
            onRetry={onRetry}
            retrying={retrying}
          />
        </div>
      ) : (
        <div
          ref={ref}
          role="img"
          aria-label={`Firings that started in each part of ${rangeText}. Drag across to select a time range.`}
          aria-busy={!summary}
          className="border-edge relative cursor-crosshair select-none border-b"
          style={{ height: HEIGHT }}
        >
          <svg
            viewBox={`0 0 1000 ${HEIGHT}`}
            preserveAspectRatio="none"
            aria-hidden="true"
            className="pointer-events-none absolute inset-0 block size-full"
          >
            {bars.map((bar) => (
              <g key={bar.key}>
                {bar.ended > 0 ? (
                  <rect
                    x={bar.x}
                    y={HEIGHT - bar.open - bar.ended}
                    width={bar.width}
                    height={bar.ended}
                    className="fill-status-soft"
                  />
                ) : null}
                {bar.open > 0 ? (
                  <rect
                    x={bar.x}
                    y={HEIGHT - bar.open}
                    width={bar.width}
                    height={bar.open}
                    className="fill-status"
                  />
                ) : null}
              </g>
            ))}
          </svg>
          {width > 0 ? (
            <RangeBrush
              bounds={{ left: 0, top: 0, width, height: HEIGHT }}
              window={window}
              onSelect={select}
            />
          ) : null}
        </div>
      )}
      <div
        aria-hidden="true"
        className="text-ink-mid flex justify-between pt-1.5 text-[11px] tabular-nums"
      >
        {[0, 1, 2, 3].map((index) => (
          <span key={index} className={index === 1 || index === 2 ? 'max-sm:hidden' : undefined}>
            {tickText(window.from + (span * index) / 3, span, index === 3)}
          </span>
        ))}
      </div>
      <div className="text-ink-mid flex flex-wrap items-center gap-1 pt-2 text-[11px]">
        <span className="tabular-nums">{rangeText}</span>
        <span className="flex-[1_1_8px]" />
        {QUICK_RANGES.map((range) => {
          const pressed = time.relative && 'range' in time.state && time.state.range === range;
          return (
            <button
              key={range}
              type="button"
              aria-pressed={pressed}
              onClick={() => time.set({ range })}
              className={cn(
                'h-6 cursor-pointer rounded-[4px] border-0 bg-transparent px-[7px] text-[11px]',
                pressed ? 'bg-fill-selected text-ink font-medium' : 'text-ink-mid hover:text-ink',
                focusRing
              )}
            >
              {range}
            </button>
          );
        })}
      </div>
    </div>
  );
}
