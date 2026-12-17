import { useEffect, useRef } from 'react';
import { useObservations } from './source';
import { useQuery } from '@tanstack/react-query';
import { Link, useLocation, useParams, useSearchParams } from 'react-router-dom';
import { outlinedButton } from '../redesign/classes';
import { PageHeader } from '../redesign/PageHeader';
import { SidePanel, SidePanelLayout } from '../redesign/SidePanel';
import { EmptyState, LoadingState } from '../redesign/states';
import { ObservationError as ErrorState } from './ObservationError';
import { targetOf } from './describeDefinition';
import { EventPanel } from './EventPanel';
import { LatestRecords } from './LatestRecords';
import { readListReturn } from './listLink';
import { ObservationActions } from './ObservationActions';
import { ObservationActivity } from './ObservationActivity';
import {
  isPreview,
  lifetimeText,
  loadOutcome,
  observationIdFromPath,
  readObservation,
  reasonText,
} from './observationDetail';
import { ObservationRail } from './ObservationRail';
import { ObservationReason } from './ObservationReason';
import { STATE_WORDS, observationState } from './observationState';
import { latestPlan, readRecord } from './observationTelemetry';
import { StateDot } from './StateDot';
import { useAddedBy } from './useAddedBy';
import { useLatestRecords } from './useLatestRecords';
import type { LoadOutcome, ObservationDetail, ObservationReasonText } from './observationDetail';
import type { RailDefinition } from './ObservationRail';
import type { LatestPlan, ObservationScopeRef } from './observationTelemetry';

const DAY_SECONDS = 86_400;

/**
 * Every version's definition, in one read: the rail describes the first offered (what a process
 * tries first), and the latest records read what any of them sends.
 */
function useDefinitions(ids: readonly string[]) {
  const { cacheId, api, failure } = useObservations();
  const source = useQuery({
    queryKey: ['observation-definition', cacheId, ...ids],
    enabled: Boolean(cacheId && ids.length),
    retry: false,
    queryFn: ({ signal }) => api.definitions(ids, signal),
  });
  const all = ids.map(
    (id) => source.data?.find((item) => item.definitionId === id)?.definition ?? null
  );
  let first: RailDefinition;
  if (!ids.length) {
    first = { state: 'ready', definition: null };
  } else if (source.data) {
    first = all[0]
      ? { state: 'ready', definition: all[0] }
      : { state: 'error', message: 'This version’s stored definition is missing' };
  } else if (source.isPending) {
    first = { state: 'pending' };
  } else {
    const { code, detail } = failure(source.error);
    first = {
      state: 'error',
      message:
        code === 'definition_unreadable'
          ? 'Its definition can’t be read back right now'
          : (detail ?? 'Could not load it'),
      onRetry: () => void source.refetch(),
      retrying: source.isFetching,
    };
  }
  return { first, all: source.data ? all : null };
}

/**
 * The record a link names (`?event=`), kept as `useSidePanelParam` keeps a panel, except that
 * opening and closing it keep the router state, which holds the way back to the list as it was.
 */
function useRecordParam() {
  const location = useLocation();
  const [params, setParams] = useSearchParams();
  const set = (next: string | null) =>
    setParams(
      (existing) => {
        const updated = new URLSearchParams(existing);
        if (next) {
          updated.set('event', next);
        } else {
          updated.delete('event');
        }
        return updated;
      },
      { state: location.state }
    );
  return {
    value: params.get('event') || null,
    open: (id: string) => set(id),
    close: () => set(null),
  };
}

/** A record a link names that the latest list no longer holds, read on its own. */
function useLinkedRecord(
  scope: ObservationScopeRef,
  observationId: string,
  plan: LatestPlan | null,
  id: string | null,
  enabled: boolean
) {
  const { cacheId, api } = useObservations();
  return useQuery({
    queryKey: [
      'observation-record',
      cacheId,
      scope.id,
      observationId,
      plan?.signal,
      plan?.columns.map((column) => column.key).join(','),
      id,
    ],
    enabled: Boolean(cacheId && plan && id) && enabled,
    retry: false,
    queryFn: ({ signal }) => {
      if (!plan || !id) {
        throw new Error('Nothing to read');
      }
      return readRecord(api.query, scope, observationId, plan, id, signal);
    },
  });
}

/**
 * One `observations.detail_load_outcome` event a visit, once the page knows what its records
 * show: `records`, `empty` (read, none in the last day), `none_to_read` (Verify counted nothing,
 * or no version sends an event or span) or `failed` (Verify, the definitions or the records' read
 * failed).
 */
function useReportLoad(outcome: LoadOutcome | null) {
  const { onLoad } = useObservations();
  const reported = useRef(false);
  useEffect(() => {
    if (reported.current || outcome === null) {
      return;
    }
    reported.current = true;
    onLoad?.(outcome);
  }, [outcome, onLoad]);
}

