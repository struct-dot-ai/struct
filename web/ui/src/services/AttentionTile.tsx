import type { ReactNode } from 'react';
import { Link } from 'react-router-dom';
import { focusRing } from '../classes';
import { cn } from '../cn';
import { SignalChips, SignalsInfo, StateMark, TextButton } from './parts';
import { trafficLine, type ServiceRow } from './rows';
import { signalsSummary, type SignalsWindow } from './signals';

/**
 * A service that needs attention: its name (a link to `to`, when there is one), its state, its
 * error rate over the range (`chart`, which the page draws), its worst monitor and its traffic.
 */
export function AttentionTile({
  row,
  to,
  chart,
  sparkError,
  onRetry,
  signalsWindow,
  signalsTruncated = false,
}: {
  row: ServiceRow;
  to?: string;
  chart: ReactNode;
  sparkError: boolean;
  /** Reads the error rates of every tile again: they share one read. */
  onRetry: () => void;
  signalsWindow?: SignalsWindow;
  signalsTruncated?: boolean;
}) {
  const monitor = row.monitors[0];
  return (
    <article
      aria-label={row.name}
      className="border-edge bg-sheet flex min-w-0 flex-col gap-2 rounded-[8px] border p-3"
    >
      <div className="flex min-w-0 flex-wrap items-baseline justify-between gap-x-3 gap-y-1">
        {to ? (
          <Link
            to={to}
            className={cn('text-ink truncate text-[13px] font-medium hover:underline', focusRing)}
          >
            {row.name}
          </Link>
        ) : (
          <span className="text-ink truncate text-[13px] font-medium">{row.name}</span>
        )}
        <StateMark state={row.state} note={monitor?.note} />
      </div>
      {sparkError ? (
        <p className="text-ink-mid m-0 flex h-[64px] items-center gap-3 text-[11px]">
          <span>Could not read the error rate</span>
          <TextButton onClick={onRetry}>Try again</TextButton>
        </p>
      ) : (
        chart
      )}
      <div className="text-ink-mid flex min-w-0 flex-wrap items-baseline justify-between gap-x-3 text-[11px]">
        <span className="truncate">{monitor?.name}</span>
        <span className="whitespace-nowrap tabular-nums">{trafficLine(row.traffic)}</span>
      </div>
      {signalsWindow ? (
        <div
          title={signalsSummary(row.signals, signalsWindow, signalsTruncated)}
          className="border-hair flex min-w-0 flex-wrap items-center justify-between gap-x-3 gap-y-1 border-t pt-2 text-[11px]"
        >
          <SignalChips signals={row.signals} truncated={signalsTruncated} />
          <span className="text-ink-mid inline-flex items-center gap-1 whitespace-nowrap">
            {signalsWindow.shortLabel}
            <SignalsInfo window={signalsWindow} />
          </span>
        </div>
      ) : null}
    </article>
  );
}
