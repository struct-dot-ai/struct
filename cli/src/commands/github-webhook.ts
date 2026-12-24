/**
 * `struct github deploy-webhook show|create|rotate`: the GitHub repository webhook that tells
 * Struct when a deploy workflow run finishes (`workflow_run` events on the default repository).
 *
 * - Workspace admin actions: a workspace admin whose login has the admin permission
 *   (`struct login --admin`); see [admin](../api/admin.ts).
 * - `show` never creates anything. The payload URL names the workspace and is not a
 *   credential; Struct never returns any part of the signing secret on a read, only a short
 *   fingerprint that changes when the secret is rotated. `create` makes or repairs the hook;
 *   Struct returns the full secret only when it makes new credentials (`credentialsRevealed`).
 *   `rotate` replaces the secret: deliveries stop until GitHub has the new one, so it asks
 *   first in a terminal and needs `--yes` elsewhere. Struct updates the hook on GitHub itself
 *   when the GitHub App may; otherwise paste the payload URL and secret into the repository's
 *   webhook. A revealed secret is printed once, on stdout only; nothing is kept on disk.
 */

import type { AxiosRequestConfig, AxiosResponse } from 'axios';
import {
  ensureGithubDeploymentWebhookSettingsGithubDeploymentWebhookPost,
  getGithubDeploymentWebhookSettingsGithubDeploymentWebhookGet,
  rotateGithubDeploymentWebhookSecretSettingsGithubDeploymentWebhookRotatePost,
} from '../generated/cloud.js';
import type { GitHubDeploymentWebhookSetup } from '../generated/cloud.js';
import { callAdmin } from '../api/admin.js';
import { ApiError } from '../api/errors.js';
import { type Credential, resolveCredential } from '../auth/credentials.js';
import { CliError, confirm, info, isJsonOutput, plainText, result } from '../cli/runtime.js';
import { webhookStateText } from '../cli/webhook-status.js';
import { selectedCommand, terminalCommand } from '../config/target.js';
import { TIMEOUTS } from '../constants.js';

const STATUS_NAMES: Record<string, string> = {
  created: 'created on GitHub',
  updated: 'updated on GitHub',
  already_present: 'set up on GitHub',
  not_created: 'not created yet',
  needs_permission: 'not created: the GitHub App cannot manage webhooks',
  no_repository: 'no default repository',
  // Not only GitHub refusals: also a failed read, a timeout, or a stored secret Struct cannot
  // read (GitHub is not called then). The detail line says which.
  error: 'needs attention, see Detail',
};

/**
 * Options for a create or rotation: they wait the server's provisioning budget plus a
 * margin, not the default request timeout, because new credentials are saved first and are
 * shown only in this one answer.
 */
export function webhookChangeOptions(request: AxiosRequestConfig): AxiosRequestConfig {
  return { ...request, timeout: TIMEOUTS.WEBHOOK_CHANGE_MS };
}

/** Errors after which Struct may still have saved new credentials (no answer, or a 5xx). */
function outcomeUnknown(error: unknown): boolean {
  if (error instanceof ApiError) return error.status >= 500;
  return error instanceof CliError && error.code === 'network_error';
}

async function webhookCall(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<GitHubDeploymentWebhookSetup>>,
  credential: Credential,
  { changes = false }: { changes?: boolean } = {}
): Promise<GitHubDeploymentWebhookSetup> {
  try {
    // Never retried: a second rotation would replace the credentials again.
    return await callAdmin(operation, credential, 'the GitHub deploy webhook');
  } catch (error) {
    if (error instanceof ApiError && error.status === 404) {
      throw new CliError(
        'github_not_connected',
        'This workspace has no GitHub connection. Connect GitHub in the Struct web app first.'
      );
    }
    if (changes && outcomeUnknown(error)) {
      const cause = error as CliError;
      throw new CliError(
        cause.code,
        `${cause.message} Struct may still have saved new webhook credentials: run ` +
          `\`${terminalCommand()} github deploy-webhook show\` to check, and if they changed, run ` +
          `\`${terminalCommand()} github deploy-webhook rotate\` to get a fresh secret (it is shown only once).`,
        cause.exitCode,
        cause.details
      );
    }
    throw error;
  }
}

function describe(setup: GitHubDeploymentWebhookSetup): string {
  const lines = [
    `Repository: ${setup.repository ? plainText(setup.repository) : 'none (choose a default repository first)'}`,
    `Webhook: ${webhookStateText(setup, STATUS_NAMES)} (${[setup.provisionStatus, setup.hookIssue].filter(Boolean).join(', ')})`,
  ];
  if (setup.provisionDetail) lines.push(`Detail: ${plainText(setup.provisionDetail)}`);
  lines.push(`Events: ${setup.events.join(', ')}`, `Content type: ${setup.contentType}`);
  if (setup.payloadUrl) lines.push(`Payload URL: ${setup.payloadUrl}`);
  if (setup.secret) lines.push(`Secret: ${setup.credentialsRevealed ? setup.secret : 'hidden'}`);
  if (setup.secretFingerprint)
    lines.push(`Secret fingerprint: ${plainText(setup.secretFingerprint)}`);
  return lines.join('\n');
}

function output(setup: GitHubDeploymentWebhookSetup): void {
  if (isJsonOutput()) {
    result(setup);
    return;
  }
  result(null, describe(setup));
  if (setup.credentialsRevealed) {
    const manual = !['created', 'updated', 'already_present'].includes(setup.provisionStatus);
    info(
      manual
        ? 'Add this payload URL and secret to the repository webhook on GitHub now. The secret is shown only once; `show` still prints the URL.'
        : 'Struct set these on GitHub. The secret is shown only once; `show` still prints the URL.'
    );
  }
}

export async function githubWebhookShowCommand(): Promise<void> {
  const credential = await resolveCredential();
  const setup = await webhookCall(
    (request) => getGithubDeploymentWebhookSettingsGithubDeploymentWebhookGet(request),
    credential
  );
  output(setup);
  if (!isJsonOutput() && !setup.secret) {
    info(`Create it with \`${selectedCommand()} github deploy-webhook create\`.`);
  }
}

export async function githubWebhookCreateCommand(): Promise<void> {
  const credential = await resolveCredential();
  output(
    await webhookCall(
      (request) =>
        ensureGithubDeploymentWebhookSettingsGithubDeploymentWebhookPost(
          webhookChangeOptions(request)
        ),
      credential,
      { changes: true }
    )
  );
}

export interface GithubWebhookRotateOptions {
  yes?: boolean;
}

export async function githubWebhookRotateCommand(
  options: GithubWebhookRotateOptions
): Promise<void> {
  // One credential for the prompt and the write: the rotation must reach the workspace the
  // person confirmed, whatever another terminal selects meanwhile.
  const credential = await resolveCredential();
  if (!options.yes) {
    const proceed = await confirm(
      'Replace the deploy webhook secret? Deliveries stop until GitHub has the new one.',
      'Pass --yes to rotate it.'
    );
    if (!proceed) {
      info('Nothing changed.');
      result({ rotated: false });
      return;
    }
  }
  output(
    await webhookCall(
      (request) =>
        rotateGithubDeploymentWebhookSecretSettingsGithubDeploymentWebhookRotatePost(
          webhookChangeOptions(request)
        ),
      credential,
      { changes: true }
    )
  );
}
