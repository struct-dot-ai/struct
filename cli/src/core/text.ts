/** Self-hosted wording for the shared observability commands (see `EditionText`). */

import type { EditionText } from '../observability/edition.js';
import { SLACK_BOT_TOKEN_ENV } from './slack-token.js';
import { selectedCommand } from '../config/target.js';

export const CORE_TEXT: EditionText = {
  docsDescription: 'Read Struct documentation offline (list, search, or print a topic such as sil)',
  docsExamples: `
Examples:
  struct docs list
  struct docs sil
  struct docs quick-start
  struct docs search overlay`,
  docsListExamples: `${selectedCommand()} docs sil, ${selectedCommand()} docs keys`,
  monitorsHelpBefore: '',
  monitorsHelpAfter: '',
  monitorFirings: 'List open firings across all monitors, or the history of one monitor',
  monitorFiringsAll: 'include ended firings (past 24 hours across all monitors by default)',
  monitoringScope: 'installation',
  monitoringCommand: selectedCommand(),
  dashboardAccess: `Reading requires dashboards:read and saving requires dashboards:write.
Deleting and restoring require administrator access.`,
  dashboardVisibility: `A new dashboard is private with a personal login or administrator key,
shared with a scoped API key.`,
  syntheticAccess: `Use monitors:read to list and get checks, and
monitors:write as well to clear notifications on an alert. Other actions require
administrator access. Saving headers needs a server encryption key.
\`enable\` and \`disable\` change the schedule before updating the alert. If the alert
fails to save, fix the alert error and run the same command again.`,
  groupsDescription:
    'Named sets of Slack channels, webhooks and PagerDuty receivers that Struct monitors send to',
  groupsHelp: `
A monitor sends to the groups in its notificationGroupIds next to its own channels (see
\`struct monitors update\`). Create and update take flags for Slack channels, or the API's group
JSON with --file <path> (or --file - for stdin). A Slack channel is its id (C0123ABCDE) or a Slack
link that holds it; Struct does not look channel names up.

Struct posts to Slack with your own Slack app: each Slack channel holds the app's bot token
(xoxb-...). The channels a command's flags add take it from --slack-bot-token-file <path> (- for
stdin), or else from ${SLACK_BOT_TOKEN_ENV} in the CLI's environment; the server does not read
that variable. One command gives every channel it adds the same token: give channels different
tokens with --file, each in its destination's botToken. Reads show a token as ********, and an
update keeps the stored tokens of the channels it keeps. \`struct notification-groups test <id>\`
posts to every channel and shows Slack's reason for a channel or token it refuses.

Webhooks and PagerDuty destinations need --file: a webhook takes an https url and an optional
hmacSecret and headers; a PagerDuty destination takes a 32-character Events API v2 routingKey and
an optional region (us or eu) and label. Secrets are shown masked once saved. A group a monitor uses
can't be deleted.

  struct notification-groups create --name On-call --channel C0123ABCDE --slack-bot-token-file ~/slack-bot-token --repeat 1h
  struct notification-groups test <id> --json
  struct notification-groups update <id> --add-channel C0456FGHIJ --slack-bot-token-file ~/slack-bot-token --remove-channel C0123ABCDE
  struct notification-groups list --query payments`,
  groupChannel: 'a Slack channel id, or a Slack link that holds it, to send to; repeat for more',
  groupAddChannel: 'add a Slack channel (its id, or a Slack link that holds it); repeat for more',
  groupCreateRepeat:
    'remind the channels this often while an alert is still firing, at most 3 times: whole minutes or hours, at least 1m (default: no reminders)',
  groupUpdateRepeat:
    'remind the added channels this often while still firing, at most 3 times: whole minutes or hours, at least 1m (default: no reminders)',
  groupCreateFileOrFlags:
    'Give the group as --file or as flags (--name, --channel, --slack-bot-token-file), not both.',
  groupCreateNeeds:
    `${selectedCommand()} notification-groups create needs --name and at least one --channel <channel-id> ` +
    '(or --file, which can also name webhooks).',
  groupUpdateRepeatNeeds:
    '--repeat sets the interval of the --add-channel destinations; give one with it.',
  keysDescription: 'Manage API keys for SDKs and automation',
  keysHelp: `
Use \`struct keys api create --help\` for scope presets. The sdk preset sends telemetry
and reads configured Observations for --grant pairs or, with --all-services, every pair.
The ingest shortcut keeps its default of every service and environment.
Lists never include secrets. Create prints the key once (only stdout line, or "token"
with --json). Keep every key out of frontend code and source control.`,
  apiKeyScopes:
    'what the key may do (repeat for more). Runtime SDK: telemetry:write, observations:read. Automation: telemetry:read, monitors:read, monitors:write, observations:publish, dashboards:read, dashboards:write. Runtime SDK and automation scopes cannot be combined on the same key',
  keysScope: '',
  observationsOfflineDocs: '  struct docs sil',
  observationsStatus:
    'Read scope revisions, delivery status, an Observation page or a baseline snapshot',
  observationsHistory:
    'List who changed Observations and when, newest first: publications; --drafts adds unpublished drafts',
  observationsShowRecipe: `${selectedCommand()} observations guide`,
  observationsGuideDocs: 'Full offline docs: `struct docs sil`.',
};
