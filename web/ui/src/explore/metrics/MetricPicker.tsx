import { useState } from 'react';
import { ChevronDown } from 'lucide-react';
import { focusRing, raisedSurface } from '../../redesign/classes';
import { Popover, PopoverContent, PopoverTrigger } from '../../redesign/popover';
import { useDebounce } from '../../redesign/useDebounce';
import {
  lastSeenText,
  readCatalogListing,
  type CatalogMetric,
} from '../../telemetry/explore-metrics';
import { cn } from '../../cn';
import { RefusalNotice } from '../RefusalNotice';
import { builderInput, metricKind } from './metrics-ui';
import { isPlainEnter } from './plain-enter';
import { useCatalogRead, type CatalogReadContext } from './useCatalogRead';

/** The parts of a catalog answer that hit a read limit, named for the reader. */
export function PartialNotice({ parts }: { parts?: string[] }) {
  return parts?.length ? (
    <p role="status" className="text-ink-mid m-0 px-1 pt-2 text-[11px]">
      Part of this answer hit a read limit and is left out: {parts.join(', ')}.
    </p>
  ) : null;
}

/**
 * The metric of one query: a button with the metric's name and kind, and its menu of the catalog
 * with a search (one read per debounced search while it is open). Enter picks the first match of
 * the text as typed, never a result of an earlier search.
 */
export function MetricPicker({
  label,
  value,
  kind,
  onPick,
  reads,
}: {
  label: string;
  value?: string;
  kind?: string;
  onPick: (metric: CatalogMetric) => void;
  reads: CatalogReadContext;
}) {
  const [open, setOpen] = useState(false);
  const [search, setSearch] = useState('');
  const term = useDebounce(search.trim(), 300);
  const {
    read: listing,
    refused,
    retry,
    waitIn,
  } = useCatalogRead(
    reads,
    'explore-metric-catalog',
    [term, 1],
    open,
    { signal: 'metrics', ...(term ? { search: term } : {}) },
    readCatalogListing
  );
  const metrics = listing.data?.metrics ?? [];
  const pick = (metric: CatalogMetric) => {
    onPick(metric);
    setOpen(false);
  };
  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger asChild>
        <button
          type="button"
          aria-label={label}
          className={cn(
            'border-edge-control bg-sheet text-ink hover:bg-fill-hover inline-flex h-8 min-w-0 max-w-full cursor-pointer items-center gap-2 rounded-[6px] border px-2.5 text-left',
            focusRing
          )}
        >
          <span className="min-w-0 truncate font-mono text-[12px]">
            {value ?? 'Choose a metric'}
          </span>
          {kind ? (
            <span className="text-ink-mid shrink-0 whitespace-nowrap text-[11px]">{kind}</span>
          ) : null}
          <ChevronDown aria-hidden className="text-ink-mid size-3.5 shrink-0" />
        </button>
      </PopoverTrigger>
      <PopoverContent
        align="start"
        sideOffset={4}
        className={cn(raisedSurface, 'w-[min(380px,calc(100vw-2rem))] rounded-[8px] p-1')}
      >
        <input
          type="text"
          aria-label="Find a metric"
          value={search}
          autoComplete="off"
          spellCheck={false}
          onChange={(event) => setSearch(event.target.value)}
          onKeyDown={(event) => {
            // The results belong to the debounced term: Enter waits until they are the text's own.
            // Only plain Enter picks, as only plain Enter runs.
            if (isPlainEnter(event) && term === search.trim() && metrics[0]) {
              event.preventDefault();
              pick(metrics[0]);
            }
          }}
          className={cn(builderInput, 'w-full')}
        />
        {listing.isFetching || waitIn > 0 ? (
          <p role="status" className="text-ink-mid m-0 px-2 py-2 text-[12px]">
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
            className="mt-1.5"
          />
        ) : null}
        {listing.data ? (
          <>
            <ul aria-label="Metrics" className="m-0 mt-1 max-h-80 list-none overflow-y-auto p-0">
              {metrics.map((metric) => (
                <li key={metric.name}>
                  <button
                    type="button"
                    onClick={() => pick(metric)}
                    className={cn(
                      'hover:bg-fill-hover flex w-full cursor-pointer flex-col gap-0.5 rounded-[6px] border-0 bg-transparent px-2 py-1.5 text-left',
                      metric.name === value && 'bg-fill-selected',
                      focusRing
                    )}
                  >
                    <span className="flex min-w-0 flex-wrap items-baseline justify-between gap-x-2">
                      <span className="text-ink min-w-0 break-all font-mono text-[12px]">
                        {metric.name}
                      </span>
                      <span className="text-ink-mid shrink-0 text-[11px]">
                        {metricKind(metric)}
                      </span>
                    </span>
                    {metric.description || metric.lastSeen ? (
                      <span className="text-ink-mid text-[11px]">
                        {[metric.description, lastSeenText(metric, Date.now())]
                          .filter(Boolean)
                          .join(' · ')}
                      </span>
                    ) : null}
                  </button>
                </li>
              ))}
            </ul>
            {metrics.length === 0 ? (
              <div
                role="status"
                className="text-ink-mid flex flex-wrap items-baseline gap-x-3 px-2 py-2 text-[12px]"
              >
                <span className="min-w-0 [overflow-wrap:anywhere]">
                  {listing.data.hint ?? 'No metrics match.'}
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
            <PartialNotice parts={listing.data.partial} />
            {listing.data.total > metrics.length ? (
              <p className="text-ink-mid m-0 px-2 pb-1 pt-1.5 text-[11px]">
                {metrics.length} of {listing.data.total}
              </p>
            ) : null}
          </>
        ) : null}
      </PopoverContent>
    </Popover>
  );
}
