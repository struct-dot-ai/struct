/** The hosted Struct CLI's wording for the shared observability commands (see `EditionText`). */

import type { EditionText } from '../observability/edition.js';
import { selectedCommand } from '../config/target.js';

export const CLOUD_TEXT: EditionText = {
  docsDescription:
    'Read Struct documentation offline (list, search, or print a topic such as observations or sil)',
  docsExamples: `
Examples:
  struct docs list
  struct docs quickstart
  struct docs observations
  struct docs sil
  struct docs search heartbeat`,
  docsListExamples: `${selectedCommand()} docs quickstart, ${selectedCommand()} docs sil`,
  monitorsHelpBefore: '',
  monitorsHelpAfter: `
Creating, changing and deleting need the configure level (\`struct whoami --json\` shows yours).`,
  monitorFirings: 'List open firings across the workspace or history for a monitor',
  monitorFiringsAll: 'include ended firings (past 24 hours across the workspace by default)',
  monitoringScope: 'workspace',
  monitoringCommand: 'struct',
  dashboardAccess: 'During preview, dashboard availability depends on your workspace.',
  dashboardVisibility:
    "With your own login a new dashboard is private to you; an API key's is shared with your team.",
  syntheticAccess: 'Everything but `list` and\n`get` needs the configure permission.',
  groupsDescription:
    'Named sets of Slack channels, PagerDuty services, webhooks, iMessage recipients and SMS numbers that Struct monitors send to',
  groupsHelp: `
A monitor sends to the groups in its notificationGroupIds next to its own channels (see
\`struct monitors update\`). Create and update take flags for Slack channels, PagerDuty services,
iMessage recipients and SMS numbers, or the API's group JSON with --file <path> (or --file - for stdin). Slack
destinations accept channel ids (C0123ABCDE), #names (#alerts) or Slack links; Struct resolves
and stores the canonical channel id (invite the bot to private channels first). PagerDuty services
use the workspace's PagerDuty connection (\`struct connect pagerduty\`, listed with
\`struct notification-groups pagerduty-services\`), or a manual Events API v2 routingKey via --file.
Webhooks, which
need --file, take an https url and an optional hmacSecret and headers, shown masked once saved.
An iMessage recipient is a member who connected iMessage, by email, or an iMessage group
chat Struct is in, by chat id (only someone in the chat can add it); find both with
\`struct notification-groups imessage-recipients\`. Their Struct teammate texts each alert in its own
words; --investigate has it start looking into each one. iMessage repeats are at least 15m apart.
SMS numbers are E.164 numbers a current member verified (\`struct phone-numbers add\`, or an admin's
\`struct phone-numbers add <number> --for <email>\` that the member verifies from its link;
\`struct phone-numbers list --workspace\` lists them). Each gets fixed one-way texts: the firing,
repeats and the all-clear.
Creating, changing, testing and deleting need the configure level; a group a monitor uses can't be deleted.

  struct notification-groups create --name On-call --channel '#on-call' --repeat 1h
  struct notification-groups create --name PagerDuty --pagerduty-service P123ABC
  struct notification-groups pagerduty-services --json
  struct notification-groups test <id> --json
  struct notification-groups create --name Pager --imessage alice@acme.dev --investigate
  struct notification-groups create --name Phones --sms +14155550100 --channel C0123ABCDE
  struct notification-groups update <id> --add-channel '#alerts' --remove-channel C0123ABCDE
  struct notification-groups update <id> --add-pagerduty-service P123ABC --remove-pagerduty-service P999XYZ
  struct notification-groups update <id> --add-imessage bob@acme.dev --remove-imessage alice@acme.dev
  struct notification-groups update <id> --sms +14155550100 --sms +14155550199
  struct notification-groups list --query payments`,
  groupChannel: 'a Slack channel id, #name or link to send to; repeat for more',
  groupAddChannel: 'add a Slack channel (id, #name or link); repeat for more',
  groupCreateRepeat:
    'remind the channels, PagerDuty services, iMessage recipients and SMS numbers this often while an alert is still firing, at most 3 times: whole minutes or hours, at least 1m (default: no reminders)',
  groupUpdateRepeat:
    'remind the added channels, PagerDuty services, iMessage recipients and the --sms numbers this often while still firing, at most 3 times: whole minutes or hours, at least 1m (default: no reminders)',
  groupCreateFileOrFlags:
    'Give the group as --file or as flags (--name, --channel, --pagerduty-service, --imessage, --sms), not both.',
  groupCreateNeeds:
    `${selectedCommand()} notification-groups create needs --name and at least one --channel <channel-id>, ` +
    '--pagerduty-service <service-id>, --imessage <email>, --imessage-chat <chat-id> or --sms <number> (or --file). Find channel ids ' +
    `with \`${selectedCommand()} slack channels list\`, PagerDuty services with ` +
    `\`${selectedCommand()} notification-groups pagerduty-services\`, iMessage recipients with ` +
    `\`${selectedCommand()} notification-groups imessage-recipients\` and verified numbers with ` +
    `\`${selectedCommand()} phone-numbers list --workspace\`.`,
  groupUpdateRepeatNeeds:
    '--repeat sets the interval of the --add-channel, --add-pagerduty-service, --add-imessage and --sms destinations; give one with it.',
  keysDescription: 'Manage API keys for SDKs, deployments and automation (workspace admins)',
  keysHelp: `
For a claimed workspace, run \`struct login --admin\` as a workspace admin. A login without
the admin permission gets admin_login_required (exit 4); a non-admin gets admin_required.
Before claim, use \`struct keys ingest create --name sdk\` (every service and environment)
or \`struct keys deploy create --name ci\` once the workspace is activated.
Use \`struct keys api create --help\` for scope presets, including automation for MCP.
Lists never include secrets. Create prints the key once (only stdout line, or "token"
with --json). Keep every key out of frontend code and source control.`,
  apiKeyScopes:
    'what the key may do (repeat for more). Deployments: deployments:write. Runtime SDK: telemetry:write, observations:read. Workspace automation: workspace:read, telemetry:read, monitors:read, monitors:write, observations:publish, dashboards:read, dashboards:write. Runtime SDK and workspace automation scopes cannot be combined on the same key',
  keysScope: ' in this workspace',
  observationsOfflineDocs: '  struct docs observations\n  struct docs sil',
  observationsStatus:
    'Read scope revisions, delivery status, an Observation page or a baseline snapshot',
  observationsHistory:
    'List who changed Observations and when, newest first: publications; --drafts adds unpublished drafts',
  observationsShowRecipe: `${selectedCommand()} docs observations`,
  observationsGuideDocs: 'Full offline docs: `struct docs observations` and `struct docs sil`.',
};
