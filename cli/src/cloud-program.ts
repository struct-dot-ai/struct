/**
 * Struct CLI
 */

import { Argument, Command, Option } from 'commander';
import { createRequire } from 'module';

const require = createRequire(import.meta.url);
const packageJson = require('../package.json');

import { quickstartCommand } from './commands/docs.js';
import { registerFeedbackCommand } from './commands/feedback.js';
import { initCommand, type InitOptions } from './commands/init.js';
import { loginCommand, type LoginOptions } from './commands/login.js';
import {
  MEMBER_ROLES,
  type MemberRole,
  membersInviteCommand,
  type MembersInviteOptions,
  membersInvitesListCommand,
  membersInvitesRevokeCommand,
  membersListCommand,
  membersRemoveCommand,
  type MembersRemoveOptions,
  membersSetRoleCommand,
} from './commands/members.js';
import {
  ADMINS_ONLY_VALUES,
  connectionsAccessGetCommand,
  connectionsAccessSetCommand,
  type ConnectionsAccessSetOptions,
} from './commands/settings.js';
import {
  phoneNumbersAddCommand,
  phoneNumbersCancelCommand,
  phoneNumbersListCommand,
  phoneNumbersPendingCommand,
  phoneNumbersRemoveCommand,
  phoneNumbersVerifyCommand,
  type PhoneNumbersAddOptions,
  type PhoneNumbersListOptions,
  type PhoneNumbersVerifyOptions,
} from './commands/phone-numbers.js';
import {
  collectorInstallCommand,
  type CollectorInstallOptions,
  collectorPresetsCommand,
  PLATFORMS as COLLECTOR_PLATFORMS,
} from './commands/collector.js';
import { logoutCommand, type LogoutOptions } from './commands/logout.js';
import { whoamiCommand } from './commands/whoami.js';
import { orgsListCommand, orgsSwitchCommand } from './commands/orgs.js';
import { mcpInstallCommand, mcpUrlCommand, MCP_CLIENTS, type McpClient } from './commands/mcp.js';
import {
  connectCommand,
  CONNECT_PROVIDERS,
  type ConnectOptions,
} from './commands/connect.js';
import { OAUTH_CONNECT_PROVIDERS, registerOAuthConnectCommands } from './commands/oauth-connect.js';
import { registerNotionCommands } from './commands/notion.js';
import { registerMetricPullingCommands } from './commands/metric-pulling.js';
import { registerSyntheticMonitorCommands } from './commands/synthetic-monitors.js';
import {
  registerSkillSourceCommands,
  skillsSearchCommand,
  type SkillsSearchOptions,
} from './commands/skill-sources.js';
import { registerOAuthAppCommands } from './commands/oauth-apps.js';
import {
  automonitorsChannelsAddCommand,
  automonitorsChannelsListCommand,
  automonitorsChannelsRemoveCommand,
  automonitorsChannelsSearchCommand,
  automonitorsChannelsEditCommand,
  automonitorsChannelsDefaultCommand,
  automonitorsChannelsReplayCommand,
  automonitorsMonitorRouteCommand,
  automonitorsCheckCommand,
  automonitorsDisableCommand,
  automonitorsEnableCommand,
  automonitorsProviderSettingsSetCommand,
  automonitorsProvidersCommand,
  automonitorsSettingsGetCommand,
  automonitorsSettingsSetCommand,
  MONITOR_PROVIDERS,
  type SettingsSetOptions,
} from './commands/automonitors.js';
import {
  deploysEnvironmentsListCommand,
  deploysListCommand,
  type DeploysListOptions,
  deploysSetupCommand,
  deploysShowCommand,
  deploysWorkflowsListCommand,
  type DeploysSetupOptions,
} from './commands/deploys.js';
import {
  connectionsCatalogCommand,
  connectionsGrantCommandCommand,
  connectionsListCommand,
  connectionsRemoveCommand,
  connectionsEnableCommand,
  connectionsRotateCommand,
  connectionsSshHostKeyCommand,
  connectionsShowCommand,
  connectionsTestCommand,
  connectionsUpdateCommand,
  type SshHostKeyOptions,
  type UpdateOptions,
} from './commands/connections.js';
import {
  TRIAGE_SOURCES,
  triageGetCommand,
  triageSlackAddCommand,
  triageSlackRemoveCommand,
  triageSlackSetCommand,
  type SlackAddOptions,
  type SlackSetOptions,
  type TriageSource,
} from './commands/triage.js';
import {
  BUILD_CONFIDENCES,
  BUILD_PROVIDERS,
  BUILD_TRIGGERS,
  KEY_PROVIDERS,
  buildAgentKeysRemoveCommand,
  buildAgentKeysSetCommand,
  buildAgentSettingsSetCommand,
  buildAgentSettingsShowCommand,
  type BuildAgentKeysSetOptions,
  type BuildAgentSettingsSetOptions,
} from './commands/build-agent.js';
import {
  buildAgentSecretsListCommand,
  buildAgentSecretsRemoveCommand,
  buildAgentSecretsSetCommand,
  type BuildAgentSecretsSetOptions,
} from './commands/build-agent-secrets.js';
import {
  githubWebhookCreateCommand,
  githubWebhookRotateCommand,
  githubWebhookShowCommand,
  type GithubWebhookRotateOptions,
} from './commands/github-webhook.js';
import {
  NODE_VERSIONS,
  promptDeleteCommand,
  promptSetCommand,
  promptShowCommand,
  reposAddCommand,
  reposAvailableCommand,
  reposListCommand,
  reposRemoveCommand,
  reposSetCommand,
  scriptsDeleteCommand,
  scriptsSetCommand,
  scriptsShowCommand,
  type ContentSetOptions,
  type DeleteOptions,
  type ReposAddOptions,
  type ReposAvailableOptions,
  type ReposSetOptions,
  type ScriptOptions,
} from './commands/build-agent-repos.js';
import {
  structMdEditCommand,
  structMdGenerateCommand,
  structMdShowCommand,
  type StructMdEditOptions,
  type StructMdGenerateOptions,
} from './commands/memory.js';
import {
  automationsCreateCommand,
  automationsDeleteCommand,
  automationsDisableCommand,
  automationsEditCommand,
  automationsEnableCommand,
  automationsListCommand,
  automationsPresetsCommand,
  automationsRunCommand,
  automationsRunsCommand,
  automationsShowCommand,
  type AutomationFlags,
  type DeleteOptions as AutomationDeleteOptions,
  type RunsOptions,
} from './commands/automations.js';
import {
  ARTIFACT_KINDS,
  ARTIFACT_VISIBILITIES,
  artifactsAppendCommand,
  type ArtifactsAppendOptions,
  artifactsAttachmentCommand,
  type ArtifactsAttachmentOptions,
  artifactsCreateCommand,
  type ArtifactsCreateOptions,
  artifactsListCommand,
  type ArtifactVisibilityLevel,
  artifactsVisibilityCommand,
  type ArtifactsVisibilityOptions,
  artifactsPdfCommand,
  artifactsShowCommand,
  artifactsVersionsCommand,
  type ArtifactsListOptions,
  type ArtifactsPdfOptions,
  type ArtifactsShowOptions,
  type ArtifactsVersionsOptions,
} from './commands/artifacts.js';
import { SEARCH_TYPES, searchCommand, type SearchOptions } from './commands/search.js';
import {
  DASHBOARD_VISIBILITIES,
  dashboardsCreateCommand,
  type DashboardsCreateOptions,
  dashboardsDeleteCommand,
  type DashboardsDeleteOptions,
  dashboardsGetCommand,
  type DashboardsGetOptions,
  dashboardsListCommand,
  type DashboardsListOptions,
  dashboardsRestoreCommand,
  dashboardsUpdateCommand,
  type DashboardsUpdateOptions,
} from './commands/dashboards.js';
import {
  skillsCreateCommand,
  skillsDeleteCommand,
  skillsEditCommand,
  skillsListCommand,
  skillsShowCommand,
  type SkillsCreateOptions,
  type SkillsDeleteOptions,
  type SkillsEditOptions,
  type SkillsListOptions,
  type SkillsShowOptions,
} from './commands/skills.js';
import { collectValues } from './cli/validation.js';
import { CLOUD_EDITION, CLOUD_KEYS, CLOUD_TELEMETRY } from './cloud/edition.js';
import { registerObservationScopeArchive } from './cloud/observation-scopes.js';
import { GROUP_RECIPIENTS } from './commands/notification-group-recipients.js';
import { observabilityBaseUrl, serverOrigin } from './config/server.js';
import { API_CONFIG, DEFAULT_API_URL } from './constants.js';
import { useEdition } from './observability/edition.js';
import { args, createProgram, runProgram } from './observability/program.js';
import {
  registerDocsCommands,
  registerKeyCommands,
  registerMonitorCommands,
  registerNotificationGroupCommands,
  registerObservationCommands,
  registerTelemetryCommands,
} from './observability/register.js';


try {
  const origin = serverOrigin();
  if (origin !== DEFAULT_API_URL) {
    console.error(`Struct is using a custom server: ${origin}`);
  }
} catch {
  // Offline commands must still work. Network flows validate their URL before use.
  console.error('STRUCT_API_URL is invalid. Network commands require a valid server URL.');
}
if (API_CONFIG.OBSERVABILITY_BASE_URL?.trim()) {
  try {
    // It receives the login for the observability commands, so say where they go.
    console.error(`Struct is using a custom observability API: ${observabilityBaseUrl().origin}`);
  } catch {
    console.error(
      'STRUCT_OBSERVABILITY_API_URL is invalid. Observability commands require a valid observability API URL.'
    );
  }
}

useEdition(CLOUD_EDITION);

const program = createProgram({
  description: packageJson.description,
  helpAfter: `
Start here (works offline): \`struct quickstart\` or \`struct docs [topic]\` (\`struct docs list\`, \`struct docs search <query>\`).
Language guides: \`struct telemetry guide [topic]\` (queries & monitors) and \`struct observations guide [topic]\` (SIL).
Run \`struct --version\` (or -V) to print the version.
Exit codes: 0 success, 1 error, 2 usage error, 3 check required (SSH host key), 4 authentication required
(auth_required; write_login_required for a read-only login trying a change).
Progress goes to stderr and command data to stdout. With --json, the last
stdout line is the result or {"error":{...}}. Prompts are disabled without a
terminal or when STRUCT_PROMPT_DISABLED is set. STRUCT_TOKEN overrides saved
logins. Use --mode self-hosted --server <origin> with --profile <name> to save a self-hosted login.`,
  // Feedback checks the server only when submitting, not when previewing a report.
  offline: new Set([
    'quickstart',
    'docs',
    'docs list',
    'docs search',
    'observations guide',
    'feedback',
  ]),
  checkServer: () => {
    serverOrigin();
  },
});

