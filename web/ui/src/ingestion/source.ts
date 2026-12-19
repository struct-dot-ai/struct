import { createContext, useContext } from 'react';
import type { UseQueryResult } from '@tanstack/react-query';
import type {
  ScrapeEndpoint,
  ScrapeEndpointList,
  ScrapePreset,
  ScrapeRequest,
  ScrapeTestResult,
} from './scrape-facts';

/** What a failed request said: its HTTP status, and the server's message when it gave one. */
export type ScrapeFailure = {
  status?: number;
  message?: string;
};

/**
 * Where the scrape endpoints' pages read and write, given by the app around them: the reads (each
 * a TanStack Query read), the writes, the links and how a failure is put into words.
 */
export type ScrapeSource = {
  /** The endpoints, read again every minute for their last scrape. */
  useEndpoints: () => UseQueryResult<ScrapeEndpointList>;
  /** The presets: one per service whose endpoint is fixed, and `generic`. */
  usePresets: () => UseQueryResult<ScrapePreset[]>;
  /** One scrape that stores nothing. */
  test: (body: ScrapeRequest) => Promise<ScrapeTestResult>;
  /** Each write reads the endpoints again once it is done, whether or not it succeeded. */
  add: (body: ScrapeRequest) => Promise<ScrapeEndpoint>;
  setEnabled: (id: string, enabled: boolean) => Promise<ScrapeEndpoint>;
  remove: (id: string) => Promise<unknown>;
  hrefs: {
    /** Where the endpoints are listed. */
    list: string;
    /** The page that adds one. */
    add: string;
    /** A service's page: an endpoint's name is the service name of everything it scrapes. */
    service: (name: string) => string;
  };
  /** The status and message of a failed request; empty for anything that was not an answer. */
  failure: (error: unknown) => ScrapeFailure;
  /** What a failed request means in the app's own words, when it has words for it. */
  describe: (error: unknown) => string | undefined;
  toast: { success: (message: string) => void; error: (message: string) => void };
};

export const ScrapeContext = createContext<ScrapeSource | null>(null);

export function useScrape() {
  const source = useContext(ScrapeContext);
  if (!source) throw new Error('Missing ScrapeContext');
  return source;
}
