import type { ReactNode } from 'react';
import { focusRing } from '../redesign/classes';
import { cn } from '../cn';
import { pickText } from './listFilters';
import { AttentionMark } from './StateDot';
import type { CodePick, ServiceOption, TreeLine } from './listFilters';

function Caret({ open }: { open: boolean }) {
  return (
    <svg viewBox="0 0 12 12" aria-hidden="true" className="text-ink-muted block size-2.5 flex-none">
      <path
        d={open ? 'M2.5 4.5 L6 8 L9.5 4.5' : 'M4.5 2.5 L8 6 L4.5 9.5'}
        fill="none"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

const lineButton = cn(
  'flex h-[26px] w-full min-w-0 cursor-pointer items-center gap-1.5 rounded-[6px] border-0 bg-transparent text-left text-[12px] text-ink transition-colors hover:bg-fill-hover',
  focusRing
);
const clearButton = cn(
  'text-ink-mid hover:bg-fill-hover hover:text-ink inline-flex h-6 flex-none cursor-pointer items-center rounded-[6px] border-0 bg-transparent px-1.5 text-[11px]',
  focusRing
);

function Count({ value }: { value: number }) {
  return <span className="text-ink-mid flex-none text-[11px] tabular-nums">{value}</span>;
}

/** A section of the pane that opens and shuts; shut, its heading line says what is picked. */
function PaneSection({
  title,
  value,
  mono,
  open,
  onToggle,
  onClear,
  children,
}: {
  title: string;
  value: string;
  mono?: boolean;
  open: boolean;
  onToggle: () => void;
  onClear?: () => void;
  children: ReactNode;
}) {
  return (
    <section aria-label={title}>
      <div className="flex h-8 items-center gap-1">
        <button
          type="button"
          aria-expanded={open}
          onClick={onToggle}
          className={cn(lineButton, 'h-full justify-between gap-3 px-2')}
        >
          <span className="flex flex-none items-center gap-1.5 font-medium">
            <Caret open={open} />
            {title}
          </span>
          <span
            className={cn(
              'min-w-0 truncate text-[12px]',
              value === 'All' ? 'text-ink-mid' : 'text-ink font-medium',
              mono && 'font-mono text-[11px]'
            )}
          >
            {value}
          </span>
        </button>
        {onClear ? (
          <button type="button" onClick={onClear} className={clearButton}>
            Clear
          </button>
        ) : null}
      </div>
      {open ? children : null}
    </section>
  );
}

export function ServicesSection({
  options,
  picked,
  hidden,
  showAll,
  open,
  onToggle,
  onPick,
  onClear,
  onShowAll,
}: {
  options: ServiceOption[];
  picked: readonly string[];
  hidden: number;
  showAll: boolean;
  open: boolean;
  onToggle: () => void;
  onPick: (name: string) => void;
  onClear: () => void;
  onShowAll: (showAll: boolean) => void;
}) {
  let value = 'All';
  if (picked.length === 1) {
    value = picked[0];
  } else if (picked.length > 1) {
    value = `${picked.length} picked`;
  }
  return (
    <PaneSection
      title="Services"
      value={value}
      mono={picked.length === 1}
      open={open}
      onToggle={onToggle}
      onClear={picked.length ? onClear : undefined}
    >
      <div className="flex flex-col pb-1">
        {options.map((option) => (
          <button
            key={option.name}
            type="button"
            role="checkbox"
            aria-checked={option.picked}
            onClick={() => onPick(option.name)}
            className={cn(
              lineButton,
              'pl-6 pr-2',
              option.picked && 'bg-fill-selected font-medium',
              !option.count && !option.picked && 'text-ink-mid'
            )}
          >
            <span className="min-w-0 flex-1 truncate font-mono text-[11px]">{option.name}</span>
            {option.attention ? <AttentionMark /> : null}
            <Count value={option.count} />
          </button>
        ))}
        {hidden > 0 || showAll ? (
          <button
            type="button"
            onClick={() => onShowAll(!showAll)}
            className={cn(lineButton, 'text-ink-mid pl-6 pr-2 text-[11px]')}
          >
            {showAll
              ? 'Show fewer'
              : `Show ${hidden} more ${hidden === 1 ? 'service' : 'services'}`}
          </button>
        ) : null}
      </div>
    </PaneSection>
  );
}

export function CodePointSection({
  lines,
  pick,
  open,
  loading,
  onToggle,
  onToggleLine,
  onPick,
  onClear,
}: {
  lines: TreeLine[];
  pick: CodePick | null;
  open: boolean;
  loading: boolean;
  onToggle: () => void;
  onToggleLine: (line: TreeLine) => void;
  onPick: (line: TreeLine) => void;
  onClear: () => void;
}) {
  let body: ReactNode;
  if (loading && !lines.length) {
    body = (
      <div role="status" aria-busy="true" className="flex flex-col gap-2 py-2 pl-6 pr-2">
        <span className="sr-only">Reading code points</span>
        {[70, 55, 62, 48].map((width) => (
          <span
            key={width}
            aria-hidden="true"
            className="bg-fill-hover block h-2.5 animate-pulse rounded-[3px] motion-reduce:animate-none"
            style={{ width: `${width}%` }}
          />
        ))}
      </div>
    );
  } else if (!lines.length) {
    body = (
      <span className="text-ink-mid block pb-1 pl-6 pr-2 pt-1 text-[11px]">No code matches</span>
    );
  } else {
    body = (
      <ul aria-label="Code points" className="m-0 flex list-none flex-col p-0">
        {lines.map((line) => (
          <li
            key={line.key}
            className={cn(
              'flex h-[26px] items-center rounded-[6px]',
              line.picked && 'bg-fill-selected'
            )}
            style={{ paddingLeft: line.depth * 16 }}
          >
            {line.opens ? (
              <button
                type="button"
                aria-label={`${line.open ? 'Shut' : 'Open'} ${line.label}`}
                aria-expanded={line.open}
                onClick={() => onToggleLine(line)}
                className={cn(
                  'hover:bg-fill-hover flex h-full w-6 flex-none cursor-pointer items-center justify-center rounded-[6px] border-0 bg-transparent p-0',
                  focusRing
                )}
              >
                <Caret open={line.open} />
              </button>
            ) : (
              <span aria-hidden="true" className="w-6 flex-none" />
            )}
            <button
              type="button"
              aria-pressed={line.picked}
              onClick={() => onPick(line)}
              className={cn(
                lineButton,
                'pr-2',
                line.picked && 'font-medium',
                line.depth === 3 ? 'text-ink-sec' : 'font-mono text-[11px]'
              )}
            >
              <span className="min-w-0 flex-1 truncate">{line.label}</span>
              {line.attention ? <AttentionMark /> : null}
              <Count value={line.count} />
            </button>
          </li>
        ))}
      </ul>
    );
  }
  return (
    <PaneSection
      title="Code point"
      value={pick ? pickText(pick) : 'All'}
      mono={Boolean(pick)}
      open={open}
      onToggle={onToggle}
      onClear={pick ? onClear : undefined}
    >
      {body}
    </PaneSection>
  );
}
