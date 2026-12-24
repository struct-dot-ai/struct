/** Read-only evidence for one service and environment, across all instances in the window. */
import {
  listObservationScopes,
  queryTelemetry,
  verifyObservationScope,
} from '../observability/client.js';
import type { ObservationScopeVerificationResponse } from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import { CliError, plainText, result, usageError } from '../cli/runtime.js';
import { terminalCommand } from '../config/target.js';
import { type Credential, edition, resolveCredential } from '../observability/edition.js';
import { TIMEOUTS } from '../observability/timeouts.js';
import { checkedResponse, sinceSeconds } from './telemetry.js';

interface Options {
  service: string;
  environment: string;
  since?: string;
}

// Struct QL string literals escape both backslashes and single quotes.
function literal(value: string): string {
  if (!value.trim() || plainText(value) !== value) {
    throw usageError('Use nonempty service and environment names without control characters.');
  }
  return "'" + value.replaceAll('\\', '\\\\').replaceAll("'", "\\'") + "'";
}

function trafficQueries({ service, environment }: Options) {
  const base = `service.name = ${literal(service)} AND resource.deployment.environment.name = ${literal(environment)} AND struct.observation.id NOT EXISTS`;
  const count = (name: string, signal: string, suffix = '') => ({
    name,
    signal,
    filter: base + suffix,
    aggregation: 'count()',
  });
  return [
    count('spans', 'traces'),
    count(
      'logs',
      'logs',
      " AND log.event_name NOT IN ('struct.observations.health', 'struct.observations.health.representative_id', 'struct.observations.health.detail')"
    ),
    count(
      'http',
      'traces',
      " AND scope.name IN ('@opentelemetry/instrumentation-http', '@opentelemetry/instrumentation-undici', 'opentelemetry.instrumentation.asgi', 'opentelemetry.instrumentation.fastapi', 'opentelemetry.instrumentation.flask')"
    ),
  ];
}

async function readScope(
  { service, environment }: Options,
  seconds: number,
  credential: Credential
): Promise<ObservationScopeVerificationResponse | 'no_scope' | 'forbidden'> {
  try {
    const { scopes } = await edition().call(
      (request) => listObservationScopes(undefined, request),
      credential,
      'observability'
    );
    const scope = scopes.find(
      (item) => !item.archivedAt && item.serviceName === service && item.environment === environment
    );
    if (!scope) return 'no_scope';
    const verified = await edition().call(
      (request) =>
        verifyObservationScope(
          scope.id,
          { since_seconds: seconds },
          {
            ...request,
            timeout: TIMEOUTS.OBSERVATION_VERIFY_MS,
          }
        ),
      credential,
      'observability'
    );
    const current = verified.scope;
    if (
      current?.id !== scope.id ||
      current.incarnation !== scope.incarnation ||
      current.serviceName !== service ||
      current.environment !== environment ||
      current.archivedAt
    ) {
      throw new CliError('unexpected_response', 'Observation scope changed. Run doctor again.');
    }
    return verified;
  } catch (error) {
    if (error instanceof ApiError && error.status === 403) return 'forbidden';
    throw error;
  }
}

function diagnose(evidence: Awaited<ReturnType<typeof readScope>>) {
  const verification = typeof evidence === 'string' ? undefined : evidence;
  const issues = verification?.processHealthIssues ?? [];
  const items = verification?.observations ?? [];
  // Metric names can also be emitted by application code. Only count scoped captures as
  // positive evidence of a working target, and keep simultaneous failures visible.
  const captured = items.some((item) => (item.traceCount ?? 0) > 0 || (item.logCount ?? 0) > 0);
  const truncated = Boolean(
    verification?.truncated ||
    verification?.healthTruncated ||
    items.some((item) => item.metricsTruncated)
  );
  const transformIssue = issues.some(
    ({ conditionKey }) =>
      conditionKey === 'process:transform' || conditionKey.startsWith('transform:')
  );
  // Node reports binding:<id> and Python appends the owner. Keep per-output
  // failures separate, even when the same Observation is unhealthy.
  const bindingIssue = items.some(
    (item) =>
      item.enabled && item.healthIssues?.some((issue) => issue.conditionKey.startsWith('binding:'))
  );
  const configurationIssue = issues.some(({ conditionKey }) => conditionKey === 'configuration');
  return {
    scopeId: verification?.scope.id ?? null,
    verification: typeof evidence === 'string' ? evidence : truncated ? 'partial' : 'complete',
    targetPreparation:
      transformIssue || bindingIssue ? 'issue_reported' : captured ? 'capture_seen' : 'unknown',
    configurationPolling: configurationIssue ? 'issue_reported' : 'unknown',
    delivery: captured
      ? 'captured'
      : items.some((item) => item.metricsSeen?.length)
        ? 'metric_name_seen'
        : !verification || truncated
          ? 'unknown'
          : 'no_capture_seen',
    artifactReady: verification?.artifactReady ?? null,
    processIssues: verification ? issues.length : null,
    unhealthy: verification?.summary.unhealthy ?? null,
  };
}

