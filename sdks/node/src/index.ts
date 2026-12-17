import { StructSDK } from "./core.js";
import { peekNodeStart } from "./global-state.js";
import { SDK_VERSION } from "./version.js";

export { ContentCaptureMode } from "./content-capture.js";
export type {
  AgentScopeOptions,
  AiInstrumentationsConfig,
  InitOptions,
  InternalLogger,
  ToolScopeOptions,
} from "./core.js";
export { StructSDK } from "./core.js";
export {
  structLogRecordProcessor,
  structMetricReader,
  structSpanProcessor,
} from "./otel-factories.js";
export type {
  MetricNamePattern,
  StructExporterOptions,
  StructMetricAllowRule,
  StructMetricReaderOptions,
} from "./otel-factories.js";
// When the other module format ran the preload, callers must reach its SDK
// for manual spans and shutdown. Ordinary imports and constructors stay local.
const preload = peekNodeStart();
export const struct = preload?.version === SDK_VERSION ? preload.sdk as StructSDK : new StructSDK();
