import { useRef } from 'react';
import { cn } from '../cn';
import { focusRing, quietIconButton } from './classes';

/**
 * A search field: no hint text inside it (the design's rule), a magnifier to say what
 * it is, and a name for screen readers. Escape clears it; so does the small x once there is text.
 */
export function SearchField({
  label,
  value,
  onChange,
  onSubmit,
  width = 'auto',
  autoFocus,
  className,
}: {
  /** The field's accessible name: "Search monitors". */
  label: string;
  value: string;
  onChange: (value: string) => void;
  /** Enter. */
  onSubmit?: (value: string) => void;
  /** `auto`: 180 px, as on a controls line. `full`: as wide as its line. */
  width?: 'auto' | 'full';
  autoFocus?: boolean;
  className?: string;
}) {
  const input = useRef<HTMLInputElement>(null);
  return (
    <div
      className={cn(
        'border-edge text-ink focus-within:border-edge-control focus-within:ring-ink-faint/50 relative inline-flex h-8 max-w-full items-center rounded-[6px] border focus-within:ring-2',
        width === 'full' ? 'w-full' : 'w-[180px]',
        className
      )}
    >
      <svg
        viewBox="0 0 16 16"
        aria-hidden="true"
        className="text-ink-muted pointer-events-none absolute left-2.5 block size-3"
      >
        <path
          d="M7 2.5a4.5 4.5 0 1 0 0 9a4.5 4.5 0 0 0 0-9z M10.4 10.4L13.5 13.5"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.4"
          strokeLinecap="round"
        />
      </svg>
      <input
        ref={input}
        type="search"
        aria-label={label}
        value={value}
        autoFocus={autoFocus}
        spellCheck={false}
        autoComplete="off"
        onChange={(event) => onChange(event.target.value)}
        onKeyDown={(event) => {
          if (event.key === 'Escape' && value) {
            event.preventDefault();
            event.stopPropagation();
            onChange('');
          } else if (event.key === 'Enter' && !event.nativeEvent.isComposing) {
            // The Enter that ends an IME composition picks the text; it does not search.
            onSubmit?.(value);
          }
        }}
        className={cn(
          'text-ink h-full w-full min-w-0 rounded-[6px] border-0 bg-transparent pl-7 pr-7 text-[16px] md:text-[11px] [&::-webkit-search-cancel-button]:appearance-none',
          'outline-none'
        )}
      />
      {value ? (
        <button
          type="button"
          aria-label="Clear search"
          onClick={() => {
            onChange('');
            input.current?.focus();
          }}
          className={cn(
            quietIconButton,
            'text-ink-muted hover:text-ink absolute right-1 size-6',
            focusRing
          )}
        >
          <svg viewBox="0 0 12 12" aria-hidden="true" className="block size-2.5">
            <path
              d="M3 3 L9 9 M9 3 L3 9"
              fill="none"
              stroke="currentColor"
              strokeWidth="1.4"
              strokeLinecap="round"
            />
          </svg>
        </button>
      ) : null}
    </div>
  );
}
