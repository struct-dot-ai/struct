import { describe, expect, it } from 'vitest';
import type { DashboardQueryDoc, DashboardV1, Panel } from '../dashboard-v1';
import {
  documentText,
  lostNumbers,
  numberSurvives,
  readEditable,
  REFUSED,
} from './editor-document';
import {
  addPanelHref,
  editInExploreHref,
  newPanel,
  readDashboardTarget,
  replacePanelQuery,
  TOP_LEFT_OUT,
  toDashboardQuery,
} from './editor-explore';
import {
  addPanel,
  addSection,
  addTab,
  arrangeProblems,
  dropPanel,
  freeId,
  heightUnits,
  moveSection,
  movePanel,
  movePanelTo,
  moveTab,
  namedHeight,
  placeOf,
  removeSection,
  removeTab,
  renameSection,
  renameTab,
  resizeBetween,
  resizePanel,
  rowTwelfths,
  sectionChoices,
  setPanelHeight,
  setSectionCollapsed,
  stackPanel,
  stackTarget,
  twelfths,
  unstackPanel,
} from './editor-layout';
import { withoutKey } from '../../telemetry/explore-metrics';

const chart = (query: string, extra: Record<string, unknown> = {}) => ({
  type: 'chart',
  title: query,
  layers: [{ query, mark: 'line' }],
  ...extra,
});

/** A document with every field the editor must leave alone, around the given layout. */
function doc(layout: Record<string, unknown>, ids = ['a', 'b', 'c', 'd', 'e']): DashboardV1 {
  return {
    format: 'struct.dashboard/v1',
    id: 'checkout',
    title: 'Checkout',
    folder: 'Payments',
    variables: [{ name: 'service', field: 'service.name', default: 'checkout-api' }],
    time: { range: '3h' },
    queries: Object.fromEntries(
      ids.map((id) => [
        id,
        { kind: 'query', result: 'time_series', queries: [{ name: 'q', signal: 'logs' }] },
      ])
    ),
    panels: Object.fromEntries(ids.map((id) => [id, chart(id, { unit: 'ms', max_series: 3 })])),
    ...layout,
  } as unknown as DashboardV1;
}

/** Every field but the layout, serialised: what an arrangement must leave byte-identical. */
function untouched(document: DashboardV1) {
  const rest: Partial<DashboardV1> = { ...document };
  delete rest.layout;
  delete rest.sections;
  delete rest.tabs;
  delete rest.panels;
  const heights = Object.fromEntries(
    Object.entries(document.panels).map(([id, panel]) => [id, withoutKey(panel, 'height')])
  );
  return JSON.stringify([rest, heights]);
}

const rows = (document: DashboardV1) => JSON.stringify(document.layout);

describe('reading a document to arrange', () => {
  it('keeps numbers JSON.parse keeps and refuses ones it would change', () => {
    expect(numberSurvives('1.0')).toBe(true);
    expect(numberSurvives('1e2')).toBe(true);
    expect(numberSurvives('-0.25')).toBe(true);
    expect(numberSurvives('9007199254740991')).toBe(true);
    expect(numberSurvives('9007199254740993')).toBe(false);
    expect(numberSurvives('1e400')).toBe(false);
    expect(numberSurvives('0.30000000000000000001')).toBe(false);
    expect(
      lostNumbers('{"a":"12345678901234567890","b":[1,2.5e3],"c":12345678901234567890}')
    ).toEqual(['12345678901234567890']);
    const text = JSON.stringify(
      doc({
        layout: [
          ['a', 'b'],
          ['c', 'd', 'e'],
        ],
      })
    ).replace('"max_series":3', '"max_series":90071992547409930');
    expect(readEditable(text)).toEqual({ ok: false, reason: REFUSED.numbers });
  });

  it('refuses a layout it cannot represent and reads every valid form', () => {
    const placedTwice = doc({
      layout: [
        ['a', 'b'],
        ['a', 'c', 'd', 'e'],
      ],
    });
    expect(readEditable(JSON.stringify(placedTwice))).toEqual({
      ok: false,
      reason: REFUSED.layout,
    });
    const stackOfFive = doc({ layout: [[{ stack: ['a', 'b', 'c', 'd', 'e'] }]] });
    expect(readEditable(JSON.stringify(stackOfFive))).toEqual({
      ok: false,
      reason: REFUSED.layout,
    });
    expect(readEditable('{')).toEqual({ ok: false, reason: REFUSED.unreadable });
    const tabs = doc({
      tabs: [
        { title: 'One', layout: [['a', { stack: ['b', 'c'], share: 2 }]] },
        {
          title: 'Two',
          sections: [{ title: 'S', repeat: { variable: 'service', max: 3 }, layout: [['d', 'e']] }],
        },
      ],
    });
    expect(readEditable(JSON.stringify(tabs)).ok).toBe(true);
  });
});