function ObservationBody({ detail, addedBy }: { detail: ObservationDetail; addedBy?: string }) {
  const { cacheId, api } = useObservations();
  const { scope, observation, overlay, revision, endedPreview } = detail;
  const observationId = observation ? observation.observationId : endedPreview.observationId;
  const verification = useQuery({
    queryKey: ['observation-verification', cacheId, scope.id, observationId, revision],
    enabled: Boolean(cacheId && observation),
    retry: false,
    queryFn: ({ signal }) =>
      api.verify(scope.id, { observation_id: observationId, since_seconds: DAY_SECONDS }, signal),
  });
  const result = verification.isError ? undefined : verification.data;
  const item = result?.observations?.find((row) => row.observationId === observationId);
  const versions = observation?.versions ?? [];
  const definitions = useDefinitions(versions.map((version) => version.definitionId));
  const definition = definitions.first;
  const status = observation?.enabled ? item?.status : 'stopped';
  const state = status ? observationState({ status }) : null;
  const measured = Boolean(item?.enabled && item.status !== 'stopped');
  const logs = measured && (item?.logCount ?? 0) > 0;
  const traces = measured && (item?.traceCount ?? 0) > 0;
  const captured = logs || traces;
  const plan = captured && definitions.all ? latestPlan(definitions.all, { logs, traces }) : null;
  const latest = useLatestRecords(scope, observationId, plan);
  const eventParam = useRecordParam();
  const rows = latest.data?.rows ?? [];
  const at = rows.findIndex((row) => row.id === eventParam.value);
  const listed = plan && at >= 0 ? rows[at] : null;
  const linked = useLinkedRecord(
    scope,
    observationId,
    plan,
    eventParam.value,
    !latest.isPending && !listed
  );
  const openRecord = (id: string) => (id ? eventParam.open(id) : eventParam.close());
  useReportLoad(
    loadOutcome({
      verifyFailed: verification.isError,
      verified: Boolean(result),
      listed: Boolean(item),
      captured,
      definitionsFailed: definition.state === 'error',
      definitionsRead: definitions.all !== null,
      planned: plan !== null,
      latestFailed: latest.isError,
      latestRows: latest.data ? rows.length : null,
    })
  );
  const reports = [...(item?.healthIssues ?? []), ...(result?.processHealthIssues ?? [])];
  const target =
    definition.state === 'ready' && definition.definition ? targetOf(definition.definition) : null;
  let reason: ObservationReasonText | null = null;
  if (endedPreview) {
    reason = { reason: 'This preview has ended.', todo: '' };
  } else if (state) {
    reason = reasonText({
      state,
      issues: reports,
      lastSeenAt: item?.lastSeenAt,
      service: scope.serviceName,
      target,
      revision,
    });
  }
  const lifetime = lifetimeText(overlay?.expiresAt ?? endedPreview?.expiresAt, Date.now());
  const description = observation?.description ?? endedPreview?.description;
  let stateWords = STATE_WORDS.unknown;
  if (state) {
    stateWords = STATE_WORDS[state];
  } else if (verification.isPending) {
    stateWords = 'Checking delivery';
  }
  const note = state === 'unhealthy' ? reports[0]?.reason : undefined;
  const records = plan?.signal === 'logs' ? 'event' : 'span';
  let panel = null;
  if (plan && eventParam.value) {
    const shown = listed ?? linked.data?.rows[0];
    if (shown) {
      panel = (
        <EventPanel
          record={shown}
          plan={plan}
          scope={scope}
          filter={(listed ? latest.data?.filter : linked.data?.filter) ?? ''}
          onEarlier={
            listed && at + 1 < rows.length ? () => eventParam.open(rows[at + 1].id) : undefined
          }
          onLater={listed && at > 0 ? () => eventParam.open(rows[at - 1].id) : undefined}
          onClose={eventParam.close}
        />
      );
    } else {
      let body;
      if (linked.isError) {
        body = (
          <ErrorState
            size="panel"
            error={linked.error}
            title={`Could not load this ${records}`}
            onRetry={() => void linked.refetch()}
            retrying={linked.isFetching}
          />
        );
      } else if (linked.data) {
        body = (
          <EmptyState size="panel" title={`This ${records} is not among the last day’s records`} />
        );
      } else {
        body = <LoadingState size="panel" rows={4} label={`Loading this ${records}`} />;
      }
      panel = (
        <SidePanel
          title={records === 'event' ? 'Event' : 'Span'}
          onClose={eventParam.close}
          className="w-full shrink-0 md:w-[360px]"
        >
          {body}
        </SidePanel>
      );
    }
  }
  const opened = panel !== null;

  return (
    <>
      {description ? (
        <p className="text-ink-mid wrap-anywhere -mt-2 mb-3 text-[12px]">{description}</p>
      ) : null}
      <div className="mb-6 flex flex-wrap items-center gap-x-5 gap-y-1.5 text-[12px]">
        <span className="inline-flex min-w-0 items-center gap-2">
          <StateDot state={state ?? 'unknown'} />
          <span className={state === 'unhealthy' ? 'text-ink font-medium' : 'text-ink-mid'}>
            {stateWords}
          </span>
          {note ? <span className="text-ink-mid wrap-anywhere">{note}</span> : null}
        </span>
        <span className="inline-flex items-center gap-2">
          <span className="text-ink-sec font-mono text-[11px]">{scope.serviceName}</span>
          <span className="text-ink-mid">{scope.environment}</span>
        </span>
        <span className={lifetime.temporary ? 'text-ink' : 'text-ink-mid'}>{lifetime.text}</span>
        {isPreview(detail) ? <span className="text-ink-mid">Preview</span> : null}
      </div>
      <SidePanelLayout panel={panel}>
        <div className={opened ? 'grid gap-7' : 'grid gap-7 lg:grid-cols-[minmax(0,1fr)_320px]'}>
          <div className="grid min-w-0 content-start gap-6">
            {captured ? <ObservationActivity scope={scope} observationId={observationId} /> : null}
            {plan ? (
              <LatestRecords
                latest={latest}
                plan={plan}
                selected={opened ? eventParam.value : null}
                onOpen={openRecord}
              />
            ) : null}
            <ErrorState
              size="pane"
              error={verification.error}
              title="Could not check delivery"
              onRetry={() => void verification.refetch({ cancelRefetch: false })}
              retrying={verification.isFetching}
            />
            {reason || reports.length > 0 ? (
              <ObservationReason text={reason ?? { reason: '', todo: '' }} reports={reports} />
            ) : null}
          </div>
          {opened ? null : (
            <ObservationRail
              definition={definition}
              item={item}
              measured={measured}
              revision={revision}
              versions={versions}
              addedBy={addedBy}
              truncated={Boolean(item?.metricsTruncated || result?.healthTruncated)}
            />
          )}
        </div>
      </SidePanelLayout>
    </>
  );
}

