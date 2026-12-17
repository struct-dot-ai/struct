import { useEffect, useRef, useState, type KeyboardEvent } from 'react';
import { Check, ChevronDown, Trash2 } from 'lucide-react';
import { toast } from 'sonner';
import { focusRing, outlinedButton, quietIconButton } from '../../redesign/classes';
import { ConfirmDialog } from '../../redesign/ConfirmDialog';
import { formatUtcTime } from '../../redesign/timeWords';
import { Popover, PopoverContent, PopoverTrigger } from '../../redesign/popover';
import { useRetryCountdown } from '../useRetryCountdown';
import { printDocument, type ExploreDocument } from '../../telemetry/explore-document';
import { describeExploreFailure } from '../../telemetry/explore-results';
import { cn } from '../../cn';
import { documentRange, EXPLORE_TABS, tabFor } from '../explore-tabs';
import {
  autoName,
  freeName,
  overRange,
  querySummary,
  sameQuery,
  SAVED_NAME_MAX,
  withoutRange,
} from './saved-documents';
import {
  isGone,
  useRecentRuns,
  useSavedQueryList,
  useSavedQueryWrites,
  writeProblem,
} from './useSavedQueries';
import type { ExploreDraft } from '../useExploreDraft';
import type { RecentRun } from './recent-runs';
import {
  useExplore,
  type SavedQuery,
  type SavedQueryUpdate,
  type SavedQueryVisibility,
} from '../source';

/** The saved query open in this tab, and the draft text Explore put there when it opened or saved. */
type OpenQuery = { query: SavedQuery; text: string };

const VISIBILITIES: ReadonlyArray<[SavedQueryVisibility, string]> = [
  ['private', 'Private'],
  ['team', 'Team'],
];

const rowClass = cn(
  'grid w-full cursor-pointer grid-cols-[minmax(0,1fr)_auto] items-baseline gap-2.5 rounded-[6px] border-0 bg-transparent px-2 py-1.5 text-left text-[12px] text-ink hover:bg-fill-hover',
  focusRing
);

function ListHeading({ left, right }: { left: string; right: string }) {
  return (
    <div className="text-ink-mid flex items-baseline justify-between gap-2 px-2 pb-1 pt-2 text-[11px]">
      <span>{left}</span>
      <span>{right}</span>
    </div>
  );
}

/**
 * A list read that failed, and Try again once its own delay and the page's hold have passed (no read
 * starts on Explore's page before then). Key it per failure so the countdown restarts.
 */
function ListProblem({
  error,
  failedAt,
  holdIn,
  hadList,
  reading,
  onRetry,
}: {
  error: unknown;
  failedAt: number;
  /** Seconds a refusal holds every read on the page (`ExploreDraft.retryIn`). */
  holdIn: number;
  hadList: boolean;
  reading: boolean;
  onRetry: () => void;
}) {
  const left = Math.max(useRetryCountdown(failedAt, describeExploreFailure(error).retryIn), holdIn);
  return (
    <div role="alert" className="flex items-center gap-2 px-2 py-1.5 text-[12px]">
      <span className="text-ink">
        {hadList ? 'The list could not be refreshed.' : 'Saved queries could not load.'}
      </span>
      <button
        type="button"
        className={outlinedButton}
        disabled={reading || left > 0}
        onClick={onRetry}
      >
        {left > 0 ? `Try again in ${left} s` : 'Try again'}
      </button>
    </div>
  );
}

