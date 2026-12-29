import { useQueryClient } from '@tanstack/react-query';
import type { ReactNode } from 'react';
import { useParams } from 'react-router-dom';
import { toast } from 'sonner';
import {
  isSyntheticRule,
  MonitorContext,
  MONITOR_TABS,
  monitorTabs,
  MonitorPage as Detail,
  MonitorsPage as List,
  useFiringWrites as useWrites,
  useMonitorChanges,
  useMonitorSilence,
  type FiringRequest,
  type MonitorFiring,
  type MonitorSource,
} from 'struct-web-ui/monitors';
import { SyntheticCheckPage, SyntheticsTab } from 'struct-web-ui/monitors/synthetics';
import { monitorExploreHref } from 'struct-web-ui/explore';
import { apiRequest, describeApiError, withParams } from '../api';
import { useSession } from '../session';
import { ServerSlos } from '../slos';
import { NotificationsTab } from './notifications';
import { firingPath, monitorPath, monitorReads } from './reads';
import { checkHrefs, Synthetics, useSyntheticChecks } from './synthetics';

function Monitors({ children }: { children: ReactNode }) {
  const { csrf, me, signal } = useSession();
  const client = useQueryClient();
  const canChange = me.permission === 'admin';
  const reads = monitorReads(csrf);

  async function refreshMonitors(includeGroups = false) {
    if (signal.aborted) return;
    const keys = ['monitors', 'services-monitors', 'services-open-firings'];
    if (includeGroups) keys.push('notification-groups');
    await Promise.all(keys.map((name) => client.invalidateQueries({ queryKey: [name] })));
  }

  const transport = {
    refresh: () => refreshMonitors(),
    signal,
    toast,
    errorStatus: reads.errorStatus,
    errorMessage: (error: unknown, fallback: string) => describeApiError(error) ?? fallback,
  };

  const firingAction =
    (action: 'resolve' | 'redispatch') =>
    async ({ monitorId, firingId, data }: FiringRequest) => {
      const firing = await apiRequest<MonitorFiring>(
        csrf,
        `${firingPath(monitorId, firingId)}/${action}`,
        { method: 'POST', body: data, signal }
      );
      if (
        firing.monitorId !== monitorId ||
        firing.id !== firingId ||
        (action === 'resolve' && !firing.endedAt)
      ) {
        throw new Error('Invalid firing');
      }
    };

  const source: MonitorSource = {
    ...reads,
    useChanges() {
      const changes = useMonitorChanges({
        ...transport,
        update: (id, body) => apiRequest(csrf, monitorPath(id), { method: 'PUT', body, signal }),
        async remove(id) {
          const result = await apiRequest<{ deleted: boolean }>(csrf, monitorPath(id), {
            method: 'DELETE',
            signal,
          });
          if (result.deleted !== true) throw new Error('Invalid deletion');
        },
        listFirings: (params) => reads.listFirings(params, signal),
        refresh: () => refreshMonitors(true),
      });
      return canChange ? changes : null;
    },
    useSilence() {
      const silence = useMonitorSilence({
        ...transport,
        silence: (id, body) =>
          apiRequest(csrf, `${monitorPath(id)}/silence`, { method: 'POST', body, signal }),
        endSilence: (id) =>
          apiRequest(csrf, `${monitorPath(id)}/silence`, { method: 'DELETE', signal }),
      });
      return canChange ? silence : null;
    },
    useRefreshMonitor: () => null,
    exploreHref: (monitor, window) => monitorExploreHref(monitor, window),
    useFiringWrites() {
      const writes = useWrites({
        ...transport,
        resolve: firingAction('resolve'),
        resend: firingAction('redispatch'),
        queued: true,
      });
      return canChange ? writes : null;
    },
    useEditLinks(monitor, editable) {
      const changeable = canChange && editable;
      // A synthetic check keeps its alert's name and condition in step, so its alert is edited in
      // the check's form, or from the Synthetics tab while the check is not known.
      const synthetic = isSyntheticRule(monitor);
      const checks = useSyntheticChecks(csrf, changeable && synthetic);
      if (!changeable) return {};
      const duplicate = withParams('/monitors/new', { from: monitor.id });
      if (!synthetic) return { edit: `${monitorPath(monitor.id)}/edit`, duplicate };
      const check = checks.data?.monitors.find((row) => row.alertMonitorId === monitor.id);
      return { edit: check ? checkHrefs.edit(check.id) : checkHrefs.list, duplicate };
    },
    newMonitorHref: canChange ? '/monitors/new' : undefined,
    groupsHref: canChange
      ? (group) => withParams('/monitors', { tab: 'notifications', group })
      : undefined,
    toast,
  };

  return <MonitorContext value={source}>{children}</MonitorContext>;
}

const [monitorsTab, slosTab, ...laterTabs] = MONITOR_TABS;
const tabs = [
  monitorsTab,
  slosTab,
  { ...monitorTabs.synthetics, Content: SyntheticsTab },
  ...laterTabs,
];
const adminTabs = [...tabs, { ...monitorTabs.notifications, Content: NotificationsTab }];

export function MonitorsPage() {
  const { me } = useSession();
  return (
    <Monitors>
      <ServerSlos>
        <Synthetics>
          <List tabs={me.permission === 'admin' ? adminTabs : tabs} />
        </Synthetics>
      </ServerSlos>
    </Monitors>
  );
}

export function SyntheticPage() {
  const { checkId } = useParams();
  return (
    <Monitors key={checkId ?? 'new'}>
      <Synthetics>
        <SyntheticCheckPage />
      </Synthetics>
    </Monitors>
  );
}

export function MonitorPage() {
  const { monitorId } = useParams();
  return (
    <Monitors key={monitorId}>
      <Detail />
    </Monitors>
  );
}
