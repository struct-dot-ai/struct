/**
 * The `struct-sdk` command line (bin: ../bin/struct-sdk.ts). One command so far:
 *
 *   struct-sdk transform <dir or file>... [--include <globs>] [--exclude <globs>]
 *
 * adds Observations guards to compiled JavaScript in place (see ./post-build.ts).
 */
import { existsSync } from 'node:fs';
import * as path from 'node:path';

import { parseGlobList } from './load-hook.js';
import { observationsSwitchedOff } from './options.js';
import { transformCompiledOutput, type PostBuildReport } from './post-build.js';

const USAGE = `Usage: struct-sdk transform <dir or file>... [--include <globs>] [--exclude <globs>]

Adds Struct Observations guards to compiled JavaScript (tsc output or plain JavaScript) in
place, the same guards the load hook \`node --import @struct-ai/sdk/observations\`
adds when Node loads the files. Run it as the last build step. Running it again changes nothing.

  --include <globs>  only files matching one of these comma-separated globs get guards
  --exclude <globs>  files matching one of these comma-separated globs get no guards

Globs match the path relative to the working directory and the module ID (package name plus
path inside the package). Bundled output is left unchanged: add the guards in the bundler
(@struct-ai/sdk/esbuild, or withStruct for Next.js). STRUCT_OBSERVATIONS=off adds none.`;

function plural(count: number, one: string, many = `${one}s`): string {
  return `${count} ${count === 1 ? one : many}`;
}

export function summary(report: PostBuildReport): string {
  return [
    `${plural(report.guarded, 'file')} guarded`,
    `${report.alreadyGuarded} already guarded`,
    `${report.unchanged} with nothing to guard`,
    `${plural(report.bundles, 'bundle')} left unchanged`,
    `${report.failed} failed`,
  ].join(', ');
}

export function runCli(argv: string[], env: NodeJS.ProcessEnv = process.env): number {
  const [command, ...rest] = argv;
  if (command === '--help' || command === '-h' || command === undefined) {
    console.log(USAGE);
    return command === undefined ? 2 : 0;
  }
  if (command !== 'transform') {
    console.error(`struct-sdk: unknown command ${JSON.stringify(command)}\n\n${USAGE}`);
    return 2;
  }
  const targets: string[] = [];
  let include: string[] | undefined;
  let exclude: string[] | undefined;
  for (let i = 0; i < rest.length; i++) {
    const arg = rest[i]!;
    if (arg === '--include' || arg === '--exclude') {
      const value = rest[++i];
      if (value === undefined || value.startsWith('-')) {
        console.error(`struct-sdk transform: ${arg} needs a value`);
        return 2;
      }
      if (arg === '--include') include = parseGlobList(value);
      else exclude = parseGlobList(value);
    } else if (arg === '--help' || arg === '-h') {
      console.log(USAGE);
      return 0;
    } else if (arg.startsWith('-')) {
      console.error(`struct-sdk transform: unknown option ${arg}\n\n${USAGE}`);
      return 2;
    } else {
      targets.push(arg);
    }
  }
  if (targets.length === 0) {
    console.error(`struct-sdk transform: name the build output to change\n\n${USAGE}`);
    return 2;
  }
  const missing = targets.filter((target) => !existsSync(target));
  if (missing.length > 0) {
    console.error(`struct-sdk transform: not found: ${missing.join(', ')}`);
    return 2;
  }
  if (observationsSwitchedOff(env.STRUCT_OBSERVATIONS)) {
    console.log(
      `struct-sdk transform: STRUCT_OBSERVATIONS=${env.STRUCT_OBSERVATIONS!.trim()}: no guards added.`
    );
    return 0;
  }
  const report = transformCompiledOutput(targets, {
    ...(include ? { include } : {}),
    ...(exclude ? { exclude } : {}),
  });
  const cwd = process.cwd();
  for (const outcome of report.files) {
    const name = path.relative(cwd, outcome.file) || outcome.file;
    if (outcome.result === 'bundle') {
      console.warn(
        `struct-sdk transform: left ${name} unchanged: it looks like bundled output (${outcome.reason}). ` +
          'Add the guards in the bundler instead: @struct-ai/sdk/esbuild for esbuild or tsup, withStruct for Next.js.'
      );
    } else if (outcome.result === 'failed') {
      console.warn(`struct-sdk transform: left ${name} unchanged: ${outcome.reason}`);
    }
  }
  console.log(`struct-sdk transform: ${summary(report)}.`);
  return 0;
}
