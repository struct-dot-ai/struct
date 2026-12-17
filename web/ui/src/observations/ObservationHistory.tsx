import { useInfiniteQuery } from '@tanstack/react-query';
import type { ReactNode } from 'react';
import { Button } from '../redesign/button';
import { PageHeader } from '../redesign/PageHeader';
import { observationsPath } from './listLink';
import { historyActor } from './useAddedBy';
import { useObservations, type HistoryFilter, type ObservationHistoryEntry } from './source';

function historyTitle(entry: ObservationHistoryEntry) {
  if (entry.kind === 'publication') {
    const kinds = Object.keys(entry.operations?.counts ?? {});
    const stopped =
      kinds.length > 0 &&
      kinds.every((kind) => ['stopObservation', 'removeObservation', 'endOverlay'].includes(kind));
    const action = stopped ? 'Stopped' : 'Published';
    return entry.revision == null ? action : `${action} revision ${entry.revision}`;
  }
  return 'Draft created';
}

export function ObservationReadPane({
  history,
  children,
}: {
  history?: boolean;
  children: ReactNode;
}) {
  return (
    <div className="mx-auto grid h-full w-full max-w-screen-2xl content-start gap-4 overflow-y-auto px-1 sm:px-2">
      {history ? (
        <PageHeader
          back={{ label: 'Observations', to: observationsPath }}
          title="History"
          className="pb-0"
        />
      ) : null}
      {children}
    </div>
  );
}

const dateTime = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' });

function ObservationTime({ value }: { value?: string | null }) {
  if (!value) return '—';
  const at = Date.parse(value);
  return Number.isFinite(at) ? <time dateTime={value}>{dateTime.format(at)}</time> : '—';
}

export function ObservationHistory({ filter }: { filter?: HistoryFilter }) {
  const { cacheId, api, useActorNames, failure } = useObservations();
  const filters = filter && { ...filter, includeDrafts: true };
  const history = useInfiniteQuery({
    queryKey: [...api.historyKey(filters), cacheId],
    queryFn: ({ pageParam, signal }) => api.history({ ...filters, cursor: pageParam }, signal),
    initialPageParam: null as string | null,
    getNextPageParam: (lastPage) => lastPage.nextCursor ?? undefined,
    enabled: Boolean(cacheId),
    retry: false,
  });
  const entries = history.data?.pages.flatMap((page) => page.entries) ?? [];
  const names = useActorNames(entries.some((entry) => !!entry.actor?.nameId));

  if (history.isPending) {
    return (
      <p className="text-ink-mid text-sm" role="status">
        Loading History…
      </p>
    );
  }

  const load =
    history.isError && !history.isFetchNextPageError ? history.refetch : history.fetchNextPage;
  const nextLabel = history.isFetchingNextPage ? 'Loading…' : 'Load more';
  const problem = history.isError ? failure(history.error).detail : undefined;
  return (
    <>
      {entries.length > 0 ? (
        <ol className="bg-sheet divide-edge border-edge divide-y rounded-lg border">
          {entries.map((entry) => {
            const { actor, at, serviceName, environment } = entry;
            const who = actor ? historyActor(actor, names) : 'Unknown actor';
            const scope = filter ? [] : [serviceName, environment];
            const detail = [...scope, who].filter(Boolean).join(' · ');
            return (
              <li
                className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1 px-4 py-3 text-sm"
                key={`${entry.kind}:${entry.id}`}
              >
                <div className="min-w-0">
                  <p className="font-medium">{historyTitle(entry)}</p>
                  <p className="text-ink-mid break-words text-xs">{detail}</p>
                </div>
                <span className="text-ink-mid text-xs">
                  <ObservationTime value={at} />
                </span>
              </li>
            );
          })}
        </ol>
      ) : null}
      {history.isError || (!entries.length && !history.hasNextPage) ? (
        <p className="text-ink-mid text-sm" role={history.isError ? 'alert' : undefined}>
          {history.isError ? 'Could not load History.' : 'No changes recorded.'}
          {problem ? ` ${problem}` : null}
        </p>
      ) : null}
      {history.isError || history.hasNextPage ? (
        <Button
          className="self-center justify-self-center"
          variant="outline"
          size="sm"
          disabled={history.isFetching}
          onClick={() => void load()}
        >
          {history.isError ? 'Retry' : nextLabel}
        </Button>
      ) : null}
    </>
  );
}
