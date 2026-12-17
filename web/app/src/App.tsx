import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { useState } from 'react';
import { BrowserRouter, Route, Routes } from 'react-router-dom';
import { DashboardPage, DashboardsPage, HomePage } from './dashboards/DashboardsPage';
import { ExplorePage, RecentSpansRedirect } from './explore/ExplorePage';
import { toast } from 'sonner';
import { MonitorFormPage } from './monitors/form';
import { MonitorPage, MonitorsPage, SyntheticPage } from './monitors';
import {
  ObservationHistory,
  ObservationPage,
  ObservationsListPage,
} from './observations/ObservationsPage';
import { AddEndpointPage } from './scrape/AddEndpointPage';
import { ScrapeEndpointsPage } from './scrape/ScrapeEndpointsPage';
import { ServicesPage, ServicePage } from './services/ServicesPage';
import { SessionContext, type Session } from './session';
import { Shell } from './Shell';
import { SignIn } from './SignIn';
import { PageState } from './states';

/** Every read is tried once and read again only when asked: not on focus, not on reconnecting. */
function newQueryClient() {
  return new QueryClient({
    defaultOptions: {
      queries: {
        retry: false,
        refetchOnWindowFocus: false,
        refetchOnReconnect: false,
        staleTime: 5 * 60 * 1000,
      },
    },
  });
}

/**
 * The app. A key signs in and stays in this page's memory: nothing is written to storage or to a
 * cookie, so reloading or closing the page signs out. Signing out forgets every answer read.
 */
export function App() {
  const [session, setSession] = useState<Session | null>(null);

  if (!session) {
    return <SignIn onSignedIn={setSession} />;
  }

  return <SignedInApp session={session} onSignOut={() => setSession(null)} />;
}

function SignedInApp({ session, onSignOut }: { session: Session; onSignOut: () => void }) {
  const [queryClient] = useState(newQueryClient);
  const [requests] = useState(() => new AbortController());

  const signOut = () => {
    requests.abort();
    toast.dismiss();
    queryClient.clear();
    onSignOut();
    if (window.location.search || window.history.state?.usr) {
      window.history.replaceState(null, '', window.location.pathname);
    }
  };

  return (
    <SessionContext value={{ ...session, signal: requests.signal, signOut }}>
      <QueryClientProvider client={queryClient}>
        <BrowserRouter>
          <Routes>
            <Route element={<Shell />}>
              <Route index element={<HomePage />} />
              <Route path="services" element={<ServicesPage />} />
              <Route path="services/:serviceName" element={<ServicePage />} />
              <Route path="dashboards" element={<DashboardsPage />} />
              <Route path="dashboards/:dashboardId" element={<DashboardPage />} />
              <Route path="explore" element={<ExplorePage />} />
              <Route path="explore/spans" element={<RecentSpansRedirect />} />
              <Route path="monitors" element={<MonitorsPage />} />
              <Route path="monitors/new" element={<MonitorFormPage />} />
              <Route path="monitors/synthetics/new" element={<SyntheticPage />} />
              <Route path="monitors/synthetics/:checkId/edit" element={<SyntheticPage />} />
              <Route path="monitors/:monitorId/edit" element={<MonitorFormPage />} />
              <Route path="monitors/:monitorId" element={<MonitorPage />} />
              <Route path="observations" element={<ObservationsListPage />} />
              <Route path="observations/history" element={<ObservationHistory />} />
              <Route path="observations/:scopeId/:observationId" element={<ObservationPage />} />
              <Route path="scrape-endpoints" element={<ScrapeEndpointsPage />} />
              <Route path="scrape-endpoints/new" element={<AddEndpointPage />} />
              <Route path="*" element={<PageState title="There is no page here" />} />
            </Route>
          </Routes>
        </BrowserRouter>
      </QueryClientProvider>
    </SessionContext>
  );
}
