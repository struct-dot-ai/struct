/**
 * `struct agent jobs build repos|scripts|prompt …`: the Struct Build Agent's per-repository
 * setup. A configuration ties one GitHub repository to a Node.js version, a
 * pre-execution script (prepares the machine), a post-execution script (checks the
 * change) and a custom prompt added to the agent's instructions.
 *
 * `<repo>` is `owner/name`, a configuration name, or a configuration id; the CLI looks
 * it up in `repos list`. The server checks everything else: changes need the admin
 * setup permission, a new repository must be reachable through the GitHub connection
 * (`github_not_connected`, `github_repository_not_accessible`), and the Node.js
 * version must be one the agent machine ships.
 */

import type { AxiosRequestConfig, AxiosResponse } from 'axios';
import {
  createAgentConfigurationAgentConfigurationsPost,
  createUpdateAgentPromptRouteAgentsPromptsPut,
  createUpdateAgentScriptRouteAgentsScriptPut,
  deleteAgentConfigurationAgentConfigurationsConfigIdDeleteDelete,
  deleteAgentPromptRouteAgentsPromptsDelete,
  deleteAgentScriptRouteAgentsScriptDelete,
  getAgentPromptRouteAgentsPromptsGet,
  getAgentScriptRouteAgentsScriptGet,
  listAgentConfigurationsAgentConfigurationsListGet,
  listGithubRepositoriesSettingsGithubRepositoriesGet,
  updateAgentConfigurationAgentConfigurationsConfigIdUpdatePut,
} from '../generated/cloud.js';
import type {
  AgentConfiguration,
  RuntimeConfigInputNodeVersion,
} from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import { callSetup } from '../api/setup.js';
import { type Credential, resolveCredential } from '../auth/credentials.js';
import { CliError, confirm, info, isJsonOutput, result, usageError } from '../cli/runtime.js';
import { readTextInput } from '../cli/input.js';
import { selectedCommand, terminalCommand } from '../config/target.js';

export const NODE_VERSIONS = ['18', '20', '22', '24'] as const;
const DEFAULT_NODE_VERSION = '24';

/** Extra guidance for the server's typed refusals, in CLI terms. */
const REFUSAL_HINTS: Record<string, string> = {
  github_not_connected: 'Connect GitHub in Connections in the Struct web app, then try again.',
  github_repository_not_accessible: `Run \`${terminalCommand()} agent jobs build repos available\` to see the repositories Struct can reach.`,
  repository_already_configured: `Run \`${terminalCommand()} agent jobs build repos list\` to find it.`,
};

async function call<T>(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>,
  credential: Credential
): Promise<T> {
  try {
    return await callSetup(operation, credential);
  } catch (error) {
    const hint = error instanceof ApiError ? REFUSAL_HINTS[error.code] : undefined;
    throw hint
      ? new CliError((error as ApiError).code, `${(error as ApiError).message} ${hint}`)
      : error;
  }
}

function repository(config: AgentConfiguration): string | undefined {
  return config.githubRepositoryOwner && config.githubRepositoryName
    ? `${config.githubRepositoryOwner}/${config.githubRepositoryName}`
    : undefined;
}

function nodeVersion(config: AgentConfiguration): string {
  return config.runtimeConfig?.nodeVersion ?? DEFAULT_NODE_VERSION;
}

function describe(config: AgentConfiguration): string {
  return `${repository(config) ?? '(no repository)'}  name: ${config.name}  Node.js ${nodeVersion(config)}  id: ${config.id}`;
}

function output(config: AgentConfiguration): Record<string, unknown> {
  return { ...config, repository: repository(config) ?? null, nodeVersion: nodeVersion(config) };
}

async function listConfigs(credential: Credential): Promise<AgentConfiguration[]> {
  const response = await call(listAgentConfigurationsAgentConfigurationsListGet, credential);
  return response.configurations;
}

