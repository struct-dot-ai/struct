import { args, prepare, registerProfiles, terminalCommand } from '../config/target.js';
import { type Command, CommanderError } from 'commander';
import { commanderErrorMessage, failingCommand, StructCommand } from '../cli/commander-errors.js';
import { ExitCode, isJsonOutput, reportError, result, usageError } from '../cli/runtime.js';

/** The command line's words after the program. */
export { args };
// Arguments after the `--` option terminator are operands, never options.
const optionEnd = args.indexOf('--');
const optionWords = args.slice(0, optionEnd < 0 ? args.length : optionEnd);

// In --json mode, Commander's help/version text (several writes) is collected
// here and printed once as a single JSON document after parsing.
let capturedOutput = '';

function commandPath(cmd: Command): string {
  const parts: string[] = [];
  let current: Command | null = cmd;
  while (current && current.parent) {
    parts.unshift(current.name());
    current = current.parent;
  }
  return parts.join(' ');
}

export interface ProgramSetup {
  description: string;
  /** Help text after the command list. */
  helpAfter: string;
  /** Commands that never talk to the server, by path (`docs list`): they skip the server check. */
  offline: ReadonlySet<string>;
  /** Throw a usage error (exit 2) when the server address is missing or invalid. */
  checkServer: () => void;
}

/** The `struct` program, before any command is registered (subcommands inherit its settings). */
export function createProgram(setup: ProgramSetup): StructCommand {
  const program = new StructCommand();
  program
    .name('struct')
    .description(setup.description)
    .option('--json', 'print machine-readable JSON on stdout, including errors')
    .exitOverride()
    // Every network command talks to the server: an invalid server address is a usage error
    // (exit 2). Offline commands skip the check.
    .hook('preAction', (_thisCommand, actionCommand) => {
      const path = commandPath(actionCommand);
      const localCheck = path === 'observations check' && actionCommand.opts().scope === undefined;
      if (!localCheck && !setup.offline.has(path) && !path.startsWith('profile ')) {
        prepare(path);
        setup.checkServer();
      }
    })
    .configureOutput({
      writeOut: (text) => {
        if (isJsonOutput()) {
          capturedOutput += text;
        } else {
          process.stdout.write(text);
        }
      },
      // Commander's own error text repeats what was typed, which can be a pasted secret: it is
      // never printed. main() prints fixed text chosen by the error's code instead.
      outputError: () => undefined,
    })
    .addHelpText('after', setup.helpAfter);
  registerProfiles(program);
  return program;
}

/** Parse the command line, report the outcome, and exit once stdout drains. */
export function runProgram(program: Command): void {
  async function main(): Promise<number> {
    try {
      // Commander otherwise prints a parent's help for an unknown child with
      // --help. Resolve paths against the selected tree, including nested help.
      const words = optionWords.filter((word) => word !== '--json');
      const help = words[0] === 'help';
      if (help || words.includes('--help') || words.includes('-h')) {
        let node = program;
        for (const word of words.slice(help ? 1 : 0)) {
          if (word.startsWith('-')) break;
          const child = node.commands.find((command) => command.name() === word);
          if (!child) {
            if (!help && node.registeredArguments.length) break;
            throw usageError(`Unknown command for this mode. Run ${terminalCommand()} --help.`);
          }
          node = child;
        }
        if (help) {
          node.outputHelp();
          result({ help: capturedOutput.trimEnd() });
          return ExitCode.Success;
        }
      }
      await program.parseAsync(args, { from: 'user' });
      return ExitCode.Success;
    } catch (error) {
      if (error instanceof CommanderError) {
        // Help and version exit 0; every other parse failure is a usage error.
        if (error.exitCode === 0) {
          result({ help: capturedOutput.trimEnd() });
          return ExitCode.Success;
        }
        const message = commanderErrorMessage(error, failingCommand());
        if (isJsonOutput()) {
          return reportError(usageError(message));
        }
        // A missing subcommand already printed the command's help.
        if (error.code !== 'commander.help') {
          process.stderr.write(`error: ${message}\n`);
        }
        return ExitCode.Usage;
      }
      return reportError(error);
    }
  }

  // Exit once stdout drains: OAuth helpers can leave idle handles open.
  void main().then((code) => {
    process.stdout.write('', () => process.exit(code));
  });
}
