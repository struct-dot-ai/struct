import { useCallback, useMemo, useSyncExternalStore } from 'react';
import { CircleAlert, CircleCheck, CircleMinus } from 'lucide-react';
import { cn } from '../cn';
import type { MonitorEvaluationCoverage } from './models';
import type { MonitorEvaluationGroup } from './models';
import type { MonitorEvaluationQueryResult } from './models';
import type { MonitorEvaluationResult } from './models';
import type { MonitorEvaluationResultLimitationsItem } from './models';

const monitorStates = {
  disabled: 'Disabled',
  unsupported: 'Unsupported',
  unevaluated: 'Not yet evaluated',
  evaluated: 'Evaluated',
  no_data: 'No data',
  error: 'Evaluation error',
} satisfies Record<MonitorEvaluationResult['state'], string>;

const outcomes = {
  breach: 'Breach',
  clear: 'No breach',
  missing: 'Missing',
} satisfies Record<NonNullable<MonitorEvaluationGroup['outcome']>, string>;

const limitationLabels = {
  band_learning: 'The anomaly baseline is still learning.',
  band_stale: 'The anomaly baseline is stale.',
  histogram_series_excluded: 'Some histogram series were excluded.',
  each_new_row_more: 'More rows remained to be evaluated.',
} satisfies Record<MonitorEvaluationResultLimitationsItem, string>;

const dateFormat = new Intl.DateTimeFormat('en-US', {
  timeZone: 'UTC',
  hourCycle: 'h23',
  year: 'numeric',
  month: 'short',
  day: 'numeric',
  hour: 'numeric',
  minute: '2-digit',
  second: '2-digit',
  timeZoneName: 'short',
});

function EvidenceTime({ label, at }: { label: string; at?: string | null }) {
  if (!at) {
    return null;
  }
  return (
    <span>
      {label}{' '}
      <time className="text-ink-sec tabular-nums" dateTime={at}>
        {dateFormat.format(Date.parse(at))}
      </time>
    </span>
  );
}

function useExpiredEvidenceThrough(
  evidence: MonitorEvaluationQueryResult,
  requestStartedAt: number
) {
  const readAt = Date.parse(evidence.readAt);
  const deadlines = useMemo(
    () =>
      evidence.monitors
        .filter((monitor) => monitor.freshness === 'fresh' && monitor.freshUntil)
        .map((monitor) => Date.parse(monitor.freshUntil ?? ''))
        .filter(Number.isFinite)
        .sort((a, b) => a - b),
    [evidence.monitors]
  );
  const serverNow = useCallback(
    () => readAt + Math.max(0, performance.now() - requestStartedAt),
    [readAt, requestStartedAt]
  );
  const getSnapshot = useCallback(() => {
    const now = serverNow();
    let expiredThrough = readAt;
    for (const deadline of deadlines) {
      if (deadline > now) {
        break;
      }
      expiredThrough = Math.max(expiredThrough, deadline);
    }
    return expiredThrough;
  }, [deadlines, readAt, serverNow]);
  const subscribe = useCallback(
    (onChange: () => void) => {
      let timer: ReturnType<typeof setTimeout> | undefined;
      const schedule = () => {
        const now = serverNow();
        const next = deadlines.find((deadline) => deadline > now);
        if (next !== undefined) {
          timer = setTimeout(
            () => {
              schedule();
              onChange();
            },
            Math.min(2_147_483_647, next - now)
          );
        }
      };
      schedule();
      return () => clearTimeout(timer);
    },
    [deadlines, serverNow]
  );
  return useSyncExternalStore(subscribe, getSnapshot);
}

