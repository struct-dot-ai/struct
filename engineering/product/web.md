---
covers:
  - web/**
  - docs/self-hosting/quick-start.md
---
# The web app

The web app in `web/` is a single-page app for one Struct server: `web/ui` holds the pages and
`web/app` signs in, routes and reads the server's API. The server serves its build on `STRUCT_PORT`
([SERVER-9](server.md)); `pnpm dev` and `pnpm preview` in `web/app` serve it on `127.0.0.1` and
proxy `/api` to `STRUCT_API_URL`, or to `http://127.0.0.1:8080`. Its pages are `/services`,
`/services/:serviceName`, `/dashboards`, `/explore`, `/monitors`, `/monitors/new`,
`/monitors/:monitorId`, `/monitors/:monitorId/edit`, `/observations`, `/observations/history`,
`/observations/:scopeId/:observationId`, `/members`, `/device`, `/join`, `/reset-password`,
`/scrape-endpoints` and `/scrape-endpoints/new`; `/explore/spans` opens Explore. It has no dashboard
viewer and sends no telemetry.

## WEB-1 — People sign in with an account; the administrator key only makes the first one

The app asks `GET /api/auth/state` first. While it answers `setupRequired: true`, the app offers
only first-time setup: the administrator key, a name, an email and a password make the first admin
through `POST /api/auth/setup`, which signs them in. The key goes with that one request and is kept
nowhere. Otherwise the app resumes the session its cookie names (`GET /api/auth/session`) or signs
in with an email and a password (`POST /api/auth/sign-in`). The app keeps only the session's CSRF
token, in the page's memory; nothing writes a key, password or token to `localStorage` or
`sessionStorage`. Signing in keeps the address the page was opened at; `/` goes on to `/services`.
A refused sign-in shows the server's message; a page or JSON that is not Struct's says
`The server at /api did not answer as a Struct server.`; no answer or a redirect says
`Could not reach the Struct server. Try again.` The account menu names the person, else their
email, never their id.

Verified by: [App.test.tsx](../../web/app/src/App.test.tsx)

## WEB-2 — Signing out cancels reads and forgets every answer

Each sign-in owns its query client and a signal for changes. Signing out ends the session
with `POST /api/auth/sign-out`, aborts the signal, cancels reads in flight, forgets their answers
and drops the CSRF token. A read answered 401 signs the page out the same way. No query key
contains a token, and the next sign-in starts with a new client, so a late reply cannot fill its
cache.

Verified by: [App.test.tsx](../../web/app/src/App.test.tsx)

## WEB-3 — Every request goes to `/api` on the page's own origin

Each request goes to `/api` plus the path with `credentials: 'same-origin'`,
`cache: 'no-store'` and `redirect: 'error'`, so the session never follows a redirect. A request
other than GET or HEAD carries the session's CSRF token in `x-struct-csrf`. Only first-time setup
sends `Authorization`. An answer other than 2xx fails with the server's `detail`, else
`detail.message`, else `The server answered <status>.`

Verified by: [App.test.tsx](../../web/app/src/App.test.tsx)

## WEB-4 — Reads are not retried; stale answers are read again when a page mounts

Reads are not retried and are not refetched on focus or reconnect. A failed read waits for Try
again. Answers are fresh for 5 minutes, monitors and open firings for 30 seconds; a page that
mounts again reads stale answers again. The dashboards list is discarded when its page unmounts.

Verified by: [ServicesPage.test.tsx](../../web/app/src/services/ServicesPage.test.tsx)

## WEB-5 — Services: the last hour, a 7-day inventory and at most 10 pages of open firings

The Services list opens on the last hour unless the link names a range. It lists every service in
the 7-day inventory, with traffic in the window, or targeted by a monitor. Open firings are read
200 at a time until a page says `hasMore: false` or 10 pages were read; a firing read twice is kept
once, and a state whose firing was not read says `time unknown`. A page that fails fails the list,
and Try again reads every page again from the first.

Verified by: [ServicesPage.test.tsx](../../web/app/src/services/ServicesPage.test.tsx)

## WEB-6 — One service: the selected range and the service's own history

A service opens at `/services/:serviceName` with the list's range. It reads the service's metrics
through `GET /api/telemetry/describe`, page by page, and stops on sign-out. **Open in Monitors**
carries the service name in `q`. A link never carries the key.

Verified by: [ServicePage.test.tsx](../../web/app/src/services/ServicePage.test.tsx)

## WEB-7 — Monitors and Observations follow the person's role

Monitors, their history and their forms, and the Observation catalog, history and details read and
change through the same API routes the CLI uses, as the signed-in person. Controls their role may
not use are not offered, and a route the server refuses shows its message.

See [ObservationsPage.test.tsx](../../web/app/src/observations/ObservationsPage.test.tsx) for the
Observation pages.

Verified by: [Monitors.test.tsx](../../web/app/src/monitors/Monitors.test.tsx)

## WEB-8 — Dashboards: 25 at a time by cursor, and no viewer

The Dashboards list reads `GET /api/dashboards?limit=25`, then the next page by its `nextCursor` on
Show more. A whole-list refresh that fails replaces the rows with the error; a later page that fails
keeps the rows read and offers Try again for that page. A 501 says
`This server does not list dashboards yet`. A row opens nothing: there is no viewer yet.

Verified by: [DashboardsPage.test.tsx](../../web/app/src/dashboards/DashboardsPage.test.tsx)

## WEB-9 — Explore: the shared Logs, Traces and Metrics tabs over the server's telemetry

**Explore** opens `/explore`, the Explore pages in `web/ui` that Struct's hosted app also renders:
the Logs, Traces and Metrics tabs, each with its query field. Logs has facets, patterns, live tail
and log detail; Traces has trace and span lists, facets, durations, the trace waterfall and span
detail; Metrics has the metric catalog, charts, breakdowns and each chart's menu. It reads
`POST /api/telemetry/query`, `GET /api/telemetry/describe`, `GET /api/telemetry/services` and
`POST /api/telemetry/metric-labels` as the signed-in person, and signing out cancels them. A link's
`q` opens its document in its tab and runs it; `/explore/spans` opens the Traces tab's spans of the
last hour. Recent runs stay in the page's memory. Saved queries and Add to dashboard are not
offered. A chart's Create monitor is offered to a person with the admin role and opens the new
monitor form with the chart's condition. Monitors and Observations link into Explore.

See [App.test.tsx](../../web/app/src/App.test.tsx) and
[api.test.ts](../../web/app/src/explore/api.test.ts) for the app's routes and reads.

Verified by: [ExplorePage.test.tsx](../../web/ui/src/explore/ExplorePage.test.tsx)

## WEB-10 — Members: admins invite, change roles and remove; members only see the list

`/members` lists everyone from `GET /api/members`. An admin also sees pending invitations and can
invite by email and role, copy the one-time link once, revoke an invitation, change a role, make a
password reset link and remove a person after confirming. The page offers no change to your own
membership, and shows the server's `last_admin` and `self_change` messages as they come.

Verified by: [Accounts.test.tsx](../../web/app/src/accounts/Accounts.test.tsx)

## WEB-11 — A device code is approved only by a person who confirms it

`/device` takes the code the CLI shows, or reads it from `?user_code=` and then removes it from the
address bar. It shows what asked for the code (`POST /api/oauth/device/verify`), and approves or
denies it for the signed-in person only after they press Approve or Deny
(`POST /api/oauth/device/approve`). A person not signed in signs in first and comes back to the
code.

Verified by: [Accounts.test.tsx](../../web/app/src/accounts/Accounts.test.tsx)

## WEB-12 — An invitation or reset link's token never leaves the page except to accept it

`/join#token=…` and `/reset-password#token=…` read the token from the fragment, remove it from the
address bar, and send it only to `POST /api/auth/links/accept` with the chosen name and password.
Accepting signs the person in.

Verified by: [Accounts.test.tsx](../../web/app/src/accounts/Accounts.test.tsx)

## WEB-13 — Scrape endpoints: admin role only, and tested before they are added

For a signed-in person with the admin role, the sidebar's Setup group opens `/scrape-endpoints`: the
endpoints from `GET /api/metric-scrape-endpoints`, read again every minute, each with its preset,
its last scrape and its state (Off, No scrape yet, Failing with the last error, or OK with its
sample count). An endpoint's name is the `service.name` of everything it scrapes, so each name links
to `/services/:serviceName`. Turn on and Turn off send `PATCH` with `enabled`; Remove asks first,
then sends `DELETE`. **Add endpoint** opens `/scrape-endpoints/new`, which reads the presets, asks
only for what the chosen preset needs, and sends `POST /api/metric-scrape-endpoints/test` before
`POST /api/metric-scrape-endpoints`: an endpoint whose test scrape failed is not added. A password
or token goes only in those two requests and is never shown again.

Verified by: [ScrapeEndpointsPage.test.tsx](../../web/app/src/scrape/ScrapeEndpointsPage.test.tsx)