/** The configuration `<repo>` names: an id, an `owner/name` repository, or a configuration name. */
async function resolveConfig(ref: string, credential: Credential): Promise<AgentConfiguration> {
  const wanted = ref.trim();
  if (!wanted) throw usageError('Name a repository (owner/name), configuration name or id.');
  const configs = await listConfigs(credential);
  const lower = wanted.toLowerCase();
  const byId = configs.find((config) => config.id === wanted);
  if (byId) return byId;
  // Older configurations may hold the same repository in another letter case.
  const byRepo = configs.filter((config) => repository(config)?.toLowerCase() === lower);
  if (byRepo.length === 1) return byRepo[0];
  if (byRepo.length > 1) {
    throw new CliError(
      'ambiguous_repo',
      `${byRepo.length} configurations are for ${wanted}. Use the id from \`${terminalCommand()} agent jobs build repos list\`.`
    );
  }
  const byName = configs.filter((config) => config.name.toLowerCase() === lower);
  if (byName.length === 1) return byName[0];
  if (byName.length > 1) {
    throw new CliError(
      'ambiguous_repo',
      `${byName.length} configurations are named "${wanted}". Use the repository (owner/name) or id from \`${terminalCommand()} agent jobs build repos list\`.`
    );
  }
  throw new CliError(
    'repo_not_configured',
    `No configuration for "${wanted}". Run \`${terminalCommand()} agent jobs build repos list\`, or add one with \`${terminalCommand()} agent jobs build repos add --repo owner/name\`.`
  );
}

async function confirmDelete(what: string, yes: boolean | undefined): Promise<void> {
  if (yes) return;
  const ok = await confirm(`Delete ${what}?`, 'Pass --yes to delete without asking.');
  if (!ok) throw new CliError('cancelled', 'Nothing was deleted.');
}

// --- repos ---------------------------------------------------------------

export async function reposListCommand(): Promise<void> {
  const credential = await resolveCredential();
  const configs = await listConfigs(credential);
  result(
    { configurations: configs.map(output) },
    configs.length
      ? configs.map(describe).join('\n')
      : `No repository configurations. Add one with \`${selectedCommand()} agent jobs build repos add --repo owner/name\`.`
  );
}

export interface ReposAvailableOptions {
  search?: string;
}

export async function reposAvailableCommand(options: ReposAvailableOptions): Promise<void> {
  const credential = await resolveCredential();
  const [available, configs] = await Promise.all([
    call(listGithubRepositoriesSettingsGithubRepositoriesGet, credential).catch((error) => {
      // Struct answers 404 when the workspace has no GitHub connection.
      if (isNotFound(error)) {
        throw new CliError(
          'github_not_connected',
          `GitHub is not connected. ${REFUSAL_HINTS.github_not_connected}`
        );
      }
      throw error;
    }),
    listConfigs(credential),
  ]);
  const configured = new Set(
    configs.map((config) => repository(config)?.toLowerCase()).filter(Boolean)
  );
  const search = options.search?.trim().toLowerCase();
  const repositories = available.repositories
    .filter((repo) => !search || repo.fullName.toLowerCase().includes(search))
    .map((repo) => ({ ...repo, configured: configured.has(repo.fullName.toLowerCase()) }));
  result(
    { repositories },
    repositories.length
      ? repositories
          .map((repo) => `${repo.fullName}${repo.configured ? '  (configured)' : ''}`)
          .join('\n')
      : search
        ? `No repositories match "${options.search}".`
        : 'Struct cannot reach any repositories. Check the GitHub connection in the Struct web app.'
  );
}

/** GitHub owner and repository names: letters, digits, '-', '_' and '.' (the server checks too). */
const GITHUB_NAME = '[A-Za-z0-9_.-]{1,100}';

function parseRepo(value: string): { owner: string; name: string } {
  const match = new RegExp(`^(${GITHUB_NAME})/(${GITHUB_NAME})$`).exec(value.trim());
  if (!match) {
    throw usageError(
      "--repo takes owner/name as GitHub shows it (letters, digits, '-', '_' and '.'), for example acme/api."
    );
  }
  return { owner: match[1], name: match[2] };
}

/** The server stores configuration names in 255 characters. */
const MAX_NAME_LENGTH = 255;

function checkName(name: string): void {
  // Count characters (code points) like the server, not UTF-16 units.
  const length = Array.from(name).length;
  if (length > MAX_NAME_LENGTH) {
    throw usageError(`--name is too long (${length} characters, max ${MAX_NAME_LENGTH}).`);
  }
}

export interface ReposAddOptions {
  repo: string;
  name?: string;
  node?: (typeof NODE_VERSIONS)[number];
}

