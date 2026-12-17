import { skipToken, useQuery } from '@tanstack/react-query';
import { kept as keptRead } from '../components/useExploreTraceDetail';
import { focusRing } from '../../redesign/classes';
import { describeExploreFailure, readExploreTable } from '../../telemetry/explore-results';
import { cn } from '../../cn';
import { builderDocument } from '../query-input';
import { RefusalNotice } from '../RefusalNotice';
import { facetedRun, shareText } from './log-facets';
import {
  keptPattern,
  PATTERN_LIMIT,
  patternsDocument,
  readPatterns,
  samePattern,
  withoutPattern,
  withPattern,
  type LogPattern,
  PATTERN_RULE,
} from './log-patterns';
import { observeLogRead } from './log-read-telemetry';
import { PATTERNS_QUERY } from './usePatternsCache';
import type { ExploreTabProps } from '../tab-types';

export type LogView = 'logs' | 'patterns';

/** ERROR and above read in the status red, as in the log list; every other level is ink. */
function levelClass(severity: string): string {
  return /^(error|fatal|critical)$/i.test(severity) ? 'text-status font-medium' : 'text-ink';
}

/** Logs or Patterns, left of the filter: what the results show for a Logs list. */
export function LogViewSwitch({
  value,
  onChange,
}: {
  value: LogView;
  onChange: (view: LogView) => void;
}) {
  return (
    <span
      role="group"
      aria-label="Show logs or their patterns"
      className="border-edge inline-flex h-8 flex-none gap-0.5 rounded-[6px] border p-0.5"
    >
      {(['logs', 'patterns'] as const).map((view) => (
        <button
          key={view}
          type="button"
          aria-pressed={value === view}
          onClick={() => onChange(view)}
          className={cn(
            'inline-flex h-full cursor-pointer items-center whitespace-nowrap rounded-[4px] border-0 px-2.5 text-[11px]',
            value === view
              ? 'bg-fill-selected text-ink font-medium'
              : 'text-ink-mid hover:text-ink bg-transparent',
            focusRing
          )}
        >
          {view === 'logs' ? 'Logs' : 'Patterns'}
        </button>
      ))}
    </span>
  );
}

/** A pattern as the table and the kept line write it: its severity, then its template. */
function PatternText({ pattern }: { pattern: LogPattern }) {
  return (
    <>
      {pattern.severity ? (
        <span className={levelClass(pattern.severity)}>{pattern.severity}</span>
      ) : null}
      {pattern.severity ? ' ' : null}
      {pattern.template}
    </>
  );
}

/**
 * "Only this pattern", above the logs or patterns of a run that keeps one, with **Clear**, a pick
 * that takes the pattern's clause out of the draft and runs it.
 */
export function KeptPatternLine({ draft }: ExploreTabProps) {
  const kept = keptPattern(draft.current?.document);
  const builder = builderDocument(draft);
  if (!kept) {
    return null;
  }
  return (
    <div
      role="status"
      className="border-hair flex flex-wrap items-baseline gap-x-3 gap-y-1 border-b px-4 py-2 text-[12px]"
    >
      <span className="text-ink-mid flex-none">Only this pattern</span>
      <span className="min-w-0 flex-[1_1_200px] font-mono [overflow-wrap:anywhere]">
        <PatternText pattern={kept} />
      </span>
      <button
        type="button"
        disabled={!builder}
        onClick={() => builder && draft.pick(withoutPattern(builder))}
        className={cn(
          'text-ink flex-none cursor-pointer border-0 bg-transparent p-0 text-[12px] underline underline-offset-[3px] disabled:cursor-default disabled:opacity-50',
          focusRing
        )}
      >
        Clear
      </button>
    </div>
  );
}

/**
 * The Patterns table: the run's logs counted by severity and message template, the 50
 * with the most logs first, each with its share of the run's logs (`total`, from Log volume; blank
 * until that count is known). Picking one keeps it: the draft gains its clause and runs, and the
 * list shows again (`onPicked`).
 */
