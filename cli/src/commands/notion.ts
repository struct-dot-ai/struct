/** Notion setup uses Struct's picker and versioned settings APIs, never provider credentials. */
import { Option, type Command } from 'commander';
import {
  getConnectionConnectionsConnectionIdGet,
  getConnectionToolsConnectionsConnectionIdToolsGet,
  searchNotionPagesConnectionsConnectionIdNotionPagesGet,
  updateConnectionConfigurationOauthConnectionsConnectionIdConfigurationPut,
} from '../generated/cloud.js';
import type {
  ConnectionDetail,
  ConnectionToolCatalog,
  NotionBrowserPage,
  NotionCustomConfiguration,
  SearchNotionPagesConnectionsConnectionIdNotionPagesGetParams as BrowseParams,
} from '../generated/cloud.js';
import { callSetup } from '../api/setup.js';
import { type Credential, resolveCredential } from '../auth/credentials.js';
import { CliError, result, plainText, shellArg, usageError } from '../cli/runtime.js';
import { integerOption, pageId, resourceId } from '../cli/validation.js';
import { serverOrigin } from '../config/server.js';
import { selectedCommand, terminalCommand } from '../config/target.js';
import { TIMEOUTS } from '../constants.js';

const MODES = ['read', 'write', 'read-write', 'none', 'custom'];
const SECTIONS = ['workspace', 'shared', 'private', 'favorite', 'recent'];
const KINDS = ['page', 'database', 'folder', 'teamspace', 'view', 'data_source'];
type Scope = 'connection' | 'workspace';
type Section = NonNullable<BrowseParams['section']>;

export function notionSettings(detail: ConnectionDetail): NotionCustomConfiguration {
  if (detail.provider !== 'notion' || detail.config?.type !== 'notion') {
    throw new CliError(
      'notion_connection_required',
      `Choose a Notion connection from \`${terminalCommand()} connections list --type notion\`.`
    );
  }
  return detail.config as NotionCustomConfiguration;
}

export async function readNotionSettings(id: string, credential: Credential) {
  return notionSettings(
    await callSetup((request) => getConnectionConnectionsConnectionIdGet(id, request), credential)
  );
}

export function notionSettingsLines(detail: ConnectionDetail): string[] {
  const config = notionSettings(detail);
  return [
    `Page scope: ${config.configured ? 'configured' : 'not configured'}`,
    `Tool mode: ${config.mode ?? 'read'}; revision: ${config.revision ?? 0}`,
    ...(config.roots ?? []).map(
      (root) => `  ${root.pageId}  ${plainText(root.title || 'Untitled page')}`
    ),
    ...(!config.configured
      ? [`Next: ${selectedCommand()} notion pages ${shellArg(detail.id)} --scope workspace`]
      : []),
  ];
}

// A location carries only returned navigation metadata. It is not authority: the
// API independently revalidates the complete path against current page roots.
interface Location {
  v: 1;
  server: string;
  connection: string;
  scope: Scope;
  section: Section;
  path: NotionBrowserPage[];
}

function locationToken(value: Location): string {
  return Buffer.from(JSON.stringify(value)).toString('base64url');
}

function readLocation(value: string, connection: string): Location {
  try {
    if (value.length > 32000 || !/^[\w-]+$/.test(value)) throw new Error();
    const location = JSON.parse(Buffer.from(value, 'base64url').toString('utf8')) as Location;
    if (
      location.v !== 1 ||
      location.server !== serverOrigin() ||
      location.connection !== connection ||
      !['connection', 'workspace'].includes(location.scope) ||
      !SECTIONS.includes(location.section) ||
      !Array.isArray(location.path) ||
      !location.path.length ||
      location.path.length > 12
    )
      throw new Error();
    location.path = location.path.map((page) => {
      if (
        typeof page.pageId !== 'string' ||
        !KINDS.includes(page.kind ?? '') ||
        typeof page.selectable !== 'boolean' ||
        (page.browseUrl != null &&
          (typeof page.browseUrl !== 'string' || page.browseUrl.length > 2048))
      )
        throw new Error();
      return {
        pageId: pageId(page.pageId),
        kind: page.kind,
        selectable: page.selectable,
        browseUrl: page.browseUrl,
      };
    });
    if (JSON.stringify(location.path).length > 12000) throw new Error();
    return location;
  } catch {
    throw usageError(
      `Invalid or mismatched --at location. Use the browse command returned by \`${terminalCommand()} notion pages\`.`
    );
  }
}

interface PagesOptions {
  scope?: Scope;
  section?: Section;
  query?: string;
  at?: string;
  cursor?: string;
}

