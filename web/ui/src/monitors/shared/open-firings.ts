const OPEN_FIRINGS_PAGE = 200;
const OPEN_FIRINGS_MOST_PAGES = 10;

export async function readOpenFirings<T extends { id: string }>(
  read: (params: {
    open_only: true;
    limit: number;
    offset: number;
  }) => Promise<{ firings: T[]; hasMore: boolean }>
): Promise<{ firings: T[]; complete: boolean }> {
  const byId = new Map<string, T>();
  for (let page = 0; page < OPEN_FIRINGS_MOST_PAGES; page += 1) {
    const data = await read({
      open_only: true,
      limit: OPEN_FIRINGS_PAGE,
      offset: page * OPEN_FIRINGS_PAGE,
    });
    for (const firing of data.firings) {
      byId.set(firing.id, firing);
    }
    if (!data.hasMore) {
      return { firings: [...byId.values()], complete: page === 0 };
    }
  }
  return { firings: [...byId.values()], complete: false };
}

/** Open firings grouped by their monitor, oldest first. */
export function openFiringsByMonitor<
  T extends { monitorId: string; startedAt: string; endedAt?: string | null },
>(firings: readonly T[] | undefined): ReadonlyMap<string, T[]> {
  const byMonitor = new Map<string, T[]>();
  for (const firing of firings ?? []) {
    if (firing.endedAt) {
      continue;
    }
    const list = byMonitor.get(firing.monitorId) ?? [];
    list.push(firing);
    byMonitor.set(firing.monitorId, list);
  }
  for (const list of byMonitor.values()) {
    list.sort((a, b) => Date.parse(a.startedAt) - Date.parse(b.startedAt));
  }
  return byMonitor;
}
