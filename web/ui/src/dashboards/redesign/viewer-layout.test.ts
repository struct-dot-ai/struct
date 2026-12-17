import { describe, expect, it } from 'vitest';
import {
  copyChoices,
  copyTitle,
  expandRepeat,
  layoutTabs,
  NAMED_HEIGHT_PX,
  panelMinHeight,
  readTab,
  REPEAT_CEILING,
  repeatValues,
  writeTab,
} from './viewer-layout';
import type { ViewerDocument } from './viewer-format';

const stat = { type: 'stat', query: 'q' } as const;
const base = {
  format: 'struct.dashboard/v1',
  title: 'Checkout',
  time: { range: '3h' },
  queries: { q: { kind: 'query', result: 'scalar', queries: [{ name: 'q', signal: 'logs' }] } },
} as const;

function doc(more: Partial<ViewerDocument>): ViewerDocument {
  return { ...base, panels: {}, ...more } as ViewerDocument;
}

describe('layoutTabs', () => {
  it('reads a plain layout as one untitled tab with one untitled, open section', () => {
    const [tab, ...rest] = layoutTabs(
      doc({ panels: { a: stat, b: stat }, layout: [['a:2', 'b']] })
    );
    expect(rest).toEqual([]);
    expect(tab.title).toBe('');
    expect(tab.sections).toHaveLength(1);
    const [section] = tab.sections;
    expect(section).toMatchObject({ key: 't0/s0', title: null, collapsed: false });
    const [row] = section.rows;
    expect(row.cells.map(({ weight, stacked }) => ({ weight, stacked }))).toEqual([
      { weight: 2, stacked: false },
      { weight: 1, stacked: false },
    ]);
    expect(row.cells.map(({ panels }) => panels.map(({ key }) => key))).toEqual([['a'], ['b']]);
  });

  it('keeps sections, their titles and their collapsed defaults', () => {
    const [tab] = layoutTabs(
      doc({
        panels: { a: stat, b: stat },
        sections: [
          { title: 'Overview', layout: [['a']] },
          { title: 'More', collapsed: true, layout: [['b']] },
        ],
      })
    );
    expect(tab.sections.map(({ key, title, collapsed }) => ({ key, title, collapsed }))).toEqual([
      { key: 't0/s0', title: 'Overview', collapsed: false },
      { key: 't0/s1', title: 'More', collapsed: true },
    ]);
  });

  it('reads tabs, each with a layout or sections, with keys stable by position', () => {
    const tabs = layoutTabs(
      doc({
        panels: { a: stat, b: stat, c: stat },
        tabs: [
          { title: 'Overview', layout: [['a']] },
          { title: 'Latency', sections: [{ title: 'p95', layout: [['b', 'c']] }] },
        ],
      })
    );
    expect(tabs.map(({ key, title }) => ({ key, title }))).toEqual([
      { key: 't0', title: 'Overview' },
      { key: 't1', title: 'Latency' },
    ]);
    expect(tabs[1].sections[0].rows[0].cells.map(({ key }) => key)).toEqual([
      't1/s0/r0/c0',
      't1/s0/r0/c1',
    ]);
  });

  it('reads a stack as one cell of its panels in order, with its share', () => {
    const [tab] = layoutTabs(
      doc({
        panels: { trace: stat, p95: stat, errors: stat },
        layout: [['trace:2', { stack: ['p95', 'errors'], share: 1 }]],
      })
    );
    const [single, stack] = tab.sections[0].rows[0].cells;
    expect(single).toMatchObject({ weight: 2, stacked: false });
    expect(stack).toMatchObject({ weight: 1, stacked: true });
    expect(stack.panels.map(({ id }) => id)).toEqual(['p95', 'errors']);
  });

  it('gives each panel its minimum height: s, m, l as on main, units of 16 px clamped to 4..30', () => {
    expect(NAMED_HEIGHT_PX).toEqual({ s: 128, m: 192, l: 288 });
    expect(panelMinHeight(undefined)).toBe(192);
    expect(panelMinHeight('s')).toBe(128);
    expect(panelMinHeight('l')).toBe(288);
    expect(panelMinHeight(11)).toBe(176);
    expect(panelMinHeight(2)).toBe(64);
    expect(panelMinHeight(99)).toBe(480);
    const [tab] = layoutTabs(
      doc({
        panels: { a: { ...stat, height: 'l' }, b: { ...stat, height: 's' } },
        layout: [['a', 'b']],
      })
    );
    expect(tab.sections[0].rows[0].cells.map(({ panels }) => panels[0].minHeight)).toEqual([
      288, 128,
    ]);
  });
});

