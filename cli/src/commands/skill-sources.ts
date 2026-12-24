/** Shared skill readers and versioned external sources; all authority stays on the server. */
import type { Command } from 'commander';
import {
  browseSkills,
  createSkillSource,
  deleteSkillSource,
  getSkill,
  getSkillSource,
  listSkillSources,
  searchSkills,
  updateSkillSource,
} from '../generated/cloud.js';
import type {
  PersonSkillDocument,
  PersonSkillList,
  SkillSource,
} from '../generated/cloud.js';
import { callSetup } from '../api/setup.js';
import { type Credential, resolveCredential } from '../auth/credentials.js';
import {
  CliError,
  confirm,
  info,
  isJsonOutput,
  plainText,
  result,
  shellArg,
  usageError,
} from '../cli/runtime.js';
import { integerOption, pageId, resourceId } from '../cli/validation.js';
import { selectedCommand, terminalCommand } from '../config/target.js';
import { TIMEOUTS } from '../constants.js';

const MAX_OFFSET = 4 * 1024 * 1024;
const UUID = '[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}';
const REF = new RegExp(`^(struct|notion):(${UUID})(?::(${UUID}))?$`, 'i');

export function parseSkillReference(value: string) {
  const match = REF.exec(value);
  if (!match || (match[1].toLowerCase() === 'notion') !== Boolean(match[3])) {
    throw usageError(
      `Use a skill reference returned by \`${terminalCommand()} agent skills search\` or \`${terminalCommand()} agent skills browse\`.`
    );
  }
  return {
    ref: value.toLowerCase(),
    provider: match[1].toLowerCase(),
    id: match[2].toLowerCase(),
    page: match[3]?.toLowerCase(),
  };
}

/** Refuse every native mutation of an external reference, before reading files or credentials. */
export function nativeReferenceId(value: string): string {
  const ref = parseSkillReference(value);
  if (ref.provider === 'notion') {
    const url = `https://www.notion.so/${ref.page!.replace(/-/g, '')}`;
    throw new CliError('external_skill_read_only', `Edit this skill in Notion: ${url}`, 1, { url });
  }
  return ref.id;
}

function sourceLine(source: SkillSource): string {
  return `${source.id}  ${plainText(source.name)}  notion  connection ${source.connectionId}  root ${source.root.pageId}  generation ${source.generation}`;
}

const readSource = (id: string, credential: Credential) =>
  callSetup((request) => getSkillSource(id, request), credential);

function expectedGeneration(value: string | undefined, current: SkillSource): number {
  const expected = integerOption('--expected-generation', value, 1, Number.MAX_SAFE_INTEGER);
  if (expected !== undefined && expected !== current.generation) {
    throw new CliError(
      'source_changed',
      'This source changed. Read it again before updating or removing it.'
    );
  }
  return current.generation;
}

export async function sourcesListCommand(options: { offset?: string }): Promise<void> {
  const offset = integerOption('--offset', options.offset, 0, 100000) ?? 0;
  const credential = await resolveCredential();
  const found = await callSetup((request) => listSkillSources({ offset }, request), credential);
  result(found, found.sources.map(sourceLine).join('\n'));
  if (!isJsonOutput()) {
    if (!found.externalSourcesAvailable)
      info('External skill sources are unavailable in this workspace.');
    if (!found.sources.length) info('No external sources in this batch.');
    if (found.nextOffset != null)
      info(`More: ${selectedCommand()} agent skills sources list --offset ${found.nextOffset}`);
  }
}

export async function sourcesShowCommand(id: string): Promise<void> {
  resourceId(id, 'source');
  const found = await readSource(id, await resolveCredential());
  result(found, sourceLine(found));
}

export async function sourcesAddCommand(options: {
  connection: string;
  root: string;
}): Promise<void> {
  const body = {
    provider: 'notion' as const,
    connectionId: resourceId(options.connection, 'connection'),
    root: { pageId: pageId(options.root) },
  };
  const credential = await resolveCredential();
  const saved = await callSetup(
    (request) => createSkillSource(body, { ...request, timeout: TIMEOUTS.SKILL_READ_MS }),
    credential
  );
  result(saved, `Added ${sourceLine(saved)}\nAll child pages will be skill candidates.`);
}

interface SourceUpdateOptions {
  connection?: string;
  root?: string;
  expectedGeneration?: string;
}
export async function sourcesUpdateCommand(
  id: string,
  options: SourceUpdateOptions
): Promise<void> {
  resourceId(id, 'source');
  if (!options.connection && !options.root) throw usageError('Pass --connection or --root.');
  const connectionId = options.connection
    ? resourceId(options.connection, 'connection')
    : undefined;
  const root = options.root ? { pageId: pageId(options.root) } : undefined;
  const credential = await resolveCredential();
  const current = await readSource(id, credential);
  const body = {
    provider: 'notion' as const,
    connectionId: connectionId ?? current.connectionId,
    root: root ?? current.root,
    generation: expectedGeneration(options.expectedGeneration, current),
  };
  const saved = await callSetup(
    (request) => updateSkillSource(id, body, { ...request, timeout: TIMEOUTS.SKILL_READ_MS }),
    credential
  );
  result(saved, `Saved ${sourceLine(saved)}`);
}

