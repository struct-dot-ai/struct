/**
 * The redesigned viewer's layout tree, pure: `document → tabs → sections (and their
 * repeat copies) → rows → cells → panels`, each with a stable key. The viewer renders this tree and
 * nothing else; the editor that arranges panels reads and writes the same shapes.
 *
 * A dashboard without `tabs` is one tab with an empty title, which shows no tab bar. A `layout`
 * without sections is one section with no title, which shows no header and never collapses.
 */
import { DASHBOARD_V1_LAYOUT, type Panel, type Variable } from '../dashboard-v1';
import { type Choice, gridRow } from '../dashboard-view-state';
import type {
  LayoutCell,
  LayoutRow,
  SectionRepeat,
  ViewerDocument,
  ViewerPanelHeight,
  ViewerSection,
} from './viewer-format';
import type { TelemetryQueryVariable } from '../models';

export type Scalar = Exclude<Choice, unknown[]>;

const layout = DASHBOARD_V1_LAYOUT;
/** One height unit, in pixels: a panel's numeric `height` counts these. */
export const HEIGHT_UNIT_PX = layout.height_unit_px;
/** `s`, `m` and `l` keep `main`'s heights (`min-h-32`, `min-h-48`, `min-h-72`): 8, 12 and 18 units. */
export const NAMED_HEIGHT_PX = {
  s: layout.height_presets.s * HEIGHT_UNIT_PX,
  m: layout.height_presets.m * HEIGHT_UNIT_PX,
  l: layout.height_presets.l * HEIGHT_UNIT_PX,
};
/** The most copies a repeated section draws, whatever its `max` says. */
export const REPEAT_CEILING = layout.repeat_max_copies;
/** The link parameter that holds the open tab, by title. */
export const TAB_PARAM = 'tab';

export type PanelNode = {
  /** Unique in the whole tree: a repeat copy's panels carry the copy's key. */
  key: string;
  /** The panel's id in the document; the same in every copy. */
  id: string;
  panel: Panel | undefined;
  /** A minimum: a row is as tall as its tallest cell. */
  minHeight: number;
};
export type CellNode = {
  key: string;
  /** The cell's share of its row as a grid weight. */
  weight: number;
  stacked: boolean;
  panels: PanelNode[];
};
export type RowNode = { key: string; cells: CellNode[] };
export type SectionNode = {
  key: string;
  /** Null for a layout without sections: no header, always open. */
  title: string | null;
  collapsed: boolean;
  rows: RowNode[];
  repeat?: SectionRepeat;
  /** Set on a repeat copy: the value its variable means inside it. */
  copy?: { variable: string; value: Scalar };
};
export type TabNode = { key: string; title: string; sections: SectionNode[] };

/** A panel's minimum height in pixels, from its `height`. */
export function panelMinHeight(height: ViewerPanelHeight | undefined): number {
  if (typeof height === 'number' && Number.isFinite(height)) {
    const units = Math.min(
      layout.height_max_units,
      Math.max(layout.height_min_units, Math.round(height))
    );
    return units * HEIGHT_UNIT_PX;
  }
  return height === 's' || height === 'l' ? NAMED_HEIGHT_PX[height] : NAMED_HEIGHT_PX.m;
}

function cellIds(cell: LayoutCell): { ids: string[]; share: string | undefined } {
  if (typeof cell === 'string') {
    const [id, share] = cell.split(':');
    return { ids: [id], share };
  }
  return { ids: cell.stack, share: cell.share === undefined ? undefined : String(cell.share) };
}

function rowNode(
  row: LayoutRow,
  key: string,
  panels: ViewerDocument['panels'],
  copyKey: string
): RowNode {
  const cells = row.map(cellIds);
  // Shares go through `main`'s own row widths, so an enormous share is scaled as it is there.
  const { columns } = gridRow(
    cells.map(({ share }, index) => (share === undefined ? `${index}` : `${index}:${share}`))
  );
  return {
    key,
    cells: cells.map(({ ids }, index) => ({
      key: `${key}/c${index}`,
      weight: columns[index][1],
      stacked: typeof row[index] !== 'string',
      panels: ids.map((id) => {
        const panel = panels[id] as Panel | undefined;
        return { key: `${copyKey}${id}`, id, panel, minHeight: panelMinHeight(panel?.height) };
      }),
    })),
  };
}

function sectionNode(
  section: ViewerSection | { title: null; layout: LayoutRow[]; collapsed?: boolean },
  key: string,
  panels: ViewerDocument['panels'],
  copy?: SectionNode['copy']
): SectionNode {
  const copyKey = copy ? `${key}:` : '';
  return {
    key,
    title: section.title,
    collapsed: section.title === null ? false : !!section.collapsed,
    rows: section.layout.map((row, index) => rowNode(row, `${key}/r${index}`, panels, copyKey)),
    ...('repeat' in section && section.repeat ? { repeat: section.repeat } : {}),
    ...(copy ? { copy } : {}),
  };
}

