import { cn } from '../cn';
import {
  axisLabels,
  chartScale,
  levelLabelBottoms,
  linePath,
  type SloChartPoint,
} from './slo-chart';

export type { SloChartPoint } from './slo-chart';

export type SloChartSeries = {
  name: string;
  points: readonly SloChartPoint[];
  /** `ink` for the main line, `soft` for the one beside it. */
  tone: 'ink' | 'soft';
};

export type SloChartProps = {
  /** What the chart shows, in words, for screen readers. */
  label: string;
  /** The span the x axis covers, epoch ms. */
  from: number;
  to: number;
  series: readonly SloChartSeries[];
  /** Dashed level lines, such as the burn alerts' rates. */
  lines?: ReadonlyArray<{ value: number; label: string }>;
  /** Spans shaded in the status tint: when a burn alert fired. */
  shades?: ReadonlyArray<{ from: number; to: number }>;
  unit: '%' | '×';
  /** The lowest the axis starts at (default 0); a value under it lowers it. */
  floor?: number;
  /** The least the axis reaches (default 0); a value over it raises it. */
  top?: number;
  /** Plot height in px. */
  height?: number;
  /** The x axis's words, in UTC: dates for days, clock times for hours. */
  axis: 'days' | 'hours';
  className?: string;
};

const WIDTH = 600;
/** A level label's height, 11 px text and its padding: labels closer than this overlap. */
const LABEL_GAP = 14;

function levelText(value: number, unit: '%' | '×') {
  const rounded = Math.abs(value) >= 10 ? Math.round(value) : Number(value.toFixed(1));
  return `${rounded.toLocaleString('en-US')}${unit}`;
}

/**
 * A small time chart for an SLO: lines over a span in UTC, dashed level
 * lines with their rate at the right, and the times a burn alert fired shaded in the status tint.
 * It is drawn, not plotted: no hover, and its words for screen readers are `label`.
 */
export function SloChart({
  label,
  from,
  to,
  series,
  lines = [],
  shades = [],
  unit,
  floor = 0,
  top = 0,
  height = 160,
  axis,
  className,
}: SloChartProps) {
  const span = Math.max(1, to - from);
  const { low, high } = chartScale(series, lines, floor, top);
  const x = (at: number) => ((Math.min(to, Math.max(from, at)) - from) / span) * WIDTH;
  const y = (value: number) => height - 1 - ((value - low) / (high - low)) * (height - 2);
  const share = (value: number) => `${(((value - low) / (high - low)) * 100).toFixed(2)}%`;
  const labels = axisLabels(from, to, axis);
  const mid = low + (high - low) / 2;
  const lineLabelBottoms = levelLabelBottoms(
    lines.map((line) => ((line.value - low) / (high - low)) * height),
    LABEL_GAP
  );
  return (
    <div className={cn('min-w-0', className)}>
      <div role="img" aria-label={label} className="relative w-full" style={{ height }}>
        {shades.map((shade) => {
          const left = x(shade.from) / WIDTH;
          const right = x(shade.to) / WIDTH;
          return right > left ? (
            <div
              key={`${shade.from}-${shade.to}`}
              aria-hidden="true"
              data-testid="slo-chart-shade"
              className="bg-status-tint absolute inset-y-0"
              style={{ left: `${left * 100}%`, width: `${Math.max(0.3, (right - left) * 100)}%` }}
            />
          ) : null;
        })}
        <svg
          aria-hidden="true"
          viewBox={`0 0 ${WIDTH} ${height}`}
          preserveAspectRatio="none"
          className="absolute inset-0 size-full overflow-visible"
        >
          <path
            d={`M0 ${(height - 0.5).toFixed(1)} H${WIDTH}`}
            className="stroke-hair"
            fill="none"
            vectorEffect="non-scaling-stroke"
          />
          {low < 0 ? (
            <path
              d={`M0 ${y(0).toFixed(1)} H${WIDTH}`}
              className="stroke-edge-strong"
              fill="none"
              vectorEffect="non-scaling-stroke"
            />
          ) : null}
          {lines.map((line) => (
            <path
              key={line.label}
              d={`M0 ${y(line.value).toFixed(1)} H${WIDTH}`}
              className="stroke-ink-muted"
              fill="none"
              strokeDasharray="3 3"
              vectorEffect="non-scaling-stroke"
            />
          ))}
          {series.map((one) => (
            <path
              key={one.name}
              data-series={one.name}
              d={linePath(one.points, x, y)}
              className={one.tone === 'ink' ? 'stroke-ink-sec' : 'stroke-ink-muted'}
              fill="none"
              strokeWidth={one.tone === 'ink' ? 1.6 : 1.2}
              strokeLinejoin="round"
              vectorEffect="non-scaling-stroke"
            />
          ))}
        </svg>
        <span
          aria-hidden="true"
          className="text-ink-mid pointer-events-none absolute left-0 top-0 text-[11px] tabular-nums"
        >
          {levelText(high, unit)}
        </span>
        <span
          aria-hidden="true"
          className="text-ink-mid pointer-events-none absolute left-0 -translate-y-1/2 text-[11px] tabular-nums"
          style={{ bottom: share(mid) }}
        >
          {levelText(mid, unit)}
        </span>
        {low < 0 ? (
          <span
            aria-hidden="true"
            className="text-ink-mid pointer-events-none absolute left-0 translate-y-1/2 text-[11px] tabular-nums"
            style={{ bottom: share(0) }}
          >
            {levelText(0, unit)}
          </span>
        ) : null}
        {lines.map((line, index) => (
          <span
            key={line.label}
            aria-hidden="true"
            data-testid="slo-chart-level-label"
            className="text-ink-mid pointer-events-none absolute right-0 pb-0.5 text-[11px] tabular-nums"
            style={{ bottom: `${lineLabelBottoms[index].toFixed(1)}px` }}
          >
            {line.label}
          </span>
        ))}
      </div>
      <div
        aria-hidden="true"
        className="text-ink-mid mt-1.5 flex justify-between text-[11px] tabular-nums"
      >
        {labels.map((text) => (
          <span key={text}>{text}</span>
        ))}
      </div>
    </div>
  );
}