/** Private | Team: one choice, arrow keys move it (a radio group). */
function VisibilityChoice({
  value,
  onChange,
  label,
  disabled,
}: {
  value: SavedQueryVisibility;
  onChange: (value: SavedQueryVisibility) => void;
  label: string;
  disabled: boolean;
}) {
  const group = useRef<HTMLDivElement>(null);
  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (!['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown'].includes(event.key)) {
      return;
    }
    event.preventDefault();
    const next = value === 'private' ? 'team' : 'private';
    onChange(next);
    group.current?.querySelector<HTMLButtonElement>(`[data-value="${next}"]`)?.focus();
  };
  return (
    <div
      ref={group}
      role="radiogroup"
      aria-label={label}
      title={label}
      onKeyDown={onKeyDown}
      className="border-edge flex flex-none gap-0.5 rounded-[6px] border p-0.5"
    >
      {VISIBILITIES.map(([choice, text]) => (
        <button
          key={choice}
          type="button"
          role="radio"
          data-value={choice}
          aria-checked={value === choice}
          tabIndex={value === choice ? 0 : -1}
          disabled={disabled}
          onClick={() => onChange(choice)}
          className={cn(
            'h-6 cursor-pointer rounded-[4px] border-0 px-2 text-[11px] disabled:cursor-default',
            value === choice
              ? 'bg-fill-selected text-ink font-medium'
              : 'text-ink-mid hover:text-ink bg-transparent',
            focusRing
          )}
        >
          {text}
        </button>
      ))}
    </div>
  );
}

/** Recent · your runs: read from the browser when the menu opens. */
function RecentRuns({
  runs,
  onOpen,
}: {
  runs: readonly RecentRun[];
  onOpen: (run: RecentRun) => void;
}) {
  return (
    <>
      <ListHeading left="Recent" right="your runs" />
      {runs.length === 0 ? (
        <p className="text-ink-mid m-0 px-2 py-1.5 text-[12px]">No runs yet.</p>
      ) : (
        <ul className="m-0 list-none p-0">
          {runs.map((run) => (
            <li key={`${run.at}:${querySummary(run.document)}`}>
              <button type="button" className={rowClass} onClick={() => onOpen(run)}>
                <span className="min-w-0 truncate font-mono text-[11px]">
                  {querySummary(run.document)}
                </span>
                <span
                  className="text-ink-mid whitespace-nowrap text-[11px]"
                  title={`${formatUtcTime(run.at, true)} UTC`}
                >
                  {formatUtcTime(run.at)}
                </span>
              </button>
            </li>
          ))}
        </ul>
      )}
    </>
  );
}

/**
 * The Saved menu in a tab's query field: name and save the draft (private by default,
 * or for the team), save changes to your own open query, and open one of the tab's saved queries
 * or your recent runs, which runs it at once over the range in view. A saved query keeps the query,
 * not the range.
 */
