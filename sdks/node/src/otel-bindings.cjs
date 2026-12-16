/** @type {typeof import("@opentelemetry/otlp-exporter-base/node-http")} */
const nodeHttp = require("@opentelemetry/otlp-exporter-base/node-http");

/** @returns {typeof import("@opentelemetry/sdk-metrics")} */
function loadMetricSdk() {
  return require("@opentelemetry/sdk-metrics");
}

/**
 * @returns {{
 *   OTLPMetricExporterBase: typeof import("@opentelemetry/exporter-metrics-otlp-http").OTLPMetricExporterBase,
 *   temporalityPreference: import("@opentelemetry/exporter-metrics-otlp-http").AggregationTemporalityPreference,
 *   serializer: typeof import("@opentelemetry/otlp-transformer").ProtobufMetricsSerializer,
 * }}
 */
function loadMetricExport() {
  /** @type {typeof import("@opentelemetry/exporter-metrics-otlp-http")} */
  const exporter = require("@opentelemetry/exporter-metrics-otlp-http");
  /** @type {typeof import("@opentelemetry/otlp-transformer")} */
  const transformer = require("@opentelemetry/otlp-transformer");
  return {
    OTLPMetricExporterBase: exporter.OTLPMetricExporterBase,
    temporalityPreference: exporter.AggregationTemporalityPreference.DELTA,
    serializer: transformer.ProtobufMetricsSerializer,
  };
}

module.exports = { nodeHttp, loadMetricSdk, loadMetricExport };
