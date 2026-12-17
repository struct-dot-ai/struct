function loadPrivateTrace() {
  const { NodeTracerProvider, BatchSpanProcessor } = require("@opentelemetry/sdk-trace-node");
  return { NodeTracerProvider, BatchSpanProcessor };
}

module.exports = { loadPrivateTrace };
