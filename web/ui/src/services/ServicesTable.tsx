import { Link } from 'react-router-dom';
import { CellLink } from '../CellLink';
import { focusRing } from '../classes';
import { cn } from '../cn';
import { formatMs, formatPercent, formatRate } from './format';
import { bodyCell, headCell, numberCell } from './parts';
import type { ServiceRow } from './rows';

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
 * The healthy services: requests, errors and p95. With `linkFor`, every cell opens the service
 * at the address it gives, which keeps the page's range; without it the names are text.
 */
export function ServicesTable({
  rows,
  linkFor,
}: {
  rows: readonly ServiceRow[];
  linkFor?: (name: string) => string;
}) {
  return (
    <div className="overflow-x-auto">
      <table className="w-full min-w-[510px] table-fixed border-collapse">
        <colgroup>
          <col />
          <col className="w-[110px]" />
          <col className="w-[110px]" />
          <col className="w-[110px]" />
        </colgroup>
        <thead>
          <tr>
            <th className={headCell}>Service</th>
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
