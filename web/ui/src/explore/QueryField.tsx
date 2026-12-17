import { useId, useState, type ReactNode } from 'react';
import { skipToken, useQuery } from '@tanstack/react-query';
import { oneShot } from './components/useExploreTraceDetail';
import { focusRing, outlinedButton } from '../redesign/classes';
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from '../redesign/select';
import { Textarea } from '../redesign/textarea';
import {
  combineFilter,
  splitFilter,
  type BuilderDocument,
  type ExploreSignal,
} from '../telemetry/explore-document';
import { describeExploreFailure } from '../telemetry/explore-results';
import { cn } from '../cn';
import { TAB_NOUN } from './explore-tabs';
import { builderDocument, isMac } from './query-input';
import { RefusalNotice } from './RefusalNotice';
import { SavedMenu } from './saved/SavedMenu';
import type { ExploreDraft } from './useExploreDraft';

/** The service list covers services seen in the last seven days, whatever the query's range. */
const SERVICES_LOOKBACK_SECONDS = 7 * 86_400;
const ALL_SERVICES = '__all__';
/** What the service list says under its choices: it may be partial or missing services. */
function servicesNote(loading: boolean, truncated: boolean): string {
  if (loading) {
    return 'Loading services…';
  }
  return truncated
    ? 'This list is partial. Name another service in the filter.'
    : 'This list may be missing services.';
}

/** The services seen with a signal, read once when a picker first opens. */
function useServices(draft: ExploreDraft, opened: boolean) {
  return useQuery({
    queryKey: ['explore-services', draft.instanceId],
    queryFn: opened
      ? ({ signal }) =>
          draft.readWorkspace(signal, (options, api) =>
            api.listTelemetryServices({ since_seconds: SERVICES_LOOKBACK_SECONDS }, options)
          )
      : skipToken,
    select: (response) => ({
      logs: response.services.filter((s) => s.logs != null).map((s) => s.serviceName),
      traces: response.services.filter((s) => s.traces != null).map((s) => s.serviceName),
      truncated: response.truncated,
    }),
    ...oneShot,
  });
}

/**
 * The service picker and the filter of a Logs or Traces draft. Picking a service runs the draft;
 * typing in the filter waits for Run query or Enter. The picker writes `service.name = '<name>'`
 * in front of the filter and reads that shape back; any other filter stays as written.
 */
export function FilterField({ draft, signal }: { draft: ExploreDraft; signal: ExploreSignal }) {
  const [opened, setOpened] = useState(false);
  const services = useServices(draft, opened);
  const builder = builderDocument(draft);
  if (!builder) {
    return null;
  }
  const [query] = builder.queries;
  const parts = splitFilter(typeof query.filter === 'string' ? query.filter : '');
  const withFilter = (filter: string): BuilderDocument => ({
    ...builder,
    queries: [{ ...query, filter: filter || undefined }],
  });
  const listed = services.data?.[signal] ?? [];
  const choices =
    parts.service !== null && !listed.includes(parts.service) ? [parts.service, ...listed] : listed;
  const value = (service: string) => `service:${service}`;
  return (
    <>
      <Select
        value={parts.service === null ? ALL_SERVICES : value(parts.service)}
        onValueChange={(next) =>
          draft.pick(
            withFilter(
              combineFilter(
                next === ALL_SERVICES ? null : next.slice('service:'.length),
                parts.filter
              )
            )
          )
        }
        onOpenChange={(open) => {
          if (open) {
            setOpened(true);
          }
        }}
      >
        <SelectTrigger
          size="sm"
          aria-label="Service"
          className="h-8 w-full flex-none text-[12px] sm:w-48"
        >
          <SelectValue placeholder="All services" />
        </SelectTrigger>
        <SelectContent>
          <SelectItem value={ALL_SERVICES}>All services</SelectItem>
          {choices.map((choice) => (
            <SelectItem key={value(choice)} value={value(choice)}>
              {choice === '' ? '(no service name)' : choice}
            </SelectItem>
          ))}
          <p role="status" className="text-ink-mid px-2 pb-1 pt-1.5 text-[11px]">
            {servicesNote(services.isLoading, services.data?.truncated === true)}
          </p>
        </SelectContent>
      </Select>
      {services.error ? (
        <RefusalNotice
          key={services.errorUpdatedAt}
          subject="The service list couldn't load."
          failure={describeExploreFailure(services.error)}
          failedAt={services.errorUpdatedAt}
          onRetry={() => void services.refetch()}
          className="basis-full"
        />
      ) : null}
      <input
        type="text"
        aria-label="Filter"
        value={parts.filter}
        spellCheck={false}
        autoComplete="off"
        onChange={(event) =>
          draft.change(withFilter(combineFilter(parts.service, event.target.value)))
        }
        onKeyDown={(event) => {
          // Plain Enter runs; a modified Enter that is not this platform's shortcut does nothing.
          const modified = event.ctrlKey || event.metaKey || event.altKey || event.shiftKey;
          if (event.key === 'Enter' && !event.nativeEvent.isComposing && !modified) {
            event.preventDefault();
            draft.run();
          }
        }}
        className={cn(
          'border-edge-control bg-sheet text-ink h-8 min-w-0 flex-1 rounded-[6px] border px-2.5 font-mono text-[16px] md:text-[12px]',
          focusRing
        )}
      />
    </>
  );
}

