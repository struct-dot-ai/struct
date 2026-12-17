import type { PlotView } from './plot';

/** Vega's default legend label limit, which a label is never cut below when there is room. */
const LEGEND_LABEL_LIMIT = 160;
/** Room in an entry for the symbol, its gap and the column padding. */
const LEGEND_ENTRY_CHROME = 36;
/** The shortest label limit a legend is sized or refitted to: about 7 characters. */
const LEGEND_MIN_LABEL_LIMIT = 40;

/**
 * Legend sizing for a chart `width` px wide, for its first draw. There are as
 * many columns as fit a label of Vega's default 160 px, or fewer when the
 * legend has fewer `entries` (0 means unknown), and the columns share the
 * width. Vega starts a top legend after the y axis, so this can run past the
 * right edge; after the draw, `legendRefitLabelLimit` fits it from what was
 * drawn.
 *
 * 3 entries at 900 px: 3 columns, 264 px labels. 6 entries at 450 px: 2
 * columns (3 rows), 189 px labels.
 */
export function legendForWidth(
  width: number,
  entries = 0
): { columns: number; labelLimit: number } {
  const fit = Math.max(1, Math.floor(width / (LEGEND_LABEL_LIMIT + LEGEND_ENTRY_CHROME)));
  const columns = entries > 0 ? Math.min(fit, entries) : fit;
  return {
    columns,
    labelLimit: Math.max(LEGEND_MIN_LABEL_LIMIT, Math.floor(width / columns) - LEGEND_ENTRY_CHROME),
  };
}

/**
 * The largest label limit at which a legend's columns fit `budget` px of
 * label width in all. Each column is as wide as its widest label, up to the
 * limit: `widths` holds each column's widest label, or `Infinity` for a
 * column with a cut label, which would grow up to the limit. `Infinity` when
 * every column fits whole with room to spare.
 */
export function labelLimitForBudget(widths: number[], budget: number): number {
  const narrowest = [...widths].sort((a, b) => a - b);
  let used = 0;
  for (const [i, width] of narrowest.entries()) {
    // The limit if this column and every wider one took it.
    const share = (budget - used) / (narrowest.length - i);
    if (share <= width) {
      return Math.max(1, Math.floor(share));
    }
    used += width;
  }
  return Infinity;
}

/** The parts of a Vega scenegraph node that place it. */
type SceneNode = {
  marktype?: string;
  role?: string;
  x?: number;
  y?: number;
  text?: unknown;
  bounds?: { x1: number; x2: number };
  items?: SceneNode[];
};

/** A drawn legend entry, in the chart's coordinates. */
type DrawnEntry = { left: number; right: number; labelWidth: number; text: unknown };

/** Every entry in a legend. `dx` is where `group`'s children are placed. */
function drawnEntries(group: SceneNode, dx: number, entries: DrawnEntry[]): void {
  for (const mark of group.items ?? []) {
    if (mark.marktype !== 'group') {
      continue;
    }
    for (const item of mark.items ?? []) {
      const label = (item.items ?? []).find(({ role }) => role === 'legend-label')?.items?.[0];
      if (label?.bounds && item.bounds) {
        entries.push({
          left: dx + item.bounds.x1,
          right: dx + item.bounds.x2,
          labelWidth: label.bounds.x2 - label.bounds.x1,
          text: label.text,
        });
      } else {
        drawnEntries(item, dx + (item.x ?? 0), entries);
      }
    }
  }
}

/**
 * How far inside the right edge a legend has to end. Browsers draw text a
 * little wider than Vega measures it (about 1% in Chromium, a few px on a long
 * row of labels), and fonts and rendering differ across operating systems.
 */
const LEGEND_EDGE_MARGIN = 8;
/**
 * How much longer a new label limit has to be to lengthen cut labels: about a
 * character, below which a redraw isn't worth it. Labels are cut a whole
 * character at a time, so a refitted legend can end a few px short of the
 * margin; that room is in the cut, not the limit, and asks for no refit.
 */
const LEGEND_MIN_GROWTH = 8;

/** A drawn legend: where it ends, in the chart's coordinates, and its entries. */
type DrawnLegend = { end: number; entries: DrawnEntry[] };

/**
 * The legend label limit to draw a chart again with, fitted from its first
 * draw, or `null` when its legends need no change. `svg` holds the drawn
 * chart, where a cut label's text ends in "…"; `width` is the width the
 * legends have to end inside, and `labelLimit` the limit they were drawn
 * with.
 *
 * Vega starts a top legend after the y axis and puts a second one to the
 * right of the first, so the legends in a row are fitted together. A row is
 * refitted when it ends past the right edge or within 8 px of it, or when it
 * cut a label and a limit at least 8 px longer fits. The limit comes from
 * what was drawn: where the row's entries start, and everything in it but the
 * labels (symbols, padding, and the gaps between columns and between
 * legends). A column of whole labels keeps its width, and the columns with cut
 * labels share the rest, so the row ends 8 px inside: labels shrink or grow. A
 * refit never goes below `LEGEND_MIN_LABEL_LIMIT`: a legend that still runs
 * past the edge is better than one of "…".
 */
