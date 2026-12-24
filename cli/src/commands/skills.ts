/**
 * `struct agent skills list|search|show|create|edit|delete`: the workspace's skills,
 * the Markdown instructions Struct's agents follow.
 *
 * - Every member can read skills and change a global one; a skill scoped to a channel needs
 *   Configure permission. Struct checks that on each request. Reads need only the read
 *   permission; changes need write.
 * - A skill is a title, an optional description (when to use it, which search
 *   matches) and a Markdown body. `show --markdown` prints only the body,
 *   so `show --markdown > skill.md` and `edit --file skill.md` round-trip.
 * - Edits are optimistic: the CLI reads the current version first (or uses
 *   `--expected-version`) and Struct refuses a stale one with `skill_version_conflict`.
 */

import type { AxiosRequestConfig, AxiosResponse } from 'axios';
import {
  browseSkills,
  createSkill,
  deleteSkill,
  getSkill,
  updateSkill,
} from '../generated/cloud.js';
import type {
  PersonSkillDocument,
  SkillScopeInput,
  UpdateSkillRequest,
} from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import { callSetup } from '../api/setup.js';
import { type Credential, resolveCredential } from '../auth/credentials.js';
import {
  CliError,
  canPrompt,
  confirm,
  info,
  isJsonOutput,
  result,
  usageError,
} from '../cli/runtime.js';
import { readTextInput } from '../cli/input.js';
import { integerOption } from '../cli/validation.js';
import { selectedCommand, terminalCommand } from '../config/target.js';
import {
  nativeReferenceId,
  referencedSkillShowCommand,
  type ReferencedShowOptions,
} from './skill-sources.js';

/** Skill ids are path segments: refuse anything that could change the request path. */
const SKILL_ID = /^[A-Za-z0-9_-]{1,64}$/;

const SLACK_CHANNEL_ID = /^[CG][A-Z0-9]{6,30}$/;

/** The furthest /api/skills can page. Past it the CLI still asks, so the server refuses rather than repeating a page. */
const MAX_OFFSET = 100_000;

/** Struct's limits, counted in characters (code points) like the server. */
const MAX_TITLE = 500;
const MAX_DESCRIPTION = 5_000;
const MAX_BODY = 500_000;

const FIND_ONE = `Run \`${terminalCommand()} agent skills list\` or \`${terminalCommand()} agent skills search\` to find one.`;

/** Titles and snippets on one text row, without control characters. JSON keeps them. */
const plain = (text: string) => text.replace(/[\p{Cc}\u2028\u2029]+/gu, ' ').trim();

const characters = (text: string) => [...text].length;

const day = (iso?: string | null) => (iso ?? '').replace('T', ' ').slice(0, 16);

function skillId(value: string): string {
  if (value.includes(':')) return nativeReferenceId(value);
  if (!SKILL_ID.test(value)) {
    // The value is not repeated: it may be anything that was pasted.
    throw usageError(`That is not a skill id. ${FIND_ONE}`);
  }
  return value;
}

/**
 * Struct's refusals with skill guidance. Servers from before typed skill errors answer a
 * plain 404 or 409; they keep the same meaning.
 */
async function call<T>(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>,
  credential: Credential,
  id?: string
): Promise<T> {
  try {
    return await callSetup(operation, credential);
  } catch (error) {
    if (!(error instanceof ApiError) || id === undefined) throw error;
    if (['skill_not_found', 'not_found', 'invalid_skill_ref'].includes(error.code)) {
      // The id is not repeated: a pasted secret can look like one.
      throw new CliError('skill_not_found', `That skill was not found. ${FIND_ONE}`);
    }
    if (error.code === 'skill_version_conflict' || error.code === 'conflict') {
      throw new CliError(
        'skill_version_conflict',
        `Skill ${id} changed since the version this edit was based on. ` +
          `Run \`${terminalCommand()} agent skills show ${id}\`, merge your changes, and try again.`
      );
    }
    throw error;
  }
}

function channelScope(channel: string): SkillScopeInput {
  if (!SLACK_CHANNEL_ID.test(channel)) {
    throw usageError('--scope needs a Slack channel id, such as C0123456789.');
  }
  return { agentType: 'slack_channel_teammate', scopeType: 'slack_channel', scopeId: channel };
}

/** What `--json` prints for one skill: the fields that matter to a native skill, by their plain names. */
function nativeSkill(skill: PersonSkillDocument) {
  return {
    id: skill.nativeRunbookId,
    title: skill.title,
    description: skill.description,
    markdownBody: skill.markdownBody,
    version: skill.nativeVersion,
    createdBy: skill.createdBy,
    updatedBy: skill.updatedBy,
    createdAt: skill.createdAt,
    updatedAt: skill.updatedAt,
    scope: skill.scope,
  };
}

