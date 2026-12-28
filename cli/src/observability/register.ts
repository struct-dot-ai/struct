/**
 * The observability commands both modes of the `struct` CLI register: `docs`, `doctor`, `telemetry`,
 * `monitors`, `notification-groups`, `keys` and `observations`. Wording that differs between the
 * modes comes from the edition (`edition().text`); commands, options and destination kinds only
 * one mode has are added through the extras each function takes, at fixed places, so the shared
 * commands keep their order and help text in both modes.
 */

import { Option, type Command } from 'commander';
import type { DescribeTelemetrySignal } from '../generated/cloud.js';
import { usageError } from '../cli/runtime.js';
import { collectValues } from '../cli/validation.js';
import { doctorCommand } from '../commands/doctor.js';
import { docsListCommand, docsSearchCommand, docsShowCommand } from '../commands/docs.js';
import {
  API_KEYS,
  INGEST_KEYS,
  KEY_PRESETS,
  type KeyKind,
  type KeyPresets,
  keysCreateCommand,
  type KeysCreateOptions,
  keysGrantCommand,
  keysListCommand,
  type KeysListOptions,
  keysRevokeCommand,
  keysUngrantCommand,
} from '../commands/keys.js';
import {
  monitorsChartCommand,
  type MonitorsChartOptions,
  monitorsCreateCommand,
  monitorsDeleteCommand,
  type MonitorsDeleteOptions,
  monitorsFiringsCommand,
  type MonitorsFiringsOptions,
  monitorsGetCommand,
  monitorsListCommand,
  monitorsPreviewCommand,
  type MonitorsBodyOptions,
  monitorsResolveCommand,
  type MonitorsResolveOptions,
  monitorsSilenceCommand,
  type MonitorsSilenceOptions,
  monitorsTemplatesCommand,
  monitorsUnsilenceCommand,
  monitorsUpdateCommand,
} from '../commands/monitors.js';
import {
  type GroupDestinationKinds,
  notificationGroupsCreateCommand,
  type NotificationGroupsCreateOptions,
  notificationGroupsDeleteCommand,
  type NotificationGroupsDeleteOptions,
  notificationGroupsGetCommand,
  notificationGroupsListCommand,
  type NotificationGroupsListOptions,
  notificationGroupsTestCommand,
  notificationGroupsUpdateCommand,
  type NotificationGroupsUpdateOptions,
  notificationGroupsUsageCommand,
  type SlackChannelSettings,
} from '../commands/notification-groups.js';
import {
  checkObservations,
  diffObservations,
  draftObservations,
  listObservationPreviewsCommand,
  observationGuideCommand,
  observationPreviewStatus,
  observationsHistory,
  observationsScopes,
  observationsStatus,
  previewObservations,
  publishObservations,
  showObservation,
  stopObservation,
  stopObservationPreviewCommand,
  validateObservations,
  verifyObservationsCommand,
} from '../commands/observations.js';
import {
  DEFAULT_MAX_ROWS,
  MAX_PAGE_RETRIES,
  MAX_RETRY_WAIT_SECONDS,
  telemetryDescribeCommand,
  type TelemetryDescribeOptions,
  telemetryGuideCommand,
  telemetryLogCommand,
  telemetryQueryCommand,
  type TelemetryQueryOptions,
  type TelemetryRowOptions,
  telemetryServicesCommand,
  type TelemetryServicesOptions,
  telemetrySpanCommand,
} from '../commands/telemetry.js';
import { edition } from './edition.js';

/** `struct docs [topic]`, `docs list` and `docs search <query...>`: the bundled offline docs. */
export function registerDocsCommands(program: Command): void {
  const text = edition().text;
  const docs = program
    .command('docs [topic]')
    .description(text.docsDescription)
    .addHelpText('after', text.docsExamples)
    .action((topic: string | undefined) => {
      if (!topic) {
        docsListCommand();
      } else {
        docsShowCommand(topic);
      }
    });
  docs
    .command('list')
    .description('List all bundled offline documentation topics')
    .action(() => {
      docsListCommand();
    });
  docs
    .command('search <query...>')
    .description('Search bundled offline documentation by keywords')
    .action((words: string[]) => {
      docsSearchCommand(words.join(' '));
    });
}