describe('the open tab in the link', () => {
  const tabs = [{ title: 'Overview' }, { title: 'Latency' }, { title: 'Errors' }];

  it('opens the tab the link names by title, else the first', () => {
    expect(readTab(new URLSearchParams('tab=Latency'), tabs)).toBe(1);
    expect(readTab(new URLSearchParams('tab=%20latency%20'), tabs)).toBe(1);
    expect(readTab(new URLSearchParams('tab=Nope'), tabs)).toBe(0);
    expect(readTab(new URLSearchParams(''), tabs)).toBe(0);
  });

  it('writes a tab by title, and leaves the first tab out of the link', () => {
    const start = new URLSearchParams('range=6h&tab=Errors');
    expect(writeTab(start, tabs, 1).toString()).toBe('range=6h&tab=Latency');
    expect(writeTab(start, tabs, 0).toString()).toBe('range=6h');
  });
});

describe('repeat', () => {
  it('repeats over the selected values, a single value, or the top values when All, cut at max', () => {
    expect(repeatValues(['eu', 'us', 'eu'], undefined, 6)).toEqual(['eu', 'us']);
    expect(repeatValues('eu', undefined, 6)).toEqual(['eu']);
    expect(repeatValues('all', undefined, 6)).toBeUndefined();
    expect(repeatValues('all', ['a', 'b', 'c', 'd'], 2)).toEqual(['a', 'b']);
    expect(repeatValues([], undefined, 6)).toEqual([]);
  });

  it('never draws more than the ceiling, whatever max says', () => {
    const many = Array.from({ length: 30 }, (_, index) => `v${index}`);
    expect(repeatValues(many, undefined, 50)).toHaveLength(REPEAT_CEILING);
    expect(repeatValues(many, undefined, 0)).toHaveLength(1);
  });

  it('puts the value in the title placeholder, or after the title', () => {
    expect(copyTitle('Region $region', 'region', 'eu')).toBe('Region eu');
    expect(copyTitle('$region, $region', 'region', 'eu')).toBe('eu, eu');
    expect(copyTitle('$regional', 'region', 'eu')).toBe('$regional · eu');
    expect(copyTitle('Per region', 'region', 'eu')).toBe('Per region · eu');
    expect(copyTitle('', 'region', 7)).toBe('7');
  });

  it('expands a section into copies with unique keys, each meaning its one value', () => {
    const [tab] = layoutTabs(
      doc({
        variables: [{ name: 'region', field: 'cloud.region', multi: true }],
        panels: { req: stat, err: stat },
        sections: [
          {
            title: 'Region $region',
            collapsed: true,
            repeat: { variable: 'region', max: 6 },
            layout: [['req', 'err']],
          },
        ],
      })
    );
    const copies = expandRepeat(tab.sections[0], ['eu', 'us']);
    expect(copies.map(({ title, collapsed, copy }) => ({ title, collapsed, copy }))).toEqual([
      { title: 'Region eu', collapsed: true, copy: { variable: 'region', value: 'eu' } },
      { title: 'Region us', collapsed: true, copy: { variable: 'region', value: 'us' } },
    ]);
    const keys = copies.flatMap(({ rows }) =>
      rows.flatMap(({ cells }) => cells.flatMap(({ panels }) => panels.map(({ key }) => key)))
    );
    expect(new Set(keys).size).toBe(4);
    expect(copies.flatMap(({ rows }) => rows[0].cells[0].panels.map(({ id }) => id))).toEqual([
      'req',
      'req',
    ]);
    const choices = [
      { name: 'region', field: 'cloud.region', multi: true, value: 'all' as const },
      { name: 'env', field: 'deployment.environment', multi: false, value: 'prod' },
    ];
    expect(copyChoices(choices, copies[1].copy)).toEqual([
      { ...choices[0], value: ['us'] },
      choices[1],
    ]);
    expect(copyChoices(choices, undefined)).toBe(choices);
  });
});