/** The StructQL switch: on, the field is the document; locked on when no builder can show it. */
function StructqlSwitch({ draft }: { draft: ExploreDraft }) {
  const locked = !draft.shows;
  return (
    <button
      type="button"
      aria-pressed={draft.structql}
      aria-disabled={locked}
      title={locked ? 'The builder can’t show this query' : 'Show the query as StructQL'}
      onClick={() => {
        if (!locked) {
          draft.setStructql(!draft.structql);
        }
      }}
      className={cn(
        'inline-flex h-8 flex-none cursor-pointer items-center rounded-[6px] border px-2.5 font-mono text-[11px] transition-colors',
        draft.structql
          ? 'border-edge-strong bg-fill-selected text-ink'
          : 'border-edge text-ink-mid hover:bg-fill-hover hover:text-ink bg-transparent',
        locked && 'cursor-default',
        focusRing
      )}
    >
      StructQL
    </button>
  );
}

/** Run query, lit while the draft differs from what last ran. */
export function RunButton({ draft }: { draft: ExploreDraft }) {
  const mac = isMac();
  const lit = draft.changed && draft.runnable;
  return (
    <button
      type="button"
      disabled={!draft.document || draft.retryIn > 0 || !draft.runnable}
      aria-keyshortcuts={mac ? 'Meta+Enter' : 'Control+Enter'}
      onClick={draft.run}
      className={cn(
        outlinedButton,
        'gap-2',
        lit && 'border-ink bg-ink text-on-ink hover:bg-ink/90 hover:text-on-ink'
      )}
    >
      Run query
      <kbd aria-hidden className="font-sans text-[10px] font-medium opacity-70">
        {mac ? '⌘↵' : 'Ctrl↵'}
      </kbd>
    </button>
  );
}

/**
 * The line under a field whose builder can't show the draft: why, and a new query for the tab.
 * Replacing an edited draft asks first.
 */
function LockedLine({ draft }: { draft: ExploreDraft }) {
  const [confirming, setConfirming] = useState(false);
  if (draft.shows || !draft.document || draft.problem) {
    return null;
  }
  const noun = TAB_NOUN[draft.tab];
  const start = () => {
    setConfirming(false);
    draft.startNew();
  };
  return (
    <div
      role="status"
      className="text-ink-mid flex flex-wrap items-center gap-x-3 gap-y-1.5 text-[12px]"
    >
      <span>The builder can’t show this query.</span>
      {confirming ? (
        <>
          <span className="text-ink">Replace the edited draft with a new {noun} query?</span>
          <button
            type="button"
            className={outlinedButton}
            disabled={draft.tab !== 'metrics' && draft.retryIn > 0}
            onClick={start}
          >
            Replace draft
          </button>
          <button type="button" className={outlinedButton} onClick={() => setConfirming(false)}>
            Keep draft
          </button>
        </>
      ) : (
        <button
          type="button"
          disabled={draft.tab !== 'metrics' && draft.retryIn > 0}
          onClick={() => (draft.edited ? setConfirming(true) : start())}
          className={cn(
            'text-ink cursor-pointer border-0 bg-transparent p-0 text-[12px] underline underline-offset-2 disabled:opacity-50',
            focusRing
          )}
        >
          Start a new {noun} query
        </button>
      )}
    </div>
  );
}

/**
 * A tab's query field: what picks the rows on the left (`lead`: Logs or Patterns,
 * Traces or Spans), the builder's controls (`children`) or, with StructQL on, the document, then
 * the StructQL switch and Run query. A link that is not a document says why on the line below.
 */
export function QueryField({
  draft,
  lead,
  children,
}: {
  draft: ExploreDraft;
  lead?: ReactNode;
  children?: ReactNode;
}) {
  const editorId = useId();
  return (
    <div className="flex flex-col gap-2.5">
      <div className="flex flex-wrap items-start gap-2">
        {lead}
        {draft.structql ? (
          <div className="min-w-0 flex-1 basis-[320px]">
            <label htmlFor={editorId} className="sr-only">
              StructQL document (JSON)
            </label>
            <Textarea
              id={editorId}
              value={draft.text}
              spellCheck={false}
              onChange={(event) => draft.edit(event.target.value)}
              className="field-sizing-fixed bg-sheet h-48 resize-y font-mono text-[16px] md:text-[12px]"
            />
          </div>
        ) : (
          <div className="flex min-w-0 flex-1 basis-[320px] flex-wrap items-center gap-2">
            {children}
          </div>
        )}
        <SavedMenu draft={draft} />
        <StructqlSwitch draft={draft} />
        <RunButton draft={draft} />
      </div>
      <LockedLine draft={draft} />
      {draft.problem ? (
        <p role="alert" className="text-status m-0 text-[12px]">
          {draft.problem}
        </p>
      ) : null}
      {draft.blocked && !draft.structql ? (
        <p className="text-ink-mid m-0 text-[12px]">{draft.blocked}</p>
      ) : null}
      {!draft.current && draft.runnable && !draft.problem ? (
        <p role="status" className="text-ink-mid m-0 text-[12px]">
          Choose Run query to read {TAB_NOUN[draft.tab]}.
        </p>
      ) : null}
    </div>
  );
}
