import type { ReactNode } from 'react';
import { cn } from '../../cn';

export function KindPill({ children, className }: { children: ReactNode; className?: string }) {
  return (
    <span
      className={cn(
        'border-edge-strong text-ink-mid flex-none rounded-full border px-1.5 text-[10px] font-normal leading-4',
        className
      )}
    >
      {children}
    </span>
  );
}
