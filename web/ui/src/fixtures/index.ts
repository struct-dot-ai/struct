import type { DashboardRowSource } from '../dashboards/format';

/**
 * Made-up answers of the open API, for tests and previews only. A served app never imports
 * them: a test hands them to the page in place of the server's answer.
 */

/** Who made or changed a dashboard, as `DashboardActorView` names them. */
export type DashboardActorFixture = {
  type: 'person' | 'agent';
  name: string;
  via: string | null;
  actor: { kind: string; channel: string; userId: string | null };
};

/** One dashboard as `GET /api/dashboards` lists it (`DashboardSummary`). */
export type DashboardSummaryFixture = DashboardRowSource & {
  slug: string;
  owner: DashboardActorFixture | null;
  latestVersion: number;
  panelCount: number;
  createdAt: string;
  updatedBy: DashboardActorFixture;
  deletedAt: string | null;
  link: string;
};

/** A page of `GET /api/dashboards` (`DashboardList`). */
export type DashboardListFixture = {
  dashboards: DashboardSummaryFixture[];
  nextCursor: string | null;
};

/** The person looking at the fixtures: the owner of the private dashboard. */
export const FIXTURE_VIEWER_ID = 'user-viewer';

function person(name: string, userId: string): DashboardActorFixture {
  return { type: 'person', name, via: null, actor: { kind: 'person', channel: 'web', userId } };
}

const VIEWER = person('Riley Example', FIXTURE_VIEWER_ID);
const TEAMMATE = person('Avery Example', 'user-teammate');
const SCRIPT: DashboardActorFixture = {
  type: 'agent',
  name: 'Deploy script',
  via: 'API key',
  actor: { kind: 'api_key', channel: 'api', userId: null },
};

function dashboard(
  id: string,
  title: string,
  fields: Pick<DashboardSummaryFixture, 'folder' | 'visibility' | 'owner' | 'updatedAt'> &
    Partial<DashboardSummaryFixture>
): DashboardSummaryFixture {
  return {
    id,
    slug: id,
    title,
    latestVersion: 3,
    panelCount: 6,
    createdAt: '2025-06-02T08:00:00Z',
    updatedBy: fields.owner ?? SCRIPT,
    deletedAt: null,
    link: `https://struct.example.com/dashboards/${id}`,
    ...fields,
  };
}

/** A first page of dashboards: one of each kind of owner and access. */
export const dashboardListFixture: DashboardListFixture = {
  dashboards: [
    dashboard('checkout-latency', 'Checkout latency', {
      folder: 'Payments',
      visibility: 'team',
      owner: TEAMMATE,
      updatedAt: '2026-12-12T09:14:00Z',
    }),
    dashboard('ingest-health', 'Ingest health', {
      folder: null,
      visibility: 'team',
      owner: null,
      updatedAt: '2026-12-08T17:40:00Z',
      panelCount: 4,
    }),
    dashboard('my-scratch', 'My scratch', {
      folder: null,
      visibility: 'private',
      owner: VIEWER,
      updatedAt: '2026-10-21T11:05:00Z',
      panelCount: 2,
    }),
    dashboard('error-budget', 'Error budget', {
      folder: 'Reliability',
      visibility: 'team',
      owner: VIEWER,
      updatedAt: '2025-12-30T23:59:00Z',
      panelCount: 9,
    }),
  ],
  nextCursor: null,
};
