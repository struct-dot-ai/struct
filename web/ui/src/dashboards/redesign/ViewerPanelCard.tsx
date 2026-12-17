import type { ComponentProps, ReactNode } from 'react';
import { Link } from 'react-router-dom';
import { menuItem, raisedSurface } from '../../redesign/classes';
import { MoreMenu, MoreMenuItem } from '../../redesign/MoreMenu';
import {
  DropdownMenuSub,
  DropdownMenuSubContent,
  DropdownMenuSubTrigger,
} from '../../redesign/dropdown-menu';
import { cn } from '../../cn';
import { type PanelCardProps, usePanelCard } from '../dashboard-panel-card';
import { DashboardReadMark } from '../DashboardReadMark';
import { timeLabel } from './viewer-time';
import { ViewerChart } from './ViewerChart';
import { ViewerTable } from './ViewerTable';
import type { DashboardExploreLinks, DashboardExploreUnavailable } from '../dashboard-explore-link';
import type { DashboardChartPanel } from '../DashboardChartPanel';
import type { DashboardTablePanel } from '../DashboardTablePanel';

const renderChart = (props: ComponentProps<typeof DashboardChartPanel>) => (
  <ViewerChart {...props} />
);
const renderTable = (props: ComponentProps<typeof DashboardTablePanel>) => (
  <ViewerTable {...props} />
);

const exploreLabel = 'Open in Explore';

/** Why an entry can't open yet: `main`'s words. */
const reasons: Record<DashboardExploreUnavailable, string> = {
  loading: 'Open in Explore is available once this panel loads.',
  failed: 'Open in Explore is unavailable because this query failed.',
  too_long: 'This query is too long to open in Explore.',
};

/**
 * `main`'s panel states inside the redesigned card: loading, no data, partial, failed, refused and
 * "loads when visible" keep their words and their order, and read as quiet notes. Red stays only on
 * a failure's mark; the amber of "no data" goes, since red is the only colour of status.
 */
const states = cn(
  'flex min-w-0 flex-1 flex-col text-[12px] leading-[1.45] text-ink-mid',
  '[&_[role=status]]:text-[11px] [&_[role=status]]:text-ink-mid',
  '[&_.text-amber-600]:text-ink-mid [&_.text-foreground]:text-ink'
);

type Entry = DashboardExploreLinks['entries'][number];

/** One document to open in Explore; one not ready yet says why under its name. */
function ExploreItem({ entry, label }: { entry: Entry; label: string }) {
  if (!entry.href) {
    return (
      <MoreMenuItem disabled className="h-auto flex-col items-start gap-0.5 py-1.5">
        <span className="min-w-0 break-words">{label}</span>
        {entry.unavailable ? (
          <span className="text-ink-mid text-[11px] font-normal">{reasons[entry.unavailable]}</span>
        ) : null}
      </MoreMenuItem>
    );
  }
  return (
    <MoreMenuItem asChild>
      <Link to={entry.href}>{label}</Link>
    </MoreMenuItem>
  );
}

export type ViewerPanelCardProps = PanelCardProps & {
  /** A minimum: the card grows to its row's tallest cell. */
  minHeight: number | string;
  fullScreen?: boolean;
  onFullScreen: () => void;
  className?: string;
  /** More entries after Open in Explore, such as Edit in Explore. */
  extraItems?: ReactNode;
};

/**
 * One panel in the redesign: a title, quiet chrome between hairlines, the panel's read
 * mark, and a three-dots menu with Open in Explore and Full screen. What it
 * reads, and when, is `main`'s card's ({@link usePanelCard}).
 */
export function ViewerPanelCard({
  minHeight,
  fullScreen = false,
  onFullScreen,
  className,
  extraItems,
  ...props
}: ViewerPanelCardProps) {
  const { title, panel, auto } = props;
  const { ref, titleRef, card, readLabels, explore, supported, content, monitorRefresh } =
    usePanelCard(props, renderChart, renderTable);
  const entries: Entry[] =
    panel.type !== 'narrative' && panel.type !== 'status' && supported ? explore.entries : [];
  return (
    <article
      ref={ref}
      aria-label={title}
      data-panel={props.panelKey}
      style={{ minHeight }}
      className={cn('relative flex min-w-0 flex-1 flex-col px-5 pb-[18px] pt-3.5', className)}
    >
      <header className="mb-2.5 flex min-h-[22px] min-w-0 items-center gap-2 pr-7">
        <h3
          ref={titleRef}
          tabIndex={-1}
          className="text-ink m-0 min-w-0 truncate text-[12px] font-medium outline-none"
        >
          {title}
        </h3>
        <div className="text-ink-mid ml-auto flex shrink-0 items-center gap-2 text-[11px]">
          {panel.type === 'status' && monitorRefresh !== undefined ? (
            <span>Latest check</span>
          ) : null}
          {panel.type !== 'status' && panel.time ? (
            <span className="tabular-nums">{timeLabel(panel.time)}</span>
          ) : null}
          {panel.type !== 'status' && readLabels.size > 0 ? (
            <DashboardReadMark card={card} labels={readLabels} auto={auto} cardTitle={titleRef} />
          ) : null}
        </div>
      </header>
      <MoreMenu variant="row" label={`${title}: panel options`} className="absolute right-3 top-3">
        {entries.length === 1 ? <ExploreItem entry={entries[0]} label={exploreLabel} /> : null}
        {entries.length > 1 ? (
          <DropdownMenuSub>
            <DropdownMenuSubTrigger className={menuItem}>{exploreLabel}</DropdownMenuSubTrigger>
            <DropdownMenuSubContent
              aria-label={exploreLabel}
              className={cn(raisedSurface, 'max-w-80 rounded-[8px] p-1')}
            >
              {entries.map((entry) => (
                <ExploreItem key={entry.key} entry={entry} label={entry.label} />
              ))}
            </DropdownMenuSubContent>
          </DropdownMenuSub>
        ) : null}
        {extraItems}
        <MoreMenuItem onSelect={onFullScreen}>
          {fullScreen ? 'Exit full screen' : 'Full screen'}
        </MoreMenuItem>
      </MoreMenu>
      <div className={states}>{content}</div>
    </article>
  );
}