/** What a mode adds to `struct telemetry`. */
export interface TelemetryExtras {
  /** Commands after `services` (before `query`). */
  afterServices?(telemetry: Command): void;
}

/** `struct doctor` and `struct telemetry services|query|describe|guide|span|log`. */
export function registerTelemetryCommands(program: Command, extras: TelemetryExtras = {}): void {
  program
    .command('doctor')
    .description('Diagnose telemetry and live Observation setup without changing the service')
    .requiredOption('--service <name>', 'exact service.name')
    .requiredOption('--environment <name>', 'exact deployment.environment.name')
    .option('--since <when>', 'look back from now (default: 15m, at least 1m and at most 30d)')
    .action(doctorCommand);
  const telemetry = program
    .command('telemetry')
    .description('Check the telemetry your services send to Struct');
  telemetry
    .command('services')
    .description(
      'List services with telemetry in the window and the age of their newest traces, logs and metrics'
    )
    .option(
      '--since <when>',
      'look back to an age (30m, 12h, 7d), a date (2026-10-01) or a time with a zone (default: 24h, at most 30 days)'
    )
    .action(async (options: TelemetryServicesOptions) => {
      await telemetryServicesCommand(options);
    })
    .addHelpText(
      'after',
      `
The window uses each record's own timestamp (when the service produced it), not when Struct
received it. Exits 1 with the code no_telemetry when no records fall in the window, so a setup
script can wait on it. Set up sending first: https://docs.struct.ai/send-your-data`
    );
  extras.afterServices?.(telemetry);

  telemetry
    .command('query')
    .description('Run a query document against your Struct traces, logs and metrics')
    .option('--document <json>', 'the query document, as JSON')
    .option('--file <path>', 'read the query document from a UTF-8 file (- reads stdin)')
    .option(
      '--all',
      'read a raw, table or trace_summary result to its end, following nextCursor; prints one JSON row per line'
    )
    .option(
      '--max-rows <n>',
      `with --all, stop after the page that reaches n rows (default ${DEFAULT_MAX_ROWS}, at most 1000000)`
    )
    .addOption(new Option('--sql <query>', 'removed in CLI 5').hideHelp())
    .action(async (options: TelemetryQueryOptions) => telemetryQueryCommand(options))
    .addHelpText(
      'after',
      `
A query document names its queries, a time range and a result shape. Find field and metric names
with \`struct telemetry describe\`, and read the language with \`struct telemetry guide\`
or https://docs.struct.ai/observability/query-language. An invalid document exits 1 with the code
query_invalid and says how to fix it. A raw or table result with more rows carries result.nextCursor:
run the same document with that value as "cursor" in one of its queries to read the next page. Example:
  struct telemetry query --json --document '{"kind": "query", "range": {"last": "1h"}, "result": "table",
    "queries": [{"name": "spans", "signal": "traces", "aggregation": "count()", "groupBy": ["service.name"]}]}'

--all does that for you: it writes each page's nextCursor as "cursor" (in the query that already has
one, else the first query) and prints every row each page of a raw, table or trace_summary result
returns on stdout, one JSON object per
line, in order (a table ordered by a value can skip or repeat a group whose value changes between
pages). Other results come back whole: run them without --all. A 429 or 503
is waited out for its Retry-After (up to ${MAX_PAGE_RETRIES} times a page, ${MAX_RETRY_WAIT_SECONDS} s each). It ends with one
line on stderr: the end (exit 0), or where it stopped: the row cap (row_cap_reached), a failure (its
own code and exit code, 4 for a login) or Ctrl-C (cancelled), with the "cursor" to continue from when
there is one. With --json, the last stdout line is not a row: {"complete":true,"rows":N,"pages":N},
or {"error":{...,"cursor","cursorQuery"}}. A failure other than Ctrl-C on the first request of a
document without a cursor is reported as without --all.
  struct telemetry query --all --file errors.json > rows.ndjson`
    );
  telemetry
    .command('describe <signal>')
    .description('List the services, fields and metrics a query can name (traces, logs or metrics)')
    .option('--search <words>', 'words for what you need, best match first')
    .option('--service <name>', 'only telemetry from this exact service.name')
    .option('--field <name>', "one field's top values, or one metric's labels")
    .addOption(
      new Option('--lookback <window>', 'how far back to look (default: 24h)').choices([
        '1h',
        '24h',
        '7d',
      ])
    )
    .option('--page <number>', 'page of the ranked list, from 1')
    .option('--page-size <number>', 'items per page, 5 to 100 (default: 25)')
    .action(async (signal: string, options: TelemetryDescribeOptions) => {
      if (!['traces', 'logs', 'metrics'].includes(signal)) {
        throw usageError('Give a signal: traces, logs or metrics.');
      }
      await telemetryDescribeCommand(signal as DescribeTelemetrySignal, options);
    });
  telemetry
    .command('guide [topic]')
    .description("The query language's guide, or one worked example such as top_n or semijoin")
    .action(async (topic: string | undefined) => telemetryGuideCommand(topic));
  telemetry
    .command('span <trace-id> <span-id>')
    .description('Read one span in full: every stored column (a raw query with select ["*"])')
    .option(
      '--since <when>',
      'how far back to look: 30m, 6h, 7d or a time (default: 24h, at most 30d)'
    )
    .action(async (traceId: string, spanId: string, options: TelemetryRowOptions) =>
      telemetrySpanCommand(traceId, spanId, options)
    )
    .addHelpText(
      'after',
      "\nA span's logs are a separate raw logs query filtered by trace_id and span_id (`struct telemetry guide full_row`)."
    );
  telemetry
    .command('log <id>')
    .description('Read one log row in full by its id (the `id` of a raw logs row)')
    .option(
      '--since <when>',
      'how far back to look: 30m, 6h or a time (default: 1h; each hour adds a few seconds)'
    )
    .option(
      '--at <timestamp>',
      "the row's timestamp from the raw query: reads only the 2 seconds around it, at any age"
    )
    .action(async (id: string, options: TelemetryRowOptions) => telemetryLogCommand(id, options));
}

