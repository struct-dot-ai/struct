import { MutationCache, QueryCache, QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { useEffect, useRef, useState } from 'react';
import { BrowserRouter, Navigate, Route, Routes } from 'react-router-dom';
import { toast } from 'sonner';
import { AuthLayout } from 'struct-web-ui/auth';
import { DevicePage } from './accounts/DevicePage';
import { LinkPage } from './accounts/LinkPage';
import { captureDeviceCode } from './accounts/deviceCode';
import { captureLinkToken, linkKindOf } from './accounts/linkToken';
import { MembersPage } from './accounts/MembersPage';
import { readSession, readSetupRequired, signOut as endSession } from './accounts/api';
import { SetupPage, SignInPage } from './accounts/SignIn';
import { problemText } from './accounts/problems';
import { ApiError, readMe } from './api';
import { DashboardPage, DashboardsPage, HomePage } from './dashboards/DashboardsPage';
import { ExplorePage, RecentSpansRedirect } from './explore/ExplorePage';
import { MonitorFormPage } from './monitors/form';
import { MonitorPage, MonitorsPage, SyntheticPage } from './monitors';
import { SloFormPage, SloPage } from './slos';
import {
  ObservationHistory,
  ObservationPage,
  ObservationsListPage,
} from './observations/ObservationsPage';
import { ADD_SCRAPE_HREF, SCRAPE_HREF } from './scrape/source';
import { ServicesPage, ServicePage } from './services/ServicesPage';
import { SessionContext, type Session } from './session';
import { AddScrapeEndpointPage, SettingsPage } from './settings/SettingsPage';
import { Shell } from './Shell';
import { PageState } from './states';

/** Every read is tried once and read again only when asked: not on focus, not on reconnecting. */
function newQueryClient(onSessionEnded: (error: unknown) => void) {
  return new QueryClient({
    queryCache: new QueryCache({ onError: onSessionEnded }),
    mutationCache: new MutationCache({ onError: onSessionEnded }),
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

type Start =
  | { kind: 'checking' }
  | { kind: 'failed'; problem: string }
  | { kind: 'setup' }
  | { kind: 'signIn' }
  | { kind: 'signedIn'; session: Session };

/**
 * The app. It resumes the session the browser's cookie names, else offers sign-in with an email and
 * a password, or first-time setup while the server has no account yet. Only the session's CSRF
 * token is kept, in this page's memory. Invitation and reset links open their own page first.
 */
export function App() {
  const [start, setStart] = useState<Start>({ kind: 'checking' });
  const [attempt, setAttempt] = useState(0);
  const [link, setLink] = useState(() => {
    captureLinkToken();
    captureDeviceCode();
    return linkKindOf(window.location.pathname);
  });

  useEffect(() => {
    if (link) return;
    const controller = new AbortController();
    const { signal } = controller;
    void (async () => {
      try {
        const answer = await readSession(signal);
        if (answer) {
          const me = await readMe(answer.csrfToken, signal);
          setStart({ kind: 'signedIn', session: { csrf: answer.csrfToken, me } });
          return;
        }
        setStart({ kind: (await readSetupRequired(signal)) ? 'setup' : 'signIn' });
      } catch (error) {
        if (!signal.aborted) setStart({ kind: 'failed', problem: problemText(error) });
      }
    })();
    return () => controller.abort();
  }, [attempt, link]);

  const signedIn = (session: Session) => setStart({ kind: 'signedIn', session });

  if (link) {
    return (
      <LinkPage
        kind={link}
        onSignedIn={(session) => {
          window.history.replaceState(null, '', '/');
          setLink(null);
          signedIn(session);
        }}
      />
    );
  }
  switch (start.kind) {
    case 'checking':
      return (
        <AuthLayout>
          <PageState title="Loading" busy />
        </AuthLayout>
      );
    case 'failed':
      return (
        <AuthLayout>
          <PageState
            title={start.problem}
            action={
              <button
                type="button"
                onClick={() => {
                  setStart({ kind: 'checking' });
                  setAttempt((was) => was + 1);
                }}
                className="text-ink cursor-pointer border-0 bg-transparent text-[13px] underline"
              >
                Try again
              </button>
            }
          />
        </AuthLayout>
      );
    case 'setup':
      return <SetupPage onSignedIn={signedIn} />;
    case 'signIn':
      return <SignInPage onSignedIn={signedIn} />;
    case 'signedIn':
      return (
        <SignedInApp
          key={start.session.csrf}
          session={start.session}
          onSignOut={() => setStart({ kind: 'signIn' })}
        />
      );
  }
}

function SignedInApp({ session, onSignOut }: { session: Session; onSignOut: () => void }) {
  const [requests] = useState(() => new AbortController());
  const signedOut = useRef(false);
  const signOutRef = useRef<() => void>(() => undefined);
  const [queryClient] = useState(() =>
    newQueryClient((error) => {
      if (error instanceof ApiError && error.status === 401) signOutRef.current();
    })
  );

  const signOut = () => {
    if (signedOut.current) return;
    signedOut.current = true;
    requests.abort();
    toast.dismiss();
    queryClient.clear();
    void endSession(session.csrf).catch(() => undefined);
    onSignOut();
    if (window.location.search || window.history.state?.usr) {
      window.history.replaceState(null, '', window.location.pathname);
    }
  };
  signOutRef.current = signOut;

  return (
    <SessionContext value={{ ...session, signal: requests.signal, signOut }}>
      <QueryClientProvider client={queryClient}>
        <BrowserRouter>
          <Routes>
            <Route path="device" element={<DevicePage />} />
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
              <Route path="monitors/slos/new" element={<SloFormPage />} />
              <Route path="monitors/slos/:sloId/edit" element={<SloFormPage />} />
              <Route path="monitors/slos/:sloId" element={<SloPage />} />
              <Route path="monitors/synthetics/new" element={<SyntheticPage />} />
              <Route path="monitors/synthetics/:checkId/edit" element={<SyntheticPage />} />
              <Route path="monitors/:monitorId/edit" element={<MonitorFormPage />} />
              <Route path="monitors/:monitorId" element={<MonitorPage />} />
              <Route path="observations" element={<ObservationsListPage />} />
              <Route path="observations/history" element={<ObservationHistory />} />
              <Route path="observations/:scopeId/:observationId" element={<ObservationPage />} />
              <Route path="members" element={<MembersPage />} />
              <Route path="settings" element={<SettingsPage />} />
              <Route path="settings/scrape-endpoints/new" element={<AddScrapeEndpointPage />} />
              <Route path="scrape-endpoints" element={<Navigate to={SCRAPE_HREF} replace />} />
              <Route
                path="scrape-endpoints/new"
                element={<Navigate to={ADD_SCRAPE_HREF} replace />}
              />
              <Route path="*" element={<PageState title="There is no page here" />} />
            </Route>
          </Routes>
        </BrowserRouter>
      </QueryClientProvider>
    </SessionContext>
  );
}
