import type { ReactNode } from 'react';
import { focusRing } from '../classes';
import { cn } from '../cn';
import {
  durationText,
  isErrorStatus,
  rowText,
  startParts,
  startText,
  uniqueKeys,
  type RawRow,
} from './spans';

const head = 'text-ink-mid border-edge border-b px-2 py-1.5 text-left text-[11px] font-medium';
const cell = 'border-hair border-b px-2 py-1.5 align-top';
/*
 * The columns follow the list's own width (its box is a size container), not the window's, so a
 * list beside an open trace and a list on a phone both keep the start, the name and the duration.
 * A narrow list shows a trace's errors or a span's error status and service under the name.
 */
/** Errors (traces) or Status (spans), from 32rem. */
const fromLg = 'hidden @lg:table-cell';
/** Spans (traces), from 36rem. */
const fromXl = 'hidden @xl:table-cell';
/** Kind (spans), from 42rem; the day of a start shows from there too. */
const from2xl = 'hidden @2xl:table-cell';
/** Services (traces) and Service (spans), from 48rem. */
const from3xl = 'hidden @3xl:table-cell';
const startWidth = 'w-[6.75rem] @2xl:w-[9.75rem]';
const durationWidth = 'w-[5.25rem] text-right @2xl:w-[5.75rem]';

/** The span list's head and cell classes and its columns' widths, for a list drawn like it. */
export const listClasses = {
  head,
  cell,
  fromLg,
  fromXl,
  from2xl,
  from3xl,
  startWidth,
  durationWidth,
};

/** The box a list sits in, which its columns measure. */
export const listBox = '@container border-edge overflow-hidden rounded-[8px] border';

/** A start: the day and the time in UTC; a narrow list shows the time of day only. */
export function StartCell({ start }: { start: string }) {
  const { day, time } = startParts(start);
  return (
    <td
      title={startText(start)}
      className={cn(cell, 'text-ink-mid whitespace-nowrap font-mono text-[11px] tabular-nums')}
    >
      {day ? <span className="@2xl:inline hidden">{day} </span> : null}
      {time}
    </td>
  );
}

/**
 * A row of a list that opens: the whole row opens it; its button is the focus, which takes focus
 * whichever cell is pressed (closing what it opened gives focus back to it).
 */
export function OpenRow({
  open,
  onOpen,
  children,
}: {
  open: boolean;
  onOpen: () => void;
  children: ReactNode;
}) {
  return (
    <tr
      onClick={(event) => {
        event.currentTarget.querySelector<HTMLButtonElement>('button[data-row]')?.focus();
        onOpen();
      }}
      className={cn(
        'hover:bg-fill-hover cursor-pointer',
        open && 'bg-fill-selected hover:bg-fill-selected'
      )}
    >
      {children}
    </tr>
  );
}

/**
 * The button that names a row and opens it, for the keyboard and screen readers. `row` is the key
 * what it opened keeps, by which it finds the button again.
 */
export function RowButton({
  open,
  row,
  label,
  onOpen,
  children,
}: {
  open: boolean;
  row: string;
  label: string;
  onOpen: () => void;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      data-row={row}
      aria-pressed={open}
      aria-label={label}
      onClick={(event) => {
        event.stopPropagation();
        event.currentTarget.focus();
        onOpen();
      }}
      className={cn(
        'text-ink block w-full min-w-0 cursor-pointer truncate border-0 bg-transparent p-0 text-left',
        focusRing
      )}
    >
      {children}
    </button>
  );
}

/**
 * One row per span: its start (UTC), service, name, kind, status and duration. With `onOpen` a row
 * opens (its trace, beside the list); without it the rows only read.
 */
export function SpanList({
  rows,
  openKey = null,
  onOpen,
}: {
  rows: readonly RawRow[];
  /** The row open beside the list (`row.id`), if it is one of these. */
  openKey?: string | null;
  onOpen?: (row: RawRow) => void;
}) {
  if (!rows.length) {
    return <p className="text-ink-mid m-0 px-2 py-3 text-[12px]">No spans match in this range.</p>;
  }
  const keys = uniqueKeys(rows.map(({ id }) => id));
  return (
    <table className="w-full table-fixed border-collapse text-[12px]">
      <caption className="sr-only">Spans</caption>
      <thead>
        <tr>
          <th scope="col" className={cn(head, startWidth)}>
            Start
          </th>
          <th scope="col" className={cn(head, from3xl, 'w-[22%]')}>
            Service
          </th>
          <th scope="col" className={head}>
            Span
          </th>
          <th scope="col" className={cn(head, from2xl, 'w-[5rem]')}>
            Kind
          </th>
          <th scope="col" className={cn(head, fromLg, 'w-[3.75rem]')}>
            Status
          </th>
          <th scope="col" className={cn(head, durationWidth)}>
            Duration
          </th>
        </tr>
      </thead>
      <tbody>
        {rows.map((row, index) => {
          const open = row.id === openKey;
          const name = rowText(row, 'span.name', 'SpanName');
          const service = rowText(row, 'service.name', 'ServiceName');
          const status = rowText(row, 'status', 'StatusCode');
          const duration = readNumber(row.fields.duration);
          const cells = (
            <>
              <StartCell start={rowText(row, 'timestamp', 'Timestamp')} />
              <td className={cn(cell, from3xl, 'text-ink-mid')}>
                <span className="block truncate" title={service}>
                  {service}
                </span>
              </td>
              <td className={cn(cell, 'min-w-0')}>
                {onOpen ? (
                  <RowButton
                    open={open}
                    row={row.id}
                    label={[name || 'Unnamed span', service].filter(Boolean).join(', ')}
                    onOpen={() => onOpen(row)}
                  >
                    <span className="block truncate font-medium" title={name}>
                      {name || '—'}
                    </span>
                  </RowButton>
                ) : (
                  <span className="block truncate font-medium" title={name}>
                    {name || (
                      <>
                        <span aria-hidden="true">—</span>
                        <span className="sr-only">Unnamed span</span>
                      </>
                    )}
                  </span>
                )}
                <span className="text-ink-mid @3xl:hidden block truncate text-[11px]">
                  {isErrorStatus(status) ? (
                    <span className="text-status @lg:hidden font-semibold">error · </span>
                  ) : null}
                  {service}
                </span>
              </td>
              <td className={cn(cell, from2xl, 'text-ink-mid')}>
                {rowText(row, 'kind', 'SpanKind')}
              </td>
              <td
                className={cn(
                  cell,
                  fromLg,
                  isErrorStatus(status) ? 'text-status font-semibold' : 'text-ink-mid'
                )}
              >
                {status}
              </td>
              <td className={cn(cell, 'whitespace-nowrap text-right tabular-nums')}>
                {Number.isFinite(duration) ? durationText(duration) : ''}
              </td>
            </>
          );
          return onOpen ? (
            <OpenRow key={keys[index]} open={open} onOpen={() => onOpen(row)}>
              {cells}
            </OpenRow>
          ) : (
            <tr key={keys[index]}>{cells}</tr>
          );
        })}
      </tbody>
    </table>
  );
}

function readNumber(value: unknown): number {
  return typeof value === 'number' ? value : Number(typeof value === 'string' ? value : NaN);
}
