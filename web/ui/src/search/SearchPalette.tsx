import {
  type ComponentProps,
  type ComponentType,
  type MouseEvent,
  type ReactNode,
  useEffect,
  useId,
  useRef,
  useState,
} from 'react';
import {
  ArrowLeft,
  ArrowRight,
  BellRing,
  CircleCheck,
  CircleDot,
  LockKeyhole,
  Search,
  Telescope,
  TriangleAlert,
} from 'lucide-react';
import { Command, CommandGroup, CommandInput, CommandItem, CommandList } from '../redesign/command';
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogTitle,
  DialogTrigger,
} from '../redesign/dialog';
import { Tooltip, TooltipContent, TooltipTrigger } from '../redesign/tooltip';
import { mayLeave, useGuardedNavigate } from '../redesign/useLeaveGuard';
import { cn } from '../cn';
import { isObservationStatus, observationStatuses } from './observationStatus';
import type { SearchItem, SearchRequest, SearchState } from './query';

export type SearchCategory = {
  label: string;
  plural: string;
  icon: typeof Search;
};

export const searchCategories = {
  observation: { label: 'Observation', plural: 'Observations', icon: Telescope },
  monitor: { label: 'Monitor', plural: 'Monitors', icon: BellRing },
};

const skipReasons = {
  scope: 'not available',
  timeout: 'timed out',
  error: 'could not load',
};

const keyStyle =
  'bg-muted text-muted-foreground border-border rounded border px-1 font-mono text-[10px] leading-4';
const rowStyle = 'mx-1 min-h-9 cursor-pointer rounded-md px-2.5 py-1.5';
const SEARCH_DEBOUNCE_MS = 150;
const MAX_SEARCH_QUERY_LENGTH = 200;

type Jump = { title: string; url: string };
export type SearchTriggerProps = {
  jumps: readonly Jump[];
  isCollapsed: boolean;
  className: string;
  onNavigate: () => void;
  compact?: boolean;
};

export type SearchDataProps<Type extends string, Context> = {
  context: Context;
  request: SearchRequest<Type>;
  children: (state: SearchState<Type>) => ReactNode;
};

type Source<Type extends string, Context> = {
  context: Context;
  data: ComponentType<SearchDataProps<Type, Context>>;
  categories: Record<Type, SearchCategory>;
  isAllowedType?: (type: Type) => boolean;
  labels: {
    search: string;
    title: string;
    description: string;
    placeholder: string;
    progress: string;
    options: string;
  };
};

