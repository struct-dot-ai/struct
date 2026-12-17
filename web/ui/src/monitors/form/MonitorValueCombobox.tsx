/**
 * Free-text input with autocomplete, sized + styled to slot into the
 * monitor form alongside ``<Input>`` and ``<Select>``.
 *
 * Two suggestion sources, one component:
 *
 *   * ``source={{ kind: 'provider' }}`` — pulls top-N distinct values
 *     from telemetry via ``/telemetry/sessions/filter-options``. Used for free-
 *     text param fields like provider / tool name where the valid
 *     values come from the user's actual span attributes.
 *   * ``source={{ suggestions: [...] }}`` — filters a hard-coded list
 *     in-memory. Used for the Group-by axis where the candidates are
 *     a small set of well-known OTel attribute keys.
 *
 * In both modes the user can type anything — Enter commits the typed
 * value even when it doesn't match a suggestion.
 */

import { useMemo, useState } from 'react';
import { ChevronsUpDown } from 'lucide-react';
import type { ValueKind } from './monitorTemplateCatalog';
import {
  Command,
  CommandEmpty,
  CommandGroup,
  CommandInput,
  CommandItem,
  CommandList,
  CommandSeparator,
} from '../../redesign/command';
import { Popover, PopoverContent, PopoverTrigger } from '../../redesign/popover';
import { cn } from '../../cn';

export type MonitorValueSource = {
  useValues: (
    params: { kind: ValueKind; search?: string; limit: number },
    enabled: boolean
  ) => { data: { values: string[] } | undefined; isLoading: boolean };
};

export type MonitorComboboxSource = { kind: ValueKind } | { suggestions: readonly string[] };

export type MonitorValueProps = {
  source: MonitorComboboxSource;
  value: string;
  onChange: (value: string) => void;
  placeholder?: string;
  className?: string;
  disabled?: boolean;
  /** Fixed top-of-list options that always appear above the API /
   *  static suggestions, regardless of search. Used by the monitor
   *  scope picker to expose the across-all + fan-out modes in the
   *  same combobox the user picks specific values from. When the
   *  current ``value`` matches one of these, the trigger renders the
   *  matching ``label`` instead of the raw value. */
  pinnedOptions?: ReadonlyArray<{ value: string; label: string }>;
};

export function MonitorValueCombobox({
  source,
  value,
  onChange,
  placeholder,
  className,
  disabled,
  pinnedOptions,
  adapter,
}: MonitorValueProps & { adapter: MonitorValueSource }) {
  const [open, setOpen] = useState(false);
  const [search, setSearch] = useState('');
  const isApi = 'kind' in source;

  // Hooks can't be conditional, so we always call the API hook but
  // gate it with ``enabled``. The placeholder ``'tool'`` kind below
  // is never queried because ``enabled`` is false in static mode.
  const apiQuery = adapter.useValues(
    {
      kind: isApi ? source.kind : 'tool',
      search: search || undefined,
      limit: 10,
    },
    open && isApi
  );

  // Filter the static list locally so typing narrows the visible
  // suggestions the same way the API path does on the server.
  const staticOptions = useMemo(() => {
    if (isApi) {
      return [];
    }
    if (!search) {
      return source.suggestions;
    }
    const q = search.toLowerCase();
    return source.suggestions.filter((s) => s.toLowerCase().includes(q));
  }, [isApi, source, search]);

  const options: readonly string[] = isApi ? (apiQuery.data?.values ?? []) : staticOptions;
  const isLoading = isApi && apiQuery.isLoading;

  const commit = (next: string) => {
    onChange(next);
    setOpen(false);
    setSearch('');
  };

  // Trigger-label resolution: if ``value`` matches one of the pinned
  // options, show its label. Otherwise show the literal value or the
  // placeholder when empty.
  const matchedPinned = pinnedOptions?.find((opt) => opt.value === value && value !== '');
  const triggerLabel = matchedPinned ? matchedPinned.label : value || placeholder || 'Select…';
  const triggerLooksSet = !!value;

  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger asChild>
        <button
          type="button"
          disabled={disabled}
          className={cn(
            'border-input bg-background ring-offset-background focus-visible:ring-ring hover:bg-accent/30 flex h-8 w-full items-center justify-between rounded-md border px-3 py-1 text-sm shadow-sm transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-offset-2 disabled:cursor-not-allowed disabled:opacity-50',
            className
          )}
        >
          <span
            className={cn(
              'truncate',
              triggerLooksSet ? 'text-foreground' : 'text-muted-foreground'
            )}
          >
            {triggerLabel}
          </span>
          <ChevronsUpDown className="text-muted-foreground ml-2 h-3.5 w-3.5 shrink-0" />
        </button>
      </PopoverTrigger>
      <PopoverContent className="w-[--radix-popover-trigger-width] p-0" align="start">
        <Command shouldFilter={false}>
          <CommandInput
            autoFocus
            placeholder="Search…"
            value={search}
            onValueChange={setSearch}
            onKeyDown={(e) => {
              // Enter commits the typed value even when no suggestion
              // matches — covers brand-new providers / tools that
              // haven't shown up yet, and arbitrary OTel attribute
              // keys in static mode.
              if (e.key === 'Enter' && search.trim()) {
                e.preventDefault();
                commit(search.trim());
              }
            }}
          />
          <CommandList className="!max-h-[360px] overscroll-contain">
            <ComboboxBody
              isLoading={isLoading}
              options={options}
              search={search}
              onSelect={commit}
              pinnedOptions={pinnedOptions}
            />
          </CommandList>
        </Command>
      </PopoverContent>
    </Popover>
  );
}