/** `struct monitors …`: Struct's own monitors. */
export function registerMonitorCommands(program: Command): void {
  const text = edition().text;
  const monitors = program
    .command('monitors')
    .description("Struct's own monitors: alert rules on the telemetry your services send to Struct")
    .addHelpText(
      'after',
      `
${text.monitorsHelpBefore}Bodies for create, update and preview are the API's monitor JSON,
read with --file <path> (or --file - for stdin); start from \`struct monitors templates --json\`
or worked examples via \`struct telemetry guide\` (including \`presentation\`, \`heartbeat\`, \`freshness\`,
\`slo_burn\`, \`anomaly\`, and \`observation_health\`).
A condition monitor requires a \`presentation\` block on create (\`headline\`, optional \`resolvedHeadline\`, \`detail\`, \`note\`, \`links\`, \`groupNoun\`, \`subject\`; \`{value}\` already includes its unit):
  {"name": "Checkout p95 latency", "severity": "warning", "sourceType": "condition",
   "sourceConfig": {"condition": {"version": "struct-condition/1", "kind": "monitor",
     "queries": [{"name": "A", "signal": "traces", "filter": "service.name = 'checkout-api'", "aggregation": "p95(duration)"}],
     "window": "5m", "cadence": "1m", "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 1000},
     "presentation": {"headline": "checkout-api spans took {value} at p95", "subject": "checkout-api"}}, "preset": null},
   "deliveryConfigs": []}
An Observation emits telemetry. A monitor evaluates a condition on it. Reuse existing signals first.
For a missing signal, use \`struct observations guide\` and verify the output in the intended scope.
An Observation preview estimates volume. A monitor preview tests a rule against recorded data.
Always backtest with \`struct monitors preview --file monitor.json --json\` before creating and check \`cardPreview\` when present.
After creating, read back \`struct monitors get <monitor-id> --json\` and check evaluation and delivery separately.
Preview returns query.error: text mode exits 1 with query_failed; --json prints the response and exits 0.${text.monitorsHelpAfter}`
    );
  monitors
    .command('list')
    .description('List monitors with their state, severity, source and threshold')
    .action(async () => {
      await monitorsListCommand();
    });
  monitors
    .command('get')
    .description(
      'Show one monitor (--json for its full configuration; webhook secrets stay hidden)'
    )
    .argument('<id>', 'monitor id')
    .action(async (id: string) => {
      await monitorsGetCommand(id);
    });
  monitors
    .command('templates')
    .description('List monitor templates with their recommended defaults')
    .action(async () => {
      await monitorsTemplatesCommand();
    });
  monitors
    .command('preview')
    .description('Backtest a monitor before saving it: how often it would have fired')
    .option('--file <path>', 'the monitor as JSON, or - for stdin')
    .action(async (options: MonitorsBodyOptions) => {
      await monitorsPreviewCommand(options);
    });
  monitors
    .command('create')
    .description('Create a monitor')
    .option('--file <path>', 'the monitor as JSON, or - for stdin')
    .action(async (options: MonitorsBodyOptions) => {
      await monitorsCreateCommand(options);
    });
  monitors
    .command('update')
    .description('Change a monitor: only the fields in the JSON change')
    .argument('<id>', 'monitor id')
    .option('--file <path>', 'the fields to change as JSON, or - for stdin')
    .action(async (id: string, options: MonitorsBodyOptions) => {
      await monitorsUpdateCommand(id, options);
    });
  monitors
    .command('delete')
    .description('Delete a monitor; its open alerts are closed and its channels told')
    .argument('<id>', 'monitor id')
    .option('--yes', 'delete without asking (required without a terminal)')
    .action(async (id: string, options: MonitorsDeleteOptions) => {
      await monitorsDeleteCommand(id, options);
    });
  monitors
    .command('silence')
    .description('Mute a monitor for a while: no new evaluations start until the silence ends')
    .argument('<id>', 'monitor id')
    .option('--for <duration>', 'how long, such as 30m, 2h or 1d')
    .option('--until <time>', 'until a time with a zone, such as 2026-11-01T09:00:00Z')
    .option('--reason <text>', 'why (shown in the history)')
    .action(async (id: string, options: MonitorsSilenceOptions) => {
      await monitorsSilenceCommand(id, options);
    });
  monitors
    .command('unsilence')
    .description('End every active silence on a monitor now')
    .argument('<id>', 'monitor id')
    .action(async (id: string) => {
      await monitorsUnsilenceCommand(id);
    });
  monitors
    .command('firings')
    .description(text.monitorFirings)
    .argument('[id]', 'monitor id')
    .option('--open', 'only open firings')
    .option('--all', text.monitorFiringsAll)
    .option('--since <time>', 'list firings that started on or after a date, timestamp or age')
    .option('--limit <n>', 'how many per page, 1 to 200 (default: 50)')
    .option('--page <n>', 'which page (default: 1)')
    .action(async (id: string | undefined, options: MonitorsFiringsOptions) => {
      await monitorsFiringsCommand(id, options);
    });
  monitors
    .command('resolve')
    .description('Close an open firing now; announced alerts get an all-clear')
    .argument('<monitor-id>', 'monitor id')
    .argument('<firing-id>', 'firing id (from `struct monitors firings`)')
    .option('--reason <text>', 'why (shown in the history)')
    .action(async (monitorId: string, firingId: string, options: MonitorsResolveOptions) => {
      await monitorsResolveCommand(monitorId, firingId, options);
    });
  monitors
    .command('chart')
    .description("Show the monitor's value over time, with its threshold and firings")
    .argument('<id>', 'monitor id')
    .option('--window <duration>', 'how far back, such as 6h or 7d (default: the server picks)')
    .option('--bucket <duration>', 'bucket width, such as 5m (default: the monitor cadence)')
    .action(async (id: string, options: MonitorsChartOptions) => {
      await monitorsChartCommand(id, options);
    });
}

