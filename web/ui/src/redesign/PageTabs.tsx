import { useRef, type KeyboardEvent } from 'react';
import { cn } from '../cn';
import { focusRing } from './classes';

export type PageTab<Id extends string = string> = { id: Id; label: string };

/**
 * The soft tabs on the second line of a page's header (pass them as `PageHeader`'s `tabs`, and
 * keep the open one in the link with `usePageTab`): the open one filled, the rest muted. Arrow
 * keys, Home and End move between them. No counts beside a tab: a count belongs in the tab's own
 * content.
 */
export function PageTabs<Id extends string>({
  tabs,
  value,
  onChange,
  label,
  className,
}: {
  tabs: ReadonlyArray<PageTab<Id>>;
  value: Id;
  onChange: (id: Id) => void;
  /** The accessible name of the tab list, usually the page's title. */
  label: string;
  className?: string;
}) {
  const buttons = useRef<Array<HTMLButtonElement | null>>([]);

  const moveTo = (index: number) => {
    const tab = tabs[(index + tabs.length) % tabs.length];
    buttons.current[(index + tabs.length) % tabs.length]?.focus();
    onChange(tab.id);
  };
  const onKeyDown = (event: KeyboardEvent<HTMLButtonElement>, index: number) => {
    const moves: Record<string, number> = {
      ArrowRight: index + 1,
      ArrowLeft: index - 1,
      Home: 0,
      End: tabs.length - 1,
    };
    if (event.key in moves) {
      event.preventDefault();
      moveTo(moves[event.key]);
    }
  };

  return (
    <div role="tablist" aria-label={label} className={cn('flex flex-wrap gap-1', className)}>
      {tabs.map((tab, index) => {
        const selected = tab.id === value;
        return (
          <button
            key={tab.id}
            ref={(element) => {
              buttons.current[index] = element;
            }}
            type="button"
            role="tab"
            aria-selected={selected}
            tabIndex={selected ? 0 : -1}
            onClick={() => onChange(tab.id)}
            onKeyDown={(event) => onKeyDown(event, index)}
            className={cn(
              'inline-flex h-8 cursor-pointer items-center whitespace-nowrap rounded-[6px] border-0 px-3 text-[12px] transition-colors',
              selected
                ? 'bg-fill-selected text-ink font-medium'
                : 'text-ink-mid hover:text-ink bg-transparent',
              focusRing
            )}
          >
            {tab.label}
          </button>
        );
      })}
    </div>
  );
}