program
  .command('quickstart')
  .description('Print the guided agent-led Struct onboarding playbook (works offline)')
  .action(() => {
    quickstartCommand();
  });

registerDocsCommands(program);
registerFeedbackCommand(program, packageJson.version);

program
  .command('login')
  .description('Sign in to Struct and save a login for one workspace')
  .option('--org <workspace>', 'workspace to approve (name or id); fails if another is approved')
  .option('--device', 'sign in with a code on any device instead of a local browser')
  .option('--no-browser', 'print the sign-in link without opening a browser')
  .addOption(
    new Option('--with-token', 'save a token read from stdin instead of signing in').conflicts([
      'device',
      'admin',
    ])
  )
  .option('--timeout <seconds>', 'how long to wait for approval (default: 900)')
  .option(
    '--admin',
    'also ask for the admin permission (API keys including legacy ingest keys, the GitHub deploy webhook, member invitations, role changes and removals; workspace admins)'
  )
  .addHelpText(
    'after',
    `
With --json, the sign-in link is printed first as {"status":"waiting_for_human",...}
on its own line, then the result. Device login requires server support; it is used
with --device, over SSH, on Linux without a display, or when no browser opens. Without
it, automatic selection prints a loopback link that needs a browser able to reach this
machine.`
  )
  .action(async (options: LoginOptions) => {
    await loginCommand(options);
  });

program
  .command('init')
  .description('Create a workspace without an account, for a person to claim (for agents)')
  .option('--name <name>', 'name of the new workspace (1 to 64 characters)')
  .option('--email <address>', 'only a person with this verified email may claim it')
  .option('--timeout <seconds>', 'how long to wait for the claim (default: 900)')
  .option('--no-wait', 'save a temporary login, then exit (--json includes conditional access)')
  .option('--new', 'create another workspace even if this machine has a login or a waiting one')
  .option('--no-browser', 'print the claim link without opening a browser')
  .option(
    '--status',
    'check the claim once (--json includes conditional access while pending), save the login if claimed'
  )
  .addHelpText(
    'after',
    `
Until a person claims the workspace, this CLI holds a temporary key. Once the workspace
is activated, it can query telemetry, publish Observations, set up native monitors and create SDK keys
(\`struct keys ingest create --name sdk\`, all services and environments) and deployment keys
(\`struct keys deploy create --name ci\`). Use --no-wait to test now and run struct init again for handoff.
Before claim, omit --grant. Selected pairs, other scopes, integrations and alert delivery wait for the claim.
With --json the claim link and code are printed only as
{"status":"waiting_for_human","method":"claim",...} on stdout,
never on stderr (the page opens in a browser only for a person at a terminal); a code
that expires is replaced by a new one. Once claimed, the CLI is logged in as the person who claimed it, with the admin
permission. Running it again resumes the workspace nobody has claimed yet; a machine
that already has a Struct login needs --new.`
  )
  .action(async (options: InitOptions) => {
    await initCommand(options);
  });

program
  .command('logout')
  .description('Revoke the selected saved login on Struct and remove it from this computer')
  .option('--org <workspace>', 'log out of this saved workspace instead of the selected one')
  .addOption(
    new Option('--all', 'log out of every saved workspace on this server').conflicts('org')
  )
  .action(async (options: LogoutOptions) => {
    await logoutCommand(options);
  });

program
  .command('whoami')
  .description('Show the user, workspace and role of the current login')
  .action(async () => {
    await whoamiCommand();
  });

const orgs = program.command('orgs').description('List and switch workspaces');
orgs
  .command('list')
  .description('List workspaces with a saved login on this server')
  .action(async () => {
    await orgsListCommand();
  });
orgs
  .command('switch')
  .description('Use a saved workspace, or log in to it if there is no saved login')
  .argument('<workspace>', 'workspace name or id')
  .option('--device', 'if a login is needed, use a code on any device')
  .option('--no-browser', 'if a login is needed, print the link without opening a browser')
  .option('--timeout <seconds>', 'how long to wait for approval (default: 900)')
  .action(async (workspace: string, options: LoginOptions) => {
    await orgsSwitchCommand(workspace, options);
  });

const mcp = program.command('mcp').description('Connect a coding agent to the Struct MCP server');
mcp
  .command('url')
  .description('Print the Struct MCP server URL')
  .action(async () => {
    await mcpUrlCommand();
  });
mcp
  .command('install')
  .description('Add Struct to a coding agent (URL only; the agent signs in itself)')
  .addOption(
    new Option('--client <client>', 'coding agent').choices(MCP_CLIENTS).makeOptionMandatory()
  )
  .option('--print', 'print the command or configuration instead of changing anything')
  .action(async (options: { client: McpClient; print?: boolean }) => {
    await mcpInstallCommand(options);
  });

const connect = program
  .command('connect')
  .description(
    `Connect an app: ${OAUTH_CONNECT_PROVIDERS.join(', ')} in a browser, an observability tool ` +
      'with its API key, AWS with an IAM role, Azure with a service principal, Google Cloud with a ' +
      'service account key, a Kubernetes cluster, a database (PostgreSQL, PlanetScale, BigQuery, Snowflake) ' +
      'or a remote MCP server ' +
      '(Struct checks it, saves it and tests it)'
  )
  .argument(
    '[provider]',
    `${OAUTH_CONNECT_PROVIDERS.join(', ')} (browser); ` +
      `${CONNECT_PROVIDERS.filter((key) => !['aws', 'azure', 'gcp', 'kubernetes', 'postgres', 'planetscale', 'bigquery', 'snowflake', 'custom-mcp'].includes(key)).join(', ')} (API key); ` +
      'aws (IAM role); azure (service principal); gcp (service account key); kubernetes (ServiceAccount token or kubeconfig); ' +
      'postgres, planetscale, bigquery, snowflake (database); custom-mcp (remote MCP server)'
  )
  .option('--name <name>', "connection name (default: the provider's name)")
  .option('--instructions <text>', 'when agents should use it (default: what the provider offers)')
  .option('--stdin', 'read the one missing secret from stdin')
  .option('--test-only', 'check the values with the provider and save nothing')
  .option(
    '--print-commands',
    'print the setup commands Struct made for this workspace (AWS, with its External ID; Azure; Google ' +
      'Cloud; Kubernetes, the ServiceAccount and RBAC; Snowflake, a new key pair and its SQL); Struct never runs them'
  )
  // Each provider's own flags come from the server's connection catalog.
  .allowUnknownOption()
  .allowExcessArguments()
  .addHelpText(
    'after',
    `
${OAUTH_CONNECT_PROVIDERS.join(', ')} connect in a browser you approve Struct in:
  struct connect <app> --help

An observability tool's fields (flags and environment variables) are in the connection catalog:
  struct connections catalog <provider>
Secrets come from environment variables, from stdin (--<secret-flag>-stdin, or --stdin
for the only missing one) or from a hidden prompt in a terminal. A secret given as a flag
works but may be saved in your shell history. Without a terminal nothing is asked: a
missing value is an error (exit 2, code missing_fields) naming its flag and variable.

Examples:
  DATADOG_API_KEY=… DATADOG_APP_KEY=… struct connect datadog --site us5 --name "Prod Datadog"
  GRAFANA_TOKEN=… struct connect grafana --url https://acme.grafana.net --org-id 1
  LOKI_TOKEN=… struct connect loki --deployment grafana-cloud --url https://logs.grafana.net --instance-id 123
  PROMETHEUS_PASSWORD=… struct connect prometheus --url https://prom.example --auth basic --username reader
  printf %s "$KEY" | struct connect render --stdin

AWS: print the setup commands (they create the IAM role and its policies, with an External ID
Struct made for this workspace), run them in AWS CloudShell, then connect with the command printed:
  struct connect aws --print-commands
  struct connect aws --role-arn arn:aws:iam::123456789012:role/StructCloudWatchRole --region us-east-1 \\
    --external-id struct-… --name "Prod AWS"
A role AWS still refuses right after it was created is tried again for up to 90 seconds.

Azure: print the role assignments the app registration needs (filled in with its client ID and
subscription; --resource-group adds the Auto Monitors resource group), run them with the Azure CLI,
then connect. Prefer AZURE_CLIENT_SECRET or --stdin for the client secret; --client-secret also works,
with a warning (it may be saved in your shell history):
  struct connect azure --print-commands --client-id <client-id> --subscription-id <subscription-id>
  AZURE_CLIENT_SECRET=… struct connect azure --tenant-id <tenant-id> --client-id <client-id> \\
    --subscription-id <subscription-id> --region eastus --workspace-id <workspace-id> --name "Prod Azure"
A query Azure still denies right after the roles were assigned is tried again for up to 5 minutes.
Google Cloud: print the setup commands (they create the struct-agent service account, enable the
APIs, grant its roles and write its key to struct-agent-key.json), run them, then connect:
  struct connect gcp --project my-project --print-commands
  struct connect gcp --project my-project --key-file struct-agent-key.json --name "Prod GCP"
The key also comes from GOOGLE_APPLICATION_CREDENTIALS (a key file path), GCP_SERVICE_ACCOUNT_KEY
(its contents) or --stdin. Roles Google Cloud has not applied yet are tried again for up to 90 seconds.
Kubernetes: print the commands that create a read-only ServiceAccount, its ClusterRole and a token
(run them with kubectl), then connect with the token in K8S_TOKEN (never a flag):
  struct connect kubernetes --print-commands [--namespace struct]
  K8S_TOKEN=… struct connect kubernetes --api-server https://kube.example.com:6443 \
    --ca-cert-file ca.pem --namespace payments --name "Prod cluster"
  struct connect kubernetes --kubeconfig ./kubeconfig --context prod
Struct lists namespaces and checks it can read pods, pod logs and events before saving. Only the
chosen kubeconfig context is stored; exec plugins and auth-provider stanzas are refused. Struct
always verifies the API server's certificate.

Databases: Struct connects with the values first and saves nothing if that fails (exit 1 with
code credentials_rejected, missing_access or connection_failed). Prefer variables for passwords;
a secret flag works with a warning. Read a whole connection string with --connection-string-env:
  PGPASSWORD=… struct connect postgres --host db.example.com --database app --user struct_reader \
    --sslmode verify-full --name "Orders DB" --instructions "Orders and refunds"
  struct connect postgres --connection-string-env PG_URL
  PLANETSCALE_PASSWORD=… struct connect planetscale --engine postgres --host aws.connect.psdb.cloud \
    --database app --user reader
  struct connect bigquery --project my-project --key-file sa.json --dataset analytics   (Pro plan)
An SSH tunnel adds --ssh-host <bastion> --ssh-user <user> (SSH_PASSWORD), or an EC2 Instance
Connect Endpoint (--ssh-endpoint-id, --ssh-instance-id, --ssh-aws-connection <aws-id>).
--ssh-auth ec2_instance_connect logs in with a key Struct pushes, instead of SSH_PASSWORD. Struct
trusts the bastion only with --trust-host-key SHA256:…; without it, or when the bastion shows
another key, it stops with exit 3 (ssh_host_key_needed or ssh_host_key_changed) and the
fingerprint it read. See it first with \`struct connections ssh-host-key --ssh-host <bastion>\`.
--test-only runs the same checks and saves nothing.
A remote MCP server (HTTP) is tested by listing its tools before it is saved. A token or header
value comes from MCP_AUTH_VALUE; with --auth oauth Struct prints a link to authorize in a browser
and waits (the same person, in this workspace, for this URL):
  MCP_AUTH_VALUE=… struct connect custom-mcp --url https://mcp.example.com/mcp --auth bearer \
    --name "Docs MCP" --instructions "Search our docs"
  struct connect custom-mcp --url https://mcp.example.com/mcp --auth oauth --name "Docs MCP"
  struct connections disable <id>   # keep it out of agent runs; enable puts it back
Snowflake signs in with a key pair Struct makes and keeps (you never see the private key). Print
the setup SQL (it creates the service user with the public key, its role and grants), run all of
it in Snowsight as an admin, then connect with the key pair it names within 24 hours:
  struct connect snowflake --print-commands --account myorg-myacct [--user STRUCT_READER] [--warehouse COMPUTE_WH]
  struct connect snowflake --account myorg-myacct --user STRUCT_READER --key-pair sfk_… --name "Warehouse"

Metrics Struct pulls itself are set up elsewhere: a cloud connection's metric polling with
\`struct connections metric-polling\`, and a managed service's Prometheus endpoint (Supabase,
Temporal Cloud, Redpanda Cloud, ClickHouse Cloud) with \`struct scrape-endpoints\`.

Struct tests the key with the provider before saving and tests the saved connection
after; "connection.health" says whether the access Struct needs is there (exit 0 either
way). A database connect always adds a connection. Connecting the same account again
updates its connection for other providers ("created": false), except for Google Cloud: this needs the existing connection's own unshared key. Older Google Cloud
connections without their own key create another connection; shared keys are refused.
Needs permission to change connections (an admin, or any member while connections are
not restricted to admins).`
  )
  .action(async (provider: string | undefined, options: ConnectOptions, command: Command) => {
    // Commander keeps provider-specific options and their values as arguments, and drops a `--`
    // terminator while keeping the words after it: count those so they are never read as options.
    // The first terminator, wherever it is (`struct -- connect …` included): nothing after it is an option.
    const terminator = args.indexOf('--');
    const operands = terminator >= 0 ? args.length - terminator - 1 : 0;
    await connectCommand(provider, options, command.args.slice(provider ? 1 : 0), operands);
  });
