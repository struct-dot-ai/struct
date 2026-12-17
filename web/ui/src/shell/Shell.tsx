import interLicense from '@fontsource-variable/inter/LICENSE?url';
import geistLicense from '@fontsource-variable/geist-mono/LICENSE?url';
import type { ReactNode } from 'react';
import { cn } from '../cn';
import { Toaster } from '../redesign/sonner';
import { SheetScroll } from './Sheet';

export function Shell({
  className,
  navigation,
  menuButton,
  mobileTopBarRight,
  children,
  overlay,
}: {
  className?: string;
  navigation: ReactNode;
  menuButton: ReactNode;
  mobileTopBarRight?: ReactNode;
  children: ReactNode;
  overlay?: ReactNode;
}) {
  return (
    <div
      data-shell=""
      className={cn(
        'bg-shell text-ink flex h-dvh flex-col overflow-hidden px-1.5 pb-1.5 md:flex-row md:gap-1.5 md:pt-1.5',

        className
      )}
    >
      <link rel="license" title="Inter" href={interLicense} />
      <link rel="license" title="Geist Mono" href={geistLicense} />
      {navigation}
      {/* Narrow screens: the bar that opens the sidebar, on the shell above the sheet. */}
      <div className="flex h-9 shrink-0 items-center justify-between gap-2 md:hidden">
        {menuButton}
        {mobileTopBarRight}
      </div>
      <main
        data-pane="sheet"
        className="bg-sheet border-edge rounded-sheet shadow-sheet flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden border"
      >
        <SheetScroll>{children}</SheetScroll>
      </main>

      {overlay}
      <Toaster offset={{ bottom: '5.5rem' }} />
    </div>
  );
}
