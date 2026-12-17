import type { ReactNode } from 'react';
import { cn } from '../cn';

/** A section of one service's page: its title on its own line, then its body. */
export function Section({
  title,
  id,
  children,
  className,
}: {
  title: ReactNode;
  id: string;
  children: ReactNode;
  className?: string;
}) {
  return (
    <section aria-labelledby={id} className={cn('min-w-0', className)}>
      <h2 id={id} className="text-ink m-0 pb-2.5 text-[13px] font-medium">
        {title}
      </h2>
      {children}
    </section>
  );
}
