import { useMemo, type ReactNode } from 'react';
import { Link } from 'react-router-dom';
import { bodyCell, headCell, numberCell, Sparkline, StateMark, TextButton } from '../index';
import { focusRing } from '../redesign/classes';
import type { RangePoint } from '../redesign/RangeChart';
import { ErrorState, LoadingState } from '../redesign/states';
import { MINUTE, type TimeWindow } from '../redesign/timeWords';
import { cn } from '../cn';
import { Section } from './Section';
import {
  DEPLOY_SIDE_MS,
  deploySide,
  callsDocument,
  deployWindowsDocument,
  isTruncated,
  lastValue,
  peakValue,
  readDeployWindows,
  readSeries,
  readTable,
  routesDocument,
  ROWS_READ,
  saturationDocument,
  saturationMetrics,
  type Deploy,
  type SaturationKey,
  type SentMetric,
} from './documents';
import { formatBytes, formatDeployTime, formatMs, formatPercent, formatRate } from './format';
import { METRIC_PAGES } from './catalog';
import { useServices } from './source';
import type { ServiceMonitor } from './health';

/** A value at or past this share of its limit is hot, and red. */
const HOT_SHARE = 0.9;
/** An after value this much worse than its before value is red. */
const WORSE = 1.25;

/** The most monitors the line names; the rest share a count. */
export const MONITORS_NAMED = 3;

/**
 * The service's firing monitors, by name as `monitorsByService` lists them. It names at most
 * three, then says how many more, which opens the Monitors list searched for the service. A
 * monitor in any other state is never on the line, so a service with none firing has no line.
 * Nothing shows until both reads are in: the monitors arrive before their open firings, and a
 * monitor named then would have no "how long".
 */
export function MonitorsLine({
  service,
  monitors,
  read,
}: {
  service: string;
  monitors: readonly ServiceMonitor[];
  read: { isPending: boolean; error: unknown; refetch: () => unknown };
}) {
  const { describeMonitorFailure, monitorLink, monitorsLink } = useServices();
  if (read.error) {
    return (
      <ErrorState
        size="panel"
        error={read.error}
        title="Could not load monitors"
        detail={describeMonitorFailure(read.error)}
        onRetry={() => void read.refetch()}
      />
    );
  }
  if (read.isPending) {
    return null;
  }
  const firing = monitors.filter((monitor) => monitor.state === 'firing');
  if (!firing.length) {
    return null;
  }
  const more = firing.length - MONITORS_NAMED;
  return (
    <ul aria-label="Monitors" className="m-0 flex list-none flex-wrap gap-x-6 gap-y-2 p-0">
      {firing.slice(0, MONITORS_NAMED).map((monitor) => (
        <li key={monitor.id} className="flex min-w-0 items-baseline gap-2">
          <StateMark state={monitor.state} note={monitor.note} />
          {monitorLink ? (
            <Link
              to={monitorLink(monitor.id)}
              className={cn('text-ink truncate text-[12px] hover:underline', focusRing)}
            >
              {monitor.name}
            </Link>
          ) : (
            <span className="text-ink truncate text-[12px]">{monitor.name}</span>
          )}
        </li>
      ))}
      {more > 0 ? (
        <li>
          {monitorsLink ? (
            <Link
              to={monitorsLink(service)}
              className={cn('text-ink rounded-[4px] text-[12px] underline', focusRing)}
            >
              {more} more
            </Link>
          ) : (
            <span className="text-ink text-[12px]">{more} more</span>
          )}
        </li>
      ) : null}
    </ul>
  );
}

/** A number and its unit; a dash stands alone. */
function withUnit(text: string, unit: string) {
  return text === '–' ? text : `${text}${unit}`;
}

function SectionState({
  read,
  title,
}: {
  read: { isPending: boolean; error: unknown; refetch: () => unknown };
  title: string;
}) {
  const { describeFailure } = useServices();
  if (read.error) {
    return (
      <ErrorState
        size="panel"
        error={read.error}
        title={title}
        detail={describeFailure(read.error)}
        onRetry={() => void read.refetch()}
      />
    );
  }
  return read.isPending ? <LoadingState size="panel" rows={3} /> : null;
}

/**
 * A section's body once its read answered; until then its loading state. A failure comes first,
 * even over what an earlier read kept, so a failed Try again never shows old rows as current.
 */
