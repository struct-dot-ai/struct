import type { MonitorTarget } from '../source';
import type { DestinationKind } from './group-view';

export type NotificationGroupDestination = {
  type: DestinationKind;
  config?: Record<string, unknown>;
  repeatIntervalSeconds?: number | null;
};

export type NotificationGroup = {
  id: string;
  name: string;
  description?: string | null;
  destinations?: NotificationGroupDestination[];
  monitorCount?: number;
  createdAt: string;
  updatedAt: string;
  createdBy?: string | null;
  updatedBy?: string | null;
};

export type NotificationGroupCreate = {
  name: string;
  description: string | null;
  destinations: NotificationGroupDestination[];
};

export type NotificationGroupUpdate =
  | { description: string | null }
  | { destinations: NotificationGroupDestination[] };

export type NotificationGroupTestDestinationResult = {
  type: DestinationKind;
  target: string;
  ok: boolean;
  error?: string | null;
  errorCode?: string | null;
};

export type GroupRead<T> = {
  data: T | undefined;
  isPending: boolean;
  isFetching: boolean;
  isError: boolean;
  error: unknown;
  refetch: () => unknown;
};

export type GroupMonitors = (id: string, enabled?: boolean) => GroupRead<MonitorTarget[]>;
