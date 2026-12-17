import { useQuery } from '@tanstack/react-query';
import { useObservations, type ChangeActor, type ObservationHistoryEntry } from './source';

export function historyActor(actor: ChangeActor, names: ReadonlyMap<string, string>) {
  return ((actor.nameId && names.get(actor.nameId)) || actor.label) + (actor.suffix ?? '');
}

/** History pages read to find the first publication; past them, who added it is not shown. */
const MAX_PAGES = 5;

/**
 * Who added an observation: the actor of its first publication in History, newest-first pages read
 * to the end. `agent` is true when Struct Agent added it (the page marks that beside the title).
 */
export function useAddedBy(scopeId: string, observationId: string, enabled: boolean) {
  const { cacheId, api, useActorNames } = useObservations();
  const first = useQuery({
    queryKey: ['observation-added-by', cacheId, scopeId, observationId],
    enabled: Boolean(cacheId) && enabled,
    retry: false,
    queryFn: async ({ signal }) => {
      let cursor: string | null = null;
      let oldest: ObservationHistoryEntry | null = null;
      for (let page = 0; page < MAX_PAGES; page += 1) {
        const data = await api.history({ scopeId, observationId, cursor }, signal);
        oldest =
          [...data.entries].reverse().find((entry) => entry.kind === 'publication') ?? oldest;
        cursor = data.nextCursor ?? null;
        if (cursor === null) {
          return oldest;
        }
      }
      return null;
    },
  });
  const actor = first.data?.actor;
  const names = useActorNames(Boolean(actor?.nameId));
  if (!actor) {
    return undefined;
  }
  return { text: historyActor(actor, names), agent: actor.agent };
}
