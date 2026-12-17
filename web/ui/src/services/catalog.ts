import { isRecord, type SentMetric } from './documents';
/** The catalog's pages: 100 metrics each, the most `describe` takes; at most this many pages. */
const METRIC_PAGE = 100;
export const METRIC_PAGES = 5;

function readMetrics(answer: unknown): SentMetric[] {
  if (!isRecord(answer) || !Array.isArray(answer.metrics)) {
    return [];
  }
  return answer.metrics.flatMap((metric: unknown) =>
    isRecord(metric) && typeof metric.name === 'string'
      ? [
          {
            name: metric.name,
            type: typeof metric.type === 'string' ? metric.type : '',
            unit: typeof metric.unit === 'string' ? metric.unit : '',
            labels: Array.isArray(metric.labels)
              ? metric.labels.filter((label): label is string => typeof label === 'string')
              : [],
          },
        ]
      : []
  );
}

function nextPage(answer: unknown): number | null {
  if (!isRecord(answer)) {
    return null;
  }
  const next = answer.next_page ?? answer.nextPage;
  return typeof next === 'number' ? next : null;
}

function partialParts(response: Record<string, unknown>): string[] | undefined {
  const notice = response.discovery_notice;
  if (!isRecord(notice) || notice.partial !== true || !Array.isArray(notice.failed_parts)) {
    return undefined;
  }
  return (notice.failed_parts as unknown[]).flatMap((part) =>
    isRecord(part) && typeof part.part === 'string'
      ? [typeof part.reason === 'string' ? `${part.part} (${part.reason})` : part.part]
      : []
  );
}

export async function readCatalog(
  load: (page: number, pageSize: number) => Promise<unknown>,
  rejected: (message: string) => Error
) {
  const metrics: SentMetric[] = [];
  const partial = new Set<string>();
  let page: number | null = 1;
  for (let count = 0; page !== null && count < METRIC_PAGES; count += 1) {
    const answer: unknown = await load(page, METRIC_PAGE);
    if (!isRecord(answer)) throw rejected('Expected a metrics catalog.');
    if (typeof answer.error === 'string' && answer.error) throw rejected(answer.error);
    metrics.push(...readMetrics(answer));
    for (const part of partialParts(answer) ?? []) {
      partial.add(part);
    }
    page = nextPage(answer);
  }
  return {
    metrics: metrics.sort((a, b) => a.name.localeCompare(b.name)),
    complete: page === null,
    partial: [...partial],
  };
}
