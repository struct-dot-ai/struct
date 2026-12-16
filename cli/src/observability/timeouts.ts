// Leave time for a server error response before a client timeout. Monitor
// changes may also wait for delivery, and group tests may contact many receivers.
const MONITOR_QUERY_MS = 60000;
const MONITOR_CHANGE_MS = 120000;
const TELEMETRY_QUERY_MS = 75000;
const OBSERVATION_VERIFY_MS = 180000;
const OBSERVATION_PREVIEW_STATUS_MS = 45000;
const NOTIFICATION_GROUP_TEST_MS = 150000;

export const TIMEOUTS = {
  DEFAULT_REQUEST_MS: 30000,
  MONITOR_QUERY_MS,
  TELEMETRY_QUERY_MS,
  OBSERVATION_VERIFY_MS,
  OBSERVATION_PREVIEW_STATUS_MS,
  NOTIFICATION_GROUP_TEST_MS,
  MONITOR_CHANGE_MS,
};
