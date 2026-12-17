import { useMemo } from 'react';
import { Link, useParams, useSearchParams } from 'react-router-dom';
import type { MonitorFormSource } from './source';
import {
  isConditionSource,
  readConditionConfig,
  readConditionSource,
  type ConditionSourceRead,
} from '../condition/conditionDocument';
import { resolveTemplates } from './monitorTemplateCatalog';
import { focusRing } from '../../redesign/classes';
import { PageHeader } from '../../redesign/PageHeader';
import { EmptyState, ErrorState, LoadingState } from '../../redesign/states';
import { cn } from '../../cn';
import { openFiringsByMonitor } from '../shared/open-firings';
import { ConditionMonitorForm, TemplateMonitorForm, type FormContext } from './MonitorForms';

/** A condition carried in the address (`?condition=`, from a chart in Explore), read as a monitor's. */
function carriedCondition(text: string | null): ConditionSourceRead | null {
  if (text === null) {
    return null;
  }
  let condition: unknown;
  try {
    condition = JSON.parse(text);
  } catch {
    return { status: 'malformed', reason: 'the condition is not JSON', raw: text };
  }
  return readConditionConfig({ condition, preset: null });
}

/**
 * The page that makes and edits a monitor: `/monitors/new` (Start from Blank or a
 * preset), `/monitors/new?from=<id>` (Duplicate: the form filled from that monitor),
 * `/monitors/new?condition=<document>&name=<name>` (Create monitor on a chart in Explore: the form
 * filled with that condition) and `/monitors/:monitorId/edit`.
 */
