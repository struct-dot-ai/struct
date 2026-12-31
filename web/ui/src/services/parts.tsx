import { cn } from '../cn';
import { focusRing } from '../classes';
import { InfoMark } from '../redesign/InfoMark';
import { formatCount } from './format';
import { STATE_WORDS, type ServiceState } from './health';
import { signalEntries, type ServiceSignals, type SignalsWindow } from './signals';

/** One point of a series over the page's range: when, and its value or a gap. */
export type RangePoint = { at: number; value: number | null };

/**
 * A state's dot: red is the only colour of status, so Firing is a red dot, Recovering a red ring,
 * Can't run an ink ring, No data a faint ring and OK a grey dot.
 */
const DOT: Record<ServiceState, string> = {
  firing: 'bg-status',
  recovering: 'ring-1 ring-inset ring-status',
  cantrun: 'ring-1 ring-inset ring-ink',
  nodata: 'ring-1 ring-inset ring-ink-muted',
  ok: 'bg-dot',
};

/** The state's dot, its word and how long: "● Firing 38 min". */
export function StateMark({
  state,
  note,
  className,
}: {
  state: ServiceState;
  note?: string;
  className?: string;
}) {
  const strong = state === 'firing' || state === 'recovering' || state === 'cantrun';
  return (
    <span
      className={cn('inline-flex items-baseline gap-1.5 whitespace-nowrap text-[12px]', className)}
    >
      <span
        aria-hidden="true"
        className={cn('size-[7px] flex-none self-center rounded-full', DOT[state])}
      />
      <span className={strong ? 'text-ink font-medium' : 'text-ink-mid'}>{STATE_WORDS[state]}</span>
      {note ? <span className="text-ink-mid tabular-nums">{note}</span> : null}
    </span>
  );
}

/**
 * A small line of a series over the page's range, drawn without axes. Empty steps are joined over:
 * a metric sent every few minutes leaves most of a short range's steps empty.
 */
export function Sparkline({
  points,
  label,
  from,
  to,
  status = false,
  className,
}: {
  points: readonly RangePoint[];
  label: string;
  from: number;
  to: number;
  status?: boolean;
  className?: string;
}) {
  const width = 120;
  const height = 24;
  const values = points.flatMap(({ value }) => (value === null ? [] : [value]));
  const top = Math.max(...values, 0) * 1.15 || 1;
  const span = Math.max(1, to - from);
  let path = '';
  for (const { at, value } of points) {
    if (value === null) {
      continue;
    }
    const x = ((at - from) / span) * width;
    const y = height - 1 - (Math.min(value, top) / top) * (height - 2);
    path += `${path ? 'L' : 'M'}${x.toFixed(1)} ${y.toFixed(1)} `;
  }
  return (
    <svg
      role="img"
      aria-label={label}
      viewBox={`0 0 ${width} ${height}`}
      preserveAspectRatio="none"
      className={cn('block h-6 w-full overflow-visible', className)}
    >
      {path ? (
        <path
          d={path}
          fill="none"
          strokeWidth="1.25"
          vectorEffect="non-scaling-stroke"
          className={status ? 'stroke-status' : 'stroke-ink-muted'}
        />
      ) : null}
    </svg>
  );
}

/** A small underlined text button: Try again, Refresh. */
export function TextButton({ children, onClick }: { children: string; onClick: () => void }) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={cn(
        'text-ink cursor-pointer rounded-[4px] border-0 bg-transparent p-0 text-[12px] underline',
        focusRing
      )}
    >
      {children}
    </button>
  );
}

/** A service's active signals with compact record counts; unavailable if omitted by truncation. */
export function SignalChips({
  signals,
  truncated = false,
}: {
  signals: ServiceSignals | undefined;
  truncated?: boolean;
}) {
  const entries = signalEntries(signals);
  if (!entries.length) {
    return truncated ? <span className="text-ink-mid">Unavailable</span> : '–';
  }
  return (
    <span className="inline-flex flex-wrap items-center gap-1">
      {entries.map(({ key, label, count }) => (
        <span
          key={key}
          className="border-edge bg-fill-code inline-flex items-baseline gap-1 whitespace-nowrap rounded-[4px] border px-1.5 py-0.5 text-[11px] leading-none"
        >
          <span className="text-ink-sec">{label}</span>
          <span className="text-ink-mid tabular-nums">{formatCount(count)}</span>
        </span>
      ))}
    </span>
  );
}

/** Explains the signal-count window and the endpoint's forward-timestamp allowance. */
export function SignalsInfo({ window }: { window: SignalsWindow }) {
  const skew =
    'Trace and log counts include records timestamped up to 1 day ahead for clock skew; metric counts have no upper timestamp bound.';
  return (
    <InfoMark label="About signal counts">
      {window.matchesRange
        ? `Counts come from GET /api/telemetry/services starting ${window.longLabel.replace(/^last /, '')} ago. ${skew}`
        : `Counts cover the last 7 days because GET /api/telemetry/services does not support fixed ranges or ranges under 1 minute. ${skew}`}
    </InfoMark>
  );
}

/** A table's head and rows, sized by the same grid columns. */
export const headCell =
  'text-ink-mid px-2 py-1.5 text-left text-[11px] font-normal whitespace-nowrap';
export const bodyCell = 'text-ink border-hair border-t px-2 py-2 text-[12px]';
export const numberCell = 'text-right tabular-nums';
