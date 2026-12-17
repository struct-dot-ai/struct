import { useEffect, useRef, type ReactNode } from 'react';
import { cn } from '../cn';
import { quietIconButton } from './classes';

/**
 * Below Tailwind's `md` (`max-md`, the shell drawer's `(width < 48rem)`): the panel covers the page
 * instead of sitting beside it.
 */
const NARROW = '(width < 48rem)';

/** Layers above the panel that take focus on purpose: its menus, dialogs and lists. */
const ABOVE =
  '[role="menu"], [role="dialog"], [role="alertdialog"], [role="listbox"], [data-radix-popper-content-wrapper]';

function narrowMedia() {
  return typeof window !== 'undefined' && typeof window.matchMedia === 'function'
    ? window.matchMedia(NARROW)
    : null;
}

function isEditable(target: EventTarget | null) {
  return (
    target instanceof HTMLElement &&
    (target.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(target.tagName))
  );
}

/**
 * The page and the panel beside it: the page keeps its width less the panel's, and the panel
 * stays in view while the page scrolls. With no panel, the page is as it was.
 */
export function SidePanelLayout({
  panel,
  children,
  className,
}: {
  /** A `SidePanel`, or null when none is open. */
  panel: ReactNode;
  children: ReactNode;
  className?: string;
}) {
  const page = useRef<HTMLDivElement>(null);
  const open = panel !== null && panel !== undefined && panel !== false;
  // While a panel covers the page on a narrow screen, the page underneath takes no focus.
  useEffect(() => {
    const node = page.current;
    const media = narrowMedia();
    if (!node || !open || !media) {
      return undefined;
    }
    const apply = () => node.toggleAttribute('inert', media.matches);
    apply();
    media.addEventListener('change', apply);
    return () => {
      media.removeEventListener('change', apply);
      node.removeAttribute('inert');
    };
  }, [open]);
  return (
    <div className={cn('flex min-w-0 items-start gap-6', className)}>
      <div ref={page} className="min-w-0 flex-1">
        {children}
      </div>
      {panel}
    </div>
  );
}

/**
 * Whether the panel sits in a part of the page that is not shown: a tab body kept mounted under
 * `hidden`, as Explore's are. Such a panel leaves the keys and the focus to what is shown.
 */
function inHiddenPart(node: HTMLElement | null): boolean {
  return node?.closest('[hidden]') != null;
}

/**
 * The pane that opens beside a list or a page (nothing opens in place under
 * its own row). Its title line has the title, an optional mark, optional actions and Close; the
 * rest scrolls by itself. Escape closes it, unless someone is typing in a field or a menu or
 * dialog above it takes the key. Keep its open state in the link (`useSidePanelParam`, or a route).
 */
export function SidePanel({
  title,
  label,
  mark,
  actions,
  onClose,
  children,
  className,
}: {
  title: ReactNode;
  /** The panel's accessible name when `title` is not plain text. */
  label?: string;
  /** A small mark after the title: a group, a state. */
  mark?: ReactNode;
  /** Controls before Close: a `MoreMenu variant="row"`. */
  actions?: ReactNode;
  onClose: () => void;
  children: ReactNode;
  className?: string;
}) {
  const close = useRef(onClose);
  useEffect(() => {
    close.current = onClose;
  }, [onClose]);

  // Over the page on a narrow screen, the panel takes focus (when it opens, or when the window
  // narrows), keeps it while it covers the page, and gives it back when it closes, once the page is
  // focusable again.
  const pane = useRef<HTMLElement>(null);
  useEffect(() => {
    const media = narrowMedia();
    if (!media) {
      return undefined;
    }
    let opener: HTMLElement | null = null;
    const take = () => {
      const node = pane.current;
      if (!media.matches || !node || inHiddenPart(node) || node.contains(document.activeElement)) {
        return;
      }
      opener ??= document.activeElement instanceof HTMLElement ? document.activeElement : null;
      node.focus();
    };
    const keep = (event: FocusEvent) => {
      const node = pane.current;
      const target = event.target;
      if (
        media.matches &&
        node &&
        !inHiddenPart(node) &&
        target instanceof Element &&
        !node.contains(target) &&
        !target.closest(ABOVE)
      ) {
        node.focus();
      }
    };
    take();
    media.addEventListener('change', take);
    document.addEventListener('focusin', keep);
    return () => {
      media.removeEventListener('change', take);
      document.removeEventListener('focusin', keep);
      const back = opener;
      window.setTimeout(() => {
        if (back?.isConnected) {
          back.focus();
        }
      }, 0);
    };
  }, []);

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (event.key !== 'Escape' || event.defaultPrevented || isEditable(event.target)) {
        return;
      }
      if (inHiddenPart(pane.current)) {
        return;
      }
      event.preventDefault();
      close.current();
    }
    document.addEventListener('keydown', onKeyDown);
    return () => document.removeEventListener('keydown', onKeyDown);
  }, []);

  return (
    <aside
      ref={pane}
      tabIndex={-1}
      aria-label={label ?? (typeof title === 'string' ? title : undefined)}
      data-slot="side-panel"
      className={cn(
        'border-edge bg-sheet flex min-w-0 flex-col overflow-y-auto border-l px-5 pb-8 pt-3.5 outline-none',
        // Beside the page on wide screens; over it on narrow ones.
        'md:sticky md:top-0 md:max-h-[calc(100dvh-12px)] md:max-w-[440px] md:flex-[1_0_380px]',
        'max-md:fixed max-md:inset-0 max-md:z-30 max-md:border-0',
        className
      )}
    >
      <div className="flex items-center justify-between gap-3">
        <div className="flex min-w-0 items-center gap-2.5">
          <h2 className="text-ink m-0 truncate text-[13px] font-semibold leading-[1.35]">
            {title}
          </h2>
          {mark}
        </div>
        <div className="flex flex-none items-center gap-1">
          {actions}
          <button
            type="button"
            aria-label="Close"
            title="Close"
            onClick={onClose}
            className={cn(quietIconButton, 'text-ink-muted hover:text-ink')}
          >
            <svg viewBox="0 0 12 12" aria-hidden="true" className="block size-2.5">
              <path
                d="M2.5 2.5 L9.5 9.5 M9.5 2.5 L2.5 9.5"
                fill="none"
                stroke="currentColor"
                strokeWidth="1.4"
                strokeLinecap="round"
              />
            </svg>
          </button>
        </div>
      </div>
      <div className="mt-3.5 min-h-0 flex-1">{children}</div>
    </aside>
  );
}
