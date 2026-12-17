import { toast } from 'sonner';
import { ExploreSpanDetail } from '../components/ExploreSpanDetail';
import type { LaidOutSpan } from '../../traces/trace-layout';
import type { ExploreRead } from '../source';
import { isExploreRange, type BuilderDocument } from '../../telemetry/explore-document';

/**
 * A selected span's attributes, events and logs (`ExploreSpanDetail`), read over the trace read's
 * window. Every trace view of the Traces tab shows them: the panel's and a raw row's. None while
 * the trace has no fixed window.
 */
export function spanDetailOf({
  scope,
  traceId,
  traceWindow,
  readWorkspace,
  holdIn,
  active = true,
  tab,
  onTab,
  onShowSpanLogs,
}: {
  /** The opened trace's cache key: its run, page and key. */
  scope: readonly unknown[];
  traceId: string;
  traceWindow: unknown;
  readWorkspace: ExploreRead;
  holdIn: number;
  /** Whether the Traces tab is the open one: a hidden tab starts no read. */
  active?: boolean;
  /** The details' tab, when the caller keeps it (`ExploreSpanDetail`). */
  tab?: string;
  onTab?: (tab: string) => void;
  onShowSpanLogs: (next: BuilderDocument) => void;
}) {
  return isExploreRange(traceWindow)
    ? (span: LaidOutSpan) => (
        <ExploreSpanDetail
          scope={scope}
          traceId={traceId}
          span={span}
          window={traceWindow}
          readWorkspace={readWorkspace}
          holdIn={holdIn}
          active={active}
          tab={tab}
          onTab={onTab}
          onShowSpanLogs={(next) => {
            onShowSpanLogs(next);
            toast.success('Prepared a draft for the logs in this span. Run it to read them.');
          }}
        />
      )
    : undefined;
}