describe('round trips', () => {
  it('leaves every other field byte-identical, and cells nobody moved as written', () => {
    const before = doc({
      layout: [
        ['a:1', 'b:2'],
        ['c', { share: 3, stack: ['d', 'e'] }],
      ],
    });
    const moved = movePanel(before, 'a', 'right');
    expect(untouched(moved)).toBe(untouched(before));
    expect(moved.layout).toEqual([
      ['b:2', 'a:1'],
      ['c', { share: 3, stack: ['d', 'e'] }],
    ]);
    // Key order of the document is kept, with the layout where it was.
    expect(Object.keys(moved)).toEqual(Object.keys(before));
    const back = movePanel(moved, 'a', 'left');
    expect(documentText(back)).toBe(documentText(before));
  });

  it('returns the same document for a move that changes nothing', () => {
    const before = doc({
      layout: [
        ['a', 'b'],
        ['c', 'd', 'e'],
      ],
    });
    expect(movePanel(before, 'a', 'left')).toBe(before);
    expect(movePanel(before, 'e', 'right')).toBe(before);
    expect(movePanel(before, 'missing', 'up')).toBe(before);
    expect(resizeBetween(before, { tab: 0, section: 0, row: 0 }, 1, 0)).toBe(before);
  });
});

describe('moving panels', () => {
  const base = doc({
    layout: [
      ['a', 'b'],
      ['c', 'd', 'e'],
    ],
  });

  it('moves up and down into the next row, making a row when there is none', () => {
    expect(movePanel(base, 'c', 'up').layout).toEqual([
      ['a', 'b', 'c'],
      ['d', 'e'],
    ]);
    expect(movePanel(base, 'a', 'up').layout).toEqual([['a'], ['b'], ['c', 'd', 'e']]);
    expect(movePanel(base, 'a', 'down').layout).toEqual([['b'], ['c', 'd', 'e', 'a']]);
    expect(movePanel(base, 'e', 'down').layout).toEqual([['a', 'b'], ['c', 'd'], ['e']]);
    const alone = doc({ layout: [['a'], ['b', 'c', 'd', 'e']] });
    expect(movePanel(alone, 'a', 'up')).toBe(alone);
    expect(movePanel(alone, 'a', 'down').layout).toEqual([['b', 'c', 'd', 'e', 'a']]);
  });

  it('passes a full row instead of joining it', () => {
    const ids = Array.from({ length: 13 }, (_, i) => `p${i}`);
    const full = doc({ layout: [ids.slice(0, 12), [ids[12]]] }, ids);
    expect(movePanel(full, 'p12', 'up').layout).toEqual([['p12'], ids.slice(0, 12)]);
  });

  it('drops beside a panel, under it, or as a new row, and marks nothing for itself', () => {
    expect(dropPanel(base, 'e', { kind: 'beside', target: 'a', side: 'left' }).layout).toEqual([
      ['e', 'a', 'b'],
      ['c', 'd'],
    ]);
    expect(dropPanel(base, 'e', { kind: 'beside', target: 'b', side: 'right' }).layout).toEqual([
      ['a', 'b', 'e'],
      ['c', 'd'],
    ]);
    expect(dropPanel(base, 'e', { kind: 'below', target: 'a' }).layout).toEqual([
      [{ stack: ['a', 'e'] }, 'b'],
      ['c', 'd'],
    ]);
    expect(dropPanel(base, 'a', { kind: 'row', tab: 0, section: 0, row: 2 }).layout).toEqual([
      ['b'],
      ['c', 'd', 'e'],
      ['a'],
    ]);
    expect(dropPanel(base, 'a', { kind: 'beside', target: 'a', side: 'left' })).toBe(base);
    const lone = doc({ layout: [['a'], ['b', 'c', 'd', 'e']] });
    // Its own row's strips put it back where it was.
    expect(dropPanel(lone, 'a', { kind: 'row', tab: 0, section: 0, row: 1 })).toBe(lone);
    expect(dropPanel(lone, 'a', { kind: 'row', tab: 0, section: 0, row: 2 }).layout).toEqual([
      ['b', 'c', 'd', 'e'],
      ['a'],
    ]);
  });

  it('stacks up to four, and takes a panel out of a stack', () => {
    const stacked = stackPanel(stackPanel(stackPanel(base, 'b', 'a'), 'c', 'a'), 'd', 'a');
    expect(stacked.layout).toEqual([[{ stack: ['a', 'b', 'c', 'd'] }], ['e']]);
    expect(stackPanel(stacked, 'e', 'a')).toBe(stacked);
    expect(stackTarget(base, 'b')).toBe('a');
    expect(stackTarget(base, 'a')).toBeNull();
    const out = unstackPanel(stacked, 'c');
    expect(out.layout).toEqual([[{ stack: ['a', 'b', 'd'] }, 'c'], ['e']]);
    const two = doc({
      layout: [
        [{ stack: ['a', 'b'], share: 3 }, 'c'],
        ['d', 'e'],
      ],
    });
    expect(unstackPanel(two, 'b').layout).toEqual([
      ['a:3', 'b:2', 'c'],
      ['d', 'e'],
    ]);
    expect(movePanel(two, 'b', 'left').layout).toEqual([
      ['b:2', 'a:3', 'c'],
      ['d', 'e'],
    ]);
    expect(unstackPanel(two, 'c')).toBe(two);
    expect(placeOf(two, 'b')).toEqual({ tab: 0, section: 0, row: 0, cell: 0, index: 1 });
  });

  it('moves a panel to another section or tab', () => {
    const tabbed = doc({
      tabs: [
        { title: 'One', layout: [['a', 'b']] },
        {
          title: 'Two',
          sections: [
            { title: 'S', layout: [['c']] },
            { title: 'T', layout: [['d', 'e']] },
          ],
        },
      ],
    });
    const moved = movePanelTo(tabbed, 'a', { tab: 1, section: 0 });
    expect(moved.tabs).toEqual([
      { title: 'One', layout: [['b']] },
      {
        title: 'Two',
        sections: [
          { title: 'S', layout: [['c'], ['a']] },
          { title: 'T', layout: [['d', 'e']] },
        ],
      },
    ]);
    expect(untouched(moved)).toBe(untouched(tabbed));
  });
});

