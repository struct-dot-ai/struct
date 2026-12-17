import type { ReactNode } from 'react';
import { MoreMenu, MoreMenuItem } from '../redesign/MoreMenu';
import { PageHeader } from '../redesign/PageHeader';
import { PageTabs } from '../redesign/PageTabs';
import { useExplore } from './source';
import type { ExploreDocument, ExploreLink } from '../telemetry/explore-document';
import { EXPLORE_TAB_IDS, EXPLORE_TABS, type ExploreTabId } from './explore-tabs';
import { LogsTab } from './logs/LogsTab';
import { MetricsTab } from './metrics/MetricsTab';
import { isRunShortcut } from './query-input';
import { TracesTab } from './traces/TracesTab';
import { useExploreDraft } from './useExploreDraft';
import type { ExploreDashboards, ExploreTabBody } from './tab-types';

/** Each tab's body; a lane that rebuilds a tab replaces its file, keeping `ExploreTabProps`. */
const TAB_BODIES: Record<ExploreTabId, ExploreTabBody> = {
  logs: LogsTab,
  traces: TracesTab,
  metrics: MetricsTab,
};

export type ExplorePageProps = {
  initial: ExploreLink;
  /**
   * Actions on what the open tab last ran (null before it ran), such as Add to dashboard. A tab
   * with a chart menu (Metrics) carries its own, so the header gets the open tab too.
   */
  actions?: (ran: ExploreDocument | null, tab: ExploreTabId) => ReactNode;
  /** Where a chart's menu adds a panel, when the app has Dashboards. */
  dashboards?: ExploreDashboards;
};

/**
 * Explore: the title, the tabs Logs, Traces and Metrics, and the More menu, then the
 * open tab. Each tab keeps its own draft and run; ⌘↵ (Ctrl↵) runs the open tab's draft.
 */
export function ExplorePage({ initial, actions, dashboards }: ExplorePageProps) {
  const { read, api } = useExplore();
  const drafts = useExploreDraft({ initial, readWorkspace: read, api });
  const { open } = drafts;
  return (
    <div
      className="flex min-w-0 flex-col px-4 pb-12 md:px-8"
      onKeyDownCapture={(event) => {
        if (isRunShortcut(event)) {
          event.preventDefault();
          event.stopPropagation();
          open.run();
        }
      }}
    >
      <PageHeader
        title="Explore"
        actions={
          <>
            {actions?.(open.current?.document ?? null, drafts.tab)}
            <MoreMenu>
              <MoreMenuItem
                disabled={!open.runnable || open.retryIn > 0}
                onSelect={() => open.run()}
              >
                Refresh
              </MoreMenuItem>
              <MoreMenuItem disabled={!open.text} onSelect={() => void open.copyLink()}>
                Copy link
              </MoreMenuItem>
              {/* A lane adds a page-wide item here, as its own component taking `open`. */}
            </MoreMenu>
          </>
        }
        tabs={
          <PageTabs
            tabs={EXPLORE_TABS}
            value={drafts.tab}
            onChange={drafts.chooseTab}
            label="Explore"
          />
        }
      />
      {EXPLORE_TAB_IDS.map((id) => {
        const view = drafts.views[id];
        if (!view) {
          return null;
        }
        const Body = TAB_BODIES[id];
        return (
          <section
            key={id}
            hidden={id !== drafts.tab}
            aria-label={EXPLORE_TABS.find((tab) => tab.id === id)?.label}
            className="flex min-w-0 flex-col gap-3"
          >
            <Body draft={view} dashboards={dashboards} />
          </section>
        );
      })}
    </div>
  );
}