/**
 * What a mode adds to `struct notification-groups`: destination kinds besides Slack and webhooks,
 * and what the Slack channels its flags add carry besides their id.
 */
export interface NotificationGroupExtras {
  /** How their destinations read, and what their flags do. */
  kinds?: GroupDestinationKinds;
  /** Their flags on `create`, after --channel. */
  createFlags?(command: Command): void;
  /** Their flags on `update`, after --remove-channel. */
  updateFlags?(command: Command): void;
  /** What the added Slack channels carry, and its flags. */
  slack?: SlackChannelExtras;
  /** Commands after `update` (before `test`). */
  commands?(group: Command): void;
}

/** What the Slack channels a mode's flags add carry besides their id, and the flags that give it. */
export interface SlackChannelExtras extends SlackChannelSettings {
  /** Its flags on `create`, after --channel. */
  createFlags(command: Command): void;
  /** Its flags on `update`, after --add-channel. */
  updateFlags(command: Command): void;
}

/** `struct notification-groups list|get|create|update|test|delete`. */
export function registerNotificationGroupCommands(
  program: Command,
  extras?: NotificationGroupExtras
): void {
  const text = edition().text;
  const kinds = extras?.kinds;
  const slack = extras?.slack;
  const notificationGroups = program
    .command('notification-groups')
    .description(text.groupsDescription)
    .addHelpText('after', text.groupsHelp);
  notificationGroups
    .command('list')
    .description('List notification groups with their destinations and how many monitors use them')
    .option(
      '--query <text>',
      'only groups whose name, description, Slack channel id or webhook host contains this'
    )
    .action(async (options: NotificationGroupsListOptions) => {
      await notificationGroupsListCommand(options, kinds);
    });
  notificationGroups
    .command('usage <id>')
    .description('List the IDs and names of attached alert rules')
    .action(notificationGroupsUsageCommand);
  notificationGroups
    .command('get')
    .description('Show one notification group')
    .argument('<id>', 'group id')
    .action(async (id: string) => {
      await notificationGroupsGetCommand(id, kinds);
    });
  const create = notificationGroups
    .command('create')
    .description('Create a notification group from flags or a JSON file')
    .option('--name <name>', 'the group name')
    .option('--description <text>', 'what the group is for')
    .option('--channel <channel>', text.groupChannel, collectValues);
  slack?.createFlags(create);
  extras?.createFlags?.(create);
  create
    .option('--repeat <interval>', text.groupCreateRepeat)
    .option('--file <path>', 'the group as JSON, or - for stdin (instead of the flags)')
    .action(async (options: NotificationGroupsCreateOptions) => {
      await notificationGroupsCreateCommand(options, kinds, slack);
    });
  const update = notificationGroups
    .command('update')
    .description('Change a notification group: only what the flags or the JSON name changes')
    .argument('<id>', 'group id')
    .option('--name <name>', 'rename the group')
    .option('--description <text>', 'change the description ("" clears it)')
    .option('--add-channel <channel>', text.groupAddChannel, collectValues);
  slack?.updateFlags(update);
  update.option(
    '--remove-channel <channel-id>',
    'remove a Slack channel; repeat for more',
    collectValues
  );
  extras?.updateFlags?.(update);
  update
    .option('--repeat <interval>', text.groupUpdateRepeat)
    .option('--file <path>', 'the fields to change as JSON, or - for stdin (instead of the flags)')
    .action(async (id: string, options: NotificationGroupsUpdateOptions) => {
      await notificationGroupsUpdateCommand(id, options, kinds, slack);
    });
  extras?.commands?.(notificationGroups);
  notificationGroups
    .command('test')
    .description(
      'Send a clearly marked [Test] notification to every configured destination in the group'
    )
    .argument('<id>', 'group id')
    .action(async (id: string) => {
      await notificationGroupsTestCommand(id);
    });
  notificationGroups
    .command('delete')
    .description('Delete a notification group no monitor uses')
    .argument('<id>', 'group id')
    .option('--yes', 'delete without asking (required without a terminal)')
    .action(async (id: string, options: NotificationGroupsDeleteOptions) => {
      await notificationGroupsDeleteCommand(id, options);
    });
}

