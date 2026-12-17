import type { ReactNode } from 'react';

/** What a page shows in place of its rows: loading, empty, failed or not on this server. */
export function PageState({
  title,
  detail,
  action,
  busy = false,
}: {
  title: string;
  detail?: string;
  action?: ReactNode;
  busy?: boolean;
}) {
  return (
    <div
      role={busy ? 'status' : undefined}
      className="flex flex-col items-center gap-2 px-6 py-12 text-center"
    >
      <p className="text-ink m-0 text-[13px] font-medium">{title}</p>
      {detail ? <p className="text-ink-mid m-0 max-w-[480px] text-[12px]">{detail}</p> : null}
      {action}
    </div>
  );
}

/** A page's title on its own line, and its controls beside it. */
export function PageTitle({ title, children }: { title: string; children?: ReactNode }) {
  return (
    <div className="flex flex-wrap items-center justify-between gap-3">
      <h1 className="text-ink m-0 text-[20px] font-medium tracking-[-0.02em]">{title}</h1>
      {children}
    </div>
  );
}