registerOAuthConnectCommands(connect);

const agent = program
  .command('agent')
  .description('Configure Struct Agent jobs, memory, automations, artifacts and skills');
const jobs = agent.command('jobs').description('Configure monitoring, triage and build jobs');
const monitoring = jobs
  .command('monitoring')
  .description('Review pull requests for coverage gaps and create monitors on deployment');
const triage = jobs
  .command('triage')
  .description('Route monitor alerts and choose which Slack messages to investigate');
const build = jobs
  .command('build')
  .description('Configure how the agent builds fixes and opens pull requests');

registerMonitoring(monitoring);
registerAlertRouting(triage);

function registerMonitoring(monitoring: Command): void {
  monitoring.addHelpText(
    'after',
    `
Changes need the configure level (\`struct whoami --json\` shows yours); members can read.
Route alerts with \`struct agent jobs triage channels\`.
Set up deploys with \`struct deploys setup\`.`
  );
  const automonitorsSettings = monitoring
    .command('settings')
    .description('Show or change Auto Monitors settings');
  automonitorsSettings
    .command('get')
    .description(
      'Show whether Auto Monitors is on, the deploy signal, alert channels and providers'
    )
    .action(async () => {
      await automonitorsSettingsGetCommand();
    });
  automonitorsSettings
    .command('set')
    .description(
      "Change the alert channel or the production environment, or one provider's settings"
    )
    .argument(
      '[provider]',
      `change only this provider's settings (${MONITOR_PROVIDERS.join(', ')})`
    )
    .option(
      '--alert-channel <channel>',
      'Slack channel for alerts (id, #name or link); it also becomes the default channel'
    )
    .option('--environment <name>', 'deployment environment treated as production')
    .option(
      '--log-groups <groups>',
      'aws: comma-separated CloudWatch access-log groups baselines read from (empty clears them)'
    )
    .option(
      '--log-filter <filter>',
      'gcp: a Cloud Logging filter fragment ANDed into the telemetry overview log read (empty clears it); probes and charts do not apply it yet'
    )
    .option(
      '--resource-group <name>',
      "azure: resource group for Struct's alert rules (also scopes the grant command)"
    )
    .option(
      '--action-group-id <id>',
      'azure: ARM ID of the action group wired to your alert channel (the routing check needs it)'
    )
    .option(
      '--app-insights-resource-id <id>',
      'azure (advanced): ARM ID of an Application Insights component to scope rules to'
    )
    .addHelpText(
      'after',
      `
A provider's settings change on their own; other providers keep theirs. An empty value clears one:
  struct agent jobs monitoring settings set aws --log-groups API-Gateway-Execution-Logs_abc/prod,api-access
  struct agent jobs monitoring settings set azure --resource-group rg-alerts \\
    --action-group-id /subscriptions/<id>/resourceGroups/rg-alerts/providers/microsoft.insights/actionGroups/alerts
  struct agent jobs monitoring settings set gcp --log-filter 'resource.type="cloud_run_revision"'`
    )
    .action(async (provider: string | undefined, options: SettingsSetOptions) => {
      if (provider) {
        await automonitorsProviderSettingsSetCommand(provider, options);
      } else {
        await automonitorsSettingsSetCommand(options);
      }
    });
  const automonitorsProviders = monitoring
    .command('providers')
    .description('Opt a connected provider in or out of Auto Monitors');
  for (const action of ['enable', 'disable'] as const) {
    automonitorsProviders
      .command(action)
      .description(
        action === 'enable'
          ? 'Let Struct create monitors in this provider (the default for connected providers)'
          : 'Opt this provider out: Struct proposes monitors there but never creates them'
      )
      .argument('<provider>', MONITOR_PROVIDERS.join(', '))
      .action(async (provider: string) => {
        await automonitorsProvidersCommand(action, provider);
      });
  }
  monitoring
    .command('check')
    .description(
      "Check a provider's access for Auto Monitors now: connection, configuration, reads and writes"
    )
    .argument('<provider>', MONITOR_PROVIDERS.join(', '))
    .action(async (provider: string) => {
      await automonitorsCheckCommand(provider);
    });
  monitoring
    .command('enable')
    .description('Turn Auto Monitors on (safe to repeat)')
    .action(async () => {
      await automonitorsEnableCommand();
    });
  monitoring
    .command('disable')
    .description('Turn Auto Monitors off')
    .option('--yes', 'confirm without a prompt (required with --json or without a terminal)')
    .action(async (options: { yes?: boolean }) => {
      await automonitorsDisableCommand(options);
    });
}

function registerAlertRouting(parent: Command): void {
  const automonitorsChannels = parent
    .command('channels')
    .description('Choose the Slack channels that receive Auto Monitors alerts');
  automonitorsChannels
    .command('list')
    .description('List the alert channels')
    .action(async () => {
      await automonitorsChannelsListCommand();
    });
  automonitorsChannels
    .command('add')
    .description("Send alerts to a channel; Struct's bot joins public channels itself")
    .argument(
      '<channel>',
      'channel id, #name or Slack link (invite the bot to private channels first)'
    )
    .option('--default', 'make it the default channel for alerts no other channel claims')
    .option('--description <text>', 'what belongs in this channel, in plain words')
    .action(async (channel: string, options: { default?: boolean; description?: string }) => {
      await automonitorsChannelsAddCommand(channel, options);
    });
  automonitorsChannels
    .command('remove')
    .description(
      'Stop sending alerts to a channel. A channel outside the alert list changes nothing; a name or link Slack cannot resolve fails'
    )
    .argument('<channel>', 'channel id, #name or link')
    .action(async (channel: string) => {
      await automonitorsChannelsRemoveCommand(channel);
    });

  automonitorsChannels
    .command('search [query]')
    .description('Find eligible Slack channels')
    .option('--cursor <cursor>', 'next page cursor')
    .action(automonitorsChannelsSearchCommand);
  automonitorsChannels
    .command('edit <channel>')
    .description("Edit one channel's alert routing settings")
    .option('--description <text>', 'routing guidance (empty text clears it)')
    .option('--sensitivity <level>', 'sensitivity level from 0 to 4')
    .action(automonitorsChannelsEditCommand);
  automonitorsChannels
    .command('set-default <channel-id>')
    .description('Set an enabled channel as the default')
    .action((channel: string) => automonitorsChannelsDefaultCommand(channel));
  automonitorsChannels
    .command('clear-default')
    .description('Clear the default and keep its channel enabled')
    .action(() => automonitorsChannelsDefaultCommand(null));
  automonitorsChannels
    .command('replay <channel-id>')
    .description('Replay 30 days of stored alerts at a candidate sensitivity')
    .requiredOption('--level <level>', 'candidate level from 0 to 4')
    .action(automonitorsChannelsReplayCommand);
  parent
    .command('monitors')
    .description('Manage individual Managed Monitors')
    .command('route <id>')
    .description('Route a Managed Monitor to an enabled Slack channel')
    .requiredOption('--channel <channel-id>', 'enabled Slack channel ID')
    .action(automonitorsMonitorRouteCommand);
}

const deploys = program
  .command('deploys')
  .description('List recorded deployments and manage how deploys reach Struct');
