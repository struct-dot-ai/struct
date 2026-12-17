import { useRef, useState } from 'react';
import { X } from 'lucide-react';
import { Button } from '../../redesign/button';
import { Dialog, DialogContent, DialogDescription, DialogTitle } from '../../redesign/dialog';
import { useIsMobile } from '../../redesign/responsive';
import { logColumns, traceColumns } from '../../telemetry/explore-document';
import { formatExploreValue, type RawRow } from '../../telemetry/explore-results';

const cell = 'border-border border-b px-3 py-1.5 align-top';
const tablePreviewLimit = 240;

function label(field: string) {
  return [...logColumns, ...traceColumns].find(([name]) => field === name)?.[1] ?? field;
}

function display(field: string, value: unknown) {
  const { text, originalLength } = formatExploreValue(value);
  if (field === 'timestamp') {
    const time = /^(\d{4}-\d\d-\d\d)T(\d\d:\d\d:\d\d(?:\.\d{1,9})?)Z$/.exec(text);
    if (time) {
      return { text: `${time[1]} ${time[2]} UTC`, originalLength };
    }
  }
  return { text, originalLength };
}

function RowFields({ row }: { row: RawRow }) {
  return (
    <dl className="divide-border divide-y text-xs">
      {Object.entries(row.fields).map(([field, value]) => {
        const { text, originalLength } = display(field, value);
        return (
          <div key={field} className="space-y-0.5 py-2">
            <dt className="text-muted-foreground break-all font-medium">{field}</dt>
            <dd className="whitespace-pre-wrap break-all font-mono">{text}</dd>
            {originalLength !== undefined ? (
              <dd className="text-muted-foreground">
                The server returned the first {Array.from(text).length.toLocaleString()} of{' '}
                {originalLength.toLocaleString()} characters.
              </dd>
            ) : null}
          </div>
        );
      })}
    </dl>
  );
}

export function RawRowsView({
  rows,
  isLogs,
  projection,
  onRowSelect,
  rowDetail,
}: {
  rows: RawRow[];
  isLogs: boolean;
  projection: string[] | null;
  onRowSelect?: (row: RawRow | null) => void;
  /** More about the opened row, shown under its fields. */
  rowDetail?: React.ReactNode;
}) {
  const isMobile = useIsMobile();
  const trigger = useRef<HTMLButtonElement | null>(null);
  const [selected, setSelectedRow] = useState<RawRow | null>(null);
  const setSelected = (row: RawRow | null) => {
    setSelectedRow(row);
    onRowSelect?.(row);
  };
  if (!rows.length) {
    return <p className="text-muted-foreground text-sm">No rows in this window.</p>;
  }
  const fields = [...new Set(projection ?? rows.flatMap(({ fields }) => Object.keys(fields)))];
  const title = isLogs ? 'Log details' : 'Row details';
  const occurrences = new Map<string, number>();
  const rowKeys = rows.map(({ id }) => {
    const occurrence = (occurrences.get(id) ?? 0) + 1;
    occurrences.set(id, occurrence);
    return JSON.stringify([id, occurrence]);
  });
  const close = () => {
    setSelected(null);
    trigger.current?.focus();
  };
  return (
    <div className="flex min-w-0 flex-col gap-3 md:flex-row">
      <div className="min-w-0 flex-1 overflow-x-auto">
        <table className="w-full text-left text-xs">
          <caption className="sr-only">{isLogs ? 'Query log rows' : 'Query rows'}</caption>
          <thead className="text-muted-foreground">
            <tr>
              <th scope="col" className={cell}>
                Details
              </th>
              {fields.map((field) => (
                <th scope="col" key={field} className={cell}>
                  {label(field)}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {rows.map((row, index) => (
              <tr className={row === selected ? 'bg-muted' : undefined} key={rowKeys[index]}>
                <td className={cell}>
                  <Button
                    size="sm"
                    variant="ghost"
                    className="h-6 px-1.5 text-xs"
                    aria-label={`Open ${isLogs ? 'log' : 'row'} ${index + 1}`}
                    onClick={(event) => {
                      trigger.current = event.currentTarget;
                      setSelected(row);
                    }}
                  >
                    Open
                  </Button>
                </td>
                {fields.map((field) => {
                  const { text } = display(field, row.fields[field]);
                  return (
                    <td key={field} className={cell}>
                      <span
                        className={`block truncate font-mono ${field === 'body' ? 'min-w-56 max-w-md' : 'max-w-52'}`}
                      >
                        {text.length > tablePreviewLimit
                          ? `${text.slice(0, tablePreviewLimit)}…`
                          : text}
                      </span>
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {isMobile ? (
        <Dialog
          open={selected !== null}
          onOpenChange={(open) => {
            if (!open) {
              setSelected(null);
            }
          }}
        >
          <DialogContent
            className="max-h-[85dvh] overflow-y-auto"
            onCloseAutoFocus={(event) => {
              if (trigger.current?.isConnected) {
                event.preventDefault();
                trigger.current.focus();
              }
            }}
          >
            <DialogTitle>{title}</DialogTitle>
            <DialogDescription>Fields returned by this query.</DialogDescription>
            {selected ? <RowFields row={selected} /> : null}
            {selected ? rowDetail : null}
          </DialogContent>
        </Dialog>
      ) : null}
      {!isMobile && selected ? (
        <aside
          aria-label={title}
          className={`border-border min-w-0 rounded-md border px-3 py-2 md:shrink-0 ${rowDetail ? 'md:w-96' : 'md:w-72'}`}
        >
          <div className="flex items-center justify-between gap-2">
            <h3 className="text-sm font-semibold">{title}</h3>
            <Button
              type="button"
              variant="ghost"
              size="icon"
              className="size-7"
              aria-label={`Close ${title.toLowerCase()}`}
              onClick={close}
            >
              <X aria-hidden className="size-4" />
            </Button>
          </div>
          <RowFields row={selected} />
          {rowDetail}
        </aside>
      ) : null}
    </div>
  );
}
