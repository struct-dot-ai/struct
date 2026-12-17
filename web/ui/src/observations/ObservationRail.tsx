import type { ReactNode } from 'react';
import { InfoMark } from '../redesign/InfoMark';
import { ErrorState, LoadingState } from '../redesign/states';
import { describeDefinition } from './describeDefinition';
import { utcText } from './observationDetail';
import type {
  ObservationDefinitionContent,
  ObservationVerificationItem,
  ObservationVersion,
} from './source';

const number = new Intl.NumberFormat('en-US');
const count = (value?: number) => (value == null ? '–' : number.format(value));
const sectionTitle = 'text-ink m-0 mb-2 text-[11px] font-semibold';
const row = 'grid grid-cols-[110px_minmax(0,1fr)] gap-3 py-[5px] text-[12px]';
const doesRow = 'grid grid-cols-[70px_minmax(0,1fr)] gap-3 py-[5px] text-[12px]';

export type RailDefinition =
  | { state: 'pending' }
  | { state: 'error'; message: string; onRetry?: () => void; retrying?: boolean }
  | { state: 'ready'; definition: ObservationDefinitionContent['definition'] | null };

function Fact({
  label,
  children,
  narrow = false,
}: {
  label: ReactNode;
  children: ReactNode;
  narrow?: boolean;
}) {
  return (
    <div className={narrow ? doesRow : row}>
      <dt className="text-ink-mid flex items-center gap-1">{label}</dt>
      <dd className="text-ink-sec wrap-anywhere m-0 tabular-nums">{children}</dd>
    </div>
  );
}

function WhatItDoes({ definition }: { definition: RailDefinition }) {
  if (definition.state === 'pending') {
    return <LoadingState size="panel" rows={3} label="Loading what it does" />;
  }
  if (definition.state === 'error') {
    return (
      <ErrorState
        size="panel"
        error={true}
        title={definition.message}
        onRetry={definition.onRetry}
        retrying={definition.retrying}
      />
    );
  }
  if (!definition.definition) {
    return <p className="text-ink-mid m-0 text-[12px]">No versions are offered.</p>;
  }
  return (
    <dl className="m-0">
      {describeDefinition(definition.definition).map(([label, lines]) => (
        <Fact key={label} label={label} narrow>
          {lines.map((line) => (
            <span key={line} className="block">
              {line}
            </span>
          ))}
        </Fact>
      ))}
    </dl>
  );
}

/**
 * The rail beside one observation's page, "About this observation": what it does,
 * its facts over the last day, the metrics seen, and its versions when it has more than one.
 */
export function ObservationRail({
  definition,
  item,
  measured,
  revision,
  versions,
  truncated,
  addedBy,
}: {
  definition: RailDefinition;
  item?: ObservationVerificationItem;
  measured: boolean;
  revision?: number | null;
  versions: readonly ObservationVersion[];
  truncated: boolean;
  /** Who published it first, as History names them. */
  addedBy?: string;
}) {
  const live = versions[0]?.definitionId;
  const metrics = item?.metricsSeen?.length ? item.metricsSeen.join(', ') : 'None seen';
  return (
    <aside aria-label="About this observation" className="grid content-start gap-6">
      <section>
        <h2 className={sectionTitle}>What it does</h2>
        <WhatItDoes definition={definition} />
      </section>
      <dl className="m-0">
        <Fact label="Events · 24 h">{measured ? count(item?.logCount) : '–'}</Fact>
        <Fact label="Spans · 24 h">{measured ? count(item?.traceCount) : '–'}</Fact>
        <Fact label="Last">{measured ? utcText(item?.lastSeenAt) : '–'}</Fact>
        <Fact label="Version">
          <span className="text-ink font-mono text-[11px]">{live ?? '–'}</span>
        </Fact>
        <Fact label="Revision">{revision ?? '–'}</Fact>
        <Fact label="Added by">{addedBy ?? '–'}</Fact>
        {measured ? (
          <Fact
            label={
              <>
                Metrics seen · 24 h
                {truncated ? (
                  <InfoMark label="Not every metric was checked">
                    Some metrics or reports from the SDK weren’t checked.
                  </InfoMark>
                ) : null}
              </>
            }
          >
            <span className={item?.metricsSeen?.length ? 'font-mono text-[11px]' : undefined}>
              {metrics}
            </span>
          </Fact>
        ) : null}
      </dl>
      {versions.length > 1 ? (
        <section>
          <h2 className={`${sectionTitle} flex items-center gap-1.5`}>
            Versions
            <InfoMark label="How a version is chosen">
              A process installs the first version that fits the code it is running
            </InfoMark>
          </h2>
          <ol className="m-0 list-none p-0">
            {versions.map((version, index) => (
              <li
                key={version.definitionId}
                className="grid grid-cols-[16px_minmax(0,1fr)] gap-2 py-[5px] text-[12px]"
              >
                <span className="text-ink-mid tabular-nums">{index + 1}</span>
                <span className="grid gap-0.5">
                  <span className="flex flex-wrap items-baseline gap-2">
                    <span
                      className={`text-ink break-all font-mono text-[11px] ${index === 0 ? 'font-medium' : ''}`}
                    >
                      {version.definitionId}
                    </span>
                    {index === 0 ? (
                      <span className="text-ink-mid text-[11px]">first choice</span>
                    ) : null}
                  </span>
                  {version.description ? (
                    <span className="text-ink-mid wrap-anywhere">{version.description}</span>
                  ) : null}
                </span>
              </li>
            ))}
          </ol>
        </section>
      ) : null}
    </aside>
  );
}
