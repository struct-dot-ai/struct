import { createContext, useContext } from 'react';
import type { UseQueryResult } from '@tanstack/react-query';
import type { ApiKeyScope, ObservationPair } from './key-permissions';

/** An active key as the list shows it, never with its secret. */
export type ApiKey = {
  id: string;
  name: string;
  description?: string | null;
  /** The start of the secret, to tell keys apart. */
  prefix: string;
  /** `ingest_key` for a legacy ingest key, which only the ingest key routes manage. */
  tokenType?: string | null;
  scopes: ApiKeyScope[];
  expiresAt?: string | null;
  createdAt: string;
  observationReads: 'every_pair' | 'granted_pairs' | 'none';
  observationGrants?: Array<ObservationPair & { id: string }>;
};

export type ApiKeyPage = { keys: ApiKey[]; total: number };

/** A key just made: its secret, which no later answer repeats, and what it may do. */
export type NewKey = { token: string; scopes: ApiKeyScope[] };

export type SdkKeyRequest = {
  name: string;
  description?: string;
  /** The pairs whose configuration the key reads; every pair when absent. */
  observationGrants?: ObservationPair[];
};

export type ApiKeyRequest = {
  name: string;
  description?: string;
  scopes: ApiKeyScope[];
  observationReads: ApiKey['observationReads'];
  observationGrants: ObservationPair[];
};

/**
 * Where the API keys page reads and writes, given by the app around it. No method may cache or log
 * the secret that `createSdkKey` and `createApiKey` answer: the page alone shows it, once.
 */
export type KeysSource = {
  /** The scopes an API key made here can use. The form offers no other. */
  scopes: readonly ApiKeyScope[];
  /** Active keys, newest first, legacy ingest keys included. `page` counts from 0. */
  useKeys: (query: { page: number; limit: number }) => UseQueryResult<ApiKeyPage>;
  /** Each write reads the keys again once it is done, whether or not it succeeded. */
  createSdkKey: (body: SdkKeyRequest) => Promise<NewKey>;
  createApiKey: (body: ApiKeyRequest) => Promise<NewKey>;
  revoke: (key: ApiKey) => Promise<unknown>;
  addPair: (key: ApiKey, pair: ObservationPair) => Promise<unknown>;
  removePair: (key: ApiKey, grantId: string) => Promise<unknown>;
  /** The guide to API keys. */
  docsHref: string;
  /** The guide to reporting deployments, where keys may do so. */
  deploymentsDocsHref?: string;
  /** How long a revoked key's telemetry may still arrive: "for up to 10 seconds". */
  sendsAfterRevoke: string;
  /** What a failed request means, when there is more to say than that it failed. */
  describe: (error: unknown) => string | undefined;
  toast: { success: (message: string) => void; error: (message: string) => void };
};

export const KeysContext = createContext<KeysSource | null>(null);

export function useKeysSource() {
  const source = useContext(KeysContext);
  if (!source) throw new Error('Missing KeysContext');
  return source;
}
