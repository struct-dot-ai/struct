import { useQuery } from '@tanstack/react-query';

export type SearchRequest<Type extends string> = {
  query: string;
  page: { type: Type; cursor?: string } | null;
  enabled: boolean;
};

export type SearchItem<Type extends string> = {
  type: Type;
  id: string;
  title: string;
  url: string;
  snippet?: string | null;
  context?: Record<string, string>;
  status?: string | null;
  visibility?: string | null;
};

export type SearchResults<Type extends string> = {
  results: SearchItem<Type>[];
  counts: Partial<Record<Type, number>>;
  skipped: { type: Type; reason: 'scope' | 'timeout' | 'error' }[];
  nextCursor?: string | null;
  more?: Type[];
};

type Read<Data> = {
  data?: Data;
  isPending: boolean;
  isFetching: boolean;
  isError: boolean;
  refetch: () => void;
};

export type SearchState<Type extends string> = {
  search: Read<SearchResults<Type>> & { isPlaceholderData: boolean };
  recents?: Read<SearchItem<Type>[]>;
  record?: (item: SearchItem<Type>) => void;
};

export const lookupOptions = { staleTime: 0, gcTime: 0, retry: false } as const;

export function useSearchQuery<Type extends string>(
  { query, page, enabled }: SearchRequest<Type>,
  {
    name,
    cacheId,
    read,
  }: {
    name: string;
    cacheId?: unknown;
    read: (signal: AbortSignal) => Promise<SearchResults<Type>>;
  }
) {
  const type = page?.type ?? null;
  return useQuery({
    ...lookupOptions,
    queryKey: [name, type, cacheId, query, page?.cursor] as const,
    enabled,
    queryFn: ({ signal }) => read(signal),
    placeholderData: (previous, oldQuery) =>
      type === null && oldQuery?.queryKey[1] === null ? previous : undefined,
  });
}
