import { useState } from 'react';
import { ChevronDown, RefreshCw } from 'lucide-react';
import { focusRing, raisedSurface } from '../../redesign/classes';
import { InfoMark } from '../../redesign/InfoMark';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuTrigger,
} from '../../redesign/dropdown-menu';
import { Popover, PopoverContent, PopoverTrigger } from '../../redesign/popover';
import type { TimeRange } from '../dashboard-v1';
import { cn } from '../../cn';
import { formatValue } from '../dashboard-picker-values';
import { AUTO_REFRESH_CHOICES, type AutoRefresh } from '../dashboard-view';
import { parseWindow } from '../dashboard-view-state';
import { type PickerProps, VariableItems } from '../DashboardVariablePicker';
import { RANGE_PRESETS, timeLabel } from './viewer-time';

/** A control on the dashboard's second line: a quiet outlined button, 28px, 11px text. */
export const controlButton = `inline-flex h-7 max-w-full cursor-pointer items-center gap-1.5 rounded-[6px] border border-edge bg-transparent px-2.5 text-[11px] text-ink transition-colors hover:bg-fill-hover data-[state=open]:bg-fill-selected disabled:pointer-events-none disabled:opacity-50 ${focusRing}`;
const menuSurface = cn(raisedSurface, 'rounded-[8px] p-1');
const field = `h-7 w-full rounded-[6px] border border-edge bg-transparent px-2 font-mono text-[11px] text-ink ${focusRing}`;

/** One variable: its name, its choice, and `main`'s picker items. */
export function ViewerVariable(props: PickerProps) {
  const { variable, value } = props;
  const label = variable.label ?? variable.name;
  let summary = 'All';
  if (Array.isArray(value)) {
    summary = value.map((item) => formatValue(item, value)).join(', ') || 'Choose values';
  } else if (value !== 'all') {
    summary = formatValue(value, []);
  }
  // Modal, as `main`'s picker: while it is open the rest of the page is hidden from assistive
  // technology and keeps no focus, so a choice made in it is the only change.
  return (
    <DropdownMenu>
      <DropdownMenuTrigger aria-label={`${label}: ${summary}`} className={controlButton}>
        <span className="text-ink-mid">{label}</span>
        <span className="min-w-0 max-w-44 truncate">{summary}</span>
        <ChevronDown aria-hidden="true" className="text-ink-muted size-3 shrink-0" />
      </DropdownMenuTrigger>
      <DropdownMenuContent
        align="start"
        aria-label={label}
        className={cn(menuSurface, 'max-h-72 min-w-44 max-w-72 overflow-y-auto')}
      >
        <VariableItems {...props} />
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

type Draft = { range: string; from: string; to: string };

/** The window every panel without its own shows: a relative one, or two ends in UTC. */
export function ViewerTimeRange({
  time,
  change,
}: {
  time: TimeRange;
  change: (time: TimeRange) => void;
}) {
  const [open, setOpen] = useState(false);
  const [draft, setDraft] = useState<Draft>({ range: '', from: '', to: '' });
  const candidate = parseWindow(draft.range || null, draft.from || null, draft.to || null);
  const label = timeLabel(time);
  const apply = (event: { preventDefault: () => void }) => {
    event.preventDefault();
    if (candidate) {
      change(candidate);
      setOpen(false);
    }
  };
  const edit = (key: keyof Draft, value: string) =>
    setDraft(
      key === 'range' ? { range: value, from: '', to: '' } : { ...draft, range: '', [key]: value }
    );
  return (
    <Popover
      open={open}
      onOpenChange={(next) => {
        setOpen(next);
        if (next) {
          setDraft({ range: time.range ?? '', from: time.from ?? '', to: time.to ?? '' });
        }
      }}
    >
      <PopoverTrigger aria-label={`Time range: ${label}`} className={controlButton}>
        <span className="truncate tabular-nums">{label}</span>
        <ChevronDown aria-hidden="true" className="text-ink-muted size-3 shrink-0" />
      </PopoverTrigger>
      <PopoverContent align="end" className={cn(menuSurface, 'w-72 p-3 text-[11px]')}>
        <div role="group" aria-label="Relative ranges" className="grid grid-cols-4 gap-1">
          {RANGE_PRESETS.map((range) => (
            <button
              key={range}
              type="button"
              aria-pressed={time.range === range}
              onClick={() => {
                change({ range });
                setOpen(false);
              }}
              className={cn(
                'h-7 cursor-pointer rounded-[6px] border-0 text-[11px] tabular-nums transition-colors',
                time.range === range
                  ? 'bg-fill-selected text-ink font-medium'
                  : 'text-ink hover:bg-fill-hover bg-transparent',
                focusRing
              )}
            >
              {range}
            </button>
          ))}
        </div>
        <form onSubmit={apply} className="border-hair mt-3 space-y-2 border-t pt-3">
          {(
            [
              ['range', 'Last'],
              ['from', 'From (UTC)'],
              ['to', 'To (UTC)'],
            ] as const
          ).map(([key, name]) => (
            <label key={key} className="text-ink-mid block space-y-1">
              <span>{name}</span>
              <input
                className={field}
                value={draft[key]}
                onChange={(event) => edit(key, event.target.value)}
              />
            </label>
          ))}
          <div className="flex justify-end pt-1">
            <button
              type="submit"
              disabled={!candidate}
              className={cn(controlButton, 'font-medium')}
            >
              Apply
            </button>
          </div>
        </form>
      </PopoverContent>
    </Popover>
  );
}

export function ViewerRefresh({ onRefresh }: { onRefresh: () => void }) {
  return (
    <button type="button" onClick={onRefresh} className={controlButton}>
      <RefreshCw aria-hidden="true" className="size-3" />
      Refresh
    </button>
  );
}

/** Auto refresh: reruns the panels on screen, and skips slow raw reads. */
export function ViewerAutoRefresh({
  value,
  change,
}: {
  value: AutoRefresh;
  change: (value: AutoRefresh) => void;
}) {
  return (
    <span className="inline-flex items-center gap-1.5">
      <DropdownMenu modal={false}>
        <DropdownMenuTrigger aria-label={`Auto refresh: ${value}`} className={controlButton}>
          <span className="text-ink-mid">Auto</span>
          <span>{value}</span>
          <ChevronDown aria-hidden="true" className="text-ink-muted size-3 shrink-0" />
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" aria-label="Auto refresh" className={menuSurface}>
          <DropdownMenuRadioGroup
            value={value}
            onValueChange={(next) => {
              const choice = AUTO_REFRESH_CHOICES.find((item) => item === next);
              if (choice) {
                change(choice);
              }
            }}
          >
            {AUTO_REFRESH_CHOICES.map((choice) => (
              <DropdownMenuRadioItem key={choice} value={choice} className="text-[12px]">
                {choice}
              </DropdownMenuRadioItem>
            ))}
          </DropdownMenuRadioGroup>
        </DropdownMenuContent>
      </DropdownMenu>
      <InfoMark label="About auto refresh">
        Refreshes panels on screen; skips slow raw reads.
      </InfoMark>
    </span>
  );
}