describe('widths in twelfths', () => {
  it('turns shares into twelfths that add up to twelve', () => {
    expect(twelfths([1, 1])).toEqual([6, 6]);
    expect(twelfths([2, 1])).toEqual([8, 4]);
    expect(twelfths([1, 1, 1, 1, 1])).toEqual([3, 3, 2, 2, 2]);
    expect(twelfths([4, 2, 3, 3])).toEqual([4, 2, 3, 3]);
    expect(twelfths([100, 1])).toEqual([11, 1]);
  });

  it('moves a twelfth between neighbours, never below one', () => {
    const base = doc({
      layout: [
        ['a', 'b'],
        ['c', 'd', 'e'],
      ],
    });
    expect(resizePanel(base, 'a', 1).layout).toEqual([
      ['a:7', 'b:5'],
      ['c', 'd', 'e'],
    ]);
    expect(resizePanel(base, 'b', -1).layout).toEqual([
      ['a:7', 'b:5'],
      ['c', 'd', 'e'],
    ]);
    expect(resizePanel(base, 'e', 1).layout).toEqual([
      ['a', 'b'],
      ['c:4', 'd:3', 'e:5'],
    ]);
    const thin = doc({
      layout: [
        ['a:11', 'b:1'],
        ['c', 'd', 'e'],
      ],
    });
    expect(resizePanel(thin, 'b', -1)).toBe(thin);
    expect(resizePanel(thin, 'a', 1)).toBe(thin);
    const single = doc({ layout: [['a'], ['b', 'c', 'd', 'e']] });
    expect(resizePanel(single, 'a', 1)).toBe(single);
    expect(resizeBetween(base, { tab: 0, section: 0, row: 0 }, 1, -9).layout?.[0]).toEqual([
      'a',
      'b:11',
    ]);
    expect(rowTwelfths(base, { tab: 0, section: 0 }, 1)).toEqual([4, 4, 4]);
  });
});

