import { useEffect, useState, type KeyboardEvent, type ReactNode } from 'react';
import { skipToken, useQuery, useQueryClient } from '@tanstack/react-query';
import { Ban, Plus, X } from 'lucide-react';
import { oneShot } from '../components/useExploreTraceDetail';
import { focusRing, menuItem, outlinedButton, raisedSurface } from '../../redesign/classes';
import { useWideElement } from '../../redesign/useWideLayout';
import { Drawer, DrawerContent, DrawerTitle } from '../../redesign/drawer';
import { Input } from '../../redesign/input';
import { Popover, PopoverContent, PopoverTrigger } from '../../redesign/popover';
import { facetClause, isExploreRecord } from '../../telemetry/explore-document';
import { catalogAnswer } from '../../telemetry/explore-metrics';
import {
  describeExploreFailure,
  readExploreFacets,
  type ExploreFacets,
} from '../../telemetry/explore-results';
import { cn } from '../../cn';
import { builderDocument } from '../query-input';
import { RefusalNotice } from '../RefusalNotice';
import {
  facetedRun,
  facetFieldsFull,
  isPicked,
  LOG_FACET_FIELDS,
  LOG_FACET_VALUES,
  logFacetsDocument,
  shareText,
  withFacetPick,
} from './log-facets';
import { observeLogRead } from './log-read-telemetry';
import type { ExploreTabProps } from '../tab-types';

type Draft = ExploreTabProps['draft'];
type Pick = (field: string, value: string, exclude: boolean) => void;

type CatalogName = { name: string; share: number };

/**
 * How wide the facets' layout must be for the facets to take a column: the 15rem column and its
 * gap (260 px), and beside them a log list wide enough for its whole line, service included
 * (576 px, the list's widest columns in `LogsTab.tsx`). Narrower (a phone, a log open beside the
 * list, a 1024 px window with the sidebar open), the facets open in a drawer.
 */
const FACETS_COLUMN_FROM = 260 + 576;

/** The field names' query key: `[FIELD_NAMES_QUERY, instanceId]`, one per Explore. */
const FIELD_NAMES_QUERY = 'explore-log-fields';

/** The names in one of the catalog's field lists, with the share of sampled logs holding each. */
function names(list: unknown): CatalogName[] {
  return (Array.isArray(list) ? list : []).flatMap((field: unknown) =>
    isExploreRecord(field) && typeof field.name === 'string' && field.name
      ? [{ name: field.name, share: typeof field.share === 'number' ? field.share : 0 }]
      : []
  );
}

/**
 * The log field names the workspace has, from the logs catalog (`describe`): the logs' own
 * attributes first, those on the most sampled logs first (the design's suggestions are among
 * them), then resource attributes, then the standard fields.
 */
function fieldNames(response: unknown): string[] {
  if (!isExploreRecord(response)) {
    return [];
  }
  const fields = names(response.fields).sort((a, b) => b.share - a.share);
  const resource = ({ name }: CatalogName) => name.startsWith('resource.');
  return [
    ...new Set(
      [
        ...fields.filter((field) => !resource(field)),
        ...fields.filter(resource),
        ...names(response.standard_fields),
      ].map(({ name }) => name)
    ),
  ];
}

/**
 * Add a field: a field for any name, and the workspace's log fields that match it, read from the
 * logs catalog when the menu first opens. Enter adds what is typed.
 */
