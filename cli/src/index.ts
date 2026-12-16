#!/usr/bin/env node
import { createRequire } from 'node:module';
import { args, configure, selection, target } from './config/target.js';
import { reportError, result, setJsonOutput } from './cli/runtime.js';

function options(input: string[]) {
  const end = input.indexOf('--');
  return end < 0 ? input : input.slice(0, end);
}

const input = process.argv.slice(2);
setJsonOutput(options(input).includes('--json'));
try {
  configure(input);
  // --version can also be a subcommand option, e.g. agent artifacts show.
  const words = options(args).filter((word) => word !== '--json');
  if (words.length === 1 && ['-V', '--version'].includes(words[0])) {
    const { version } = createRequire(import.meta.url)('../package.json');
    result({ version }, version);
  } else if (selection.mode === 'cloud') {
    await import('./cloud-program.js');
  } else if (selection.mode === 'self-hosted') {
    await import('./core/program.js');
  } else if (words.length === 1 && ['help', '--help', '-h'].includes(words[0])) {
    const help = [
      'Choose a mode to see the commands available for this server.',
      '  struct --mode cloud --help',
      '  struct --mode self-hosted --help',
      'Or select a saved server with struct --profile <name> --help.',
    ].join('\n');
    result({ help }, help);
  } else {
    // Validate the origin and explain the missing mode before resolving commands or topics.
    target();
  }
} catch (error) {
  process.exitCode = reportError(error);
}
