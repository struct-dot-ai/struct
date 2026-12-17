import { type PointerEvent, useEffect, useId, useMemo, useRef, useState } from 'react';
import { CalendarDays } from 'lucide-react';
import { useTheme } from 'next-themes';
import type { HeatmapPanel } from '../dashboards/dashboard-v1';
import { DESIGN_CHART_COLORS, HEATMAP_INTENSITY } from './chartDesign';
import {
  type HeatmapGrid,
  heatmapCellAt,
  heatmapHeight as height,
  heatmapRaster,
  heatmapWidth as width,
} from './heatmap-grid';
import {
  type HeatmapEdges,
  heatmapDates,
  heatmapPeriod,
  heatmapTicks,
  heatmapValue,
  heatmapRowTicks,
} from './heatmap-labels';

const clamp = (index: number, last: number) => Math.min(last, Math.max(0, index));

// Reuse shades across cells and resizes. Only the palette and theme affect them.
function shades(stops: readonly string[]) {
  const ramp = stops
    .slice(1)
    .flatMap((to, i) =>
      Array.from({ length: 32 }, (_, j) =>
        j === 0 ? stops[i] : `color-mix(in srgb, ${stops[i]}, ${to} ${(j * 100) / 32}%)`
      )
    );
  return [...ramp, stops[stops.length - 1]];
}

const countLabelByRole = { default: 'Count', ok: 'Success count', error: 'Error count' };

function countColor(shades: string[], count: number, max: number) {
  const share = max === 1 ? 1 : (count - 1) / (max - 1);
  return shades[Math.round(share * (shades.length - 1))];
}

function cellReadout(
  grid: HeatmapGrid,
  column: number,
  row: number,
  unit?: string,
  bucketText?: (row: number) => string
) {
  const { lower, upper } = grid.buckets[row];
  const count = grid.columns[column]?.[row];
  const period = heatmapPeriod(grid, column);
  const low = heatmapValue(lower, unit);
  const high = heatmapValue(upper, unit);
  const custom = bucketText?.(row);
  const range = custom ?? (lower === upper ? low : `${heatmapValue(lower)}–${high}`);
  const boundary = row === grid.buckets.length - 1 ? 'through' : 'to under';
  const bounds = custom ?? (lower === upper ? low : `${low} ${boundary} ${high}`);
  const countLabel =
    count == null ? 'No count returned' : `Count: ${count.toLocaleString('en-US')}`;
  return {
    period,
    range,
    bounds,
    count,
    description: `${period.detail} · ${bounds} · ${countLabel}`,
  };
}

