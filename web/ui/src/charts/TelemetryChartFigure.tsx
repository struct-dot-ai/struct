import { Suspense, type ReactNode } from 'react';
import { useTheme } from 'next-themes';
import type { StructChartColorName } from './chartDesign';
import { chartLook } from './chartTheme';
import { focusRing } from '../redesign/classes';
import { cn } from '../cn';
import { useChartPlot, type PlotOverlay } from './PlotContext';

/** Legend entries that show their series alone when pressed, and the one shown alone. */
export type LegendIsolation = {
  selected: string | null;
  ids: ReadonlySet<string>;
  toggle: (id: string) => void;
};

export function TelemetryChartFigure({
  spec,
  legend,
  loading,
  failed,
  children,
  onPointClick,
  plotOverlay,
  isolate,
  legendExtra,
}: {
  spec: object;
  legend: Array<{
    id: string;
    title: string;
    color: StructChartColorName;
    dash?: number[];
    opacity?: number;
  }>;
  loading: ReactNode;
  failed: ReactNode;
  children?: ReactNode;
  onPointClick?: (datum: Record<string, unknown>) => void;
  plotOverlay?: PlotOverlay;
  /** Makes these entries buttons that show their series alone. */
  isolate?: LegendIsolation;
  /** Entries after the series': what the marks over the plot are. */
  legendExtra?: ReactNode;
}) {
  const Plot = useChartPlot();
  const { resolvedTheme } = useTheme();
  const { palette } = chartLook(resolvedTheme === 'dark' ? 'dark' : 'light');
  return (
    <figure className="min-w-0">
      {children}
      <Suspense fallback={loading}>
        <Plot
          spec={spec}
          errorFallback={() => failed}
          onPointClick={onPointClick}
          plotOverlay={plotOverlay}
        />
      </Suspense>
      {legend.length || legendExtra ? (
        <figcaption className="text-foreground skin:gap-x-3.5 skin:text-muted-foreground flex flex-wrap gap-x-3 gap-y-1 pt-2 text-xs">
          {legend.map(({ id, title, color, dash, opacity }) => {
            // A series another entry hides keeps a readable name, struck through, and a faint
            // swatch. Rules and event layers are never hidden.
            const hidden =
              isolate !== undefined &&
              isolate.ids.has(id) &&
              isolate.selected !== null &&
              isolate.selected !== id;
            const entry = (
              <>
                <svg
                  aria-hidden
                  className={cn('skin:w-3 h-2 w-4 shrink-0', hidden && 'opacity-30')}
                  viewBox="0 0 16 8"
                >
                  <path
                    d="M0 4h16"
                    stroke={palette[color]}
                    opacity={opacity}
                    strokeWidth="2"
                    strokeDasharray={dash?.join(' ')}
                  />
                </svg>
                {/* Wraps at the spaces first, so a value such as 4.015/s stays whole on a phone. */}
                <span className={cn('[overflow-wrap:anywhere]', hidden && 'line-through')}>
                  {title}
                </span>
              </>
            );
            if (!isolate?.ids.has(id)) {
              return (
                <span key={id} className="inline-flex min-w-0 items-center gap-1.5">
                  {entry}
                </span>
              );
            }
            const alone = isolate.selected === id;
            return (
              <button
                key={id}
                type="button"
                aria-pressed={alone}
                title={alone ? 'Show every series' : 'Show this series alone'}
                onClick={() => isolate.toggle(id)}
                className={cn(
                  'inline-flex min-w-0 cursor-pointer items-center gap-1.5 rounded-[3px] border-0 bg-transparent p-0 text-left text-inherit',
                  focusRing
                )}
              >
                {entry}
              </button>
            );
          })}
          {legendExtra}
        </figcaption>
      ) : null}
    </figure>
  );
}
