/**
 * Arranging a dashboard, as pure functions on the parsed document: each takes the
 * document and returns the next one, or the same object when the move can't be made, so a button
 * is enabled exactly when its move changes something. Only layout fields change (`layout`,
 * `sections`, `tabs`, a section's `title` and `collapsed`, a tab's `title`, a panel's `height`);
 * every other value is the one that was read, in its place, and a cell nobody moved keeps the
 * text it was written with.
 */
import {
  DASHBOARD_V1_LAYOUT,
  type DashboardQueryDoc,
  type DashboardV1,
  type LayoutCell,
  type LayoutRow,
  type Panel,
  type PanelHeight,
  type Section,
  type Tab,
} from '../dashboard-v1';
import { patch, withLayout } from './editor-document';

const LIMITS = DASHBOARD_V1_LAYOUT;
/** A row's width, in the steps arranging moves by. */
export const ROW_STEPS = 12;
/** Titles the editor gives what it adds; each can be renamed in place. */
export const NEW_TITLES = { tab: 'New tab', section: 'New section', existing: 'Overview' };

type Cell = { ids: string[]; share: number; source?: LayoutCell };
type SectionModel = { title: string | null; rows: Cell[][]; collapsed?: boolean; source?: Section };
type TabModel = { title: string | null; sections: SectionModel[]; source?: Tab };
type Model = { tabs: TabModel[] };
type Holder = { layout?: LayoutRow[]; sections?: Section[] };

export type SectionAt = { tab: number; section: number };
export type PanelPlace = SectionAt & { row: number; cell: number; index: number };
export type Drop =
  | { kind: 'beside'; target: string; side: 'left' | 'right' }
  | { kind: 'below'; target: string }
  /** A new row before row `row` of a section; past the end appends. */
  | ({ kind: 'row'; row: number } & SectionAt);

// ---------------------------------------------------------------- reading and writing

function readCell(cell: LayoutCell): Cell {
  if (typeof cell === 'string') {
    const at = cell.indexOf(':');
    return at < 0
      ? { ids: [cell], share: 1, source: cell }
      : { ids: [cell.slice(0, at)], share: Number(cell.slice(at + 1)), source: cell };
  }
  return { ids: [...cell.stack], share: cell.share ?? 1, source: cell };
}

const readRows = (layout: LayoutRow[]) => layout.map((row) => row.map(readCell));

function readSections(holder: Holder): SectionModel[] {
  if (holder.sections) {
    return holder.sections.map((section) => ({
      title: section.title,
      rows: readRows(section.layout),
      collapsed: section.collapsed,
      source: section,
    }));
  }
  return [{ title: null, rows: readRows(holder.layout ?? []) }];
}

function readModel(document: DashboardV1): Model {
  if (document.tabs) {
    return {
      tabs: document.tabs.map((tab) => ({
        title: tab.title,
        sections: readSections(tab),
        source: tab,
      })),
    };
  }
  return { tabs: [{ title: null, sections: readSections(document) }] };
}

function writeCell(cell: Cell): LayoutCell {
  const { source, ids, share } = cell;
  if (ids.length === 1) {
    if (typeof source === 'string') {
      const was = readCell(source);
      if (was.ids[0] === ids[0] && was.share === share) {
        return source;
      }
    }
    return share === 1 ? ids[0] : `${ids[0]}:${share}`;
  }
  if (source !== undefined && typeof source !== 'string') {
    const sameIds =
      source.stack.length === ids.length && source.stack.every((id, i) => id === ids[i]);
    if (sameIds && (source.share ?? 1) === share) {
      return source;
    }
    return patch(source, { stack: ids, share: share === 1 ? undefined : share });
  }
  return share === 1 ? { stack: ids } : { stack: ids, share };
}

const writeRows = (rows: Cell[][]): LayoutRow[] => rows.map((row) => row.map(writeCell));