deploys
  .command('list')
  .description('List recorded deployments, newest first')
  .option('--repo <owner/name>', 'filter by repository')
  .option('--env <name>', 'filter by environment')
  .addOption(
    new Option('--status <status>', 'filter by latest status').choices([
      'success',
      'failure',
      'error',
    ])
  )
  .option('--since <time>', 'start date, timestamp or age (default: 7d)')
  .option('--until <time>', 'end date, timestamp or age (default: now)')
  .option('--limit <n>', 'how many per page, 1 to 100 (default: 25)')
  .option('--page <n>', 'which page (default: 1)')
  .action(async (options: DeploysListOptions) => deploysListCommand(options));
deploys
  .command('show')
  .description('Show the deploy signal and whether Struct is ready to receive it')
  .action(async () => {
    await deploysShowCommand();
  });
const deploysSetup = deploys
  .command('setup')
  .description('Choose how deploys are reported')
  .addHelpText(
    'after',
    `
Responses never include the webhook URL or secret; org admins see those in the
Struct web app. Report deployments with POST /api/deployments and an API key with
deployments:write. An admin can create one with:
  STRUCT_DEPLOY_KEY=$(struct keys api create --name ci --preset deployment)`
  );
deploysSetup
  .command('github')
  .description('Use deployment events from the Struct GitHub App')
  .option(
    '--environment <name>',
    'GitHub environment treated as production (default: kept, or production)'
  )
  .action(async (options: DeploysSetupOptions) => {
    await deploysSetupCommand('github', options);
  });
deploysSetup
  .command('workflow')
  .description('Count successful runs of a GitHub Actions workflow as deploys')
  .option('--workflow <path>', "workflow file (default: the saved one, or Struct's recommendation)")
  .option(
    '--environment <name>',
    'environment name for these deploys (default: kept, or production)'
  )
  .action(async (options: DeploysSetupOptions) => {
    await deploysSetupCommand('workflow', options);
  });
deploysSetup
  .command('webhook')
  .description('Report deploys yourself with the deployments API')
  .option(
    '--environment <name>',
    'environment name for these deploys (default: kept, or production)'
  )
  .action(async (options: DeploysSetupOptions) => {
    await deploysSetupCommand('webhook', options);
  });
deploys
  .command('workflows')
  .description('GitHub Actions workflows in the default repository')
  .command('list')
  .description("List workflows that could be the deploy, with Struct's recommendation")
  .action(async () => {
    await deploysWorkflowsListCommand();
  });
deploys
  .command('environments')
  .description('GitHub deployment environments')
  .command('list')
  .description('List GitHub environment names')
  .option('--query <text>', 'only names containing this text')
  .option('--limit <n>', 'how many names to show, 1 to 50 (default: 20)')
  .action(async (options: { query?: string; limit?: string }) => {
    await deploysEnvironmentsListCommand(options);
  });

const connections = program
  .command('connections')
  .description('See what you can connect, your connections and their health, and test them');
registerNotionCommands(program, connections);
connections
  .command('catalog')
  .description(
    'List providers, or show how to connect one: fields, environment variables, access it needs'
  )
  .argument('[provider]', 'provider key, for example datadog or postgres')
  .option('--provider <provider>', 'the same as the [provider] argument')
  .action(async (provider: string | undefined, options: { provider?: string }) => {
    await connectionsCatalogCommand(provider, options);
  });
connections
  .command('list')
  .description("List this workspace's connections with their health")
  .option(
    '--type <type>',
    'only one kind (oauth_app, observability, data, custom_mcp) or one provider (datadog)'
  )
  .action(async (options: { type?: string }) => {
    await connectionsListCommand(options);
  });
connections
  .command('show')
  .description('Show one connection: settings, health and missing access')
  .argument('<id>', 'connection id from `struct connections list`')
  .option('--grant-command', 'print only the command or steps that grant the missing access')
  .action(async (id: string, options: { grantCommand?: boolean }) => {
    await connectionsShowCommand(id, options);
  });
connections
  .command('test')
  .description(
    'Test a saved connection (or all of them) with its stored credential, or new values without saving'
  )
  .argument('[id]', 'connection id; omit to test every testable connection')
  .option('--provider <provider>', 'test new values for this provider instead; nothing is saved')
  .option(
    '--field <key=value>',
    "a field value for --provider (repeatable); fields also come from the catalog's environment variables",
    (value: string, previous: string[] = []) => [...previous, value]
  )
  .option(
    '--field-file <key=path>',
    'a field value for --provider read from a file, such as a CA certificate or kubeconfig (repeatable)',
    (value: string, previous: string[] = []) => [...previous, value]
  )
  .addHelpText(
    'after',
    `
Run \`struct connections catalog <provider>\` for a provider's fields and environment
variables, for example: DATADOG_API_KEY=… DATADOG_APP_KEY=… struct connections test --provider datadog
  K8S_TOKEN=… struct connections test --provider kubernetes --field api_server_url=https://kube.example.com \\
    --field-file ca_cert_pem=ca.pem
The result's "ok" and "health" say whether the test passed; the exit code is 0 either way.`
  )
  .action(
    async (
      id: string | undefined,
      options: { provider?: string; field?: string[]; fieldFile?: string[] }
    ) => {
      await connectionsTestCommand(id, options);
    }
  );
connections
  .command('update')
  .description(
    "Change a connection's name or instructions, its role ARN and region (AWS), its workspace and region " +
      '(Azure), its default namespace (Kubernetes), SSL mode (PostgreSQL: --field sslmode=verify-full) or ' +
      'default dataset (BigQuery: --field dataset_id=…); changes are tested before saving'
  )
  .argument('<id>', 'connection id from `struct connections list`')
  .option('--name <name>', 'new connection name')
  .option('--instructions <text>', 'when agents should use it')
  .option(
    '--role-arn <arn>',
    'AWS: the IAM role Struct assumes (its trust policy keeps the External ID)'
  )
  .option('--region <region>', 'AWS or Azure: the region Struct reads')
  .option(
    '--workspace-id <id>',
    'Azure: the Log Analytics workspace ID (checked with the stored secret)'
  )
  .option('--namespace <name>', 'Kubernetes: the namespace Struct reads when none is named')
  .option(
    '--field <key=value>',
    'another setting the provider lets you change (repeatable)',
    (value: string, previous: string[] = []) => [...previous, value]
  )
  .action(async (id: string, options: UpdateOptions) => {
    await connectionsUpdateCommand(id, options);
  });
connections
  .command('rotate')
  .description(
    "Replace a connection's stored secret (Azure: the client secret, optionally with a new workspace or " +
      'region; Google Cloud: its service account key; Kubernetes: its token, CA certificate or kubeconfig; ' +
      'a database: its password or key, with any connection or SSH setting; a custom MCP server: its token ' +
      'or header value, or only its settings); checked before saving'
  )
  .argument('<id>', 'connection id from `struct connections list`')
  .option('--stdin', 'read the new secret from stdin')
  .option(
    '--print-commands',
    'Snowflake: make a new key pair for this connection and print the SQL that adds it; Struct never runs it'
  )
  // The provider's flags (Azure: --workspace-id, --region, --client-secret-stdin; Google Cloud:
  // --key-file, --service-account-key-stdin; Kubernetes: --ca-cert-file, --kubeconfig, --context) and
  // --field come from the catalog's rotateFields.
  .allowUnknownOption()
  .allowExcessArguments()
  .addHelpText(
    'after',
    `
The new secret comes from the provider's environment variable, its file flag or stdin (--stdin);
in a terminal without any of them, Struct asks for it (hidden). Its own value flag is not an option;
--field client_secret=… also works, with a warning (it may be saved in your shell history).
Azure may change its workspace or region at the same time (--workspace-id, --region):
  AZURE_CLIENT_SECRET=… struct connections rotate <id>
  printf %s "$SECRET" | struct connections rotate <id> --stdin --workspace-id <workspace-id>
Google Cloud reads the new key file:
  struct connections rotate <id> --key-file new-key.json
Kubernetes takes the options of the connection's own authentication method: a new token
(K8S_TOKEN, never a flag) and/or CA certificate, or a new kubeconfig for the same API server
(another API server is refused: cluster_changed, connect a new connection instead):
  K8S_TOKEN=… struct connections rotate <id> [--ca-cert-file ca.pem]
  struct connections rotate <id> --kubeconfig ./kubeconfig [--context prod]
A database takes its new password (PGPASSWORD, PLANETSCALE_PASSWORD, SSH_PASSWORD) or key file
(BigQuery --key-file), with any setting that moves it (a new host, user or bastion, or a new
PostgreSQL database, needs the password again; --ssh-via none removes the SSH tunnel):
  PGPASSWORD=… struct connections rotate <id> [--host db2.example.com]
  PGPASSWORD=… SSH_PASSWORD=… struct connections rotate <id> --ssh-host new-bastion.example.com --trust-host-key SHA256:…
Snowflake gets a new key pair Struct makes, in the user's other key slot (RSA_PUBLIC_KEY_2 or
RSA_PUBLIC_KEY), so the saved key keeps working until the new one is tested and swapped in:
  struct connections rotate <id> --print-commands     # run the ALTER USER it prints in Snowsight
  struct connections rotate <id> --key-pair sfk_…
A custom MCP server takes the secret its saved (or new) --auth needs: a bearer token or header
value from MCP_AUTH_VALUE (or --stdin, or a hidden prompt in a terminal), with an optional --url, --auth
or --auth-header-name. A bearer or custom_header server needs it again, also with a new URL or header
(without it: missing_fields, nothing sent). With no authentication left
(--auth none, or a new --url for a server without one) it is settings only: no secret is asked for.
--field url=… and --field auth_type=… work as their flags do (--field wins). An OAuth server is
refused (rotate_not_supported): remove it and connect it again with --auth oauth:
  MCP_AUTH_VALUE=… struct connections rotate <id> [--url https://mcp.example.com/v2]
  MCP_AUTH_VALUE=… struct connections rotate <id> --auth custom_header --auth-header-name X-Api-Key
  struct connections rotate <id> --auth none
The connection keeps its id, name, Auto Monitors settings and selected sources; revoke the old
secret in your provider afterwards.`
  )
  .action(
    async (id: string, options: { stdin?: boolean; printCommands?: boolean }, command: Command) => {
      const terminator = args.indexOf('--');
      const operands = terminator >= 0 ? args.length - terminator - 1 : 0;
      await connectionsRotateCommand(id, options, command.args.slice(1), operands);
    }
  );
