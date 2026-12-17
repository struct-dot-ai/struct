import { useMemo } from 'react';
import { traceLayout, traceTruncation } from '../traces/trace-layout';
import { TraceView } from '../traces/TraceView';
import type { DashboardQueryDoc } from './dashboard-v1';
import { type DashboardPanelScope, useDashboardPanelRead } from './dashboard-read';
import {
  outputSubquery,
  pickTrace,
  type TracePanel,
  type TracePickRule,
  traceRequest,
} from './dashboard-trace';
import { DashboardQueryEmpty, DashboardQueryError } from './DashboardQueryState';
import type { TelemetryQueryRequest } from './models';

function Unchecked({ show }: { show: unknown }) {
  return show ? (
    <p role="status">Some field or metric names couldn’t be verified. Results may be incomplete.</p>
  ) : null;
}

function TraceRead({
  panel,
  title,
  request,
  scope,
  caption,
}: {
  panel: TracePanel;
  title: string;
  request: TelemetryQueryRequest;
  scope: DashboardPanelScope;
  caption?: string;
}) {
  const { read, retry } = useDashboardPanelRead(scope, request);
  const response = read.data;
  const layout = useMemo(() => (response ? traceLayout(response.result) : undefined), [response]);
  if (read.isError) {
    return <DashboardQueryError error={read.error} onRetry={retry} />;
  }
  if (!response) {
    return <p role="status">Loading…</p>;
  }
  if (!layout) {
    return (
      <p role="alert">
        This trace can’t be drawn because a span has no valid start time or duration.
      </p>
    );
  }
  return (
    <div className="space-y-2">
      <Unchecked show={response.namesUnchecked} />
      {caption ? <p className="text-xs [overflow-wrap:anywhere]">{caption}</p> : null}
      {layout.spans.length ? (
        <TraceView
          flame={panel.type === 'trace.flamegraph'}
          title={title}
          layout={layout}
          truncated={traceTruncation(response.result)}
        />
      ) : (
        <DashboardQueryEmpty text={panel.empty_text} />
      )}
    </div>
  );
}

/** What a selection's answer picks: the trace, and the request that reads it. */
function pickedFrom(
  query: DashboardQueryDoc,
  pick: TracePickRule,
  request: TelemetryQueryRequest,
  answer: { result: unknown; evalTime?: string | null } | undefined
) {
  const picked = answer ? pickTrace(query, pick, answer.result) : undefined;
  const pickedRequest =
    picked && 'traceId' in picked
      ? traceRequest(
          request,
          picked.traceId,
          outputSubquery(query)?.shift,
          answer?.evalTime ?? undefined
        )
      : undefined;
  return { picked, pickedRequest };
}

function PickedTrace({
  panel,
  title,
  query,
  request,
  scope,
  traceScope,
}: {
  panel: TracePanel & { pick: TracePickRule };
  title: string;
  query: DashboardQueryDoc;
  request: TelemetryQueryRequest;
  scope: DashboardPanelScope;
  traceScope: DashboardPanelScope;
}) {
  // While a read of the trace its answer picked runs, auto refresh leaves the selection alone:
  // a new answer would close that read and cancel it.
  const { read, retry } = useDashboardPanelRead(
    scope,
    request,
    (answer) =>
      pickedFrom(query, panel.pick, request, answer as Parameters<typeof pickedFrom>[3])
        .pickedRequest
  );
  const response = read.data;
  const { picked, pickedRequest } = useMemo(
    () => pickedFrom(query, panel.pick, request, response),
    [panel.pick, query, request, response]
  );
  if (read.isError || (response && !picked) || (picked && 'traceId' in picked && !pickedRequest)) {
    return <DashboardQueryError error={read.error} onRetry={retry} />;
  }
  if (!picked) {
    return <p role="status">Loading…</p>;
  }
  if ('empty' in picked) {
    return (
      <div className="space-y-2">
        <Unchecked show={response?.namesUnchecked} />
        <DashboardQueryEmpty text={panel.empty_text} />
      </div>
    );
  }
  if ('undecided' in picked) {
    return (
      <div className="space-y-2">
        <Unchecked show={response?.namesUnchecked} />
        <div role="status" className="min-w-0 break-words">
          <p className="text-foreground font-medium">Couldn’t select a trace from this result</p>
          <p>
            This panel shows the {panel.pick} trace, but the returned values and saved order don’t
            identify one trace by <code>{picked.field}</code>.
          </p>
        </div>
      </div>
    );
  }
  if (!pickedRequest) {
    return <p role="status">Loading…</p>;
  }
  return (
    <>
      <Unchecked show={response?.namesUnchecked} />
      <TraceRead
        panel={panel}
        title={title}
        request={pickedRequest}
        scope={traceScope}
        caption={`Trace ${picked.traceId} · ${panel.pick} of ${picked.candidates} ${picked.candidates === 1 ? 'row' : 'rows'}`}
      />
    </>
  );
}

export function DashboardTracePanel({
  panel,
  title,
  query,
  request,
  scope,
  traceScope,
}: {
  panel: TracePanel;
  title: string;
  query: DashboardQueryDoc;
  request: TelemetryQueryRequest;
  scope: DashboardPanelScope;
  traceScope: DashboardPanelScope;
}) {
  const { pick } = panel;
  if (query.result === 'raw' && pick) {
    return (
      <PickedTrace
        panel={{ ...panel, pick }}
        title={title}
        query={query}
        request={request}
        scope={scope}
        traceScope={traceScope}
      />
    );
  }
  return <TraceRead panel={panel} title={title} request={request} scope={scope} />;
}
