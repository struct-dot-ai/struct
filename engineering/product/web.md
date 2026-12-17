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
`/services/:serviceName`, `/dashboards`, `/dashboards/:dashboardId`, `/explore`, `/monitors`,
`/monitors/new`, `/monitors/:monitorId`, `/monitors/:monitorId/edit`, `/monitors/synthetics/new`,
`/monitors/synthetics/:checkId/edit`, `/observations`, `/observations/history`,
`/observations/:scopeId/:observationId`, `/scrape-endpoints` and `/scrape-endpoints/new`;
`/explore/spans` opens Explore. It sends no telemetry.

## WEB-1 — Sign-in checks the key with `/api/me` and keeps it in memory

The app accepts a key only when `GET /api/me` answers a JSON object with a string `user.id` and a
`permission` of `member`, `configure` or `admin`. The key stays in the page's memory: nothing writes
it to `localStorage`, `sessionStorage` or a cookie, so reloading or closing the page signs out.
Signing in keeps the address the page was opened at; `/` shows the home dashboard when one is set
and the key may read it, else goes on to `/services`. A key refused with
401 or 403 says `This key was not accepted. Check it and try again.`; a page or JSON without a user
says `The server at /api did not answer as a Struct server.`; no answer or a redirect says
`Could not reach the Struct server. Try again.` The sidebar names the user, else their email, else
what the key may do, never the user's id.

Verified by: [App.test.tsx](../../web/app/src/App.test.tsx)

## WEB-2 — Signing out cancels reads and forgets every answer

Each sign-in owns its query client and a signal for changes. Signing out aborts the signal,
cancels reads in flight, forgets their answers and drops the key. No query key contains the key,
and the next sign-in starts with a new client, so a late reply cannot fill its cache.

Verified by: [App.test.tsx](../../web/app/src/App.test.tsx)

## WEB-3 — Every request goes to `/api` on the page's own origin

Each request goes to `/api` plus the path with the key as `Authorization: Bearer`,
`credentials: 'omit'`, `cache: 'no-store'` and `redirect: 'error'`, so the key never follows a
redirect. An answer other than 2xx fails with the server's `detail`, else `detail.message`, else
`The server answered <status>.`

Verified by: [App.test.tsx](../../web/app/src/App.test.tsx)

## WEB-4 — Reads are not retried; stale answers are read again when a page mounts

Reads are not retried and are not refetched on focus or reconnect. A failed read waits for Try
again. Answers are fresh for 5 minutes, monitors and open firings for 30 seconds; a page that
mounts again reads stale answers again. The dashboards list is discarded when its page unmounts.
A dashboard reads its panels again at the auto refresh interval the person picks, an open version
history reads again when the page regains focus, and an SLO panel reads its burn monitors' health
again every minute.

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

## WEB-7 — Monitors and Observations follow the key's permission

Monitors, their history and their forms, and the Observation catalog, history and details read and
change through the same API routes the CLI uses, under the signed-in key. Controls the key may not
use are not offered, and a route the server refuses shows its message.

See [ObservationsPage.test.tsx](../../web/app/src/observations/ObservationsPage.test.tsx) for the
Observation pages.

Verified by: [Monitors.test.tsx](../../web/app/src/monitors/Monitors.test.tsx)

## WEB-8 — Dashboards: the shared list and viewer

**Dashboards** opens `/dashboards`, the Dashboards pages in `web/ui` that Struct's hosted app also
renders. The list reads `GET /api/dashboards` 25 at a time by cursor, with its search, folder and
access filters in the link, and pages with Next and Previous. A row opens its dashboard at
`/dashboards/:dashboardId`; its menu copies the link, changes access, sets the home dashboard and
deletes it. The viewer shows the dashboard's tabs, sections and panels over the time range and
variables in the link, with auto refresh, version history and restore, Edit in Explore, and
editing and arranging panels. Time charts mark monitor firings; deploy marks are not shown. An SLO
panel links to no SLO page. Folders, the home dashboard, access changes and deletion use routes
that need an `admin` key; a key the server refuses lists dashboards without folders or the home
mark, and a refused change shows the server's message. A list that fails before any rows were read
shows its error with Try again; a refresh that fails keeps the rows read.

See [App.test.tsx](../../web/app/src/App.test.tsx) for `/` and `/dashboards/:dashboardId`.

Verified by: [DashboardsPage.test.tsx](../../web/app/src/dashboards/DashboardsPage.test.tsx)

## WEB-9 — Explore: the shared Logs, Traces and Metrics tabs over the server's telemetry

**Explore** opens `/explore`, the Explore pages in `web/ui` that Struct's hosted app also renders:
the Logs, Traces and Metrics tabs, each with its query field. Logs has facets, patterns, live tail
and log detail; Traces has trace and span lists, facets, durations, the trace waterfall and span
detail; Metrics has the metric catalog, charts, breakdowns and each chart's menu. It reads
`POST /api/telemetry/query`, `GET /api/telemetry/describe`, `GET /api/telemetry/services` and
`POST /api/telemetry/metric-labels` under the signed-in key, and signing out cancels them. A link's
`q` opens its document in its tab and runs it; `/explore/spans` opens the Traces tab's spans of the
last hour. Recent runs stay in the page's memory. Saved queries are not offered. Add to dashboard
adds the query that ran as a panel; opened from a dashboard, Explore links back to it, and from a
panel it offers Update panel. A chart's Create monitor is offered to an `admin` key and opens the
new monitor form with the chart's condition. Monitors and Observations link into Explore.

See [App.test.tsx](../../web/app/src/App.test.tsx) and
[api.test.ts](../../web/app/src/explore/api.test.ts) for the app's routes and reads.

Verified by: [ExplorePage.test.tsx](../../web/ui/src/explore/ExplorePage.test.tsx)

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

## WEB-14 — Synthetic checks: the Monitors page's Synthetics tab and one form per check

`/monitors?tab=synthetics` lists `GET /api/synthetic-monitors`, read again every minute, with each
check's request, interval, last run, state and alert groups. Its last 24 hours are 48 half-hours
from one `POST /api/telemetry/query` of the least `synthetic.monitor.success` by
`resource.struct.synthetic.monitor_id`. Only the admin role may change checks; anyone else sees the
list and no changes. For a signed-in person with the admin role, **New check** opens
`/monitors/synthetics/new` and Edit opens `/monitors/synthetics/:checkId/edit`. Test sends
`POST /api/synthetic-monitors/test`, and Run and Run now send
`POST /api/synthetic-monitors/{monitor_id}/run`; neither stores a run. Save sends only the fields
that changed. A stored header's value is never shown, and sent back as `********` it keeps the
stored value. The form checks the URL's form and leaves where it points to the server, which may
allow networks of its own (`STRUCT_SYNTHETIC_ALLOWED_NETWORKS`). Turn off and Delete ask first and
name the alert they turn off or delete.

Verified by: [Synthetics.test.tsx](../../web/app/src/monitors/Synthetics.test.tsx)