function CoverageNotes({
  coverage,
  continuation,
  limitations = [],
}: {
  coverage: MonitorEvaluationCoverage;
  continuation?: string;
  limitations?: MonitorEvaluationResultLimitationsItem[];
}) {
  const notes = [
    continuation ?? (coverage.moreResults ? 'More results aren’t shown.' : undefined),
    coverage.scanLimited ? 'The monitor scan did not complete.' : undefined,
    coverage.missingProjection ? 'Some stored evidence could not be included.' : undefined,
    coverage.unknownAttribution ? 'Some service attribution is unknown.' : undefined,
    coverage.evaluationLimited && !limitations.length
      ? 'Some evaluations were limited.'
      : undefined,
    coverage.absenceOverflow ? 'Not all absent groups were retained.' : undefined,
    ...limitations.map((limitation) => limitationLabels[limitation]),
  ].filter(Boolean);
  if (coverage.partial && !notes.length) {
    notes.push('Evidence coverage is incomplete.');
  }
  if (coverage.absenceExpired) {
    notes.push('Some retained absences had expired at the last read.');
  }
  if (coverage.aggregateOnly) {
    notes.push('Only aggregate evidence is available; it gives no group verdicts.');
  }
  return notes.length ? <p>{notes.join(' ')}</p> : null;
}

function groupStatus(group: MonitorEvaluationGroup, stale: boolean) {
  if (group.state === 'absent') {
    return 'Absent at last read';
  }
  if (group.state === 'unavailable') {
    return 'Evidence unavailable';
  }
  if (group.state === 'stale' || stale) {
    return 'Stale evidence';
  }
  return group.outcome ? outcomes[group.outcome] : 'No verdict';
}

function GroupOutcome({ group, stale }: { group: MonitorEvaluationGroup; stale: boolean }) {
  const label = groupStatus(group, stale);
  const breach = label === outcomes.breach;
  const neutralIcon = label === outcomes.clear ? CircleCheck : CircleMinus;
  const Icon = breach ? CircleAlert : neutralIcon;
  return (
    <span
      className={cn(
        'inline-flex items-center gap-1.5 rounded-md px-2 py-1 font-medium',
        breach ? 'bg-status-tint text-status-strong' : 'text-ink-sec'
      )}
    >
      <Icon className="size-3.5" aria-hidden="true" />
      {label}
    </span>
  );
}

function MonitorEvidence({
  monitor,
  expiredThrough,
}: {
  monitor: MonitorEvaluationResult;
  expiredThrough: number;
}) {
  const freshness =
    monitor.freshness === 'fresh' &&
    monitor.freshUntil &&
    Date.parse(monitor.freshUntil) <= expiredThrough
      ? 'stale'
      : monitor.freshness;
  const stale = freshness === 'stale';
  return (
    <li className="border-border space-y-1.5 border-t py-2">
      <div className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-0.5">
        <h4 className="text-foreground text-sm font-medium [overflow-wrap:anywhere]">
          {monitor.name}
        </h4>
        <span
          className={cn('font-medium', monitor.state === 'error' ? 'text-status' : 'text-ink-sec')}
          aria-live="polite"
        >
          {monitorStates[monitor.state]}
          {stale ? ' · Stale evidence' : null}
          {freshness === 'unknown' && (monitor.state === 'evaluated' || monitor.state === 'no_data')
            ? ' · Freshness unknown'
            : null}
        </span>
      </div>
      <div className="flex flex-wrap gap-x-3 gap-y-0.5">
        <EvidenceTime label="Scheduled check" at={monitor.checkAt} />
        <EvidenceTime label="Evidence at" at={monitor.evaluatedAt} />
        {monitor.state === 'error' ? (
          <EvidenceTime label="Last successful evidence at" at={monitor.lastSuccessAt} />
        ) : null}
      </div>
      <CoverageNotes
        coverage={monitor.coverage}
        continuation={
          monitor.nextGroupCursor
            ? 'Only a preview of this monitor’s observations is shown.'
            : undefined
        }
        limitations={monitor.limitations}
      />
      {monitor.groups.length ? (
        <ul role="list" aria-label="Evaluation observations" className="divide-hair divide-y">
          {monitor.groups.map((group, index) => (
            <li key={group.groupId} className="space-y-0.5 py-1.5 last:pb-0">
              <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-0.5">
                <span>
                  {group.kind === 'aggregate' ? 'Aggregate' : `Group ${index + 1}`} ·{' '}
                  {group.serviceName == null ? (
                    'Service attribution unknown'
                  ) : (
                    <>
                      <span className="sr-only">Service </span>
                      <bdi className="text-foreground whitespace-pre-wrap font-medium [overflow-wrap:anywhere]">
                        {group.serviceName}
                      </bdi>
                    </>
                  )}
                </span>
                <GroupOutcome group={group} stale={stale} />
              </div>
              <div className="flex flex-wrap gap-x-3 gap-y-0.5 empty:hidden">
                {group.evaluatedAt !== monitor.evaluatedAt ? (
                  <EvidenceTime label="Evaluated at" at={group.evaluatedAt} />
                ) : null}
                <EvidenceTime label="Absent since" at={group.absentSince} />
              </div>
              {!stale && group.limitations?.length ? (
                <p>
                  {group.limitations.map((limitation) => limitationLabels[limitation]).join(' ')}
                </p>
              ) : null}
            </li>
          ))}
        </ul>
      ) : (
        <p>No group observations in this read.</p>
      )}
    </li>
  );
}