function writeSection(section: SectionModel): Section {
  const title = section.title ?? '';
  const layout = writeRows(section.rows);
  const collapsed = section.collapsed ?? false;
  if (!section.source) {
    return collapsed ? { title, collapsed, layout } : { title, layout };
  }
  const was = section.source.collapsed;
  return patch(section.source, {
    title,
    collapsed: collapsed === (was ?? false) ? was : collapsed || undefined,
    layout,
  });
}

function holderLayout(sections: SectionModel[]): Record<string, unknown> {
  if (sections.length === 1 && sections[0].title === null) {
    return { layout: writeRows(sections[0].rows) };
  }
  return { sections: sections.map(writeSection) };
}

function writeTab(tab: TabModel): Tab {
  const title = tab.title ?? '';
  const layout = holderLayout(tab.sections);
  return (
    tab.source ? withLayout(patch(tab.source, { title }), layout) : { title, ...layout }
  ) as Tab;
}

function writeModel(document: DashboardV1, model: Model): DashboardV1 {
  if (model.tabs.length === 1 && model.tabs[0].title === null) {
    return withLayout(document, holderLayout(model.tabs[0].sections));
  }
  return withLayout(document, { tabs: model.tabs.map(writeTab) });
}

/** A section or tab that has a name: a plain layout's only section and tab have none. */
const named = <T extends { title: string | null }>(
  item: T | undefined
): item is T & { title: string } => typeof item?.title === 'string';

const layoutText = (document: DashboardV1) =>
  JSON.stringify([document.layout, document.sections, document.tabs]);

/** Applies `change` to the layout; returns `document` itself when nothing moved (`change`
 * returns false when it refuses). */
function edit(document: DashboardV1, change: (model: Model) => unknown): DashboardV1 {
  const model = readModel(document);
  if (change(model) === false) {
    return document;
  }
  const next = writeModel(document, model);
  return layoutText(next) === layoutText(document) ? document : next;
}

// ---------------------------------------------------------------- finding things

function sectionOf(model: Model, at: SectionAt): SectionModel | undefined {
  return model.tabs[at.tab]?.sections[at.section];
}

function find(model: Model, id: string): PanelPlace | null {
  for (const [tab, { sections }] of model.tabs.entries()) {
    for (const [section, { rows }] of sections.entries()) {
      for (const [row, cells] of rows.entries()) {
        for (const [cell, { ids }] of cells.entries()) {
          const index = ids.indexOf(id);
          if (index >= 0) {
            return { tab, section, row, cell, index };
          }
        }
      }
    }
  }
  return null;
}

/** Where a panel is placed, or null when it isn't. */
export function placeOf(document: DashboardV1, id: string): PanelPlace | null {
  return find(readModel(document), id);
}

/** Takes a panel out of its place: an empty cell goes, then an empty row. Returns where it was and
 * whether its row went. */
function take(model: Model, id: string): { place: PanelPlace; rowGone: boolean } | null {
  const place = find(model, id);
  if (!place) {
    return null;
  }
  const { rows } = model.tabs[place.tab].sections[place.section];
  const cell = rows[place.row][place.cell];
  cell.ids.splice(place.index, 1);
  if (cell.ids.length === 0) {
    rows[place.row].splice(place.cell, 1);
  }
  const rowGone = rows[place.row].length === 0;
  if (rowGone) {
    rows.splice(place.row, 1);
  }
  return { place, rowGone };
}

/** The share a cell joining a row gets: the row's average, so it takes an even part. */
function joiningShare(row: Cell[]): number {
  if (row.length === 0) {
    return 1;
  }
  return Math.max(1, Math.round(row.reduce((sum, cell) => sum + cell.share, 0) / row.length));
}

// ---------------------------------------------------------------- widths

