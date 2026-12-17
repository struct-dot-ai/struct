import { cn } from '../cn';
import { quietIconButton } from './classes';

export type PagerProps = {
  /** The first row shown, counted from 1. */
  from: number;
  /** The last row shown. Below `from` when the page is empty. */
  to: number;
  /** How many there are, when known. A list that loads by cursor leaves it out. */
  total?: number;
  hasPrevious: boolean;
  hasNext: boolean;
  onPrevious: () => void;
  onNext: () => void;
  /** The next page is loading. */
  loading?: boolean;
  className?: string;
};

function Chevron({ direction }: { direction: 'left' | 'right' }) {
  return (
    <svg viewBox="0 0 12 12" aria-hidden="true" className="block size-2.5">
      <path
        d={direction === 'left' ? 'M7.5 2.5 L4 6 L7.5 9.5' : 'M4.5 2.5 L8 6 L4.5 9.5'}
        fill="none"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/** The range a pager shows: "1–25 of 143", or "26–50" when the total is not known. */
function rangeText({ from, to, total }: Pick<PagerProps, 'from' | 'to' | 'total'>) {
  const range = to < from ? '0' : `${from.toLocaleString('en-US')}–${to.toLocaleString('en-US')}`;
  return total === undefined ? range : `${range} of ${total.toLocaleString('en-US')}`;
}

/**
 * Paging for a list: the range shown at the left, previous and next at the right. It sits at the
 * foot of the list's box, under a hairline. Previous and next hide when there is one page.
 */
export function Pager({
  from,
  to,
  total,
  hasPrevious,
  hasNext,
  onPrevious,
  onNext,
  loading = false,
  className,
}: PagerProps) {
  const showNav = hasPrevious || hasNext;
  return (
    <div
      data-slot="pager"
      className={cn(
        'border-hair text-ink-mid flex min-h-6 items-center justify-between gap-3 border-t px-4 py-2.5 text-[11px]',
        className
      )}
    >
      <span className="tabular-nums">{rangeText({ from, to, total })}</span>
      {showNav ? (
        <nav aria-label="Pages" className="inline-flex items-center gap-0.5">
          <button
            type="button"
            aria-label="Previous page"
            title="Previous page"
            disabled={!hasPrevious}
            onClick={onPrevious}
            className={quietIconButton}
          >
            <Chevron direction="left" />
          </button>
          <button
            type="button"
            aria-label="Next page"
            title="Next page"
            disabled={!hasNext || loading}
            aria-busy={loading || undefined}
            onClick={onNext}
            className={quietIconButton}
          >
            <Chevron direction="right" />
          </button>
        </nav>
      ) : null}
    </div>
  );
}
