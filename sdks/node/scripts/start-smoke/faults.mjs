// Run from the SDK directory after building, with the normal smoke test prerequisites.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { rmSync } from "node:fs";
import { setTimeout as wait } from "node:timers/promises";
import { install, scenario } from "./scenario.mjs";

const deadlineMs = 2_000;
// The receiver observes socket closure after the child's timer and loopback I/O.
const schedulingMs = 150;

class Fault {
  constructor(target, mode) {
    this.target = target;
    this.mode = mode;
    this.attempts = [];
    this.sockets = new Set();
    this.closed = [];
    this.ticks = 0;
  }

  arm() {
    this.armed = true;
  }

  onExport = (req, res, body) => {
    const compact = req.url === "/v1/observations/batches";
    if (!this.armed || compact !== (this.target === "compact")) return false;
    const digest = createHash("sha256").update(body).digest("hex");
    this.attempts.push({ path: req.url, digest });
    const socket = req.socket;
    if (!this.sockets.has(socket)) {
      this.sockets.add(socket);
      socket.once("close", () => this.closed.push(Date.now()));
    }
    if (this.mode === "retry") {
      res.writeHead(503, { "Retry-After": "8" }).end();
    } else if (this.mode === "trickle") {
      // Continued progress should not reset the total time budget.
      res.writeHead(200);
      res.write(" ");
      const timer = setInterval(() => {
        this.ticks++;
        res.write(" ");
      }, 75);
      res.once("close", () => clearInterval(timer));
    }
    // Silent receivers read the complete request, then send nothing.
    return true;
  };

  async verify(startMs, endMs, requests, openConnections) {
    assert.ok(Number.isFinite(startMs) && endMs >= startMs, "missing first beforeExit");
    const paths = this.attempts.map(({ path }) => path);
    const expected = this.target === "compact"
      ? ["/v1/observations/batches"]
      : ["/v1/traces", "/v1/logs", "/v1/metrics"];
    for (const path of expected) assert.ok(paths.includes(path), "no fault on " + path);
    // Allow the local HTTP server to process the child's final disconnect.
    for (let i = 0; i < 10 && (await openConnections()); i++) await wait(5);
    assert.equal(await openConnections(), 0, "receiver socket retained");
    assert.equal(this.closed.length, this.sockets.size);
    const last = Math.max(...this.closed) - startMs;
    const elapsed = endMs - startMs;
    console.log(this.target, this.mode, "socket cutoff ms", last, "exit ms", elapsed);
    assert.ok(last <= deadlineMs + schedulingMs, "late transport cutoff");
    // Process teardown can continue briefly after the last connection closes.
    assert.ok(elapsed <= deadlineMs + 500, "late process exit");
    if (this.mode === "trickle") assert.ok(this.ticks > 1, "trickle did not progress");
    const payloads = this.attempts.map(({ path, digest }) => path + ":" + digest);
    assert.equal(new Set(payloads).size, payloads.length, "payload retried");
    assert.ok(!requests.some(({ at, path }) => at > startMs && path.startsWith("/api/observations/runtime/")), "late poll");
  }
}

export async function runFaults(temp) {
  for (const format of ["mjs", "cjs", "mixed"]) {
    for (const target of ["compact", "otlp"]) {
      for (const mode of ["silent", "trickle", "retry"]) {
        console.log(format, target, mode);
        await scenario(temp, format, { fault: new Fault(target, mode), off: false });
      }
    }
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const temp = install();
  try {
    await runFaults(temp);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}
