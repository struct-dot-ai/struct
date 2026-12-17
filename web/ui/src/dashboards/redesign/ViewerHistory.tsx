import { useEffect, useId, useRef } from 'react';
import { X } from 'lucide-react';
import { focusRing, outlinedButton, quietIconButton } from '../../redesign/classes';
import { Tooltip, TooltipContent, TooltipTrigger } from '../../redesign/tooltip';
import { cn } from '../../cn';
import { historyNotes, type useDashboardHistory } from '../actions/useDashboardHistory';
import { utcStamp } from './viewer-time';

const small = cn(outlinedButton, 'h-6 px-2 text-[11px] font-normal');

/**
 * History, beside the page: the saved versions newest first, each with who saved it and
 * when; View opens one read-only, Restore saves it as a new version. Every rule is `main`'s
 * ({@link useDashboardHistory}, {@link historyNotes}).
 */
export function ViewerHistory({
  state,
  latestVersion,
}: {
  state: ReturnType<typeof useDashboardHistory>;
  latestVersion: number;
}) {
  const { changeOpen, selection, history, pending, blocked, canRestore } = state;
  const { data, hasNextPage, isFetching, fetchNextPage } = history;
  const { latest, newer, restoreReason, moreLabel } = historyNotes(state, latestVersion);
  const reasonId = useId();
  const close = useRef<HTMLButtonElement>(null);
  const list = useRef<HTMLOListElement>(null);
  const more = useRef<HTMLButtonElement>(null);
  useEffect(() => close.current?.focus(), []);
  useEffect(() => {
    if (
      !hasNextPage ||
      isFetching ||
      history.isFetchNextPageError ||
      !more.current ||
      typeof IntersectionObserver === 'undefined'
    ) {
      return;
    }
    const observer = new IntersectionObserver(
      ([entry]) => {
        if (entry.isIntersecting) {
          void fetchNextPage({ cancelRefetch: false });
        }
      },
      { root: list.current }
    );
    observer.observe(more.current);
    return () => observer.disconnect();
  }, [hasNextPage, isFetching, history.isFetchNextPageError, fetchNextPage]);

  const versions = data?.pages.flatMap((page) => page.versions) ?? [];
  let listState = null;
  if (!data) {
    listState = history.isError ? (
      <div className="border-hair space-y-2 border-t px-2.5 py-2.5 text-[12px]">
        <p role="alert" className="text-status m-0">
          Could not load dashboard history.
        </p>
        <button type="button" className={small} onClick={() => void history.refetch()}>
          Retry history
        </button>
      </div>
    ) : (
      <p role="status" className="text-ink-mid m-0 px-2.5 py-2.5 text-[12px]">
        Loading history…
      </p>
    );
  }
  return (
    <aside aria-label="History" className="min-w-0 shrink-0 px-5 pb-1 pt-4 lg:w-[320px]">
      <div className="border-edge bg-sheet sticky top-4 rounded-[8px] border px-1.5 pb-1.5 pt-3">
        <div className="flex items-center justify-between gap-3 pb-2 pl-2.5 pr-1">
          <h2 className="text-ink m-0 text-[13px] font-semibold">History</h2>
          <button
            ref={close}
            type="button"
            aria-label="Close history"
            title="Close"
            disabled={pending}
            onClick={() => void changeOpen(false)}
            className={cn(quietIconButton, 'text-ink-muted')}
          >
            <X aria-hidden="true" className="size-3.5" />
          </button>
        </div>
        {state.error !== undefined && (
          <div className="border-hair space-y-2 border-t px-2.5 py-2.5 text-[12px]">
            <p role="alert" className="text-status m-0">
              {state.error}
            </p>
            {blocked ? (
              <button
                type="button"
                className={small}
                disabled={isFetching || pending}
                onClick={() => void state.reload()}
              >
                Reload dashboard
              </button>
            ) : null}
          </div>
        )}
        {canRestore && newer && !blocked ? (
          <div className="border-hair space-y-2 border-t px-2.5 py-2.5 text-[12px]">
            <p role="status" className="text-ink m-0">
              v{latest} was saved after this page loaded. Reload this dashboard to restore a
              version.
            </p>
            <button
              type="button"
              className={small}
              disabled={isFetching || pending}
              onClick={() => void state.reload()}
            >
              Reload dashboard
            </button>
          </div>
        ) : null}
        {listState}
        {data ? (
          <ol ref={list} className="m-0 max-h-[60vh] list-none overflow-y-auto p-0">
            {versions.map(({ version, author, savedAt }) => (
              <li
                key={version}
                className="border-hair flex items-center justify-between gap-2.5 border-t py-2 pl-2.5 pr-1"
              >
                <div className="flex min-w-0 flex-col gap-0.5 text-[12px]">
                  <span className="text-ink flex items-center gap-2 font-medium tabular-nums">
                    v{version}
                    {version === latest ? (
                      <span className="border-edge text-ink-mid inline-flex h-[18px] items-center rounded-[6px] border px-1.5 text-[11px] font-normal">
                        Current
                      </span>
                    ) : null}
                  </span>
                  <span className="text-ink-mid truncate text-[11px]">{author.name}</span>
                  <time dateTime={savedAt} className="text-ink-mid text-[11px] tabular-nums">
                    {utcStamp(savedAt)} UTC
                  </time>
                </div>
                {version < latest ? (
                  <span className="flex shrink-0 items-center gap-1">
                    <button
                      type="button"
                      aria-label={`View v${version}`}
                      aria-pressed={selection?.version === version}
                      disabled={pending}
                      onClick={() => state.view(version)}
                      className={cn(
                        'text-ink hover:bg-fill-hover inline-flex h-6 cursor-pointer items-center rounded-[6px] border-0 px-2 text-[11px] transition-colors disabled:opacity-50',
                        selection?.version === version ? 'bg-fill-selected' : 'bg-transparent',
                        focusRing
                      )}
                    >
                      View
                    </button>
                    {canRestore ? (
                      <Tooltip>
                        <TooltipTrigger asChild>
                          <span
                            tabIndex={restoreReason ? 0 : -1}
                            role={restoreReason ? 'group' : undefined}
                            aria-label={restoreReason ? `Restore v${version}` : undefined}
                            aria-describedby={restoreReason ? `${reasonId}-v${version}` : undefined}
                            className={cn('inline-flex rounded-[6px]', focusRing)}
                          >
                            <button
                              type="button"
                              aria-label={`Restore v${version}`}
                              aria-describedby={
                                restoreReason ? `${reasonId}-v${version}` : undefined
                              }
                              disabled={!!restoreReason}
                              onClick={() => void state.restore(version)}
                              className={cn(small, restoreReason && 'pointer-events-none')}
                            >
                              Restore
                            </button>
                          </span>
                        </TooltipTrigger>
                        {restoreReason ? (
                          <>
                            <span id={`${reasonId}-v${version}`} className="sr-only">
                              {restoreReason}
                            </span>
                            <TooltipContent sideOffset={4}>{restoreReason}</TooltipContent>
                          </>
                        ) : null}
                      </Tooltip>
                    ) : null}
                  </span>
                ) : null}
              </li>
            ))}
          </ol>
        ) : null}
        {hasNextPage ? (
          <div className="border-hair border-t">
            {history.isFetchNextPageError ? (
              <p role="alert" className="text-status m-0 px-2.5 pt-2 text-[11px]">
                Could not load older versions.
              </p>
            ) : null}
            <button
              ref={more}
              type="button"
              aria-disabled={isFetching}
              onClick={() => {
                if (!isFetching) {
                  void fetchNextPage({ cancelRefetch: false });
                }
              }}
              className={cn(
                'text-ink-mid hover:text-ink flex h-[30px] w-full cursor-pointer items-center justify-center border-0 bg-transparent text-[11px]',
                focusRing
              )}
            >
              {moreLabel}
            </button>
          </div>
        ) : null}
      </div>
    </aside>
  );
}
