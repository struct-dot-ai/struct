// Shared by the Observations smoke checks (`observations-packed-smoke/`, `observations-next-runtime-smoke/`):
// definitions compiled for Node with the real SIL compiler, a full configuration package made
// from them, and a local stand-in for Struct's API and ingest that serves the package and keeps
// every request and batch, read back with the codec. Each smoke keeps its own app and checks.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import * as http from "node:http";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import vm from "node:vm";
import { gunzipSync, gzipSync } from "node:zlib";

import { cargoArtifact } from "./cargo-artifact.mjs";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const crates = join(sdk, "..", "native", "native");

/**
 * Whether guarded functions' text works where nothing of their app exists: calls each with 21 in an
 * empty context of this process and compares what it returns or throws. The guard must also
 * compare the slot array's type first. Minifiers know the array is declared and turn some other
 * checks into a plain read, which throws on every call there.
 */
export function runsElsewhere(texts, outcomes) {
  const outcome = (text) => {
    try {
      return vm.runInNewContext(`(${text})`)(21);
    } catch (error) {
      return String(error);
    }
  };
  const typeFirst = /try\s*\{\s*(?:typeof [\w$]+\s*===?\s*["'`]object|["'`]object["'`]\s*===?\s*typeof )/;
  return texts.every((text) => typeFirst.test(text)) && JSON.stringify(texts.map(outcome)) === JSON.stringify(outcomes);
}

/**
 * Compiles `definitions` (`[{ observation, definition }]`) in `work`, and starts the stand-in for
 * `service` and `environment`. Resolves `{ api, requests, batches, records, decode, close }`:
 * `requests` holds `{ at, path, service, headers }`, `batches` holds `{ at, body }` (gunzipped),
 * and `decode(body, name)` reads one batch back with the codec. `POST /__control/ingest?mode=stall`
 * makes ingest accept batches and never answer (until `mode=ok`), `mode=reject` answers them 400; `keepBatches: false` counts
 * batches without keeping their bodies, for long runs. `POST /__control/config?mode=` makes
 * configuration answer `ok` (the package), `unavailable` (503), `disabled` (the client policy's
 * withdrawal) or `hang` (accepted, never answered; `GET /__control/hung` counts those still
 * open). The first package omits `initialWithout` Observation IDs. POST to
 * `/__control/package?which=b` for a package omitting `alternateWithout` instead.
 * Return true from onExport to handle an export response in the test.
 */
export async function startStandIn({ work, definitions, service, environment, keepBatches = true, initialWithout = [], alternateWithout = [], onExport }) {
  const helper = cargoArtifact({ cwd: crates, args: ["-q", "-p", "struct-observation-wasm", "--example", "node_fixtures", "--locked"], target: "node_fixtures" });
  const recordsPath = join(work, "records.json");
  writeFileSync(join(work, "definitions.json"), JSON.stringify(definitions));
  execFileSync(helper, ["compile", join(work, "definitions.json"), recordsPath]);
  const records = JSON.parse(readFileSync(recordsPath, "utf8"));
  const packages = {
    a: { id: "art_1", revision: 1, ...configPackage(records.filter(({ observation }) => !initialWithout.includes(observation))) },
    b: { id: "art_2", revision: 2, ...configPackage(records.filter(({ observation }) => !alternateWithout.includes(observation))) },
  };
  let pkg = packages.a;
  let config = "ok";
  // Configuration requests accepted and never answered, while their connection is open.
  const hung = new Set();

  const requests = [];
  const batches = [];
  const counts = { batches: 0, stalled: 0, rejected: 0 };
  let ingest = "ok";
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", (chunk) => chunks.push(chunk));
    req.on("end", () => {
      const url = new URL(req.url, "http://localhost");
      if (url.pathname === "/__control/ingest") {
        const mode = url.searchParams.get("mode");
        ingest = mode === "stall" || mode === "reject" ? mode : "ok";
        res.writeHead(204).end();
        return;
      }
      if (url.pathname === "/__control/config") {
        config = url.searchParams.get("mode") ?? "ok";
        res.writeHead(204).end();
        return;
      }
      if (url.pathname === "/__control/hung") {
        res.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({ hung: hung.size }));
        return;
      }
      if (url.pathname === "/__control/package") {
        pkg = url.searchParams.get("which") === "b" ? packages.b : packages.a;
        res.writeHead(204).end();
        return;
      }
      if (keepBatches) requests.push({ at: Date.now(), path: url.pathname, service: url.searchParams.get("service"), headers: req.headers });
      if (onExport && req.method === "POST" && url.pathname.startsWith("/v1/") &&
          onExport(req, res, Buffer.concat(chunks))) return;
      if (req.method === "POST" && url.pathname === "/v1/observations/batches") {
        if (ingest === "reject") {
          // Refused as malformed: the client drops the batch and counts it `rejected`.
          counts.rejected++;
          res.writeHead(400).end();
          return;
        }
        if (ingest === "stall") {
          // Accepted and never answered: the client's deadline or stop ends it.
          counts.stalled++;
          return;
        }
        counts.batches++;
        if (keepBatches) batches.push({ at: Date.now(), body: gunzipSync(Buffer.concat(chunks)) });
        res.writeHead(202).end();
        return;
      }
      if (req.method === "POST" && /^\/v1\/(traces|logs|metrics)$/.test(url.pathname)) {
        // Struct's own OTLP exports (health records, say) are accepted, as ingest does.
        res.writeHead(200, { "content-type": "application/x-protobuf" }).end();
        return;
      }
      if (url.pathname === "/api/observations/runtime/config") {
        if (config === "hang") {
          // Accepted and never answered: the client's deadline ends it.
          hung.add(res);
          res.on("close", () => hung.delete(res));
          return;
        }
        if (config === "unavailable") {
          res.writeHead(503, { "content-type": "application/json" }).end('{"detail":{"code":"configuration_unavailable"}}');
          return;
        }
        if (config === "disabled") {
          res.writeHead(200, { "content-type": "application/json", etag: 'W/"disabled"' }).end(
            JSON.stringify({
              format: "struct-config/1",
              scope: { tenantId: "t_smoke", service, environment },
              kind: "disabled",
              reason: { code: "client_not_approved", message: "blocked" },
              serverNow: new Date().toISOString(),
            })
          );
          return;
        }
        const etag = `W/"${pkg.id}"`;
        if (req.headers["if-none-match"] === etag && req.headers["x-struct-base-artifact"] === pkg.id) {
          res.writeHead(304, { etag }).end();
          return;
        }
        res.writeHead(200, { "content-type": "application/json", etag }).end(
          JSON.stringify({
            format: "struct-config/1",
            scope: { tenantId: "t_smoke", service, environment, incarnation: "inc_1" },
            kind: "full",
            result: { revision: pkg.revision, artifactId: pkg.id },
            head: { revision: pkg.revision },
            compressedBytes: pkg.payload.length,
            decodedBytes: pkg.decodedBytes,
            payloadSha256: pkg.sha,
            serverNow: new Date().toISOString(),
          })
        );
        return;
      }
      const artifact = url.pathname === "/api/observations/runtime/artifacts/art_1" ? packages.a : url.pathname === "/api/observations/runtime/artifacts/art_2" ? packages.b : undefined;
      if (artifact !== undefined) {
        res.writeHead(200, { "content-type": "application/gzip" }).end(artifact.payload);
        return;
      }
      res.writeHead(404).end();
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const api = `http://127.0.0.1:${server.address().port}`;
  const decode = (body, name) => {
    const file = join(work, `batch-${name}.bin`);
    writeFileSync(file, body);
    return JSON.parse(execFileSync(helper, ["decode", file, recordsPath], { encoding: "utf8" }));
  };
  const openConnections = () => new Promise((resolve) => server.getConnections((_error, count) => resolve(count)));
  return { api, requests, batches, counts, records, decode, openConnections, close: () => { server.closeAllConnections?.(); server.close(); } };
}

/** A full configuration package: every definition record, and a baseline Observation for each. */
function configPackage(records) {
  const lines = records.map(({ record }) => JSON.stringify(record));
  for (const { observation, record } of records) {
    lines.push(
      JSON.stringify({
        kind: "observation",
        observationId: observation,
        incarnation: "inc_1",
        stopSerial: 0,
        baselineRevision: 1,
        enabled: true,
        memberships: [{ token: `tok_${observation}`, retirementGeneration: 0, owner: { kind: "baseline" }, definitionId: record.artifact.definition_id }],
      })
    );
  }
  const decoded = Buffer.from(lines.join("\n"));
  const payload = gzipSync(decoded);
  return { payload, decodedBytes: decoded.length, sha: createHash("sha256").update(payload).digest("hex") };
}
