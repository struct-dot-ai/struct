import { outlinedButton } from '../redesign/classes';
import { useRetryCountdown } from './useRetryCountdown';
import type { ExploreFailure } from '../telemetry/explore-results';
import { cn } from '../cn';

/** The design's short title for a refusal Struct names by its status. */
function refusalTitle(failure: ExploreFailure): string | null {
  if (failure.status === 429) {
    return 'Out of requests.';
  }
  return failure.status === 503 ? 'Struct is busy.' : null;
}

/**
 * A read Struct refused or could not run: the server's own words,
 * with Try again once its delay has passed. Key it per failure so the countdown restarts.
 */
export function RefusalNotice({
  failure,
  failedAt,
  onRetry,
  holdIn = 0,
  subject,
  className,
}: {
  failure: ExploreFailure;
  /** When it came (ms); the delay counts from then. */
  failedAt: number;
  onRetry?: () => void;
  /** Seconds another refusal holds every read (`ExploreDraft.retryIn`): Try again waits for both. */
  holdIn?: number;
  /** For a read beside the main one: what did not load. */
  subject?: string;
  className?: string;
}) {
  const left = Math.max(useRetryCountdown(failedAt, failure.retryIn), holdIn);
  const title = subject ?? refusalTitle(failure);
  return (
    <div
      role="alert"
      className={cn(
        'border-edge flex flex-wrap items-center gap-x-3 gap-y-2 rounded-[8px] border px-3.5 py-2.5 text-[12px] leading-[1.45]',
        className
      )}
    >
      <p className="m-0 min-w-0 flex-1">
        {title ? <span className="text-ink font-medium">{title} </span> : null}
        <span className="text-ink-mid">{[...new Set(failure.messages)].join(' ')}</span>
      </p>
      {onRetry ? (
        <button type="button" className={outlinedButton} disabled={left > 0} onClick={onRetry}>
          {left > 0 ? `Try again in ${left} s` : 'Try again'}
        </button>
      ) : null}
    </div>
  );
}