export async function notionPagesCommand(id: string, options: PagesOptions): Promise<void> {
  const connection = resourceId(id, 'connection');
  const location = options.at ? readLocation(options.at, connection) : undefined;
  if (
    location &&
    ((options.scope && options.scope !== location.scope) ||
      (options.section && options.section !== location.section) ||
      options.query !== undefined)
  ) {
    throw usageError(
      '--at preserves the browsing scope and section and cannot be combined with --query.'
    );
  }
  const scope = location?.scope ?? options.scope ?? 'connection';
  const section = location?.section ?? options.section ?? 'workspace';
  if (scope === 'connection' && section !== 'workspace')
    throw usageError('--section requires --scope workspace.');
  if ([...(options.query ?? '')].length > 200)
    throw usageError('--query must be at most 200 characters.');
  if ([...(options.cursor ?? '')].length > 4000) throw usageError('--cursor is too long.');
  const path = location?.path ?? [];
  const parent = path.at(-1);
  const credential = await resolveCredential();
  const data = await callSetup(
    (request) =>
      searchNotionPagesConnectionsConnectionIdNotionPagesGet(
        connection,
        {
          connection_scope: scope === 'connection',
          section,
          query: options.query ?? '',
          cursor: options.cursor,
          parent_id: parent?.pageId,
          parent_kind: parent?.kind,
          parent_url: parent?.browseUrl,
          scope_path: scope === 'connection' && path.length ? JSON.stringify(path) : undefined,
        },
        { ...request, timeout: TIMEOUTS.NOTION_READ_MS }
      ),
    credential
  );
  const base = `${terminalCommand()} notion pages ${shellArg(connection)}`;
  const pages = data.pages.map((page) => {
    const node = {
      pageId: page.pageId,
      kind: page.kind ?? 'page',
      selectable: page.selectable !== false,
      browseUrl: page.browseUrl,
    };
    const nextPath = node.selectable ? [node] : [...path, node];
    const at = locationToken({
      v: 1,
      server: serverOrigin(),
      connection,
      scope,
      section,
      path: nextPath,
    });
    const browseCommand =
      nextPath.length <= 12 &&
      JSON.stringify(nextPath).length <= 12000 &&
      nextPath.every((node) => (node.browseUrl?.length ?? 0) <= 2048) &&
      at.length <= 32000
        ? `${base} --at ${at}`
        : null;
    return { ...page, browseCommand };
  });
  const current = location
    ? `${base} --at ${shellArg(options.at!)}`
    : `${base} --scope ${scope} --section ${section}${options.query ? ` --query ${shellArg(options.query)}` : ''}`;
  const nextCommand = data.nextCursor ? `${current} --cursor=${shellArg(data.nextCursor)}` : null;
  result(
    { ...data, scope, pages, nextCommand },
    [
      `Browsing ${scope === 'connection' ? 'configured page scope' : 'workspace candidates (not yet granted)'}`,
      ...pages.flatMap((page) => [
        `${page.pageId}  ${plainText(page.title || 'Untitled page')}  [${page.kind ?? 'page'}${page.selectable === false ? ', navigation only' : ''}]`,
        ...(page.browseCommand ? [`  Browse: ${page.browseCommand}`] : []),
      ]),
      ...(!pages.length ? ['No pages in this batch.'] : []),
      ...(data.notice ? [plainText(data.notice)] : []),
      ...(nextCommand ? [`More: ${nextCommand}`] : []),
    ].join('\n')
  );
}

async function readTools(id: string, credential: Credential): Promise<ConnectionToolCatalog> {
  return callSetup(
    (request) =>
      getConnectionToolsConnectionsConnectionIdToolsGet(id, {
        ...request,
        timeout: TIMEOUTS.NOTION_READ_MS,
      }),
    credential
  );
}

export async function connectionToolsCommand(id: string): Promise<void> {
  resourceId(id, 'connection');
  const catalog = await readTools(id, await resolveCredential());
  result(
    catalog,
    [
      `Mode: ${catalog.mode}; revision: ${catalog.policyRevision}`,
      ...catalog.tools.map(
        (tool) =>
          `${tool.id}  ${plainText(tool.name)}  ${tool.permission}  ${
            !tool.available
              ? 'unavailable'
              : tool.required
                ? 'required'
                : tool.selected === undefined
                  ? 'unknown (update server)'
                  : tool.selected
                    ? 'allowed'
                    : 'not allowed'
          }${tool.unavailableReason ? ` — ${plainText(tool.unavailableReason)}` : ''}`
      ),
    ].join('\n')
  );
}

interface ConfigureOptions {
  root?: string[];
  mode?: string;
  allow?: string[];
  deny?: string[];
  expectedRevision?: string;
}