function AddField({
  draft,
  shown,
  onAdd,
}: {
  draft: Draft;
  shown: readonly string[];
  onAdd: (field: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const [text, setText] = useState('');
  const names = useQuery({
    queryKey: [FIELD_NAMES_QUERY, draft.instanceId],
    queryFn: ({ signal }) =>
      draft
        .readWorkspace(signal, (options, api) =>
          api.describeTelemetry({ signal: 'logs', pageSize: 100 }, options)
        )
        .then(catalogAnswer)
        .then(fieldNames),
    // Read while the menu is open on the open tab and no refusal holds the page. The names, or a
    // refusal of them, stay while Explore is open (`LogFacetsLayout` drops them when it closes): a
    // refused read stays refused through closing and reopening the menu or the drawer, however
    // long it stays closed, and reads again only from Try again. A refusal's delay holds the page
    // through its one read (`ExploreDraft.readWorkspace`).
    enabled: (query) =>
      open && draft.active && draft.retryIn === 0 && query.state.status !== 'error',
    retry: false,
    staleTime: 5 * 60_000,
    gcTime: Infinity,
    refetchOnWindowFocus: false,
  });
  const waiting = open && draft.retryIn > 0 && names.isPending && !names.isFetching;
  const typed = text.trim();
  const matches = (names.data ?? [])
    .filter((name) => !shown.includes(name) && name.toLowerCase().includes(typed.toLowerCase()))
    .slice(0, LOG_FACET_VALUES);
  const full = facetFieldsFull(shown);
  function add(field: string) {
    if (field && !full) {
      onAdd(field);
      setText('');
      setOpen(false);
    }
  }
  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger
        disabled={full}
        className={cn(
          'text-ink-mid hover:text-ink inline-flex h-6 cursor-pointer items-center gap-1.5 self-start rounded-[6px] border-0 bg-transparent px-1.5 text-[11px] disabled:cursor-default disabled:opacity-50',
          focusRing
        )}
      >
        <Plus aria-hidden className="size-2.5" />
        Add a field
      </PopoverTrigger>
      <PopoverContent
        align="start"
        className={cn(raisedSurface, 'flex w-64 flex-col gap-1 rounded-[8px] p-1.5')}
      >
        <Input
          aria-label="Field"
          autoFocus
          value={text}
          onChange={(event) => setText(event.target.value)}
          onKeyDown={(event: KeyboardEvent<HTMLInputElement>) => {
            if (event.key === 'Enter' && !event.nativeEvent.isComposing) {
              event.preventDefault();
              add(typed);
            }
          }}
          className="h-8 font-mono text-base md:text-[12px]"
        />
        {names.isLoading || waiting ? (
          <p role="status" className="text-ink-mid m-0 px-2 py-1.5 text-[12px]">
            {waiting ? `Reading field names in ${draft.retryIn} s…` : 'Reading field names…'}
          </p>
        ) : null}
        {names.error ? (
          <RefusalNotice
            key={names.errorUpdatedAt}
            subject="Field names couldn't load."
            failure={describeExploreFailure(names.error)}
            failedAt={names.errorUpdatedAt}
            onRetry={() => void names.refetch()}
            holdIn={draft.retryIn}
            className="border-0 px-2 py-1.5"
          />
        ) : null}
        {matches.length ? (
          <ul aria-label="Log fields" className="m-0 flex list-none flex-col p-0">
            {matches.map((name) => (
              <li key={name}>
                <button
                  type="button"
                  onClick={() => add(name)}
                  className={cn(
                    menuItem,
                    'hover:bg-fill-hover w-full border-0 bg-transparent text-left font-mono',
                    focusRing
                  )}
                >
                  <span className="truncate">{name}</span>
                </button>
              </li>
            ))}
          </ul>
        ) : null}
      </PopoverContent>
    </Popover>
  );
}

/**
 * One facet field: its name, a note when its values were cut at eight, and its values once the
 * read has them (`read` is missing while it reads or after it failed: then only the name shows).
 */
function FacetField({
  name,
  read,
  cut,
  filter,
  onPick,
  onRemove,
}: {
  name: string;
  read?: ExploreFacets['fields'][number];
  cut: boolean;
  filter: string;
  onPick?: Pick;
  onRemove?: () => void;
}) {
  const values = read?.values ?? [];
  return (
    <section aria-label={`Facet ${name}`} className="flex min-w-0 flex-col">
      <div className="flex min-h-5 items-center justify-between gap-2 pb-1 pl-1.5">
        <span className="flex min-w-0 items-baseline gap-2 text-[11px]">
          <span className="text-ink-mid truncate font-mono" title={name}>
            {name}
          </span>
          {cut ? <span className="text-ink-mid shrink-0">top {LOG_FACET_VALUES}</span> : null}
        </span>
        {onRemove ? (
          <button
            type="button"
            onClick={onRemove}
            aria-label={`Remove ${name}`}
            title={`Remove ${name}`}
            className={cn(
              'text-ink-mid hover:text-ink hover:bg-fill-hover inline-flex size-5 shrink-0 cursor-pointer items-center justify-center rounded-[4px] border-0 bg-transparent p-0',
              focusRing
            )}
          >
            <X aria-hidden className="size-2.5" />
          </button>
        ) : null}
      </div>
      {read && values.length === 0 ? (
        <p className="text-ink-mid m-0 px-1.5 text-[11px]">No values</p>
      ) : null}
      {values.length ? (
        <ul className="m-0 flex list-none flex-col p-0">
          {values.map(({ value, share }) => {
            const pickable = onPick && !read?.existsOnly && facetClause(name, value) !== null;
            const picked = pickable && isPicked(filter, name, value);
            return (
              <li key={value} className="flex min-w-0 items-center gap-0.5">
                <button
                  type="button"
                  disabled={!pickable}
                  aria-pressed={pickable ? picked : undefined}
                  title={pickable ? `Filter to ${value}; Alt-click to leave it out` : value}
                  onClick={(event) => onPick?.(name, value, event.altKey)}
                  className={cn(
                    'text-ink hover:bg-fill-hover relative flex h-[26px] min-w-0 flex-1 cursor-pointer items-baseline justify-between gap-2.5 overflow-hidden rounded-[6px] border-0 bg-transparent px-1.5 pt-[5px] text-left text-[12px] disabled:cursor-default disabled:hover:bg-transparent',
                    picked && 'bg-fill-selected hover:bg-fill-selected font-medium',
                    focusRing
                  )}
                >
                  <span
                    aria-hidden
                    className="bg-series-0 absolute bottom-0 left-0 h-0.5"
                    style={{ width: `${Math.min(1, Math.max(0, share)) * 100}%` }}
                  />
                  <span className="min-w-0 truncate font-mono">{value}</span>
                  <span className="text-ink-mid shrink-0 font-normal tabular-nums">
                    {shareText(share)}
                  </span>
                </button>
                {pickable ? (
                  <button
                    type="button"
                    onClick={() => onPick(name, value, true)}
                    aria-label={`Leave out ${value}`}
                    title={`Leave out ${value}`}
                    className={cn(
                      'text-ink-muted hover:text-ink hover:bg-fill-hover inline-flex size-[22px] shrink-0 cursor-pointer items-center justify-center rounded-[4px] border-0 bg-transparent p-0',
                      focusRing
                    )}
                  >
                    <Ban aria-hidden className="size-[11px]" />
                  </button>
                ) : null}
              </li>
            );
          })}
        </ul>
      ) : null}
    </section>
  );
}

/**
 * The Logs facets left of the results: each facet field's top eight values among the
 * run's logs with their shares. A click on a value narrows the draft to it and runs, a click on a
 * narrowed value takes it out again, and Alt-click or Leave out excludes it. **Add a field** adds a
 * field and reads the facets again. Where the list beside them would lose part of a log line
 * (`FACETS_COLUMN_FROM`), the facets open in a drawer from a **Facets** button. Only a raw logs run
 * the Logs builder can edit has facets.
 */
export function LogFacetsLayout({ draft, children }: ExploreTabProps & { children: ReactNode }) {
  const [measure, wide] = useWideElement(FACETS_COLUMN_FROM);
  const [sheet, setSheet] = useState(false);
  const [added, setAdded] = useState<string[]>([]);
  const { instanceId, readWorkspace, current } = draft;
  const queryClient = useQueryClient();
  // The Logs tab stays mounted while Explore is open, so the field names go when Explore closes.
  useEffect(
    () => () => queryClient.removeQueries({ queryKey: [FIELD_NAMES_QUERY, instanceId] }),
    [queryClient, instanceId]
  );
  const run = facetedRun(current?.document);
  const fields = [...new Set([...LOG_FACET_FIELDS, ...added])];
  const document = run && current?.window ? logFacetsDocument(run, current.window, fields) : null;
  const read = useQuery({
    queryKey: ['explore-log-facets', instanceId, current?.id, document],
    queryFn: document
      ? ({ signal }) =>
          // A field these logs don't have shows no values instead of failing the read.
          observeLogRead('facets', signal, () =>
            readExploreFacets(document, signal, readWorkspace, { optional: fields })
          )
      : skipToken,
    // While an added field is read, the same run's values stay; another run's never show.
    placeholderData: (previous, previousQuery) =>
      previousQuery?.queryKey[2] === current?.id ? previous : undefined,
    ...oneShot,
    // Read only on the open tab, and not while a refusal holds the page; a refused read
    // waits for Try again. Its refusal holds the page through the page's one read.
    enabled: (query) => draft.active && draft.retryIn === 0 && query.state.status !== 'error',
  });

  const builder = builderDocument(draft);
  const query = builder?.queries[0];
  const filter = typeof query?.filter === 'string' ? query.filter : '';
  // During a refusal's delay a pick changes the draft and waits for Run query (`ExploreDraft.pick`).
  const onPick: Pick | undefined =
    builder && query?.signal === 'logs'
      ? (field, value, exclude) => {
          const next = withFacetPick(builder, field, value, exclude);
          if (next) {
            setSheet(false);
            draft.pick(next);
          }
        }
      : undefined;

  const data = read.data;
  // The run's counts are due but a refusal holds the page: they read once its delay has passed.
  const waiting =
    document !== null &&
    draft.retryIn > 0 &&
    !read.isFetching &&
    !read.error &&
    (!data || read.isPlaceholderData);
  const cut = (name: string) =>
    data?.truncatedFields.length
      ? data.truncatedFields.includes(name)
      : Boolean(data?.truncated) &&
        (data?.fields.find((field) => field.name === name)?.values.length ?? 0) >= LOG_FACET_VALUES;
  const pane = run ? (
    <div className="flex min-w-0 flex-col gap-3.5">
      <AddField
        draft={draft}
        shown={fields}
        onAdd={(field) => setAdded((prior) => (fields.includes(field) ? prior : [...prior, field]))}
      />
      {read.isLoading || (draft.fetching && !data) || waiting ? (
        <p role="status" className="text-ink-mid m-0 px-1.5 text-[12px]">
          {waiting ? `Counting logs in ${draft.retryIn} s…` : 'Counting logs…'}
        </p>
      ) : null}
      {read.error ? (
        <RefusalNotice
          key={read.errorUpdatedAt}
          subject="Facets couldn't load."
          failure={describeExploreFailure(read.error)}
          failedAt={read.errorUpdatedAt}
          onRetry={() => void read.refetch()}
          holdIn={draft.retryIn}
          className="flex-col items-start"
        />
      ) : null}
      {fields.map((name) => (
        <FacetField
          key={name}
          name={name}
          read={data?.fields.find((field) => field.name === name)}
          cut={cut(name)}
          filter={filter}
          onPick={onPick}
          onRemove={
            added.includes(name)
              ? () => setAdded((prior) => prior.filter((field) => field !== name))
              : undefined
          }
        />
      ))}
    </div>
  ) : null;

  return (
    <div
      ref={measure}
      className={cn(
        'min-w-0',
        pane && wide && 'grid grid-cols-[15rem_minmax(0,1fr)] items-start gap-5'
      )}
    >
      {pane && wide ? (
        <aside
          aria-label="Facets"
          className="sticky top-2 max-h-[calc(100vh-4rem)] min-w-0 overflow-y-auto pb-2"
        >
          {pane}
        </aside>
      ) : null}
      <div className="flex min-w-0 flex-col gap-2">
        {pane && !wide ? (
          <button
            type="button"
            className={cn(outlinedButton, 'self-start')}
            onClick={() => setSheet(true)}
          >
            Facets
          </button>
        ) : null}
        {children}
      </div>
      {pane && !wide ? (
        <Drawer open={sheet} onOpenChange={setSheet}>
          <DrawerContent aria-describedby={undefined} className="px-4 pb-6">
            <DrawerTitle className="py-3 text-sm font-semibold">Facets</DrawerTitle>
            <div className="min-h-0 overflow-y-auto">{pane}</div>
          </DrawerContent>
        </Drawer>
      ) : null}
    </div>
  );
}
