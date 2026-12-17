import { formatMs, formatPercent, formatRate } from './format';
import { serviceState, STATE_ORDER, type ServiceMonitor, type ServiceState } from './health';
import type { TableRow } from './documents';

/** A service's requests per second, share in error and p95 over the page's range. */
export type Traffic = { requests: number | null; errorRate: number | null; p95: number | null };

export type ServiceRow = {
  name: string;
  state: ServiceState;
  monitors: ServiceMonitor[];
  traffic: Traffic | undefined;
};

/**
 * Every service the list shows: those that sent spans in the last 7 days (`inventory`), those
 * with traffic in the range (`table`, rows of the services table read) and those a monitor
 * targets, each with its state and traffic.
 */
export function serviceRows(
  inventory: readonly string[],
  table: readonly TableRow[],
  monitors: ReadonlyMap<string, ServiceMonitor[]>
): ServiceRow[] {
  const traffic = new Map<string, Traffic>(
    table.map((row) => [
      row.group['service.name'] ?? '',
      {
        requests: row.values.requests ?? null,
        errorRate: row.values.error_rate ?? null,
        p95: row.values.p95 ?? null,
      },
    ])
  );
  const names = new Set([...inventory, ...traffic.keys(), ...monitors.keys()]);
  names.delete('');
  return [...names].map((name): ServiceRow => {
    const serviceMonitors = monitors.get(name) ?? [];
    return {
      name,
      state: serviceState(serviceMonitors),
      monitors: serviceMonitors,
      traffic: traffic.get(name),
    };
  });
}

/** The services whose monitors are not all OK, by name: the ones the small charts read. */
export function attentionNames(rows: readonly ServiceRow[]): string[] {
  return rows
    .filter((row) => row.state !== 'ok')
    .map((row) => row.name)
    .sort();
}

/**
 * The rows a search keeps, split as the list shows them: those that need attention, worst first,
 * and the healthy ones, busiest first.
 */
export function arrangeRows(rows: readonly ServiceRow[], search: string) {
  const needle = search.trim().toLowerCase();
  const shown = rows.filter((row) => row.name.toLowerCase().includes(needle));
  const attention = shown
    .filter((row) => row.state !== 'ok')
    .sort(
      (a, b) =>
        STATE_ORDER.indexOf(a.state) - STATE_ORDER.indexOf(b.state) || a.name.localeCompare(b.name)
    );
  const healthy = shown
    .filter((row) => row.state === 'ok')
    .sort(
      (a, b) =>
        (b.traffic?.requests ?? -1) - (a.traffic?.requests ?? -1) || a.name.localeCompare(b.name)
    );
  return { shown, attention, healthy };
}

/** A number and its unit as text; a dash stands alone. */
function withUnit(text: string, unit: string) {
  return text === '–' ? text : `${text}${unit}`;
}

/** "412 /s · 0.42% · 84 ms": a tile's traffic on one line. */
export function trafficLine(traffic: Traffic | undefined) {
  return [
    withUnit(formatRate(traffic?.requests), ' /s'),
    withUnit(formatPercent(traffic?.errorRate), '%'),
    formatMs(traffic?.p95),
  ].join(' · ');
}
