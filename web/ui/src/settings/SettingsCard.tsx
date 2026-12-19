import type { ReactNode } from 'react';

/**
 * One card of a Settings tab, as the hosted app's Settings draws them: a title and what it is for,
 * an optional action beside the title, then its content.
 */
export function SettingsCard({
  title,
  description,
  action,
  children,
}: {
  title: string;
  description: ReactNode;
  action?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section
      aria-label={title}
      className="bg-card text-card-foreground flex flex-col gap-3 rounded-[8px] border py-4"
    >
      <div className="flex items-start justify-between gap-3 px-4 pb-3">
        <div className="flex min-w-0 flex-col gap-1.5">
          <h2 className="m-0 text-[13px] font-semibold leading-[1.35]">{title}</h2>
          <p className="text-muted-foreground m-0 text-[12px]">{description}</p>
        </div>
        {action}
      </div>
      <div className="px-4">{children}</div>
    </section>
  );
}