connections
  .command('ssh-host-key')
  .description(
    "Show an SSH bastion's host key fingerprint, read without logging in, to check before --trust-host-key"
  )
  .option('--ssh-host <host>', 'a public bastion host name or IP address')
  .option('--ssh-port <port>', 'its SSH port (default 22)')
  .option('--ssh-endpoint-id <id>', 'or: an EC2 Instance Connect Endpoint (eice-…) in front of it')
  .option('--ssh-instance-id <id>', 'with --ssh-endpoint-id: the bastion instance (i-…)')
  .option(
    '--ssh-region <region>',
    "with --ssh-endpoint-id: its region (default: the AWS connection's)"
  )
  .option(
    '--ssh-aws-connection <id>',
    'with --ssh-endpoint-id: the AWS connection whose role reaches it'
  )
  .action(async (options: SshHostKeyOptions) => {
    await connectionsSshHostKeyCommand(options);
  });
connections
  .command('enable')
  .description('Include a custom MCP server in agent runs again')
  .argument('<id>', 'connection id from `struct connections list`')
  .action(async (id: string) => {
    await connectionsEnableCommand(id, true);
  });
connections
  .command('disable')
  .description('Keep a custom MCP server out of agent runs, without removing it')
  .argument('<id>', 'connection id from `struct connections list`')
  .action(async (id: string) => {
    await connectionsEnableCommand(id, false);
  });
connections
  .command('remove')
  .description(
    'Remove a connection (AWS, Azure, Google Cloud, Kubernetes, databases with their stored password or key, ' +
      'and custom MCP servers with their stored token, header value or OAuth tokens); ' +
      'refused while an SSH tunnel uses its AWS role (connection_in_use)'
  )
  .argument('<id>', 'connection id from `struct connections list`')
  .option('--yes', 'confirm without a prompt (required with --json or without a terminal)')
  .action(async (id: string, options: { yes?: boolean }) => {
    await connectionsRemoveCommand(id, options);
  });
connections
  .command('grant-command')
  .description(
    'Print the command that grants what a connection needs: for the missing access the last check found, else the full upgrade'
  )
  .argument('<id>', 'connection id from `struct connections list`')
  .action(async (id: string) => {
    await connectionsGrantCommandCommand(id);
  });
// `struct connections metric-polling …` and `struct scrape-endpoints …`: metrics Struct pulls itself.
registerMetricPullingCommands(program, connections);
registerSyntheticMonitorCommands(program);

registerSlackTriage(triage);

function registerSlackTriage(triage: Command): void {
  triage.addHelpText(
    'after',
    `
Changes need the configure level (\`struct whoami --json\` shows yours); members can read.
Choose the channels that get Auto Monitors alerts with \`struct agent jobs triage channels\`.`
  );
  triage
    .command('get')
    .description('Show triage settings for a source')
    .addArgument(new Argument('<source>', 'where triage happens').choices(TRIAGE_SOURCES))
    .action(async (source: TriageSource) => {
      await triageGetCommand(source);
    });
  const triageSlack = triage.command('slack').description('Change Slack triage channels');
  triageSlack
    .command('add')
    .description(
      "Add a channel to triage; Struct's bot joins public channels itself (safe to repeat)"
    )
    .argument(
      '<channel>',
      'channel id, #name or Slack link (invite the bot to private channels first)'
    )
    .option('--no-investigate', 'add it without auto-investigating (Mention only)')
    .action(async (channel: string, options: SlackAddOptions) => {
      await triageSlackAddCommand(channel, options);
    });
  triageSlack
    .command('set')
    .description('Change one triage channel; settings you leave out stay as they are')
    .argument('<channel>', 'channel id or #name')
    .addOption(
      new Option(
        '--investigate <on|off>',
        'auto-investigate top-level messages (Ambient mode)'
      ).choices(['on', 'off'])
    )
    .option('--include <k1,k2>', 'only investigate messages with one of these keywords ("" clears)')
    .option('--exclude <k1,k2>', 'skip messages with these keywords ("" clears)')
    .action(async (channel: string, options: SlackSetOptions) => {
      await triageSlackSetCommand(channel, options);
    });
  triageSlack
    .command('remove')
    .description('Take a channel out of automatic triage (safe to repeat)')
    .addHelpText(
      'after',
      `
No alerts and no automatic investigations there. Struct's bot stays in the channel, so an
@Struct mention can still start an investigation.`
    )
    .argument('<channel>', 'channel id or #name')
    .action(async (channel: string) => {
      await triageSlackRemoveCommand(channel);
    });
}

const ADMIN_HELP = `
Workspace admins whose login has the admin permission, approved on the consent screen:
run \`struct login --admin\`. A login without the admin permission gets
admin_login_required (exit 4); with that permission, a non-admin gets admin_required.`;

registerBuild(build);

function registerBuild(buildAgent: Command): void {
  const buildAgentSettings = buildAgent
    .command('settings')
    .description('Show or change Fix agent settings');
  buildAgentSettings
    .command('show')
    .description('Show the coding agent, PR trigger, confidence floor and auto-PR sources')
    .action(async () => {
      await buildAgentSettingsShowCommand();
    });
  buildAgentSettings
    .command('set')
    .description('Change Fix agent settings (workspace admins)')
    .addOption(new Option('--provider <provider>', 'who writes the fix').choices(BUILD_PROVIDERS))
    .addOption(
      new Option(
        '--trigger <mode>',
        'open PRs when asked (manual) or automatically (auto)'
      ).choices(BUILD_TRIGGERS)
    )
    .addOption(
      new Option(
        '--min-confidence <level>',
        'investigation confidence needed for automatic PRs (4 Very Likely, 5 Definite)'
      ).choices(BUILD_CONFIDENCES)
    )
    .option('--devin-org-id <id>', "Devin organization ID (org-…), from Devin's settings")
    .option('--inspect-workspace <subdomain>', 'Inspect workspace subdomain, such as acme')
    .addHelpText(
      'after',
      `
Cursor needs a Cursor API key, and Devin a Devin API key and organization ID. With
--provider cursor or --provider devin, the key in CURSOR_API_KEY or DEVIN_API_KEY is
sent in the same change (never printed). Otherwise Struct refuses the change until they
are saved (codes cursor_api_key_required, devin_api_key_required, devin_org_id_required):
  CURSOR_API_KEY=… struct agent jobs build settings set --provider cursor
  DEVIN_API_KEY=… struct agent jobs build settings set --provider devin --devin-org-id org-…
Inspect needs a workspace subdomain and API key. --provider inspect sends INSPECT_API_KEY
in the same change. Missing values return inspect_api_key_required or inspect_workspace_required.
Inspect must first be enabled for the workspace (inspect_not_enabled otherwise):
  INSPECT_API_KEY=… struct agent jobs build settings set --provider inspect --inspect-workspace acme`
    )
    .action(async (options: BuildAgentSettingsSetOptions) => {
      await buildAgentSettingsSetCommand(options);
    });
  const buildAgentSecrets = buildAgent
    .command('secrets')
    .description('Environment variables for the Struct Build Agent (workspace admins)')
    .addHelpText(
      'after',
      `
Workspace admins, with an ordinary login (no --admin needed); a member gets
admin_required. Values are write-only: Struct shows names only, and the CLI never prints
a value.`
    );
  buildAgentSecrets
    .command('list')
    .description('List the saved variable names (never the values)')
    .action(async () => {
      await buildAgentSecretsListCommand();
    });
  buildAgentSecrets
    .command('set')
    .description('Save or replace a variable')
    .argument('<name>', 'environment variable name: a letter or _, then letters, digits or _')
    .option('--stdin', 'read the value from stdin (one trailing line ending is dropped)')
    .option('--from-env <var>', 'read the value from this environment variable')
    .addHelpText(
      'after',
      `
Without --stdin or --from-env, the value is asked for in a terminal (hidden). Never put
a value on the command line.`
    )
    .action(async (name: string, options: BuildAgentSecretsSetOptions) => {
      await buildAgentSecretsSetCommand(name, options);
    });
  buildAgentSecrets
    .command('remove')
    .description('Remove a variable')
    .argument('<name>', 'saved variable name (any saved name, including older ones)')
    .action(async (name: string) => {
      await buildAgentSecretsRemoveCommand(name);
    });

  const buildAgentKeys = buildAgent
    .command('keys')
    .description('Save or remove the Cursor and Devin API keys (workspace admins; never printed)');
  buildAgentKeys
    .command('set')
    .description('Save or replace a provider API key')
    .addArgument(new Argument('<provider>', 'whose key').choices(KEY_PROVIDERS))
    .option('--stdin', 'read the key from stdin instead of CURSOR_API_KEY / DEVIN_API_KEY')
    .addHelpText(
      'after',
      `
The key comes from --stdin, else CURSOR_API_KEY or DEVIN_API_KEY, else a hidden prompt
in a terminal. Struct stores it encrypted and only ever reports whether one is saved.`
    )
    .action(async (provider: (typeof KEY_PROVIDERS)[number], options: BuildAgentKeysSetOptions) => {
      await buildAgentKeysSetCommand(provider, options);
    });
  buildAgentKeys
    .command('remove')
    .description('Remove a provider API key (the selected provider switches Fix to Struct)')
    .addArgument(new Argument('<provider>', 'whose key').choices(KEY_PROVIDERS))
    .action(async (provider: (typeof KEY_PROVIDERS)[number]) => {
      await buildAgentKeysRemoveCommand(provider);
    });

  const REPO_ARGUMENT = 'repository (owner/name), configuration name or id';
  const repos = buildAgent
    .command('repos')
    .description('Repositories the Struct Build Agent is set up for, and their Node.js version');
  repos
    .command('list')
    .description('List repository configurations')
    .action(async () => {
      await reposListCommand();
    });
  repos
    .command('available')
    .description('List the GitHub repositories Struct can reach')
    .option('--search <text>', 'only repositories whose owner/name contains this')
    .action(async (options: ReposAvailableOptions) => {
      await reposAvailableCommand(options);
    });
  repos
    .command('add')
    .description('Set up a repository (workspace admins; needs a GitHub connection)')
    .requiredOption('--repo <owner/name>', 'GitHub repository')
    .option('--name <name>', 'configuration name (default: owner/name)')
    .addOption(
      new Option('--node <version>', 'Node.js version (default: 24)').choices(NODE_VERSIONS)
    )
    .action(async (options: ReposAddOptions) => {
      await reposAddCommand(options);
    });
  repos
    .command('set')
    .description('Change the Node.js version or name of a configuration (workspace admins)')
    .argument('<repo>', REPO_ARGUMENT)
    .addOption(new Option('--node <version>', 'Node.js version').choices(NODE_VERSIONS))
    .option('--name <name>', 'new configuration name')
    .action(async (repo: string, options: ReposSetOptions) => {
      await reposSetCommand(repo, options);
    });
  repos
    .command('remove')
    .description('Delete a configuration with its scripts and prompt (workspace admins)')
    .argument('<repo>', REPO_ARGUMENT)
    .option('--yes', 'delete without asking')
    .action(async (repo: string, options: DeleteOptions) => {
      await reposRemoveCommand(repo, options);
    });

  const scripts = buildAgent
    .command('scripts')
    .description(
      "A repository's pre-execution script (prepares the machine) and post-execution script (checks the change)"
    );
  const scriptKindOptions = (command: Command) =>
    command
      .option('--pre', 'the pre-execution script')
      .option('--post', 'the post-execution script');
  scriptKindOptions(
    scripts
      .command('show')
      .description('Print a script (stdout); says so on stderr when none is set')
      .argument('<repo>', REPO_ARGUMENT)
  ).action(async (repo: string, options: ScriptOptions) => {
    await scriptsShowCommand(repo, options);
  });
  scriptKindOptions(
    scripts
      .command('set')
      .description('Save a script (workspace admins)')
      .argument('<repo>', REPO_ARGUMENT)
      .requiredOption('--file <path>', 'shell script to save (- reads stdin)')
  ).action(async (repo: string, options: ScriptOptions & ContentSetOptions) => {
    await scriptsSetCommand(repo, options);
  });
  scriptKindOptions(
    scripts
      .command('delete')
      .description('Delete a script (workspace admins)')
      .argument('<repo>', REPO_ARGUMENT)
      .option('--yes', 'delete without asking')
  ).action(async (repo: string, options: ScriptOptions & DeleteOptions) => {
    await scriptsDeleteCommand(repo, options);
  });

  const prompt = buildAgent
    .command('prompt')
    .description("A repository's custom prompt, added to the agent's instructions");
  prompt
    .command('show')
    .description('Print the custom prompt (stdout); says so on stderr when none is set')
    .argument('<repo>', REPO_ARGUMENT)
    .action(async (repo: string) => {
      await promptShowCommand(repo);
    });
  prompt
    .command('set')
    .description('Save the custom prompt, at most 1,000 characters (workspace admins)')
    .argument('<repo>', REPO_ARGUMENT)
    .requiredOption('--file <path>', 'text file to save (- reads stdin)')
    .action(async (repo: string, options: ContentSetOptions) => {
      await promptSetCommand(repo, options);
    });
  prompt
    .command('delete')
    .description('Delete the custom prompt (workspace admins)')
    .argument('<repo>', REPO_ARGUMENT)
    .option('--yes', 'delete without asking')
    .action(async (repo: string, options: DeleteOptions) => {
      await promptDeleteCommand(repo, options);
    });
}

