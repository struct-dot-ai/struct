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
`/monitors/new`, `/monitors/:monitorId`, `/monitors/:monitorId/edit`, `/monitors/slos/new`,
`/monitors/slos/:sloId`, `/monitors/slos/:sloId/edit`, `/monitors/synthetics/new`,
`/monitors/synthetics/:checkId/edit`, `/observations`, `/observations/history`,
`/observations/:scopeId/:observationId`, `/members`, `/settings`, `/settings/scrape-endpoints/new`,
`/device`, `/join` and `/reset-password`; `/explore/spans` opens Explore, and `/scrape-endpoints`
and `/scrape-endpoints/new` open their Settings addresses. It sends no telemetry.

## WEB-1 — People sign in with an account; the administrator key only makes the first one

The app asks `GET /api/auth/state` first. While it answers `setupRequired: true`, the app offers
only first-time setup: the administrator key, a name, an email and a password make the first admin
through `POST /api/auth/setup`, which signs them in. The key goes with that one request and is kept
nowhere. Otherwise the app resumes the session its cookie names (`GET /api/auth/session`) or signs
in with an email and a password (`POST /api/auth/sign-in`). The app keeps only the session's CSRF
token, in the page's memory; nothing writes a key, password or token to `localStorage` or
`sessionStorage`. Signing in keeps the address the page was opened at; `/` shows the home
dashboard when one is set and the person may read it, else goes on to `/services`. A refused
sign-in shows the server's message; a page or JSON that is not Struct's says `The server at /api
did not answer as a Struct server.`; no answer or a redirect says `Could not reach the Struct
server. Try again.` The account menu names the person, else their email, never their id. Its
**Appearance** item picks Light, Dark or System, kept by this browser.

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
A dashboard reads its panels again at the auto refresh interval the person picks, an open version
history reads again when the page regains focus, and an SLO panel reads its burn monitors' health
again every minute.

Verified by: [ServicesPage.test.tsx](../../web/app/src/services/ServicesPage.test.tsx)

## WEB-5 — Services: the last hour, a 7-day inventory and at most 10 pages of open firings

The Services list opens on the last hour unless the link names a range. Its 7-day inventory reads
`GET /api/telemetry/services?since_seconds=604800`, returning up to the first 1,000 service names
alphabetically that sent traces, logs or metrics in the last 7 days. The service switcher and
loaded workspace search draw only from this capped 7-day inventory, so services beyond the first
1,000 names alphabetically may be omitted there. In addition to that inventory, the Services list
includes up to the 1,000 busiest services with trace traffic in the selected window, up to the first
1,000 alphabetical services in the selected signal-count response, and any service targeted by a
monitor. Each row and attention tile shows which signals the service sent and each signal's record
count from `GET /api/telemetry/services` for the selected relative range (1 minute to 30 days),
or for the last 7 days when the selected range is a fixed window or under 1 minute, naming the
window covered; reselecting a stale relative window refreshes its signal counts alongside traffic.
Because `GET /api/telemetry/services` reads from `now - since_seconds` onward—allowing trace and
log timestamps up to 1 day ahead for clock skew and applying no upper timestamp bound to metric
counts—and includes incomplete trace spans (`CaptureCompletion = 'incomplete'` and
single-contribution typed spans) while trace traffic (`Requests`, `Errors`, `p95`) excludes
incomplete spans, the Services page discloses the timestamp allowance beside the signal counts,
and services with only incomplete spans or no traces show dashes for requests, error rate and p95.
When a signal-count response is truncated, services retained only from traffic or monitors report
unavailable signal counts rather than claiming no records. Open firings are read 200 at a time until a page says
`hasMore: false` or 10 pages were read; a firing read twice is kept once, and a state whose firing
was not read says `time unknown`. A page that fails fails the list, and Try again reads every page
again from the first.

Verified by: [ServicesPage.test.tsx](../../web/app/src/services/ServicesPage.test.tsx)

## WEB-6 — One service: the selected range and the service's own history

