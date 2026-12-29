import { useSearchParams } from 'react-router-dom';
import { AddEndpointPage, ScrapeEndpoints } from 'struct-web-ui/ingestion';
import { ApiKeys } from 'struct-web-ui/keys';
import { SettingsShell, useSettingsTab, type SettingsTab } from 'struct-web-ui/settings';
import { Keys } from '../keys/source';
import { Scrapes } from '../scrape/source';
import { useSession } from '../session';
import { PageState } from '../states';
import { AccountTab } from './AccountTab';

const INGESTION_REFUSAL = 'Only an admin can manage ingestion.';

const ACCOUNT: SettingsTab = { id: 'account', label: 'Account', content: <AccountTab /> };
/** The admin role's tabs, each with what a link to it tells anyone else. */
const ADMIN_TABS: Array<SettingsTab & { refusal: string }> = [
  {
    id: 'api-keys',
    label: 'API Keys',
    refusal: 'Only an admin can manage API keys.',
    content: (
      <Keys>
        <ApiKeys />
      </Keys>
    ),
  },
  {
    id: 'ingestion',
    label: 'Ingestion',
    refusal: INGESTION_REFUSAL,
    content: (
      <Scrapes>
        <ScrapeEndpoints />
      </Scrapes>
    ),
  },
];

/**
 * Settings, as the hosted app lays it out: tabs over a reading column. Account is everyone's; API
 * Keys and Ingestion are the admin role's, and a link to one tells anyone else why it is not shown.
 */
export function SettingsPage() {
  const { me } = useSession();
  const [searchParams] = useSearchParams();
  const isAdmin = me.permission === 'admin';
  const tabs = isAdmin ? [ACCOUNT, ...ADMIN_TABS] : [ACCOUNT];
  const [tab, setTab] = useSettingsTab(tabs.map(({ id }) => id));
  const refused = isAdmin
    ? undefined
    : ADMIN_TABS.find(({ id }) => id === searchParams.get('tab'))?.refusal;
  if (refused) {
    return <PageState title={refused} />;
  }
  return <SettingsShell value={tab} onValueChange={setTab} tabs={tabs} />;
}

/** Settings' page that adds one scrape endpoint, the admin role's only. */
export function AddScrapeEndpointPage() {
  const { me } = useSession();
  if (me.permission !== 'admin') {
    return <PageState title={INGESTION_REFUSAL} />;
  }
  return (
    <Scrapes>
      <AddEndpointPage />
    </Scrapes>
  );
}
