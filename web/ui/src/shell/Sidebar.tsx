import { useEffect, useRef, useState, type ReactNode, type RefObject } from 'react';
import { clsx } from 'clsx';
import { PanelLeftOpen, XIcon } from 'lucide-react';
import { useMatch, Link } from 'react-router-dom';

import { Tooltip, TooltipContent, TooltipTrigger } from '../redesign/tooltip';
import { cn } from '../cn';
import type { SidebarNavGroup, SidebarNavItem } from './navigation';
import type { SidebarContextValue } from './SidebarContext';
/** Lucide draws on a 24-unit grid; the skin's icons are 16 px with a 1.3 px line. */
const iconProps = { size: 16, strokeWidth: 1.3, absoluteStrokeWidth: true } as const;

function Item({
  to,
  icon: Icon,
  label,
  isActive: isActiveOverride,
  isCollapsed,
  onNavigate,
}: SidebarNavItem & { isCollapsed: boolean; onNavigate: () => void }) {
  const routeMatch = useMatch({ path: to, end: false });
  const isActive = isActiveOverride ?? Boolean(routeMatch);
  const link = (
    <Link
      to={to}
      onClick={onNavigate}
      aria-label={label}
      aria-current={isActive ? 'page' : isActiveOverride}
      className={cn(
        // The icon keeps its place when the sidebar collapses: the padding never changes, the label goes.
        'rounded-control flex h-[26px] w-full shrink-0 items-center gap-2.5 px-2.5 text-left outline-none transition-colors',
        'focus-visible:ring-ring focus-visible:ring-2',
        isActive
          ? 'bg-fill-selected text-ink font-medium'
          : 'text-ink-sec hover:bg-fill-hover hover:text-ink'
      )}
    >
      <Icon {...iconProps} aria-hidden className="shrink-0" />
      <span className={cn('min-w-0 flex-1 truncate', isCollapsed && 'md:hidden')}>{label}</span>
    </Link>
  );
  if (!isCollapsed) {
    return link;
  }
  return (
    <Tooltip>
      <TooltipTrigger asChild>{link}</TooltipTrigger>
      <TooltipContent side="right" className="hidden md:block">
        {label}
      </TooltipContent>
    </Tooltip>
  );
}

function Group({
  label,
  hideLabel = false,
  items,
  isCollapsed,
  onNavigate,
  className,
}: {
  label?: string;
  hideLabel?: boolean;
  items: SidebarNavItem[];
  isCollapsed: boolean;
  onNavigate: () => void;
  className?: string;
}) {
  return (
    <div role="group" aria-label={label} className={cn('flex flex-col gap-0.5', className)}>
      {label && !hideLabel ? (
        // Collapsed, the label keeps its height, so the icons under it stay where they were.
        // `clsx`, not `cn`: tailwind-merge reads the skin's `text-small` as a colour and would drop
        // `text-ink-mid`. The same holds for the nav and the search chip below.
        <span
          className={clsx(
            'text-ink-mid text-small truncate px-2.5 pb-1.5',
            isCollapsed && 'md:invisible'
          )}
        >
          {label}
        </span>
      ) : null}
      {items.map((item) => (
        <Item key={item.to} {...item} isCollapsed={isCollapsed} onNavigate={onNavigate} />
      ))}
    </div>
  );
}

