import { useQuery } from '@tanstack/react-query';
import type { NotificationGroup } from 'struct-web-ui/monitors/notifications';
import { apiRequest } from '../api';
import { useSession } from '../session';
import { readGroup } from './notifications/reads';

export function useNotificationGroups() {
  const { csrf, me } = useSession();
  return useQuery({
    queryKey: ['notification-groups'],
    enabled: me.permission === 'admin',
    queryFn: async ({ signal }) => {
      const data = await apiRequest<{ groups: NotificationGroup[] }>(
        csrf,
        '/notification-groups/',
        {
          signal,
        }
      );
      return data.groups.map(readGroup);
    },
  });
}