export async function sourcesRemoveCommand(
  id: string,
  options: { yes?: boolean; expectedGeneration?: string }
): Promise<void> {
  resourceId(id, 'source');
  const credential = await resolveCredential();
  const current = await readSource(id, credential);
  const generation = expectedGeneration(options.expectedGeneration, current);
  if (
    !options.yes &&
    !(await confirm(
      `Remove skill source "${plainText(current.name)}" from Struct?`,
      'Pass --yes to remove without asking.'
    ))
  ) {
    throw new CliError('cancelled', 'Nothing was removed.');
  }
  await callSetup((request) => deleteSkillSource(id, { generation }, request), credential);
  result({ deleted: true, id }, 'Removed the source from Struct. Its Notion pages are unchanged.');
}

function skillLines(found: PersonSkillList): string[] {
  return found.skills.map(
    (skill) =>
      `${skill.ref}  ${plainText(skill.title)}${skill.description ? ` — ${plainText(skill.description)}` : ''}` +
      (skill.matchedSnippet ? `\n    ${plainText(skill.matchedSnippet).slice(0, 200)}` : '')
  );
}

function sourceNotices(found: PersonSkillList): void {
  if (isJsonOutput()) return;
  if (found.partial)
    info('Partial results: coverage may be incomplete or the result limit was reached.');
  for (const source of found.sources) {
    if (source.state !== 'available' || source.message)
      info(
        `${source.sourceId}: ${source.state}${source.message ? ` — ${plainText(source.message)}` : ''}`
      );
  }
}

interface BrowseOptions {
  source?: string;
  parent?: string;
  offset?: string;
}
export async function skillsBrowseCommand(options: BrowseOptions): Promise<void> {
  const source = resourceId(options.source ?? 'struct', 'source');
  const offset = integerOption('--offset', options.offset, 0, 100000) ?? 0;
  const parent = options.parent ? pageId(options.parent) : undefined;
  if (parent && source === 'struct') throw usageError('--parent requires an external --source.');
  const credential = await resolveCredential();
  const found = await callSetup(
    (request) =>
      browseSkills(
        { source_id: source, offset, parent_page_id: parent },
        { ...request, timeout: TIMEOUTS.SKILL_READ_MS }
      ),
    credential
  );
  const base = `${selectedCommand()} agent skills browse --source ${shellArg(source)}`;
  result(
    found,
    [
      ...skillLines(found),
      ...(found.containers ?? []).map(
        (container) =>
          `Container: ${plainText(container.title)}\n  ${base} --parent ${shellArg(container.pageId)}`
      ),
    ].join('\n')
  );
  sourceNotices(found);
  if (!isJsonOutput()) {
    if (!found.skills.length && !found.containers?.length)
      info('No skills or containers in this batch.');
    for (const status of found.sources) {
      if (status.nextOffset != null)
        info(
          `More: ${base}${parent ? ` --parent ${shellArg(parent)}` : ''} --offset ${status.nextOffset}`
        );
    }
  }
}

export interface SkillsSearchOptions {
  limit?: string;
  source?: string[];
  sourceOffset?: string;
}
export async function skillsSearchCommand(
  query: string,
  options: SkillsSearchOptions
): Promise<void> {
  const q = query.trim();
  if (!q || [...q].length > 500) throw usageError('Give a search query from 1 to 500 characters.');
  const limit = integerOption('--limit', options.limit, 1, 20) ?? 10;
  const offset = integerOption('--source-offset', options.sourceOffset, 0, 100000) ?? 0;
  const sources = options.source
    ? [...new Set(options.source.map((id) => resourceId(id, 'source')))]
    : undefined;
  if (sources && sources.length > 100) throw usageError('Choose at most 100 sources.');
  const credential = await resolveCredential();
  const found = await callSetup(
    (request) =>
      searchSkills(
        { q, limit, source_ids: sources, source_offset: offset },
        { ...request, timeout: TIMEOUTS.SKILL_READ_MS, paramsSerializer: { indexes: null } }
      ),
    credential
  );
  result(found, skillLines(found).join('\n'));
  sourceNotices(found);
  if (!isJsonOutput()) {
    if (!found.skills.length) info('No skills match in this batch.');
    if (found.nextSourceOffset != null)
      info(
        `More sources (not more hits from these sources): ${selectedCommand()} agent skills search${(sources ?? []).map((id) => ` --source ${shellArg(id)}`).join('')} --limit ${limit} --source-offset ${found.nextSourceOffset} -- ${shellArg(q)}`
      );
  }
}

