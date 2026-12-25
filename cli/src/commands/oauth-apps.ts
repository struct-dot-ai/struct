/**
 * Settings of connected apps the CLI needs right after `struct connect`:
 *
 * - `struct github repos` / `struct github set-repo owner/name`
 * - `struct sentry orgs` / `struct sentry set-org <slug>`
 * - `struct slack channels list [--query q] [--archived]` / `struct slack channels join <channel>`
 *
 * Each is one typed API call. The server checks what may be chosen (a repository the
 * GitHub App can access, an organization the Sentry user belongs to, a public channel)
 * and the caller's role; the CLI checks only the shape of its arguments.
 */

import type { Command } from 'commander';
import {
  getSlackChannelsSettingsSlackChannelsGet,
  joinSlackChannelByRefSettingsSlackChannelsJoinPost,
  listGithubRepositoriesSettingsGithubRepositoriesGet,
  listSentryOrganizationsSettingsSentryOrganizationsGet,
  setGithubDefaultRepositorySettingsGithubDefaultRepositoryPut,
  setSentryOrganizationSettingsSentryOrganizationPut,
} from '../generated/cloud.js';
import type {
  GitHubDefaultRepository,
  SlackChannel,
} from '../generated/cloud.js';
import { callSetup } from '../api/setup.js';
import { type Credential, resolveCredential } from '../auth/credentials.js';
import { result, usageError } from '../cli/runtime.js';
import { isRepository } from '../cli/validation.js';
import { selectedCommand } from '../config/target.js';

function lines(rows: string[], empty: string): string {
  return rows.length ? rows.join('\n') : empty;
}

// ── GitHub ──────────────────────────────────────────────────────────────────

export async function githubReposCommand(): Promise<void> {
  const credential = await resolveCredential();
  const list = await callSetup(listGithubRepositoriesSettingsGithubRepositoriesGet, credential);
  const selected =
    list.selectedRepositoryOwner && list.selectedRepositoryName
      ? `${list.selectedRepositoryOwner}/${list.selectedRepositoryName}`
      : null;
  const repositories = list.repositories.map((repo) => ({
    fullName: repo.fullName,
    owner: repo.owner,
    name: repo.name,
    default: repo.fullName.toLowerCase() === selected?.toLowerCase(),
  }));
  result(
    { repositories, defaultRepository: selected },
    lines(
      repositories.map((repo) => `${repo.default ? '* ' : '  '}${repo.fullName}`),
      'The Struct GitHub App cannot access any repository yet. Give it access on GitHub.'
    ) +
      (selected
        ? ''
        : `\nNo default repository yet. Set one with \`${selectedCommand()} github set-repo owner/name\`.`)
  );
}

/** Set the default repository (shared with `struct connect github --repo`). */
export async function setGitHubRepository(
  repository: string,
  credential: Credential
): Promise<GitHubDefaultRepository> {
  return await callSetup(
    (options) =>
      setGithubDefaultRepositorySettingsGithubDefaultRepositoryPut({ repository }, options),
    credential
  );
}

export async function githubSetRepoCommand(repository: string): Promise<void> {
  if (!isRepository(repository)) {
    throw usageError('Give the repository as owner/name, for example acme/api.');
  }
  const credential = await resolveCredential();
  const selected = await setGitHubRepository(repository, credential);
  result({ repository: selected }, `Default repository: ${selected.fullName}`);
}

// ── Sentry ──────────────────────────────────────────────────────────────────

export async function sentryOrgsCommand(): Promise<void> {
  const credential = await resolveCredential();
  const list = await callSetup(listSentryOrganizationsSettingsSentryOrganizationsGet, credential);
  const current = list.defaultOrganizationSlug ?? null;
  const organizations = list.organizations.map((org) => ({
    ...org,
    default: org.slug === current,
  }));
  result(
    { organizations, defaultOrganization: current },
    lines(
      organizations.map((org) => `${org.default ? '* ' : '  '}${org.slug}  ${org.name}`),
      'The connected Sentry user belongs to no organization.'
    )
  );
}

export async function sentrySetOrgCommand(organization: string): Promise<void> {
  if (!organization.trim()) throw usageError('Give the organization slug, for example acme.');
  const credential = await resolveCredential();
  const chosen = await callSetup(
    (options) => setSentryOrganizationSettingsSentryOrganizationPut({ organization }, options),
    credential
  );
  result({ organization: chosen }, `Sentry organization: ${chosen.slug} (${chosen.name})`);
}

