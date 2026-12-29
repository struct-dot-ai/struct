import { Link } from 'react-router-dom';
import { CellLink } from '../CellLink';
import { focusRing } from '../classes';
import { cn } from '../cn';
import { InfoMark } from '../redesign/InfoMark';
import { formatMs, formatPercent, formatRate } from './format';
import { bodyCell, headCell, numberCell, SignalChips } from './parts';
import type { ServiceRow } from './rows';
import { signalsSummary, type SignalsWindow } from './signals';

/** A number and its unit; a dash stands alone. */
function Amount({ text, unit }: { text: string; unit: string }) {
  if (text === '–') {
    return text;
  }
  return (
    <>
      {text}
      <span className="text-ink-mid">{unit}</span>
    </>
  );
}

/**
 * The healthy services: requests, errors and p95, and signal counts when `signalsWindow` is given.
 * With `linkFor`, every cell opens the service at the address it gives, which keeps the page's
 * range; without it the names are text.
 */
export function ServicesTable({
  rows,
  linkFor,
  signalsWindow,
  signalsTruncated = false,
}: {
  rows: readonly ServiceRow[];
  linkFor?: (name: string) => string;
  signalsWindow?: SignalsWindow;
  signalsTruncated?: boolean;
}) {
  return (
    <div className="overflow-x-auto">
      <table
        className={cn(
          'w-full table-fixed border-collapse',
          signalsWindow ? 'min-w-[780px]' : 'min-w-[510px]'
        )}
      >
        <colgroup>
          <col />
          {signalsWindow ? <col className="w-[300px]" /> : null}
          <col className="w-[110px]" />
          <col className="w-[110px]" />
          <col className="w-[110px]" />
        </colgroup>
        <thead>
          <tr>
            <th className={headCell}>Service</th>
            {signalsWindow ? (
              <th className={headCell}>
                <span className="inline-flex items-center gap-1">
                  {`Signals (${signalsWindow.shortLabel})`}
                  {!signalsWindow.matchesRange ? (
                    <InfoMark label="About signal counts">
                      Signal record counts cover the last 7 days. Fixed time ranges and ranges under
                      1 minute are not supported by the services endpoint.
                    </InfoMark>
                  ) : null}
                </span>
              </th>
            ) : null}
            <th className={cn(headCell, 'text-right')}>Requests</th>
            <th className={cn(headCell, 'text-right')}>Errors</th>
            <th className={cn(headCell, 'text-right')}>p95</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => {
            const to = linkFor?.(row.name);
            const cellLink = to ? <CellLink to={to} /> : null;
            return (
              <tr key={row.name} className="hover:bg-fill-hover">
                <td className={cn(bodyCell, 'relative truncate')}>
                  {to ? (
                    <Link
                      to={to}
                      className={cn('text-ink after:absolute after:inset-0', focusRing)}
                    >
                      {row.name}
                    </Link>
                  ) : (
                    row.name
                  )}
                </td>
                {signalsWindow ? (
                  <td
                    className={cn(bodyCell, 'relative')}
                    title={signalsSummary(row.signals, signalsWindow, signalsTruncated)}
                  >
                    {cellLink}
                    <SignalChips signals={row.signals} truncated={signalsTruncated} />
                  </td>
                ) : null}
                <td className={cn(bodyCell, numberCell, 'relative')}>
                  {cellLink}
                  <Amount text={formatRate(row.traffic?.requests)} unit=" /s" />
                </td>
                <td className={cn(bodyCell, numberCell, 'relative')}>
                  {cellLink}
                  <Amount text={formatPercent(row.traffic?.errorRate)} unit="%" />
                </td>
                <td className={cn(bodyCell, numberCell, 'relative')}>
                  {cellLink}
                  {formatMs(row.traffic?.p95)}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}
