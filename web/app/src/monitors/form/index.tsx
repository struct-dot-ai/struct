import { useCallback } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useParams } from 'react-router-dom';
import { monitorHref, type Monitor } from 'struct-web-ui/monitors';
import { sloRoutes } from 'struct-web-ui/slos';
import {
  MonitorBacktestPanel,
  MonitorFormPage as Form,
  MonitorValueCombobox,
  readExpansion,
  usePresetExpansion as useExpansion,
  type BacktestProps,
  type MonitorFormSource,
  type MonitorPreviewRequest,
  type MonitorPreviewResult,
  type MonitorTemplateInfo,
  type MonitorValueProps,
  type Presets,
  type Templates,
  type MonitorValueSource,
} from 'struct-web-ui/monitors/form';
import { PageHeader } from 'struct-web-ui/redesign/PageHeader';
import { EmptyState } from 'struct-web-ui/redesign/states';
import { apiRequest, withParams } from '../../api';
import { useSession } from '../../session';
import { useNotificationGroups } from '../groups';
import { monitorPath, monitorReads } from '../reads';

function validTemplate(template: MonitorTemplateInfo) {
  return (
    typeof template?.id === 'string' &&
    typeof template.recommendedThreshold?.comparator === 'string' &&
    Number.isFinite(template.recommendedThreshold.value) &&
    Number.isFinite(template.recommendedCadenceSeconds) &&
    Number.isFinite(template.recommendedEvaluationWindowSeconds)
  );
}

const values: MonitorValueSource = {
  useValues(params, enabled) {
    const { csrf } = useSession();
    return useQuery({
      queryKey: ['monitor-values', params],
      enabled,
      queryFn: async ({ signal }) => {
        const result = await apiRequest<{ values: string[] }>(
          csrf,
          withParams('/telemetry/sessions/filter-options', params),
          { signal }
        );
        if (
          !Array.isArray(result.values) ||
          !result.values.every((value) => typeof value === 'string')
        ) {
          throw new Error('Invalid suggestions');
        }
        return result;
      },
    });
  },
};

function ValueCombobox(props: MonitorValueProps) {
  return <MonitorValueCombobox {...props} adapter={values} />;
}

function Preview(props: BacktestProps) {
  const { csrf, signal: session } = useSession();
  const preview = useCallback(
    async (body: MonitorPreviewRequest, signal: AbortSignal) => {
      const result = await apiRequest<MonitorPreviewResult>(csrf, '/monitors/preview', {
        method: 'POST',
        body,
        signal: AbortSignal.any([signal, session]),
      });
      if (
        !Array.isArray(result.buckets) ||
        !result.summary ||
        !result.query ||
        (result.groups != null &&
          (!Array.isArray(result.groups) ||
            result.groups.some(
              (group) => !group.groupDimensions || !Array.isArray(group.buckets) || !group.summary
            )))
      ) {
        throw new Error('Invalid monitor preview');
      }
      return result;
    },
    [csrf, session]
  );
  return <MonitorBacktestPanel {...props} preview={preview} />;
}

const useSave: MonitorFormSource['useSave'] = () => {
  const { csrf, signal } = useSession();
  const client = useQueryClient();
  async function save(path: string, method: 'POST' | 'PUT', body: unknown, id?: string) {
    signal.throwIfAborted();
    const result = await apiRequest<Monitor>(csrf, path, { method, body, signal });
    signal.throwIfAborted();
    if (typeof result.id !== 'string' || !result.id || (id && result.id !== id)) {
      throw new Error('Invalid monitor');
    }
    monitorPath(result.id);
    return result;
  }
  return {
    signal,
    create: (data) => save('/monitors/', 'POST', data),
    update: (id, data) => save(monitorPath(id), 'PUT', { ...data, labels: undefined }, id),
    async refresh() {
      await Promise.all(
        ['monitors', 'notification-groups', 'services-monitors', 'services-open-firings'].map(
          (name) => client.invalidateQueries({ queryKey: [name] })
        )
      );
    },
  };
};

function formSource(csrf: string): MonitorFormSource {
  return {
    ...monitorReads(csrf),
    monitorHref,
    extraPreset: { href: sloRoutes.create(), label: 'SLO' },
    useSave,
    Preview,
    ValueCombobox,
    useNotificationGroups,
    useTemplates() {
      return useQuery({
        queryKey: ['monitor-templates'],
        queryFn: async ({ signal }) => {
          const result = await apiRequest<Templates>(csrf, '/monitors/templates', { signal });
          if (!Array.isArray(result.templates) || !result.templates.every(validTemplate)) {
            throw new Error('Invalid monitor templates');
          }
          return result;
        },
      });
    },
    usePresets(enabled) {
      return useQuery({
        queryKey: ['monitor-presets'],
        enabled,
        queryFn: async ({ signal }) => {
          const result = await apiRequest<Presets>(csrf, '/monitors/presets', { signal });
          if (
            !Array.isArray(result.presets) ||
            !result.presets.every(
              (preset) => preset && (preset.form == null || validTemplate(preset.form))
            )
          ) {
            throw new Error('Invalid monitor presets');
          }
          return result;
        },
      });
    },
    usePresetExpansion(request) {
      return useExpansion(
        request,
        async (body, signal) =>
          readExpansion(
            await apiRequest(csrf, '/monitors/presets/expand', { method: 'POST', body, signal })
          ),
        (error) => (error instanceof Error ? error.message : 'the request failed')
      );
    },
  };
}

const READ_ONLY = 'You can see monitors but not change them.';

/**
 * The form as a person without the admin role sees it: read only, and without the reads only an
 * admin may make (presets, their expansion, notification groups).
 */
function readOnlySource(csrf: string): MonitorFormSource {
  const source = formSource(csrf);
  return {
    ...source,
    readOnly: () => READ_ONLY,
    extraPreset: undefined,
    usePresets: () => source.usePresets(false),
    usePresetExpansion: () => source.usePresetExpansion(null),
    useNotificationGroups: () => ({
      data: undefined,
      isPending: false,
      isError: false,
      isSuccess: false,
      isFetching: false,
      refetch: () => undefined,
    }),
  };
}

export function MonitorFormPage() {
  const { csrf, me } = useSession();
  const { monitorId } = useParams();
  if (me.permission !== 'admin' && !monitorId) {
    return (
      <div className="flex w-full flex-col">
        <PageHeader title="Monitor" back={{ label: 'Monitors', to: '/monitors' }} />
        <EmptyState title="Only an admin can set up monitors." />
      </div>
    );
  }
  return <Form adapter={me.permission === 'admin' ? formSource(csrf) : readOnlySource(csrf)} />;
}
