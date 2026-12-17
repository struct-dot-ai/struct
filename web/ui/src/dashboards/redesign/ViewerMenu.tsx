import type { ReactNode } from 'react';
import { Check } from 'lucide-react';
import { menuItem, outlinedButton, raisedSurface } from '../../redesign/classes';
import { MoreMenu, MoreMenuFact, MoreMenuItem, MoreMenuSeparator } from '../../redesign/MoreMenu';
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '../../redesign/alert-dialog';
import {
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSub,
  DropdownMenuSubContent,
  DropdownMenuSubTrigger,
} from '../../redesign/dropdown-menu';
import { cn } from '../../cn';
import { type DashboardActionsProps, useDashboardActions } from '../actions/useDashboardActions';
import { utcMoment } from './viewer-time';

/** The workspace's home dashboard, as the menu shows it ({@link useViewerHome}). */
export type ViewerHome = {
  /** This dashboard is the workspace's home: it stays with the team. */
  isHome: boolean;
  /** Whether the workspace's home has been read; until then sharing and Set as home wait. */
  known: boolean;
  /** Set when the person is an admin and this team dashboard isn't home yet. */
  setHome?: () => void;
  settingHome?: boolean;
};

/** Who can open the dashboard, and why the person can't change it, when they can't. */
function accessNote(
  visibility: DashboardActionsProps['dashboard']['visibility'],
  mine: boolean,
  ownerName: string | undefined,
  isHome: boolean
) {
  let opens = 'Only its owner can open it.';
  if (visibility === 'team') {
    opens = 'Everyone in the workspace can open it.';
  } else if (mine) {
    opens = 'Only you can open it.';
  }
  if (!mine) {
    return `${opens} Only its owner${ownerName ? `, ${ownerName},` : ''} can change that.`;
  }
  return isHome ? `${opens} It is the workspace home, so it can't be made private.` : opens;
}

export type ViewerMenuProps = DashboardActionsProps & {
  /** Reruns every panel on screen; absent while no version is shown. */
  onRefresh?: () => void;
  onHistory: () => void;
  home?: ViewerHome;
  /** More entries at the top of the menu, such as Arrange panels. */
  extraItems?: ReactNode;
};

/**
 * The dashboard's three-dots menu: its facts, then Refresh, History, Share (its own
 * menu), Copy link, Set as home and Delete. Eligibility, writes and stale-write handling are
 * `main`'s ({@link useDashboardActions}).
 */
export function ViewerMenu({
  onRefresh,
  onHistory,
  home,
  extraItems,
  readOnly = false,
  ...props
}: ViewerMenuProps) {
  const { dashboard, userId } = props;
  const {
    active,
    busy,
    deleted,
    owner,
    canDelete,
    blocked,
    deleteOpen,
    deleteChanged,
    confirmationError,
    writesDisabled,
    setDeleteTarget,
    setDeleteError,
    copyLink,
    changeVisibility,
    confirmDelete,
  } = useDashboardActions(props);
  const locked = deleted || readOnly;
  const mine = Boolean(dashboard.owner && dashboard.owner.actor.userId === userId);
  const ownerName = mine ? 'You' : dashboard.owner?.name;
  const isHome = home?.isHome ?? false;
  return (
    <>
      <MoreMenu label="Dashboard actions" disabled={deleted}>
        {dashboard.folder ? <MoreMenuFact label="Folder" value={dashboard.folder} /> : null}
        {ownerName ? <MoreMenuFact label="Owner" value={ownerName} /> : null}
        {dashboard.latestVersion ? (
          <MoreMenuFact label="Version" value={`v${dashboard.latestVersion}`} />
        ) : null}
        {utcMoment(dashboard.updatedAt) ? (
          <MoreMenuFact label="Last saved" value={utcMoment(dashboard.updatedAt)} />
        ) : null}
        <MoreMenuSeparator />
        {extraItems}
        {onRefresh ? <MoreMenuItem onSelect={onRefresh}>Refresh</MoreMenuItem> : null}
        <MoreMenuItem onSelect={onHistory}>History</MoreMenuItem>
        <DropdownMenuSub>
          <DropdownMenuSubTrigger disabled={locked} className={menuItem}>
            Share
          </DropdownMenuSubTrigger>
          <DropdownMenuSubContent className={cn(raisedSurface, 'w-60 rounded-[8px] p-1')}>
            {owner && !isHome && (home?.known ?? true) ? (
              <DropdownMenuRadioGroup
                aria-label="Access"
                value={dashboard.visibility}
                onValueChange={(value) => void changeVisibility(value)}
              >
                <DropdownMenuRadioItem
                  value="team"
                  disabled={writesDisabled}
                  className="text-[12px]"
                  onSelect={(event) => event.preventDefault()}
                >
                  Team
                </DropdownMenuRadioItem>
                <DropdownMenuRadioItem
                  value="private"
                  disabled={writesDisabled}
                  className="text-[12px]"
                  onSelect={(event) => event.preventDefault()}
                >
                  Private
                </DropdownMenuRadioItem>
              </DropdownMenuRadioGroup>
            ) : (
              <p className="text-ink-mid m-0 px-2 py-1.5 text-[12px] leading-[1.45]">
                {accessNote(dashboard.visibility, mine, dashboard.owner?.name, isHome)}
              </p>
            )}
            {blocked !== undefined && (
              <p role="alert" className="text-status m-0 px-2 py-1.5 text-[11px]">
                {blocked}
              </p>
            )}
          </DropdownMenuSubContent>
        </DropdownMenuSub>
        <MoreMenuItem disabled={locked} onSelect={() => void copyLink()}>
          Copy link
        </MoreMenuItem>
        {isHome ? (
          <MoreMenuItem>
            <Check aria-hidden="true" className="size-3.5" />
            Workspace home
          </MoreMenuItem>
        ) : null}
        {!isHome && home?.setHome ? (
          <MoreMenuItem disabled={locked || home.settingHome} onSelect={home.setHome}>
            Set as workspace home
          </MoreMenuItem>
        ) : null}
        {canDelete ? (
          <>
            <MoreMenuSeparator />
            <MoreMenuItem
              destructive
              disabled={busy || locked}
              onSelect={() => {
                setDeleteError(undefined);
                setDeleteTarget(dashboard);
              }}
            >
              Delete
            </MoreMenuItem>
          </>
        ) : null}
      </MoreMenu>
      {canDelete ? (
        <AlertDialog
          open={deleteOpen}
          onOpenChange={(open) => {
            if (!open && !active.current) {
              setDeleteTarget(null);
            }
          }}
        >
          <AlertDialogContent className="sm:max-w-md">
            <AlertDialogHeader>
              <AlertDialogTitle>Delete dashboard?</AlertDialogTitle>
              <AlertDialogDescription>
                You can restore it for 30 days with the CLI.
              </AlertDialogDescription>
            </AlertDialogHeader>
            {confirmationError !== undefined && (
              <p role="alert" className="text-status text-[12px]">
                {confirmationError}
              </p>
            )}
            <AlertDialogFooter>
              <AlertDialogCancel disabled={busy}>Cancel</AlertDialogCancel>
              <button
                type="button"
                className={cn(outlinedButton, 'border-status text-status hover:bg-status-tint')}
                disabled={writesDisabled || deleteChanged}
                onClick={() => void confirmDelete()}
              >
                {busy ? 'Deleting…' : 'Delete'}
              </button>
            </AlertDialogFooter>
          </AlertDialogContent>
        </AlertDialog>
      ) : null}
    </>
  );
}
