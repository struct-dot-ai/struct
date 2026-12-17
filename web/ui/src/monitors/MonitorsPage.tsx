import { useMemo } from 'react';
import { useSearchParams } from 'react-router-dom';
import { PageTabs } from '../redesign/PageTabs';
import { usePageTab } from '../redesign/usePageTab';

import { MonitorsTab } from './monitors-tab/MonitorsTab';
import { FiringsTab } from './firings/FiringsTab';
import { SlosTab } from '../slos/SlosTab';
import type { ComponentType, ReactNode } from 'react';

export type MonitorsTabProps = { tabs: ReactNode };
type MonitorTab = { id: string; label: string; Content: ComponentType<MonitorsTabProps> };
export const monitorTabs = {
  monitors: { id: 'monitors', label: 'Monitors' },
  slos: { id: 'slos', label: 'SLOs' },
  synthetics: { id: 'synthetics', label: 'Synthetics' },
  firings: { id: 'firings', label: 'Firings' },
  notifications: { id: 'notifications', label: 'Notifications' },
} as const;

export const MONITOR_TABS: readonly MonitorTab[] = [
  { ...monitorTabs.monitors, Content: MonitorsTab },
  { ...monitorTabs.slos, Content: SlosTab },
  { ...monitorTabs.firings, Content: FiringsTab },
];

export function MonitorsPage({
  tabs: monitorsTabs = MONITOR_TABS,
}: {
  tabs?: readonly MonitorTab[];
}) {
  const ids = useMemo(() => monitorsTabs.map((tab) => tab.id), [monitorsTabs]);
  const tabList = useMemo(
    () => monitorsTabs.map(({ id, label }) => ({ id, label })),
    [monitorsTabs]
  );
  const [params] = useSearchParams();
  const clear = useMemo(() => [...params.keys()].filter((name) => name !== 'tab'), [params]);
  const [tabId, setTab] = usePageTab(ids, { clear });
  const open = monitorsTabs.find((tab) => tab.id === tabId) ?? monitorsTabs[0];
  const { Content } = open;
  return (
    <div className="flex w-full flex-col">
      <Content
        tabs={<PageTabs tabs={tabList} value={open.id} onChange={setTab} label="Monitors" />}
      />
    </div>
  );
}