/** The prototype's sidebar toggle: a panel with its left column. */
function PanelGlyph() {
  return (
    <svg viewBox="0 0 16 16" aria-hidden className="size-4 shrink-0">
      <path
        d="M2.5 3.5h11v9h-11z M6.5 3.5v9"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.3"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/** Tailwind's `max-md`: below 48rem the sidebar is a drawer over the page. */
const DRAWER_QUERY = '(width < 48rem)';

function focusableIn(container: HTMLElement) {
  return Array.from(
    container.querySelectorAll<HTMLElement>('a[href], button:not([disabled])')
  ).filter((element) => element.getClientRects().length > 0);
}

/**
 * The open phone drawer holds the focus: it moves into the drawer, Tab and Shift+Tab cycle inside
 * it, Escape closes it, and the focus goes back to the control that opened it. The keys are heard
 * on the drawer itself, so a menu or the search dialog opened from it keeps its own.
 */
/** Whether the window is narrow enough for the sidebar to be a drawer; it follows resizes. */
function useIsDrawer() {
  const [isDrawer, setIsDrawer] = useState(() => window.matchMedia(DRAWER_QUERY).matches);
  useEffect(() => {
    const query = window.matchMedia(DRAWER_QUERY);
    const onChange = () => setIsDrawer(query.matches);
    query.addEventListener?.('change', onChange);
    return () => query.removeEventListener?.('change', onChange);
  }, []);
  return isDrawer;
}

function useDrawerFocus(navRef: RefObject<HTMLElement | null>, isOpen: boolean, close: () => void) {
  // Widening the window past the drawer turns it into the sidebar: the trap lets go then.
  const isDrawer = useIsDrawer();
  // The control that opened the drawer, kept across breakpoint changes until the drawer closes.
  const openerRef = useRef<HTMLElement | null>(null);
  useEffect(() => {
    if (!isOpen) {
      return;
    }
    openerRef.current =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const nav = navRef.current;
    return () => {
      // Closed: back to the menu button when the focus was in the drawer or on the scrim it closes
      // with, unless the window has grown past the drawer and hidden that button.
      const opener = openerRef.current;
      openerRef.current = null;
      const active = document.activeElement;
      if (
        opener?.isConnected &&
        window.matchMedia(DRAWER_QUERY).matches &&
        (active === document.body || nav?.parentElement?.contains(active))
      ) {
        opener.focus();
      }
    };
  }, [navRef, isOpen]);
  useEffect(() => {
    const nav = navRef.current;
    if (!isOpen || !nav || !isDrawer) {
      return;
    }
    focusableIn(nav)[0]?.focus();

    function onKeyDown(event: KeyboardEvent) {
      if (event.key === 'Escape') {
        event.preventDefault();
        close();
        return;
      }
      if (event.key !== 'Tab' || !nav) {
        return;
      }
      const controls = focusableIn(nav);
      const first = controls[0];
      const last = controls[controls.length - 1];
      if (event.shiftKey && document.activeElement === first) {
        event.preventDefault();
        last?.focus();
      } else if (!event.shiftKey && document.activeElement === last) {
        event.preventDefault();
        first?.focus();
      }
    }

    nav.addEventListener('keydown', onKeyDown);
    return () => nav.removeEventListener('keydown', onKeyDown);
  }, [navRef, isOpen, isDrawer, close]);
}

export function Sidebar({
  state,
  label = 'Primary',
  groups,
  tail = [],
  search,
  footer,
}: {
  state: SidebarContextValue;
  label?: string;
  groups: SidebarNavGroup[];
  tail?: SidebarNavItem[];
  search?: ReactNode;
  footer: ReactNode;
}) {
  const { isCollapsed, toggleSidebar, isMobileMenuOpen, closeMobileMenu } = state;
  const navRef = useRef<HTMLElement>(null);
  useDrawerFocus(navRef, isMobileMenuOpen, closeMobileMenu);
  return (
    <>
      {isMobileMenuOpen ? (
        <button
          className="bg-scrim fixed inset-0 z-30 border-0 p-0 md:hidden"
          onClick={closeMobileMenu}
          aria-label="Close navigation menu"
        />
      ) : null}
      <nav
        ref={navRef}
        aria-label={label}
        data-collapsed={isCollapsed ? '' : undefined}
        className={clsx(
          'bg-shell text-ink text-body flex flex-col gap-[22px] overflow-y-auto overflow-x-hidden px-2 pb-2 pt-3.5',
          // Narrow screens: a drawer over the page.
          'fixed inset-y-0 left-0 z-40 w-[232px] duration-200 ease-in-out',
          // Closed, it also leaves the keyboard's path: hidden once it has slid out, shown at once.
          isMobileMenuOpen
            ? 'shadow-raised translate-x-0 transition-transform'
            : '-translate-x-full transition-[translate,visibility] max-md:invisible',
          // Wide screens: a column of the shell, beside the sheet.
          'md:relative md:inset-auto md:z-auto md:h-full md:shrink-0 md:translate-x-0 md:shadow-none md:transition-none',
          isCollapsed ? 'md:w-[52px]' : 'md:w-[232px]'
        )}
      >
        <div
          className={cn(
            'flex min-h-6 shrink-0 items-center gap-1.5 pl-1.5 pr-2.5',
            isCollapsed && 'md:pr-0'
          )}
        >
          <Tooltip>
            <TooltipTrigger asChild>
              <button
                type="button"
                onClick={toggleSidebar}
                className="text-ink-muted hover:bg-fill-hover hover:text-ink rounded-control focus-visible:ring-ring hidden size-6 shrink-0 items-center justify-center outline-none transition-colors focus-visible:ring-2 md:inline-flex"
                aria-label={isCollapsed ? 'Expand sidebar' : 'Collapse sidebar'}
              >
                <PanelGlyph />
              </button>
            </TooltipTrigger>
            <TooltipContent side="right" className="hidden md:block">
              {isCollapsed ? 'Expand' : 'Collapse'}
            </TooltipContent>
          </Tooltip>
          <Link
            to="/"
            onClick={closeMobileMenu}
            aria-label="Home"
            className={cn(
              'font-code focus-visible:ring-ring rounded-[4px] text-[16px] font-medium tracking-[-0.02em] outline-none focus-visible:ring-2',
              isCollapsed && 'md:hidden'
            )}
          >
            {'{struct}'}
          </Link>

          {search}
        </div>
        {groups.map((group) => (
          <Group
            key={group.label}
            label={group.label || undefined}
            hideLabel={group.hideLabel}
            items={group.items}
            isCollapsed={isCollapsed}
            onNavigate={closeMobileMenu}
          />
        ))}
        {tail.length ? (
          <Group
            items={tail}
            isCollapsed={isCollapsed}
            onNavigate={closeMobileMenu}
            className="mt-auto"
          />
        ) : null}
        {footer}
      </nav>
    </>
  );
}
export function MobileMenuButton({ state }: { state: SidebarContextValue }) {
  const { isMobileMenuOpen, toggleMobileMenu } = state;
  return (
    <button
      type="button"
      onClick={toggleMobileMenu}
      className="text-ink-muted hover:bg-fill-hover hover:text-ink rounded-control focus-visible:ring-ring shrink-0 p-1.5 outline-none transition-colors focus-visible:ring-2"
      aria-label="Toggle navigation menu"
    >
      {isMobileMenuOpen ? <XIcon {...iconProps} /> : <PanelLeftOpen {...iconProps} />}
    </button>
  );
}