/** A row's shares as twelfths that add up to 12, none below one (largest remainder first). */
export function twelfths(shares: number[]): number[] {
  const total = shares.reduce((sum, share) => sum + share, 0);
  if (shares.length === 0 || shares.length > ROW_STEPS) {
    return [...shares];
  }
  if (total === ROW_STEPS) {
    return [...shares];
  }
  const exact = shares.map((share) => (share * ROW_STEPS) / total);
  const result = exact.map((value) => Math.max(1, Math.floor(value)));
  let sum = result.reduce((a, b) => a + b, 0);
  const order = exact
    .map((value, index) => [value - Math.floor(value), index] as const)
    .sort((a, b) => b[0] - a[0] || a[1] - b[1]);
  for (let step = 0; sum < ROW_STEPS; step++) {
    result[order[step % order.length][1]] += 1;
    sum += 1;
  }
  while (sum > ROW_STEPS) {
    const widest = result.indexOf(Math.max(...result));
    result[widest] -= 1;
    sum -= 1;
  }
  return result;
}

/** A row's widths in twelfths, as arranging shows and changes them. */
export function rowTwelfths(document: DashboardV1, at: SectionAt, row: number): number[] {
  const cells = sectionOf(readModel(document), at)?.rows[row] ?? [];
  return twelfths(cells.map((cell) => cell.share));
}

/** Narrower (-1) or wider (+1) by a twelfth: the width comes from, or goes to, a neighbour. */
export function resizePanel(document: DashboardV1, id: string, delta: -1 | 1): DashboardV1 {
  return edit(document, (model) => {
    const place = find(model, id);
    const row = place && model.tabs[place.tab].sections[place.section].rows[place.row];
    if (!place || !row || row.length < 2) {
      return false;
    }
    const shares = twelfths(row.map((cell) => cell.share));
    const at = place.cell;
    if (delta > 0) {
      const next = [at + 1, at - 1].find((index) => (shares[index] ?? 0) > 1);
      const donor =
        next ??
        shares.reduce(
          (best, share, index) => (index !== at && share > (shares[best] ?? 0) ? index : best),
          -1
        );
      if (donor < 0 || donor === at || shares[donor] <= 1) {
        return false;
      }
      shares[at] += 1;
      shares[donor] -= 1;
    } else {
      if (shares[at] <= 1) {
        return false;
      }
      shares[at] -= 1;
      shares[at + 1 < row.length ? at + 1 : at - 1] += 1;
    }
    row.forEach((cell, index) => {
      cell.share = shares[index];
    });
  });
}

/** The divider before cell `cell` dragged by `delta` twelfths: width moves between its two
 * neighbours, and neither goes below one twelfth. */
export function resizeBetween(
  document: DashboardV1,
  at: SectionAt & { row: number },
  cell: number,
  delta: number
): DashboardV1 {
  return edit(document, (model) => {
    const row = sectionOf(model, at)?.rows[at.row];
    if (!row || cell < 1 || cell >= row.length) {
      return false;
    }
    const shares = twelfths(row.map((item) => item.share));
    const moved = Math.max(1 - shares[cell - 1], Math.min(shares[cell] - 1, Math.round(delta)));
    if (moved === 0) {
      return false;
    }
    shares[cell - 1] += moved;
    shares[cell] -= moved;
    row.forEach((item, index) => {
      item.share = shares[index];
    });
  });
}

// ---------------------------------------------------------------- heights

const HEIGHT_NAMES = Object.entries(LIMITS.height_presets) as Array<['s' | 'm' | 'l', number]>;

/** A height in 16 px units: a name means its preset; none means medium. */
export function heightUnits(height: PanelHeight | undefined): number {
  if (typeof height === 'number' && Number.isFinite(height)) {
    return Math.min(LIMITS.height_max_units, Math.max(LIMITS.height_min_units, Math.round(height)));
  }
  return LIMITS.height_presets[height === 's' || height === 'l' ? height : 'm'];
}

