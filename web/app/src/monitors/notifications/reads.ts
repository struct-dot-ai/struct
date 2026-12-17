import { useQuery } from '@tanstack/react-query';
import type { MonitorTarget } from 'struct-web-ui/monitors';
import {
  DESTINATION_KINDS,
  MAX_GROUP_RECEIVERS,
  type NotificationGroup,
  type NotificationGroupDestination,
} from 'struct-web-ui/monitors/notifications';
import { ApiError, apiRequest, NOT_STRUCT } from '../../api';
import { useSession } from '../../session';

export function invalid(): never {
  throw new ApiError(200, NOT_STRUCT, 'Unexpected notification group response.');
}

function validId(id: string) {
  return typeof id === 'string' && /^[a-zA-Z0-9_-]+$/.test(id);
}

export function groupPath(id: string) {
  if (!validId(id) || id === 'new') invalid();
  return `/notification-groups/${id}`;
}

const mask = '********';
const tagged = /^\*{8}#[a-f0-9]{16}$/;

function validDestination(destination: NotificationGroupDestination) {
  const config = destination?.config;
  if (!config || typeof config !== 'object' || Array.isArray(config)) return false;
  const repeat = destination.repeatIntervalSeconds;
  if (repeat != null && (!Number.isInteger(repeat) || repeat < 60)) return false;
  switch (destination.type) {
    case 'slack':
      return (
        typeof config.channel === 'string' &&
        Boolean(config.channel.trim()) &&
        (config.bot_token ?? config.botToken) === mask &&
        (config.botToken ?? config.bot_token) === mask
      );
    case 'pagerduty': {
      const key = config.routing_key ?? config.routingKey;
      if (key == null) return typeof (config.service_id ?? config.serviceId) === 'string';
      return typeof key === 'string' && tagged.test(key) && (config.routingKey ?? key) === key;
    }
    case 'webhook': {
      if (typeof config.url !== 'string') return false;
      if ([config.hmac_secret, config.hmacSecret].some((value) => value && value !== mask))
        return false;
      if (
        config.headers != null &&
        (typeof config.headers !== 'object' ||
          Array.isArray(config.headers) ||
          Object.values(config.headers).some((value) => value !== mask))
      )
        return false;
      try {
        const url = new URL(config.url);
        if (url.protocol !== 'https:' || url.username || url.password || url.search) return false;
        return tagged.test(url.pathname.slice(1) + url.hash) || (url.pathname === '/' && !url.hash);
      } catch {
        return false;
      }
    }
    default:
      return DESTINATION_KINDS.includes(destination.type);
  }
}

export function readGroup(group: NotificationGroup): NotificationGroup {
  if (
    !group ||
    typeof group.name !== 'string' ||
    (group.description != null && typeof group.description !== 'string') ||
    typeof group.updatedAt !== 'string' ||
    !Number.isFinite(Date.parse(group.updatedAt)) ||
    (group.monitorCount != null && !Number.isInteger(group.monitorCount)) ||
    !Array.isArray(group.destinations) ||
    group.destinations.length > MAX_GROUP_RECEIVERS ||
    !group.destinations.every(validDestination)
  )
    invalid();
  groupPath(group.id);
  return group;
}

export function readMonitors(monitors: MonitorTarget[]) {
  if (
    !Array.isArray(monitors) ||
    !monitors.every((row) => validId(row?.id) && typeof row.name === 'string')
  )
    invalid();
  return monitors;
}

export function useGroupMonitors(id: string, enabled = true) {
  const session = useSession();
  return useQuery({
    queryKey: ['notification-group-monitors', id],
    enabled: enabled && session.me.permission === 'admin',
    staleTime: 0,
    queryFn: async ({ signal }) => {
      session.signal.throwIfAborted();
      const answer = await apiRequest<{ monitors: MonitorTarget[] }>(
        session.csrf,
        `${groupPath(id)}/monitors`,
        { signal }
      );
      return readMonitors(answer.monitors);
    },
  });
}
