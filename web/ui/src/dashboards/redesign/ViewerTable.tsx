import type { ComponentProps } from 'react';
import { DashboardTablePanel } from '../DashboardTablePanel';
import { useDashboardInteraction, usePanelViewKey } from './DashboardInteractionContext';

/**
 * A table panel on the dashboard: a header sorts the rows the panel holds by its
 * column, and again the other way. The sort is the page's view state, kept per panel, so it stays
 * through full screen and a refresh; it never reads again.
 */
export function ViewerTable(props: ComponentProps<typeof DashboardTablePanel>) {
  const viewKey = usePanelViewKey() || props.scope.panel || props.title;
  const { sorts, sort } = useDashboardInteraction();
  return (
    <DashboardTablePanel
      {...props}
      sort={sorts[viewKey] ?? null}
      onSort={(next) => sort(viewKey, next)}
    />
  );
}