describe('heights', () => {
  const base = doc({
    layout: [
      ['a', 'b'],
      ['c', 'd', 'e'],
    ],
  });

  it('writes the name when a height lands on one, and units otherwise', () => {
    expect(namedHeight(8)).toBe('s');
    expect(namedHeight(12)).toBe('m');
    expect(namedHeight(18)).toBe('l');
    expect(namedHeight(11)).toBe(11);
    expect(namedHeight(2)).toBe(4);
    expect(namedHeight(40)).toBe(30);
    expect(heightUnits(undefined)).toBe(12);
    expect(setPanelHeight(base, 'a', 11).panels.a.height).toBe(11);
    expect(setPanelHeight(base, 'a', 18).panels.a.height).toBe('l');
    expect(setPanelHeight(setPanelHeight(base, 'a', 11), 'a', 8).panels.a.height).toBe('s');
  });

  it('changes nothing for the height a panel already has, and nothing else', () => {
    expect(setPanelHeight(base, 'a', 'm')).toBe(base);
    expect(setPanelHeight(base, 'a', 12)).toBe(base);
    const taller = setPanelHeight(base, 'b', 20);
    expect(untouched(taller)).toBe(untouched(base));
    expect(rows(taller)).toBe(rows(base));
    expect(Object.keys(taller.panels.b)).toEqual([...Object.keys(base.panels.b), 'height']);
  });
});