export async function reposAddCommand(options: ReposAddOptions): Promise<void> {
  const { owner, name } = parseRepo(options.repo);
  const label = options.name?.trim() || `${owner}/${name}`;
  checkName(label);
  const credential = await resolveCredential();
  const created = await call(
    (request) =>
      createAgentConfigurationAgentConfigurationsPost(
        {
          name: label,
          githubRepositoryOwner: owner,
          githubRepositoryName: name,
          ...(options.node
            ? { runtimeConfig: { nodeVersion: options.node as RuntimeConfigInputNodeVersion } }
            : {}),
        },
        request
      ),
    credential
  );
  result(output(created), `Added ${describe(created)}`);
}

export interface ReposSetOptions {
  node?: (typeof NODE_VERSIONS)[number];
  name?: string;
}

export async function reposSetCommand(ref: string, options: ReposSetOptions): Promise<void> {
  if (!options.node && options.name === undefined) {
    throw usageError('Nothing to change. Pass --node or --name.');
  }
  if (options.name !== undefined && !options.name.trim()) {
    throw usageError('--name needs a value.');
  }
  if (options.name !== undefined) checkName(options.name.trim());
  const credential = await resolveCredential();
  const config = await resolveConfig(ref, credential);
  const updated = await call(
    (request) =>
      updateAgentConfigurationAgentConfigurationsConfigIdUpdatePut(
        config.id,
        {
          ...(options.name !== undefined ? { name: options.name.trim() } : {}),
          ...(options.node
            ? { runtimeConfig: { nodeVersion: options.node as RuntimeConfigInputNodeVersion } }
            : {}),
        },
        request
      ),
    credential
  );
  result(output(updated), `Saved ${describe(updated)}`);
}

export interface DeleteOptions {
  yes?: boolean;
}

export async function reposRemoveCommand(ref: string, options: DeleteOptions): Promise<void> {
  const credential = await resolveCredential();
  const config = await resolveConfig(ref, credential);
  const label = repository(config) ?? config.name;
  await confirmDelete(`the configuration for ${label} (with its scripts and prompt)`, options.yes);
  await call(
    (request) =>
      deleteAgentConfigurationAgentConfigurationsConfigIdDeleteDelete(config.id, request),
    credential
  );
  result(
    { deleted: true, id: config.id, repository: repository(config) ?? null },
    `Removed the configuration for ${label}.`
  );
}

// --- scripts -------------------------------------------------------------

export type ScriptKind = 'pre' | 'post';
const SCRIPT_TYPES: Record<ScriptKind, 'PRE_EXECUTION' | 'POST_EXECUTION'> = {
  pre: 'PRE_EXECUTION',
  post: 'POST_EXECUTION',
};
const SCRIPT_NAMES: Record<ScriptKind, string> = {
  pre: 'pre-execution script',
  post: 'post-execution script',
};

export interface ScriptOptions {
  pre?: boolean;
  post?: boolean;
}

export function scriptKind(options: ScriptOptions): ScriptKind {
  if (options.pre === options.post) {
    throw usageError('Pass --pre (runs before the agent) or --post (checks its change).');
  }
  return options.pre ? 'pre' : 'post';
}

function isNotFound(error: unknown): boolean {
  return error instanceof ApiError && error.status === 404;
}

export async function scriptsShowCommand(ref: string, options: ScriptOptions): Promise<void> {
  const kind = scriptKind(options);
  const credential = await resolveCredential();
  const config = await resolveConfig(ref, credential);
  const label = repository(config) ?? config.name;
  try {
    const script = await call(
      (request) =>
        getAgentScriptRouteAgentsScriptGet(
          { scriptType: SCRIPT_TYPES[kind], configId: config.id },
          request
        ),
      credential
    );
    if (isJsonOutput()) {
      result({ configId: config.id, repository: repository(config) ?? null, set: true, ...script });
    } else {
      info(`The ${SCRIPT_NAMES[kind]} for ${label}:`);
      process.stdout.write(script.scriptContent);
    }
  } catch (error) {
    if (!isNotFound(error)) throw error;
    result(
      {
        configId: config.id,
        repository: repository(config) ?? null,
        set: false,
        scriptType: SCRIPT_TYPES[kind],
      },
      undefined
    );
    if (!isJsonOutput()) info(`No ${SCRIPT_NAMES[kind]} is set for ${label}.`);
  }
}

