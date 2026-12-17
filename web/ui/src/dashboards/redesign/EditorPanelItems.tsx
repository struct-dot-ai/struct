import { Link } from 'react-router-dom';
import { menuItem, raisedSurface } from '../../redesign/classes';
import { MoreMenuItem } from '../../redesign/MoreMenu';
import {
  DropdownMenuSub,
  DropdownMenuSubContent,
  DropdownMenuSubTrigger,
} from '../../redesign/dropdown-menu';
import type { DashboardV1, TimeRange } from '../dashboard-v1';
import { cn } from '../../cn';
import { editInExploreHref, panelQueryNames } from './editor-explore';
import type { PanelNode } from './viewer-layout';

function EditItem({ href, label }: { href: string | null; label: string }) {
  if (!href) {
    return (
      <MoreMenuItem disabled className="h-auto flex-col items-start gap-0.5 py-1.5">
        <span className="min-w-0 break-words">{label}</span>
        <span className="text-ink-mid text-[11px] font-normal">
          Its query reads a dashboard variable
        </span>
      </MoreMenuItem>
    );
  }
  return (
    <MoreMenuItem asChild>
      <Link to={href}>{label}</Link>
    </MoreMenuItem>
  );
}

/**
 * "Edit in Explore" on a panel's menu: opens the panel's own query in Explore at the
 * panel's time, to be saved back as the same panel. One entry per query the panel reads; a query
 * that reads a dashboard variable can't run in Explore unbound, so its entry says so instead.
 */
export function EditInExploreItems({
  dashboardId,
  document,
  node,
  time,
}: {
  dashboardId: string;
  document: DashboardV1;
  node: PanelNode;
  time: TimeRange;
}) {
  const names = panelQueryNames(node.panel);
  const href = (name: string) => editInExploreHref(dashboardId, document, node.id, name, time);
  if (names.length === 0) {
    return null;
  }
  if (names.length === 1) {
    return <EditItem href={href(names[0])} label="Edit in Explore" />;
  }
  return (
    <DropdownMenuSub>
      <DropdownMenuSubTrigger className={menuItem}>Edit in Explore</DropdownMenuSubTrigger>
      <DropdownMenuSubContent className={cn(raisedSurface, 'max-w-80 rounded-[8px] p-1')}>
        {names.map((name) => (
          <EditItem key={name} href={href(name)} label={name} />
        ))}
      </DropdownMenuSubContent>
    </DropdownMenuSub>
  );
}
