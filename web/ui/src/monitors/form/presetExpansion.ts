/**
 * Expanding a preset into the condition a new monitor stores.
 *
 * POST /monitors/presets/expand takes the template form and returns the source
 * the monitor stores, ``{condition, preset}``.
 */

import { useQuery } from '@tanstack/react-query';
import type { MonitorThreshold } from '../models';
import { useDebounce } from '../../redesign/useDebounce';
import { readConditionConfig, type ConditionSourceConfig } from '../condition/conditionDocument';

export type PresetExpansionRequest = {
  presetId: string;
  params?: Record<string, unknown>;
  threshold: MonitorThreshold;
  evaluationWindowSeconds: number;
  cadenceSeconds: number;
  groupByKeys?: string[];
};

export function readExpansion(data: unknown): ConditionSourceConfig {
  const read = readConditionConfig(data);
  if (read.status !== 'ok') {
    throw new Error(`the server’s condition can’t be read: ${read.reason}`);
  }
  if (!read.config.preset) {
    throw new Error('the server’s condition doesn’t name its preset');
  }
  return read.config;
}

export type PresetExpansionState = {
  /** The expansion of the form as it is now; ``null`` while loading, out of date or failed. */
  expansion: ConditionSourceConfig | null;
  isLoading: boolean;
  error: string | null;
};

function sameRequest(a: PresetExpansionRequest, b: PresetExpansionRequest): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

/**
 * Expand the preset the form describes, 400 ms after the last edit. ``expansion`` is only
 * set when it matches the current form, so a save never stores the condition of an
 * earlier edit.
 */
export function usePresetExpansion(
  request: PresetExpansionRequest | null,
  expandPreset: (
    request: PresetExpansionRequest,
    signal: AbortSignal
  ) => Promise<ConditionSourceConfig>,
  expansionErrorMessage: (error: unknown) => string
): PresetExpansionState {
  const debounced = useDebounce(request, 400);
  const query = useQuery({
    queryKey: ['monitor-preset-expansion', debounced],
    // ``enabled`` keeps this from running without a request.
    queryFn: ({ signal }) =>
      debounced
        ? expandPreset(debounced, signal)
        : Promise.reject(new Error('no preset to expand')),
    enabled: debounced !== null,
    retry: false,
    staleTime: 5 * 60_000,
  });
  const current = request !== null && debounced !== null && sameRequest(request, debounced);
  if (!current) {
    return { expansion: null, isLoading: request !== null, error: null };
  }
  if (query.isError) {
    return { expansion: null, isLoading: false, error: expansionErrorMessage(query.error) };
  }
  return { expansion: query.data ?? null, isLoading: query.isPending, error: null };
}
