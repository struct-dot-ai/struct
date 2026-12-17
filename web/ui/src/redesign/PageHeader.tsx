import type { ReactNode } from 'react';
import { Link, type To } from 'react-router-dom';
import { cn } from '../cn';
import { focusRing } from './classes';

/**
 * The small link above a title on a page one level down. It is named after the page the person
 * came from and returns there; there is no breadcrumb trail.
 */
export type PageBack = { label: string; to: To } | { label: string; onClick: () => void };

export type PageHeaderProps = {
  /** The page's title, on its own line, at the same height on every page. */
  title: ReactNode;
  /** The way back, for a page one level down. */
  back?: PageBack;
  /** A small mark beside the title: an InfoMark, a home mark, a severity. */
  mark?: ReactNode;
  /** Controls that belong on the title's line of a page for one thing (a time range, a MoreMenu). */
  actions?: ReactNode;
  /** The tabs, at the left of the second line. */
  tabs?: ReactNode;
  /** The open tab's search, filters and one primary button, right-aligned on the second line. */
  controls?: ReactNode;
  className?: string;
};

function BackChevron() {
  return (
    <svg viewBox="0 0 12 12" aria-hidden="true" className="block size-2.5 flex-none">
      <path
        d="M7.5 2.5 L4 6 L7.5 9.5"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

const backLinkClass = `inline-flex cursor-pointer items-center gap-1.5 self-end rounded-[4px] border-0 bg-transparent p-0 text-[11px] leading-[1.35] text-ink-mid transition-colors hover:text-ink ${focusRing}`;

function BackLink({ back }: { back: PageBack }) {
  const content = (
    <>
      <BackChevron />
      {back.label}
    </>
  );
  if ('to' in back) {
    return (
      <Link to={back.to} className={backLinkClass}>
        {content}
      </Link>
    );
  }
  return (
    <button type="button" onClick={back.onClick} className={backLinkClass}>
      {content}
    </button>
  );
}

/**
 * The top of every redesigned page: 40px above the title (the back link sits in that space, so
 * the title does not move), the title line, and a second line with the tabs at the left and the
 * open tab's search, filters and primary button at the right.
 */
export function PageHeader({
  title,
  back,
  mark,
  actions,
  tabs,
  controls,
  className,
}: PageHeaderProps) {
  const hasSecondLine = tabs !== undefined || controls !== undefined;
  return (
    <header data-slot="page-header" className={cn('flex flex-col pb-[18px]', className)}>
      <div className="flex h-10 items-end pb-2.5">{back ? <BackLink back={back} /> : null}</div>
      <div className="flex min-h-8 flex-wrap items-center justify-between gap-x-6 gap-y-3">
        <div className="flex min-w-0 items-center gap-3">
          <h1 className="text-ink m-0 truncate text-[20px] font-medium leading-8 tracking-[-0.02em]">
            {title}
          </h1>
          {mark}
        </div>
        {actions !== undefined ? (
          <div className="ml-auto flex flex-wrap items-center justify-end gap-2">{actions}</div>
        ) : null}
      </div>
      {hasSecondLine ? (
        <div className="mt-[18px] flex flex-wrap items-center justify-between gap-x-6 gap-y-2.5">
          <div className="flex min-w-0 flex-wrap items-center gap-1">{tabs}</div>
          {controls !== undefined ? (
            <div className="ml-auto flex flex-wrap items-center justify-end gap-2">{controls}</div>
          ) : null}
        </div>
      ) : null}
    </header>
  );
}