/** What a height of `units` is written as: the name when it lands on a preset. */
export function namedHeight(units: number): PanelHeight {
  const clamped = heightUnits(units);
  return HEIGHT_NAMES.find(([, value]) => value === clamped)?.[0] ?? clamped;
}

/** Panels that plot have a height to set; tables, lists and stats keep their natural one. */
export function plots(panel: Panel | undefined): boolean {
  return panel?.type === 'chart' || panel?.type === 'heatmap' || panel?.type === 'histogram';
}

/** Sets a panel's height (a name, or units written as a name when they land on one). */
export function setPanelHeight(
  document: DashboardV1,
  id: string,
  height: PanelHeight
): DashboardV1 {
  const panel = document.panels[id] as Panel | undefined;
  if (!panel || heightUnits(height) === heightUnits(panel.height)) {
    return document;
  }
  const value = namedHeight(heightUnits(height));
  return patch(document, {
    panels: patch(document.panels, { [id]: patch(panel, { height: value }) }),
  });
}

// ---------------------------------------------------------------- moving panels

/** Left or right in its row; a stacked panel steps out of its stack to that side. Up or down to
 * the end of the next row, making a row when there is none. */
export function movePanel(
  document: DashboardV1,
  id: string,
  direction: 'left' | 'right' | 'up' | 'down'
): DashboardV1 {
  return edit(document, (model) => {
    const place = find(model, id);
    if (!place) {
      return false;
    }
    const { rows } = model.tabs[place.tab].sections[place.section];
    const row = rows[place.row];
    if (direction === 'left' || direction === 'right') {
      const cell = row[place.cell];
      if (cell.ids.length > 1) {
        if (row.length >= LIMITS.row_max_cells) {
          return false;
        }
        cell.ids.splice(place.index, 1);
        const at = direction === 'left' ? place.cell : place.cell + 1;
        row.splice(at, 0, { ids: [id], share: joiningShare(row) });
        return;
      }
      const other = place.cell + (direction === 'left' ? -1 : 1);
      if (other < 0 || other >= row.length) {
        return false;
      }
      [row[place.cell], row[other]] = [row[other], row[place.cell]];
      return;
    }
    const down = direction === 'down';
    const taken = take(model, id);
    if (!taken) {
      return false;
    }
    let target = place.row + (down ? 1 : -1);
    if (taken.rowGone && down) {
      target -= 1;
    }
    const moved: Cell = { ids: [id], share: 1 };
    if (target < 0) {
      rows.unshift([moved]);
    } else if (target >= rows.length) {
      rows.push([moved]);
    } else if (rows[target].length < LIMITS.row_max_cells) {
      moved.share = joiningShare(rows[target]);
      rows[target].push(moved);
    } else {
      rows.splice(down ? target + 1 : target, 0, [moved]);
    }
  });
}

/** Stacks `id` at the bottom of the cell that holds `target` (at most four in a stack). */
export function stackPanel(document: DashboardV1, id: string, target: string): DashboardV1 {
  return edit(document, (model) => {
    const there = find(model, target);
    const here = find(model, id);
    if (!there || !here || id === target) {
      return false;
    }
    const sameCell =
      here.tab === there.tab &&
      here.section === there.section &&
      here.row === there.row &&
      here.cell === there.cell;
    const cellIds = model.tabs[there.tab].sections[there.section].rows[there.row][there.cell].ids;
    if (sameCell || cellIds.length >= LIMITS.stack_max_panels) {
      return false;
    }
    take(model, id);
    const now = find(model, target);
    if (!now) {
      return false;
    }
    model.tabs[now.tab].sections[now.section].rows[now.row][now.cell].ids.push(id);
  });
}

/** The panel a lone panel would stack under with Stack: the bottom of the cell on its left. */
export function stackTarget(document: DashboardV1, id: string): string | null {
  const model = readModel(document);
  const place = find(model, id);
  if (!place || place.cell === 0) {
    return null;
  }
  const row = model.tabs[place.tab].sections[place.section].rows[place.row];
  if (row[place.cell].ids.length > 1) {
    return null;
  }
  const left = row[place.cell - 1].ids;
  return left.length < LIMITS.stack_max_panels ? left[left.length - 1] : null;
}

