import * as DropdownMenuPrimitive from '@radix-ui/react-dropdown-menu';
import { menuItem, raisedSurface } from '../../redesign/classes';
import { MoreMenu, MoreMenuItem, MoreMenuSeparator } from '../../redesign/MoreMenu';
import {
  DropdownMenuSub,
  DropdownMenuSubContent,
  DropdownMenuSubTrigger,
} from '../../redesign/dropdown-menu';
import { cn } from '../../cn';
import { CheckMark, MenuChoice } from './DashboardFilterMenu';
import { canDelete, isOwner, shareNote } from './dashboards-list-format';
import type { DashboardSummary } from '../models';

export type DashboardRowActions = {
  onOpen: (dashboard: DashboardSummary) => void;
  onCopyLink: (dashboard: DashboardSummary) => void;
  onShare: (dashboard: DashboardSummary, visibility: DashboardSummary['visibility']) => void;
  onSetHome: (dashboard: DashboardSummary) => void;
  onDelete: (dashboard: DashboardSummary) => void;
};

type Props = DashboardRowActions & {
  dashboard: DashboardSummary;
  userId: string;
  isAdmin: boolean;
  /** This row is the workspace's home dashboard. */
  isHome?: boolean;
  /** A change to this dashboard is being saved. */
  busy: boolean;
};

/**
 * A row's three-dots menu: the home choice (shown as set on the home, offered to admins on the
 * other team dashboards), Open, Share, Copy link and Delete.
 */
export function DashboardRowMenu({
  dashboard,
  userId,
  isAdmin,
  isHome,
  busy,
  onOpen,
  onCopyLink,
  onShare,
  onSetHome,
  onDelete,
}: Props) {
  const note = shareNote(dashboard, userId, isHome === true);
  // Until the home is known, sharing waits too: the home must stay a team dashboard.
  const mayShare = isOwner(dashboard, userId) && isHome === false;
  return (
    <MoreMenu variant="row" label={`More for ${dashboard.title}`}>
      {isHome ? (
        <MoreMenuItem className="justify-between gap-4">
          Workspace home
          <CheckMark />
        </MoreMenuItem>
      ) : null}
      {isHome === false && isAdmin && dashboard.visibility === 'team' ? (
        <MoreMenuItem disabled={busy} onSelect={() => onSetHome(dashboard)}>
          Set as workspace home
        </MoreMenuItem>
      ) : null}
      <MoreMenuItem onSelect={() => onOpen(dashboard)}>Open</MoreMenuItem>
      <DropdownMenuSub>
        <DropdownMenuSubTrigger
          className={cn(menuItem, 'data-[state=open]:bg-fill-hover justify-between')}
        >
          Share
        </DropdownMenuSubTrigger>
        <DropdownMenuSubContent
          className={cn(raisedSurface, 'w-[250px] max-w-[86vw] rounded-[8px] p-1')}
        >
          {mayShare ? (
            <DropdownMenuPrimitive.RadioGroup
              value={dashboard.visibility}
              onValueChange={(value) => {
                if ((value === 'team' || value === 'private') && value !== dashboard.visibility) {
                  onShare(dashboard, value);
                }
              }}
            >
              <MenuChoice value="team" detail="Everyone in the workspace" disabled={busy}>
                Team
              </MenuChoice>
              <MenuChoice value="private" detail="Only you" disabled={busy}>
                Private
              </MenuChoice>
            </DropdownMenuPrimitive.RadioGroup>
          ) : null}
          {note ? (
            <p className="text-ink-mid m-0 px-2 pb-2 pt-1 text-[11px] leading-[1.45]">{note}</p>
          ) : null}
        </DropdownMenuSubContent>
      </DropdownMenuSub>
      <MoreMenuItem onSelect={() => onCopyLink(dashboard)}>Copy link</MoreMenuItem>
      {canDelete(dashboard, userId, isAdmin) ? (
        <>
          <MoreMenuSeparator />
          <MoreMenuItem destructive disabled={busy} onSelect={() => onDelete(dashboard)}>
            Delete dashboard
          </MoreMenuItem>
        </>
      ) : null}
    </MoreMenu>
  );
}