// Check the signals separately. In a fresh service with traces but no logs the
// field catalog can reject the environment filter on logs. Never retry unscoped.
async function readTraffic(
  queries: ReturnType<typeof trafficQueries>,
  seconds: number,
  credential: Credential
) {
  const document = {
    version: 'struct-condition/1',
    kind: 'query',
    range: { last: `${seconds}s` },
    result: 'scalar',
    output: queries.map(({ name }) => name),
    queries,
  };
  const response = await edition().call(
    (request) => queryTelemetry({ document }, { ...request, timeout: TIMEOUTS.TELEMETRY_QUERY_MS }),
    credential,
    'observability'
  );
  if (
    !response.ok &&
    response.errors?.length &&
    response.errors.every((message) =>
      message.includes("unknown field 'resource.deployment.environment.name'")
    )
  )
    return null;
  checkedResponse(response);
  const rows = response.result?.rows;
  const values = Array.isArray(rows) && rows[0]?.values;
  const count = (name: string): number => {
    const value = values?.[name];
    if (typeof value !== 'number' || value < 0 || !Number.isSafeInteger(value)) {
      throw new CliError(
        'unexpected_response',
        'Struct did not return the expected telemetry counts.'
      );
    }
    return value;
  };
  return {
    count,
    partial: Boolean(
      response.namesUnchecked?.names?.length ||
      response.result?.truncated ||
      (Array.isArray(response.plan?.historyNotes) && response.plan.historyNotes.length)
    ),
  };
}

export async function doctorCommand(options: Options): Promise<void> {
  const windowSeconds = sinceSeconds(options.since ?? '15m');
  const queries = trafficQueries(options);
  const credential = await resolveCredential();
  const traces = await readTraffic(
    queries.filter((q) => q.signal === 'traces'),
    windowSeconds,
    credential
  );
  const logs = await readTraffic(
    queries.filter((q) => q.signal === 'logs'),
    windowSeconds,
    credential
  );
  const telemetry = {
    spans: traces?.count('spans') ?? null,
    logs: logs?.count('logs') ?? null,
    httpInstrumentation: traces?.count('http') ? 'scope_seen' : 'unknown',
    partial: !traces || !logs || traces.partial || logs.partial,
  };
  const evidence = await readScope(options, windowSeconds, credential);
  const observations = diagnose(evidence);
  const guidance = [
    'Evidence is aggregated across the service and can miss instances. Even a capture cannot confirm current polling or the installed revision.',
  ];
  if (!traces || !logs)
    guidance.push(
      'An unknown count means Struct has no deployment.environment.name field for that signal. Check the SDK resource attributes.'
    );
  if (!telemetry.spans && !telemetry.logs)
    guidance.push(
      'Send traffic and check service.name, deployment.environment.name, the ingest key and endpoint.'
    );
  if (telemetry.httpInstrumentation === 'unknown')
    guidance.push(
      'No recognized HTTP instrumentation scope seen. Check instrumentation loads before application imports.'
    );
  if (observations.verification === 'forbidden')
    guidance.push('Use a credential with access to Observation verification.');
  else if (
    evidence === 'no_scope' ||
    (typeof evidence !== 'string' &&
      observations.verification === 'complete' &&
      evidence.summary.total !== undefined &&
      evidence.summary.total === evidence.summary.stopped)
  ) {
    guidance.push(
      'No active Observations found. To test live capture, publish a safe Observation in development, exercise its target without restarting and verify the new value.'
    );
  } else {
    if (observations.targetPreparation !== 'capture_seen')
      guidance.push(
        'Check target preparation. For Node, check that the Observation transform runs before application imports or at build time for bundles.'
      );
    if (
      observations.delivery !== 'captured' ||
      observations.configurationPolling === 'issue_reported'
    )
      guidance.push(
        'Check SDK initialization and the response to its Observation configuration request. On Node, STRUCT_SDK_LOG=1 shows startup diagnostics.'
      );
    if (observations.artifactReady === false)
      guidance.push('The latest configuration is not ready for download yet.');
    guidance.push(
      observations.verification === 'partial'
        ? `Verification is partial. Exercise the target and run ${terminalCommand()} observations verify <scope-id> --observation <id> for the Observation you want to check.`
        : `Exercise the target without restarting. Use ${terminalCommand()} observations verify and check the new value on fresh traffic.`
    );
  }
  result(
    {
      service: options.service,
      environment: options.environment,
      windowSeconds,
      telemetry,
      observations,
      guidance,
    },
    [
      `${options.service} / ${options.environment} (last ${windowSeconds}s)`,
      `Ordinary telemetry: ${telemetry.spans ?? 'unknown'} spans, ${telemetry.logs ?? 'unknown'} logs${telemetry.partial ? ' (partial)' : ''}`,
      `HTTP instrumentation: ${telemetry.httpInstrumentation}`,
      `Observation verification: ${observations.verification} (process issues: ${observations.processIssues ?? 'unknown'}, unhealthy: ${observations.unhealthy ?? 'unknown'})`,
      `Target preparation: ${observations.targetPreparation}`,
      `Configuration polling: ${observations.configurationPolling}`,
      `Observation delivery: ${observations.delivery}`,
      ...guidance,
    ].join('\n')
  );
}
