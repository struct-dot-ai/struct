import { Link, useLocation } from 'react-router-dom';
import { CellLink } from '../CellLink';
import { InfoMark } from '../redesign/InfoMark';
import { formatUtcTime } from '../redesign/timeWords';
import { Tooltip, TooltipContent, TooltipTrigger } from '../redesign/tooltip';
import { useMinuteClock } from '../redesign/useMinuteClock';
import { cn } from '../cn';
import { listReturnState, observationLink } from './listLink';
import { stateText } from './observationState';
import { StateDot } from './StateDot';
import type { CodePoint } from './codePoint';
import type { ListItem } from './listFilters';
import type { ObservationListRow } from './source';

const compact = new Intl.NumberFormat('en-US', { notation: 'compact', maximumFractionDigits: 1 });
const full = new Intl.NumberFormat('en-US');
const plural = (count: number, word: string) =>
  `${full.format(count)} ${word}${count === 1 ? '' : 's'}`;

const head = 'text-ink-mid px-2 py-[9px] text-left text-[11px] font-normal';
const cell = 'px-2 py-[9px] align-baseline';

/**
 * Columns by the table's own width (its box is a CSS container), not the window's, so the filters
 * pane beside it never squeezes the name: the name and the 24 h (or Matched) column always show;
 * Service joins at 480 px, Code point at 720 px and, on Previews, Ends at 960 px. Each column that
 * is not shown moves under the ID instead: service and environment, the function and its hook
 * point, and when the preview ends.
 */
const show = {
  service: 'hidden @min-[480px]:table-cell',
  code: 'hidden @min-[720px]:table-cell',
  ends: 'hidden @min-[960px]:table-cell',
};
const under = {
  service: '@min-[480px]:hidden',
  code: '@min-[720px]:hidden',
  ends: '@min-[960px]:hidden',
};

/** Events and spans in the last 24 hours: "—" when unknown, so it never reads as zero. */
function Volume({ volume }: { volume: ObservationListRow['volume24h'] }) {
  if (!volume) {
    return <span className="text-ink-mid">—</span>;
  }
  const total = volume.events + volume.spans;
  const words = `${plural(volume.events, 'event')}, ${plural(volume.spans, 'span')}`;
  return (
    // Above the cell's link, so hovering the count shows both counts.
    <span title={words} className={cn('relative z-10', total ? 'text-ink' : 'text-ink-mid')}>
      <span aria-hidden="true">{compact.format(total)}</span>
      <span className="sr-only">{words} in 24 h</span>
    </span>
  );
}

function CodePointText({
  code,
  settled,
}: {
  code: CodePoint | null | undefined;
  settled: boolean;
}) {
  if (code === undefined && !settled) {
    return (
      <span
        aria-busy="true"
        className="bg-fill-hover inline-block h-2.5 w-28 animate-pulse rounded-[3px] align-middle motion-reduce:animate-none"
      >
        <span className="sr-only">Reading the code point</span>
      </span>
    );
  }
  if (!code) {
    return <span className="text-ink-mid">—</span>;
  }
  return (
    <span className="flex min-w-0 items-baseline gap-2 font-mono text-[11px]">
      <span className="text-ink-mid min-w-0 max-w-[34%] flex-[0_1_auto] truncate">
        {code.module}
      </span>
      <span className="text-ink min-w-0 flex-[0_1_auto] truncate">{code.symbol}</span>
      <span className="text-ink-mid flex-none font-sans">{code.hook}</span>
    </span>
  );
}

/** When a preview ends; `named` says "ends" too, for the line under the ID. */
function PreviewEnd({
  row,
  now,
  named = false,
}: {
  row: ObservationListRow;
  now: number;
  named?: boolean;
}) {
  if (!row.expiresAt) {
    return named ? null : <span className="text-ink-mid">—</span>;
  }
  const end = Date.parse(row.expiresAt);
  const ended = !!row.preview && (row.preview.state !== 'active' || end <= now);
  let word = named ? 'ends ' : '';
  if (ended) {
    word = 'ended ';
  }
  return (
    <time dateTime={row.expiresAt} className={ended ? 'text-ink-mid' : 'text-ink'}>
      {word}
      {formatUtcTime(end)} UTC
    </time>
  );
}

/**
 * The Observations table: a dot whose state shows on hover, the name, the code point, the service
 * and its environment, and the events and spans of the last 24 hours (or, for previews, what each
 * matched and when it ends). A row opens its observation's page from any of its cells: each cell
 * holds its own link, as `CellLink` explains.
 */
