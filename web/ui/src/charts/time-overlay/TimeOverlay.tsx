import { useEffect, useMemo, useRef } from 'react';
import { Link } from 'react-router-dom';
import type { PlotBounds } from '../../redesign/plot';
import { focusRing, raisedSurface } from '../../redesign/classes';
import { Tooltip, TooltipContent, TooltipTrigger } from '../../redesign/tooltip';
import { cn } from '../../cn';
import { type InstantStore, useHoverInstant } from './hover-instant';
import {
  firingBands,
  instantLabel,
  type PlacedMark,
  placeMarks,
  type TimeMark,
} from './time-marks';
import { type TimeSpan, useTimeBrush } from './useTimeBrush';

/** One series' value at the hover line, as the chart's legend draws its swatch. */
export type ReadoutRow = {
  key: string;
  title: string;
  value: string;
  color: string;
  dash?: number[];
  opacity?: number;
};

export type TimeOverlayProps = {
  /** The plot's box inside the chart, as `VegaLiteChart`'s `plotOverlay` gives it. */
  bounds: PlotBounds;
  /** The instants at the plot's left and right edges, in epoch milliseconds. */
  domain: readonly [number, number];
  /** The page's shared hover instant: every chart that reads it draws the same line. */
  hover: InstantStore;
  /** This chart, as the store knows it. */
  source: string;
  /** This chart's own values at an instant. */
  readout?: (at: number) => ReadoutRow[];
  marks?: readonly TimeMark[];
  /** A drag across the plot: the window it selected. Without it, dragging does nothing. */
  onZoom?: (span: TimeSpan) => void;
};

const tip = cn(
  raisedSurface,
  'max-w-[280px] rounded-[6px] px-2.5 py-1.5 text-left text-[11px] leading-[1.45]'
);
function MarkHandle({ mark }: { mark: PlacedMark }) {
  const label = `${mark.name}, ${mark.when}`;
  const deploy = mark.kind === 'deploy';
  const style = { left: mark.left, top: deploy ? mark.row * 9 : 10 + mark.row * 10 };
  const handle = cn(
    'pointer-events-auto absolute -ml-[3px] block border-0 p-0',
    deploy ? 'bg-ink-mid h-2 w-[7px] rounded-[1px]' : 'bg-status size-[7px] rounded-full',
    focusRing
  );
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        {mark.href ? (
          <Link
            to={mark.href}
            aria-label={label}
            data-mark={mark.kind}
            className={handle}
            style={style}
          />
        ) : (
          <button
            type="button"
            aria-label={label}
            data-mark={mark.kind}
            className={cn(handle, 'cursor-default')}
            style={style}
          />
        )}
      </TooltipTrigger>
      <TooltipContent side="top" sideOffset={6} className={tip}>
        <div className="text-ink">{mark.name}</div>
        <div className="text-ink-mid tabular-nums">{mark.when}</div>
      </TooltipContent>
    </Tooltip>
  );
}

/** A deploy's line, or the line where a firing started (none when it started before the plot). */
function MarkView({ mark }: { mark: PlacedMark }) {
  let line: string | null = null;
  if (mark.kind === 'deploy') {
    line = 'bg-edge-control';
  } else if (!mark.before) {
    line = 'bg-status-soft';
  }
  return (
    <>
      {line ? (
        <div
          aria-hidden
          className={cn(line, 'absolute inset-y-0 w-px')}
          style={{ left: mark.left }}
        />
      ) : null}
      <MarkHandle mark={mark} />
    </>
  );
}

const ROW_PX = 16;

function HoverLine({
  left,
  width,
  height,
  time,
  rows,
}: {
  left: number;
  width: number;
  height: number;
  time: string;
  rows: ReadoutRow[];
}) {
  // The values sit on the side with more room, and never past the plot: a box past the chart's
  // edge would scroll it.
  const flip = left > width / 2;
  const room = Math.max(0, (flip ? left : width - left) - 12);
  const fit = Math.max(1, Math.floor((height - 8) / ROW_PX) - 1);
  const shown = rows.length > fit ? rows.slice(0, fit - 1) : rows;
  return (
    <>
      <div aria-hidden className="bg-ink-muted absolute inset-y-0 z-[1] w-px" style={{ left }} />
      <div
        aria-hidden
        data-hover-readout=""
        className={cn(
          raisedSurface,
          'absolute top-1 z-[2] w-max overflow-hidden rounded-[6px] px-2 py-1 text-[11px] leading-[16px]'
        )}
        style={{
          maxWidth: Math.min(240, room),
          ...(flip ? { right: width - left + 8 } : { left: left + 8 }),
        }}
      >
        <div className="text-ink-mid whitespace-nowrap tabular-nums">{time}</div>
        {shown.map((row) => (
          <div key={row.key} className="flex min-w-0 items-center gap-1.5">
            <svg aria-hidden className="h-2 w-3 shrink-0" viewBox="0 0 16 8">
              <path
                d="M0 4h16"
                stroke={row.color}
                opacity={row.opacity}
                strokeWidth="2"
                strokeDasharray={row.dash?.join(' ')}
              />
            </svg>
            <span className="min-w-0 truncate">{row.title}</span>
            <span className="ml-auto shrink-0 pl-3 tabular-nums">{row.value}</span>
          </div>
        ))}
        {shown.length < rows.length ? (
          <div className="text-ink-mid">{rows.length - shown.length} more</div>
        ) : null}
      </div>
    </>
  );
}

/**
 * What a time chart shows over its plot: the page's hover line with this chart's own
 * values at it, the band a drag selects, and marks such as deploys and firings. It is HTML laid
 * over the plot, so none of it redraws the chart. Only mark handles take the pointer.
 */
export function TimeOverlay({
  bounds,
  domain,
  hover,
  source,
  readout,
  marks,
  onZoom,
}: TimeOverlayProps) {
  const surface = useRef<HTMLDivElement>(null);
  const [start, end] = domain;
  const preview = useTimeBrush(surface, domain, {
    onHover: (at) => hover.set({ at, source }),
    onLeave: () => hover.clear(source),
    onSelect: onZoom,
  });
  useEffect(() => () => hover.clear(source), [hover, source]);
  const instant = useHoverInstant(hover);
  const { width, height } = bounds;
  const placed = useMemo(
    () => placeMarks(marks ?? [], [start, end], width),
    [marks, start, end, width]
  );
  const at = instant && instant.at >= start && instant.at <= end ? instant.at : null;
  return (
    <div
      ref={surface}
      data-time-overlay=""
      className="pointer-events-none absolute"
      style={{ left: bounds.left, top: bounds.top, width, height }}
    >
      {firingBands(placed).map((band) => (
        <div
          key={band.left}
          aria-hidden
          data-firing-band=""
          className="bg-status-tint absolute inset-y-0"
          style={{ left: band.left, width: band.width }}
        />
      ))}
      {placed.map((mark) => (
        <MarkView key={mark.key} mark={mark} />
      ))}
      {preview ? (
        <div
          aria-hidden
          data-zoom-band=""
          className="border-ink bg-ink/10 absolute inset-y-0 border-x"
          style={{ left: preview.from * width, width: (preview.to - preview.from) * width }}
        />
      ) : null}
      {at !== null ? (
        <HoverLine
          left={((at - start) / (end - start)) * width}
          width={width}
          height={height}
          time={instantLabel(at, end - start)}
          rows={readout?.(at) ?? []}
        />
      ) : null}
    </div>
  );
}
