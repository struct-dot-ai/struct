import { useContext, useLayoutEffect, useRef, type ReactNode } from 'react';
import { useLocation } from 'react-router-dom';
import { SheetScrollContext } from './sheet-context';
import { cn } from '../cn';

/**
 * The page area of the sheet. It is the scroll container, so a
 * page that grows scrolls here with one thin scrollbar while the shell keeps the window's height.
 * A page that is exactly its height (`h-full`) fills it and scrolls its own panes. It holds the
 * page's side padding (32 px, 16 px on a phone), the space above the title (40 px, 24 px on a
 * phone, or the PageHeader's own where a page has one) and the 64 px band at the foot that the
 * floating controls can cover.
 */
export function SheetScroll({ children, className }: { children: ReactNode; className?: string }) {
  const ref = useRef<HTMLDivElement>(null);
  const { pathname } = useLocation();

  // A new page opens at its top. Tabs and filters change only the query string and keep the place.
  // A page that scrolls a pane of its own marks it `data-scroll-reset`, so that pane opens at its
  // top too when the same page shows another record (an Issue, a deployment audit).
  useLayoutEffect(() => {
    const sheet = ref.current;
    if (!sheet) {
      return;
    }
    sheet.scrollTop = 0;
    sheet.querySelectorAll<HTMLElement>('[data-scroll-reset]').forEach((pane) => {
      pane.scrollTop = 0;
    });
  }, [pathname]);

  return (
    <SheetScrollContext.Provider value={ref}>
      <div
        ref={ref}
        data-sheet-scroll=""
        className={cn(
          'relative min-h-0 flex-1 overflow-auto px-4 pb-16 pt-6 md:px-8 md:pt-10',
          // A page's PageHeader holds the space above its title itself.
          'has-[[data-slot=page-header]]:pt-0',
          className
        )}
      >
        {children}
      </div>
    </SheetScrollContext.Provider>
  );
}

/**
 * For a page that manages its own panes: inside the sheet it fills the sheet edge to edge, the
 * sheet stops scrolling and drops its padding, and each pane scrolls inside itself. Outside the
 * app shell (a standalone page, or a page under test) it is a plain full-height column.
 */
export function SheetPanes({ children, className }: { children: ReactNode; className?: string }) {
  const inSheet = useContext(SheetScrollContext) !== null;
  return (
    <div
      data-sheet-panes=""
      className={cn(
        inSheet ? 'absolute inset-0 flex flex-col overflow-hidden' : 'flex h-full min-h-0 flex-col',
        className
      )}
    >
      {children}
    </div>
  );
}
