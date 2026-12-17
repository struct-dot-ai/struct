import { useMemo, useState, type ReactNode } from 'react';
import { ChevronDown } from 'lucide-react';
import { Link } from 'react-router-dom';
import { focusRing, menuItem, raisedSurface } from '../redesign/classes';
import { MoreMenu, MoreMenuItem } from '../redesign/MoreMenu';
import { PageHeader } from '../redesign/PageHeader';
import { type RangeMark, type RangePoint } from '../redesign/RangeChart';
import { ErrorState, LoadingState } from '../redesign/states';
import { TimeBar } from '../redesign/TimeBar';
import { rangeLabel } from '../redesign/timeWords';
import { useTimeRange, type TimeRangeControl } from '../redesign/useTimeRange';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '../redesign/dropdown-menu';
import { cn } from '../cn';
import { deploysOf, latencyDocument, readSeries, trafficDocument } from './documents';
import { SERVICES_DEFAULT_RANGE, serviceLink, servicesLink } from './serviceLinks';
import {
  CallsSection,
  DeploysSection,
  MetricsSection,
  MonitorsLine,
  RoutesSection,
  SaturationSection,
} from './ServiceSections';
import { useServices, useVersionStarts } from './source';
/** Switch service: every service in the 7-day inventory, read once the menu first opens. */
function SwitchService({ current, time }: { current: string; time: TimeRangeControl }) {
  const [opened, setOpened] = useState(false);
  const { useInventory } = useServices();
  const inventory = useInventory(opened);
  const services = useMemo(
    () => [...new Set([...inventory.names, current])].sort((a, b) => a.localeCompare(b)),
    [inventory.names, current]
  );
  let status: ReactNode = null;
  if (inventory.read.error) {
    status = (
      <DropdownMenuItem
        className={menuItem}
        onSelect={(event) => {
          event.preventDefault();
          void inventory.read.refetch();
        }}
      >
        <span className="min-w-0 flex-1">Could not load services</span>
        <span className="text-ink-mid text-[11px]">Try again</span>
      </DropdownMenuItem>
    );
  } else if (inventory.read.isPending) {
    status = (
      <DropdownMenuItem disabled className={menuItem}>
        Loading services
      </DropdownMenuItem>
    );
  }
  return (
    <DropdownMenu modal={false} onOpenChange={(open) => open && setOpened(true)}>
      <DropdownMenuTrigger
        aria-label="Switch service"
        title="Switch service"
        className={cn(
          'text-ink-muted hover:bg-fill-hover hover:text-ink data-[state=open]:bg-fill-selected inline-flex size-6 flex-none cursor-pointer items-center justify-center rounded-[6px] border-0 bg-transparent p-0',
          focusRing
        )}
      >
        <ChevronDown aria-hidden="true" className="size-3.5" />
      </DropdownMenuTrigger>
      <DropdownMenuContent
        align="start"
        sideOffset={4}
        className={cn(
          raisedSurface,
          'max-h-[320px] min-w-[220px] overflow-y-auto rounded-[8px] p-1'
        )}
      >
        {status}
        {services.map((name) => (
          <DropdownMenuItem key={name} asChild className={menuItem}>
            <Link to={serviceLink(name, time)} aria-current={name === current ? 'page' : undefined}>
              <span className="min-w-0 flex-1 truncate">{name}</span>
              {name === current ? <span className="text-ink-mid text-[11px]">Open</span> : null}
            </Link>
          </DropdownMenuItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

type Legend = { label: string; look: 'line' | 'dashed' | 'status' | 'mark' };

function LegendKey({ items }: { items: Legend[] }) {
  return (
    <span className="text-ink-mid flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px]">
      {items.map(({ label, look }) => (
        <span key={label} className="inline-flex items-center gap-1.5">
          <span
            aria-hidden="true"
            className={cn(
              'inline-block w-3.5',
              look === 'mark' ? 'bg-ink-muted h-2.5 w-px' : 'h-0 border-t-[1.5px]',
              look === 'dashed' && 'border-ink-muted border-dashed',
              look === 'status' && 'border-status',
              look === 'line' && 'border-series-0'
            )}
          />
          {label}
        </span>
      ))}
    </span>
  );
}

function ChartCard({
  title,
  legend,
  read,
  children,
}: {
  title: string;
  legend: Legend[];
  read: { isPending: boolean; error: unknown; refetch: () => unknown };
  children: ReactNode;
}) {
  const { describeFailure } = useServices();
  let body = children;
  if (read.error) {
    body = (
      <ErrorState
        size="panel"
        error={read.error}
        title={`Could not load ${title.toLowerCase()}`}
        detail={describeFailure(read.error)}
        onRetry={() => void read.refetch()}
        className="h-[170px]"
      />
    );
  } else if (read.isPending) {
    body = (
      <LoadingState size="panel" className="h-[170px]" label={`Loading ${title.toLowerCase()}`} />
    );
  }
  return (
    <section aria-label={title} className="min-w-0">
      <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1.5 pb-3">
        <h2 className="text-ink-sec m-0 text-[13px] font-medium">{title}</h2>
        <LegendKey items={legend} />
      </div>
      {body}
    </section>
  );
}

function points(series: ReturnType<typeof readSeries>, output: string): RangePoint[] {
  return series.get('')?.get(output) ?? [];
}

export function ServiceView({ service }: { service: string }) {
  const { useRead, useMonitors, useSentMetrics, RangeChart, exploreLink, monitorsLink, copyText } =
    useServices();
  const time = useTimeRange({ defaultRange: SERVICES_DEFAULT_RANGE });
  const { read: versionsRead, versions, since } = useVersionStarts(service);
  const monitors = useMonitors();
  const sent = useSentMetrics(service);
  const trafficDoc = useMemo(() => trafficDocument(service, time.window), [service, time.window]);
  const latencyDoc = useMemo(() => latencyDocument(service, time.window), [service, time.window]);
  const traffic = useRead(trafficDoc);
  const latency = useRead(latencyDoc);
  const trafficSeries = useMemo(() => readSeries(traffic.data?.result), [traffic.data]);
  const latencySeries = useMemo(() => readSeries(latency.data?.result), [latency.data]);

  const allDeploys = useMemo(
    () => deploysOf(versions.get(service) ?? [], since),
    [versions, service, since]
  );
  const inRange = useMemo(
    () =>
      allDeploys.filter((deploy) => deploy.at >= time.window.from && deploy.at <= time.window.to),
    [allDeploys, time.window]
  );
  const lastBefore = allDeploys.find((deploy) => deploy.at < time.window.from) ?? null;
  const marks: RangeMark[] = inRange.map((deploy) => ({ at: deploy.at, label: deploy.version }));
  const serviceMonitors = monitors.byService.get(service) ?? [];
  const rangeWords =
    'range' in time.state
      ? `in the ${rangeLabel(time.state.range).toLowerCase()}`
      : 'in this range';
  const chartLabel = `${service}. Drag across to zoom to that time range.`;
  const now = Date.now();

  return (
    <div className="flex w-full min-w-0 flex-col gap-4 pb-10">
      <PageHeader
        back={{ label: 'Services', to: servicesLink(time) }}
        title={service}
        mark={<SwitchService current={service} time={time} />}
        actions={
          <MoreMenu>
            {exploreLink ? (
              <MoreMenuItem asChild>
                <Link to={exploreLink(service, time)}>Open in Explore</Link>
              </MoreMenuItem>
            ) : null}
            {monitorsLink ? (
              <MoreMenuItem asChild>
                <Link to={monitorsLink(service)}>Open in Monitors</Link>
              </MoreMenuItem>
            ) : null}
            <MoreMenuItem onSelect={() => void copyText(window.location.href)}>
              Copy link
            </MoreMenuItem>
          </MoreMenu>
        }
        className="pb-0"
      />
      <MonitorsLine service={service} monitors={serviceMonitors} read={monitors} />
      <TimeBar time={time} />
      <div className="grid grid-cols-1 gap-x-10 gap-y-7 lg:grid-cols-2">
        <ChartCard
          title="Requests"
          read={traffic}
          legend={[
            { label: 'requests /s', look: 'line' },
            { label: '1d earlier', look: 'dashed' },
            ...(marks.length ? [{ label: 'deploy', look: 'mark' as const }] : []),
          ]}
        >
          <RangeChart
            window={time.window}
            series={[{ name: 'requests /s', points: points(trafficSeries, 'requests') }]}
            comparison={{ name: '1d earlier', points: points(trafficSeries, 'requests_1d') }}
            marks={marks}
            height={170}
            label={`Requests, ${chartLabel}`}
            onSelect={time.setWindow}
          />
        </ChartCard>
        <ChartCard
          title="Latency"
          read={latency}
          legend={[
            { label: 'p95 1d earlier', look: 'dashed' },
            ...(marks.length ? [{ label: 'deploy', look: 'mark' as const }] : []),
          ]}
        >
          <RangeChart
            window={time.window}
            series={(['p50', 'p95', 'p99'] as const).map((name) => ({
              name,
              points: points(latencySeries, name),
            }))}
            comparison={{ name: 'p95 1d earlier', points: points(latencySeries, 'p95_1d') }}
            marks={marks}
            height={170}
            label={`Latency in ms, ${chartLabel}`}
            onSelect={time.setWindow}
          />
        </ChartCard>
        <ChartCard
          title="Errors"
          read={traffic}
          legend={[
            { label: 'errors %', look: 'status' },
            { label: '1d earlier', look: 'dashed' },
            ...(marks.length ? [{ label: 'deploy', look: 'mark' as const }] : []),
          ]}
        >
          <RangeChart
            window={time.window}
            series={[{ name: 'errors %', points: points(trafficSeries, 'error_rate') }]}
            comparison={{ name: '1d earlier', points: points(trafficSeries, 'error_rate_1d') }}
            marks={marks}
            status
            height={170}
            label={`Errors, ${chartLabel}`}
            onSelect={time.setWindow}
          />
        </ChartCard>
        <RoutesSection service={service} window={time.window} />
      </div>
      <div className="grid grid-cols-1 gap-x-10 gap-y-7 pt-3 lg:grid-cols-2">
        <div className="lg:col-span-2">
          <DeploysSection
            service={service}
            deploys={inRange}
            lastBefore={lastBefore}
            rangeWords={rangeWords}
            versions={versionsRead}
            now={now}
          />
        </div>
        <SaturationSection service={service} window={time.window} catalog={sent} />
        <CallsSection service={service} window={time.window} />
        <div className="lg:col-span-2">
          <MetricsSection service={service} />
        </div>
      </div>
    </div>
  );
}
