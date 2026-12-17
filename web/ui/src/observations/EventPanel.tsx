import type { ReactNode } from 'react';
import { useObservations } from './source';
import { useQuery } from '@tanstack/react-query';
import { ChevronLeft, ChevronRight, ExternalLink } from 'lucide-react';
import { Link } from 'react-router-dom';
import { focusRing, outlinedButton, quietIconButton } from '../redesign/classes';
import { SidePanel } from '../redesign/SidePanel';
import { LoadingState } from '../redesign/states';
import { ObservationError as ErrorState } from './ObservationError';
import { recordTime } from './observationDetail';
import { readTraceAround, shownValue, traceRows } from './observationTelemetry';
import type { LatestPlan, LatestRecord, ObservationScopeRef } from './observationTelemetry';

const sectionTitle = 'text-ink m-0 mb-1.5 text-[11px] font-semibold';
const row = 'grid grid-cols-[84px_minmax(0,1fr)] gap-3 py-[4px] text-[12px]';

function Row({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className={row}>
      <span className="text-ink-mid">{label}</span>
      <span className="text-ink-sec wrap-anywhere">{children}</span>
    </div>
  );
}

/** A span's duration, which a trace read gives in milliseconds. */
const durationText = (ms: number) =>
  Number.isFinite(ms) ? `${ms < 10 ? ms.toFixed(1) : Math.round(ms)} ms` : '–';

function TraceAround({ record }: { record: LatestRecord }) {
  const { cacheId, api, exploreTraceLink } = useObservations();
  const trace = useQuery({
    queryKey: ['observation-event-trace', cacheId, record.traceId, record.at],
    enabled: Boolean(cacheId && record.traceId),
    retry: false,
    queryFn: ({ signal }) => readTraceAround(api.query, record.traceId, record.at, signal),
  });
  if (!record.traceId) {
    return <p className="text-ink-mid m-0 text-[12px]">It belongs to no trace.</p>;
  }
  if (trace.isError) {
    return (
      <ErrorState
        size="panel"
        error={trace.error}
        title="Could not load the trace"
        onRetry={() => void trace.refetch()}
        retrying={trace.isFetching}
      />
    );
  }
  if (!trace.data) {
    return <LoadingState size="panel" rows={3} label="Loading the trace" />;
  }
  const shown = traceRows(trace.data.spans, record.spanId);
  const total = trace.data.truncated ? trace.data.totalSpans : trace.data.spans.length;
  return (
    <>
      <h3 className={sectionTitle}>The trace around it</h3>
      {shown.length === 0 ? (
        <p className="text-ink-mid m-0 text-[12px]">No span of its trace was found.</p>
      ) : (
        <ol className="m-0 list-none p-0">
          {shown.map((span) => {
            const current = span.id === record.spanId;
            return (
              <li
                key={span.id}
                aria-current={current ? 'true' : undefined}
                className={`grid grid-cols-[minmax(0,1fr)_64px] gap-3 rounded-[4px] px-1.5 py-[3px] text-[12px] ${current ? 'bg-fill-selected text-ink' : 'text-ink-sec'}`}
              >
                <span className="truncate">
                  {span.name}
                  {current ? <span className="sr-only"> (this one)</span> : null}
                </span>
                <span className="text-ink-mid text-right tabular-nums">
                  {durationText(span.duration)}
                </span>
              </li>
            );
          })}
        </ol>
      )}
      {shown.length < total ? (
        // The panel lists at most TRACE_ROWS spans: its own, its parents, then the first ones.
        <p className="text-ink-mid m-0 mt-1.5 text-[11px]">
          {`${shown.length} of ${total} spans shown. `}
          {exploreTraceLink ? (
            <Link
              className={`text-ink underline ${focusRing}`}
              to={exploreTraceLink(record.traceId)}
            >
              See every span in Explore
            </Link>
          ) : null}
        </p>
      ) : null}
      <p className="text-ink-mid m-0 mt-1.5 font-mono text-[11px]">
        {record.traceId.slice(0, 16)}…
      </p>
    </>
  );
}

/**
 * One captured record, beside the observation's page:
 * Earlier and Later step through the latest records, then the values it carries, its code point,
 * where it says it ran (its own environment and the publication its capture came from), the trace
 * around it and a way into Explore on the observation's records with the filter that found them.
 */
export function EventPanel({
  record,
  plan,
  scope,
  filter,
  onEarlier,
  onLater,
  onClose,
}: {
  record: LatestRecord;
  plan: LatestPlan;
  scope: ObservationScopeRef;
  /** The filter that found the record, so Explore opens on the same records. */
  filter: string;
  onEarlier?: () => void;
  onLater?: () => void;
  onClose: () => void;
}) {
  const { exploreLink } = useObservations();
  const events = plan.signal === 'logs';
  const name = record.name || (events ? 'Event' : 'Span');
  // A record carries the values of its own output; another output's are not its to show. A
  // captured empty string is a value, shown as "".
  const captured = plan.columns
    .map((column, index) => ({ key: column.key, label: column.label, value: record.values[index] }))
    .filter((field) => field.value !== null);
  const file = record.codeFile
    ? `${record.codeFile}${record.codeLine ? `:${record.codeLine}` : ''}`
    : '–';
  return (
    <SidePanel
      title={name}
      label={`${name} of ${recordTime(record.at)}`}
      onClose={onClose}
      className="w-full shrink-0 md:w-[360px]"
      actions={
        <>
          <button
            type="button"
            aria-label={events ? 'Earlier event' : 'Earlier span'}
            title={events ? 'Earlier event' : 'Earlier span'}
            disabled={!onEarlier}
            onClick={onEarlier}
            className={`${quietIconButton} disabled:opacity-40`}
          >
            <ChevronLeft aria-hidden="true" className="size-3.5" />
          </button>
          <button
            type="button"
            aria-label={events ? 'Later event' : 'Later span'}
            title={events ? 'Later event' : 'Later span'}
            disabled={!onLater}
            onClick={onLater}
            className={`${quietIconButton} disabled:opacity-40`}
          >
            <ChevronRight aria-hidden="true" className="size-3.5" />
          </button>
        </>
      }
    >
      <div className="grid gap-5">
        <p className="text-ink-mid m-0 text-[12px] tabular-nums">{recordTime(record.at)}</p>
        <section>
          <h3 className={sectionTitle}>Captured</h3>
          {captured.length > 0 ? (
            captured.map((field) => (
              <Row key={field.key} label={field.label}>
                {shownValue(field.value)}
              </Row>
            ))
          ) : (
            <p className="text-ink-mid m-0 text-[12px]">This one carries no values</p>
          )}
        </section>
        <section>
          <h3 className={sectionTitle}>Code point</h3>
          <Row label="Function">
            <span className="text-ink font-mono text-[11px]">{record.codeFunction || '–'}</span>
          </Row>
          <Row label="File">
            <span className="font-mono text-[11px]">{file}</span>
          </Row>
        </section>
        <section>
          <h3 className={sectionTitle}>Ran in</h3>
          <Row label="Service">
            <span className="font-mono text-[11px]">{scope.serviceName}</span>
            <span className="text-ink-mid"> {record.environment || '–'}</span>
          </Row>
          <Row label="Revision">{record.revision || '–'}</Row>
        </section>
        <section>
          <TraceAround record={record} />
        </section>
        {exploreLink ? (
          <Link
            className={`${outlinedButton} justify-self-start`}
            to={exploreLink(plan.signal, filter)}
          >
            Open in Explore
            <ExternalLink aria-hidden="true" className="size-3" />
          </Link>
        ) : null}
      </div>
    </SidePanel>
  );
}
