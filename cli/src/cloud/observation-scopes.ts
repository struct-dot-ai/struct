import type { Command } from 'commander';
import {
  archiveObservationScope,
  getObservationScope,
} from '../generated/cloud.js';
import { callSetup } from '../api/setup.js';
import { resolveCredential } from '../auth/credentials.js';
import { CliError, confirm, plainText, result } from '../cli/runtime.js';
import { selectedCommand } from '../config/target.js';
import { checkId } from '../commands/observations.js';

export function registerObservationScopeArchive(observations: Command, scopes: Command): void {
  scopes.option('--include-archived', 'include archived scopes and mark them in the list');
  observations
    .command('archive-scope')
    .description('Hide an empty Observation scope without deleting its history or changing SDKs')
    .argument('<scope-id>', 'scope ID returned by scopes')
    .option('--yes', 'archive without asking for confirmation')
    .addHelpText(
      'after',
      '\nRemove all baseline Observations, end or wait out temporary overlays and previews, and wait for the empty configuration to be ready. A new successful publish reopens the same scope.'
    )
    .action(async (id: string, options: { yes?: boolean }) => {
      checkId(id);
      const credential = await resolveCredential();
      const scope = await callSetup((request) => getObservationScope(id, request), credential);
      const pair = `${plainText(scope.serviceName)} / ${plainText(scope.environment)}`;
      if (
        !options.yes &&
        !(await confirm(
          `Archive ${pair}? The history will be kept.`,
          'Pass --yes to archive without asking.'
        ))
      ) {
        throw new CliError('cancelled', 'Nothing was archived.');
      }
      const archived = await callSetup(
        (request) =>
          archiveObservationScope(
            id,
            {
              expectedHeadRevision: scope.headRevision,
              expectedArchiveVersion: scope.archiveVersion ?? 0,
            },
            request
          ),
        credential
      );
      result(
        archived,
        `Archived ${pair} (${id}). Read its history with: ${selectedCommand()} observations history ${id}\nA new successful publish reopens this scope.`
      );
    });
}
