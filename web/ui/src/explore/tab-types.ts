import type { ComponentType } from 'react';
import type { ExploreDashboards } from './source';
import type { ExploreDraft } from './useExploreDraft';

export type { ExploreDashboards } from './source';

/**
 * What a tab's body receives: its own draft and run. A body is mounted the first time
 * its tab opens and stays mounted, hidden, while another tab is open (`draft.active` is false),
 * so its companion reads and open panels survive a tab switch without a read.
 */
export type ExploreTabProps = { draft: ExploreDraft; dashboards?: ExploreDashboards };
export type ExploreTabBody = ComponentType<ExploreTabProps>;