/**
 * One observation: its header with the way back to
 * the list as it was left, its state line, why it shows what it shows, and the rail about it.
 */
export function ObservationPage() {
  const { cacheId, api, failure } = useObservations();
  const location = useLocation();
  const { scopeId = '' } = useParams();
  const observationId = observationIdFromPath(location.pathname);
  const length = Array.from(observationId).length;
  const valid = /^[A-Za-z0-9_-]{1,64}$/.test(scopeId) && length > 0 && length <= 255;
  const entry = useQuery({
    queryKey: ['observation-detail', cacheId, scopeId, observationId],
    enabled: Boolean(cacheId) && valid,
    retry: false,
    queryFn: ({ signal }) => readObservation(api, scopeId, observationId, signal),
    refetchInterval: ({ state }) => (isPreview(state.data) ? 15_000 : false),
    refetchOnWindowFocus: ({ state }) => (isPreview(state.data) ? 'always' : false),
  });
  const notFound = failure(entry.error).missing;
  const list = readListReturn(location.state);
  const detail = valid && !notFound ? entry.data : undefined;
  const loaded = detail && !detail.missing ? detail : undefined;
  const addedBy = useAddedBy(scopeId, observationId, Boolean(loaded));

  let body;
  if (valid && !notFound && entry.isPending) {
    body = <LoadingState size="page" label="Loading Observation" />;
  } else if (valid && !notFound && entry.isError) {
    body = (
      <ErrorState
        error={entry.error}
        title="Could not load this Observation"
        onRetry={() => void entry.refetch()}
        retrying={entry.isFetching}
      />
    );
  } else if (detail && !detail.missing) {
    body = <ObservationBody detail={detail} addedBy={addedBy?.text} />;
  } else {
    body = (
      <div role="alert">
        <EmptyState
          title={
            detail
              ? `This Observation doesn't exist in ${detail.scope.serviceName} · ${detail.scope.environment}.`
              : "This Observation doesn't exist."
          }
          action={
            <Link className={outlinedButton} to={list}>
              Back to Observations
            </Link>
          }
        />
      </div>
    );
  }

  return (
    <>
      <PageHeader
        back={{ label: 'Observations', to: list }}
        title={<span title={observationId}>{observationId || 'Observation'}</span>}
        actions={
          loaded?.observation ? (
            <ObservationActions
              scopeId={scopeId}
              subject={{
                serviceName: loaded.scope.serviceName,
                environment: loaded.scope.environment,
                observationId: loaded.observation.observationId,
                enabled: loaded.observation.enabled,
                baseline: loaded.observation.baselineRevision > 0,
                overlay: loaded.overlay ?? null,
                siblings: loaded.siblings,
                contributing: loaded.contributing,
                revision: loaded.scope.baselineRevision,
              }}
            />
          ) : undefined
        }
        mark={
          addedBy?.agent ? (
            <span
              role="img"
              aria-label="Added by Struct Agent"
              title="Added by Struct Agent"
              className="bg-agent inline-block size-[7px] flex-none rounded-full"
            />
          ) : undefined
        }
      />
      {body}
    </>
  );
}