describe('sections and tabs', () => {
  it('turns a plain dashboard into sections when the first is added, and back to nothing on cancel', () => {
    const plain = doc({
      layout: [
        ['a', 'b'],
        ['c', 'd', 'e'],
      ],
    });
    const sectioned = addSection(plain, 0);
    expect(sectioned.sections).toEqual([
      {
        title: 'Overview',
        layout: [
          ['a', 'b'],
          ['c', 'd', 'e'],
        ],
      },
      { title: 'New section', layout: [] },
    ]);
    expect(sectioned.layout).toBeUndefined();
    expect(Object.keys(sectioned).indexOf('sections')).toBe(Object.keys(plain).indexOf('layout'));
    expect(arrangeProblems(sectioned)).toEqual(['“New section” is empty.']);
    const filled = movePanelTo(sectioned, 'e', { tab: 0, section: 1 });
    expect(arrangeProblems(filled)).toEqual([]);
    expect(removeSection(filled, { tab: 0, section: 1 })).toBe(filled);
    expect(removeSection(sectioned, { tab: 0, section: 1 }).sections).toEqual([
      {
        title: 'Overview',
        layout: [
          ['a', 'b'],
          ['c', 'd', 'e'],
        ],
      },
    ]);
  });

  it('moves, renames and sets a section open or collapsed by default', () => {
    const two = doc({
      sections: [
        { title: 'One', collapsed: false, layout: [['a', 'b']] },
        { title: 'Two', layout: [['c', 'd', 'e']], collapsed: true },
      ],
    });
    expect(moveSection(two, { tab: 0, section: 0 }, -1)).toBe(two);
    expect(moveSection(two, { tab: 0, section: 0 }, 1).sections?.map((s) => s.title)).toEqual([
      'Two',
      'One',
    ]);
    expect(renameSection(two, { tab: 0, section: 1 }, 'Errors').sections?.[1].title).toBe('Errors');
    expect(setSectionCollapsed(two, { tab: 0, section: 0 }, false)).toBe(two);
    expect(setSectionCollapsed(two, { tab: 0, section: 0 }, true).sections?.[0]).toEqual({
      title: 'One',
      collapsed: true,
      layout: [['a', 'b']],
    });
    expect(setSectionCollapsed(two, { tab: 0, section: 1 }, false).sections?.[1]).toEqual({
      title: 'Two',
      layout: [['c', 'd', 'e']],
    });
    expect(renameSection(two, { tab: 0, section: 0 }, ' ').sections?.[0].title).toBe(' ');
    expect(arrangeProblems(renameSection(two, { tab: 0, section: 0 }, ' '))).toEqual([
      'A section needs a name.',
    ]);
  });

  it('adds, renames, reorders and removes tabs, refusing to save an empty one', () => {
    const plain = doc({
      layout: [
        ['a', 'b'],
        ['c', 'd', 'e'],
      ],
    });
    const tabbed = addTab(plain);
    expect(tabbed.tabs).toEqual([
      {
        title: 'Overview',
        layout: [
          ['a', 'b'],
          ['c', 'd', 'e'],
        ],
      },
      { title: 'New tab', layout: [] },
    ]);
    expect(arrangeProblems(tabbed)).toEqual(['“New tab” is empty.']);
    const third = addTab(tabbed);
    expect(third.tabs?.map((tab) => tab.title)).toEqual(['Overview', 'New tab', 'New tab 2']);
    expect(removeTab(third, 0)).toBe(third);
    expect(removeTab(third, 2).tabs).toHaveLength(2);
    const renamed = renameTab(movePanelTo(tabbed, 'a', { tab: 1, section: 0 }), 1, 'overview ');
    expect(arrangeProblems(renamed)).toEqual(['Two tabs are named “overview”.']);
    expect(moveTab(renamed, 1, 1)).toBe(renamed);
    expect(moveTab(renamed, 1, -1).tabs?.map((tab) => tab.title)).toEqual([
      'overview ',
      'Overview',
    ]);
    // A new tab takes a section of its own when one is added to it.
    expect(addSection(tabbed, 1).tabs?.[1]).toEqual({
      title: 'New tab',
      sections: [{ title: 'New section', layout: [] }],
    });
  });

  it('stops at the limits', () => {
    let many = doc({
      layout: [
        ['a', 'b'],
        ['c', 'd', 'e'],
      ],
    });
    for (let i = 0; i < 12; i++) {
      many = addTab(many);
    }
    expect(many.tabs).toHaveLength(10);
    let sections = doc({ sections: [{ title: 'S', layout: [['a', 'b', 'c', 'd', 'e']] }] });
    for (let i = 0; i < 25; i++) {
      sections = addSection(sections, 0);
    }
    expect(sections.sections).toHaveLength(20);
  });

  it('arranges inside a repeated section and keeps its repeat as written', () => {
    const repeated = doc({
      sections: [
        { title: 'By $service', repeat: { variable: 'service', max: 4 }, layout: [['a', 'b']] },
        { title: 'Rest', layout: [['c', 'd', 'e']] },
      ],
    });
    const moved = movePanel(repeated, 'b', 'left');
    expect(moved.sections?.[0]).toEqual({
      title: 'By $service',
      repeat: { variable: 'service', max: 4 },
      layout: [['b', 'a']],
    });
    expect(sectionChoices(repeated).map((choice) => choice.label)).toEqual(['Rest']);
  });
});