async function readSkill(id: string, credential: Credential) {
  return nativeSkill(await call((request) => getSkill(id, undefined, request), credential, id));
}

function summary(skill: ReturnType<typeof nativeSkill>): string {
  return `skill "${plain(skill.title)}" (${skill.id}, version ${skill.version})`;
}

/** The Markdown from `--file`, checked against Struct's limits before any request. */
async function readMarkdown(file: string): Promise<string> {
  const content = await readTextInput(file);
  if (!content.trim()) {
    throw usageError('The skill file is empty. Write the skill in Markdown.', 'file_empty');
  }
  if (characters(content) > MAX_BODY) {
    throw usageError(`The skill file is too long (at most ${MAX_BODY} characters).`);
  }
  return content;
}

function checkTitle(title: string | undefined): string | undefined {
  if (title === undefined) return undefined;
  const trimmed = title.trim();
  if (!trimmed) throw usageError('--title needs a value.');
  if (characters(trimmed) > MAX_TITLE) {
    throw usageError(`--title is too long (at most ${MAX_TITLE} characters).`);
  }
  return trimmed;
}

function checkDescription(description: string | undefined): string | undefined {
  if (description === undefined) return undefined;
  const trimmed = description.trim();
  if (!trimmed) {
    throw usageError('--description needs a value. Use --clear-description to remove it.');
  }
  if (characters(trimmed) > MAX_DESCRIPTION) {
    throw usageError(`--description is too long (at most ${MAX_DESCRIPTION} characters).`);
  }
  return trimmed;
}

// --- list and search ---------------------------------------------------------

export interface SkillsListOptions {
  page?: string;
  limit?: string;
}

export async function skillsListCommand(options: SkillsListOptions): Promise<void> {
  const params = {
    page: integerOption('--page', options.page, 0, 100_000) ?? 0,
    limit: integerOption('--limit', options.limit, 1, 200) ?? 50,
  };
  const credential = await resolveCredential();
  const asked = params.page * params.limit;
  const found = await call(
    (request) =>
      browseSkills(
        { source_id: 'struct', limit: params.limit, offset: Math.min(asked, MAX_OFFSET + 1) },
        request
      ),
    credential
  ).catch((error: unknown) => {
    if (asked > MAX_OFFSET && error instanceof ApiError && error.status === 422) {
      throw new CliError(
        'invalid_request',
        `--page ${params.page} with --limit ${params.limit} starts past the first ${MAX_OFFSET} skills, which is as far as Struct can list.`
      );
    }
    throw error;
  });
  const totalItems = found.total ?? found.skills.length;
  const page = {
    data: found.skills.map((skill) => ({
      id: skill.nativeRunbookId ?? skill.ref,
      title: skill.title,
      description: skill.description,
      createdAt: skill.createdAt,
      scope: skill.scope,
    })),
    pagination: {
      page: params.page,
      limit: params.limit,
      totalItems,
      totalPages: Math.ceil(totalItems / params.limit),
      hasNext: (params.page + 1) * params.limit < totalItems,
      hasPrevious: params.page > 0,
    },
  };
  const lines = page.data.map((skill) =>
    [
      skill.id,
      day(skill.createdAt),
      plain(skill.title) + (skill.description ? ` — ${plain(skill.description)}` : ''),
    ].join('  ')
  );
  result(page, lines.length ? lines.join('\n') : undefined);
  if (isJsonOutput()) return;
  const { pagination } = page;
  if (!lines.length) {
    info(
      pagination.totalItems
        ? `No skills on page ${pagination.page}.`
        : `No skills yet. Create one with \`${selectedCommand()} agent skills create\`.`
    );
  } else if (pagination.totalPages > 1) {
    info(
      `Page ${pagination.page} of pages 0 to ${pagination.totalPages - 1} (${pagination.totalItems} skills).`
    );
  }
  if (pagination.hasNext) {
    const limit = options.limit === undefined ? '' : ` --limit ${params.limit}`;
    info(`More: ${selectedCommand()} agent skills list --page ${pagination.page + 1}${limit}`);
  }
}

// --- show --------------------------------------------------------------------

export type SkillsShowOptions = ReferencedShowOptions;

