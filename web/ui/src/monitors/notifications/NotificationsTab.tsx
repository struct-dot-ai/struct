import { useCallback, useEffect, useRef, type MouseEvent } from 'react';
import { useSearchParams } from 'react-router-dom';
import { focusRing, outlinedButton } from '../../redesign/classes';
import { PageHeader } from '../../redesign/PageHeader';
import { SearchField } from '../../redesign/SearchField';
import { SidePanelLayout } from '../../redesign/SidePanel';
import { EmptyState, ErrorState, LoadingState } from '../../redesign/states';
import { useSidePanelParam } from '../../redesign/useSidePanelParam';
import { cn } from '../../cn';
import {
  destinationsText,
  groupMatches,
  usedByText,
  withoutGroup,
  withSavedGroup,
  GROUP_PARAM,
} from './group-view';
import type { ComponentType, ReactNode } from 'react';
import type { MonitorsTabProps } from '../MonitorsPage';
import type { GroupPanelProps } from './GroupPanel';
import type { NotificationGroup, GroupRead } from './models';

/** The panel's parameter: a group's id, or `new`. */
const NEW_GROUP = 'new';
const boxClass = 'border-edge overflow-hidden rounded-[8px] border';

type NotificationsTabProps = MonitorsTabProps & {
  canConfigure: boolean;
  groups: GroupRead<NotificationGroup[]>;
  keep: (change: (groups: readonly NotificationGroup[]) => NotificationGroup[]) => void;
  refresh: GroupPanelProps['refresh'];
  GroupPanel: ComponentType<GroupPanelProps>;
  children?: ReactNode;
  errorDetail?: (error: unknown) => string | undefined;
};

