import { describe, expect, it } from 'vitest';
import type { DashboardV1 } from './dashboard-v1';
import { heightPreset } from './dashboard-height';
import { legacyLayout } from './dashboard-legacy-layout';

const base = {
  format: 'struct.dashboard/v1',
  title: 'Checkout',
  time: { range: '3h' },
  variables: [{ name: 'service', field: 'service.name', multi: true, default: 'all' }],
  panels: {
    trace: { type: 'narrative', markdown: 'Trace', height: 20 },
    p95: { type: 'narrative', markdown: 'p95', height: 'l' },
    errors: { type: 'narrative', markdown: 'Errors', height: 9 },
    rate: { type: 'narrative', markdown: 'Rate' },
  },
} satisfies Omit<DashboardV1, 'layout' | 'sections' | 'tabs'>;

describe('legacyLayout', () => {
  it('returns a document without the new forms unchanged, as the same object', () => {
    const plain = {
      ...base,
      panels: { p95: base.panels.p95, rate: base.panels.rate },
      layout: [['p95', 'rate']],
    } satisfies DashboardV1;
    expect(legacyLayout(plain)).toBe(plain);
    const sections = {
      ...base,
      panels: { p95: base.panels.p95, rate: base.panels.rate },
      sections: [{ title: 'Latency', collapsed: true, layout: [['p95:2', 'rate']] }],
    } satisfies DashboardV1;
    expect(legacyLayout(sections)).toBe(sections);
  });

  it('turns tabs into sections, stacks into cells and unit heights into the nearest name', () => {
    const dashboard = {
      ...base,
      tabs: [
        { title: 'Overview', layout: [['trace:2', { stack: ['p95', 'errors'] }]] },
        {
          title: 'By service',
          sections: [
            {
              title: 'Rate for $service',
              collapsed: true,
              repeat: { variable: 'service', max: 6 },
              layout: [[{ stack: ['rate', 'p95'], share: 3 }]],
            },
          ],
        },
      ],
    } satisfies DashboardV1;

    expect(legacyLayout(dashboard)).toEqual({
      format: 'struct.dashboard/v1',
      title: 'Checkout',
      time: { range: '3h' },
      variables: base.variables,
      panels: {
        trace: { type: 'narrative', markdown: 'Trace', height: 'l' },
        p95: { type: 'narrative', markdown: 'p95', height: 'l' },
        errors: { type: 'narrative', markdown: 'Errors', height: 's' },
        rate: { type: 'narrative', markdown: 'Rate' },
      },
      sections: [
        { title: 'Overview', layout: [['trace:2', 'p95', 'errors']] },
        { title: 'Rate for $service', collapsed: true, layout: [['rate:3', 'p95:3']] },
      ],
    });
  });

  it('keeps a plain layout or sections as such while it flattens their stacks', () => {
    expect(
      legacyLayout({ ...base, layout: [[{ stack: ['trace', 'p95'], share: 1 }, 'errors', 'rate']] })
    ).toMatchObject({ layout: [['trace', 'p95', 'errors', 'rate']] });
    const repeated = legacyLayout({
      ...base,
      sections: [
        { title: 'Per service', repeat: { variable: 'service', max: 2 }, layout: [['trace']] },
        { title: 'Rest', layout: [['p95', 'errors', 'rate']] },
      ],
    });
    expect(repeated.sections).toEqual([
      { title: 'Per service', layout: [['trace']] },
      { title: 'Rest', layout: [['p95', 'errors', 'rate']] },
    ]);
  });

  it('draws a stack share past 12, or one too large to be finite, as the whole row', () => {
    const shared = (share: number) =>
      legacyLayout({ ...base, layout: [[{ stack: ['trace', 'p95'], share }, 'errors:10']] }).layout;
    expect(shared(12)).toEqual([['trace:12', 'p95:12', 'errors:10']]);
    expect(shared(13)).toEqual([['trace:12', 'p95:12', 'errors:10']]);
    expect(shared(JSON.parse(`1${'0'.repeat(309)}`) as number)).toEqual([
      ['trace:12', 'p95:12', 'errors:10'],
    ]);
  });
});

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
