import { setTimeout as sleep } from "node:timers/promises";

import { metrics } from "@opentelemetry/api";
import { logs } from "@opentelemetry/api-logs";

export const dynamic = "force-dynamic";

/** Takes `?ms=` milliseconds, then records one of everything Struct sends, for order `id`. */
export async function GET(request, { params }) {
  const { id } = await params;
  await sleep(Number(new URL(request.url).searchParams.get("ms") ?? 0));
  const struct = globalThis.checkoutStruct;
  if (struct) {
    await struct.agent({ name: id }, async () => id);
    struct.getLogger("checkout").emit({ body: `sdk ${id}` });
    logs.getLogger("checkout").emit({ body: `app ${id}` });
    metrics.getMeter("checkout").createCounter("checkout.orders").add(1);
  }
  return Response.json({ id });
}
