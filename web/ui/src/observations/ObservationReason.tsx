import { utcText } from './observationDetail';
import type { ObservationReasonText } from './observationDetail';
import type { ObservationHealthIssue } from './source';

// Three columns from `sm`; below it each report stacks, its code and time labelled in place.
const grid = 'grid gap-1 sm:grid-cols-[minmax(0,1fr)_160px_96px] sm:gap-4';

/**
 * Why one observation shows what it shows, what to do about it, and the reports the SDK sent.
 * It reads as a status, so a screen reader hears it.
 */
export function ObservationReason({
  text,
  reports,
}: {
  text: ObservationReasonText;
  reports: readonly ObservationHealthIssue[];
}) {
  return (
    <div role="status" className="border-edge grid gap-3 rounded-[8px] border px-4 py-3.5">
      <p className="text-ink m-0 text-[12px] font-medium">{text.reason}</p>
      {text.todo ? (
        <div className="grid grid-cols-[minmax(0,96px)_minmax(0,1fr)] gap-4 text-[12px]">
          <span className="text-ink-mid">What to do</span>
          <span className="text-ink-sec">{text.todo}</span>
        </div>
      ) : null}
      {reports.length > 0 ? (
        <div className="grid text-[12px]">
          <div
            aria-hidden="true"
            className={`${grid} text-ink-mid border-hair hidden border-b pb-2 text-[11px] sm:grid`}
          >
            <span>Report from the SDK</span>
            <span>Code</span>
            <span>Last seen</span>
          </div>
          {reports.map((report) => (
            <div
              key={JSON.stringify([report.streamId, report.conditionKey])}
              className={`${grid} border-hair text-ink-sec border-b py-2 last:border-b-0`}
            >
              <span className="wrap-anywhere">
                <span className="sr-only">Report from the SDK: </span>
                {report.reason}
                {report.detail ? <span className="mt-1 block">{report.detail}</span> : null}
              </span>
              <span className="wrap-anywhere">
                <span className="text-ink-mid sm:sr-only">Code </span>
                <span className="text-ink font-mono text-[11px]">{report.code ?? '–'}</span>
                {report.detailCode ? (
                  <span className="mt-1 block font-mono text-[11px]">{report.detailCode}</span>
                ) : null}
              </span>
              <span className="tabular-nums">
                <span className="text-ink-mid sm:sr-only">Last seen </span>
                {utcText(report.lastSeenAt)}
              </span>
            </div>
          ))}
        </div>
      ) : null}
    </div>
  );
}
