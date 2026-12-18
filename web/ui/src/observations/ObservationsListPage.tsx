import { useLayoutEffect, useMemo, useRef, useState } from 'react';
import type { ReactNode } from 'react';
import { Link, useSearchParams } from 'react-router-dom';
import { focusRing } from '../redesign/classes';
import { InfoMark } from '../redesign/InfoMark';
import { MoreMenu, MoreMenuItem } from '../redesign/MoreMenu';
import { PageHeader } from '../redesign/PageHeader';
import { Pager } from '../redesign/Pager';
import { SearchField } from '../redesign/SearchField';
import { EmptyState, LoadingState } from '../redesign/states';
import { ObservationError as ErrorState } from './ObservationError';
import { useSheetScrollContainer } from '../shell/sheet-context';
import { observationsPath } from './listLink';
import { cn } from '../cn';
import { useObservations } from './source';
import { AddObservationPanel } from './AddObservationPanel';
import { CodePointSection, ServicesSection } from './FiltersPane';
import {
  codeTree,
  isFiltered,
  narrow,
  pageOf,
  readFilters,
  serviceOptions,
  stateOptions,
  toItems,
  treeKeysAbove,
  writeFilters,
} from './listFilters';
import { ObservationsListTable } from './ObservationsListTable';
import { STATE_WORDS } from './observationState';
import { StateDot } from './StateDot';
import {
  DEFINITION_READS,
  DEFINITIONS_PAGE_SIZE,
  useObservationDefinitions,
} from './useObservationDefinitions';
import { LIST_LIMIT, useObservationList } from './useObservationList';
import type { ListFilters, StateOption, TreeLine } from './listFilters';

// A container: the table inside picks its columns by this box's width.
const box = 'border-edge @container overflow-hidden rounded-[8px] border';
const quietButton = cn(
  'text-ink hover:bg-fill-hover inline-flex h-6 cursor-pointer items-center rounded-[6px] border border-edge-control bg-transparent px-2.5 text-[11px]',
  focusRing
);
const full = new Intl.NumberFormat('en-US');

/**
 * The filters sit beside the table from 1024 px wide, where the code point section starts open;
 * below that they sit above it and both sections start shut.
 */
function wideScreen() {
  return typeof window === 'undefined' || !window.matchMedia
    ? true
    : window.matchMedia('(min-width: 1024px)').matches;
}

function codeNote(unread: number) {
  const notes = ['The function each observation hooks, and the point in it, from its definition.'];
  if (unread) {
    notes.push(
      `A dash marks one not read: the definitions of at most ${full.format(DEFINITION_READS * DEFINITIONS_PAGE_SIZE)} observations are read, largest service and environment pairs first, and a preview that has ended no longer lists its definition.`
    );
  }
  return notes.join(' ');
}

function FootAlert({ text, onRetry, busy }: { text: string; onRetry: () => void; busy: boolean }) {
  return (
    <p role="alert" className="text-ink-mid mt-3 flex items-center gap-3 text-[12px]">
      {text}
      <button type="button" className={quietButton} onClick={onRetry} disabled={busy}>
        Try again
      </button>
    </p>
  );
}

/** Under the table: a later page of the list, or a scope's definitions, that could not be read. */
function ListFoot({
  list,
  definitions,
  noun,
}: {
  list: ReturnType<typeof useObservationList>;
  definitions: ReturnType<typeof useObservationDefinitions>;
  noun: string;
}) {
  return (
    <>
      {list.error ? (
        <FootAlert
          text={`Could not load every ${noun}.`}
          onRetry={list.retry}
          busy={list.retrying}
        />
      ) : null}
      {definitions.failed ? (
        <FootAlert
          text="Could not read every code point."
          onRetry={definitions.retry}
          busy={definitions.retrying}
        />
      ) : null}
    </>
  );
}

function CountLine({
  count,
  noun,
  capped,
  children,
}: {
  count: number;
  noun: string;
  capped: boolean;
  children?: ReactNode;
}) {
  return (
    <div className="flex min-h-6 flex-wrap items-center justify-between gap-x-5 gap-y-1.5 pb-2.5 pt-1">
      <span className="text-ink inline-flex items-center gap-1.5 text-[13px] font-medium tabular-nums">
        {full.format(count)} {count === 1 ? noun : `${noun}s`}
        {capped ? (
          <InfoMark label="About this list">
            {`The list holds the workspace's first ${full.format(LIST_LIMIT)} ${noun}s.`}
          </InfoMark>
        ) : null}
      </span>
      {children}
    </div>
  );
}

function ListMenu() {
  return (
    <MoreMenu label="More">
      <MoreMenuItem asChild>
        <Link to={`${observationsPath}/history`}>History</Link>
      </MoreMenuItem>
      <MoreMenuItem asChild>
        <Link to={`${observationsPath}?previews=1`}>Previews</Link>
      </MoreMenuItem>
    </MoreMenu>
  );
}

