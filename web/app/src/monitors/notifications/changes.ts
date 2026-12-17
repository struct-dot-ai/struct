import type { MonitorTarget } from 'struct-web-ui/monitors';
import {
  DESTINATION_KINDS,
  type NotificationGroup,
  type NotificationGroupCreate,
  type NotificationGroupTestDestinationResult,
  type NotificationGroupUpdate,
} from 'struct-web-ui/monitors/notifications';
import { ApiError, apiRequest, describeApiError } from '../../api';
import { useSession } from '../../session';
import { groupPath, invalid, readGroup, readMonitors } from './reads';

export function groupError(error: unknown, fallback: string) {
  if (!(error instanceof ApiError)) return fallback;
  if (error.code === 'channel_not_found') return 'Check the Slack channel ID or link.';
  if (error.status === 409 || error.status === 400) return error.message;
  if (error.status === 404) return 'This group no longer exists.';
  return describeApiError(error) ?? fallback;
}

type TestAnswer = {
  groupId: string;
  ok: boolean;
  results: NotificationGroupTestDestinationResult[];
};

type DeleteAnswer = {
  deleted: boolean;
  movedMonitors: MonitorTarget[];
};

export function useGroupChanges() {
  const { csrf, signal, me } = useSession();

  async function write<T>(path: string, method: string, body?: unknown) {
    signal.throwIfAborted();
    if (me.permission !== 'admin') throw new ApiError(403, undefined, 'Administrator required.');
    const answer = await apiRequest<T>(csrf, path, { method, body, signal });
    signal.throwIfAborted();
    return answer;
  }

  return {
    async save(
      id: string | null,
      body: NotificationGroupCreate | (NotificationGroupUpdate & { expectedUpdatedAt: string })
    ) {
      const data =
        id === null
          ? await write<NotificationGroup>('/notification-groups/', 'POST', body)
          : await write<NotificationGroup>(groupPath(id), 'PATCH', body);
      if (id !== null && data.id !== id) invalid();
      return readGroup(data);
    },
    async test(id: string) {
      const response = await write<TestAnswer>(`${groupPath(id)}/test`, 'POST');
      if (
        response.groupId !== id ||
        typeof response.ok !== 'boolean' ||
        !Array.isArray(response.results) ||
        !response.results.every(
          (row) =>
            DESTINATION_KINDS.includes(row?.type) &&
            typeof row.target === 'string' &&
            typeof row.ok === 'boolean' &&
            (row.error == null || typeof row.error === 'string') &&
            (row.errorCode == null || typeof row.errorCode === 'string')
        )
      )
        invalid();
      return response.results;
    },
    async remove({ id, move }: { id: string; move?: { toGroupIds: string[] } }) {
      const path = groupPath(id);
      const response = move
        ? await write<DeleteAnswer>(`${path}/move-and-delete`, 'POST', move)
        : await write<DeleteAnswer>(path, 'DELETE');
      if (response.deleted !== true) invalid();
      return { movedMonitors: move ? readMonitors(response.movedMonitors) : [] };
    },
  };
}
