import { hashKey } from '@tanstack/react-query';
import type { ChartLayer, ChartLayerSource } from '../charts/telemetry-chart';
import { eventProjection } from '../charts/telemetry-chart-events';
import type { ChartPanel, DashboardV1, TimeRange } from './dashboard-v1';
import { queryRequest, shiftedQueryRequest } from './dashboard-view-state';
import type { TelemetryQueryVariable } from './models';

export type ChartSources = {
  layers: ChartLayerSource[];
  requests: Map<string, ReturnType<typeof queryRequest>>;
  invalid: boolean;
};

export function chartSources(
  panel: ChartPanel,
  queries: DashboardV1['queries'],
  time: TimeRange,
  choices: TelemetryQueryVariable[]
): ChartSources | undefined {
  if (!Array.isArray(panel.layers) || !panel.layers.length) {
    return undefined;
  }
  const layers: ChartSources['layers'] = [];
  const requests: ChartSources['requests'] = new Map();
  let invalid = false;
  for (const [index, layer] of panel.layers.entries()) {
    if (layer?.mark === 'rule' && !('from' in layer) && Number.isFinite(layer.y)) {
      continue;
    }
    if (!layer || typeof layer !== 'object' || !('query' in layer) || 'from' in layer) {
      return undefined;
    }
    const query = queries?.[layer.query];
    if (!query) {
      return undefined;
    }
    let source: ChartLayer;
    if (layer.mark === 'event') {
      const projection = eventProjection(query);
      if (!projection) {
        return undefined;
      }
      source = { layer, projection };
    } else if (
      (layer.mark === 'line' || layer.mark === 'area' || layer.mark === 'bar') &&
      query.result === 'time_series' &&
      query.step
    ) {
      source = { layer, query };
    } else {
      return undefined;
    }
    const request =
      'query' in source && source.layer.shift
        ? shiftedQueryRequest(query, time, choices, source.layer.shift)
        : queryRequest(query, time, choices);
    if (!request) {
      invalid = true;
      continue;
    }
    const key = hashKey([request]);
    requests.set(key, request);
    layers.push({ index, key, ...source });
  }
  return { layers, requests, invalid };
}
