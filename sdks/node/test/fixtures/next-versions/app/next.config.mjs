import { fileURLToPath } from "node:url";

import { withStruct } from "@struct-ai/sdk/next";

// The packages the SDK and this app import are installed above it, in sdks/node.
const root = fileURLToPath(new URL("../../../..", import.meta.url));

export default withStruct({
  distDir: process.env.DIST_DIR,
  output: "standalone",
  outputFileTracingRoot: root,
  ...(process.env.DIST_DIR === ".next-turbopack" ? { turbopack: { root } } : {}),
});