function Loaded({
  read,
  title,
  children,
}: {
  read: { data?: unknown; isPending: boolean; error: unknown; refetch: () => unknown };
  title: string;
  children: ReactNode;
}) {
  return read.error || !read.data ? <SectionState read={read} title={title} /> : children;
}

function Quiet({ children }: { children: string }) {
  return <p className="text-ink-mid m-0 py-2 text-[12px]">{children}</p>;
}

/** Said under a table that a read stopped at `ROWS_READ` rows. */
function Cut({ result, what }: { result: unknown; what: string }) {
  return isTruncated(result) ? (
    <p className="text-ink-mid m-0 pt-2 text-[12px]">
      {`Showing the ${ROWS_READ.toLocaleString('en-US')} busiest ${what}.`}
    </p>
  ) : null;
}

/**
 * Part of the catalog hit a read limit (its `discovery_notice`): metrics or their labels may be
 * missing, which is not the same as not sent. Explore says it in the same words.
 */
function PartialNotice({ parts, onRetry }: { parts: readonly string[]; onRetry: () => void }) {
  return parts.length ? (
    <p
      role="status"
      className="text-ink-mid m-0 flex flex-wrap items-baseline gap-x-3 gap-y-1 pt-2 text-[12px]"
    >
      <span>{`Part of the catalog hit a read limit and is left out: ${parts.join(', ')}.`}</span>
      <TextButton onClick={onRetry}>Try again</TextButton>
    </p>
  ) : null;
}

type TrafficRow = {
  key: string;
  cells: string[];
  requests: number | null;
  errorRate: number | null;
  p95: number | null;
};

