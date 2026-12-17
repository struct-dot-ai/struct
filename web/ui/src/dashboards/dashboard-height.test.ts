import { describe, expect, it } from 'vitest';
import { heightPreset } from './dashboard-height';

// Moved from `pages/dashboards/dashboard-legacy-layout.test.ts` when the viewer's fallback for the
// layout forms went away: charts still size by the nearest height name.
describe('heightPreset', () => {
  it('keeps a name, reads unset as m, and takes the nearest name for units, the taller on a tie', () => {
    expect(heightPreset(undefined)).toBe('m');
    expect(['s', 'm', 'l'].map((name) => heightPreset(name as 's' | 'm' | 'l'))).toEqual([
      's',
      'm',
      'l',
    ]);
    const units = [4, 8, 9, 10, 12, 14, 15, 18, 30];
    expect(units.map(heightPreset)).toEqual(['s', 's', 's', 'm', 'm', 'm', 'l', 'l', 'l']);
  });
});
