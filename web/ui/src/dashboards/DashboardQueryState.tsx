import { Button } from '../redesign/button';
import { observationStatuses } from '../observations/status';
import { dashboardQueryErrorMessage } from './dashboard-read';

export function DashboardQueryEmpty({ text }: { text?: string | null }) {
  const { icon: Icon, color } = observationStatuses.no_data_yet;
  return (
    <div className="flex items-start gap-2">
      <Icon aria-hidden="true" className={`mt-0.5 size-4 shrink-0 ${color}`} />
      <div className="min-w-0 break-words">
        <p className="text-foreground font-medium">No data in this range</p>
        {text ? <p>{text}</p> : null}
      </div>
    </div>
  );
}

export function DashboardQueryError({
  error,
  onRetry,
  title = 'Query failed',
}: {
  error?: unknown;
  onRetry?: () => void;
  title?: string;
}) {
  const { icon: Icon, color } = observationStatuses.unhealthy;
  return (
    <div className="space-y-2">
      <div role="alert" className="flex items-start gap-2">
        <Icon aria-hidden="true" className={`mt-0.5 size-4 shrink-0 ${color}`} />
        <div className="min-w-0 break-words">
          <p className="text-foreground font-medium">{title}</p>
          <p>{dashboardQueryErrorMessage(error)}</p>
        </div>
      </div>
      {onRetry ? (
        <Button size="sm" variant="outline" onClick={onRetry}>
          Try again
        </Button>
      ) : null}
    </div>
  );
}
