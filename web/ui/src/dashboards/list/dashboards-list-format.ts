import type { DashboardSummary } from '../models';

export { formatUpdated, ownerName } from '../format';

/** Only the owner changes who can open a dashboard. */
export function isOwner(dashboard: DashboardSummary, userId: string) {
  return Boolean(userId) && dashboard.owner?.actor.userId === userId;
}

/** The owner deletes a dashboard, and so can a workspace admin when it is the team's. */
export function canDelete(dashboard: DashboardSummary, userId: string, isAdmin: boolean) {
  return isOwner(dashboard, userId) || (isAdmin && dashboard.visibility === 'team');
}

/** What the Share menu says when its choice cannot be changed here, as the prototype words it. */
export function shareNote(
  dashboard: DashboardSummary,
  userId: string,
  isHome: boolean
): string | undefined {
  const mine = isOwner(dashboard, userId);
  if (mine && !isHome) {
    return undefined;
  }
  let opens = 'Only its owner can open it.';
  if (dashboard.visibility === 'team') {
    opens = 'Everyone in the workspace can open it.';
  } else if (mine) {
    opens = 'Only you can open it.';
  }
  if (!mine) {
    const owner = dashboard.owner?.name;
    return `${opens} ${owner ? `Only its owner, ${owner}, can change that.` : 'Only its owner can change that.'}`;
  }
  return `${opens} It is the workspace home, so it cannot be made private.`;
}