/** Takes a panel out of its stack, into its own cell just after the stack (a new row below when
 * the row is full). */
export function unstackPanel(document: DashboardV1, id: string): DashboardV1 {
  return edit(document, (model) => {
    const place = find(model, id);
    if (!place) {
      return false;
    }
    const { rows } = model.tabs[place.tab].sections[place.section];
    const row = rows[place.row];
    const cell = row[place.cell];
    if (cell.ids.length < 2) {
      return false;
    }
    cell.ids.splice(place.index, 1);
    if (row.length >= LIMITS.row_max_cells) {
      rows.splice(place.row + 1, 0, [{ ids: [id], share: 1 }]);
    } else {
      row.splice(place.cell + 1, 0, { ids: [id], share: joiningShare(row) });
    }
  });
}

/** A dragged panel dropped: beside a panel, under it in its stack, or as a new row. */
export function dropPanel(document: DashboardV1, id: string, drop: Drop): DashboardV1 {
  if (drop.kind === 'below') {
    return stackPanel(document, id, drop.target);
  }
  return edit(document, (model) => {
    if (drop.kind === 'beside') {
      if (drop.target === id || !find(model, drop.target) || !find(model, id)) {
        return false;
      }
      take(model, id);
      const there = find(model, drop.target);
      if (!there) {
        return false;
      }
      const { rows } = model.tabs[there.tab].sections[there.section];
      const row = rows[there.row];
      if (row.length >= LIMITS.row_max_cells) {
        rows.splice(there.row + 1, 0, [{ ids: [id], share: 1 }]);
      } else {
        const at = drop.side === 'left' ? there.cell : there.cell + 1;
        row.splice(at, 0, { ids: [id], share: joiningShare(row) });
      }
      return;
    }
    const section = sectionOf(model, drop);
    if (!section || !find(model, id)) {
      return false;
    }
    const taken = take(model, id);
    let row = drop.row;
    if (
      taken?.rowGone &&
      taken.place.tab === drop.tab &&
      taken.place.section === drop.section &&
      taken.place.row < row
    ) {
      row -= 1;
    }
    section.rows.splice(Math.max(0, Math.min(section.rows.length, row)), 0, [
      { ids: [id], share: 1 },
    ]);
  });
}

/** Moves a panel to the end of another section (or tab), as a row of its own. */
export function movePanelTo(document: DashboardV1, id: string, at: SectionAt): DashboardV1 {
  return dropPanel(document, id, { kind: 'row', ...at, row: Number.MAX_SAFE_INTEGER });
}

// ---------------------------------------------------------------- sections

/** A section's place among its tab's sections moved up (-1) or down (+1). */
export function moveSection(document: DashboardV1, at: SectionAt, delta: -1 | 1): DashboardV1 {
  return edit(document, (model) => {
    const sections = model.tabs[at.tab]?.sections;
    const other = at.section + delta;
    if (!sections?.[at.section] || !sections[other] || sections[at.section].title === null) {
      return false;
    }
    [sections[at.section], sections[other]] = [sections[other], sections[at.section]];
  });
}

export function renameSection(document: DashboardV1, at: SectionAt, title: string): DashboardV1 {
  return edit(document, (model) => {
    const section = sectionOf(model, at);
    if (!named(section)) {
      return false;
    }
    section.title = title;
  });
}

/** Default open (false) or Default collapsed (true): the section's `collapsed`. */
export function setSectionCollapsed(
  document: DashboardV1,
  at: SectionAt,
  collapsed: boolean
): DashboardV1 {
  return edit(document, (model) => {
    const section = sectionOf(model, at);
    if (!named(section)) {
      return false;
    }
    section.collapsed = collapsed;
  });
}

