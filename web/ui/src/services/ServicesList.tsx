import { useMemo, useState } from 'react';
import { arrangeRows, attentionNames, serviceRows, ServicesOverview } from '../index';
import { focusRing } from '../redesign/classes';
import { PageHeader } from '../redesign/PageHeader';
import { SearchField } from '../redesign/SearchField';
import { EmptyState, ErrorState, LoadingState } from '../redesign/states';
import { TimeBar } from '../redesign/TimeBar';
import { useTimeRange } from '../redesign/useTimeRange';
import { cn } from '../cn';
import {
  isTruncated,
  readSeries,
  readTable,
  servicesTableDocument,
  sparklinesDocument,
} from './documents';
import { SERVICES_DEFAULT_RANGE, serviceLink } from './serviceLinks';
import { INVENTORY_LOOKBACK_SECONDS } from './signals';
import { useServices } from './source';
import type { ReactNode } from 'react';

function useNoSignals(): undefined {
  return undefined;
}

export function ServicesList({ setup }: { setup?: ReactNode }) {
  const {
    useInventory,
    useSignals = useNoSignals,
    useRead,
    useMonitors,
    RangeChart,
    describeFailure,
    describeMonitorFailure,
  } = useServices();
  const time = useTimeRange({ defaultRange: SERVICES_DEFAULT_RANGE });
  const [search, setSearch] = useState('');
  const tableDocument = useMemo(() => servicesTableDocument(time.window), [time.window]);
  const table = useRead(tableDocument);
  const inventory = useInventory();
  const signals = useSignals(time);
  const monitors = useMonitors();

  const rows = useMemo(
    () =>
      serviceRows(
        inventory.names,
        readTable(table.data?.result),
        monitors.byService,
        signals?.byService
      ),
    [table.data, inventory.names, monitors.byService, signals?.byService]
  );

  const tileNames = useMemo(() => attentionNames(rows), [rows]);
  const sparkDocument = useMemo(
    () => (tileNames.length ? sparklinesDocument(tileNames, time.window) : null),
    [tileNames, time.window]
  );
  const sparks = useRead(sparkDocument);
  // An explicit refetch skips `enabled`: with no tile, there is nothing to read.
  const retrySparks = () => {
    if (sparkDocument) {
      void sparks.refetch();
    }
  };
  const sparkPoints = useMemo(
    () => readSeries(sparks.data?.result, ['service.name']),
    [sparks.data]
  );

  const { shown, attention, healthy } = arrangeRows(rows, search);

  const pending =
    table.isPending ||
    inventory.read.isPending ||
    monitors.isPending ||
    (signals?.read.isPending ?? false);
  // Explore's words fit only a telemetry read; the monitors list says what its server said, or nothing.
  const readFailure = table.error ?? inventory.read.error ?? signals?.read.error;
  const failure = readFailure ?? monitors.error;

  let body;
  if (failure) {
    body = (
      <ErrorState
        error={failure}
        title="Could not load services"
        detail={readFailure ? describeFailure(readFailure) : describeMonitorFailure(failure)}
        onRetry={() => {
          void table.refetch();
          void inventory.read.refetch();
          if (signals && signals.window.sinceSeconds !== INVENTORY_LOOKBACK_SECONDS) {
            void signals.read.refetch();
          }
          void monitors.refetch();
          retrySparks();
        }}
      />
    );
  } else if (pending) {
    body = <LoadingState size="page" label="Loading services" />;
  } else if (!rows.length) {
    body = <EmptyState title="No services sent telemetry in the last 7 days" action={setup} />;
  } else if (!shown.length) {
    body = (
      <EmptyState
        title="No services match"
        action={
          <button
            type="button"
            className={cn(
              'text-ink cursor-pointer rounded-[4px] border-0 bg-transparent p-0 text-[12px] underline',
              focusRing
            )}
            onClick={() => setSearch('')}
          >
            Show all services
          </button>
        }
      />
    );
  } else {
    body = (
      <ServicesOverview
        attention={attention}
        healthy={healthy}
        linkFor={(name) => serviceLink(name, time)}
        chartFor={(row) => (
          <RangeChart
            window={time.window}
            series={[
              { name: 'Errors %', points: sparkPoints.get(row.name)?.get('error_rate') ?? [] },
            ]}
            status={row.state === 'firing'}
            height={64}
            label={`${row.name} error rate. Drag across to zoom to that time range.`}
            onSelect={time.setWindow}
          />
        )}
        sparkError={!!sparks.error}
        onRetrySparks={retrySparks}
        trafficTruncated={isTruncated(table.data?.result)}
        inventoryTruncated={inventory.truncated}
        signalsWindow={signals?.window}
        signalsTruncated={signals?.truncated}
      />
    );
  }

  return (
    <div className="flex w-full min-w-0 flex-col gap-4 pb-10">
      <PageHeader
        title="Services"
        actions={<SearchField label="Search services" value={search} onChange={setSearch} />}
      />
      <TimeBar time={time} />
      {body}
    </div>
  );
}
