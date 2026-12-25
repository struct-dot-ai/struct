export async function register() {
  if (process.env.NEXT_RUNTIME !== "nodejs" || !process.env.STRUCT_INGEST_URL) return;
  const { registerOTel } = await import("@vercel/otel");
  const { struct, structLogRecordProcessor, structMetricReader, structSpanProcessor } = await import("@struct-ai/sdk");
  const { enableRequestFlush } = await import("@struct-ai/sdk/next");
  registerOTel({
    serviceName: "checkout-web",
    instrumentations: ["auto"],
    spanProcessors: ["auto", structSpanProcessor()],
    logRecordProcessors: [structLogRecordProcessor()],
    metricReaders: [structMetricReader()],
  });
  enableRequestFlush(process.env.STRUCT_NEXT_FLUSH);
  struct.init({
    ingestKey: process.env.STRUCT_INGEST_KEY,
    serviceName: "checkout-web",
    environment: "test",
    endpoint: process.env.STRUCT_INGEST_URL,
    apiUrl: process.env.STRUCT_INGEST_URL,
  });
  await struct.ready;
  globalThis.checkoutStruct = struct;
}
