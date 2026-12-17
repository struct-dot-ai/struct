import { monitorHref } from '../shared/monitor-facts';

/** The link parameter that opens the firing panel on a monitor's page: `?firing=<id>`. */
export const FIRING_PARAM = 'firing';

/** One firing's address: its monitor's page with the firing panel open. */
export function firingHref(monitorId: string, firingId: string): string {
  const params = new URLSearchParams({ [FIRING_PARAM]: firingId });
  return `${monitorHref(monitorId)}?${params.toString()}`;
}

/** A firing's group in words: its values, `eu-west-1, checkout` (keys are the table's heading). */
export function groupWords(groupDimensions: Record<string, unknown> | undefined | null): string {
  const values = Object.values(groupDimensions ?? {});
  return values.map((value) => String(value)).join(', ');
}
