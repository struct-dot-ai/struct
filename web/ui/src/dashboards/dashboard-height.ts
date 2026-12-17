import { DASHBOARD_V1_LAYOUT, type PanelHeight, type PanelHeightPreset } from './dashboard-v1';

const presets = Object.entries(DASHBOARD_V1_LAYOUT.height_presets) as Array<
  [PanelHeightPreset, number]
>;

/**
 * The named height nearest a panel's height: a name as written, `m` when unset, and a number of
 * units as the closest of `s`, `m` and `l` (a tie takes the taller, since a height is a minimum).
 */
export function heightPreset(height: PanelHeight | undefined): PanelHeightPreset {
  if (height === undefined) {
    return 'm';
  }
  if (typeof height === 'string') {
    return height;
  }
  let nearest = presets[0];
  for (const candidate of presets) {
    if (Math.abs(candidate[1] - height) <= Math.abs(nearest[1] - height)) {
      nearest = candidate;
    }
  }
  return nearest[0];
}
