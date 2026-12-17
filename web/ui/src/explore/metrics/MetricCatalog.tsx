import { useState } from 'react';
import { Search } from 'lucide-react';
import { focusRing, outlinedButton } from '../../redesign/classes';
import { useDebounce } from '../../redesign/useDebounce';
import { readCatalogListing, type CatalogMetric } from '../../telemetry/explore-metrics';
import { cn } from '../../cn';
import { RefusalNotice } from '../RefusalNotice';
import { PartialNotice } from './MetricPicker';
import { isPlainEnter } from './plain-enter';
import { useCatalogRead, type CatalogReadContext } from './useCatalogRead';

/** The server's catalog page (`describe`'s default page size). */
const CATALOG_PAGE = 25;

const cell = 'min-w-0 px-2 py-1.5 text-left align-baseline';

/** "1 metric", "25 metrics", and with a search "1 match", "3 matches". */
function totalWords(total: number, searched: boolean): string {
  const [one, many] = searched ? ['match', 'matches'] : ['metric', 'metrics'];
  return `${total.toLocaleString()} ${total === 1 ? one : many}`;
}

/**
 * The list of metrics the Metrics tab opens on: the workspace's catalog in its own
 * order, searched and paged 25 at a time. Picking one is the first metric, which runs at once.
 * The first page shares its read with the pickers' menus.
 */
export function MetricCatalog({
  onPick,
  reads,
}: {
  onPick: (metric: CatalogMetric) => void;
  reads: CatalogReadContext;
}) {
  const [search, setSearch] = useState('');
  const [page, setPage] = useState(1);
  const term = useDebounce(search.trim(), 300);
  const shownPage = term === search.trim() ? page : 1;
  const { read, refused, retry, waitIn } = useCatalogRead(
    reads,
    'explore-metric-catalog',
    [term, shownPage],
    true,
    {
      signal: 'metrics',
      ...(term ? { search: term } : {}),
      ...(shownPage > 1 ? { page: shownPage } : {}),
    },
    readCatalogListing
  );
  const listing = read.data;
  const metrics = listing?.metrics ?? [];
  const first = (shownPage - 1) * CATALOG_PAGE;
  const last = first + metrics.length;
  return (
    <section aria-label="Metrics catalog" className="flex min-w-0 flex-col gap-2">
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5">
        <span className="relative flex min-w-0 flex-1 basis-[240px] items-center">
          <Search
            aria-hidden
            className="text-ink-mid pointer-events-none absolute left-2.5 size-3.5"
          />
          <input
            type="text"
            aria-label="Search metrics"
            placeholder="Search metrics"
            value={search}
            autoComplete="off"
            spellCheck={false}
            onChange={(event) => {
              setSearch(event.target.value);
              setPage(1);
            }}
            onKeyDown={(event) => {
              // As in the picker: plain Enter, and only a result of the text as typed, never an
              // earlier search's.
              if (isPlainEnter(event) && term === search.trim() && metrics[0]) {
                event.preventDefault();
                onPick(metrics[0]);
              }
            }}
            className={cn(
              'border-edge-control bg-sheet text-ink h-8 w-full min-w-0 rounded-[6px] border pl-8 pr-2.5 font-mono text-[16px] md:text-[12px]',
              focusRing
            )}
          />
        </span>
        {listing ? (
          <span className="text-ink-mid shrink-0 text-[12px] tabular-nums">
            {totalWords(listing.total, term !== '')}
          </span>
        ) : null}
      </div>
      {read.isFetching || waitIn > 0 ? (
        <p role="status" className="text-ink-mid m-0 text-[12px]">
          {waitIn > 0 ? `Loading metrics in ${waitIn} s…` : 'Loading metrics…'}
        </p>
      ) : null}
      {refused ? (
        <RefusalNotice
          key={refused.failedAt}
          subject="The metric list couldn't load."
          failure={refused.failure}
          failedAt={refused.failedAt}
          onRetry={retry}
          holdIn={reads.holdIn}
        />
      ) : null}
      {listing && metrics.length > 0 ? (
        <div className="border-hair min-w-0 overflow-x-auto border-t">
          <table className="w-full min-w-[560px] border-collapse text-[12px]">
            <thead>
              <tr className="text-ink-mid border-hair border-b text-[11px]">
                <th scope="col" className={cn(cell, 'font-medium')}>
                  Metric
                </th>
                <th scope="col" className={cn(cell, 'font-medium')}>
                  Description
                </th>
                <th scope="col" className={cn(cell, 'font-medium')}>
                  Type
                </th>
                <th scope="col" className={cn(cell, 'font-medium')}>
                  Unit
                </th>
              </tr>
            </thead>
            <tbody>
              {metrics.map((metric) => (
                <tr key={metric.name} className="border-hair hover:bg-fill-hover border-b">
                  <th scope="row" className={cn(cell, 'font-normal')}>
                    <button
                      type="button"
                      onClick={() => onPick(metric)}
                      className={cn(
                        'text-ink cursor-pointer break-all border-0 bg-transparent p-0 text-left font-mono text-[12px] underline-offset-2 hover:underline',
                        focusRing
                      )}
                    >
                      {metric.name}
                    </button>
                  </th>
                  <td className={cn(cell, 'text-ink-mid')}>{metric.description}</td>
                  <td className={cn(cell, 'text-ink-mid whitespace-nowrap')}>
                    {metric.type?.replace('_', ' ')}
                  </td>
                  <td className={cn(cell, 'text-ink-mid whitespace-nowrap font-mono')}>
                    {metric.unit}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : null}
      {listing && metrics.length === 0 && !read.isFetching ? (
        <div
          role="status"
          className="text-ink-mid flex flex-wrap items-baseline gap-x-3 text-[12px]"
        >
          <span className="min-w-0 [overflow-wrap:anywhere]">
            {listing.hint ?? (term ? 'No metrics match.' : 'No metrics yet.')}
          </span>
          {search ? (
            <button
              type="button"
              onClick={() => setSearch('')}
              className={cn(
                'text-ink cursor-pointer border-0 bg-transparent p-0 text-[12px] underline underline-offset-2',
                focusRing
              )}
            >
              Clear search
            </button>
          ) : null}
        </div>
      ) : null}
      <PartialNotice parts={listing?.partial} />
      {listing && listing.total > CATALOG_PAGE ? (
        <nav aria-label="Catalog pages" className="flex flex-wrap items-center gap-2">
          <button
            type="button"
            className={outlinedButton}
            disabled={shownPage <= 1 || read.isFetching}
            onClick={() => setPage(shownPage - 1)}
          >
            Previous page
          </button>
          <span className="text-ink-mid text-[12px] tabular-nums">
            {metrics.length ? `${first + 1}–${last} of ${listing.total.toLocaleString()}` : ''}
          </span>
          <button
            type="button"
            className={outlinedButton}
            disabled={last >= listing.total || metrics.length === 0 || read.isFetching}
            onClick={() => setPage(shownPage + 1)}
          >
            Next page
          </button>
        </nav>
      ) : null}
    </section>
  );
}
