/** How the Services pages print numbers. */

/** Requests or calls per second: "1.2k", "412", "3.8", "0.036". */
export function formatRate(value: number | null | undefined): string {
  if (value === null || value === undefined) {
    return '–';
  }
  if (value >= 1000) {
    return `${(value / 1000).toFixed(1)}k`;
  }
  if (value >= 10) {
    return String(Math.round(value));
  }
  if (value >= 1) {
    return value.toFixed(1);
  }
  return value > 0 ? String(Number(value.toPrecision(2))) : '0';
}

/** A percentage: "0", "0.42", "2.7". */
export function formatPercent(value: number | null | undefined): string {
  if (value === null || value === undefined) {
    return '–';
  }
  if (value === 0) {
    return '0';
  }
  return value < 1 ? value.toFixed(2) : value.toFixed(1);
}

/** A duration in milliseconds: "84 ms", "1.2 s". */
export function formatMs(value: number | null | undefined): string {
  if (value === null || value === undefined) {
    return '–';
  }
  return value >= 1000 ? `${(value / 1000).toFixed(1)} s` : `${Math.round(value)} ms`;
}

const compactCount = new Intl.NumberFormat('en-US', {
  notation: 'compact',
  maximumFractionDigits: 1,
});

/** A record count: "0", "42", "1.2K", "4.8K", "1.5M". */
export function formatCount(value: number | null | undefined): string {
  if (value === null || value === undefined || !Number.isFinite(value)) {
    return '–';
  }
  return compactCount.format(value);
}

/** Bytes in binary units: "512 MiB", "2 GiB". */
export function formatBytes(value: number | null | undefined): string {
  if (value === null || value === undefined) {
    return '–';
  }
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let amount = value;
  let unit = 0;
  while (amount >= 1024 && unit < units.length - 1) {
    amount /= 1024;
    unit++;
  }
  return `${amount >= 10 || unit === 0 ? Math.round(amount) : Number(amount.toFixed(1))} ${units[unit]}`;
}

const clock = new Intl.DateTimeFormat('en-US', {
  timeZone: 'UTC',
  hour: '2-digit',
  minute: '2-digit',
  hourCycle: 'h23',
});
const day = new Intl.DateTimeFormat('en-US', { timeZone: 'UTC', month: 'short', day: 'numeric' });

/** "09:14" on the same UTC day as `now`, else "Dec 6 09:14". */
export function formatDeployTime(at: number, now: number): string {
  const sameDay =
    new Date(at).toISOString().slice(0, 10) === new Date(now).toISOString().slice(0, 10);
  return sameDay ? clock.format(at) : `${day.format(at)} ${clock.format(at)}`;
}
