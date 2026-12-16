/**
 * How the GitHub deploy webhook's state reads in text output, shared by `struct deploys` and
 * `struct github deploy-webhook`. A hook that exists on GitHub but does not deliver deploys
 * says what is wrong with it rather than "not created".
 */

import type { GitHubDeploymentWebhookStatusHookIssue } from '../generated/cloud.js';

export const WEBHOOK_ISSUE_LABELS: Record<
  NonNullable<GitHubDeploymentWebhookStatusHookIssue>,
  string
> = {
  inactive: 'present but inactive',
  missing_events: 'present but missing workflow_run events',
  old_url: 'present but uses an old URL',
  unverified_secret: 'present but its signing secret is unverified',
};

const WEBHOOK_READY = new Set(['created', 'updated', 'already_present']);

export interface WebhookState {
  provisionStatus: string;
  hookIssue?: string | null;
}

/**
 * The webhook's state in words: the hook issue when there is one (and Struct did not just
 * set the hook up), else `statusNames[provisionStatus]`, else the status itself.
 */
export function webhookStateText(
  webhook: WebhookState,
  statusNames: Record<string, string> = {}
): string {
  const issue =
    webhook.hookIssue && !WEBHOOK_READY.has(webhook.provisionStatus)
      ? (WEBHOOK_ISSUE_LABELS as Record<string, string>)[webhook.hookIssue]
      : undefined;
  return (
    issue ?? statusNames[webhook.provisionStatus] ?? webhook.provisionStatus.replace(/_/g, ' ')
  );
}