export function ObservationsListTable({
  items,
  codeSettled,
  codeNote,
  previews = false,
}: {
  items: readonly ListItem[];
  codeSettled: boolean;
  codeNote: string;
  previews?: boolean;
}) {
  const location = useLocation();
  const now = Date.parse(useMinuteClock());
  const back = listReturnState(location);
  return (
    <table
      aria-label={previews ? 'Previews' : 'Observations'}
      className="w-full table-fixed border-collapse text-[12px]"
    >
      <thead>
        <tr>
          <th scope="col" className="w-[31px] pl-4">
            <span className="sr-only">State</span>
          </th>
          <th scope="col" className={head}>
            Name
          </th>
          <th scope="col" className={cn(head, 'w-[38%]', show.code)}>
            <span className="inline-flex items-center gap-1">
              Code point
              <InfoMark label="About the code point">{codeNote}</InfoMark>
            </span>
          </th>
          <th scope="col" className={cn(head, 'w-[160px]', show.service)}>
            Service
          </th>
          {previews ? (
            <>
              <th scope="col" className={cn(head, 'w-[88px] text-right')}>
                Matched
              </th>
              <th scope="col" className={cn(head, 'w-[132px] pr-4', show.ends)}>
                Ends
              </th>
            </>
          ) : (
            <th scope="col" className={cn(head, 'w-[64px] pr-4 text-right')}>
              24 h
            </th>
          )}
        </tr>
      </thead>
      <tbody>
        {items.map(({ key, row, state, code }) => {
          const to = observationLink(row);
          const words = stateText(state, row.healthReason);
          const rowLink = <CellLink to={to} state={back} />;
          return (
            <tr key={key} className="border-hair hover:bg-fill-hover border-t transition-colors">
              <td className="relative py-[9px] pl-4 align-middle">
                {rowLink}
                <Tooltip>
                  <TooltipTrigger asChild>
                    <Link
                      to={to}
                      state={back}
                      tabIndex={-1}
                      aria-hidden="true"
                      className="relative z-10 -m-1.5 flex size-[19px] items-center justify-center"
                    >
                      <StateDot state={state} />
                    </Link>
                  </TooltipTrigger>
                  <TooltipContent side="bottom" align="start">
                    {words}
                  </TooltipContent>
                </Tooltip>
              </td>
              <td className={cn(cell, 'relative min-w-0')}>
                <Link
                  to={to}
                  state={back}
                  className="text-ink block truncate rounded-[4px] font-mono text-[11px] font-medium outline-none after:absolute after:inset-0 focus-visible:underline"
                >
                  {row.observationId}
                  <span className="sr-only">, {words}</span>
                </Link>
                <span
                  className={cn(
                    'text-ink-mid flex min-w-0 items-baseline gap-2 text-[11px]',
                    under.service
                  )}
                >
                  <span className="min-w-0 truncate font-mono">{row.serviceName}</span>
                  <span className="flex-none">{row.environment}</span>
                </span>
                {code ? (
                  <span className={cn('text-ink-mid block truncate text-[11px]', under.code)}>
                    {code.symbol} {code.hook}
                  </span>
                ) : null}
                {previews && row.expiresAt ? (
                  <span className={cn('block text-[11px]', under.ends)}>
                    <PreviewEnd row={row} now={now} named />
                  </span>
                ) : null}
              </td>
              <td className={cn(cell, 'relative', show.code)}>
                {rowLink}
                <CodePointText code={code} settled={codeSettled} />
              </td>
              <td className={cn(cell, 'relative', show.service)}>
                {rowLink}
                <span className="flex min-w-0 items-baseline gap-2">
                  <span className="text-ink-sec min-w-0 truncate font-mono text-[11px]">
                    {row.serviceName}
                  </span>
                  <span className="text-ink-mid flex-none text-[11px]">{row.environment}</span>
                </span>
              </td>
              {previews ? (
                <>
                  <td className={cn(cell, 'text-ink relative text-right tabular-nums')}>
                    {rowLink}
                    {row.preview ? full.format(row.preview.matches) : '—'}
                  </td>
                  <td className={cn(cell, 'relative pr-4 text-[11px]', show.ends)}>
                    {rowLink}
                    <PreviewEnd row={row} now={now} />
                  </td>
                </>
              ) : (
                <td className={cn(cell, 'relative whitespace-nowrap pr-4 text-right tabular-nums')}>
                  {rowLink}
                  <Volume volume={row.volume24h} />
                </td>
              )}
            </tr>
          );
        })}
      </tbody>
    </table>
  );
}
