import { AddEndpointPage, ScrapeEndpoints } from 'struct-web-ui/ingestion';
import { SettingsShell, useSettingsTab } from 'struct-web-ui/settings';
import { Scrapes } from '../scrape/source';
import { useSession } from '../session';
import { PageState } from '../states';

const TABS = ['ingestion'] as const;
const ADMIN_ONLY = 'Only an admin can manage ingestion.';

/**
 * Settings, as the hosted app lays it out: tabs over a reading column. Its one tab, Ingestion,
 * holds the endpoints Struct scrapes, which only the admin role may change.
 */
export function SettingsPage() {
  const { me } = useSession();
  const [tab, setTab] = useSettingsTab(TABS);
  if (me.permission !== 'admin') {
    return <PageState title={ADMIN_ONLY} />;
  }
  return (
    <SettingsShell
      value={tab}
      onValueChange={setTab}
      tabs={[
        {
          id: 'ingestion',
          label: 'Ingestion',
          content: (
            <Scrapes>
              <ScrapeEndpoints />
            </Scrapes>
          ),
        },
      ]}
    />
  );
}

/** Settings' page that adds one scrape endpoint, the admin role's only. */
export function AddScrapeEndpointPage() {
  const { me } = useSession();
  if (me.permission !== 'admin') {
    return <PageState title={ADMIN_ONLY} />;
  }
  return (
    <Scrapes>
      <AddEndpointPage />
    </Scrapes>
  );
}