describe('adding a panel and editing its query', () => {
  const base = doc({
    sections: [
      { title: 'S', layout: [['a', 'b']] },
      { title: 'T', layout: [['c', 'd', 'e']] },
    ],
  });
  const query: DashboardQueryDoc = {
    kind: 'query',
    result: 'scalar',
    queries: [{ name: 'q', signal: 'logs', aggregation: 'count()' }],
  };

  it('adds a panel and its own query as a new row of the section', () => {
    const added = newPanel(base, query, 'stat', 'Errors');
    expect(added.panelId).toBe('errors');
    const next = addPanel(base, added, { tab: 0, section: 1 });
    expect(next.sections?.[1].layout).toEqual([['c', 'd', 'e'], ['errors']]);
    expect(next.panels.errors).toEqual({ type: 'stat', title: 'Errors', query: 'errors' });
    expect(next.queries?.errors).toEqual(query);
    expect(JSON.stringify(next.queries?.a)).toBe(JSON.stringify(base.queries?.a));
    expect(freeId('Errors', ['errors', 'errors-2'], 'panel')).toBe('errors-3');
    expect(freeId('42 things', [], 'panel')).toBe('panel-42-things');
    const bare = { ...base, queries: undefined } as unknown as DashboardV1;
    delete (bare as { queries?: unknown }).queries;
    const keys = Object.keys(addPanel(bare, added, { tab: 0, section: 0 }));
    expect(keys.indexOf('queries')).toBe(keys.indexOf('panels') - 1);
  });

  it('turns what Explore ran into a query without a time range', () => {
    expect(toDashboardQuery({ ...query, range: { last: '1h' } })).toEqual({
      ok: true,
      query,
      result: 'scalar',
    });
    expect(toDashboardQuery({ kind: 'query', result: 'trace_summary' }).ok).toBe(false);
    expect(toDashboardQuery(null).ok).toBe(false);
  });

  it('leaves out Top, which a dashboard query does not hold, and says so', () => {
    const grouped = {
      version: 'struct-condition/1',
      kind: 'query',
      result: 'time_series',
      step: '5m',
      queries: [
        {
          name: 'A',
          signal: 'metrics',
          metric: { metric: 'http.server.requests', time: 'rate', space: 'sum' },
          groupBy: ['service.name'],
          top: { limit: 10, by: 'avg', other: true },
        },
      ],
    } as const;
    const ungrouped = withoutKey(grouped.queries[0], 'top');
    expect(toDashboardQuery({ ...grouped, range: { last: '6h' } })).toEqual({
      ok: true,
      query: { ...grouped, queries: [ungrouped] },
      result: 'time_series',
      note: TOP_LEFT_OUT,
    });
  });

  it("replaces a panel's own query, and copies one other panels read", () => {
    const changed: DashboardQueryDoc = { ...query, result: 'time_series' };
    const own = replacePanelQuery(base, 'a', 'a', changed);
    expect(own.ok && own.document.queries?.a).toEqual(changed);
    expect(own.ok && untouched({ ...own.document, queries: base.queries })).toBe(untouched(base));
    const sharing = doc({
      layout: [
        ['a', 'b'],
        ['c', 'd', 'e'],
      ],
    });
    sharing.panels.b = chart('a') as Panel;
    const copied = replacePanelQuery(sharing, 'b', 'a', changed);
    expect(copied.ok && copied.document.queries?.a).toEqual(sharing.queries?.a);
    expect(copied.ok && copied.document.panels.b).toEqual(
      chart('a', { layers: [{ query: 'a-b', mark: 'line' }] })
    );
    expect(replacePanelQuery(base, 'a', 'a', query)).toEqual({
      ok: false,
      reason: "A Line panel can't show this result.",
    });
    expect(replacePanelQuery(base, 'a', 'b', changed).ok).toBe(false);
  });

  it('links Explore to a dashboard as the target, and edits only queries without variables', () => {
    const href = addPanelHref('dash-1', { range: '6h' }, { tab: 1, section: 2 });
    const params = new URLSearchParams(href.split('?')[1]);
    // A chart from Explore starts on its Metrics tab, at the dashboard's time.
    expect(JSON.parse(params.get('q') ?? '{}')).toMatchObject({
      range: { last: '6h' },
      result: 'time_series',
    });
    expect(readDashboardTarget(params)).toEqual({
      dashboardId: 'dash-1',
      at: { tab: 1, section: 2 },
    });
    const edit = editInExploreHref('dash-1', base, 'a', 'a', {
      from: '2026-12-01T00:00:00Z',
      to: '2026-12-01T01:00:00Z',
    });
    const editParams = new URLSearchParams(edit?.split('?')[1]);
    expect(readDashboardTarget(editParams)).toEqual({
      dashboardId: 'dash-1',
      panel: { id: 'a', query: 'a' },
    });
    expect(JSON.parse(editParams.get('q') ?? '{}').range).toEqual({
      start: '2026-12-01T00:00:00Z',
      end: '2026-12-01T01:00:00Z',
    });
    const bound = doc({
      layout: [
        ['a', 'b'],
        ['c', 'd', 'e'],
      ],
    });
    bound.queries = {
      ...bound.queries,
      a: {
        ...query,
        queries: [{ name: 'q', signal: 'logs', filter: "service.name = '$service'" }],
      },
    };
    expect(editInExploreHref('dash-1', bound, 'a', 'a', { range: '1h' })).toBeNull();
  });
});
