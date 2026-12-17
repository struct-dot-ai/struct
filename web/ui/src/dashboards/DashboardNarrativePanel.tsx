import { useId, useMemo } from 'react';
import { hashKey } from '@tanstack/react-query';
import Markdown, { defaultUrlTransform, type Options } from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { Tooltip, TooltipContent, TooltipTrigger } from '../redesign/tooltip';
import type { DashboardV1, NarrativePanel, TimeRange } from './dashboard-v1';
import {
  formatNarrativeValue,
  narrativeProblems,
  narrativeToken,
  narrativeValues,
} from './dashboard-narrative';
import { type DashboardReads, overBudget, useDashboardReads } from './dashboard-read';
import { queryRequest } from './dashboard-view-state';
import type { TelemetryQueryVariable } from './models';

type MarkdownNode = {
  type: string;
  value?: string;
  tagName?: string;
  properties?: Record<string, unknown>;
  children?: MarkdownNode[];
};
const noQueries: NonNullable<DashboardV1['queries']> = {};

function inlineSlots(pattern: RegExp): NonNullable<Options['rehypePlugins']> {
  return [
    () => (tree: MarkdownNode) => {
      const split = (node: MarkdownNode): MarkdownNode[] => {
        if (node.type === 'text' && node.value) {
          return node.value.split(pattern).flatMap<MarkdownNode>((part, index) => {
            if (index % 2) {
              return [
                {
                  type: 'element',
                  tagName: 'span',
                  properties: { dataNarrativeSlot: part },
                  children: [],
                },
              ];
            }
            return part ? [{ type: 'text', value: part }] : [];
          });
        }
        node.children = node.children?.flatMap(split);
        return [node];
      };
      split(tree);
    },
  ];
}

export function DashboardNarrativePanel({
  panel,
  queries = noQueries,
  choices,
  time,
  scope,
}: {
  panel: NarrativePanel;
  queries: DashboardV1['queries'];
  choices: TelemetryQueryVariable[];
  time: TimeRange;
  scope: DashboardReads;
}) {
  const id = useId().replace(/[^a-z\d]/gi, '');
  const { markdown, slots, pattern } = useMemo(() => {
    let marker = `\uE000${id}\uE001`;
    while (panel.markdown.includes(marker)) {
      marker += '\uE001';
    }
    const slots: Array<ReturnType<typeof narrativeToken>> = [];
    const markdown = panel.markdown.replace(/\{\{([^{}]*)\}\}/g, (_match, raw: string) => {
      const index = slots.push(narrativeToken(raw, queries)) - 1;
      return `${marker}${index}\uE002`;
    });
    return { markdown, slots, pattern: new RegExp(`${marker}(\\d+)\uE002`, 'g') };
  }, [id, panel.markdown, queries]);
  const requests: Array<ReturnType<typeof queryRequest>> = [];
  const byKey = new Map<string, number>();
  const byQuery = new Map<string, number | null>();
  for (const token of slots) {
    if (!token || byQuery.has(token.query)) {
      continue;
    }
    const request = queryRequest(queries[token.query], time, choices);
    if (request.variables?.some(({ value }) => Array.isArray(value) && !value.length)) {
      byQuery.set(token.query, null);
      continue;
    }
    const key = hashKey([request]);
    const existing = byKey.get(key);
    if (existing !== undefined) {
      byQuery.set(token.query, existing);
    } else {
      byQuery.set(token.query, requests.length);
      byKey.set(key, requests.length);
      requests.push(request);
    }
  }
  const reads = useDashboardReads(scope, requests);
  const values = new Map<number, ReturnType<typeof narrativeValues>>();
  return (
    <div className="text-foreground [&_blockquote]:border-border space-y-2 leading-relaxed [overflow-wrap:anywhere] [&_a]:underline [&_a]:underline-offset-2 [&_blockquote]:border-l [&_blockquote]:pl-3 [&_code]:font-mono [&_ol]:list-decimal [&_ol]:pl-5 [&_pre]:whitespace-pre-wrap [&_ul]:list-disc [&_ul]:pl-5">
      {reads.some(({ data }) => data?.namesUnchecked) ? (
        <p role="status" className="text-muted-foreground">
          Some field or metric names couldn’t be verified. Results may be incomplete.
        </p>
      ) : null}
      <Markdown
        skipHtml
        remarkPlugins={[remarkGfm]}
        rehypePlugins={inlineSlots(pattern)}
        urlTransform={(url) => {
          try {
            const decoded = decodeURI(url);
            return decoded.replace(pattern, '') === decoded ? defaultUrlTransform(url) : undefined;
          } catch {
            return undefined;
          }
        }}
        components={{
          a: ({ href, children }) =>
            /^https?:\/\//i.test(href ?? '') ? (
              <a href={href} target="_blank" rel="noopener noreferrer">
                {children}
              </a>
            ) : (
              <span>{children}</span>
            ),
          img: ({ alt }) => <span>{alt?.replace(pattern, '')}</span>,
          table: ({ children }) => (
            <div className="max-w-full overflow-x-auto">
              <table className="text-left [&_:is(td,th)]:px-2">{children}</table>
            </div>
          ),
          span: ({ node, children }) => {
            const slot = node?.properties.dataNarrativeSlot;
            if (typeof slot !== 'string') {
              return <span>{children}</span>;
            }
            const token = slots[Number(slot)];
            const index = token ? byQuery.get(token.query) : undefined;
            let reason = narrativeProblems.missing;
            if (index === null) {
              reason = narrativeProblems.unbound;
            } else if (token && index !== undefined) {
              const read = reads[index];
              if (read.isPending) {
                return <span aria-label="Loading query value">…</span>;
              }
              if (read.isError) {
                // A read the dashboard read budget stopped says which limit and what to narrow.
                reason = overBudget(read.error)?.message ?? narrativeProblems.failed;
              } else if (read.data) {
                const readValue =
                  values.get(index) ?? narrativeValues(queries[token.query], read.data.result);
                values.set(index, readValue);
                const formatted = formatNarrativeValue(readValue(token.value), token.formatter);
                if ('text' in formatted) {
                  return formatted.text;
                }
                reason = narrativeProblems[formatted.problem];
              }
            }
            return (
              <Tooltip>
                <TooltipTrigger asChild>
                  <span
                    tabIndex={0}
                    className="text-muted-foreground focus-visible:outline-ring cursor-help underline decoration-dotted underline-offset-2"
                  >
                    {panel.fallback ?? '—'}
                  </span>
                </TooltipTrigger>
                <TooltipContent>{reason}</TooltipContent>
              </Tooltip>
            );
          },
        }}
      >
        {markdown}
      </Markdown>
    </div>
  );
}