/** What a mode adds to `struct keys`. */
export interface KeyExtras {
  /** The kinds of key, in order (default: ingest and API keys). */
  kinds?: KeyKind[];
  /** Scope presets for this mode; custom scopes are available in both. */
  presets?: KeyPresets;
  /** Options of `struct keys api create`, after --scope (before --grant). */
  apiCreateOptions?(create: Command): void;
}

function registerKeyList(group: Command, kind?: KeyKind): void {
  group
    .command('list')
    .description(
      kind
        ? `List ${kind.listed} keys (metadata only)`
        : 'List all API and legacy ingest keys with their permissions'
    )
    .option('--all', 'include expired keys')
    .option('--limit <n>', 'how many to show, 1 to 100 (default: 20)')
    .option('--page <n>', 'page to show, from 0')
    .action(async (options: KeysListOptions) => {
      await keysListCommand(kind, options);
    });
}

/** `struct keys list` and the existing commands under each kind of key. */
export function registerKeyCommands(program: Command, extras: KeyExtras = {}): void {
  const text = edition().text;
  const presets = extras.presets ?? KEY_PRESETS;
  const keys = program
    .command('keys')
    .description(text.keysDescription)
    .addHelpText('after', text.keysHelp);
  registerKeyList(keys);
  for (const kind of extras.kinds ?? [INGEST_KEYS, API_KEYS]) {
    const group = keys.command(kind.name).description(`Manage ${kind.manages}`);
    registerKeyList(group, kind);
    const create = group
      .command('create')
      .description('Create a key and print it once')
      .option('--name <name>', 'name shown in the key list (required)')
      .option('--description <text>', 'what the key is for')
      .option('--expires-at <when>', 'expiry: a date (UTC midnight) or a time with a zone');
    if (kind === API_KEYS) {
      create.addOption(
        new Option('--preset <name>', 'choose a set of scopes, or custom with --scope').choices([
          ...Object.keys(presets),
          'custom',
        ])
      );
      create.option('--scope <scope>', text.apiKeyScopes, collectValues);
      extras.apiCreateOptions?.(create);
      create.option(
        '--grant <service:environment>',
        'with observations:read, allow this exact pair; repeat for more',
        collectValues
      );
      create.addOption(
        new Option(
          '--all-services',
          'with observations:read, allow every service and environment instead of --grant'
        ).conflicts('grant')
      );
      create.addHelpText(
        'after',
        [
          '\nPresets:',
          ...Object.entries(presets).map(([name, scopes]) => `  ${name}: ${scopes.join(', ')}`),
          '  custom: specify one or more --scope values',
          'With observations:read choose --grant or --all-services. The mode cannot change later.',
          'Only the secret is printed on stdout (the token field with --json). Store it now.',
        ].join('\n')
      );
    }
    if (kind === INGEST_KEYS) {
      create.option(
        '--grant <service:environment>',
        'read configured observations only for this pair; repeat for more (default: every service and environment, which cannot change later)',
        collectValues
      );
    }
    create.action(async (options: KeysCreateOptions) => {
      await keysCreateCommand(kind, options, presets);
    });
    group
      .command('revoke')
      .description(
        'Revoke a key; it stops working, but running processes keep any observations they already installed'
      )
      .argument('<id>', 'key id (from list)')
      .action(async (id: string) => {
        await keysRevokeCommand(kind, id);
      });
    if (kind.pairs) {
      group
        .command('grant')
        .description('Let a key created with --grant read one more service and environment')
        .argument('<id>', 'key id (from list)')
        .argument('<service:environment>', 'for example checkout-api:production')
        .action(async (id: string, pair: string) => {
          await keysGrantCommand(kind, id, pair);
        });
      group
        .command('ungrant')
        .description(
          'Stop a key reading one service and environment; running processes keep what they installed'
        )
        .argument('<id>', 'key id (from list)')
        .argument('<grant-id>', 'grant id (from list)')
        .action(async (id: string, grantId: string) => {
          await keysUngrantCommand(kind, id, grantId);
        });
    }
  }
}