function TrafficTable({
  head,
  rows,
  label,
}: {
  head: string[];
  rows: TrafficRow[];
  label: string;
}) {
  return (
    <div className="overflow-x-auto">
      {/* The number columns take 228 px; each name column keeps about 150 px, scrolling when narrower. */}
      <table
        aria-label={label}
        className={cn(
          'w-full table-fixed border-collapse',
          head.length > 1 ? 'min-w-[520px]' : 'min-w-[400px]'
        )}
      >
        <colgroup>
          {head.map((name) => (
            <col key={name} />
          ))}
          <col className="w-[84px]" />
          <col className="w-[72px]" />
          <col className="w-[72px]" />
        </colgroup>
        <thead>
          <tr>
            {head.map((name) => (
              <th key={name} className={headCell}>
                {name}
              </th>
            ))}
            <th className={cn(headCell, 'text-right')}>
              {label === 'Routes' ? 'Requests' : 'Calls'}
            </th>
            <th className={cn(headCell, 'text-right')}>Errors</th>
            <th className={cn(headCell, 'text-right')}>p95</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => (
            <tr key={row.key}>
              {head.map((name, index) => (
                <td key={name} className={cn(bodyCell, 'truncate')} title={row.cells[index]}>
                  {row.cells[index]}
                </td>
              ))}
              <td className={cn(bodyCell, numberCell)}>
                {withUnit(formatRate(row.requests), ' /s')}
              </td>
              <td className={cn(bodyCell, numberCell)}>
                {withUnit(formatPercent(row.errorRate), '%')}
              </td>
              <td className={cn(bodyCell, numberCell)}>{formatMs(row.p95)}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function trafficRows(result: unknown, fields: string[]): TrafficRow[] {
  return readTable(result)
    .map((row) => ({
      key: fields.map((field) => row.group[field] ?? '').join('\u0000'),
      cells: fields.map((field) => row.group[field] ?? ''),
      requests: row.values.requests ?? null,
      errorRate: row.values.error_rate ?? null,
      p95: row.values.p95 ?? null,
    }))
    .sort((a, b) => (b.requests ?? -1) - (a.requests ?? -1) || a.key.localeCompare(b.key));
}

/** Routes: the service's server spans by `http.route`. */
export function RoutesSection({ service, window }: { service: string; window: TimeWindow }) {
  const document = useMemo(() => routesDocument(service, window), [service, window]);
  // A service that never sent `http.route` has no routes to show, not a failed read.
  const { useRead } = useServices();
  const read = useRead(document, true, ['http.route']);
  const rows = useMemo(() => trafficRows(read.data?.result, ['http.route']), [read.data]);
  return (
    <Section title="Routes" id="service-routes">
      <Loaded read={read} title="Could not load routes">
        {rows.length ? (
          <TrafficTable head={['http.route']} rows={rows} label="Routes" />
        ) : (
          <Quiet>No routes in this range</Quiet>
        )}
        <Cut result={read.data?.result} what="routes" />
      </Loaded>
    </Section>
  );
}

/** What it calls: its client and producer spans by the address they call and their name. */
export function CallsSection({ service, window }: { service: string; window: TimeWindow }) {
  const document = useMemo(() => callsDocument(service, window), [service, window]);
  const { useRead } = useServices();
  const read = useRead(document, true, ['server.address', 'span.name']);
  const rows = useMemo(
    () =>
      trafficRows(read.data?.result, ['server.address', 'span.name']).map((row) => ({
        ...row,
        requests: row.requests,
      })),
    [read.data]
  );
  return (
    <Section title="What it calls" id="service-calls">
      <Loaded read={read} title="Could not load calls">
        {rows.length ? (
          <TrafficTable head={['Calls out to', 'What']} rows={rows} label="What it calls" />
        ) : (
          <Quiet>No calls in this range</Quiet>
        )}
        <Cut result={read.data?.result} what="calls out" />
      </Loaded>
    </Section>
  );
}

function BeforeAfter({
  before,
  after,
  format,
}: {
  before: number | null;
  after: number | null;
  format: (value: number | null) => string;
}) {
  const worse = before !== null && after !== null && after > before * WORSE && after > 0;
  return (
    <span className="whitespace-nowrap tabular-nums">
      <span className="text-ink-mid">{format(before)}</span>
      <span aria-hidden="true" className="text-ink-mid px-1">
        →
      </span>
      <span className="sr-only"> to </span>
      <span className={worse ? 'text-status font-semibold' : 'text-ink'}>{format(after)}</span>
    </span>
  );
}

const percent = (value: number | null) => (value === null ? '–' : `${formatPercent(value)}%`);

/** Deploys: the version starts inside the range, with errors and p95 either side. */
export function DeploysSection({
  service,
  deploys,
  lastBefore,
  rangeWords,
  versions,
  now,
}: {
  service: string;
  /** The deploys inside the range, newest first. */
  deploys: Deploy[];
  /** The newest deploy before the range, if any in the last 7 days. */
  lastBefore: Deploy | null;
  rangeWords: string;
  /** The version starts read: deploys are unknown while it loads or after it failed. */
  versions: {
    data?: { evalTime: number };
    isPending: boolean;
    error: unknown;
    refetch: () => unknown;
  };
  now: number;
}) {
  const asOf = versions.data?.evalTime ?? null;
  const document = useMemo(
    () => (asOf === null ? null : deployWindowsDocument(service, deploys, asOf)),
    [service, deploys, asOf]
  );
  const { useRead } = useServices();
  const read = useRead(document);
  const compared = useMemo(
    () => (read.data && !read.error ? readDeployWindows(read.data.result, deploys) : []),
    [read.data, read.error, deploys]
  );
  // The newest deploy is under a minute old: there is no side to compare yet, and the comparison
  // is not read. Refresh reads the versions again, which moves `asOf` on.
  const tooRecent = deploys.length > 0 && asOf !== null && document === null;
  const side = asOf !== null && deploys.length ? deploySide(deploys[0].at, asOf) : DEPLOY_SIDE_MS;
  const sideMinutes = Math.max(1, Math.floor(side / MINUTE));
  let body;
  if (versions.error || versions.isPending) {
    body = <SectionState read={versions} title="Could not load deploys" />;
  } else if (!deploys.length) {
    body = (
      <Quiet>
        {`No deploy ${rangeWords}.${lastBefore ? ` The last was ${formatDeployTime(lastBefore.at, now)}, ${lastBefore.version}.` : ''}`}
      </Quiet>
    );
  } else {
    body = (
      <>
        <div className="overflow-x-auto">
          <table aria-label="Deploys" className="w-full min-w-[560px] table-fixed border-collapse">
            <colgroup>
              <col />
              <col className="w-[110px]" />
              <col className="w-[190px]" />
              <col className="w-[190px]" />
            </colgroup>
            <thead>
              <tr>
                <th className={headCell}>Deploy</th>
                <th className={headCell}>At</th>
                <th className={headCell}>{`Errors, ${sideMinutes} min before and after`}</th>
                <th className={headCell}>{`p95, ${sideMinutes} min before and after`}</th>
              </tr>
            </thead>
            <tbody>
              {deploys.map((deploy, index) => {
                const row = compared[index];
                return (
                  <tr key={`${deploy.version}-${deploy.at}`}>
                    <td className={cn(bodyCell, 'truncate font-mono text-[11px]')}>
                      {deploy.version}
                    </td>
                    <td className={cn(bodyCell, 'tabular-nums')}>
                      {formatDeployTime(deploy.at, now)}
                    </td>
                    <td className={bodyCell}>
                      {row ? (
                        <BeforeAfter
                          before={row.errorsBefore}
                          after={row.errorsAfter}
                          format={percent}
                        />
                      ) : (
                        '–'
                      )}
                    </td>
                    <td className={bodyCell}>
                      {row ? (
                        <BeforeAfter
                          before={row.p95Before}
                          after={row.p95After}
                          format={formatMs}
                        />
                      ) : (
                        '–'
                      )}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
        {tooRecent ? (
          <p className="text-ink-mid m-0 flex flex-wrap items-baseline gap-x-3 pt-2 text-[12px]">
            <span>Too recent to compare.</span>
            <TextButton onClick={() => void versions.refetch()}>Refresh</TextButton>
          </p>
        ) : null}
        {document ? <SectionState read={read} title="Could not compare deploys" /> : null}
      </>
    );
  }
  return (
    <Section title="Deploys" id="service-deploys">
      {body}
    </Section>
  );
}

type SaturationRow = {
  key: string;
  label: string;
  value: string;
  limit: string;
  hot: boolean;
  points: RangePoint[];
};

function saturationRows(series: Map<string, RangePoint[]>): SaturationRow[] {
  const rows: SaturationRow[] = [];
  const get = (key: SaturationKey) => series.get(key) ?? [];
  const cpu = lastValue(get('cpu'));
  if (cpu !== null) {
    rows.push({
      key: 'cpu',
      label: 'CPU',
      value: `${formatPercent(cpu * 100)}%`,
      limit: '',
      hot: cpu >= HOT_SHARE,
      points: get('cpu'),
    });
  }
  // Memory as a share only where each series is one pod's use of its own limit; otherwise the
  // most any one process uses, in bytes, with no share and never red.
  const memory = lastValue(get('memory'));
  const memoryBytes = lastValue(get('memoryBytes'));
  if (memory !== null) {
    rows.push({
      key: 'memory',
      label: 'Memory',
      value: `${formatPercent(memory * 100)}%`,
      limit: '',
      hot: memory >= HOT_SHARE,
      points: get('memory'),
    });
  } else if (memoryBytes !== null) {
    rows.push({
      key: 'memory',
      label: 'Memory',
      value: formatBytes(memoryBytes),
      limit: '',
      hot: false,
      points: get('memoryBytes'),
    });
  }
  const used = lastValue(get('poolUsed'));
  if (used !== null) {
    const max = lastValue(get('poolMax'));
    rows.push({
      key: 'pool',
      label: 'Connection pool',
      value: max ? `${formatPercent((used / max) * 100)}%` : String(Math.round(used)),
      limit: max ? `${Math.round(used)} of ${Math.round(max)} in use` : 'in use',
      hot: !!max && used / max >= HOT_SHARE,
      points: get('poolUsed'),
    });
  }
  const inFlight = lastValue(get('inFlight'));
  if (inFlight !== null) {
    const peak = peakValue(get('inFlight'));
    rows.push({
      key: 'in-flight',
      label: 'Requests in flight',
      value: String(Math.round(inFlight)),
      limit: peak === null ? '' : `peak ${Math.round(peak)}`,
      hot: false,
      points: get('inFlight'),
    });
  }
  return rows;
}

/** Saturation: CPU, memory, the connection pool and requests in flight, where the service sends them. */
export function SaturationSection({
  service,
  window,
  catalog,
}: {
  service: string;
  window: TimeWindow;
  /** The catalog of metrics the service sends: which saturation metrics exist, and their labels. */
  catalog: {
    data?: { metrics: SentMetric[]; partial?: string[] };
    isPending: boolean;
    error: unknown;
    refetch: () => unknown;
  };
}) {
  const sent = catalog.data?.metrics;
  const partial = catalog.data?.partial ?? [];
  const document = useMemo(
    () => (sent ? saturationDocument(service, window, saturationMetrics(sent)) : null),
    [service, window, sent]
  );
  const { useRead } = useServices();
  const read = useRead(document);
  const rows = useMemo(
    () => saturationRows(readSeries(read.data?.result).get('') ?? new Map()),
    [read.data]
  );
  // A failure comes first, the catalog's included, even over rows an earlier read kept. Until the
  // catalog and the read answer, their loading is the section's: never "no saturation".
  let failed: { isPending: boolean; error: unknown; refetch: () => unknown } | null = null;
  if (catalog.error) {
    failed = catalog;
  } else if (read.error) {
    failed = read;
  }
  const settled = !failed && sent !== undefined && (!document || read.data !== undefined);
  if (settled && !rows.length && !partial.length) {
    return null;
  }
  return (
    <Section title="Saturation" id="service-saturation">
      {failed || !settled ? (
        <SectionState
          read={failed ?? (sent === undefined ? catalog : read)}
          title="Could not load saturation"
        />
      ) : (
        <>
          {rows.length ? (
            <ul className="m-0 grid list-none grid-cols-1 gap-x-8 gap-y-3 p-0 sm:grid-cols-2">
              {rows.map((row) => (
                <li key={row.key} className="border-hair flex min-w-0 flex-col gap-1 border-t pt-2">
                  <span className="text-ink-mid text-[11px]">{row.label}</span>
                  <span className="flex items-baseline justify-between gap-3">
                    <span
                      className={cn(
                        'text-[16px] tabular-nums',
                        row.hot ? 'text-status font-semibold' : 'text-ink'
                      )}
                    >
                      {row.value}
                    </span>
                    <span className="text-ink-mid text-[11px] tabular-nums">{row.limit}</span>
                  </span>
                  <Sparkline
                    points={row.points}
                    from={window.from}
                    to={window.to}
                    status={row.hot}
                    label={`${row.label} over the range`}
                  />
                </li>
              ))}
            </ul>
          ) : null}
          <PartialNotice parts={partial} onRetry={() => void catalog.refetch()} />
        </>
      )}
    </Section>
  );
}

/** Metrics it sends: the catalog's metrics for the service over the last 24 hours. */
export function MetricsSection({ service }: { service: string }) {
  const { useSentMetrics } = useServices();
  const read = useSentMetrics(service);
  const metrics = read.data?.metrics ?? [];
  const partial = read.data?.partial ?? [];
  return (
    <Section title="Metrics it sends" id="service-metrics">
      <Loaded read={read} title="Could not load metrics">
        {metrics.length ? (
          <div className="overflow-x-auto">
            <table
              aria-label="Metrics it sends"
              className="w-full min-w-[500px] table-fixed border-collapse"
            >
              <colgroup>
                <col />
                <col className="w-[130px]" />
                <col className="w-[110px]" />
              </colgroup>
              <thead>
                <tr>
                  <th className={headCell}>Metric</th>
                  <th className={headCell}>Type</th>
                  <th className={headCell}>Unit</th>
                </tr>
              </thead>
              <tbody>
                {metrics.map((metric) => (
                  <tr key={metric.name}>
                    <td
                      className={cn(bodyCell, 'truncate font-mono text-[11px]')}
                      title={metric.name}
                    >
                      {metric.name}
                    </td>
                    <td className={bodyCell}>{metric.type.replace('_', ' ')}</td>
                    <td className={cn(bodyCell, 'truncate')}>{metric.unit || '–'}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : null}
        {!metrics.length && !partial.length ? <Quiet>No metrics in the last 24 hours</Quiet> : null}
        {read.data && !read.data.complete ? (
          <p className="text-ink-mid m-0 pt-2 text-[12px]">
            {`Showing the first ${(METRIC_PAGES * 100).toLocaleString('en-US')} metrics.`}
          </p>
        ) : null}
        <PartialNotice parts={partial} onRetry={() => void read.refetch()} />
      </Loaded>
    </Section>
  );
}