// ── Slack ───────────────────────────────────────────────────────────────────

export interface SlackChannelsListOptions {
  query?: string;
  archived?: boolean;
  limit?: string;
  cursor?: string;
}

function channelRow(channel: SlackChannel): string {
  const notes = [
    channel.isPrivate ? 'private' : 'public',
    channel.isJoined ? 'bot joined' : 'bot not joined',
    ...(channel.isArchived ? ['archived'] : []),
  ];
  return `#${channel.name}  ${channel.id}  (${notes.join(', ')})`;
}

export async function slackChannelsListCommand(options: SlackChannelsListOptions): Promise<void> {
  let limit: number | undefined;
  if (options.limit !== undefined) {
    limit = Number(options.limit);
    if (!Number.isInteger(limit) || limit < 1 || limit > 100) {
      throw usageError('--limit must be a whole number from 1 to 100.');
    }
  }
  const credential = await resolveCredential();
  const page = await callSetup(
    (request) =>
      getSlackChannelsSettingsSlackChannelsGet(
        {
          ...(options.query ? { q: options.query } : {}),
          ...(options.cursor ? { cursor: options.cursor } : {}),
          ...(limit ? { limit } : {}),
          includeArchived: Boolean(options.archived),
        },
        request
      ),
    credential
  );
  const text = !page.connected
    ? `Slack is not connected. Run \`${selectedCommand()} connect slack\`.`
    : lines(
        page.channels.map(channelRow),
        page.synced
          ? 'No matching channels.'
          : 'Struct is still importing your Slack channels; try again shortly.'
      ) + (page.nextCursor ? `\nMore: --cursor ${page.nextCursor}` : '');
  result(page, text);
}

export async function slackChannelsJoinCommand(channel: string): Promise<void> {
  if (!channel.trim()) throw usageError('Give a channel id, #name or Slack link.');
  const credential = await resolveCredential();
  const joined = await callSetup(
    (options) => joinSlackChannelByRefSettingsSlackChannelsJoinPost({ channel }, options),
    credential
  );
  result({ channel: joined }, `Struct's bot is in #${joined.name}.`);
}

/** Register `struct github`, `struct sentry` and `struct slack channels`; returns the `github` group. */
export function registerOAuthAppCommands(program: Command): Command {
  const github = program
    .command('github')
    .description("GitHub settings: the connected app's repositories and the deploy webhook")
    // Inherited by every subcommand: a stray word is a usage error, never dropped before a write.
    .allowExcessArguments(false);
  github
    .command('repos')
    .description('List repositories the Struct GitHub App can access (* marks the default)')
    .action(async () => {
      await githubReposCommand();
    });
  github
    .command('set-repo')
    .description('Set the default repository; it must be one the app can access')
    .argument('<owner/name>', 'for example acme/api')
    .action(async (repository: string) => {
      await githubSetRepoCommand(repository);
    });

  const sentry = program
    .command('sentry')
    .description('The connected Sentry organization')
    // Inherited by every subcommand: a stray word is a usage error, never dropped before a write.
    .allowExcessArguments(false);
  sentry
    .command('orgs')
    .description(
      'List organizations the connected Sentry user belongs to (* marks the one Struct reads)'
    )
    .action(async () => {
      await sentryOrgsCommand();
    });
  sentry
    .command('set-org')
    .description('Choose the organization Struct reads')
    .argument('<slug>', 'organization slug (or name, or id)')
    .action(async (organization: string) => {
      await sentrySetOrgCommand(organization);
    });

  const slack = program
    .command('slack')
    .description('Channels in the connected Slack workspace')
    // Inherited by every subcommand: a stray word is a usage error, never dropped before a write.
    .allowExcessArguments(false);
  const channels = slack
    .command('channels')
    .description('Find channels and add Struct’s bot to them');
  channels
    .command('list')
    .description('Search the workspace’s channels')
    .option('--query <text>', 'only channels whose name contains this')
    .option('--archived', 'include archived channels')
    .option('--limit <n>', 'channels per page (1-100, default 30)')
    .option('--cursor <cursor>', 'the next page, from a previous list')
    .action(async (options: SlackChannelsListOptions) => {
      await slackChannelsListCommand(options);
    });
  channels
    .command('join')
    .description(
      'Have Struct’s bot join a public channel (safe to repeat); invite it to private ones in Slack'
    )
    .argument('<channel>', 'channel id, #name or Slack link')
    .action(async (channel: string) => {
      await slackChannelsJoinCommand(channel);
    });
  return github;
}
