import type { ComponentType } from 'react';
import type { Monitor, MonitorThreshold } from '../models';
import type { MonitorSource } from '../source';
import type { BacktestProps } from './MonitorBacktestPanel';
import type { MonitorValueProps } from './MonitorValueCombobox';
import type { PresetExpansionRequest, PresetExpansionState } from './presetExpansion';

export type MonitorCreate = Pick<
  Monitor,
  | 'name'
  | 'description'
  | 'severity'
  | 'sourceType'
  | 'sourceConfig'
  | 'enabled'
  | 'labels'
  | 'notificationGroupIds'
  | 'noDataBehavior'
  | 'noDataThresholdSeconds'
  | 'forSeconds'
  | 'recoveryForSeconds'
> & {
  deliveryConfigs?: Record<string, unknown>[];
  groupByKeys?: string[];
  threshold?: MonitorThreshold;
  evaluationWindowSeconds?: number;
  cadenceSeconds?: number;
};

export type MonitorUpdate = Partial<MonitorCreate>;

export type MonitorTemplateInfo = {
  id: string;
  recommendedThreshold: MonitorThreshold;
  recommendedCadenceSeconds: number;
  recommendedEvaluationWindowSeconds: number;
  recommendedNoDataBehavior: NonNullable<Monitor['noDataBehavior']>;
  recommendedScopeMode: 'across_all' | 'fan_out';
  naturalGroupBy?: string | null;
};

export type Templates = { templates: MonitorTemplateInfo[] };
export type Presets = { presets: { form?: MonitorTemplateInfo | null }[] };

type Catalog<T> = {
  data: T | undefined;
  isError: boolean;
  isFetching: boolean;
  isPending: boolean;
  refetch: () => unknown;
};

export type GroupList = Catalog<{ id: string; name: string }[]> & { isSuccess: boolean };

export type MonitorFormSource = Pick<
  MonitorSource,
  'useMonitor' | 'useMonitorList' | 'useOpenFirings' | 'errorStatus'
> & {
  useTemplates: () => Catalog<Templates>;
  usePresets: (enabled: boolean) => Catalog<Presets>;
  useNotificationGroups: () => GroupList;
  useSave: () => {
    create: (data: MonitorCreate) => Promise<{ id: string }>;
    update: (id: string, data: MonitorUpdate) => Promise<unknown>;
    refresh: (ids?: readonly string[]) => Promise<void>;
    signal?: AbortSignal;
  };
  usePresetExpansion: (request: PresetExpansionRequest | null) => PresetExpansionState;
  readOnly?: (monitor: Monitor | null) => string | null;
  extraPreset?: { href: string; label: string };
  monitorHref: (id: string) => string;
  Preview: ComponentType<BacktestProps>;
  ValueCombobox: ComponentType<MonitorValueProps>;
};