registerMemory(agent.command('memory'));

function registerMemory(memory: Command): void {
  memory.description("Read and edit the workspace's memories");
  const structMd = memory
    .command('struct-md')
    .description('STRUCT.md: the business context every Struct agent reads');
  structMd
    .command('show')
    .description('Print the STRUCT.md body (title, version and generation status go to stderr)')
    .action(async () => {
      await structMdShowCommand();
    });
  structMd
    .command('generate')
    .description('Have an agent write STRUCT.md (workspace admins; once or after a failed attempt)')
    .option('--wait', 'wait until generation finishes')
    .option('--timeout <seconds>', 'how long --wait waits (default: 900)')
    .addOption(new Option('--interval <seconds>', 'seconds between checks (default: 5)').hideHelp())
    .action(async (options: StructMdGenerateOptions) => {
      await structMdGenerateCommand(options);
    });
  structMd
    .command('edit')
    .description('Change the STRUCT.md title or body (workspace admins)')
    .option('--title <title>', 'new title')
    .option('--file <path>', 'new body from a file (- reads stdin); at most 4,000 tokens')
    .option('--reason <text>', 'why it changed, saved with the version')
    .option(
      '--expected-version <n>',
      'refuse the edit unless STRUCT.md is still at this version (default: the current one)'
    )
    .addHelpText(
      'after',
      `
Struct refuses an edit when STRUCT.md changed since the version it was based on
(memory_version_conflict) or while it is being generated (struct_md_generating).
To edit safely, take the body and version from the same answer:
  struct agent memory struct-md show --json > s.json
  jq -j .body s.json > STRUCT.md   # then edit STRUCT.md
  struct agent memory struct-md edit --file STRUCT.md --expected-version "$(jq .version s.json)"`
    )
    .action(async (options: StructMdEditOptions) => {
      await structMdEditCommand(options);
    });
}

const AUTOMATION_ID = 'automation id (from `struct agent automations list`)';

/** Flags shared by `automations create` and `automations edit`. */
function automationFlags(command: Command, edit: boolean): Command {
  command
    .option('--title <title>', `heading of the delivered result${edit ? ' ("" clears it)' : ''}`)
    .option(
      '--instructions-file <path>',
      'what the agent does each run, from a file (- reads stdin)'
    )
    .option(
      '--preset <id>',
      edit
        ? 'record a preset as its origin (`struct agent automations presets`)'
        : 'start from a preset task (`struct agent automations presets`); --instructions-file overrides its text'
    )
    .option('--source <slack:#channel>', 'only look at one Slack channel (id or #name)')
    .option('--all-sources', 'look at every source (the default on create)')
    .option(
      '--deliver-slack <#channel>',
      `post the result in this Slack channel (id or #name; repeat or comma-separate for several)${
        edit ? '; replaces every Slack target' : ''
      }`,
      collectValues
    )
    .option(
      '--deliver-email <a@x,b@y>',
      edit
        ? 'email the result to these addresses (replaces every email target)'
        : 'email the result to these addresses'
    )
    .option(
      '--email-subject <text>',
      edit ? 'subject of every email target ("" clears it)' : 'subject of the email'
    );
  if (edit) {
    command
      .option('--no-deliver-slack', 'stop posting in Slack (removes every Slack target)')
      .option('--no-deliver-email', 'stop emailing (removes every email target)');
  }
  return command
    .option(
      '--cron <expr>',
      'five-field cron schedule, e.g. "0 9 * * 1" (occurrences at least an hour apart)'
    )
    .option('--daily <HH:MM>', 'every day at this time')
    .option('--weekly <day@HH:MM>', 'every week on this day, e.g. mon@09:00')
    .option(
      '--tz <zone>',
      edit
        ? 'IANA timezone, e.g. America/New_York (unchanged when left out)'
        : "IANA timezone, e.g. America/New_York (default: this machine's timezone)"
    );
}

registerAutomations(agent.command('automations'));

function registerAutomations(automations: Command): void {
  automations
    .description('Run an agent on a schedule and deliver the result to Slack or email')
    .addHelpText(
      'after',
      `
Struct checks every change: a real cron with occurrences at least an hour apart,
an IANA timezone, valid email addresses. It joins its Slack bot to public channels
itself; invite it to a private channel first (channel_private or channel_not_found
otherwise). Times shown (nextRunAt) come from Struct's scheduler. A run that cannot
post in its Slack channel is skipped without charging credits (delivery_unavailable);
after three in a row Struct turns the automation off and emails its creator.`
    );
  automations
    .command('list')
    .description('List automations with their schedule, next run and delivery')
    .action(async () => {
      await automationsListCommand();
    });
  automations
    .command('show')
    .description("Show one automation's schedule, timezone, delivery and instructions")
    .argument('<id>', AUTOMATION_ID)
    .action(async (id: string) => {
      await automationsShowCommand(id);
    });
  automations
    .command('runs')
    .description('Recent runs, newest first: status, start, duration, Slack link, error')
    .argument('<id>', AUTOMATION_ID)
    .option('--limit <n>', 'how many runs, 1 to 50 (default: 10)')
    .action(async (id: string, options: RunsOptions) => {
      await automationsRunsCommand(id, options);
    });
  automations
    .command('presets')
    .description('List the ready-made tasks an automation can start from')
    .action(async () => {
      await automationsPresetsCommand();
    });
  automationFlags(
    automations
      .command('create')
      .description('Create an automation (needs instructions, a schedule and a delivery)'),
    false
  )
    .addHelpText(
      'after',
      `
Examples:
  struct agent automations create --title "Weekly alerts" --preset alert_digest \
    --deliver-slack '#oncall' --weekly mon@09:00 --tz America/New_York
  struct agent automations create --instructions-file task.md --source 'slack:#incidents' \
    --deliver-email oncall@acme.com --email-subject "Daily digest" --daily 08:30`
    )
    .action(async (options: AutomationFlags) => {
      await automationsCreateCommand(options);
    });
  automationFlags(
    automations
      .command('edit')
      .description('Change an automation; anything you leave out stays as it is')
      .argument('<id>', AUTOMATION_ID),
    true
  ).action(async (id: string, options: AutomationFlags) => {
    await automationsEditCommand(id, options);
  });
  automations
    .command('enable')
    .description('Turn an automation on')
    .argument('<id>', AUTOMATION_ID)
    .action(async (id: string) => {
      await automationsEnableCommand(id);
    });
  automations
    .command('disable')
    .description('Turn an automation off (it keeps its settings and runs)')
    .argument('<id>', AUTOMATION_ID)
    .action(async (id: string) => {
      await automationsDisableCommand(id);
    });
  automations
    .command('run')
    .description('Start a run now, outside the schedule (uses credits)')
    .argument('<id>', AUTOMATION_ID)
    .action(async (id: string) => {
      await automationsRunCommand(id);
    });
  automations
    .command('delete')
    .description('Delete an automation; its past runs stop showing in Struct')
    .argument('<id>', AUTOMATION_ID)
    .option('--yes', 'delete without asking (required without a terminal)')
    .action(async (id: string, options: AutomationDeleteOptions) => {
      await automationsDeleteCommand(id, options);
    });
}

program
  .command('search')
  .description(
    'Search the workspace for Issues, investigations, reports, dashboards, Observations, and monitors'
  )
  .configureHelp({ showGlobalOptions: true })
  .argument('<q>', 'the words to search for; quote a multi-word query')
  .option('--limit <n>', 'how many results to show, 1 to 50 (default: 20)')
  .addOption(new Option('--type <type>', 'search one type for paging').choices(SEARCH_TYPES))
  .option('--cursor <cursor>', 'continue with nextCursor from the same query and type')
  .action(async (q: string, options: SearchOptions) => {
    await searchCommand(q, options);
  });

registerArtifacts(agent.command('artifacts'));