function emptyMessage(evidence: MonitorEvaluationQueryResult, selected: boolean) {
  if (evidence.coverage.selectionStatus === 'no_observed_exact_match') {
    return 'No exact service match was observed at the last read. This doesn’t mean the selection is unmonitored.';
  }
  if (evidence.coverage.selectionStatus === 'unknown_attribution') {
    return 'No exact service match could be confirmed: service attribution is unknown.';
  }
  if (evidence.coverage.selectionStatus === 'incomplete' || evidence.coverage.partial) {
    return 'No monitor evidence returned; coverage is incomplete.';
  }
  return selected
    ? 'No monitor evidence returned for this selection.'
    : 'No monitors returned at the last read.';
}

export function DashboardStatusPanel({
  evidence,
  services,
  requestStartedAt,
}: {
  evidence: MonitorEvaluationQueryResult;
  services: string[] | undefined;
  requestStartedAt: number;
}) {
  const expiredThrough = useExpiredEvidenceThrough(evidence, requestStartedAt);
  return (
    <div className="text-ink-mid space-y-2 text-xs">
      <div className="space-y-0.5">
        <div className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1">
          <EvidenceTime label="Last read" at={evidence.readAt} />
          <span className="text-[11px]">Manual refresh only</span>
        </div>
        <p className="text-[11px]">Latest evidence, independent of the dashboard time range.</p>
        {services?.length === 1 ? (
          <p>
            Exact service:{' '}
            <bdi className="text-foreground whitespace-pre-wrap font-mono [overflow-wrap:anywhere]">
              {services[0]}
            </bdi>
          </p>
        ) : null}
        {services && services.length > 1 ? (
          <>
            <details>
              <summary className="text-foreground focus-visible:ring-ring w-fit cursor-pointer rounded-sm focus-visible:outline-none focus-visible:ring-2">
                {services.length} exact service names selected
              </summary>
              <ul className="my-1 list-disc space-y-0.5 pl-5">
                {services.map((service) => (
                  <li key={service}>
                    <bdi className="text-foreground whitespace-pre-wrap font-mono [overflow-wrap:anywhere]">
                      {service}
                    </bdi>
                  </li>
                ))}
              </ul>
            </details>
            <p>These results don’t establish coverage for every selected service.</p>
          </>
        ) : null}
      </div>
      <CoverageNotes
        coverage={evidence.coverage}
        continuation={evidence.nextCursor ? 'More monitors aren’t shown.' : undefined}
      />
      {evidence.monitors.length ? (
        <ul
          role="list"
          aria-label="Monitors"
          tabIndex={0}
          className="focus-visible:ring-ring max-h-[28rem] overflow-y-auto rounded-sm focus-visible:outline-none focus-visible:ring-2"
        >
          {evidence.monitors.map((monitor) => (
            <MonitorEvidence
              key={monitor.monitorId}
              monitor={monitor}
              expiredThrough={expiredThrough}
            />
          ))}
        </ul>
      ) : (
        <p className="text-foreground" role="status">
          {emptyMessage(evidence, !!services?.length)}
        </p>
      )}
    </div>
  );
}
