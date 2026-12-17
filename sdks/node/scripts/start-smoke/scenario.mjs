import assert from "node:assert/strict";
import { execFileSync, fork } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as wait } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { decodeTraces, decodeLogs, decodeMetrics, itemsOf } from "../../test/helpers/otlp-sink.ts";
import { startStandIn } from "../observations-smoke-support.mjs";
import { appSource, definitions } from "./service.mjs";

export function install() {
  const temp = mkdtempSync(join(tmpdir(), "node-start-"));
  try {
    const cwd = join(temp, "app");
    mkdirSync(cwd);
    writeFileSync(join(cwd, "package.json"), JSON.stringify({ name: "checkout-demo", private: true }));
    const archive = execFileSync("npm", ["pack", "--ignore-scripts", "--silent", "--pack-destination", temp], {
      cwd: fileURLToPath(new URL("../../", import.meta.url)), encoding: "utf8",
    }).trim();
    execFileSync("npm", ["install", "--ignore-scripts", "--no-audit", "--no-fund", join(temp, archive)], { cwd });
    return temp;
  } catch (error) {
    rmSync(temp, { recursive: true, force: true });
    throw error;
  }
}

const id = (bytes) => randomBytes(bytes).toString("hex");
const config = "/api/observations/runtime/config";
const start = "@struct-ai/sdk/start";
const flags = {
  mjs: ["--import", start],
  cjs: ["--require", start],
  mixed: ["--require", "@struct-ai/sdk/register", "--import", start],
};

async function until(check) {
  for (let i = 0; i < 200; i++) {
    if (check()) return;
    await wait(50);
  }
  assert.fail("Timed out waiting for " + check);
}

export async function scenario(temp, format, { fault, off = false } = {}) {
  const ext = format === "cjs" ? "cjs" : "mjs";
  const cwd = join(temp, "app");
  writeFileSync(join(cwd, "app." + ext), appSource(ext));
  const spans = [], logs = [], metrics = [];
  const { api, requests, batches, decode, close, openConnections } = await startStandIn({
    work: temp, service: "checkout", environment: "test", definitions: definitions(ext),
    initialWithout: fault ? [] : ["obs_checkout", "obs_count"],
    onExport(req, res, body) {
      if (fault?.onExport(req, res, body)) return true;
      if (req.url === "/v1/traces") spans.push(...itemsOf(decodeTraces(body)));
      if (req.url === "/v1/logs") logs.push(...itemsOf(decodeLogs(body)));
      if (req.url === "/v1/metrics") metrics.push(...itemsOf(decodeMetrics(body)));
    },
  });
  const child = fork("./app." + ext, [], {
    cwd, execArgv: flags[format], silent: true,
    env: {
      PATH: process.env.PATH, STRUCT_API_URL: api, STRUCT_INGEST_URL: api,
      OTEL_SERVICE_NAME: "checkout", OTEL_RESOURCE_ATTRIBUTES: "deployment.environment.name=test",
      STRUCT_INGEST_KEY: "sk-v1.synthetic.test", STRUCT_OBSERVATIONS_POLL_INTERVAL_MS: "500",
      ...(off && { STRUCT_OBSERVATIONS: "off" }),
    },
  });
  let output = "", exitMs;
  child.stdout.on("data", (chunk) => { output += chunk; });
  child.stderr.pipe(process.stderr, { end: false });
  child.once("exit", () => { exitMs = Date.now(); });
  const closed = once(child, "close");
  const applied = (which) => requests.some((r) =>
    r.path === config && r.headers["x-struct-base-artifact"] === which);
  try {
    const [port] = await Promise.race([once(child, "message"), closed.then(() => [null]), wait(10000, null, { ref: false }).then(() => [null])]);
    assert.ok(port, "app failed to listen");
    const call = async (stage) => {
      const marker = id(8), trace = id(16);
      const response = await fetch(`http://127.0.0.1:${port}/${stage}/${marker}`, {
        headers: { connection: "close", traceparent: "00-" + trace + "-1234567890abcdef-01" },
      });
      assert.equal(await response.text(), marker);
      return { marker, trace };
    };
    if (off) await wait(1200); // Exceeds two first-poll windows.
    else await until(() => applied("art_1"));
    if (!off && !fault) {
      const first = await call("initial");
      await until(() => batches.length);
      const initial = batches.flatMap(({ body }) => decode(body, "initial").events);
      assert.deepEqual(initial.map((e) => [e.event, e.trace_id, e.fields.ready.int]), [["checkout.ready", first.trace, "1"]]);
      console.log(format, "initial", JSON.stringify({ ...first, event: initial[0].event,
        value: initial[0].fields.ready.int, traceId: initial[0].trace_id }));
      const switched = await fetch(api + "/__control/package?which=b", { method: "POST", headers: { connection: "close" } });
      assert.equal(switched.status, 204);
      await until(() => applied("art_2"));
    }
    fault?.arm();
    const { marker, trace } = await call("last");
    const [code] = await Promise.race([closed, wait(6000, [null], { ref: false })]);
    assert.equal(code, 0, "expected natural exit");
    const startMs = Number(/beforeExit (\d+)/.exec(output)?.[1]);
    if (fault) return await fault.verify(startMs, exitMs, requests, openConnections);
    // The conventional HTTP server span must retain the supplied W3C parent
    // even when the app has explicitly disabled Observations.
    assert.equal(spans.filter((s) => s.traceId === trace && s.parentSpanId === "1234567890abcdef").length, 1);
    for (const name of ["app." + marker, "sdk." + marker]) {
      assert.equal(spans.filter((s) => s.name === name).length, 1, name + " spans");
      assert.equal(logs.filter((l) => l.body === name).length, 1, name + " logs");
    }
    assert.deepEqual(metrics.filter((m) => m.name === "checkout.items").flatMap((m) => m.values), [17]);
    const downloads = requests.filter((r) => r.path.includes("/artifacts/"));
    assert.deepEqual(downloads.map((r) => r.path.split("/").pop()), off ? [] : ["art_1", "art_2"]);
    const polls = requests.filter((r) => r.path === config);
    assert.equal(polls.filter((r) => !r.headers["x-struct-base-artifact"]).length, off ? 0 : 1);
    const drainMs = exitMs - startMs;
    assert.ok(drainMs >= 0 && drainMs <= 2150, "late natural exit");
    console.log(format, "exit", JSON.stringify({ off, marker, trace, polls: polls.length, drainMs,
      appSpans: 1, appLogs: 1, sdkSpans: 1, sdkLogs: 1, items: 17 }));
    if (off) {
      assert.equal(polls.length, 0);
      assert.equal(batches.length, 0);
      return;
    }
    const decoded = batches.map(({ body }, i) => decode(body, String(i)));
    const events = decoded.flatMap((batch) => batch.events);
    const counters = decoded.flatMap((batch) => batch.metrics);
    assert.deepEqual(events.map((e) => e.event), ["checkout.ready", "checkout.return"]);
    assert.equal(events[1].fields.marker.string, marker);
    assert.equal(events[1].trace_id, trace);
    assert.deepEqual(counters.map((m) => [m.metric, m.value.sum]), [["checkout.calls", "1"]]);
    console.log(format, "final", JSON.stringify({ event: events[1].event, marker: events[1].fields.marker.string,
      traceId: events[1].trace_id, calls: counters[0].value.sum }));
  } finally {
    if (!exitMs) child.kill();
    close();
  }
}