export function SavedMenu({ draft }: { draft: ExploreDraft }) {
  const [menuOpen, setMenuOpen] = useState(false);
  const [everOpened, setEverOpened] = useState(false);
  const [openQuery, setOpenQuery] = useState<OpenQuery | null>(null);
  const [name, setName] = useState('');
  // The field as typed now: a save that ends closes the menu only when it saved what is typed.
  const latestName = useRef(name);
  const typeName = (value: string) => {
    latestName.current = value;
    setName(value);
  };
  const [visibility, setVisibility] = useState<SavedQueryVisibility>('private');
  const [problem, setProblem] = useState<string | null>(null);
  const [recentRuns, setRecentRuns] = useState<RecentRun[]>([]);
  const [deleting, setDeleting] = useState<SavedQuery | null>(null);
  const [deleteProblem, setDeleteProblem] = useState<string | null>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const { list, reread, waiting, owed } = useSavedQueryList(draft, everOpened);
  const { create, update, remove } = useSavedQueryWrites(reread);
  const recent = useRecentRuns();
  // Without the server's saved queries, the menu lists the recent runs only.
  const canSave = useExplore().savedQueries !== undefined;
  const tabLabel = EXPLORE_TABS.find((tab) => tab.id === draft.tab)?.label ?? '';

  // Every new run of this tab is one of your recent runs.
  const recorded = useRef<number | null>(null);
  const { record } = recent;
  const run = draft.current;
  const tab = draft.tab;
  useEffect(() => {
    if (!run || recorded.current === run.id) {
      return;
    }
    recorded.current = run.id;
    record({ tab, document: run.document, at: Date.now() });
  }, [run, tab, record]);

  // Explore put something else in the draft (a new query, a link, another tab's pick): no saved
  // query is open here any more. A typed edit or a pick keeps it open, as edited.
  const replaced = openQuery !== null && !draft.edited && draft.text !== openQuery.text;
  const listed = list.data?.find((query) => query.id === openQuery?.query.id);
  // A list read after it was opened or saved no longer holds it: deleted, or made private by its
  // owner. Only such a list says so: a save's answer is the query until the list read after the
  // save answers, which waits while a refusal holds the page (`owed`) and is on its way until then.
  const vanished = openQuery !== null && list.isSuccess && !list.isFetching && !owed && !listed;
  if (replaced || vanished) {
    // Adjusted while rendering, so no frame shows the old query: the next render has none open.
    setOpenQuery(null);
  }
  // The list's copy, unless the copy a save just answered with is newer (the list rereads after it).
  const latest =
    openQuery && listed && listed.updatedAt >= openQuery.query.updatedAt
      ? listed
      : openQuery?.query;
  const current = latest && !replaced && !vanished ? latest : null;
  const edited = current !== null && !sameQuery(current.document, draft.document);
  // Set as a save starts, before any render: a second click in the same moment sends nothing.
  const sending = useRef(false);
  // Counts what was opened from the menu. A save's answer changes what is open only if nothing else
  // was opened while it was on its way; a typed edit meanwhile still keeps the saved query open.
  const opened = useRef(0);
  const pending = create.isPending || update.isPending;

  const typed = name.trim();
  const renamed = current !== null && typed !== '' && typed !== current.name;
  const reshared = current !== null && visibility !== current.visibility;
  const canSaveChanges =
    current?.mine === true && draft.document !== null && (edited || renamed || reshared);

  const resetForm = () => {
    typeName(current ? current.name : autoName(draft.tab, draft.document));
    setVisibility(current?.mine ? current.visibility : 'private');
    setProblem(null);
  };

  const onOpenChange = (next: boolean) => {
    setMenuOpen(next);
    if (!next) {
      return;
    }
    resetForm();
    setRecentRuns(recent.read().filter((run) => run.tab === draft.tab));
    if (everOpened) {
      reread();
    }
    setEverOpened(true);
  };

  /**
   * Opens a document in its tab over the range in view, and runs it; while a refusal holds the
   * page, Explore puts it in the draft and Run query sends it later, as with any pick.
   */
  const openDocument = (document: ExploreDocument, query: SavedQuery | null) => {
    const range = documentRange(draft.document) ??
      documentRange(draft.current?.document ?? null) ?? { last: '1h' };
    const placed = overRange(document, range);
    const tab = tabFor(placed);
    opened.current += 1;
    draft.place(tab, placed, true);
    setOpenQuery(query && tab === draft.tab ? { query, text: printDocument(placed) } : null);
    setMenuOpen(false);
  };

  /** Whether what was open as a save started is open still. */
  const stillOpen = () => {
    const at = opened.current;
    return () => opened.current === at;
  };

  /** A failed save's problem: in the menu, or, once something else is open, in a notice naming it. */
  const tell = (still: () => boolean, subject: string, problem: string) => {
    if (still()) {
      setProblem(problem);
    } else {
      toast.error(`${subject}: ${problem}`);
    }
  };

  const saveNew = () => {
    const document = draft.document;
    if (!document || pending || sending.current) {
      return;
    }
    sending.current = true;
    const taken = (list.data ?? []).map((query) => query.name);
    const text = draft.text;
    const sent = name;
    const still = stillOpen();
    const named = freeName(typed || autoName(draft.tab, document), taken);
    setProblem(null);
    create.mutate(
      {
        name: named,
        signal: tabFor(document),
        visibility,
        document: withoutRange(document),
      },
      {
        onSuccess: (query) => {
          toast.success('Query saved');
          if (still()) {
            setOpenQuery(query.signal === draft.tab ? { query, text } : null);
            setMenuOpen(latestName.current !== sent);
          }
        },
        onError: (error) =>
          tell(still, named, writeProblem(error, 'The query was not saved. Try again.')),
        onSettled: () => {
          sending.current = false;
        },
      }
    );
  };

  const saveChanges = () => {
    const document = draft.document;
    if (!current?.mine || !document || pending || sending.current) {
      return;
    }
    sending.current = true;
    const body: SavedQueryUpdate = {};
    if (renamed) {
      body.name = typed;
    }
    if (reshared) {
      body.visibility = visibility;
    }
    if (edited) {
      body.document = withoutRange(document);
      body.signal = tabFor(document);
    }
    const text = draft.text;
    const sent = name;
    const still = stillOpen();
    const subject = current.name;
    setProblem(null);
    update.mutate(
      { id: current.id, body },
      {
        onSuccess: (query) => {
          toast.success('Changes saved');
          if (still()) {
            setOpenQuery(query.signal === draft.tab ? { query, text } : null);
            setMenuOpen(latestName.current !== sent);
          }
        },
        onError: (error) => {
          if (isGone(error)) {
            if (still()) {
              setOpenQuery(null);
            }
            tell(still, subject, 'This query is no longer saved. Save it as a new one.');
            return;
          }
          tell(still, subject, writeProblem(error, 'The changes were not saved. Try again.'));
        },
        onSettled: () => {
          sending.current = false;
        },
      }
    );
  };

  const confirmDelete = () => {
    if (!deleting || remove.isPending) {
      return;
    }
    const id = deleting.id;
    setDeleteProblem(null);
    remove.mutate(id, {
      onSuccess: () => {
        if (openQuery?.query.id === id) {
          setOpenQuery(null);
        }
        setDeleting(null);
        toast.success('Saved query deleted');
      },
      onError: (error) => setDeleteProblem(writeProblem(error, 'It was not deleted. Try again.')),
    });
  };

  const rows = list.data ?? [];
  return (
    <>
      <Popover open={menuOpen} onOpenChange={onOpenChange}>
        <PopoverTrigger asChild>
          <button
            ref={trigger}
            type="button"
            className={cn(
              'inline-flex h-8 min-w-0 max-w-[200px] flex-none cursor-pointer items-center gap-1.5 rounded-[6px] border px-2.5 text-[11px] transition-colors',
              menuOpen || current
                ? 'border-edge-strong bg-fill-selected text-ink'
                : 'border-edge text-ink-mid hover:bg-fill-hover hover:text-ink bg-transparent',
              current && 'font-medium',
              focusRing
            )}
          >
            <span className="min-w-0 truncate">
              {current ? current.name : canSave ? 'Saved' : 'Recent'}
            </span>
            {edited ? (
              <>
                {' '}
                <span className="text-ink-mid shrink-0 font-normal">edited</span>
              </>
            ) : null}
            <ChevronDown aria-hidden className="size-3 shrink-0" />
          </button>
        </PopoverTrigger>
        <PopoverContent
          align="end"
          aria-label={canSave ? 'Saved queries' : 'Recent queries'}
          collisionPadding={8}
          className="skin:p-1.5 w-[460px] max-w-[calc(100vw-16px)] p-1.5"
        >
          {canSave ? (
            <>
              <form
                className="flex flex-wrap items-center gap-2 px-0.5 pb-1.5 pt-0.5"
                onSubmit={(event) => {
                  event.preventDefault();
                  saveNew();
                }}
              >
                <input
                  type="text"
                  aria-label="Name for this query"
                  value={name}
                  maxLength={SAVED_NAME_MAX}
                  autoComplete="off"
                  onChange={(event) => typeName(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key !== 'Enter') {
                      return;
                    }
                    // Plain Enter saves, except while an input method is composing a word; a modified
                    // Enter saves nothing (⌘↵ or Ctrl↵ is Explore's run shortcut).
                    event.preventDefault();
                    const modified =
                      event.ctrlKey || event.metaKey || event.altKey || event.shiftKey;
                    if (!modified && !event.nativeEvent.isComposing) {
                      saveNew();
                    }
                  }}
                  className={cn(
                    'border-edge-control text-ink h-[30px] min-w-0 flex-1 basis-[180px] rounded-[6px] border bg-transparent px-2 text-[16px] md:text-[12px]',
                    focusRing
                  )}
                />
                <VisibilityChoice
                  value={visibility}
                  onChange={setVisibility}
                  label={current?.mine ? 'Who can see this query' : 'Who can see it once saved'}
                  disabled={pending}
                />
                {canSaveChanges ? (
                  <button
                    type="button"
                    className={outlinedButton}
                    disabled={pending}
                    onClick={saveChanges}
                  >
                    Save changes
                  </button>
                ) : null}
                <button
                  type="submit"
                  className={cn(outlinedButton, current && 'font-normal')}
                  disabled={pending || !draft.document}
                >
                  {current ? 'Save as new' : 'Save'}
                </button>
              </form>
              {problem ? (
                <p role="alert" className="text-status m-0 px-1.5 pb-1.5 text-[12px]">
                  {problem}
                </p>
              ) : null}
              <div aria-hidden className="bg-hair mb-0.5 h-px" />
            </>
          ) : null}
          <div className="max-h-[min(60vh,420px)] overflow-y-auto">
            {canSave ? <ListHeading left="Saved" right={tabLabel} /> : null}
            {list.isLoading || waiting ? (
              <p role="status" className="text-ink-mid m-0 px-2 py-1.5 text-[12px]">
                {waiting
                  ? `Reading saved queries in ${draft.retryIn} s…`
                  : 'Loading saved queries…'}
              </p>
            ) : null}
            {list.isError ? (
              <ListProblem
                key={list.errorUpdatedAt}
                error={list.error}
                failedAt={list.errorUpdatedAt}
                holdIn={draft.retryIn}
                hadList={list.data !== undefined}
                reading={list.isFetching}
                onRetry={() => void list.refetch()}
              />
            ) : null}
            {list.isSuccess && rows.length === 0 ? (
              <p className="text-ink-mid m-0 px-2 py-1.5 text-[12px]">No saved queries.</p>
            ) : null}
            {rows.length > 0 ? (
              <ul className="m-0 list-none p-0">
                {rows.map((query) => (
                  <li key={query.id} className="group flex items-center gap-1">
                    <button
                      type="button"
                      className={cn(
                        rowClass,
                        'min-w-0 flex-1',
                        current?.id === query.id && 'bg-fill-selected'
                      )}
                      onClick={() => openDocument(query.document, query)}
                    >
                      <span className="flex min-w-0 flex-col gap-0.5">
                        <span className="flex min-w-0 items-center gap-1.5">
                          <span className="min-w-0 truncate">{query.name}</span>
                          {current?.id === query.id ? (
                            <>
                              <Check aria-hidden className="size-3 shrink-0" />
                              <span className="sr-only">(open)</span>
                            </>
                          ) : null}
                        </span>
                        <span className="text-ink-mid min-w-0 truncate font-mono text-[10px]">
                          {querySummary(query.document)}
                        </span>
                      </span>
                      <span className="text-ink-mid max-w-[150px] truncate whitespace-nowrap text-right text-[11px]">
                        {query.mine ? 'You' : query.ownerName} ·{' '}
                        {query.visibility === 'team' ? 'Team' : 'Private'}
                      </span>
                    </button>
                    {query.canDelete ? (
                      <button
                        type="button"
                        aria-label={`Delete ${query.name}`}
                        className={cn(
                          quietIconButton,
                          'text-ink-mid hover:text-ink opacity-100 sm:opacity-0 sm:group-focus-within:opacity-100 sm:group-hover:opacity-100'
                        )}
                        onClick={() => {
                          setDeleteProblem(null);
                          setDeleting(query);
                          setMenuOpen(false);
                        }}
                      >
                        <Trash2 aria-hidden className="size-3.5" />
                      </button>
                    ) : null}
                  </li>
                ))}
              </ul>
            ) : null}
            <RecentRuns runs={recentRuns} onOpen={(run) => openDocument(run.document, null)} />
          </div>
        </PopoverContent>
      </Popover>
      <ConfirmDialog
        open={deleting !== null}
        onOpenChange={(next) => {
          if (!next && !remove.isPending) {
            setDeleting(null);
          }
        }}
        title="Delete saved query?"
        subject={deleting?.name}
        facts={
          deleting && !deleting.mine
            ? [{ label: 'Saved by', value: deleting.ownerName }]
            : undefined
        }
        confirmLabel="Delete"
        destructive
        pending={remove.isPending}
        error={deleteProblem ?? undefined}
        onConfirm={confirmDelete}
        returnFocus={trigger}
      />
    </>
  );
}
