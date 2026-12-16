/**
 * `struct deploys ...`: choose and show how deploys reach Struct (the deploy
 * signal Auto Monitors starts from).
 *
 * `setup` is one server operation that saves the choice and provisions what it
 * needs (for a workflow, the repository webhook). Responses never contain the
 * webhook URL or signing secret: org admins see those only in the web app.
 * Deploy keys for the webhook source are created by org admins (keys commands
 * are a separate area).
 */

import chalk from 'chalk';
import {
  getManagedMonitorsDeploySignalManagedMonitorsDeploySignalGet,
  listGithubDeploymentWorkflowsSettingsGithubDeploymentWorkflowsGet,
  listDeployments,
  listManagedMonitorsEnvironmentsManagedMonitorsEnvironmentsGet,
  setManagedMonitorsDeploySignalManagedMonitorsDeploySignalPut,
} from '../generated/cloud.js';
import type {
  GitHubDeploymentWebhookStatus,
  ManagedMonitorsDeploySignal,
  ManagedMonitorsDeploySignalUpdateSource,
  ListDeploymentsParams,
} from '../generated/cloud.js';
import { callSetupApi, setupCredential } from '../api/automonitors.js';
import { callSetup } from '../api/setup.js';
import { resolveCredential } from '../auth/credentials.js';
import { integerOption, isRepository, parseSince } from '../cli/validation.js';
import { info, isJsonOutput, plainText, result, usageError } from '../cli/runtime.js';
import { webhookStateText } from '../cli/webhook-status.js';
import { DEPLOY_SOURCE_LABELS } from './automonitors.js';

/** CLI words for the three sources, mapped to the API's values. */
export const DEPLOY_SETUP_SOURCES = {
  github: 'github',
  workflow: 'github_workflow',
  webhook: 'custom',
} as const satisfies Record<string, ManagedMonitorsDeploySignalUpdateSource>;

export type DeploySetupSource = keyof typeof DEPLOY_SETUP_SOURCES;

function webhookText(webhook: GitHubDeploymentWebhookStatus): string {
  return `Webhook: ${webhookStateText(webhook)}${webhook.repository ? ` on ${webhook.repository}` : ''}`;
}

function signalText(signal: ManagedMonitorsDeploySignal): string {
  const lines = [
    `Deploys: ${DEPLOY_SOURCE_LABELS[signal.source] ?? signal.source} (environment ${signal.environment})`,
  ];
  if (signal.source === 'github_workflow') {
    lines.push(
      `Workflow: ${signal.workflow ? `${signal.workflow.path}${signal.workflow.name ? ` (${signal.workflow.name})` : ''}` : 'not chosen'}`
    );
    if (signal.webhook) {
      lines.push(webhookText(signal.webhook));
    }
  }
  lines.push(`Ready: ${signal.ready ? 'yes' : 'no'}`);
  return lines.join('\n');
}

function printSignal(signal: ManagedMonitorsDeploySignal): void {
  result(signal, signalText(signal));
  if (signal.detail && !isJsonOutput()) {
    info(signal.ready ? signal.detail : chalk.yellow(signal.detail));
  }
}

export async function deploysShowCommand(): Promise<void> {
  printSignal(
    await callSetupApi(
      getManagedMonitorsDeploySignalManagedMonitorsDeploySignalGet,
      await setupCredential()
    )
  );
}

export interface DeploysListOptions {
  repo?: string;
  env?: string;
  status?: ListDeploymentsParams['status'];
  since?: string;
  until?: string;
  limit?: string;
  page?: string;
}

export async function deploysListCommand(options: DeploysListOptions): Promise<void> {
  if (options.repo !== undefined && !isRepository(options.repo)) {
    throw usageError('--repo must be a GitHub repository in owner/name form.');
  }
  const limit = integerOption('--limit', options.limit, 1, 100) ?? 25;
  const page = integerOption('--page', options.page, 1, 100_000) ?? 1;
  const now = Date.now();
  const params: ListDeploymentsParams = {
    repository: options.repo,
    environment: options.env,
    status: options.status,
    since: options.since === undefined ? undefined : parseSince(options.since, now),
    until: options.until === undefined ? undefined : parseSince(options.until, now, '--until'),
    limit,
    offset: (page - 1) * limit,
  };
  const response = await callSetup(
    (request) => listDeployments(params, request),
    await resolveCredential()
  );
  result(
    response,
    response.deployments
      .map(
        (row) =>
          `${row.deployedAt}  ${plainText(row.repository)}  ${plainText(row.environment)}  ${row.status}  ${row.sha}`
      )
      .join('\n')
  );
  if (!isJsonOutput()) {
    if (response.deployments.length === 0) info('No deployments match these filters.');
    if (response.hasMore) info(`More deployments: --limit ${limit} --page ${page + 1}`);
  }
}

export interface DeploysSetupOptions {
  environment?: string;
  workflow?: string;
}

export async function deploysSetupCommand(
  source: DeploySetupSource,
  options: DeploysSetupOptions
): Promise<void> {
  const environment = options.environment?.trim();
  if (environment === '') {
    throw usageError('--environment needs a name, for example production.');
  }
  const workflow = options.workflow?.trim();
  if (workflow === '') {
    throw usageError('--workflow needs a path, for example .github/workflows/deploy.yml.');
  }
  const credential = await setupCredential();
  const signal = await callSetupApi(
    (request) =>
      setManagedMonitorsDeploySignalManagedMonitorsDeploySignalPut(
        {
          source: DEPLOY_SETUP_SOURCES[source],
          ...(environment ? { environment } : {}),
          ...(workflow ? { workflowPath: workflow } : {}),
        },
        request
      ),
    credential
  );
  printSignal(signal);
}

export async function deploysWorkflowsListCommand(): Promise<void> {
  const listing = await callSetupApi(
    listGithubDeploymentWorkflowsSettingsGithubDeploymentWorkflowsGet,
    await setupCredential()
  );
  const lines = listing.workflows.map(
    (w) =>
      `${w.path}  ${w.name}${w.path === listing.recommendedWorkflowPath ? '  (recommended)' : ''}${
        w.path === listing.selectedWorkflowPath ? '  (selected)' : ''
      }`
  );
  result(listing, lines.length ? lines.join('\n') : (listing.detail ?? 'No workflows found.'));
}

export async function deploysEnvironmentsListCommand(options: {
  query?: string;
  limit?: string;
}): Promise<void> {
  const limit = options.limit === undefined ? 20 : Number(options.limit);
  if (!Number.isInteger(limit) || limit < 1 || limit > 50) {
    throw usageError('--limit must be a whole number from 1 to 50.');
  }
  const credential = await setupCredential();
  const listing = await callSetupApi(
    (request) =>
      listManagedMonitorsEnvironmentsManagedMonitorsEnvironmentsGet(
        { ...(options.query ? { q: options.query } : {}), limit },
        request
      ),
    credential
  );
  // A non-blank query searches with the server's own cap (50, for the web
  // typeahead) whatever the limit, so the CLI enforces --limit itself.
  listing.environments = listing.environments.slice(0, limit);
  result(
    listing,
    listing.environments.length
      ? listing.environments.map((e) => e.name).join('\n')
      : 'No GitHub environments found. Any name works for the workflow and webhook sources.'
  );
}
