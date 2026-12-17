import type { ReactNode } from 'react';
import { CircleAlert, LoaderCircle } from 'lucide-react';
import { cn } from '../cn';
import { outlinedButton } from './classes';

/** Where a state stands: a whole page, a pane of a page, or one panel (a dashboard panel). */
export type StateSize = 'page' | 'pane' | 'panel';

const frame: Record<StateSize, string> = {
  page: 'min-h-[240px] py-16 text-[12px]',
  pane: 'min-h-[160px] py-10 text-[12px]',
  panel: 'h-full min-h-[96px] py-4 text-[11px]',
};

const stateClass = 'flex w-full flex-col items-center justify-center gap-3 px-4 text-center';

export type EmptyStateProps = {
  /** A few words: "No dashboards". No helper sentence. */
  title: ReactNode;
  /** One way forward, when there is one (a "New dashboard" button). */
  action?: ReactNode;
  size?: StateSize;
  className?: string;
};

/** What a page, pane or panel shows when it has nothing to show. */
export function EmptyState({ title, action, size = 'page', className }: EmptyStateProps) {
  return (
    <div data-slot="empty-state" className={cn(stateClass, frame[size], className)}>
      <p className="text-ink-mid m-0">{title}</p>
      {action}
    </div>
  );
}

export type LoadingStateProps = {
  size?: StateSize;
  /** Draws this many placeholder rows in the list's rhythm instead of a spinner. */
  rows?: number;
  /** Read by screen readers. */
  label?: string;
  className?: string;
};

const rowWidths = ['w-2/5', 'w-1/3', 'w-1/2', 'w-1/4', 'w-2/5', 'w-1/3'];

/** What a page, pane or panel shows while it loads: a quiet spinner, or placeholder rows. */
export function LoadingState({
  size = 'page',
  rows,
  label = 'Loading',
  className,
}: LoadingStateProps) {
  if (rows !== undefined && rows > 0) {
    return (
      <div
        role="status"
        aria-live="polite"
        data-slot="loading-state"
        className={cn('flex w-full flex-col', className)}
      >
        <span className="sr-only">{label}</span>
        {Array.from({ length: rows }, (_, index) => (
          <div
            key={index}
            aria-hidden="true"
            className="border-hair flex items-center gap-6 border-t px-4 py-[13px] first:border-t-0"
          >
            <span
              className={cn(
                'bg-fill-selected h-2.5 animate-pulse rounded-[3px]',
                rowWidths[index % rowWidths.length]
              )}
            />
            <span className="bg-fill-hover ml-auto h-2.5 w-16 animate-pulse rounded-[3px]" />
          </div>
        ))}
      </div>
    );
  }
  return (
    <div
      role="status"
      aria-live="polite"
      data-slot="loading-state"
      className={cn(stateClass, frame[size], className)}
    >
      <LoaderCircle aria-hidden="true" className="text-ink-muted size-4 animate-spin" />
      <span className="sr-only">{label}</span>
    </div>
  );
}

export type ErrorStateProps = {
  /** Nothing renders unless this is set: pass the query's error, or `true`. */
  error: unknown;
  /** A few words: "Could not load dashboards". */
  title?: ReactNode;
  /** The reason, when it helps the person (not a stack trace). */
  detail?: ReactNode;
  /** Offers "Try again" when a retry exists. */
  onRetry?: () => void;
  retrying?: boolean;
  size?: StateSize;
  className?: string;
};

/** What a page, pane or panel shows when loading failed. It shows only when there is an error. */
export function ErrorState({
  error,
  title = 'Could not load',
  detail,
  onRetry,
  retrying = false,
  size = 'page',
  className,
}: ErrorStateProps) {
  if (!error) {
    return null;
  }
  return (
    <div role="alert" data-slot="error-state" className={cn(stateClass, frame[size], className)}>
      <p className="text-ink m-0 inline-flex items-center gap-2">
        <CircleAlert aria-hidden="true" className="text-status size-3.5 flex-none" />
        {title}
      </p>
      {detail ? <p className="text-ink-mid m-0 max-w-[420px] text-[11px]">{detail}</p> : null}
      {onRetry ? (
        <button
          type="button"
          onClick={onRetry}
          disabled={retrying}
          aria-busy={retrying || undefined}
          className={cn(outlinedButton, size === 'panel' ? 'h-6 px-2.5' : 'h-7 px-3')}
        >
          Try again
        </button>
      ) : null}
    </div>
  );
}
