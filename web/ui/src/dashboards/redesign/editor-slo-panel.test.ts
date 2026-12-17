import { describe, expect, it } from 'vitest';
import type { DashboardV1 } from '../dashboard-v1';
import { addPanelOnly } from './editor-layout';
import { sloPanelChoices } from './editor-slo-panel';

describe('sloPanelChoices', () => {
  it('offers every SLO of each service, then each SLO with its service', () => {
    const choices = sloPanelChoices([
      { id: 's2', name: 'Search availability', service: 'search-api' },
      { id: 's1', name: 'Ledger availability', service: 'ledger-api' },
      { id: 's3', name: 'Ledger under 500 ms', service: 'ledger-api' },
    ]);
    expect(choices.map((choice) => [choice.label, choice.sub])).toEqual([
      ['Every SLO of ledger-api', ''],
      ['Every SLO of search-api', ''],
      ['Ledger availability', 'ledger-api'],
      ['Ledger under 500 ms', 'ledger-api'],
      ['Search availability', 'search-api'],
    ]);
    expect(choices[0].panel).toEqual({ type: 'slo', service: 'ledger-api' });
    expect(choices[2].panel).toEqual({ type: 'slo', slo: 's1' });
  });

  it('cuts a long service name in the title only, to the 160 characters a title can have', () => {
    const service = 's'.repeat(255);
    const [choice] = sloPanelChoices([{ id: 's1', name: 'Long', service }]);
    expect(choice.title).toBe(`${'s'.repeat(155)} SLOs`);
    expect(choice.title).toHaveLength(160);
    expect(choice.panel).toEqual({ type: 'slo', service });
  });
});

describe('addPanelOnly', () => {
  it('adds a panel with no query as a new row at the end of the section, under a free id', () => {
    const document = {
      format: 'struct.dashboard/v1',
      id: 'ledger',
      title: 'Ledger',
      queries: {
        q: { kind: 'query', result: 'time_series', queries: [{ name: 'q', signal: 'traces' }] },
      },
      panels: { 'ledger-slos': { type: 'narrative', markdown: 'x' } },
      layout: [['ledger-slos']],
    } as unknown as DashboardV1;
    const next = addPanelOnly(
      document,
      { type: 'slo', service: 'ledger-api', title: 'Ledger SLOs' },
      { tab: 0, section: 0 }
    );
    expect(next.panels['ledger-slos-2']).toEqual({
      type: 'slo',
      service: 'ledger-api',
      title: 'Ledger SLOs',
    });
    expect(next.queries).toEqual(document.queries);
    expect(JSON.stringify(next.layout)).toContain('ledger-slos-2');
  });
});
