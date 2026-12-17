import { useId, useState, type KeyboardEvent } from 'react';
import { cn } from '../cn';
import { focusRing } from './classes';
import {
  TIME_PRESETS,
  formatUtcTime,
  parseUtcTime,
  readTimeWords,
  windowFromDrafts,
  type TimeDrafts,
  type TimeWordReading,
} from './timeWords';
import type { TimeRangeControl } from './useTimeRange';

const stepButton = `inline-flex size-6 flex-none cursor-pointer items-center justify-center rounded-[4px] border-0 bg-transparent p-0 text-ink transition-colors hover:bg-fill-hover disabled:cursor-default disabled:opacity-30 disabled:hover:bg-transparent ${focusRing}`;

function Glyph({ path }: { path: string }) {
  return (
    <svg viewBox="0 0 16 16" aria-hidden="true" className="block size-3.5">
      <path
        d={path}
        fill="none"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/**
 * The time bar: under a single chart, or
 * above several. Earlier, From – To in UTC, Later, Zoom out, then the presets and Now. Typing words
 * into From or To ("3 days", "yesterday") lists the ranges they could mean.
 */
export function TimeBar({
  time,
  className,
}: {
  /** From `useTimeRange()`. */
  time: TimeRangeControl;
  className?: string;
}) {
  const listId = useId();
  const [drafts, setDrafts] = useState<TimeDrafts>({});
  const [highlighted, setHighlighted] = useState(0);
  const { window, now, relative } = time;
  const withSeconds = window.to - window.from < 2 * 60_000;

  const draftWords = (draft: string | undefined) =>
    draft !== undefined && parseUtcTime(draft, now) === null ? readTimeWords(draft, now) : [];
  const fromWords = draftWords(drafts.from);
  const words: TimeWordReading[] = fromWords.length ? fromWords : draftWords(drafts.to);
  const active = words.length ? Math.min(highlighted, words.length - 1) : 0;

  const cancel = () => {
    setDrafts({});
    setHighlighted(0);
  };
  const pick = (reading: TimeWordReading) => {
    cancel();
    // Read against `now`, so "3 days" stays the last 3 days rather than a fixed window.
    time.setWindow(reading, now);
  };
  const apply = () => {
    if (drafts.from === undefined && drafts.to === undefined) {
      return;
    }
    const at = Date.now();
    const next = windowFromDrafts(drafts, window, at);
    cancel();
    if (next) {
      time.setWindow(next, at);
    }
  };
  const onKeyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    // While an IME composition is open, its keys choose the text, not a suggestion or the window.
    if (event.nativeEvent.isComposing) {
      return;
    }
    if (words.length && (event.key === 'ArrowDown' || event.key === 'ArrowUp')) {
      event.preventDefault();
      const step = event.key === 'ArrowDown' ? 1 : words.length - 1;
      setHighlighted((active + step) % words.length);
    } else if (event.key === 'Enter') {
      event.preventDefault();
      if (words.length) {
        pick(words[active]);
      } else {
        apply();
      }
    } else if (event.key === 'Escape' && (drafts.from !== undefined || drafts.to !== undefined)) {
      event.preventDefault();
      event.stopPropagation();
      cancel();
    }
  };

  const field = (end: 'from' | 'to') => {
    const draft = drafts[end];
    return (
      <input
        type="text"
        role="combobox"
        aria-label={end === 'from' ? 'From' : 'To'}
        aria-autocomplete="list"
        aria-expanded={words.length > 0 && draft !== undefined}
        aria-controls={listId}
        aria-activedescendant={
          words.length > 0 && draft !== undefined ? `${listId}-${active}` : undefined
        }
        spellCheck={false}
        autoComplete="off"
        value={draft ?? formatUtcTime(window[end], withSeconds)}
        onChange={(event) => {
          const value = event.target.value;
          setHighlighted(0);
          setDrafts((current) => ({ ...current, [end]: value }));
        }}
        onKeyDown={onKeyDown}
        onBlur={apply}
        className={cn(
          'bg-fill-code text-ink font-code h-8 min-w-0 flex-1 rounded-[4px] border-0 px-1.5 text-center text-[16px] tabular-nums md:h-6 md:w-[124px] md:flex-none md:text-[11px]',
          focusRing
        )}
      />
    );
  };

  const presetRange = relative && 'range' in time.state ? time.state.range : null;

  return (
    <div
      role="group"
      aria-label="Time range"
      className={cn(
        'text-ink-mid text-small flex flex-wrap items-center gap-x-1 gap-y-2 tabular-nums',
        className
      )}
    >
      {/* Earlier and the two times: below md a line of their own, where the times widen to fit. */}
      <span className="flex w-full min-w-0 items-center gap-1 md:w-auto">
        <button
          type="button"
          aria-label="Earlier"
          title="Earlier"
          onClick={time.earlier}
          className={stepButton}
        >
          <Glyph path="M10 3.5 L5.5 8 L10 12.5" />
        </button>
        <span className="relative flex min-w-0 flex-1 items-center gap-1 md:flex-none">
          {field('from')}
          <span aria-hidden="true">–</span>
          {field('to')}
          {words.length ? (
            <div
              id={listId}
              role="listbox"
              aria-label="Ranges this could mean"
              className="bg-raised border-edge shadow-raised absolute left-0 top-[calc(100%+4px)] z-20 w-max min-w-full max-w-[80vw] rounded-[8px] border p-1"
            >
              {words.map((reading, index) => (
                <button
                  key={`${reading.label}-${reading.from}`}
                  id={`${listId}-${index}`}
                  type="button"
                  role="option"
                  aria-selected={index === active}
                  tabIndex={-1}
                  onPointerDown={(event) => event.preventDefault()}
                  onClick={() => pick(reading)}
                  className={cn(
                    'text-ink flex w-full cursor-pointer flex-wrap items-baseline justify-between gap-x-5 gap-y-0.5 rounded-[6px] border-0 px-2 py-1.5 text-left text-[11px]',
                    index === active ? 'bg-fill-selected' : 'hover:bg-fill-hover bg-transparent'
                  )}
                >
                  <span className="whitespace-nowrap">{reading.label}</span>
                  <span className="text-ink-mid font-code whitespace-nowrap text-[11px] tabular-nums">
                    {formatUtcTime(reading.from, reading.to - reading.from < 2 * 60_000)} –{' '}
                    {formatUtcTime(reading.to, reading.to - reading.from < 2 * 60_000)}
                  </span>
                </button>
              ))}
            </div>
          ) : null}
        </span>
      </span>
      <span className="px-0.5">UTC</span>
      <button
        type="button"
        aria-label="Later"
        title="Later"
        onClick={time.later}
        disabled={relative}
        className={stepButton}
      >
        <Glyph path="M6 3.5 L10.5 8 L6 12.5" />
      </button>
      <button
        type="button"
        aria-label="Zoom out"
        title="Zoom out"
        onClick={time.zoomOut}
        className={stepButton}
      >
        <Glyph path="M7 2.5a4.5 4.5 0 1 0 0 9a4.5 4.5 0 0 0 0-9z M10.4 10.4L13.5 13.5 M5 7h4" />
      </button>
      {/* The presets and Now keep together: when the line is full they move down as one. */}
      <span className="ml-auto flex items-center gap-1 pl-1">
        {TIME_PRESETS.map((preset) => {
          const pressed = presetRange === preset.range;
          return (
            <button
              key={preset.range}
              type="button"
              aria-pressed={pressed}
              aria-label={`${preset.range}, ${preset.label.toLowerCase()}`}
              title={preset.label}
              onClick={() => time.set({ range: preset.range })}
              className={cn(
                'h-6 cursor-pointer rounded-[4px] border-0 px-[7px] text-[11px] tabular-nums transition-colors',
                pressed
                  ? 'bg-fill-selected text-ink font-medium'
                  : 'text-ink-mid hover:text-ink bg-transparent',
                focusRing
              )}
            >
              {preset.range}
            </button>
          );
        })}
        {relative ? null : (
          <button
            type="button"
            onClick={time.toNow}
            className={cn(
              'border-edge text-ink hover:bg-fill-hover ml-1 inline-flex h-6 cursor-pointer items-center rounded-[4px] border bg-transparent px-2 text-[11px] transition-colors',
              focusRing
            )}
          >
            Now
          </button>
        )}
      </span>
    </div>
  );
}
