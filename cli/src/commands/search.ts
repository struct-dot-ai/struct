import { searchWorkspace } from '../generated/cloud.js';
import type {
  SearchResult,
  SearchWorkspaceParams,
} from '../generated/cloud.js';
import { SearchWorkspaceTypes } from '../generated/cloud.js';
import type { WorkspaceSearchResponse } from '../generated/cloud.js';
import { toCliError } from '../api/errors.js';
import { callApi } from '../api/struct-api.js';
import {
  CliError,
  info,
  isJsonOutput,
  plainText,
  result,
  resultJson,
  shellArg,
  usageError,
} from '../cli/runtime.js';
import { integerOption } from '../cli/validation.js';

export const SEARCH_TYPES = Object.values(SearchWorkspaceTypes);

export interface SearchOptions {
  limit?: string;
  type?: (typeof SEARCH_TYPES)[number];
  cursor?: string;
}

const LABELS: Record<SearchResult['type'], string> = {
  dashboard: 'Dashboards',
  investigation: 'Investigations',
  issue: 'Issues',
  monitor: 'Monitors',
  observation: 'Observations',
  report: 'Reports',
};

function printSearch(page: WorkspaceSearchResponse, options: SearchOptions): void {
  const groups = new Map<SearchResult['type'], SearchResult[]>();
  for (const item of page.results) {
    const rows = groups.get(item.type);
    if (rows) rows.push(item);
    else groups.set(item.type, [item]);
  }

  const sections = [];
  for (const [type, rows] of groups) {
    const count = page.counts[type];
    sections.push(
      [
        count === undefined ? LABELS[type] : `${LABELS[type]} (${count})`,
        ...rows.map((item) =>
          [
            item.title,
            Object.values(item.context ?? {})
              .filter(Boolean)
              .join(' / '),
            item.url,
          ]
            .filter(Boolean)
            .map(plainText)
            .join(' · ')
        ),
      ].join('\n')
    );
  }
  result(page, sections.join('\n\n') || 'No results returned.');

  if (options.cursor === undefined) {
    for (const type of new Set([...groups.keys(), ...SEARCH_TYPES])) {
      const more = (page.counts[type] ?? 0) - (groups.get(type)?.length ?? 0);
      if (more > 0) {
        info(`${LABELS[type]}: ${more} more${options.type ? '' : ` (use --type ${type})`}.`);
      }
    }
  }
  if (page.nextCursor && options.type) {
    info(
      `More: use the same query and --type ${options.type} with --cursor ${shellArg(plainText(page.nextCursor))}`
    );
  }
  if (page.skipped.length) {
    info(
      `Skipped: ${page.skipped.map(({ type, reason }) => `${LABELS[type]} (${plainText(reason)})`).join(', ')}.`
    );
  }
}

export async function searchCommand(q: string, options: SearchOptions): Promise<void> {
  if (options.cursor !== undefined && options.type === undefined)
    throw usageError('--cursor needs --type.');
  const params: SearchWorkspaceParams = {
    q,
    limit: integerOption('--limit', options.limit, 1, 50),
    types: options.type,
    cursor: options.cursor,
  };
  let raw = '';
  const page = await callApi((request) =>
    searchWorkspace(params, {
      ...request,
      transformResponse: [
        (data: unknown) => {
          if (typeof data !== 'string') return data;
          raw = data;
          try {
            return JSON.parse(data) as unknown;
          } catch {
            return data;
          }
        },
      ],
    })
  ).catch((error: unknown) => {
    throw toCliError(error);
  });
  if (!page || !Array.isArray(page.results) || !page.counts || !Array.isArray(page.skipped)) {
    throw new CliError('invalid_response', 'Struct did not return a Search result.');
  }
  if (isJsonOutput()) {
    resultJson(raw || JSON.stringify(page));
  } else {
    printSearch(page, options);
  }
}
