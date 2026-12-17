import { Button } from '../../redesign/button';
import { useRetryCountdown } from '../useRetryCountdown';
import type { ExploreFailure } from '../../telemetry/explore-results';

/** Why a read gave nothing, with a retry once the server says one can succeed. Key it per failure. */
export function ExploreFailureNotice({
  failure,
  failedAt,
  onRetry,
  subject,
  holdIn = 0,
}: {
  failure: ExploreFailure;
  /** When the failure came (ms since epoch); its retry delay counts from then. */
  failedAt: number;
  onRetry?: () => void;
  /** For a read beside the main one (the service list): a one-line notice naming it. */
  subject?: string;
  /** Seconds left on a page-wide hold (Explore); Try Again waits for it too. */
  holdIn?: number;
}) {
  const left = Math.max(useRetryCountdown(failedAt, failure.retryIn), holdIn);
  const messages = [...new Set(failure.messages)];
  const retry = onRetry ? (
    <Button
      type="button"
      variant="outline"
      size="sm"
      className={subject ? 'h-7' : 'mt-3'}
      disabled={left > 0}
      onClick={onRetry}
    >
      {left > 0 ? `Try Again in ${left}s` : 'Try Again'}
    </Button>
  ) : null;
  if (subject) {
    return (
      <div
        role="alert"
        className="flex flex-wrap items-center gap-x-3 gap-y-1 rounded-md border px-3 py-2 text-xs"
      >
        <p className="min-w-0 flex-1">
          <span className="font-medium">{subject}</span>{' '}
          <span className="text-muted-foreground">{messages.join(' ')}</span>
        </p>
        {retry}
      </div>
    );
  }
  return (
    <div role="alert" className="rounded-md border px-4 py-6 text-center text-sm">
      {messages.map((message) => (
        <p key={message} className="text-muted-foreground mx-auto mt-1 max-w-xl text-xs">
          {message}
        </p>
      ))}
      {retry}
    </div>
  );
}
