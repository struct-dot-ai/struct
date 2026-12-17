import { listClasses, OpenRow, RowButton, StartCell } from '../SpanList';
import type { TraceSummary } from '../../telemetry/explore-results';
import { cn } from '../../cn';
import { durationText } from './traces-documents';

/** The trace list draws like the span list. */
const { head, cell, fromLg, fromXl, from3xl, startWidth, durationWidth } = listClasses;

/**
 * Traces mode: one row per trace with a matching span: its start (UTC), root operation
 * and service, duration, span count, services and errors. A row opens the trace beside the list.
 */
export function TraceList({
  traces,
  openId,
  onOpen,
}: {
  traces: readonly TraceSummary[];
  /** The trace open beside the list, if it is one of these. */
  openId: string | null;
  onOpen: (trace: TraceSummary) => void;
}) {
  if (!traces.length) {
    return <p className="text-ink-mid m-0 px-2 py-3 text-[12px]">No traces match in this range.</p>;
  }
  return (
    <table className="w-full table-fixed border-collapse text-[12px]">
      <caption className="sr-only">Traces</caption>
      <thead>
        <tr>
          <th scope="col" className={cn(head, startWidth)}>
            Start
          </th>
          <th scope="col" className={head}>
            Root
          </th>
          <th scope="col" className={cn(head, durationWidth)}>
            Duration
          </th>
          <th scope="col" className={cn(head, fromXl, 'w-[3.5rem] text-right')}>
            Spans
          </th>
          <th scope="col" className={cn(head, from3xl, 'w-[28%]')}>
            Services
          </th>
          <th scope="col" className={cn(head, fromLg, 'w-[3.5rem] text-right')}>
            Errors
          </th>
        </tr>
      </thead>
      <tbody>
        {traces.map((trace) => {
          const open = trace.traceId === openId;
          const select = () => onOpen(trace);
          return (
            <OpenRow key={trace.traceId} open={open} onOpen={select}>
              <StartCell start={trace.start} />
              <td className={cn(cell, 'min-w-0')}>
                <RowButton
                  open={open}
                  row={trace.traceId}
                  label={[trace.rootName || 'Unnamed trace', trace.rootService]
                    .filter(Boolean)
                    .join(', ')}
                  onOpen={select}
                >
                  <span className="block truncate font-medium" title={trace.rootName}>
                    {trace.rootName || '—'}
                  </span>
                </RowButton>
                <span className="text-ink-mid block truncate text-[11px]">
                  {trace.errors > 0 ? (
                    <span className="text-status @lg:hidden font-semibold">
                      {trace.errors.toLocaleString('en-US')} error{trace.errors === 1 ? '' : 's'}{' '}
                      ·{' '}
                    </span>
                  ) : null}
                  {trace.rootService}
                  {trace.hasRoot ? '' : ' · root not in range'}
                </span>
              </td>
              <td className={cn(cell, 'whitespace-nowrap text-right tabular-nums')}>
                {durationText(trace.duration)}
              </td>
              <td className={cn(cell, fromXl, 'text-right tabular-nums')}>
                {trace.spans.toLocaleString('en-US')}
              </td>
              <td className={cn(cell, from3xl, 'text-ink-mid')}>
                <span className="block truncate" title={trace.services.join(', ')}>
                  {trace.services.join(', ')}
                </span>
              </td>
              <td
                className={cn(
                  cell,
                  fromLg,
                  'text-right tabular-nums',
                  trace.errors > 0 ? 'text-status font-semibold' : 'text-ink-mid'
                )}
              >
                {trace.errors.toLocaleString('en-US')}
              </td>
            </OpenRow>
          );
        })}
      </tbody>
    </table>
  );
}