export interface ReferencedShowOptions {
  markdown?: boolean;
  offset?: string;
  revision?: string;
}
export async function referencedSkillShowCommand(
  value: string,
  options: ReferencedShowOptions
): Promise<void> {
  const { ref } = parseSkillReference(value);
  const offset = integerOption('--offset', options.offset, 0, MAX_OFFSET) ?? 0;
  if (options.revision !== undefined && (!options.revision || options.revision.length > 100))
    throw usageError('--revision must contain 1 to 100 characters.');
  const exporting = options.markdown && !isJsonOutput();
  if (exporting && offset !== 0)
    throw usageError('--markdown starts at the beginning; omit --offset.');
  // Bounded, in-memory export: never emit an apparently complete but truncated body.
  const deadline = Date.now() + 300000;
  const remaining = (): number => {
    const left = deadline - Date.now();
    if (left <= 0)
      throw new CliError(
        'skill_export_incomplete',
        'The skill export exceeded five minutes. No Markdown was written.'
      );
    return left;
  };
  const credential = await resolveCredential();
  const read = async (at: number, revision?: string): Promise<PersonSkillDocument> => {
    remaining();
    const doc = await callSetup(
      (request) =>
        getSkill(
          ref,
          { offset: at, revision },
          // callSetup renews credentials before invoking this callback.
          { ...request, timeout: Math.min(remaining(), TIMEOUTS.SKILL_READ_MS) }
        ),
      credential
    );
    remaining();
    if (doc.ref !== ref || (revision !== undefined && doc.revision !== revision)) {
      throw new CliError(
        'skill_content_changed',
        'The skill changed while reading. Start a fresh read.'
      );
    }
    return doc;
  };
  const first = await read(offset, options.revision);
  if (exporting) {
    let doc = first,
      at = 0,
      size = 0;
    const parts: string[] = [];
    for (let count = 0; count < 128; count += 1) {
      size += [...doc.markdownBody].length;
      if (size > MAX_OFFSET) break;
      parts.push(doc.markdownBody);
      if (doc.complete !== false && doc.nextOffset == null) {
        const markdown = parts.join('');
        remaining();
        if (doc.complete !== true)
          info(
            'Warning: Exported the returned text, but the provider has not confirmed it is complete.'
          );
        process.stdout.write(markdown);
        return;
      }
      if (
        doc.complete !== false ||
        doc.nextOffset == null ||
        !Number.isInteger(doc.nextOffset) ||
        doc.nextOffset <= at ||
        doc.nextOffset > MAX_OFFSET ||
        !first.revision
      )
        break;
      if (count === 127) break;
      at = doc.nextOffset;
      doc = await read(at, first.revision);
    }
    throw new CliError(
      'skill_export_incomplete',
      'The provider could not supply a complete skill within the export limits. No Markdown was written; use `skills show` to inspect its notices.'
    );
  }
  result(
    first,
    `${plainText(first.title)}\nSource: ${plainText(first.sourceName)} (${first.provider})\n${first.url}\nRevision: ${plainText(first.revision)}; read at ${plainText(first.readAt)}\n\n${first.markdownBody}`
  );
  if (!isJsonOutput()) {
    for (const notice of first.notices ?? []) info(plainText(notice));
    if (first.complete === false) info('This is a partial skill read.');
    else if (first.complete !== true) info('The provider has not confirmed completeness.');
    if (first.nextOffset != null)
      info(
        `Continue: ${selectedCommand()} agent skills show ${shellArg(ref)} --offset ${first.nextOffset} --revision ${shellArg(first.revision)}`
      );
  }
}

export function registerSkillSourceCommands(skills: Command): void {
  const sources = skills
    .command('sources')
    .description('Manage external skill sources; all child pages are candidates');
  sources.command('list').option('--offset <n>', 'source list offset').action(sourcesListCommand);
  sources.command('show').argument('<id>', 'source id').action(sourcesShowCommand);
  sources
    .command('add')
    .command('notion')
    .description('Add a parent from the connection-scoped Notion picker')
    .requiredOption('--connection <id>', 'Notion connection id')
    .requiredOption(
      '--root <page-id>',
      'parent page/database id from `struct notion pages <connection-id>`'
    )
    .action(sourcesAddCommand);
  sources
    .command('update')
    .argument('<id>', 'source id')
    .option('--connection <id>', 'replace the connection')
    .option('--root <page-id>', 'replace the parent')
    .option('--expected-generation <n>', 'require this saved source generation')
    .action(sourcesUpdateCommand);
  sources
    .command('remove')
    .argument('<id>', 'source id')
    .option('--yes', 'remove without asking')
    .option('--expected-generation <n>', 'require this saved source generation')
    .action(sourcesRemoveCommand);
  skills
    .command('browse')
    .description('Browse one skill source, including expandable containers')
    .option('--source <id>', 'struct (default) or an external source id')
    .option('--parent <page-id>', 'expand a container within an external source')
    .option('--offset <n>', 'continue the current source/location')
    .action(skillsBrowseCommand);
}