export async function skillsShowCommand(id: string, options: SkillsShowOptions): Promise<void> {
  if (id.includes(':')) return referencedSkillShowCommand(id, options);
  if (options.offset !== undefined || options.revision !== undefined) {
    throw usageError(
      'Use a canonical skill reference with --offset or --revision; raw native ids return the full skill.'
    );
  }
  const skill = skillId(id);
  const credential = await resolveCredential();
  const found = await readSkill(skill, credential);
  if (isJsonOutput()) {
    result(found);
    return;
  }
  if (options.markdown) {
    // The body exactly as stored, so `show --markdown > skill.md` round-trips through `edit --file`.
    process.stdout.write(found.markdownBody);
    return;
  }
  const header = [
    plain(found.title),
    found.description ? plain(found.description) : '(no description)',
    `id ${found.id}, version ${found.version}, updated ${day(found.updatedAt)} UTC` +
      (found.scope ? `, scoped to channel ${found.scope.scopeId}` : ''),
  ].join('\n');
  result(null, `${header}\n\n${found.markdownBody.replace(/\n+$/, '')}`);
}

// --- create and edit ---------------------------------------------------------

export interface SkillsCreateOptions {
  title?: string;
  description?: string;
  file?: string;
  scope?: string;
}

export async function skillsCreateCommand(options: SkillsCreateOptions): Promise<void> {
  const title = checkTitle(options.title);
  if (!title) throw usageError('--title is required.');
  if (options.file === undefined) {
    throw usageError('--file is required: the skill in Markdown (- reads stdin).');
  }
  const description = checkDescription(options.description);
  const scope = options.scope === undefined ? undefined : channelScope(options.scope);
  const markdownBody = await readMarkdown(options.file);
  const credential = await resolveCredential();
  const created = nativeSkill(
    await call(
      (request) =>
        createSkill(
          {
            title,
            markdownBody,
            ...(description ? { description } : {}),
            ...(scope ? { scope } : {}),
          },
          request
        ),
      credential
    )
  );
  result(created, `Created ${summary(created)}.`);
}

export interface SkillsEditOptions {
  title?: string;
  description?: string;
  clearDescription?: boolean;
  file?: string;
  expectedVersion?: string;
  scope?: string;
  global?: boolean;
}

export async function skillsEditCommand(id: string, options: SkillsEditOptions): Promise<void> {
  const skill = skillId(id);
  if (
    options.title === undefined &&
    options.description === undefined &&
    !options.clearDescription &&
    options.file === undefined &&
    options.scope === undefined &&
    !options.global
  ) {
    throw usageError(
      'Nothing to change. Pass --title, --description, --clear-description, --file, --scope or --global.'
    );
  }
  const title = checkTitle(options.title);
  const description = checkDescription(options.description);
  const scope = options.scope === undefined ? undefined : channelScope(options.scope);
  const expectedVersion = integerOption(
    '--expected-version',
    options.expectedVersion,
    1,
    1_000_000_000
  );
  const markdownBody = options.file === undefined ? undefined : await readMarkdown(options.file);
  const credential = await resolveCredential();
  const version = expectedVersion ?? (await readSkill(skill, credential)).version;
  // The version comes from a native skill's read, so it is always set.
  const update: UpdateSkillRequest = { version: version as number };
  if (title !== undefined) update.title = title;
  // An explicit null clears the description; leaving it out keeps it.
  if (options.clearDescription) update.description = null;
  else if (description !== undefined) update.description = description;
  if (markdownBody !== undefined) update.markdownBody = markdownBody;
  // An explicit null makes it global; leaving it out keeps the scope.
  if (options.global) update.scope = null;
  else if (scope !== undefined) update.scope = scope;
  const saved = nativeSkill(
    await call((request) => updateSkill(skill, update, request), credential, skill)
  );
  result(saved, `Saved ${summary(saved)}.`);
}

// --- delete --------------------------------------------------------------------

export interface SkillsDeleteOptions {
  yes?: boolean;
}

export async function skillsDeleteCommand(id: string, options: SkillsDeleteOptions): Promise<void> {
  const skill = skillId(id);
  const credential = await resolveCredential();
  if (!options.yes) {
    // Name the skill in the question only when someone is there to answer it.
    const question = canPrompt()
      ? `Delete skill "${plain((await readSkill(skill, credential)).title)}"?`
      : `Delete skill ${skill}?`;
    const ok = await confirm(question, 'Pass --yes to delete without asking.');
    if (!ok) throw new CliError('cancelled', 'Nothing was deleted.');
  }
  await call((request) => deleteSkill(skill, request), credential, skill);
  result({ deleted: true, id: skill }, `Deleted skill ${skill}.`);
}