function ComboboxBody({
  isLoading,
  options,
  search,
  onSelect,
  pinnedOptions,
}: {
  isLoading: boolean;
  options: readonly string[];
  search: string;
  onSelect: (v: string) => void;
  pinnedOptions?: ReadonlyArray<{ value: string; label: string }>;
}) {
  // Pinned options stay visible while searching, with the search
  // string applied as a label-substring filter so typing narrows
  // them naturally. Earlier behaviour hid pinned entirely on any
  // non-empty search, which made the dropdown look broken when the
  // user typed "all" expecting the "all tools" option to surface —
  // it would vanish AND the API would return zero results because
  // no actual tool is named "all". Now both surfaces filter
  // simultaneously.
  const q = search.trim().toLowerCase();
  const filteredPinned = pinnedOptions
    ? pinnedOptions.filter(
        (opt) =>
          q === '' || opt.label.toLowerCase().includes(q) || opt.value.toLowerCase().includes(q)
      )
    : [];

  const pinnedGroup =
    filteredPinned.length > 0 ? (
      <CommandGroup heading="Scope">
        {filteredPinned.map((opt) => (
          <CommandItem key={opt.value} value={opt.value} onSelect={() => onSelect(opt.value)}>
            <span className="truncate">{opt.label}</span>
          </CommandItem>
        ))}
      </CommandGroup>
    ) : null;

  // Loading state — keep pinned visible so the user can pick scope
  // without waiting for the API; the API's results render in a
  // separate group below as soon as they land.
  if (isLoading) {
    return (
      <>
        {pinnedGroup}
        <div className="text-muted-foreground px-2 py-3 text-xs">Loading suggestions…</div>
      </>
    );
  }

  // Both empty → CommandEmpty. ``CommandEmpty`` is a cmdk primitive
  // that only paints when there are NO items in the list; since
  // pinned items count as items, the empty state only shows when
  // search filters out both pinned and API options.
  if (options.length === 0 && filteredPinned.length === 0) {
    const msg = search.trim()
      ? `No matches — press Enter to use "${search.trim()}"`
      : 'No suggestions';
    return <CommandEmpty>{msg}</CommandEmpty>;
  }

  return (
    <>
      {pinnedGroup}
      {pinnedGroup !== null && options.length > 0 ? <CommandSeparator /> : null}
      {options.length > 0 ? (
        <CommandGroup heading={pinnedGroup !== null ? 'Specific value' : undefined}>
          {options.map((opt) => (
            <CommandItem key={opt} value={opt} onSelect={() => onSelect(opt)}>
              <span className="truncate">{opt}</span>
            </CommandItem>
          ))}
        </CommandGroup>
      ) : null}
    </>
  );
}
