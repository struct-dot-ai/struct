import * as cloud from '../generated/cloud.js';
import * as core from '../generated/core.js';

import { usageError } from '../cli/runtime.js';
import { selection } from '../config/target.js';

// Only explicit Cloud mode can select the Cloud operations. The common
// offline surface uses Core definitions and cannot dispatch without a mode.
const selfHosted = selection.mode !== 'cloud';
const client = selfHosted ? { ...core, listMonitorFirings: core.listAllMonitorFirings } : cloud;

export const {
  addIngestKeyObservationGrantIngestKeysKeyIdObservationGrantsPost,
  addObservationGrantApiKeysKeyIdObservationGrantsPost,
  addScrapeEndpointMetricScrapeEndpointsPost,
  addSyntheticMonitorSyntheticMonitorsPost,
  createDashboard,
  createIngestKeyIngestKeysPost,
  createMonitorMonitorsPost,
  createNotificationGroupNotificationGroupsPost,
  createObservationDraft,
  deleteDashboard,
  deleteMonitorMonitorsMonitorIdDelete,
  deleteNotificationGroupNotificationGroupsGroupIdDelete,
  describeTelemetry,
  getDashboard,
  getMonitorMonitorsMonitorIdGet,
  getMonitorTimeseriesMonitorsMonitorIdTimeseriesGet,
  getNotificationGroupNotificationGroupsGroupIdGet,
  getObservation,
  getObservationDraftDiff,
  getObservationDraftDiffDetail,
  getObservationPreview,
  getObservationPublication,
  getObservationScope,
  getSyntheticMonitorSyntheticMonitorsMonitorIdGet,
  getTelemetryGuide,
  listDashboards,
  listIngestKeysIngestKeysGet,
  listMonitorFirings,
  listMonitorFiringsMonitorsMonitorIdFiringsGet,
  listMonitorTemplatesMonitorsTemplatesGet,
  listMonitorsMonitorsGet,
  listNotificationGroupMonitors,
  listNotificationGroupsNotificationGroupsGet,
  listObservationHistory,
  listObservationPreviews,
  listObservationScopes,
  listObservations,
  listScrapeEndpointsMetricScrapeEndpointsGet,
  listScrapePresetsMetricScrapeEndpointsPresetsGet,
  listSyntheticMonitorsSyntheticMonitorsGet,
  listTelemetryServicesTelemetryServicesGet,
  previewMonitorMonitorsPreviewPost,
  publishObservationDraft,
  queryTelemetry,
  removeIngestKeyObservationGrantIngestKeysKeyIdObservationGrantsGrantIdDelete,
  removeObservationGrantApiKeysKeyIdObservationGrantsGrantIdDelete,
  removeScrapeEndpointMetricScrapeEndpointsEndpointIdDelete,
  removeSyntheticMonitorSyntheticMonitorsMonitorIdDelete,
  resolveFiringMonitorsMonitorIdFiringsFiringIdResolvePost,
  restoreDashboard,
  revokeApiKeyApiKeysKeyIdDelete,
  revokeIngestKeyIngestKeysKeyIdDelete,
  runSyntheticMonitorSyntheticMonitorsMonitorIdRunPost,
  silenceMonitorMonitorsMonitorIdSilencePost,
  startObservationPreview,
  stopObservationPreview,
  testNotificationGroup,
  testScrapeEndpointMetricScrapeEndpointsTestPost,
  testSyntheticMonitorSyntheticMonitorsTestPost,
  unsilenceMonitorMonitorsMonitorIdSilenceDelete,
  updateDashboard,
  updateMonitorMonitorsMonitorIdPut,
  updateNotificationGroupNotificationGroupsGroupIdPatch,
  updateScrapeEndpointMetricScrapeEndpointsEndpointIdPatch,
  updateSyntheticMonitorSyntheticMonitorsMonitorIdPatch,
  validateObservationDocument,
  verifyObservationScope,
} = client;

// The Cloud scope vocabulary is wider. Narrow at the boundary before calling Core.
function coreScope(scope: cloud.ApiKeyScope): core.ApiKeyScope {
  const supported = Object.values(core.ApiKeyScope).find((value) => value === scope);
  if (supported) return supported;
  throw usageError('This scope is unavailable on a self-hosted server.', 'invalid_scope');
}

export function createApiKeyApiKeysPost(...args: Parameters<typeof cloud.createApiKeyApiKeysPost>) {
  if (!selfHosted) return cloud.createApiKeyApiKeysPost(...args);
  const [body, options] = args;
  return core.createApiKeyApiKeysPost({ ...body, scopes: body.scopes?.map(coreScope) }, options);
}

export function listApiKeysApiKeysGet(...args: Parameters<typeof cloud.listApiKeysApiKeysGet>) {
  if (!selfHosted) return cloud.listApiKeysApiKeysGet(...args);
  const [params, options] = args;
  return core.listApiKeysApiKeysGet(
    {
      ...params,
      scope: params?.scope ? coreScope(params.scope) : undefined,
    },
    options
  );
}