function sectionsOf(
  holder: { layout?: LayoutRow[]; sections?: ViewerSection[] },
  key: string,
  panels: ViewerDocument['panels']
): SectionNode[] {
  if (holder.sections) {
    return holder.sections.map((section, index) =>
      sectionNode(section, `${key}/s${index}`, panels)
    );
  }
  return [sectionNode({ title: null, layout: holder.layout ?? [] }, `${key}/s0`, panels)];
}

/** The document's tabs; a dashboard without tabs is one untitled tab. */
export function layoutTabs(document: ViewerDocument): TabNode[] {
  if (document.tabs?.length) {
    return document.tabs.map((tab, index) => ({
      key: `t${index}`,
      title: tab.title,
      sections: sectionsOf(tab, `t${index}`, document.panels),
    }));
  }
  return [{ key: 't0', title: '', sections: sectionsOf(document, 't0', document.panels) }];
}

/** The open tab: the one the link names by title, else the first. */
export function readTab(params: URLSearchParams, tabs: Array<Pick<TabNode, 'title'>>): number {
  const title = params.get(TAB_PARAM)?.trim().toLowerCase();
  const index =
    title === undefined ? -1 : tabs.findIndex((tab) => tab.title.trim().toLowerCase() === title);
  return index < 0 ? 0 : index;
}

/** The link with `index` open: the first tab is the default and leaves no parameter. */
export function writeTab(
  params: URLSearchParams,
  tabs: Array<Pick<TabNode, 'title'>>,
  index: number
): URLSearchParams {
  const next = new URLSearchParams(params);
  if (index <= 0 || index >= tabs.length) {
    next.delete(TAB_PARAM);
  } else {
    next.set(TAB_PARAM, tabs[index].title);
  }
  return next;
}

/**
 * The values a repeated section draws a copy for: the selected values, or the variable's top
 * values (`top`, undefined while they load) when the choice is All, cut at `max` and at
 * {@link REPEAT_CEILING}. A single value draws one copy.
 */
export function repeatValues(
  choice: Choice,
  top: readonly Scalar[] | undefined,
  max: number
): Scalar[] | undefined {
  let values: readonly Scalar[] | undefined;
  if (Array.isArray(choice)) {
    values = choice;
  } else if (choice === 'all') {
    values = top;
  } else {
    values = [choice];
  }
  if (values === undefined) {
    return undefined;
  }
  const cap = Math.max(1, Math.min(REPEAT_CEILING, Math.floor(max) || 1));
  const unique: Scalar[] = [];
  for (const value of values) {
    if (!unique.some((seen) => seen === value)) {
      unique.push(value);
    }
  }
  return unique.slice(0, cap);
}

function escapeRegExp(text: string) {
  return text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

/** A copy's title: every `$name` (not followed by a letter, digit or `_`) is replaced by the value;
 * a title without one has the value appended. */
export function copyTitle(title: string, variable: string, value: Scalar): string {
  const text = String(value);
  const placeholder = new RegExp(`\\$${escapeRegExp(variable)}(?![A-Za-z0-9_])`, 'g');
  if (placeholder.test(title)) {
    return title.replace(placeholder, () => text);
  }
  return title ? `${title} · ${text}` : text;
}

/** One section per value, each meaning that value inside it (see {@link copyChoices}). */
export function expandRepeat(section: SectionNode, values: readonly Scalar[]): SectionNode[] {
  const repeat = section.repeat;
  if (!repeat) {
    return [section];
  }
  return values.map((value) => {
    const key = `${section.key}@${typeof value}:${String(value)}`;
    const copyKey = `${key}:`;
    return {
      ...section,
      key,
      title: copyTitle(section.title ?? '', repeat.variable, value),
      copy: { variable: repeat.variable, value },
      rows: section.rows.map((row) => ({
        ...row,
        key: `${key}${row.key.slice(section.key.length)}`,
        cells: row.cells.map((cell) => ({
          ...cell,
          key: `${key}${cell.key.slice(section.key.length)}`,
          panels: cell.panels.map((panel) => ({ ...panel, key: `${copyKey}${panel.id}` })),
        })),
      })),
    };
  });
}

/** The choices inside a repeat copy: its variable means that one value. */
export function copyChoices(
  choices: TelemetryQueryVariable[],
  copy: SectionNode['copy']
): TelemetryQueryVariable[] {
  if (!copy) {
    return choices;
  }
  return choices.map((choice) =>
    choice.name === copy.variable
      ? { ...choice, value: choice.multi ? [copy.value] : copy.value }
      : choice
  );
}

/** The variable a repeated section repeats over, if the dashboard declares it. */
export function repeatVariable(
  variables: readonly Variable[] | undefined,
  repeat: SectionRepeat | undefined
): Variable | undefined {
  return repeat ? variables?.find(({ name }) => name === repeat.variable) : undefined;
}
