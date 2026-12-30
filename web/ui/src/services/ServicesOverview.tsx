import type { ReactNode } from 'react';
import { AttentionTile } from './AttentionTile';
import { ROWS_READ } from './documents';
import type { ServiceRow } from './rows';
import { ServicesTable } from './ServicesTable';
import { INVENTORY_LOOKBACK_SECONDS, type SignalsWindow } from './signals';

/**
 * The Services list once it has rows: the services that need attention as tiles, worst first,
 * then the healthy ones in a table, and a line for each read that stopped at its limit.
 */
export function ServicesOverview({
  attention,
  healthy,
  linkFor,
  chartFor,
  sparkError,
  onRetrySparks,
  trafficTruncated,
  inventoryTruncated,
  signalsWindow,
  signalsTruncated = false,
}: {
  attention: readonly ServiceRow[];
  healthy: readonly ServiceRow[];
  /** Where a service's name and cells lead; without it the names are text. */
  linkFor?: (name: string) => string;
  /** A tile's error-rate chart, which the page draws. */
  chartFor: (row: ServiceRow) => ReactNode;
  sparkError: boolean;
  onRetrySparks: () => void;
  trafficTruncated: boolean;
  inventoryTruncated: boolean;
  /** When set, shows per-service signal counts and names the window they cover. */
  signalsWindow?: SignalsWindow;
  signalsTruncated?: boolean;
}) {
  const showSignalsTruncated =
    signalsTruncated &&
    signalsWindow !== undefined &&
    signalsWindow.sinceSeconds !== INVENTORY_LOOKBACK_SECONDS;
  return (
    <div className="flex flex-col gap-6">
      {attention.length ? (
        <section aria-labelledby="services-attention">
          <h2 id="services-attention" className="text-ink m-0 pb-2.5 text-[13px] font-medium">
            Needs attention
          </h2>
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3">
            {attention.map((row) => (
              <AttentionTile
                key={row.name}
                row={row}
                to={linkFor?.(row.name)}
                chart={chartFor(row)}
                sparkError={sparkError}
                onRetry={onRetrySparks}
                signalsWindow={signalsWindow}
                signalsTruncated={signalsTruncated}
              />
            ))}
          </div>
        </section>
      ) : null}
      {healthy.length ? (
        <section aria-labelledby="services-healthy">
          <h2 id="services-healthy" className="text-ink m-0 pb-1 text-[13px] font-medium">
            Healthy
          </h2>
          <ServicesTable
            rows={healthy}
            linkFor={linkFor}
            signalsWindow={signalsWindow}
            signalsTruncated={signalsTruncated}
          />
        </section>
      ) : null}
      {trafficTruncated ? (
        <p className="text-ink-mid m-0 text-[12px]">
          {`Requests, errors and p95 are shown for the ${ROWS_READ.toLocaleString('en-US')} busiest services in this range.`}
        </p>
      ) : null}
      {inventoryTruncated ? (
        <p className="text-ink-mid m-0 text-[12px]">
          {signalsWindow
            ? `Showing the first ${ROWS_READ.toLocaleString('en-US')} services by name in the last 7 days.`
            : `Showing the ${ROWS_READ.toLocaleString('en-US')} services with the most spans in the last 7 days.`}
        </p>
      ) : null}
      {showSignalsTruncated ? (
        <p className="text-ink-mid m-0 text-[12px]">
          {`Signal counts are shown for the first ${ROWS_READ.toLocaleString('en-US')} services by name in the ${signalsWindow.longLabel}.`}
        </p>
      ) : null}
    </div>
  );
}