function StateDots({
  options,
  onPick,
}: {
  options: StateOption[];
  onPick: (option: StateOption) => void;
}) {
  return (
    <div
      role="group"
      aria-label="State"
      className="flex flex-wrap items-center justify-end gap-0.5"
    >
      {options.map((option) => (
        <button
          key={option.state}
          type="button"
          aria-pressed={option.picked}
          onClick={() => onPick(option)}
          className={cn(
            'text-ink hover:bg-fill-hover inline-flex h-6 cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-[6px] border-0 bg-transparent px-2 text-[11px]',
            option.picked && 'bg-fill-selected font-medium',
            focusRing
          )}
        >
          <StateDot state={option.state} />
          {STATE_WORDS[option.state]}
          <span className="text-ink-mid tabular-nums">{full.format(option.count)}</span>
        </button>
      ))}
    </div>
  );
}

function ObservationsView() {
  const [params, setParams] = useSearchParams();
  const filters = useMemo(() => readFilters(params), [params]);
  const source = useObservations();
  const list = useObservationList(source, { previews: false });
  const definitions = useObservationDefinitions(
    source,
    list.rows,
    list.complete || Boolean(list.error)
  );
  const items = useMemo(
    () => toItems(list.rows, definitions.codePoints),
    [list.rows, definitions.codePoints]
  );
  const narrowed = useMemo(() => narrow(items, filters), [items, filters]);
  const [servicesOpen, setServicesOpen] = useState(false);
  const [codeOpen, setCodeOpen] = useState(wideScreen);
  const [allServices, setAllServices] = useState(false);
  const [treeOpen, setTreeOpen] = useState<ReadonlySet<string>>(
    () => new Set(treeKeysAbove(filters.code))
  );

  const update = (change: Partial<ListFilters>, replace = false) =>
    setParams((current) => writeFilters(current, { ...readFilters(current), page: 1, ...change }), {
      replace,
    });
  const services = serviceOptions(items, narrowed.forServices, filters.services, allServices);
  const tree = codeTree(narrowed.forTree, treeOpen, filters.code);
  const states = stateOptions(narrowed.forStates, filters.state);
  const page = pageOf(narrowed.shown, filters.page);
  const toggleLine = (line: TreeLine) =>
    setTreeOpen((open) => {
      const next = new Set(open);
      if (!next.delete(line.key)) {
        next.add(line.key);
      }
      return next;
    });
  const pickLine = (line: TreeLine) => {
    update({ code: line.picked ? null : line.pick });
    if (!line.picked && line.opens && !line.open) {
      toggleLine(line);
    }
  };
  const clearAll = () => update({ q: '', services: [], code: null, state: null });

  // Until every page is in, and the definitions a code point pick or a search reads, an empty
  // result may still fill, so it does not yet say that nothing matches.
  const pending =
    (!list.complete && !list.error) ||
    (Boolean(filters.code || filters.q.trim()) && !definitions.settled);
  const resultsRef = useRef<HTMLDivElement>(null);
  const sheetRef = useSheetScrollContainer();
  const shownPage = useRef(page.at);
  useLayoutEffect(() => {
    if (shownPage.current === page.at) {
      return;
    }
    shownPage.current = page.at;
    const results = resultsRef.current;
    if (!results) {
      return;
    }
    // On a wide screen the results pane scrolls itself; on a phone the sheet scrolls the page,
    // and comes back only as far as the results' top.
    results.scrollTop = 0;
    const sheetTop = sheetRef?.current?.getBoundingClientRect().top;
    if (sheetTop !== undefined && results.getBoundingClientRect().top < sheetTop) {
      results.scrollIntoView({ block: 'start' });
    }
  }, [page.at, sheetRef]);

  let results: ReactNode;
  if (narrowed.shown.length) {
    results = (
      <div className={box}>
        <ObservationsListTable
          items={page.rows}
          codeSettled={definitions.settled}
          codeNote={codeNote(definitions.unread)}
        />
        <Pager
          from={page.from}
          to={page.to}
          total={narrowed.shown.length}
          hasPrevious={page.at > 1}
          hasNext={page.at < page.pages}
          onPrevious={() => update({ page: page.at - 1 })}
          onNext={() => update({ page: page.at + 1 })}
        />
      </div>
    );
  } else if (pending) {
    results = <LoadingState size="pane" rows={4} label="Loading observations" />;
  } else {
    results = (
      <div className={cn(box, 'text-ink-mid flex items-center gap-3 px-4 py-3.5 text-[12px]')}>
        <span>No observations match</span>
        {isFiltered(filters) ? (
          <button type="button" className={quietButton} onClick={clearAll}>
            Clear filters
          </button>
        ) : null}
      </div>
    );
  }

  let body: ReactNode;
  if (list.loading) {
    body = <LoadingState size="pane" rows={8} label="Loading observations" />;
  } else if (list.error && !list.rows.length) {
    body = (
      <ErrorState
        size="pane"
        error={list.error}
        title="Couldn't load observations"
        onRetry={list.retry}
        retrying={list.retrying}
      />
    );
  } else if (list.complete && !items.length) {
    body = <EmptyState size="pane" title="No observations yet" />;
  } else {
    body = (
      <>
        <CountLine count={narrowed.shown.length} noun="observation" capped={list.capped}>
          <StateDots
            options={states}
            onPick={(option) => update({ state: option.picked ? null : option.state })}
          />
        </CountLine>
        {results}
        <ListFoot list={list} definitions={definitions} noun="observation" />
      </>
    );
  }

  return (
    <div className="flex flex-col lg:h-full">
      <PageHeader
        title="Observations"
        actions={
          <>
            <AddObservationPanel services={filters.services} code={filters.code} />
            <ListMenu />
          </>
        }
      />
      <SearchField
        label="Search observations, modules and functions"
        value={filters.q}
        onChange={(q) => update({ q }, true)}
        width="full"
        className="mb-3.5"
      />
      <div className="flex min-h-0 flex-1 flex-col lg:flex-row">
        <div
          role="group"
          aria-label="Filters"
          className="border-edge flex-none border-b pb-3 lg:w-[340px] lg:max-w-[45%] lg:overflow-y-auto lg:border-b-0 lg:border-r lg:pb-6 lg:pr-3.5"
        >
          <ServicesSection
            options={services.options}
            picked={filters.services}
            hidden={services.hidden}
            showAll={allServices}
            open={servicesOpen}
            onToggle={() => setServicesOpen((open) => !open)}
            onPick={(name) =>
              update({
                services: filters.services.includes(name)
                  ? filters.services.filter((service) => service !== name)
                  : [...filters.services, name],
              })
            }
            onClear={() => update({ services: [] })}
            onShowAll={setAllServices}
          />
          <div aria-hidden="true" className="bg-hair my-2 h-px" />
          <CodePointSection
            lines={tree}
            pick={filters.code}
            open={codeOpen}
            loading={!definitions.settled && definitions.codePoints.size === 0}
            onToggle={() => setCodeOpen((open) => !open)}
            onToggleLine={toggleLine}
            onPick={pickLine}
            onClear={() => update({ code: null })}
          />
        </div>
        <div
          ref={resultsRef}
          className="min-w-0 flex-1 pt-4 lg:overflow-y-auto lg:pb-8 lg:pl-7 lg:pt-0"
        >
          {body}
        </div>
      </div>
    </div>
  );
}