/** Adds a section at the end of a tab. A layout without sections becomes one: its rows are the
 * first section, unless it has none, which then is the new one. */
export function addSection(document: DashboardV1, tab: number): DashboardV1 {
  return edit(document, (model) => {
    const sections = model.tabs[tab]?.sections;
    if (!sections || sections.length >= LIMITS.max_sections) {
      return false;
    }
    if (sections.length === 1 && sections[0].title === null) {
      if (sections[0].rows.length === 0) {
        sections[0].title = NEW_TITLES.section;
        return;
      }
      sections[0].title = NEW_TITLES.existing;
    }
    sections.push({ title: NEW_TITLES.section, rows: [] });
  });
}

/** Removes an empty section; a tab keeps at least one. */
export function removeSection(document: DashboardV1, at: SectionAt): DashboardV1 {
  return edit(document, (model) => {
    const sections = model.tabs[at.tab]?.sections;
    const section = sections?.[at.section];
    if (!sections || !section || section.rows.length > 0 || sections.length < 2) {
      return false;
    }
    sections.splice(at.section, 1);
  });
}

// ---------------------------------------------------------------- tabs

function freeTitle(base: string, taken: Array<string | null>): string {
  const used = new Set(taken.map((title) => (title ?? '').trim().toLowerCase()));
  let title = base;
  for (let n = 2; used.has(title.toLowerCase()); n++) {
    title = `${base} ${n}`;
  }
  return title;
}

/** Adds an empty tab at the end. A dashboard without tabs becomes one: what it had is the first. */
export function addTab(document: DashboardV1): DashboardV1 {
  return edit(document, (model) => {
    if (model.tabs.length >= LIMITS.max_tabs) {
      return false;
    }
    if (model.tabs.length === 1 && model.tabs[0].title === null) {
      model.tabs[0].title = NEW_TITLES.existing;
    }
    const title = freeTitle(
      NEW_TITLES.tab,
      model.tabs.map((tab) => tab.title)
    );
    model.tabs.push({ title, sections: [{ title: null, rows: [] }] });
  });
}

export function renameTab(document: DashboardV1, tab: number, title: string): DashboardV1 {
  return edit(document, (model) => {
    const item = model.tabs[tab];
    if (!named(item)) {
      return false;
    }
    item.title = title;
  });
}

export function moveTab(document: DashboardV1, tab: number, delta: -1 | 1): DashboardV1 {
  return edit(document, (model) => {
    const other = tab + delta;
    if (!model.tabs[tab] || !model.tabs[other]) {
      return false;
    }
    [model.tabs[tab], model.tabs[other]] = [model.tabs[other], model.tabs[tab]];
  });
}

const holdsPanels = (tab: TabModel) => tab.sections.some((section) => section.rows.length > 0);

/** Removes an empty tab; a dashboard with tabs keeps at least one. */
export function removeTab(document: DashboardV1, tab: number): DashboardV1 {
  return edit(document, (model) => {
    if (!model.tabs[tab] || model.tabs.length < 2 || holdsPanels(model.tabs[tab])) {
      return false;
    }
    model.tabs.splice(tab, 1);
  });
}

// ---------------------------------------------------------------- adding a panel

/** A free id for something new, from a title: `checkout-errors`, then `checkout-errors-2`. */
export function freeId(title: string, taken: Iterable<string>, fallback: string): string {
  const used = new Set(taken);
  let base = title
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 48)
    .replace(/-+$/, '');
  if (!/^[a-z]/.test(base)) {
    base = base ? `${fallback}-${base}` : fallback;
  }
  let id = base;
  for (let n = 2; used.has(id); n++) {
    id = `${base}-${n}`;
  }
  return id;
}

export type NewPanel = { panelId: string; queryId: string; panel: Panel; query: DashboardQueryDoc };

