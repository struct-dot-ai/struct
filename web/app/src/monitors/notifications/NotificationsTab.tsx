import { useMutation, useQueryClient } from '@tanstack/react-query';
import { useMonitors, type MonitorsTabProps } from 'struct-web-ui/monitors';
import {
  AddDestination,
  DeleteGroupDialog as Dialog,
  GroupPanel as Panel,
  NotificationsTab as Groups,
  type DeleteGroupDialogProps,
  type GroupPanelProps,
  type GroupPanelSource,
  type NotificationGroup,
} from 'struct-web-ui/monitors/notifications';
import { ApiError, describeApiError } from '../../api';
import { useSession } from '../../session';
import { useNotificationGroups } from '../groups';
import { groupError, useGroupChanges } from './changes';
import { useGroupMonitors } from './reads';

function DeleteGroupDialog(props: DeleteGroupDialogProps) {
  const { useOpenFirings, toast, errorStatus } = useMonitors();
  const usage = useGroupMonitors(props.group.id, props.open);
  const changes = useGroupChanges();
  const remove = useMutation({ mutationFn: changes.remove, retry: false });
  return (
    <Dialog
      {...props}
      usage={usage.isError ? { ...usage, data: undefined } : usage}
      pending={remove.isPending}
      remove={(id) => remove.mutateAsync({ id })}
      move={(id, move) => remove.mutateAsync({ id, move })}
      useOpenFirings={useOpenFirings}
      success={toast.success}
      status={errorStatus}
      extractErrorMessage={groupError}
    />
  );
}

const source = {
  useCreate() {
    const { save } = useGroupChanges();
    return (body) => save(null, body);
  },
  useUpdate() {
    const { save } = useGroupChanges();
    return save;
  },
  useTest() {
    const changes = useGroupChanges();
    const test = useMutation({ mutationFn: changes.test, retry: false });
    return {
      ...test,
      results: test.data,
      send: (id, onSettled) => test.mutate(id, { onSettled }),
    };
  },
  useGroupMonitors,
  useSlackNames: () => new Map<string, string>(),
  useNoFallbackPhones: () => new Set<string>(),
  AddDestination,
  DeleteGroupDialog,
  extractErrorMessage: groupError,
  errorCode: (error) => (error instanceof ApiError ? error.code : undefined),
} satisfies Omit<GroupPanelSource, 'success'>;

function GroupPanel(props: GroupPanelProps) {
  const { toast } = useMonitors();
  return <Panel {...props} source={{ ...source, success: toast.success }} />;
}

export function NotificationsTab({ tabs }: MonitorsTabProps) {
  const { me, signal } = useSession();
  const client = useQueryClient();
  const groups = useNotificationGroups();
  if (me.permission !== 'admin') return null;

  return (
    <Groups
      tabs={tabs}
      groups={groups}
      canConfigure
      errorDetail={describeApiError}
      GroupPanel={GroupPanel}
      keep={(change) => {
        if (!signal.aborted) {
          client.setQueryData<NotificationGroup[]>(
            ['notification-groups'],
            (read) => read && change(read)
          );
        }
      }}
      refresh={async () => {
        if (signal.aborted) return;
        await Promise.all(
          [
            'notification-groups',
            'notification-group-monitors',
            'monitors',
            'services-monitors',
            'services-open-firings',
          ].map((name) => client.invalidateQueries({ queryKey: [name] }))
        );
      }}
    />
  );
}
