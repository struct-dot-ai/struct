import { StructSDK } from "./core.js";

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
export const struct = new StructSDK();