export function MonitorFormPage({ adapter }: { adapter: MonitorFormSource }) {
  const { monitorId } = useParams<{ monitorId: string }>();
  const [params] = useSearchParams();
  const fromId = monitorId ? null : params.get('from');
  const carried = useMemo(
    () => (monitorId || fromId ? null : carriedCondition(params.get('condition'))),
    [monitorId, fromId, params]
  );
  const sourceId = monitorId ?? fromId ?? null;
  let mode: 'new' | 'duplicate' | 'edit' = 'new';
  if (monitorId) {
    mode = 'edit';
  } else if (fromId) {
    mode = 'duplicate';
  }

  const monitor = adapter.useMonitor(sourceId ?? '', sourceId !== null, false);
  const templates = adapter.useTemplates();
  const presets = adapter.usePresets(mode !== 'edit');
  const list = adapter.useMonitorList();
  const groups = adapter.useNotificationGroups();
  const openFirings = adapter.useOpenFirings();

  const resolved = useMemo(
    () =>
      resolveTemplates([
        ...(templates.data?.templates ?? []),
        ...(mode !== 'edit'
          ? (presets.data?.presets.flatMap((preset) => (preset.form ? [preset.form] : [])) ?? [])
          : []),
      ]),
    [templates.data, presets.data, mode]
  );

  const source = sourceId ? (monitor.data ?? null) : null;
  // Edit and Duplicate open from the monitor's page and return there; New returns to the list.
  const back = source
    ? { label: source.name, to: adapter.monitorHref(source.id) }
    : { label: 'Monitors', to: '/monitors' };
  const title = mode === 'edit' ? 'Edit monitor' : 'New monitor';
  const header = <PageHeader title={title} back={back} />;

  if (sourceId !== null) {
    // A refresh that fails keeps the monitor as last read, and the form with every change typed
    // into it (it says the refresh failed). A monitor that is gone, or never read, replaces it.
    const missing = adapter.errorStatus(monitor.error) === 404;
    if (monitor.isError && (missing || !source)) {
      return (
        <div className="flex w-full flex-col">
          {header}
          {missing ? (
            <EmptyState
              title="This monitor is not there any more"
              action={
                <Link
                  to="/monitors"
                  className={cn('text-ink text-[12px] underline underline-offset-2', focusRing)}
                >
                  Monitors
                </Link>
              }
            />
          ) : (
            <ErrorState
              error={monitor.error}
              title="Could not load this monitor"
              onRetry={() => void monitor.refetch()}
              retrying={monitor.isFetching}
            />
          )}
        </div>
      );
    }
    if (!source) {
      return (
        <div className="flex w-full flex-col">
          {header}
          <LoadingState label="Loading the monitor" />
        </div>
      );
    }
  }

  // Refreshes that failed while the form shows what was read before (the catalog's below).
  const stale: Array<FormContext['stale'][number]> = [];
  if (source && monitor.isError) {
    stale.push({
      text: 'Could not refresh this monitor; showing it as last loaded.',
      retry: () => void monitor.refetch(),
    });
  }

  const ctx: FormContext = {
    adapter,
    back,
    readOnly: adapter.readOnly?.(mode === 'edit' ? source : null) ?? null,
    otherNames: list.data
      ? new Set(
          list.data
            .filter((other) => mode !== 'edit' || other.id !== source?.id)
            .map((other) => other.name)
        )
      : null,
    open:
      mode === 'edit' && source
        ? {
            // Past the first 2,000 open firings this monitor's may be missing, and a refresh that
            // failed may have missed one opened since: not known then (as on the Monitors tab).
            firings:
              !openFirings.isError && openFirings.data?.complete
                ? (openFiringsByMonitor(openFirings.data.firings).get(source.id) ?? [])
                : null,
            failed: openFirings.isError,
            retry: () => void openFirings.refetch(),
          }
        : null,
    groupNames: new Map(groups.data?.map((group) => [group.id, group.name])),
    stale,
  };

  // A condition from Explore's chart needs no template catalog either.
  if (carried) {
    if (carried.status !== 'ok') {
      return (
        <div className="flex w-full flex-col">
          {header}
          <ErrorState error title="Could not read the chart’s condition" detail={carried.reason} />
        </div>
      );
    }
    return (
      <ConditionMonitorForm
        mode="new"
        monitor={null}
        config={carried.config}
        name={params.get('name') ?? ''}
        ctx={ctx}
      />
    );
  }

  // A condition monitor needs no template catalog: its rule is its document.
  if (source && isConditionSource(source)) {
    const read = readConditionSource(source);
    if (read?.status !== 'ok') {
      return (
        <div className="flex w-full flex-col">
          {header}
          <ErrorState error title="Could not read this monitor’s condition" detail={read?.reason} />
        </div>
      );
    }
    return (
      <ConditionMonitorForm
        key={`${mode}:${source.id}`}
        mode={mode === 'edit' ? 'edit' : 'duplicate'}
        monitor={source}
        config={read.config}
        ctx={ctx}
      />
    );
  }

  // A catalog read that failed with no catalog held stops the form; a refresh that failed keeps
  // the catalog last read, and the form, and says so.
  const catalogFailed =
    (templates.isError && !templates.data) || (mode !== 'edit' && presets.isError && !presets.data);
  const catalogLoading = templates.isPending || (mode !== 'edit' && presets.isPending);
  if (!catalogFailed && (templates.isError || (mode !== 'edit' && presets.isError))) {
    stale.push({
      text: 'Could not refresh the monitor presets; showing them as last loaded.',
      retry: () => {
        void templates.refetch();
        if (mode !== 'edit') {
          void presets.refetch();
        }
      },
    });
  }
  if (catalogFailed) {
    return (
      <div className="flex w-full flex-col">
        {header}
        <ErrorState
          error
          title="Could not load the monitor presets"
          onRetry={() => {
            void templates.refetch();
            if (mode !== 'edit') {
              void presets.refetch();
            }
          }}
          retrying={templates.isFetching || presets.isFetching}
        />
      </div>
    );
  }
  if (catalogLoading) {
    return (
      <div className="flex w-full flex-col">
        {header}
        <LoadingState label="Loading the monitor presets" />
      </div>
    );
  }
  if (resolved.length === 0) {
    return (
      <div className="flex w-full flex-col">
        {header}
        <EmptyState title="No monitor presets are available" />
      </div>
    );
  }
  return (
    <TemplateMonitorForm
      key={`${mode}:${source?.id ?? 'new'}`}
      mode={mode}
      templates={resolved}
      monitor={source}
      ctx={ctx}
    />
  );
}
