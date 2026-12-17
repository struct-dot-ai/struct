import type { DashboardV1, LayoutRow, Panel, PanelHeightPreset, Section } from './dashboard-v1';
import { heightPreset } from './dashboard-height';

/** A row as the viewer before the redesign reads it: panel ids, each with an optional `:N` share. */
export type LegacyRow = string[];
export type LegacySection = { title: string; collapsed?: boolean; layout: LegacyRow[] };
export type LegacyPanel = Panel & { height?: PanelHeightPreset };
export type LegacyDashboard = Omit<DashboardV1, 'layout' | 'sections' | 'tabs' | 'panels'> & {
  panels: Record<string, LegacyPanel>;
} & (
    | { layout: LegacyRow[]; sections?: never; tabs?: never }
    | { layout?: never; sections: LegacySection[]; tabs?: never }
  );

function legacyRows(rows: LayoutRow[]): LegacyRow[] {
  return rows.map((row) =>
    row.flatMap((cell) =>
      typeof cell === 'string'
        ? [cell]
        : cell.stack.map((id) => {
            // A share past the row's 12 cells (even one too large to be finite) draws as the whole row.
            const asked = cell.share ?? 1;
            const share = Math.min(Number.isFinite(asked) ? asked : 12, 12);
            return share > 1 ? `${id}:${share}` : id;
          })
    )
  );
}

function legacySection({ title, collapsed, layout }: Section): LegacySection {
  return collapsed === undefined
    ? { title, layout: legacyRows(layout) }
    : { title, collapsed, layout: legacyRows(layout) };
}

function usesStageOneForms(dashboard: DashboardV1) {
  const rows = (layout: LayoutRow[]) =>
    layout.some((row) => row.some((cell) => typeof cell !== 'string'));
  return (
    dashboard.tabs !== undefined ||
    (dashboard.layout !== undefined && rows(dashboard.layout)) ||
    (dashboard.sections ?? []).some(
      (section) => section.repeat !== undefined || rows(section.layout)
    ) ||
    Object.values(dashboard.panels).some((panel) => typeof panel.height === 'number')
  );
}

/**
 * Any valid document in the shape the viewer before the redesign understands. Tabs
 * become sections (a tab's own sections keep their titles; a tab with a plain layout becomes one
 * section named after the tab), a stack's panels become cells of its row in order (each with the
 * stack's share), a repeated section is shown once, and a height in units becomes the nearest of
 * `s`, `m` and `l`. A document without those forms comes back unchanged, as the same object.
 */
export function legacyLayout(dashboard: DashboardV1): LegacyDashboard {
  if (!usesStageOneForms(dashboard)) {
    return dashboard as LegacyDashboard;
  }
  const { layout, sections, tabs, panels, ...rest } = dashboard;
  const legacyPanels = Object.fromEntries(
    Object.entries(panels).map(([id, panel]): [string, LegacyPanel] => [
      id,
      typeof panel.height === 'number'
        ? { ...panel, height: heightPreset(panel.height) }
        : (panel as LegacyPanel),
    ])
  ) as Record<string, LegacyPanel>;
  if (tabs !== undefined) {
    return {
      ...rest,
      panels: legacyPanels,
      sections: tabs.flatMap((tab) =>
        tab.sections !== undefined
          ? tab.sections.map(legacySection)
          : [{ title: tab.title, layout: legacyRows(tab.layout) }]
      ),
    };
  }
  if (sections !== undefined) {
    return { ...rest, panels: legacyPanels, sections: sections.map(legacySection) };
  }
  return { ...rest, panels: legacyPanels, layout: legacyRows(layout) };
}
