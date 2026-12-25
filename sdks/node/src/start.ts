/**
 * Explicit startup for a fresh, unbundled Node process. The conventional
 * preload owns all global registration, including its refusal checks.
 */
import './register.js';
import { envDetector } from '@opentelemetry/resources';
import { defaultInternalLogger, safe } from './core.js';
import { closeExportAttempts } from './export-attempts.js';
import { getGlobalState, type StructGlobalState } from './global-state.js';
import { struct } from './index.js';
import { BatchLogRecordProcessor, BatchSpanProcessor } from './preload-batches.js';
import { SDK_VERSION } from './version.js';
import { installLoadHook } from './observations/load-hook.js';

function start(): void {
  const state = getGlobalState();
  // Both module formats may preload in one process. Start only one poller.
  if (!state.register?.active || state.nodeStart) return;

  // Use the same parser and service.name precedence as the conventional
  // pipeline. Never poll the SDK's default service or environment by accident.
  const attrs = envDetector.detect().attributes ?? {};
  const serviceName = attrs['service.name'];
  const serviceVersion = attrs['service.version'];
  const environment = attrs['deployment.environment.name'] ?? attrs['deployment.environment'];
  if (
    typeof serviceName !== 'string' ||
    !serviceName.trim() ||
    typeof environment !== 'string' ||
    !environment.trim()
  ) {
    defaultInternalLogger.warn(
      'Only conventional telemetry started. Set OTEL_SERVICE_NAME and include deployment.environment.name in OTEL_RESOURCE_ATTRIBUTES for Observations.'
    );
    return;
  }

  const ingestKey = process.env.STRUCT_INGEST_KEY?.trim();
  if (!ingestKey) return;
  Object.defineProperty(state, 'nodeStart', {
    value: {
      sdk: struct,
      version: SDK_VERSION,
      exporters: [],
      batches: { BatchLogRecordProcessor, BatchSpanProcessor },
      closeExportAttempts,
      shutdown: (timeoutMs: number) => struct['_shutdown'](timeoutMs, true),
    } satisfies NonNullable<StructGlobalState['nodeStart']>,
  });
  installLoadHook();
  struct.init({
    ingestKey,
    endpoint: process.env.STRUCT_INGEST_URL,
    serviceName,
    serviceVersion: typeof serviceVersion === 'string' ? serviceVersion : undefined,
    environment,
  });
}

safe(start, 'combined Node startup', defaultInternalLogger);