export function legendRefitLabelLimit(
  view: Pick<PlotView, 'scenegraph' | 'origin'>,
  svg: ParentNode | null,
  { width, labelLimit }: { width: number; labelLimit: number }
): number | null {
  const drawnTexts = new Set(
    [...(svg?.querySelectorAll('.role-legend-label text') ?? [])].map(
      (text) => text.textContent ?? ''
    )
  );
  const cut = (entry: DrawnEntry) => typeof entry.text === 'string' && !drawnTexts.has(entry.text);

  // The legends that have entries, by the row they sit in.
  const rows = new Map<number, DrawnLegend[]>();
  const visit = (mark: SceneNode, dx: number, dy: number) => {
    for (const item of mark.items ?? []) {
      if (mark.role === 'legend') {
        const entries: DrawnEntry[] = [];
        drawnEntries(item, dx + (item.x ?? 0), entries);
        if (entries.length > 0 && item.bounds) {
          const row = Math.round(dy + (item.y ?? 0));
          rows.set(row, [...(rows.get(row) ?? []), { end: dx + item.bounds.x2, entries }]);
        }
      } else if (mark.marktype === 'group') {
        for (const child of item.items ?? []) {
          visit(child, dx + (item.x ?? 0), dy + (item.y ?? 0));
        }
      }
    }
  };
  const scene = view.scenegraph() as unknown as { root?: SceneNode };
  const [originX, originY] = view.origin();
  visit(scene.root ?? {}, originX, originY);

  let refit: number | null = null;
  for (const legends of rows.values()) {
    const entries = legends.flatMap((legend) => legend.entries);
    const end = Math.max(...legends.map((legend) => legend.end));
    const overflows = end > width - LEGEND_EDGE_MARGIN;
    const roomToGrow = !overflows && entries.some(cut);
    if (!overflows && !roomToGrow) {
      continue;
    }
    // Entries in a column share a left edge; each legend has its own columns.
    const columns = new Map<number, DrawnEntry[]>();
    for (const entry of entries) {
      const left = Math.round(entry.left);
      columns.set(left, [...(columns.get(left) ?? []), entry]);
    }
    const widest = [...columns.values()].map((column) =>
      Math.max(...column.map((entry) => entry.labelWidth))
    );
    const start = Math.min(...entries.map((entry) => entry.left));
    const entriesEnd = Math.max(...entries.map((entry) => entry.right));
    // Everything in the row but the labels, which a new limit leaves as it is.
    const fixed = entriesEnd - start - widest.reduce((sum, w) => sum + w, 0);
    const budget = width - LEGEND_EDGE_MARGIN - start - fixed;
    const widths = [...columns.values()].map((column, i) =>
      column.some(cut) ? Infinity : (widest[i] ?? 0)
    );
    const limit = labelLimitForBudget(widths, budget);
    const fitted = overflows ? Math.max(LEGEND_MIN_LABEL_LIMIT, limit) : limit;
    if (overflows ? fitted < labelLimit : fitted >= labelLimit + LEGEND_MIN_GROWTH) {
      refit = refit === null ? fitted : Math.min(refit, fitted);
    }
  }
  return refit;
}

/** Channels that draw a legend of categories, one entry each. */
const LEGEND_CHANNELS = ['color', 'fill', 'stroke', 'shape', 'strokeDash'];

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

/**
 * How many entries a chart's category legend shows: the length of its
 * `scale.domain` if it sets one, or the distinct values of its field in the
 * inline data (`data.values`, or a named dataset). 0 when it can't tell:
 * the field is made by a transform, the data isn't inline, or the chart has
 * no category legend. With several legends, the largest.
 */
export function legendEntryCount(spec: Record<string, unknown>): number {
  const datasets = isRecord(spec.datasets) ? spec.datasets : {};
  const rowsOf = (data: unknown, inherited: unknown[] | null): unknown[] | null => {
    if (!isRecord(data)) {
      return inherited;
    }
    if (Array.isArray(data.values)) {
      return data.values;
    }
    if (typeof data.name === 'string' && Array.isArray(datasets[data.name])) {
      return datasets[data.name] as unknown[];
    }
    return null;
  };
  let most = 0;
  let unknown = false;
  const visit = (node: unknown, inherited: unknown[] | null) => {
    if (!isRecord(node)) {
      return;
    }
    const rows = rowsOf(node.data, inherited);
    if (isRecord(node.encoding)) {
      for (const channel of LEGEND_CHANNELS) {
        const def = node.encoding[channel];
        if (!isRecord(def) || typeof def.field !== 'string' || def.legend === null) {
          continue;
        }
        if (def.type === 'quantitative' || def.type === 'temporal') {
          continue;
        }
        const domain = isRecord(def.scale) ? def.scale.domain : undefined;
        if (Array.isArray(domain)) {
          most = Math.max(most, domain.length);
          continue;
        }
        const field = def.field;
        const values = (rows ?? []).filter(isRecord).filter((row) => field in row);
        if (values.length === 0) {
          unknown = true;
          continue;
        }
        most = Math.max(most, new Set(values.map((row) => JSON.stringify(row[field]))).size);
      }
    }
    for (const key of ['layer', 'hconcat', 'vconcat', 'concat']) {
      const children = node[key];
      if (Array.isArray(children)) {
        children.forEach((child) => visit(child, rows));
      }
    }
    if (isRecord(node.spec)) {
      visit(node.spec, rows);
    }
  };
  visit(spec, null);
  return unknown ? 0 : most;
}