export function PatternsTable({
  draft,
  total,
  onPicked,
}: ExploreTabProps & { total: number | null; onPicked: () => void }) {
  const { instanceId, readWorkspace, current } = draft;
  const run = facetedRun(current?.document);
  const document = run && current?.window ? patternsDocument(run, current.window) : null;
  const read = useQuery({
    queryKey: [PATTERNS_QUERY, instanceId, current?.id, document],
    queryFn: document
      ? ({ signal }) =>
          observeLogRead('patterns', signal, () =>
            readExploreTable(document, signal, readWorkspace)
          )
      : skipToken,
    // Kept for the run (`usePatternsCache` drops other runs', and all of them when Explore
    // closes), so showing Patterns again, or the Logs tab again, reads nothing; a refused read waits
    // for Try again. A run with nothing to read keeps nothing.
    ...keptRead,
    ...(document ? {} : { gcTime: 0 }),
    // Read only while shown on the open tab, and not while a refusal holds the page;
    // its refusal holds the page through the page's one read.
    enabled: (query) => draft.active && draft.retryIn === 0 && query.state.status !== 'error',
  });
  const waiting = draft.retryIn > 0 && read.isPending && !read.isFetching;
  const builder = builderDocument(draft);
  const kept = keptPattern(current?.document);
  const patterns = read.data ? readPatterns(read.data.rows) : null;
  // During a refusal's delay a pick changes the draft and waits for Run query (`ExploreDraft.pick`).
  const pick = builder
    ? (pattern: LogPattern) => {
        const next = withPattern(builder, pattern);
        if (next) {
          draft.pick(next);
          onPicked();
        }
      }
    : undefined;

  if (!document) {
    return null;
  }
  return (
    <div className="border-edge overflow-hidden rounded-[8px] border">
      <KeptPatternLine draft={draft} />
      {read.isLoading || (draft.fetching && !read.data) || waiting ? (
        <p role="status" className="text-ink-mid m-0 px-4 py-3 text-[12px]">
          {waiting ? `Grouping logs in ${draft.retryIn} s…` : 'Grouping logs…'}
        </p>
      ) : null}
      {read.error ? (
        <RefusalNotice
          key={read.errorUpdatedAt}
          subject="Patterns couldn't load."
          failure={describeExploreFailure(read.error)}
          failedAt={read.errorUpdatedAt}
          onRetry={() => void read.refetch()}
          holdIn={draft.retryIn}
          className="rounded-none border-0 px-4 py-3"
        />
      ) : null}
      {patterns && !patterns.length ? (
        <p className="text-ink-mid m-0 px-4 py-3 text-[12px]">No patterns in these logs.</p>
      ) : null}
      {patterns?.length ? (
        <>
          <div className="text-ink-mid grid grid-cols-[56px_44px_minmax(0,1fr)] items-center gap-3 px-4 py-2 text-[12px]">
            <span aria-hidden className="text-right">
              Logs
            </span>
            <span aria-hidden className="text-right">
              Share
            </span>
            <span className="flex items-center gap-2">
              <span aria-hidden>Pattern</span>
              <span
                role="img"
                aria-label={PATTERN_RULE}
                title={PATTERN_RULE}
                className="border-edge text-ink-mid inline-flex size-[18px] shrink-0 cursor-help items-center justify-center rounded-full border text-[11px] leading-none"
              >
                i
              </span>
            </span>
          </div>
          <ul aria-label="Patterns" className="m-0 list-none p-0">
            {patterns.map((pattern) => {
              const on = samePattern(pattern, kept);
              return (
                <li key={`${pattern.severity}\u0000${pattern.template}`}>
                  <button
                    type="button"
                    aria-pressed={on}
                    disabled={!pick}
                    title={[pattern.severity, pattern.template].filter(Boolean).join(' ')}
                    onClick={() => pick?.(pattern)}
                    className={cn(
                      'border-hair hover:bg-fill-hover grid w-full min-w-0 cursor-pointer grid-cols-[56px_44px_minmax(0,1fr)] items-baseline gap-3 border-0 border-t bg-transparent px-4 py-[7px] text-left text-[12px] tabular-nums disabled:cursor-default disabled:hover:bg-transparent',
                      on && 'bg-fill-selected hover:bg-fill-selected',
                      focusRing
                    )}
                  >
                    <span className="text-ink text-right font-medium">
                      {pattern.count.toLocaleString('en-US')}
                    </span>
                    <span className="text-ink-mid text-right">
                      {total ? shareText(pattern.count / total) : ''}
                    </span>
                    <span className="text-ink min-w-0 truncate font-mono">
                      <PatternText pattern={pattern} />
                    </span>
                  </button>
                </li>
              );
            })}
          </ul>
          {read.data?.truncated ? (
            <p
              role="status"
              className="border-hair text-ink-mid m-0 border-t px-4 py-2 text-[12px]"
            >
              The {PATTERN_LIMIT} patterns with the most logs.
            </p>
          ) : null}
        </>
      ) : null}
    </div>
  );
}
