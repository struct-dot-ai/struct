import { writeTimeRange, type TimeRangeControl } from '../redesign/useTimeRange';
/** The Services pages open on the last hour, as Explore does. */
export const SERVICES_DEFAULT_RANGE = '1h';

function timeQuery(time: TimeRangeControl): string {
  const params = writeTimeRange(
    new URLSearchParams(),
    time.state,
    SERVICES_DEFAULT_RANGE
  ).toString();
  return params ? `?${params}` : '';
}

/** A link to one service that keeps the page's time range. */
export function serviceLink(name: string, time: TimeRangeControl): string {
  return `/services/${encodeURIComponent(name)}${timeQuery(time)}`;
}

/** The Services list, keeping the page's time range. */
export function servicesLink(time: TimeRangeControl): string {
  return `/services${timeQuery(time)}`;
}