/** `struct observations …`: validate, draft, review, publish, preview, verify and stop Observations. */
export function registerObservationCommands(
  program: Command,
  extras?: (observations: Command, scopes: Command) => void
): void {
  const text = edition().text;
  const group = program
    .command('observations')
    .description(
      'Validate SIL, review and publish permanent or temporary observations, verify live delivery and stop capture'
    )
    .addHelpText(
      'after',
      `
Validation runs on Struct. Drafts do not publish. Publication and ready artifacts do not confirm
SDK installation: run \`struct observations verify <scope-id>\` to check active SDK health and
captured rows.

Quick guide & worked SIL examples (works offline):
  struct observations guide
  struct observations guide event_on_return
${text.observationsOfflineDocs}
For Node Observation span parenting: struct docs typescript

Workflow (permanent baseline or short-lived auto-expiring triage overlays):
  struct observations validate --file obs.sil.json --json
  struct observations check --root . --file obs.sil.json --json
  struct observations draft --file draft.json --document obs.sil.json --json
  struct observations diff <draft-id> --json
  struct observations diff <draft-id> --observation <observation-id> --json
  struct observations publish <draft-id> --json
  struct observations verify <scope-id> --since 1h --json
To edit a published observation, read its exact SIL source first:
  struct observations show <observation-id> --scope <scope-id> --json
For a new baseline targeting future code, start its description with [awaiting-code] on its
own line. Read show --expectation. Verify after rollout and clear the line with setDescription.
Check the exact diff yourself. Follow the user's authorization and host approval rules.
Keep useful coverage as a baseline. For one-off capture, use {"kind":"overlay","id":"triage-<issue>"}
with completion {"expiresAfterSeconds":1800}. End early with an endOverlay draft or let it expire.

Optional volume estimate before publishing, only on request or when hot-path volume is uncertain:
  struct observations preview <draft-id> --for 5m --json
  struct observations preview-status <preview-id> --json
  struct observations previews --json
  struct observations preview-stop <preview-id> --json
This counts possible emissions. To test a monitor over actual telemetry:
  struct monitors preview --file monitor.json --json`
    );
  group
    .command('guide [topic]')
    .description(
      'Print the SIL authoring guide (offline), or one worked example such as event_on_return or span_with_duration'
    )
    .action((topic: string | undefined) => observationGuideCommand(topic));
  group
    .command('validate')
    .description('Validate exact SIL text on the server; store nothing')
    .requiredOption('--file <path>', 'SIL document as UTF-8 text; - reads stdin')
    .action(async (options: { file: string }) => validateObservations(options.file));
  group
    .command('check')
    .description(
      'Predict target compatibility against local source. Advisory only, with no publication or source upload'
    )
    .requiredOption('--root <path>', 'named Node package root or Python import root')
    .option('--scope <scope-id>', 'read all enabled baseline Observations from this scope')
    .option(
      '--file <path>',
      'check a validated SIL document or status --snapshot --json offline. Use - for stdin'
    )
    .addHelpText(
      'after',
      '\nThe Node checker ignores STRUCT_OBSERVATIONS_INCLUDE and STRUCT_OBSERVATIONS_EXCLUDE.\n' +
        'A compatible file can still be excluded at runtime.'
    )
    .action(checkObservations);
  group
    .command('draft')
    .description('Create an immutable draft from the API request JSON; publish separately')
    .requiredOption('--file <path>', 'draft request JSON; - reads stdin')
    .option('--document <path>', 'read exact SIL text into document; - reads stdin')
    .action(draftObservations);
  group
    .command('diff')
    .description(
      'Read one page of before/after changes with whole-draft counts, or named observations field by field'
    )
    .argument('<draft-id>')
    .option('--cursor <cursor>', 'nextCursor from the previous page')
    .option('--limit <n>', 'page size, 1–500 (default 100)')
    .option(
      '--observation <id>',
      "read these observations' field-level changes instead of the list (repeatable, at most 50)",
      (value: string, previous: string[] | undefined) => [...(previous ?? []), value]
    )
    .action(diffObservations);
  group
    .command('publish')
    .description('Publish a reviewed draft once; retry the same ID after an uncertain response')
    .argument('<draft-id>')
    .action(publishObservations);
  group
    .command('preview')
    .description(
      'Count what a draft would emit before publishing it: publishes a temporary counting copy that sends no values; needs publishing authority'
    )
    .argument('<draft-id>')
    .option('--for <duration>', 'how long to count, 1m to 15m (default 5m)')
    .action(previewObservations);
  group
    .command('preview-status')
    .description(
      "Read a preview's matches per second per output and per process; final 5 minutes after it ends"
    )
    .argument('<preview-id>')
    .action(observationPreviewStatus);
  group
    .command('previews')
    .description('List running previews, latest deadline first, with who started each')
    .option('--scope <scope-id>', 'only this scope')
    .option('--ended', 'also previews that ended or expired in the last 5 minutes')
    .option('--limit <n>', 'at most this many, 1–500 (default 100)')
    .action(listObservationPreviewsCommand);
  group
    .command('preview-stop')
    .description(
      'End a preview early; one that already ended or expired is left as is, so retrying is safe'
    )
    .argument('<preview-id>')
    .action(stopObservationPreviewCommand);
  const scopes = group
    .command('scopes')
    .description('List Observation scope IDs by service and environment')
    .action(observationsScopes);
  group
    .command('status')
    .description(text.observationsStatus)
    .argument('<scope-id>', 'scope ID returned by draft or scopes')
    .option('--revision <n>', 'read this publication receipt and artifact status')
    .option(
      '--observations',
      'list observations, including stopped ones; --json adds baseline/overlay owners and overlay revisions'
    )
    .option(
      '--snapshot',
      'read all enabled baselines at one revision (--json includes exact SIL source)'
    )
    .option('--cursor <cursor>', 'nextCursor from the previous observations page')
    .option('--limit <n>', 'observations page size, 1–500 (default 100)')
    .action(observationsStatus);
  group
    .command('history')
    .description(text.observationsHistory)
    .argument('[scope-id]', 'scope ID returned by draft or scopes')
    .option('--drafts', 'also list unpublished drafts')
    .option('--cursor <cursor>', 'nextCursor from the previous page')
    .option('--limit <n>', 'page size, 1–500 (default 100)')
    .action(observationsHistory);
  group
    .command('show')
    .description(
      "Read one observation's versions with their definitions and exact SIL source, to edit and redraft"
    )
    .argument('<observation-id>')
    .requiredOption('--scope <scope-id>', 'scope ID returned by draft or scopes')
    .option(
      '--expectation',
      'show only author intent for this Observation, independent of runtime health'
    )
    .action(showObservation);
  group
    .command('verify')
    .description(
      'Verify live Observation delivery: artifact readiness, active SDK health issues, captured rows, and whether the author expects upcoming code'
    )
    .argument('<scope-id>', 'scope ID returned by draft or scopes')
    .option('--since <when>', 'lookback window, e.g. 15m, 1h, 24h (default: 1h)')
    .option('--observation <id>', 'verify a single observation ID in this scope')
    .option('--revision <n>', 'compare live results with a publication revision in this scope')
    .addHelpText(
      'after',
      `
EXPECTATION (activationExpectation with --json) is awaiting_code when the first line of a
baseline's description is [awaiting-code], and current_code otherwise. A dash means the server
does not report it. It never changes STATUS or HEALTH. After rollout, verify fresh values, then
clear the line with setDescription.`
    )
    .action(verifyObservationsCommand);
  group
    .command('stop')
    .description(
      'Create and publish a stop for a baseline observation; does not confirm fleet completion'
    )
    .argument('<observation-id>')
    .requiredOption('--scope <scope-id>', 'scope ID returned by draft or scopes')
    .requiredOption(
      '--expected-revision <n>',
      'baselineRevision from status; stale writes are refused'
    )
    .action(stopObservation);
  extras?.(group, scopes);
}