A service opens at `/services/:serviceName` with the list's range. It reads the service's metrics
through `GET /api/telemetry/describe`, page by page, and stops on sign-out. **Open in Monitors**
carries the service name in `q`. A link never carries the key.

Verified by: [ServicePage.test.tsx](../../web/app/src/services/ServicePage.test.tsx)

## WEB-7 — Monitors and Observations follow the person's role

Monitors, their history and their forms, and the Observation catalog, history and details read and
change through the same API routes the CLI uses, as the signed-in person. Controls their role may
not use are not offered, and a route the server refuses shows its message. A person without the
admin role sees an existing monitor's form read only, saying `You can see monitors but not change
them.`, and the form reads no presets or notification groups for them; the new monitor form says
`Only an admin can set up monitors.`

Observation history and **Added by** name the person who made a change and how (`Ada Example via
web`), with names from `GET /api/members`, which any signed-in person may read, and only when a
person is there to name. Someone who gave no name, or whose name can't be read, shows as
`Workspace member`, never by email.

A change no person made says what made it: `API key`, `Workspace key`, `Struct agent`,
`Struct staff`, or `Credential` for a key recorded in an older format. The channel follows where it
is known (`via web`, `via CLI`, `via API`, `via MCP`, `via agent` or `via admin`), except after
`API key`. After the channel, a change made through an OAuth client ends with the name that client
gave itself, as in `Ada Example via MCP (Editor)`; the name is only shown and decides nothing. An
Observation that Struct agent added has a mark beside its title, `Added by Struct Agent`. A change
with no recorded actor, or of a kind these pages do not know, shows `Unknown actor` in History and
`–` under **Added by**. This server records people and API keys; it shows the other kinds as they
were stored.

See [ObservationsPage.test.tsx](../../web/app/src/observations/ObservationsPage.test.tsx) for the
Observation pages, and [FeatureRoutes.test.tsx](../../web/app/src/FeatureRoutes.test.tsx) for the
read of the members they share with the Members page.

Verified by: [Monitors.test.tsx](../../web/app/src/monitors/Monitors.test.tsx)

## WEB-8 — Dashboards: the shared list and viewer

**Dashboards** opens `/dashboards`, the Dashboards pages in `web/ui` that Struct's hosted app also
renders. The list reads `GET /api/dashboards` 25 at a time by cursor, with its search, folder and
access filters in the link, and pages with Next and Previous. A row opens its dashboard at
`/dashboards/:dashboardId`; its menu copies the link, changes access, sets the home dashboard and
deletes it. The viewer shows the dashboard's tabs, sections and panels over the time range and
variables in the link, with auto refresh, version history and restore, Edit in Explore, and
editing and arranging panels. Time charts mark monitor firings; deploy marks are not shown. An SLO
panel links to its SLO page (WEB-15). Folders, the home dashboard, access changes and deletion use routes
that need the admin role; a person the server refuses lists dashboards without folders or the
home mark, and a refused change shows the server's message. A list that fails before any rows
were read shows its error with Try again; a refresh that fails keeps the rows read.

See [App.test.tsx](../../web/app/src/App.test.tsx) for `/` and `/dashboards/:dashboardId`.

Verified by: [DashboardsPage.test.tsx](../../web/app/src/dashboards/DashboardsPage.test.tsx)

## WEB-9 — Explore: the shared Logs, Traces and Metrics tabs over the server's telemetry

**Explore** opens `/explore`, the Explore pages in `web/ui` that Struct's hosted app also renders:
the Logs, Traces and Metrics tabs, each with its query field. Logs has facets, patterns, live tail
and log detail; Traces has trace and span lists, facets, durations, the trace waterfall and span
detail; Metrics has the metric catalog, charts, breakdowns and each chart's menu. It reads
`POST /api/telemetry/query`, `GET /api/telemetry/describe`, `GET /api/telemetry/services` and
`POST /api/telemetry/metric-labels` as the signed-in person, and signing out cancels them. A link's
`q` opens its document in its tab and runs it; `/explore/spans` opens the Traces tab's spans of the
last hour. Recent runs stay in the page's memory. The Saved menu saves the query in the field under
a name, private or shared with the team, saves changes to the person's own open query, deletes it,
and lists the tab's saved queries the person can see, their own and the team's
([SAVED-QUERY-1](saved-queries.md)). It reads and writes `/api/explore/saved-queries` with the
session's CSRF header. Add to dashboard
adds the query that ran as a panel; opened from a dashboard, Explore links back to it, and from a
panel it offers Update panel. A chart's Create monitor is offered to a person with the admin role
and opens the new monitor form with the chart's condition. Monitors and Observations link into
Explore.

See [App.test.tsx](../../web/app/src/App.test.tsx) and
[api.test.ts](../../web/app/src/explore/api.test.ts) for the app's routes and reads, and
[ExplorePage.test.tsx](../../web/app/src/explore/ExplorePage.test.tsx) for the Saved menu over them.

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

## WEB-13 — Settings → Ingestion: scrape endpoints, admin role only, tested before they are added

For a signed-in person with the admin role, the Settings gear in the sidebar's foot opens
`/settings`, laid out as Struct's hosted Settings: tabs over a reading column, the open tab in the
link's `?tab=`. Its Ingestion tab (`/settings?tab=ingestion`, which a link naming no tab also
opens) holds the Scrape endpoints card from the shared `web/ui` ingestion pages, which the hosted
app renders too. The card lists the endpoints from `GET /api/metric-scrape-endpoints`, read again
every minute, each with its preset,
its last scrape and its state (Off, No scrape yet, Failing with the last error, or OK with its
sample count). An endpoint's name is the `service.name` of everything it scrapes, so each name links
to `/services/:serviceName`. Turn on and Turn off send `PATCH` with `enabled`; Remove asks first,
then sends `DELETE`. **Add endpoint** opens `/settings/scrape-endpoints/new`, which reads the
presets, asks only for what the chosen preset needs, and sends
`POST /api/metric-scrape-endpoints/test` before `POST /api/metric-scrape-endpoints`: an endpoint
whose test scrape failed is not added. A password or token goes only in those two requests and is
never shown again. Other roles see no Settings gear; `/settings` and its add page tell them that
only an admin can manage ingestion, and read nothing.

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

## WEB-15 — SLOs: the shared list, page and form

The Monitors page's **SLOs** tab, between Monitors and Synthetics, and `/monitors/slos/:sloId`,
`/monitors/slos/new` and `/monitors/slos/:sloId/edit` are the SLO pages in `web/ui` that Struct's
hosted app also renders. They read `GET /api/slos`, `GET /api/slos/:sloId` and the burn monitors'
health from `GET /api/monitors/`; the form also reads `GET /api/telemetry/services` and previews
with `POST /api/slos/preview`. A person with the admin role may make, change, turn off, delete and
silence an SLO with `POST /api/slos`, `PATCH` and `DELETE /api/slos/:sloId` and the burn monitors'
silence routes. Anyone else reads SLOs, and an SLO's page says how many groups its alerts send to
instead of naming them. The new monitor form's **SLO** choice opens the SLO form.

Verified by: [Slos.test.tsx](../../web/app/src/slos/Slos.test.tsx)

## WEB-16 — The sign-in showcase plays once and holds its 10.5 s frame

The sign-in pages' observability showcase shows from 1024 px wide. With motion allowed it plays
from 0 to 10.5 s, then stops and holds that frame: the `events/s` dot stops pulsing and no more
animation frames are requested. With reduced motion it shows only that 10.5 s frame. Once normal
playback finishes, the showcase holds that frame for the rest of the mount, even if reduced motion
is turned on and off again. Allowing motion before normal playback has finished, including after
mounting with reduced motion, plays it from 0. Hover on the chart shows the time and rate under
the pointer during playback, on the held frame and with reduced motion. Narrowing the window below
1024 px unmounts the showcase and cancels its pending frame; widening it again mounts it, and it
plays again from 0.

Verified by: [auth.test.tsx](../../web/ui/src/auth/auth.test.tsx)
