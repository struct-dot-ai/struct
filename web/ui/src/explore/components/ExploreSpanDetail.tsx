import { useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { ListFilter } from 'lucide-react';
import { Button } from '../../redesign/button';
import { Skeleton } from '../../redesign/skeleton';
import { Tabs, TabsContent, TabsList, TabsTrigger } from '../../redesign/tabs';
import type { LaidOutSpan } from '../../traces/trace-layout';
import type { ExploreRead } from '../source';
import {
  isExploreRecord,
  spanLogsDocument,
  spanRowDocument,
  SPAN_LOGS_LIMIT,
  type BuilderDocument,
  type ExploreRange,
} from '../../telemetry/explore-document';
import {
  describeExploreFailure,
  PREVIEW_CHARACTERS,
  previewText,
  readValue,
  runExploreDocument,
  uniqueKeys,
  type RawRow,
} from '../../telemetry/explore-results';
import { CutNote } from './CutNote';
import { ExploreFailureNotice } from './ExploreFailureNotice';
import { kept } from './useExploreTraceDetail';

/** The query-cache prefix of span detail reads; a new run removes them. */
export const SPAN_DETAIL_QUERY = 'explore-span-detail';

type Entry = [string, ReturnType<typeof readValue>];

function entries(value: unknown): Entry[] {
  return isExploreRecord(value)
    ? Object.entries(value)
        .map(([key, inner]): Entry => [key, readValue(inner)])
        .sort(([a], [b]) => a.localeCompare(b))
    : [];
}

function Fields({ title, rows }: { title: string; rows: Entry[] }) {
  return (
    <section aria-label={title} className="flex flex-col gap-1">
      <h5 className="text-muted-foreground text-[11px] font-medium uppercase">{title}</h5>
      {rows.length === 0 ? (
        <p className="text-muted-foreground">None</p>
      ) : (
        <dl className="grid grid-cols-[minmax(0,10rem)_minmax(0,1fr)] gap-x-3 gap-y-0.5">
          {rows.map(([key, value]) => (
            <div key={key} className="contents">
              <dt className="text-muted-foreground break-all font-mono">{key}</dt>
              <dd className="min-w-0 break-all font-mono">
                {value.text || '—'}
                <CutNote
                  originalLength={value.originalLength}
                  shown={Array.from(value.text).length}
                />
              </dd>
            </div>
          ))}
        </dl>
      )}
    </section>
  );
}

function Events({ fields }: { fields: Record<string, unknown> }) {
  const times: unknown = fields['Events.Timestamp'];
  const names: unknown = fields['Events.Name'];
  const attributes: unknown = fields['Events.Attributes'];
  const events = (Array.isArray(names) ? names : []).map((name: unknown, i) => ({
    name: readValue(name),
    at: Array.isArray(times) ? readValue(times[i]).text : '',
    attributes: entries(Array.isArray(attributes) ? attributes[i] : undefined),
  }));
  if (events.length === 0) {
    return <p className="text-muted-foreground">This span has no events.</p>;
  }
  const keys = uniqueKeys(events.map(({ at, name }) => `${at} ${name.text}`));
  return (
    <ol aria-label="Span events" className="flex flex-col gap-2">
      {events.map((event, i) => (
        <li key={keys[i]} className="flex flex-col gap-1 rounded-md border px-2 py-1.5">
          <p className="break-all font-medium">{event.name.text || '(unnamed)'}</p>
          <CutNote
            originalLength={event.name.originalLength}
            shown={Array.from(event.name.text).length}
          />
          <p className="text-muted-foreground font-mono text-[11px]">{event.at}</p>
          {event.attributes.length ? (
            <Fields title={`${event.name.text || 'Event'} attributes`} rows={event.attributes} />
          ) : null}
        </li>
      ))}
    </ol>
  );
}

function LogBody({ text }: { text: string }) {
  const [full, setFull] = useState(false);
  const cut = text.length > PREVIEW_CHARACTERS;
  return (
    <span className="min-w-0 break-words">
      {full ? text : previewText(text)}
      {cut ? (
        <Button
          type="button"
          variant="link"
          size="sm"
          className="ml-1 h-auto p-0 text-[11px]"
          onClick={() => setFull((shown) => !shown)}
        >
          {full ? 'Show less' : `Show all ${Array.from(text).length.toLocaleString()} characters`}
        </Button>
      ) : null}
    </span>
  );
}

function SpanLogs({ rows }: { rows: RawRow[] }) {
  if (rows.length === 0) {
    return (
      <p className="text-muted-foreground">No logs of this span in the trace&rsquo;s window.</p>
    );
  }
  const rowKeys = uniqueKeys(rows.map(({ id }) => id));
  return (
    <ol
      aria-label="Span logs"
      className="flex max-h-80 flex-col divide-y overflow-auto font-mono text-[11px]"
    >
      {rows.map((row, i) => (
        <li key={rowKeys[i]} className="flex gap-2 py-1">
          <span className="text-muted-foreground shrink-0">
            {readValue(row.fields.timestamp).text}
          </span>
          <span className="shrink-0">{readValue(row.fields.severity_text).text || '—'}</span>
          <LogBody text={readValue(row.fields.body).text} />
        </li>
      ))}
    </ol>
  );
}

/**
 * A selected span's attributes, events and logs. It reads the span in full (`select: ["*"]`,
 * limit 1, ±1 s of its start) and its logs (oldest first, at most 100, over the trace read's
 * window), each once per span while the trace stays open. Under Explore's page-wide hold
 * (`holdIn`), or while its tab is hidden (`active`), neither read starts; through
 * Explore's one read (`readWorkspace`) a refused one holds the page. A caller that draws it again
 * keeps its tab (`tab`, `onTab`).
 */
export function ExploreSpanDetail({
  scope,
  traceId,
  span,
  window,
  readWorkspace,
  onShowSpanLogs,
  holdIn = 0,
  active = true,
  tab,
  onTab,
}: {
  /** The open trace's cache key; another trace or run reads again. */
  scope: readonly unknown[];
  traceId: string;
  span: LaidOutSpan;
  window: ExploreRange;
  readWorkspace: ExploreRead;
  onShowSpanLogs: (draft: BuilderDocument) => void;
  /** Seconds left on the page's hold: no read starts, and Try Again waits for them. */
  holdIn?: number;
  /** Whether its tab is the open one: a hidden tab starts no read. */
  active?: boolean;
  /** The tab shown (`attributes`, `events` or `logs`), when the caller keeps it. */
  tab?: string;
  onTab?: (tab: string) => void;
}) {
  const logsDocument = spanLogsDocument(traceId, span.id, window);
  const full = useQuery({
    queryKey: [SPAN_DETAIL_QUERY, ...scope, 'span', span.id],
    queryFn: ({ signal }) =>
      runExploreDocument(
        spanRowDocument(traceId, span.id, span.start),
        signal,
        readWorkspace,
        false,
        'span_detail'
      ),
    ...kept,
    enabled: (query) => active && holdIn === 0 && query.state.status !== 'error',
  });
  const logs = useQuery({
    queryKey: [SPAN_DETAIL_QUERY, ...scope, 'logs', span.id],
    queryFn: ({ signal }) =>
      runExploreDocument(logsDocument, signal, readWorkspace, false, 'span_detail'),
    ...kept,
    enabled: (query) => active && holdIn === 0 && query.state.status !== 'error',
  });
  const fields =
    full.data?.result.kind === 'raw' ? (full.data.result.rows[0]?.fields ?? null) : null;
  const logRows = logs.data?.result.kind === 'raw' ? logs.data.result : null;
  const notice = (read: typeof full) =>
    read.error ? (
      <ExploreFailureNotice
        key={read.errorUpdatedAt}
        failure={describeExploreFailure(read.error)}
        failedAt={read.errorUpdatedAt}
        onRetry={() => void read.refetch()}
        holdIn={holdIn}
      />
    ) : null;
  const loading = (read: typeof full, label: string) => {
    if (read.isFetching && !read.data) {
      return <Skeleton className="h-16 w-full" aria-label={label} />;
    }
    // Due but held: it starts when the page's hold has passed.
    return holdIn > 0 && !read.data && !read.error ? (
      <p role="status" className="text-muted-foreground">
        {label} in {holdIn} s…
      </p>
    ) : null;
  };
  const missing =
    full.data && !fields ? (
      <p className="text-muted-foreground">
        This span wasn&rsquo;t found within a second of its start.
      </p>
    ) : null;
  return (
    <section aria-label="Span details" className="text-xs">
      <Tabs
        {...(tab === undefined
          ? { defaultValue: 'attributes' }
          : { value: tab, onValueChange: onTab })}
        className="gap-2"
      >
        <TabsList className="h-8">
          <TabsTrigger value="attributes" className="text-xs">
            Attributes
          </TabsTrigger>
          <TabsTrigger value="events" className="text-xs">
            Events
          </TabsTrigger>
          <TabsTrigger value="logs" className="text-xs">
            Logs
          </TabsTrigger>
        </TabsList>
        <TabsContent value="attributes" className="flex flex-col gap-3">
          {loading(full, 'Loading the span')}
          {notice(full)}
          {missing}
          {fields ? (
            <>
              <Fields title="Span attributes" rows={entries(fields.SpanAttributes)} />
              <Fields title="Resource attributes" rows={entries(fields.ResourceAttributes)} />
            </>
          ) : null}
        </TabsContent>
        <TabsContent value="events">
          {loading(full, 'Loading the span')}
          {notice(full)}
          {missing}
          {fields ? <Events fields={fields} /> : null}
        </TabsContent>
        <TabsContent value="logs" className="flex flex-col gap-2">
          {loading(logs, 'Loading the span’s logs')}
          {notice(logs)}
          {logRows ? <SpanLogs rows={logRows.rows} /> : null}
          {logRows?.truncated ? (
            <div className="flex flex-wrap items-center gap-2">
              <p className="text-muted-foreground">
                Showing the first {SPAN_LOGS_LIMIT} logs of this span.
              </p>
              <Button
                type="button"
                size="sm"
                variant="outline"
                onClick={() => onShowSpanLogs(logsDocument)}
              >
                <ListFilter className="h-3.5 w-3.5" />
                Logs in this span
              </Button>
            </div>
          ) : null}
        </TabsContent>
      </Tabs>
    </section>
  );
}