function highlight(title: string, query: string) {
  if (!query) {
    return title;
  }
  const match = new RegExp(query.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'), 'iu').exec(title);
  if (!match) {
    return title;
  }
  return (
    <>
      {title.slice(0, match.index)}
      <mark className="bg-primary/15 text-foreground rounded-sm font-semibold">{match[0]}</mark>
      {title.slice(match.index + match[0].length)}
    </>
  );
}

function ResultStatus({ item }: { item: SearchItem<string> }) {
  const { status } = item;
  if (!status) {
    return null;
  }
  if (item.type === 'observation') {
    if (!isObservationStatus(status)) {
      return null;
    }
    const { icon: Icon, color, label } = observationStatuses[status];
    return <Icon className={cn('size-4', color)} role="img" aria-label={label} />;
  }
  let Icon = CircleDot;
  let color = 'text-muted-foreground';
  if (['resolved', 'completed', 'succeeded', 'healthy', 'ok'].includes(status)) {
    Icon = CircleCheck;
    color = 'text-emerald-600';
  } else if (['firing', 'failed', 'error'].includes(status)) {
    Icon = TriangleAlert;
    color = 'text-destructive';
  }
  return <Icon className={cn('size-4', color)} role="img" aria-label={status.replace(/_/g, ' ')} />;
}

function OpenItem({
  open,
  disabled,
  ...props
}: Pick<ComponentProps<typeof CommandItem>, 'children' | 'disabled' | 'value'> & {
  open: (newTab?: boolean) => void;
}) {
  function openTab(event: MouseEvent<HTMLDivElement>) {
    event.preventDefault();
    event.stopPropagation();
    if (!disabled) {
      open(true);
    }
  }

  return (
    <CommandItem
      {...props}
      className={rowStyle}
      disabled={disabled}
      onSelect={() => open()}
      onClickCapture={(event) => {
        if (event.metaKey || event.ctrlKey) {
          openTab(event);
        }
      }}
      onAuxClick={(event) => {
        if (event.button === 1) {
          openTab(event);
        }
      }}
    />
  );
}

function ResultLabel({
  item,
  query,
  category,
}: {
  item: SearchItem<string>;
  query: string;
  category: SearchCategory;
}) {
  const { icon: Icon, label } = category;
  const context = [item.snippet, ...Object.values(item.context ?? {})].filter(Boolean).join(' · ');
  return (
    <>
      <Icon className="size-4" role="img" aria-label={label} />
      <div className="min-w-0 flex-1">
        <div className={cn('truncate', item.type === 'observation' && 'font-mono text-xs')}>
          {highlight(item.title, query)}
        </div>
        {context ? <div className="text-muted-foreground truncate text-xs">{context}</div> : null}
      </div>
      {item.visibility === 'private' ? (
        <LockKeyhole className="size-3.5" role="img" aria-label="Private" />
      ) : null}
      <ResultStatus item={item} />
    </>
  );
}

function ListNotice(props: Pick<ComponentProps<'p'>, 'children' | 'id'>) {
  return <p {...props} className="text-muted-foreground px-3 py-3 text-sm" role="status" />;
}

function PaletteBody<Type extends string, Context>({
  context,
  categories,
  labels,
  data: Data,
  isAllowedType = () => true,
  jumps,
  shortcut,
  close,
  onNavigate,
  inputRef,
}: Source<Type, Context> &
  Pick<SearchTriggerProps, 'jumps' | 'onNavigate'> & {
    shortcut: string;
    close: () => void;
    inputRef: React.RefObject<HTMLInputElement | null>;
  }) {
  // A result opened in this tab leaves the page, so a page with a draft asks first (useLeaveGuard).
  const navigate = useGuardedNavigate();
  const [query, setQuery] = useState('');
  const [debounced, setDebounced] = useState('');
  const [selectedPage, setPage] = useState<SearchRequest<Type>['page']>(null);
  const page = selectedPage && !isAllowedType(selectedPage.type) ? null : selectedPage;
  const lengthMessage = useId();
  const modifiedEnter = useRef(false);
  const emptyQuery = query === '';
  const tooLong = Array.from(query).length > MAX_SEARCH_QUERY_LENGTH;
  const request = {
    query,
    page,
    enabled: !emptyQuery && !tooLong && query === debounced,
  };

  useEffect(() => {
    const timer = window.setTimeout(() => setDebounced(query), SEARCH_DEBOUNCE_MS);
    return () => window.clearTimeout(timer);
  }, [query]);

  function renderResults({ search, recents, record }: SearchState<Type>) {
    const results = search.data;
    const searchBusy =
      !emptyQuery && !tooLong && (query !== debounced || search.isPending || search.isFetching);
    const showSearchError = !searchBusy && search.isError;
    const skipped =
      searchBusy || showSearchError
        ? []
        : (results?.skipped ?? []).filter(({ type }) => isAllowedType(type));
    const groups = new Map<Type, SearchItem<Type>[]>();
    for (const item of results?.results ?? []) {
      if (!isAllowedType(item.type)) {
        continue;
      }
      const group = groups.get(item.type) ?? [];
      group.push(item);
      groups.set(item.type, group);
    }

    function openUrl(href: string, newTab: boolean, item?: SearchItem<Type>) {
      const url = new URL(href, window.location.origin);
      if (url.protocol !== 'https:' && url.protocol !== 'http:') {
        return;
      }
      if (item) {
        record?.(item);
      }
      close();
      if (newTab) {
        window.open(url.href, '_blank', 'noopener,noreferrer');
        return;
      }
      onNavigate();
      if (url.origin === window.location.origin) {
        navigate(`${url.pathname}${url.search}${url.hash}`);
      } else if (mayLeave({ run: () => window.location.assign(url.href) })) {
        window.location.assign(url.href);
      }
    }

    function row(item: SearchItem<Type>, disabled = false) {
      const value = JSON.stringify([item.type, item.id]);
      return (
        <OpenItem
          key={value}
          value={value}
          disabled={disabled}
          open={(newTab = modifiedEnter.current) => openUrl(item.url, newTab, item)}
        >
          <ResultLabel
            category={categories[item.type]}
            item={item}
            query={emptyQuery || search.isPlaceholderData ? '' : query}
          />
        </OpenItem>
      );
    }

    const retry = (
      <CommandItem
        className={rowStyle}
        value="retry"
        onSelect={() => void (emptyQuery ? recents : search)?.refetch()}
      >
        Could not load {emptyQuery ? 'recent items' : 'search results'}. Retry
      </CommandItem>
    );
    let recentItems: ReactNode;
    const visibleRecents = recents?.data?.filter((item) => isAllowedType(item.type));
    if (recents?.isPending || recents?.isFetching) {
      recentItems = <ListNotice>Loading recent items…</ListNotice>;
    } else if (recents?.isError) {
      recentItems = retry;
    } else if (visibleRecents?.length) {
      recentItems = visibleRecents.map((item) => row(item));
    } else {
      recentItems = <ListNotice>No recent items yet.</ListNotice>;
    }

    let searchItems: ReactNode;
    if (tooLong) {
      searchItems = (
        <ListNotice id={lengthMessage}>
          Use {MAX_SEARCH_QUERY_LENGTH} characters or fewer.
        </ListNotice>
      );
    } else if (showSearchError) {
      searchItems = retry;
    } else {
      const nextCursor = results?.nextCursor;
      searchItems = (
        <>
          {[...groups].map(([type, items]) => {
            const count = results?.counts[type];
            const expandable =
              !page && (count !== undefined ? count > items.length : results?.more?.includes(type));
            const { plural } = categories[type];
            return (
              <CommandGroup
                key={type}
                heading={!expandable && count !== undefined ? `${plural} (${count})` : plural}
                className="relative [&_[cmdk-group-heading]]:pr-24"
              >
                {items.map((item) => row(item, searchBusy))}
                {expandable ? (
                  <CommandItem
                    value={`all:${type}`}
                    disabled={searchBusy}
                    onSelect={() => setPage({ type })}
                    className="text-muted-foreground absolute right-3 top-1.5 cursor-pointer px-1.5 py-0.5 text-xs"
                  >
                    {count === undefined ? 'More' : `All ${count}`}
                    <span className="sr-only"> {plural}</span>
                  </CommandItem>
                ) : null}
              </CommandGroup>
            );
          })}
          {!searchBusy && groups.size === 0 && skipped.length === 0 ? (
            <ListNotice>No results for “{query}”</ListNotice>
          ) : null}
          {page && nextCursor ? (
            <CommandItem
              value="next-page"
              disabled={searchBusy}
              className={rowStyle}
              onSelect={() => setPage({ type: page.type, cursor: nextCursor })}
            >
              Next page
              <ArrowRight className="size-4" aria-hidden />
            </CommandItem>
          ) : null}
          {skipped.length > 0 ? (
            <div className="border-border mx-1 mt-1 border-t pt-1">
              <p className="text-muted-foreground px-2.5 py-1 text-xs" role="status">
                Some results unavailable (
                {skipped
                  .map(({ type, reason }) => `${categories[type].plural} ${skipReasons[reason]}`)
                  .join(', ')}
                )
              </p>
              {skipped.some(({ reason }) => reason !== 'scope') ? (
                <CommandItem
                  className={cn(rowStyle, 'text-xs')}
                  value="retry-unavailable"
                  onSelect={() => void search.refetch()}
                >
                  Retry search
                </CommandItem>
              ) : null}
            </div>
          ) : null}
        </>
      );
    }

    return (
      <>
        <Command
          label={labels.search}
          shouldFilter={false}
          loop
          vimBindings={false}
          className="min-h-0 rounded-none"
          onKeyDown={(event) => {
            if (event.key === 'Enter') {
              modifiedEnter.current = event.metaKey || event.ctrlKey;
              queueMicrotask(() => {
                modifiedEnter.current = false;
              });
            }
          }}
        >
          <div className="relative [&_[data-slot=command-input-wrapper]]:h-14 [&_[data-slot=command-input-wrapper]]:gap-3 [&_[data-slot=command-input-wrapper]]:px-4 [&_[data-slot=command-input-wrapper]]:pr-16">
            <CommandInput
              ref={inputRef}
              aria-invalid={tooLong}
              aria-describedby={tooLong ? lengthMessage : undefined}
              onValueChange={(value) => {
                const term = value.trim();
                if (term !== query) {
                  setPage(null);
                  setQuery(term);
                }
              }}
              placeholder={labels.placeholder}
              className="placeholder:font-mono"
            />
            {searchBusy ? (
              <div
                role="progressbar"
                aria-label={labels.progress}
                className="absolute inset-x-0 bottom-0 h-0.5 overflow-hidden"
              >
                <div className="bg-primary/65 h-full w-full motion-safe:animate-pulse" />
              </div>
            ) : null}
          </div>
          <CommandList label={labels.options} className="max-h-none min-h-0 px-2 py-2">
            {emptyQuery ? (
              <>
                {recents ? <CommandGroup heading="Recent">{recentItems}</CommandGroup> : null}
                <CommandGroup heading="Jump to">
                  {jumps.map(({ title, url }) => (
                    <OpenItem
                      key={url}
                      value={`jump:${url}`}
                      open={(newTab = modifiedEnter.current) => openUrl(url, newTab)}
                    >
                      <ArrowRight className="size-4" aria-hidden />
                      {title}
                    </OpenItem>
                  ))}
                </CommandGroup>
              </>
            ) : (
              <>
                {page ? (
                  <CommandItem className={rowStyle} value="back" onSelect={() => setPage(null)}>
                    <ArrowLeft className="size-4" aria-hidden />
                    Back to grouped results
                  </CommandItem>
                ) : null}
                {searchItems}
              </>
            )}
          </CommandList>
        </Command>
        <div className="text-muted-foreground border-border flex shrink-0 flex-wrap gap-x-4 gap-y-1 border-t px-4 py-2.5 text-xs">
          {[
            ['↑↓', 'move'],
            ['↵', 'open'],
            [`${shortcut}↵`, 'new tab'],
            ['esc', 'close'],
          ].map(([key, label]) => (
            <span key={label}>
              <kbd className={keyStyle}>{key}</kbd> {label}
            </span>
          ))}
        </div>
      </>
    );
  }

  return (
    <Data context={context} request={request}>
      {renderResults}
    </Data>
  );
}

export function SearchPalette<Type extends string, Context>({
  jumps,
  isCollapsed,
  className,
  onNavigate,
  compact = false,
  ...source
}: SearchTriggerProps & Source<Type, Context>) {
  const [open, setOpen] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);
  const returnFocus = useRef<HTMLElement | null>(null);
  const mac = /Macintosh|iPhone|iPad/.test(navigator.userAgent);
  const modifier = mac ? '⌘' : 'Ctrl+';
  const shortcut = `${modifier}K`;

  useEffect(() => {
    const handleShortcut = (event: KeyboardEvent) => {
      if (
        event.key.toLowerCase() !== 'k' ||
        !(mac ? event.metaKey : event.ctrlKey) ||
        event.altKey ||
        event.shiftKey ||
        event.isComposing
      ) {
        return;
      }
      event.preventDefault();
      if (open) {
        inputRef.current?.focus();
      } else {
        const active = document.activeElement;
        returnFocus.current = active instanceof HTMLElement ? active : null;
        setOpen(true);
      }
    };
    window.addEventListener('keydown', handleShortcut, true);
    return () => window.removeEventListener('keydown', handleShortcut, true);
  }, [mac, open]);

  const trigger = (
    <DialogTrigger asChild>
      <button
        type="button"
        className={className}
        aria-label={source.labels.search}
        aria-keyshortcuts={mac ? 'Meta+K' : 'Control+K'}
        title={compact ? 'Search' : undefined}
      >
        {compact ? (
          shortcut
        ) : (
          <>
            <Search className="mx-2 size-4 shrink-0" aria-hidden />
            <span className={cn('min-w-0 flex-1 truncate text-left', isCollapsed && 'md:hidden')}>
              Search
            </span>
            <kbd className={cn(keyStyle, isCollapsed && 'md:hidden')}>{shortcut}</kbd>
          </>
        )}
      </button>
    </DialogTrigger>
  );

  return (
    <Dialog open={open} onOpenChange={setOpen}>
      {isCollapsed && !compact ? (
        <Tooltip>
          <TooltipTrigger asChild>{trigger}</TooltipTrigger>
          <TooltipContent side="right" className="hidden md:block">
            Search · {shortcut}
          </TooltipContent>
        </Tooltip>
      ) : (
        trigger
      )}
      <DialogContent
        hideCloseButton
        className="bg-popover text-popover-foreground top-[min(8dvh,3rem)] flex max-h-[85dvh] w-[calc(100%-1.5rem)] max-w-[760px] translate-y-0 flex-col gap-0 overflow-hidden rounded-xl p-0"
        onCloseAutoFocus={(event) => {
          if (returnFocus.current?.isConnected) {
            event.preventDefault();
            returnFocus.current.focus({ preventScroll: true });
          }
          returnFocus.current = null;
        }}
      >
        <DialogTitle className="sr-only">{source.labels.title}</DialogTitle>
        <DialogDescription className="sr-only">
          {source.labels.description} Use the arrow keys to select a result and Enter to open it.
        </DialogDescription>
        {open ? (
          <PaletteBody
            inputRef={inputRef}
            {...source}
            jumps={jumps}
            shortcut={modifier}
            onNavigate={onNavigate}
            close={() => setOpen(false)}
          />
        ) : null}
        <DialogClose
          aria-label="Close search"
          className={cn(
            keyStyle,
            'hover:bg-accent focus-visible:ring-ring absolute right-4 top-5 px-1.5 focus-visible:ring-2'
          )}
        >
          esc
        </DialogClose>
      </DialogContent>
    </Dialog>
  );
}
