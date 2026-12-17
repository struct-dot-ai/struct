import { cn } from '../../cn';
import { RUN_SLOTS, SLOT, runsLabel, type RunSlot } from './check-runs';

const FILL: Record<RunSlot, string> = {
  failed: 'fill-status',
  passed: 'fill-bar',
  none: 'fill-track',
};

const SAYS: Record<RunSlot, string> = {
  failed: 'a run failed',
  passed: 'every run passed',
  none: 'no run',
};

function clock(at: number): string {
  return new Date(at).toISOString().slice(11, 16);
}

/**
 * A check's last 24 hours as 48 half-hour bars: red where a run failed, grey where
 * every run passed, a faint track where none was made. Each bar names its half-hour in UTC.
 */
export function RunStrip({
  slots,
  start,
  loading = false,
  className,
}: {
  slots: readonly RunSlot[] | undefined;
  start: number;
  /** The runs are still being read: a quiet placeholder, never "no run". */
  loading?: boolean;
  className?: string;
}) {
  if (loading) {
    return (
      <span
        aria-busy="true"
        aria-label="Reading the last 24 hours"
        className={cn('bg-track block h-3.5 w-full animate-pulse rounded-[2px]', className)}
      />
    );
  }
  if (!slots) {
    return (
      <span className={cn('text-ink-mid block text-[11px]', className)} title="Not read">
        —
      </span>
    );
  }
  return (
    <svg
      viewBox={`0 0 ${RUN_SLOTS * 5} 14`}
      preserveAspectRatio="none"
      role="img"
      aria-label={runsLabel(slots)}
      className={cn('block h-3.5 w-full', className)}
    >
      {slots.map((slot, index) => {
        const from = start + index * SLOT;
        return (
          <rect key={from} x={index * 5} y={0} width={4} height={14} className={FILL[slot]}>
            <title>{`${clock(from)}–${clock(from + SLOT)} UTC: ${SAYS[slot]}`}</title>
          </rect>
        );
      })}
    </svg>
  );
}