export interface ContentSetOptions {
  file: string;
}

export async function scriptsSetCommand(
  ref: string,
  options: ScriptOptions & ContentSetOptions
): Promise<void> {
  const kind = scriptKind(options);
  const content = await readTextInput(options.file);
  const credential = await resolveCredential();
  const config = await resolveConfig(ref, credential);
  const script = await call(
    (request) =>
      createUpdateAgentScriptRouteAgentsScriptPut(
        { scriptType: SCRIPT_TYPES[kind], scriptContent: content, configId: config.id },
        request
      ),
    credential
  );
  result(
    { configId: config.id, repository: repository(config) ?? null, set: true, ...script },
    `Saved the ${SCRIPT_NAMES[kind]} for ${repository(config) ?? config.name}.`
  );
}

export async function scriptsDeleteCommand(
  ref: string,
  options: ScriptOptions & DeleteOptions
): Promise<void> {
  const kind = scriptKind(options);
  const credential = await resolveCredential();
  const config = await resolveConfig(ref, credential);
  const label = repository(config) ?? config.name;
  await confirmDelete(`the ${SCRIPT_NAMES[kind]} for ${label}`, options.yes);
  try {
    await call(
      (request) =>
        deleteAgentScriptRouteAgentsScriptDelete(
          { scriptType: SCRIPT_TYPES[kind], configId: config.id },
          request
        ),
      credential
    );
  } catch (error) {
    if (isNotFound(error)) {
      throw new CliError('script_not_set', `No ${SCRIPT_NAMES[kind]} is set for ${label}.`);
    }
    throw error;
  }
  result(
    { deleted: true, configId: config.id, scriptType: SCRIPT_TYPES[kind] },
    `Deleted the ${SCRIPT_NAMES[kind]} for ${label}.`
  );
}

// --- prompt --------------------------------------------------------------

const PROMPT_TYPE = 'CUSTOM_SYSTEM_PROMPT' as const;

export async function promptShowCommand(ref: string): Promise<void> {
  const credential = await resolveCredential();
  const config = await resolveConfig(ref, credential);
  const label = repository(config) ?? config.name;
  try {
    const prompt = await call(
      (request) =>
        getAgentPromptRouteAgentsPromptsGet(
          { promptType: PROMPT_TYPE, configId: config.id },
          request
        ),
      credential
    );
    if (isJsonOutput()) {
      result({ configId: config.id, repository: repository(config) ?? null, set: true, ...prompt });
    } else {
      info(`The custom prompt for ${label}:`);
      process.stdout.write(prompt.promptContent);
    }
  } catch (error) {
    if (!isNotFound(error)) throw error;
    result({ configId: config.id, repository: repository(config) ?? null, set: false }, undefined);
    if (!isJsonOutput()) info(`No custom prompt is set for ${label}.`);
  }
}

export async function promptSetCommand(ref: string, options: ContentSetOptions): Promise<void> {
  const content = await readTextInput(options.file);
  const credential = await resolveCredential();
  const config = await resolveConfig(ref, credential);
  const prompt = await call(
    (request) =>
      createUpdateAgentPromptRouteAgentsPromptsPut(
        { promptType: PROMPT_TYPE, promptContent: content, configId: config.id },
        request
      ),
    credential
  );
  result(
    { configId: config.id, repository: repository(config) ?? null, set: true, ...prompt },
    `Saved the custom prompt for ${repository(config) ?? config.name}.`
  );
}

export async function promptDeleteCommand(ref: string, options: DeleteOptions): Promise<void> {
  const credential = await resolveCredential();
  const config = await resolveConfig(ref, credential);
  const label = repository(config) ?? config.name;
  await confirmDelete(`the custom prompt for ${label}`, options.yes);
  try {
    await call(
      (request) =>
        deleteAgentPromptRouteAgentsPromptsDelete(
          { promptType: PROMPT_TYPE, configId: config.id },
          request
        ),
      credential
    );
  } catch (error) {
    if (isNotFound(error)) {
      throw new CliError('prompt_not_set', `No custom prompt is set for ${label}.`);
    }
    throw error;
  }
  result({ deleted: true, configId: config.id }, `Deleted the custom prompt for ${label}.`);
}