function registerArtifacts(artifacts: Command): void {
  artifacts.description(
    'Read the reports Struct saves (team reports and your own private ones), save new ones and versions, and share your own'
  );
  artifacts
    .command('list')
    .description('List reports you can read, most recently changed first')
    .option('--search <words>', 'only reports whose latest version has these words')
    .addOption(new Option('--kind <kind>', 'only this kind of report').choices(ARTIFACT_KINDS))
    .option(
      '--since <when>',
      'changed since an age (7d, 12h), a date (2026-10-01) or a time with a zone'
    )
    .option('--limit <n>', 'how many to show, 1 to 100 (default: 25)')
    .option('--cursor <cursor>', 'continue from the nextCursor of an earlier page')
    .action(async (options: ArtifactsListOptions) => {
      await artifactsListCommand(options);
    });
  artifacts
    .command('show')
    .description('Print a report: its Markdown on stdout, or the full report with --json')
    .argument('<id>', 'artifact id')
    .option('--version <n>', 'a saved version instead of the latest')
    .action(async (id: string, options: ArtifactsShowOptions) => {
      await artifactsShowCommand(id, options);
    });
  artifacts
    .command('versions')
    .description("List a report's saved versions, newest first")
    .argument('<id>', 'artifact id')
    .option('--before <n>', 'only versions older than this one')
    .option('--limit <n>', 'how many to show, 1 to 100 (default: 25)')
    .action(async (id: string, options: ArtifactsVersionsOptions) => {
      await artifactsVersionsCommand(id, options);
    });
  artifacts
    .command('pdf')
    .description('Save a report as a PDF (charts included; diagrams are left out)')
    .argument('<id>', 'artifact id')
    .option('--version <n>', 'a saved version instead of the latest')
    .option(
      '-o, --output <file>',
      'where to save it (default: <id>.pdf, or <id>-v<n>.pdf with --version)'
    )
    .option('--force', 'replace the file if it exists')
    .action(async (id: string, options: ArtifactsPdfOptions) => {
      await artifactsPdfCommand(id, options);
    });
  artifacts
    .command('attachment')
    .description("Save one of a report version's attachments (files, images)")
    .argument('<id>', 'artifact id')
    .argument('<version>', 'the version the attachment belongs to')
    .argument('<attachment-id>', 'from `struct agent artifacts show <id> --version <n> --json`')
    .option('-o, --output <file>', "where to save it (default: the attachment's file name)")
    .option('--force', 'replace the file if it exists')
    .action(
      async (
        id: string,
        version: string,
        attachmentId: string,
        options: ArtifactsAttachmentOptions
      ) => {
        await artifactsAttachmentCommand(id, version, attachmentId, options);
      }
    );
  artifacts
    .command('visibility')
    .description('Share a report you own with your team, or make it private to you')
    .argument('<id>', 'artifact id')
    .addArgument(new Argument('<level>', 'team or private').choices(ARTIFACT_VISIBILITIES))
    .option(
      '--expected-version <n>',
      'the latest version you reviewed; refused if the report changed since (default: the latest now)'
    )
    .action(
      async (id: string, level: ArtifactVisibilityLevel, options: ArtifactsVisibilityOptions) => {
        await artifactsVisibilityCommand(id, level, options);
      }
    );
  artifacts
    .command('create')
    .description('Save a new report from a Markdown file (needs a login that can change things)')
    .option('--title <title>', 'the report title, at most 255 characters (required)')
    .option('--file <path>', 'the report in Markdown (required; - reads stdin)')
    .addOption(
      new Option('--kind <kind>', 'what kind of report (default: investigation)').choices(
        ARTIFACT_KINDS
      )
    )
    .option('--private', 'only you can read it (default: shared with your team)')
    .addHelpText(
      'after',
      `
Each run saves a new report. Print its id and version with --json:
  struct agent artifacts create --title "Checkout failures" --file report.md --json`
    )
    .action(async (options: ArtifactsCreateOptions) => {
      await artifactsCreateCommand(options);
    });
  artifacts
    .command('append')
    .description('Save a new version of a report from a Markdown file')
    .argument('<id>', 'artifact id')
    .option('--file <path>', 'the new version in Markdown (required; - reads stdin)')
    .option(
      '--expected-version <n>',
      'the latest version you reviewed (required); refused if the report changed since'
    )
    .addOption(
      new Option(
        '--expected-visibility <visibility>',
        'who you reviewed the report as readable by; refused if that changed (required for a report shared from private)'
      ).choices(ARTIFACT_VISIBILITIES)
    )
    .option('--title <title>', "the new version's title (default: the latest version's title)")
    .addHelpText(
      'after',
      `
Struct saves the version only if the report is still at --expected-version
(artifact_changed otherwise). Take the Markdown, version and visibility from the same answer:
  struct agent artifacts show <id> --json > report.json
  jq -j .version.markdown report.json > report.md   # then edit report.md
  struct agent artifacts append <id> --file report.md --expected-version "$(jq .version.version report.json)" \\
    --expected-visibility "$(jq -r .visibility report.json)"
A report you shared after writing it privately needs --expected-visibility team, so a version
you drafted privately is never shared without saying so (artifact_audience_changed otherwise).
The new version has no attachments; earlier versions keep theirs.`
    )
    .action(async (id: string, options: ArtifactsAppendOptions) => {
      await artifactsAppendCommand(id, options);
    });
}

const dashboards = program
  .command('dashboards')
  .description(
    'Saved dashboards: struct.dashboard/v1 documents, checked against your telemetry on every save'
  )
  .addHelpText(
    'after',
    `
Every save checks the document and runs each panel's queries once, then reports each panel:
has_data, empty, error, timed_out or not_run. A panel without data never blocks the save; an
invalid document does (dashboard_invalid, with each problem at its JSON Pointer). Saved
dashboards are in preview: a workspace without them gets dashboards_disabled.`
  );
dashboards
  .command('list')
  .description('List dashboards you can read, most recently changed first')
  .option('--search <words>', 'only dashboards with these words in the title or folder')
  .option('--folder <folder>', 'only dashboards in this folder')
  .addOption(
    new Option('--visibility <visibility>', 'only team or private dashboards').choices(
      DASHBOARD_VISIBILITIES
    )
  )
  .option('--deleted', 'list deleted dashboards you can restore instead')
  .option('--limit <n>', 'how many to show, 1 to 100 (default: 25)')
  .option('--cursor <cursor>', 'continue from the nextCursor of an earlier page')
  .action(async (options: DashboardsListOptions) => {
    await dashboardsListCommand(options);
  });
dashboards
  .command('get')
  .description('Print a dashboard: its JSON document on stdout, or the full answer with --json')
  .argument('<id>', 'dashboard id or slug')
  .option('--version <n>', 'a saved version instead of the latest')
  .action(async (id: string, options: DashboardsGetOptions) => {
    await dashboardsGetCommand(id, options);
  });
dashboards
  .command('create')
  .description('Save a new dashboard from a struct.dashboard/v1 JSON file')
  .option('--file <path>', 'the dashboard document (required; - reads stdin)')
  .option('--dry-run', 'check the document and run its panels without saving')
  .addHelpText(
    'after',
    `
With your own login a new dashboard is private to you; an API key's is shared with your team.
Try it first:
  struct dashboards create --file dashboard.json --dry-run`
  )
  .action(async (options: DashboardsCreateOptions) => {
    await dashboardsCreateCommand(options);
  });
dashboards
  .command('update')
  .description('Save the whole document as a new version of a dashboard')
  .argument('<id>', 'dashboard id or slug')
  .option('--file <path>', 'the whole dashboard document (required; - reads stdin)')
  .option(
    '--expected-version <n>',
    'the latest version you reviewed (required); refused if the dashboard changed since'
  )
  .option('--dry-run', 'check the document and show what would change, without saving')
  .addHelpText(
    'after',
    `
Struct saves the version only if the dashboard is still at --expected-version
(dashboard_conflict otherwise). Take the document and version from the same answer:
  struct dashboards get <id> --json > d.json
  jq -j .documentText d.json > dashboard.json   # then edit dashboard.json
  struct dashboards update <id> --file dashboard.json --expected-version "$(jq .version.version d.json)" --dry-run`
  )
  .action(async (id: string, options: DashboardsUpdateOptions) => {
    await dashboardsUpdateCommand(id, options);
  });
dashboards
  .command('delete')
  .description('Delete a dashboard; it can be restored for 30 days')
  .argument('<id>', 'dashboard id or slug')
  .option('--yes', 'delete without asking (required without a terminal)')
  .option(
    '--expected-version <n>',
    'the latest version you reviewed; refused if the dashboard changed since (default: the latest now)'
  )
  .action(async (id: string, options: DashboardsDeleteOptions) => {
    await dashboardsDeleteCommand(id, options);
  });
dashboards
  .command('restore')
  .description('Restore a dashboard deleted in the last 30 days, with every version')
  .argument('<id>', 'dashboard id, from `struct dashboards list --deleted`')
  .action(async (id: string) => {
    await dashboardsRestoreCommand(id);
  });

registerSkills(agent.command('skills'));