export function NotificationsTab({
  tabs,
  groups,
  canConfigure,
  keep,
  refresh,
  GroupPanel,
  children,
  errorDetail,
}: NotificationsTabProps) {
  const [params, setParams] = useSearchParams();
  const q = params.get('q') ?? '';
  const panel = useSidePanelParam(GROUP_PARAM);
  const list = groups.data ?? [];
  // A new group's name is checked against the groups, so New group waits for them to be read.
  const canCreate = canConfigure && groups.data !== undefined;
  const shown = list.filter((group) => groupMatches(group, q));
  const openGroup =
    panel.value && panel.value !== NEW_GROUP
      ? (list.find((group) => group.id === panel.value) ?? null)
      : null;
  const creating = panel.value === NEW_GROUP && canCreate;

  // The link as it is now, for a write answered after the person may have moved on: it moves the
  // panel only if the panel still shows what the write was started from, and keeps whatever else
  // the link says by then (a search typed meanwhile).
  const link = useRef({ params, setParams });
  useEffect(() => {
    link.current = { params, setParams };
  }, [params, setParams]);
  const panelAfterWrite = useCallback((from: string, to: string | null) => {
    const { params: now, setParams: setNow } = link.current;
    if (now.get(GROUP_PARAM) !== from) {
      return;
    }
    setNow((current) => {
      const updated = new URLSearchParams(current);
      if (to) {
        updated.set(GROUP_PARAM, to);
      } else {
        updated.delete(GROUP_PARAM);
      }
      return updated;
    });
  }, []);

  const setQ = (next: string) =>
    setParams(
      (current) => {
        const updated = new URLSearchParams(current);
        if (next) {
          updated.set('q', next);
        } else {
          updated.delete('q');
        }
        return updated;
      },
      { replace: true }
    );
  const openRow = (event: MouseEvent, group: NotificationGroup) => {
    if ((event.target as HTMLElement).closest('button, a')) {
      return;
    }
    panel.open(group.id);
  };

  let body;
  if (groups.isPending) {
    body = (
      <section className={boxClass}>
        <LoadingState rows={4} label="Loading notification groups" />
      </section>
    );
  } else if (groups.isError && !groups.data) {
    body = (
      <section className={boxClass}>
        <ErrorState
          error={groups.error}
          detail={errorDetail?.(groups.error)}
          size="pane"
          title="Could not load notification groups"
          onRetry={() => void groups.refetch()}
          retrying={groups.isFetching}
        />
      </section>
    );
  } else if (list.length === 0) {
    body = (
      <section className={boxClass}>
        <EmptyState size="pane" title="No notification groups" />
      </section>
    );
  } else if (shown.length === 0) {
    body = (
      <div
        className={cn(boxClass, 'text-ink-mid flex items-center gap-3 px-4 py-[18px] text-[12px]')}
      >
        No groups match
        <button type="button" onClick={() => setQ('')} className={cn(outlinedButton, 'h-6 px-2.5')}>
          Clear search
        </button>
      </div>
    );
  } else {
    body = (
      <section className={boxClass}>
        <table
          aria-label="Notification groups"
          className="w-full table-fixed border-collapse text-[12px]"
        >
          <thead>
            <tr className="text-ink-mid text-left text-[11px]">
              <th scope="col" className="py-[9px] pl-4 pr-2 font-normal">
                Name
              </th>
              <th
                scope="col"
                className={cn('hidden px-2 py-[9px] font-normal', !panel.value && 'md:table-cell')}
              >
                Destinations
              </th>
              <th scope="col" className="w-[120px] py-[9px] pl-2 pr-4 font-normal">
                Used by
              </th>
            </tr>
          </thead>
          <tbody>
            {shown.map((group) => {
              const selected = group.id === panel.value;
              return (
                <tr
                  key={group.id}
                  onClick={(event) => openRow(event, group)}
                  className={cn(
                    'border-hair hover:bg-fill-hover cursor-pointer border-t transition-colors',
                    selected && 'bg-fill-selected'
                  )}
                >
                  <td className="py-[12px] pl-4 pr-2 align-baseline">
                    <button
                      type="button"
                      aria-pressed={selected}
                      title={group.name}
                      onClick={() => panel.open(group.id)}
                      className={cn(
                        'text-ink block max-w-full cursor-pointer truncate rounded-[4px] border-0 bg-transparent p-0 text-left font-medium hover:underline',
                        focusRing
                      )}
                    >
                      {group.name}
                    </button>
                  </td>
                  <td
                    className={cn(
                      'text-ink-sec hidden truncate px-2 py-[12px] align-baseline',
                      !panel.value && 'md:table-cell'
                    )}
                  >
                    {destinationsText(group)}
                  </td>
                  <td className="text-ink-mid py-[12px] pl-2 pr-4 align-baseline">
                    {usedByText(group.monitorCount)}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </section>
    );
  }

  const panelNode =
    creating || openGroup ? (
      <GroupPanel
        group={creating ? null : openGroup}
        groups={list}
        canConfigure={canConfigure}
        onClose={panel.close}
        onSaved={(group) => keep((groups) => withSavedGroup(groups, group))}
        onCreated={(group) => {
          keep((groups) => withSavedGroup(groups, group));
          panelAfterWrite(NEW_GROUP, group.id);
        }}
        onDeleted={(groupId) => {
          keep((groups) => withoutGroup(groups, groupId));
          panelAfterWrite(groupId, null);
        }}
        refresh={refresh}
      />
    ) : null;

  return (
    <>
      <PageHeader
        title="Monitors"
        tabs={tabs}
        controls={<SearchField label="Search groups" value={q} onChange={setQ} />}
      />
      <SidePanelLayout panel={panelNode}>
        <div className="min-w-0 flex-1">
          <div className="mb-3 flex items-center gap-3">
            <h2 className="text-ink m-0 text-[13px] font-semibold">Groups</h2>
            <span className="flex-1" />
            {canCreate ? (
              <button
                type="button"
                onClick={() => panel.open(NEW_GROUP)}
                className={outlinedButton}
              >
                New group
              </button>
            ) : null}
          </div>
          {groups.isError && groups.data ? (
            <div role="alert" className="text-ink-mid mb-3 flex items-center gap-3 text-[11px]">
              Could not refresh the groups; showing the last ones loaded.
              <button
                type="button"
                onClick={() => void groups.refetch()}
                className={cn(outlinedButton, 'h-6 px-2.5')}
              >
                Try again
              </button>
            </div>
          ) : null}
          {body}
          {children}
        </div>
      </SidePanelLayout>
    </>
  );
}
