import type { MouseEvent, ReactNode } from 'react';
import { Link, useNavigate } from 'react-router-dom';
import { focusRing } from '../classes';
import { cn } from '../cn';
import { ACCESS_LABEL, formatUpdated, ownerName, type DashboardRowSource } from './format';

function DashboardRow({
  dashboard,
  userId,
  href,
  actions,
}: {
  dashboard: DashboardRowSource;
  userId: string;
  href: string | undefined;
  actions: ReactNode;
}) {
  const navigate = useNavigate();
  const updated = formatUpdated(dashboard.updatedAt);

  // The whole row opens the dashboard; a click on its link or its menu does its own thing.
  const openRow = (event: MouseEvent<HTMLTableRowElement>) => {
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.button !== 0) {
      return;
    }
    if ((event.target as HTMLElement).closest('a, button, input, [role="menu"], [role="dialog"]')) {
      return;
    }
    if (href) {
      void navigate(href);
    }
  };

  return (
    <tr
      onClick={href ? openRow : undefined}
      className={
        href
          ? 'border-hair hover:bg-fill-hover cursor-pointer border-t transition-colors'
          : 'border-hair hover:bg-fill-hover border-t transition-colors'
      }
    >
      <td className="px-4 py-[13px]">
        {href ? (
          <Link
            to={href}
            title={dashboard.title}
            className={cn(
              'text-ink block truncate rounded-[4px] font-medium hover:underline',
              focusRing
            )}
          >
            {dashboard.title}
          </Link>
        ) : (
          <span title={dashboard.title} className="text-ink block truncate font-medium">
            {dashboard.title}
          </span>
        )}
      </td>
      <td className="text-ink-mid hidden truncate px-2 py-[13px] text-[11px] md:table-cell">
        {dashboard.folder ?? ''}
      </td>
      <td className="text-ink-mid hidden truncate px-2 py-[13px] text-[11px] lg:table-cell">
        {ownerName(dashboard, userId)}
      </td>
      <td className="text-ink-mid px-2 py-[13px] text-[11px] tabular-nums">
        <time dateTime={dashboard.updatedAt} title={updated.title}>
          {updated.label}
        </time>
      </td>
      <td className="text-ink-mid hidden px-2 py-[13px] text-right text-[11px] sm:table-cell">
        {ACCESS_LABEL[dashboard.visibility]}
      </td>
      <td className="py-[9px] pl-2 pr-4">
        <span className="flex items-center justify-end gap-1.5">{actions}</span>
      </td>
    </tr>
  );
}

/**
 * The Dashboards table: each dashboard's name, folder, owner, when it last changed and who can
 * open it. `userId` is the person looking, whose dashboards say "You". With `linkFor`, a name
 * links to the dashboard's page and a click on its row opens it; without it the names are text.
 * `actionsFor` fills a row's last cell: the app's marks and menu for that dashboard.
 */
export function DashboardsTable<T extends DashboardRowSource>({
  dashboards,
  userId,
  linkFor,
  actionsFor,
}: {
  dashboards: readonly T[];
  userId: string;
  linkFor?: (dashboard: T) => string;
  actionsFor?: (dashboard: T) => ReactNode;
}) {
  return (
    <table aria-label="Dashboards" className="w-full table-fixed border-collapse text-[12px]">
      <thead>
        <tr className="text-ink-mid text-left text-[11px]">
          <th scope="col" className="px-4 py-[9px] font-normal">
            Name
          </th>
          <th scope="col" className="hidden w-[140px] px-2 py-[9px] font-normal md:table-cell">
            Folder
          </th>
          <th scope="col" className="hidden w-[130px] px-2 py-[9px] font-normal lg:table-cell">
            Owner
          </th>
          <th scope="col" className="w-[96px] px-2 py-[9px] font-normal">
            Updated
          </th>
          <th
            scope="col"
            className="hidden w-[72px] px-2 py-[9px] text-right font-normal sm:table-cell"
          >
            Access
          </th>
          <th scope="col" className="w-[64px] px-4 py-[9px]">
            <span className="sr-only">Actions</span>
          </th>
        </tr>
      </thead>
      <tbody>
        {dashboards.map((dashboard) => (
          <DashboardRow
            key={dashboard.id}
            dashboard={dashboard}
            userId={userId}
            href={linkFor?.(dashboard)}
            actions={actionsFor?.(dashboard)}
          />
        ))}
      </tbody>
    </table>
  );
}