function registerSkills(skills: Command): void {
  skills.description("Read and change the skills (Markdown instructions) Struct's agents follow");
  registerSkillSourceCommands(skills);
  skills
    .command('list')
    .description('List native Struct skills, newest first')
    .option('--page <n>', 'page to show, from 0')
    .option('--limit <n>', 'skills per page, 1 to 200 (default: 50)')
    .action(async (options: SkillsListOptions) => {
      await skillsListCommand(options);
    });
  skills
    .command('search')
    .description('Search native and all configured external skill sources')
    .argument('<query>', 'words to search for (at most 500 characters)')
    .option(
      '--source <id>',
      'struct or an external source id; repeatable (default: all)',
      (id: string, ids: string[] = []) => [...ids, id]
    )
    .option('--source-offset <n>', 'continue through sources, not result pages')
    .option('--limit <n>', 'how many to show, 1 to 20 (default: 10)')
    .action(async (query: string, options: SkillsSearchOptions) => {
      await skillsSearchCommand(query, options);
    });
  skills
    .command('show')
    .description('Read a native id in full or one chunk of a canonical skill reference')
    .argument('<id>', 'native id, struct:<id> or notion:<source-id>:<page-id>')
    .option('--offset <n>', 'chunk offset for a canonical reference')
    .option('--revision <revision>', 'require the revision from the previous read')
    .option(
      '--markdown',
      'export Markdown, warning if completeness is unknown; JSON takes precedence'
    )
    .action(async (id: string, options: SkillsShowOptions) => {
      await skillsShowCommand(id, options);
    });
  skills
    .command('create')
    .description('Create a skill from a Markdown file')
    .option('--title <title>', 'short name (required)')
    .option('--description <text>', 'when to use it; search matches it')
    .option('--file <path>', 'the skill in Markdown (required; - reads stdin)')
    .option(
      '--scope <channel-id>',
      "only that Slack channel's teammate can use it; needs Configure (default: global)"
    )
    .addHelpText(
      'after',
      `
Running create twice makes two skills.`
    )
    .action(async (options: SkillsCreateOptions) => {
      await skillsCreateCommand(options);
    });
  skills
    .command('edit')
    .description("Change a skill's title, description, Markdown or scope")
    .argument('<id>', 'skill id')
    .option('--title <title>', 'new title')
    .option('--description <text>', 'new description')
    .addOption(new Option('--clear-description', 'remove the description').conflicts('description'))
    .option('--file <path>', 'replace the whole body with this Markdown file (- reads stdin)')
    .option(
      '--expected-version <n>',
      'refuse the edit unless the skill is still at this version (default: the current one)'
    )
    .option('--scope <channel-id>', "move it to that Slack channel's teammate; needs Configure")
    .addOption(
      new Option(
        '--global',
        'make it available to every agent; moving a scoped skill to global needs Configure'
      ).conflicts('scope')
    )
    .addHelpText(
      'after',
      `
Struct refuses an edit when the skill changed since the version it was based on
(skill_version_conflict). To edit the Markdown safely, take it and the version from the
same answer:
  struct agent skills show <id> --json > skill.json
  jq -j .markdownBody skill.json > skill.md   # then edit skill.md
  struct agent skills edit <id> --file skill.md --expected-version "$(jq .version skill.json)"`
    )
    .action(async (id: string, options: SkillsEditOptions) => {
      await skillsEditCommand(id, options);
    });
  skills
    .command('delete')
    .description('Delete a skill')
    .argument('<id>', 'skill id')
    .option('--yes', 'delete without asking')
    .action(async (id: string, options: SkillsDeleteOptions) => {
      await skillsDeleteCommand(id, options);
    });
}

const members = program
  .command('members')
  .description("List the workspace's members; invite them, change roles and remove them (admins)")
  .addHelpText(
    'after',
    `
Listing workspace members needs any login. Other member commands need a workspace admin whose
login has the admin permission, approved on the consent screen: run \`struct login --admin\`.
Name a member by user id (user_…, from \`struct members list --json\`) or email address.`
  );
members
  .command('list')
  .description('List members and their roles (admin or member), admins first')
  .action(async () => {
    await membersListCommand();
  });
members
  .command('invite')
  .description('Invite someone by email; they get a link to join with this role')
  .argument('<email>', 'their email address')
  .addOption(
    new Option('--role <role>', 'the role they get on joining')
      .choices(MEMBER_ROLES)
      .makeOptionMandatory()
  )
  .action(async (email: string, options: MembersInviteOptions) => {
    await membersInviteCommand(email, options);
  });
const invites = members.command('invites').description('Pending invitations');
invites
  .command('list')
  .description('List pending invitations, newest first')
  .action(async () => {
    await membersInvitesListCommand();
  });
invites
  .command('revoke')
  .description('Revoke a pending invitation; its link stops working')
  .argument('<invitation-id>', 'orginv_… from `struct members invites list`')
  .action(async (id: string) => {
    await membersInvitesRevokeCommand(id);
  });
members
  .command('set-role')
  .description("Change a member's role (not your own)")
  .argument('<user>', 'user id (user_…) or email address')
  .addArgument(new Argument('<role>', 'admin or member').choices(MEMBER_ROLES))
  .action(async (user: string, role: MemberRole) => {
    await membersSetRoleCommand(user, role);
  });
members
  .command('remove')
  .description('Remove a member from the workspace (not yourself); their logins stop working')
  .argument('<user>', 'user id (user_…) or email address')
  .option('--yes', 'remove without asking (required without a terminal)')
  .action(async (user: string, options: MembersRemoveOptions) => {
    await membersRemoveCommand(user, options);
  });

const settings = program.command('settings').description('Workspace settings');
const connectionsAccess = settings
  .command('connections-access')
  .description('Who may add, change or remove connections ("Restrict connections to admins")');
connectionsAccess
  .command('get')
  .description('Show the policy and whether this login may manage connections')
  .action(async () => {
    await connectionsAccessGetCommand();
  });
connectionsAccess
  .command('set')
  .description(
    'Turn "Restrict connections to admins" on (true) or off (false); workspace admins only'
  )
  .addOption(
    new Option('--admins-only <value>', 'true: only admins manage connections; false: every member')
      .choices(ADMINS_ONLY_VALUES)
      .makeOptionMandatory()
  )
  .action(async (options: ConnectionsAccessSetOptions) => {
    await connectionsAccessSetCommand(options);
  });

registerTelemetryCommands(program, CLOUD_TELEMETRY);
registerMonitorCommands(program);
registerNotificationGroupCommands(program, GROUP_RECIPIENTS);

const phoneNumbers = program
  .command('phone-numbers')
  .description('Your verified phone numbers, which notification groups can text')
  .addHelpText(
    'after',
    `
Struct texts only numbers their owner verified. \`add\` has Struct text a code to the number
(E.164, such as +14155550100); \`verify\` with that code stores the number for you. A notification
group's --sms numbers can then list it. A number that replies STOP gets no
texts until you verify it again (and reply START from the phone). Your own numbers need a
person's login; \`list --workspace\` (every number a current member verified) works for any login.

A workspace admin adds a member's number with \`add --for <email>\`: nothing is texted, and it
waits until that member verifies it from the printed link, which works only for them for 7 days.
\`pending\` lists those numbers and \`cancel <id>\` ends one.

  struct phone-numbers add +14155550100
  struct phone-numbers verify +14155550100 --code 123456
  struct phone-numbers list --workspace
  struct phone-numbers remove +14155550100
  struct phone-numbers add +14155550199 --for sam@example.com`
  );
phoneNumbers
  .command('list')
  .description('List your verified phone numbers')
  .option('--workspace', 'every number a member of the workspace verified, with its owners')
  .action(async (options: PhoneNumbersListOptions) => {
    await phoneNumbersListCommand(options);
  });
phoneNumbers
  .command('add')
  .description("Text a verification code to a number, or add a member's number (--for)")
  .argument('<number>', 'phone number in E.164, such as +14155550100')
  .option(
    '--for <email>',
    'admins: add it for this member, who verifies it from the printed link; nothing is texted'
  )
  .action(async (number: string, options: PhoneNumbersAddOptions) => {
    await phoneNumbersAddCommand(number, options);
  });
phoneNumbers
  .command('verify')
  .description('Check the texted code; the number is then verified for you')
  .argument('<number>', 'the number given to `add`')
  .requiredOption('--code <code>', 'the code Struct texted')
  .action(async (number: string, options: PhoneNumbersVerifyOptions) => {
    await phoneNumbersVerifyCommand(number, options);
  });
phoneNumbers
  .command('remove')
  .description(
    'Remove one of your numbers; groups stop texting it unless another member verified it'
  )
  .argument('<number>', 'one of your numbers')
  .action(async (number: string) => {
    await phoneNumbersRemoveCommand(number);
  });
phoneNumbers
  .command('pending')
  .description('Admins: list numbers added for members that wait for them to verify')
  .action(async () => {
    await phoneNumbersPendingCommand();
  });
phoneNumbers
  .command('cancel')
  .description(
    'Cancel a number added for a member (yours, or any as an admin); its link stops working'
  )
  .argument('<id>', 'the ID from `pending`')
  .action(async (id: string) => {
    await phoneNumbersCancelCommand(id);
  });

registerKeyCommands(program, CLOUD_KEYS);

const collector = program
  .command('collector')
  .description('Set up the Struct Collector on your hosts, Kubernetes or Docker')
  .addHelpText(
    'after',
    `
install creates a telemetry-only API key (requires \`struct login --admin\` in a claimed workspace)
and prints the install commands. The key is never inside a command: without --json and --key-file it is
the only stdout line, so \`export STRUCT_INGEST_KEY=$(struct collector install --platform linux)\` keeps it,
and the commands go to stderr. --no-key prints the commands only, for a key you already have.`
  );
collector
  .command('install')
  .description('Create a telemetry-only API key and print the install commands for one platform')
  .addOption(
    new Option('--platform <platform>', 'where the collector runs').choices([
      ...COLLECTOR_PLATFORMS,
    ])
  )
  .option(
    '--presets <list>',
    'comma-separated presets (default: hosts on linux and docker; see `struct collector presets`)'
  )
  .option('--environment <name>', 'stamped on everything sent, for example production')
  .option(
    '--cluster-name <name>',
    'Kubernetes only: stamped on everything sent as k8s.cluster.name'
  )
  .option('--key-name <name>', 'name of the new API key (default: Struct Collector (<platform>))')
  .option(
    '--key-file <path>',
    'write the new key to this new file (mode 0600) instead of printing it'
  )
  .option('--no-key', 'create no key: print the commands for a key already in STRUCT_INGEST_KEY')
  .action(async (options: CollectorInstallOptions) => {
    await collectorInstallCommand(options);
  });
collector
  .command('presets')
  .description('List the presets and where each one runs')
  .action(() => {
    collectorPresetsCommand();
  });

// GitHub repository, Sentry organization and Slack channel settings (after the other commands).
const github = registerOAuthAppCommands(program);
const deployWebhook = github
  .command('deploy-webhook')
  .description(
    'The repository webhook that reports finished deploy workflow runs (workspace admins)'
  )
  .addHelpText(
    'after',
    `${ADMIN_HELP} show prints the payload URL and only a fingerprint of the secret. create
and rotate print the secret in full only when Struct makes a new one, once: store or paste
it right away.`
  );
deployWebhook
  .command('show')
  .description('Show the webhook status (the secret is never shown, only its fingerprint)')
  .action(async () => {
    await githubWebhookShowCommand();
  });
deployWebhook
  .command('create')
  .description('Create or repair the webhook on the default repository')
  .action(async () => {
    await githubWebhookCreateCommand();
  });
deployWebhook
  .command('rotate')
  .description('Replace the webhook secret; deliveries stop until GitHub has it')
  .option('--yes', 'rotate without asking (required without a terminal)')
  .action(async (options: GithubWebhookRotateOptions) => {
    await githubWebhookRotateCommand(options);
  });

registerObservationCommands(program, registerObservationScopeArchive);

runProgram(program);