/** A canvas heatmap with pointer and keyboard inspection. Histograms supply their own bounds. */
export function HeatmapPlot({
  grid,
  title,
  unit,
  step,
  role,
  bucketText,
  edges,
}: {
  grid: HeatmapGrid;
  title: string;
  unit?: string;
  step?: string;
  role?: HeatmapPanel['role'];
  bucketText?: (row: number) => string;
  edges?: HeatmapEdges;
}) {
  const canvas = useRef<HTMLCanvasElement>(null);
  const { resolvedTheme } = useTheme();
  const mode = resolvedTheme === 'dark' ? 'dark' : 'light';
  const palette = role === 'ok' || role === 'error' ? role : 'default';
  const stops = HEATMAP_INTENSITY[palette][mode];
  const intensity = useMemo(() => shades(stops), [stops]);
  const scaleLabel = countLabelByRole[palette];
  const [plotWidth, setPlotWidth] = useState(0);
  // Aim for square uniform bins within the panel's height budget. The raster still
  // preserves partial time steps and different numeric bucket widths.
  const plotHeight = plotWidth
    ? Math.max(
        112,
        Math.min(144, Math.round((plotWidth * grid.buckets.length) / grid.columns.length))
      )
    : 144;
  const zero = DESIGN_CHART_COLORS[mode].ink;
  const gridId = useId();
  const helpId = useId();
  const [active, setActive] = useState({ column: 0, row: 0, announcement: '' });
  const lastColumn = grid.columns.length - 1;
  const lastRow = grid.buckets.length - 1;
  const column = clamp(active.column, lastColumn);
  const row = clamp(active.row, lastRow);
  const cellId = `${gridId}-${column}-${row}`;
  const value = (number: number) => heatmapValue(number, unit);
  const min = grid.buckets[0].lower;
  const max = grid.buckets[lastRow].upper;
  const raster = useMemo(() => heatmapRaster(grid), [grid]);
  const left = raster.columns[column];
  const right = raster.columns[column + 1];
  const top = raster.rows[lastRow - row];
  const bottom = raster.rows[lastRow - row + 1];
  const { period, range, bounds, count, description } = cellReadout(
    grid,
    column,
    row,
    unit,
    bucketText
  );
  const ticks = useMemo(
    () => heatmapTicks(grid, raster.columns, plotWidth),
    [grid, raster, plotWidth]
  );

  const rowTicks = useMemo(
    () => heatmapRowTicks(grid, raster.rows, plotHeight, unit, edges),
    [grid, raster, plotHeight, unit, edges]
  );
  const maxText = edges?.max ?? value(max);
  const minText = edges?.min ?? value(min);

  useEffect(() => {
    const element = canvas.current;
    if (!element || typeof ResizeObserver === 'undefined') {
      return;
    }
    const observer = new ResizeObserver(([entry]) => setPlotWidth(entry.contentRect.width));
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    const element = canvas.current;
    const context = element?.getContext('2d');
    if (!element || !context) {
      return;
    }
    // One CSS pixel on each axis, expressed in the raster's coordinates.
    const dx = width / Math.max(plotWidth, 1);
    const dy = height / plotHeight;
    context.clearRect(0, 0, width, height);
    const max = Math.max(1, grid.maxCount);
    for (const [index, counts] of grid.columns.entries()) {
      if (!counts) {
        continue;
      }
      const left = raster.columns[index];
      const right = raster.columns[index + 1];
      for (const [row, count] of counts.entries()) {
        if (count === null) {
          continue;
        }
        const top = raster.rows[lastRow - row];
        const bottom = raster.rows[lastRow - row + 1];
        // A missing cell stays blank. Zero is neutral so even the lowest count stands out.
        context.fillStyle = count === 0 ? zero : countColor(intensity, count, max);
        context.globalAlpha = count === 0 ? 0.04 : 1;
        const w = right - left;
        const h = bottom - top;
        if (w >= 5 * dx && h >= 5 * dy) {
          context.beginPath();
          context.roundRect(left + dx / 2, top + dy / 2, w - dx, h - dy, { x: dx, y: dy });
          context.fill();
        } else {
          context.fillRect(left, top, w, h);
        }
      }
    }
    context.globalAlpha = 1;
  }, [grid, intensity, lastRow, plotHeight, plotWidth, raster, zero]);

  const inspect = (event: PointerEvent<HTMLDivElement>) => {
    const rect = event.currentTarget.getBoundingClientRect();
    if (rect.width && rect.height) {
      const x = (event.clientX - rect.left) / rect.width;
      const y = (event.clientY - rect.top) / rect.height;
      const next = heatmapCellAt(raster, clamp(x, 1), clamp(y, 1));
      setActive((current) =>
        current.column === next.column && current.row === next.row
          ? current
          : { ...next, announcement: '' }
      );
    }
  };

  return (
    <div className="text-ink space-y-3 text-xs tabular-nums">
      <div className="text-ink-mid flex flex-wrap items-center justify-between gap-x-4 gap-y-2 text-[11px]">
        <div className="flex items-center gap-1.5">
          <CalendarDays aria-hidden="true" size={13} />
          <span>{heatmapDates(grid)}</span>
          {step ? (
            <span className="border-edge-strong ml-1 border-l pl-2">
              {step.replace(/^(\d+)m$/, '$1 min')} intervals
            </span>
          ) : null}
        </div>
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
          {grid.maxCount > 0 ? (
            <span
              role="group"
              aria-label={`${scaleLabel} up to ${grid.maxCount.toLocaleString('en-US')}`}
              className="flex items-center gap-1.5"
            >
              <span className="text-ink-sec font-medium">{scaleLabel}</span>
              {grid.maxCount > 1 ? 1 : null}
              <span
                aria-hidden="true"
                className="h-2 rounded-sm"
                style={{
                  width: grid.maxCount === 1 ? 9 : 64,
                  background:
                    grid.maxCount === 1
                      ? stops[stops.length - 1]
                      : `linear-gradient(to right, ${stops.join(',')})`,
                }}
              />
              {grid.maxCount.toLocaleString('en-US')}
            </span>
          ) : null}
          <span className="flex items-center gap-1.5">
            <span
              className="bg-ink/4 border-edge size-2.5 rounded-[2px] border"
              aria-hidden="true"
            />
            Zero
          </span>
          <span className="flex items-center gap-1.5">
            <span
              className="border-edge-control size-2.5 rounded-[2px] border"
              aria-hidden="true"
            />
            Missing
          </span>
        </div>
      </div>
      {min === max ? (
        <p>
          All {grid.buckets.length} buckets share the value {value(min)}.
        </p>
      ) : null}
      <div className="flex min-w-0 gap-2">
        {min !== max ? (
          <div
            style={{ height: plotHeight }}
            className="text-ink-mid relative flex w-16 shrink-0 flex-col justify-between text-right text-[11px]"
          >
            <span className="truncate" title={maxText}>
              {maxText}
            </span>
            {rowTicks.map(({ y, label }) => (
              <span
                key={y}
                style={{ top: y }}
                className="absolute right-0 w-full -translate-y-1/2 truncate"
                title={label}
              >
                {label}
              </span>
            ))}
            <span className="truncate" title={minText}>
              {minText}
            </span>
          </div>
        ) : null}
        <div className="min-w-0 flex-1">
          <div
            role="grid"
            aria-label={`${title} heatmap`}
            aria-describedby={helpId}
            aria-activedescendant={cellId}
            aria-colcount={grid.columns.length}
            aria-rowcount={grid.buckets.length}
            tabIndex={0}
            style={{ height: plotHeight }}
            className="bg-card ring-border focus-visible:ring-ring relative w-full cursor-crosshair rounded-sm ring-1 focus-visible:outline-none focus-visible:ring-2"
            onPointerMove={(event) => {
              if (event.pointerType !== 'touch') {
                inspect(event);
              }
            }}
            onPointerDown={inspect}
            onKeyDown={(event) => {
              const next = { column, row };
              switch (event.key) {
                case 'ArrowLeft':
                  next.column--;
                  break;
                case 'ArrowRight':
                  next.column++;
                  break;
                case 'ArrowUp':
                  next.row++;
                  break;
                case 'ArrowDown':
                  next.row--;
                  break;
                case 'Home':
                  next.column = 0;
                  if (event.ctrlKey) {
                    next.row = lastRow;
                  }
                  break;
                case 'End':
                  next.column = lastColumn;
                  if (event.ctrlKey) {
                    next.row = 0;
                  }
                  break;
                default:
                  return;
              }
              event.preventDefault();
              next.column = clamp(next.column, lastColumn);
              next.row = clamp(next.row, lastRow);
              if (next.column !== column || next.row !== row) {
                const readout = cellReadout(grid, next.column, next.row, unit, bucketText);
                setActive({
                  ...next,
                  announcement: `${readout.description}. Row ${grid.buckets.length - next.row}, column ${next.column + 1}.`,
                });
              }
            }}
          >
            <canvas
              ref={canvas}
              width={width}
              height={height}
              aria-hidden="true"
              className="pointer-events-none block size-full rounded-sm"
            />
            <div
              aria-hidden="true"
              className="ring-ink pointer-events-none absolute rounded-[2px] shadow-[inset_0_0_0_1px_var(--sheet)] ring-1"
              style={{
                left: `${(left / width) * 100}%`,
                top: `${(top / height) * 100}%`,
                width: `${((right - left) / width) * 100}%`,
                height: `${((bottom - top) / height) * 100}%`,
              }}
            />
            <div role="row" aria-rowindex={grid.buckets.length - row} className="sr-only">
              <div id={cellId} role="gridcell" aria-colindex={column + 1}>
                {description}
              </div>
            </div>
          </div>
          <div className="text-ink-mid relative mt-1.5 h-4 text-[11px]">
            {min !== max ? <span className="absolute right-full mr-2">UTC</span> : null}
            {ticks.map(({ position, label }) => (
              <span
                key={position}
                className="absolute whitespace-nowrap"
                style={{
                  left: `${position * 100}%`,
                  transform: `translateX(-${position === 0 || position === 1 ? position * 100 : 50}%)`,
                }}
              >
                {label}
              </span>
            ))}
          </div>
        </div>
      </div>
      <p id={helpId} className="sr-only">
        Use the arrow keys to inspect times and values. Time intervals include the start and exclude
        the end.
      </p>
      <p role="status" aria-label="Cell inspection" className="sr-only">
        {active.announcement}
      </p>
      <dl
        aria-hidden="true"
        className="bg-ink/4 divide-edge-strong grid grid-cols-[1.25fr_1.15fr_1fr] divide-x rounded-md py-2.5 text-[13px] font-medium [overflow-wrap:anywhere]"
      >
        <div className="px-2.5">
          <dt className="text-ink-mid mb-1 text-[11px] font-normal">Time (UTC)</dt>
          <dd title={period.detail}>{period.label}</dd>
        </div>
        <div className="px-2.5">
          <dt className="text-ink-mid mb-1 text-[11px] font-normal">Value range</dt>
          <dd title={bounds}>{range}</dd>
        </div>
        <div className="px-2.5">
          <dt className="text-ink-mid mb-1 text-[11px] font-normal">{scaleLabel}</dt>
          <dd className="flex items-center gap-1.5">
            {count != null && count > 0 ? (
              <span
                className="size-2.5 shrink-0 rounded-[2px]"
                style={{ background: countColor(intensity, count, grid.maxCount) }}
              />
            ) : null}
            {count == null ? 'No count returned' : count.toLocaleString('en-US')}
          </dd>
        </div>
      </dl>
    </div>
  );
}
