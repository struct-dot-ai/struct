/**
 * Commander's parse errors as fixed text chosen by the error's `code`.
 *
 * Commander's own messages repeat what was typed (an unknown option, a rejected value), and that
 * can be a pasted secret, on one line or several. So nothing from Commander's message is ever
 * printed. Where a message names an option or argument, the name comes from Struct's own
 * registered definitions: Commander's message is only compared against texts built from those
 * definitions, to tell which one it is about.
 */

import { Command, type CommanderError, type ErrorOptions, type Option } from 'commander';
import { selectedCommand } from '../config/target.js';

const NOT_REPEATED = 'not repeated, in case it holds a secret';

// The command whose parse failed: Commander raises each parse error from that command's own
// error(), so its registered options and arguments, not a same-named one elsewhere, name it.
let failing: Command | null = null;

/** `Command` that records which command raised a parse error. Subcommands are created as it too. */
export class StructCommand extends Command {
  override createCommand(name?: string): Command {
    return new StructCommand(name);
  }

  override error(message: string, errorOptions?: ErrorOptions): never {
    // eslint-disable-next-line @typescript-eslint/no-this-alias -- recorded for the error report
    failing = this;
    return super.error(message, errorOptions);
  }
}

/** The command the last parse error came from (null before any). */
export function failingCommand(): Command | null {
  return failing;
}

function optionName(option: Option): string {
  return option.long ?? option.short ?? option.flags;
}

function allowed(choices: readonly string[] | undefined): string {
  return choices?.length ? `. Allowed: ${choices.join(', ')}` : '';
}

/**
 * The usage-error text for a Commander parse error (without the `error: ` prefix). `command` is
 * the command that raised it (`failingCommand()`); only its own definitions name anything.
 */
export function commanderErrorMessage(error: CommanderError, command: Command | null): string {
  const message = error.message;
  const options = command ? [...command.options] : [];
  const registeredArguments = command ? [...command.registeredArguments] : [];
  const option = (matches: (candidate: Option) => boolean) => options.find(matches);
  switch (error.code) {
    case 'commander.help':
      return `missing command. Run \`${selectedCommand()} --help\` for usage.`;
    case 'commander.unknownCommand':
      return `unknown command (${NOT_REPEATED}). Run \`${selectedCommand()} --help\` for commands.`;
    case 'commander.unknownOption':
      return `unknown option (${NOT_REPEATED}). Run the command with --help for its options.`;
    case 'commander.excessArguments':
      return `unexpected argument (${NOT_REPEATED}). Run the command with --help for its usage.`;
    case 'commander.missingArgument': {
      const argument = registeredArguments.find(
        (candidate) => message === `error: missing required argument '${candidate.name()}'`
      );
      return argument
        ? `missing required argument <${argument.name()}>.`
        : 'a required argument is missing. Run the command with --help for its usage.';
    }
    case 'commander.optionMissingArgument': {
      const found = option(
        (candidate) => message === `error: option '${candidate.flags}' argument missing`
      );
      return found
        ? `missing value for ${optionName(found)}.`
        : 'an option is missing its value. Run the command with --help for its options.';
    }
    case 'commander.missingMandatoryOptionValue': {
      const found = option(
        (candidate) => message === `error: required option '${candidate.flags}' not specified`
      );
      return found
        ? `required option ${optionName(found)} is missing.`
        : 'a required option is missing. Run the command with --help for its options.';
    }
    case 'commander.conflictingOption': {
      for (const first of options) {
        for (const second of options) {
          if (
            message ===
            `error: option '${first.flags}' cannot be used with option '${second.flags}'`
          ) {
            return `${optionName(first)} cannot be used with ${optionName(second)}.`;
          }
        }
      }
      return 'two of these options cannot be used together. Run the command with --help.';
    }
    case 'commander.invalidArgument': {
      const found = option((candidate) =>
        message.startsWith(`error: option '${candidate.flags}' argument `)
      );
      if (found) {
        return `invalid value for ${optionName(found)} (${NOT_REPEATED})${allowed(found.argChoices)}.`;
      }
      const argument = registeredArguments.find((candidate) =>
        message.includes(` is invalid for argument '${candidate.name()}'.`)
      );
      if (argument) {
        return `invalid value for <${argument.name()}> (${NOT_REPEATED})${allowed(argument.argChoices)}.`;
      }
      return `invalid value (${NOT_REPEATED}). Run the command with --help for its usage.`;
    }
    default:
      return `the command line could not be read (${NOT_REPEATED}). Run \`${selectedCommand()} --help\` for usage.`;
  }
}
