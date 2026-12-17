import { createContext, useContext, type RefObject } from 'react';

/** The sheet: the element the page scrolls in, or null outside the sheet. */
export const SheetScrollContext = createContext<RefObject<HTMLDivElement | null> | null>(null);

/**
 * The sheet's scroll container, for a page that scrolls itself programmatically. Null when the
 * page is rendered outside the app shell (a standalone page, or a page under test).
 */
export function useSheetScrollContainer() {
  return useContext(SheetScrollContext);
}