/** Adds a panel reading its own new query, as a new row at the end of a section. */
export function addPanel(document: DashboardV1, added: NewPanel, at: SectionAt): DashboardV1 {
  const queries = { ...(document.queries ?? {}), [added.queryId]: added.query };
  let next: DashboardV1;
  if (document.queries) {
    next = patch(document, { queries });
  } else {
    // A document without queries gets them just before its panels.
    const entries = Object.entries(document).flatMap(
      ([key, value]): Array<[string, unknown]> =>
        key === 'panels'
          ? [
              ['queries', queries],
              [key, value],
            ]
          : [[key, value]]
    );
    next = Object.fromEntries(entries) as DashboardV1;
  }
  next = patch(next, { panels: { ...document.panels, [added.panelId]: added.panel } });
  const placed = edit(next, (model) => {
    const section = sectionOf(model, at) ?? model.tabs[0].sections[0];
    section.rows.push([{ ids: [added.panelId], share: 1 }]);
  });
  return placed;
}

/**
 * Adds a panel that reads none of the document's queries (an SLO panel), under a free
 * id made from its title, as a new row at the end of a section.
 */
export function addPanelOnly(document: DashboardV1, panel: Panel, at: SectionAt): DashboardV1 {
  const panelId = freeId(panel.title ?? panel.type, Object.keys(document.panels), 'panel');
  const next = patch(document, { panels: { ...document.panels, [panelId]: panel } });
  return edit(next, (model) => {
    const section = sectionOf(model, at) ?? model.tabs[0].sections[0];
    section.rows.push([{ ids: [panelId], share: 1 }]);
  });
}

// ---------------------------------------------------------------- what a save must not send

const count = (tab: TabModel) =>
  tab.sections.reduce((sum, section) => sum + section.rows.length, 0);

/** Why this arrangement can't be saved yet, in few words: empty sections and tabs, missing or
 * clashing names, too many rows. Empty when it can. */
export function arrangeProblems(document: DashboardV1): string[] {
  const model = readModel(document);
  const problems: string[] = [];
  const seen = new Set<string>();
  for (const tab of model.tabs) {
    if (tab.title !== null) {
      const name = tab.title.trim();
      if (!name) {
        problems.push('A tab needs a name.');
      } else if (name.length > LIMITS.tab_title_max_chars) {
        problems.push(`A tab name is longer than ${LIMITS.tab_title_max_chars} characters.`);
      } else if (seen.has(name.toLowerCase())) {
        problems.push(`Two tabs are named “${name}”.`);
      }
      seen.add(name.toLowerCase());
      if (count(tab) === 0) {
        problems.push(`“${name || 'A tab'}” is empty.`);
      }
    }
    for (const section of tab.sections) {
      if (section.title !== null) {
        const name = section.title.trim();
        if (!name) {
          problems.push('A section needs a name.');
        } else if (name.length > 160) {
          problems.push('A section name is longer than 160 characters.');
        }
        if (section.rows.length === 0) {
          problems.push(`“${name || 'A section'}” is empty.`);
        }
      }
      if (section.rows.length > LIMITS.layout_max_rows) {
        problems.push(`“${section.title ?? tab.title ?? 'This dashboard'}” has more than 50 rows.`);
      }
    }
  }
  return [...new Set(problems)];
}

/** The tabs and sections of a document, named for a picker: a section placed in a repeat is left
 * out, since it takes no new panels. */
export function sectionChoices(
  document: DashboardV1
): Array<SectionAt & { label: string; tabTitle: string | null }> {
  const model = readModel(document);
  return model.tabs.flatMap((tab, tabIndex) =>
    tab.sections.flatMap((section, sectionIndex) =>
      section.source?.repeat
        ? []
        : [
            {
              tab: tabIndex,
              section: sectionIndex,
              tabTitle: tab.title,
              label: [tab.title, section.title].filter((part) => part !== null).join(' · '),
            },
          ]
    )
  );
}