function PreviewsView() {
  const source = useObservations();
  const list = useObservationList(source, { previews: true });
  const definitions = useObservationDefinitions(
    source,
    list.rows,
    list.complete || Boolean(list.error)
  );
  const items = useMemo(
    () => toItems(list.rows, definitions.codePoints),
    [list.rows, definitions.codePoints]
  );
  let body: ReactNode;
  if (list.loading) {
    body = <LoadingState size="pane" rows={4} label="Loading previews" />;
  } else if (list.error && !list.rows.length) {
    body = (
      <ErrorState
        size="pane"
        error={list.error}
        title="Couldn't load previews"
        onRetry={list.retry}
        retrying={list.retrying}
      />
    );
  } else if (!items.length) {
    body = list.complete ? (
      <EmptyState size="pane" title="No previews running or ended in the last 5 minutes" />
    ) : (
      <LoadingState size="pane" rows={4} label="Loading previews" />
    );
  } else {
    body = (
      <>
        <CountLine count={items.length} noun="preview" capped={list.capped} />
        <div className={box}>
          <ObservationsListTable
            previews
            items={items}
            codeSettled={definitions.settled}
            codeNote={codeNote(definitions.unread)}
          />
        </div>
        <ListFoot list={list} definitions={definitions} noun="preview" />
      </>
    );
  }
  return (
    <div className="flex flex-col">
      <PageHeader back={{ label: 'Observations', to: observationsPath }} title="Previews" />
      {body}
    </div>
  );
}

/**
 * The Observations list: one table of every observation in the catalog, narrowed by
 * one search, the Services and Code point pane and the state dots, 50 a page. Previews, reached
 * from the list's menu, are the same table for the previews running or ended in the last five
 * minutes (`?previews=1`).
 */
export function ObservationsListPage() {
  const [params] = useSearchParams();
  return params.get('previews') === '1' ? <PreviewsView /> : <ObservationsView />;
}