export async function notionConfigureCommand(id: string, options: ConfigureOptions): Promise<void> {
  resourceId(id, 'connection');
  const roots = options.root?.map((value) => ({ pageId: pageId(value) }));
  if (
    roots &&
    (roots.length > 50 || new Set(roots.map((root) => root.pageId)).size !== roots.length)
  ) {
    throw usageError('Choose at most 50 distinct page roots.');
  }
  const allow = new Set(options.allow ?? []);
  const deny = new Set(options.deny ?? []);
  const individual = allow.size + deny.size > 0;
  if (!roots && !options.mode && !individual)
    throw usageError('Pass --root, --mode, --allow or --deny.');
  if (individual && options.mode && options.mode !== 'custom')
    throw usageError('--allow and --deny require Custom; omit --mode or use --mode custom.');
  if ([...allow].some((tool) => deny.has(tool)))
    throw usageError('A tool cannot be both allowed and denied.');
  if ([...allow, ...deny].some((tool) => !/^[A-Za-z0-9_-]{1,100}$/.test(tool)))
    throw usageError(`Use tool ids from \`${terminalCommand()} connections tools\`.`);
  const expected = integerOption(
    '--expected-revision',
    options.expectedRevision,
    0,
    Number.MAX_SAFE_INTEGER
  );
  const credential = await resolveCredential();
  const current = await readNotionSettings(id, credential);
  if (expected !== undefined && expected !== (current.revision ?? 0)) {
    throw new CliError(
      'configuration_changed',
      'This connection changed. Read its settings again before saving.'
    );
  }
  if (!(roots ?? current.roots)?.length)
    throw usageError(
      `Choose at least one --root from \`${terminalCommand()} notion pages <id> --scope workspace\`.`
    );
  const catalog = await readTools(id, credential);
  if (catalog.policyRevision !== (current.revision ?? 0))
    throw new CliError(
      'configuration_changed',
      'This connection changed. Read its settings again before saving.'
    );
  const mode = (
    individual ? 'custom' : (options.mode?.replace('-', '_') ?? current.mode ?? 'read')
  ) as NonNullable<NotionCustomConfiguration['mode']>;
  let overrides = {} as NonNullable<NotionCustomConfiguration['overrides']>;
  if (mode === 'custom') {
    if (current.mode === 'custom') overrides = { ...catalog.overrides };
    else {
      for (const tool of catalog.tools.filter((tool) => tool.available && !tool.required)) {
        if (tool.selected === undefined)
          throw new CliError(
            'server_update_required',
            'Update the Struct server before changing Custom tool selections from this CLI.'
          );
        overrides[tool.id] = { enabled: tool.selected, contractRevision: tool.contractRevision };
      }
    }
    for (const [ids, enabled] of [
      [allow, true],
      [deny, false],
    ] as const) {
      for (const toolId of ids) {
        const tool = catalog.tools.find((candidate) => candidate.id === toolId);
        if (!tool || !tool.available)
          throw usageError(
            `Select an available tool from \`${terminalCommand()} connections tools\`.`
          );
        if (tool.required && !enabled)
          throw usageError(
            'Required tools cannot be disabled. Disconnect the connection to revoke access.'
          );
        if (!tool.required)
          overrides[tool.id] = { enabled, contractRevision: tool.contractRevision };
      }
    }
  }
  const body: NotionCustomConfiguration = {
    type: 'notion',
    roots: roots ?? current.roots,
    mode,
    overrides,
    revision: current.revision ?? 0,
    catalogRevision: catalog.catalogRevision,
  };
  const saved = await callSetup(
    (request) =>
      updateConnectionConfigurationOauthConnectionsConnectionIdConfigurationPut(id, body, {
        ...request,
        timeout: TIMEOUTS.NOTION_CONFIGURE_MS,
      }),
    credential
  );
  result(
    saved,
    `Notion settings saved. Mode: ${mode}; ${body.roots!.length} page root(s). Required tools remain enabled.\nCheck access: ${selectedCommand()} connections test ${shellArg(id)}`
  );
}

export function registerNotionCommands(program: Command, connections: Command): void {
  connections
    .command('tools')
    .description('List supported tools and their saved selection')
    .argument('<id>', 'connection id')
    .action(connectionToolsCommand);
  const notion = program
    .command('notion')
    .description('Explore Notion pages and configure connection scope and tools');
  notion
    .command('pages')
    .description('Search or browse page candidates, one batch at a time (configure permission)')
    .argument('<connection-id>', 'Notion connection id')
    .addOption(
      new Option('--scope <scope>', 'configured roots (default) or workspace candidates').choices([
        'connection',
        'workspace',
      ])
    )
    .addOption(new Option('--section <section>', 'workspace/sidebar section').choices(SECTIONS))
    .option('--query <text>', 'search pages; results may be capped by Notion')
    .option('--at <location>', 'expand a location returned by this command')
    .option('--cursor <cursor>', 'continue the current location using its returned cursor')
    .action(notionPagesCommand);
  const collect = (value: string, previous: string[] = []) => [...previous, value];
  notion
    .command('configure')
    .description('Atomically save page roots and tool choices; omitted settings are preserved')
    .argument('<connection-id>', 'Notion connection id')
    .option(
      '--root <page-id>',
      'replace the entire root set; repeat for each page/database',
      collect
    )
    .addOption(
      new Option('--mode <mode>', 'optional tool preset; required tools stay enabled').choices(
        MODES
      )
    )
    .option('--allow <tool-id>', 'allow one optional tool and enter Custom; repeatable', collect)
    .option('--deny <tool-id>', 'deny one optional tool and enter Custom; repeatable', collect)
    .option('--expected-revision <n>', 'refuse if the settings changed since this revision')
    .addHelpText(
      'after',
      '\nRead and read-write allow new supported reads. Custom preserves choices and allows new reads.\nNotion has no supported write tools. Write/none retain required tools only.\nUse `struct connections show <id>` and `struct connections tools <id>` before editing.\nAn uncertain save is not retried: read settings again before another change.'
    )
    .action(notionConfigureCommand);
}
