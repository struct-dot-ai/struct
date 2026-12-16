// Builds with Cargo and returns the path of the artifact Cargo reports, wherever
// `CARGO_TARGET_DIR`, `build.target-dir` in a Cargo config, or a target triple puts it (as
// a cross-compilation build may do). Used by the runtime tests'
// fixture helper and the smoke checks, so none of them assumes Cargo's default `target/`.
//
//   import { cargoArtifact } from "./cargo-artifact.mjs";
//   cargoArtifact({ cwd, args: ["-p", "struct-observation-wasm", "--example", "node_fixtures"], target: "node_fixtures" });
//
// As a command (for the TypeScript test harness), it prints the path:
//   node scripts/cargo-artifact.mjs <cwd> <target> <extension or -> -- <cargo build arguments>
import { execFileSync } from "node:child_process";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

/**
 * Runs `cargo build <args>` in `cwd` and returns the artifact of the target named `target`: its
 * executable (a binary or an example), or else its first file ending in `extension` (a library,
 * say `.wasm`). Cargo's diagnostics and progress go to stderr; it throws when the build fails or
 * reports no such artifact.
 */
export function cargoArtifact({ cwd, args, target, extension }) {
  const output = execFileSync("cargo", ["build", ...args, "--message-format=json-render-diagnostics"], {
    cwd,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "inherit"],
    maxBuffer: 256 << 20,
  });
  let found;
  for (const line of output.split("\n")) {
    let message;
    try {
      message = JSON.parse(line);
    } catch {
      continue;
    }
    if (message?.reason !== "compiler-artifact" || message.target?.name !== target) continue;
    const file = message.executable ?? (extension ? message.filenames?.find((name) => name.endsWith(extension)) : undefined);
    if (typeof file === "string") found = file;
  }
  if (found === undefined) throw new Error(`cargo build ${args.join(" ")} reported no artifact for ${target}`);
  return found;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const [cwd, target, extension, separator, ...args] = process.argv.slice(2);
  if (!cwd || !target || separator !== "--") {
    console.error("usage: node cargo-artifact.mjs <cwd> <target> <extension or -> -- <cargo build arguments>");
    process.exit(2);
  }
  console.log(cargoArtifact({ cwd, args, target, extension: extension === "-" ? undefined : extension }));
}
