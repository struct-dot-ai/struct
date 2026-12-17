import { useQueryClient } from '@tanstack/react-query';
import type { ReactNode } from 'react';
import { useLocation } from 'react-router-dom';
import {
  ObservationHistory as History,
  ObservationPage as Detail,
  ObservationReadPane,
  ObservationsContext,
  ObservationsListPage as List,
} from 'struct-web-ui/observations';
import { observationExploreLink, traceExploreLink } from 'struct-web-ui/explore';
import { loginServer } from '../loginServer';
import { RangeChart } from '../services/RangeChart';
import { useSession } from '../session';
import { failure, observationApi, observationChanges } from './api';

function Observations({ children }: { children: ReactNode }) {
  const { csrf, me, signal } = useSession();
  const client = useQueryClient();
  const canConfigure = me.permission === 'admin';
  const { pathname } = useLocation();
  return (
    <ObservationsContext
      key={pathname}
      value={{
        cacheId: 'local',
        api: observationApi(csrf),
        useAddSetup: () => (canConfigure ? { server: loginServer() } : null),
        useChanges: () => (canConfigure ? observationChanges(csrf, signal) : undefined),
        onAction: () => {
          void client.invalidateQueries({ queryKey: ['/observations/history'] });
        },
        useActorNames: () => new Map(),
        RangeChart,
        failure,
        exploreLink: observationExploreLink,
        exploreTraceLink: traceExploreLink,
      }}
    >
      {children}
    </ObservationsContext>
  );
}

export function ObservationsListPage() {
  return (
    <Observations>
      <List />
    </Observations>
  );
}

export function ObservationPage() {
  return (
    <Observations>
      <ObservationReadPane>
        <Detail />
      </ObservationReadPane>
    </Observations>
  );
}

export function ObservationHistory() {
  return (
    <Observations>
      <ObservationReadPane history>
        <History />
      </ObservationReadPane>
    </Observations>
  );
}
