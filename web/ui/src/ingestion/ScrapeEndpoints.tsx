import { useState } from 'react';
import { Link } from 'react-router-dom';
import { StateWord } from '../monitors';
import { outlinedButton } from '../redesign/classes';
import { ConfirmDialog } from '../redesign/ConfirmDialog';
import { MoreMenu, MoreMenuItem } from '../redesign/MoreMenu';
import { EmptyState, ErrorState, LoadingState } from '../redesign/states';
import { SettingsCard } from '../settings/SettingsCard';
import { endpointState, lastScrapeText, type ScrapeEndpoint } from './scrape-facts';
import { useScrape, type ScrapeSource } from './source';

const boxClass = 'border-edge overflow-hidden rounded-[8px] border';

function why(source: ScrapeSource, error: unknown, fallback: string) {
  const { status, message } = source.failure(error);
  if (status === 404) return 'It is not there any more.';
  return (status === 400 ? message : undefined) ?? source.describe(error) ?? fallback;
}

/**
 * The Prometheus and OpenMetrics endpoints Struct scrapes itself, once a minute, each stored as
 * metrics of the service its name gives: a card of Settings' Ingestion tab, listing each one's
 * last scrape, turned on or off and removed here, and added on its own page after a test scrape.
 * Inside a `ScrapeContext`.
 */
export function ScrapeEndpoints() {
  const source = useScrape();
  const { toast } = source;
  const list = source.useEndpoints();
  const presets = source.usePresets();
  const [removing, setRemoving] = useState<ScrapeEndpoint | null>(null);
  const [pending, setPending] = useState(false);
  const [removeError, setRemoveError] = useState<string>();
  const now = Date.now();
  const label = (key: string | null) =>
    presets.data?.find((preset) => preset.key === key)?.label ?? key ?? 'Any Prometheus endpoint';

  const toggle = async (endpoint: ScrapeEndpoint) => {
    const next = !endpoint.enabled;
    try {
      await source.setEnabled(endpoint.id, next);
      toast.success(`${next ? 'Turned on' : 'Turned off'} ${endpoint.name}.`);
    } catch (error) {
      toast.error(
        `Could not turn ${next ? 'on' : 'off'} ${endpoint.name}: ${why(source, error, 'try again')}`
      );
    }
  };

  const remove = async () => {
    if (!removing || pending) return;
    setPending(true);
    setRemoveError(undefined);
    try {
      await source.remove(removing.id);
      toast.success(`Removed ${removing.name}.`);
      setRemoving(null);
    } catch (error) {
      if (source.failure(error).status === 404) {
        setRemoving(null);
      } else {
        setRemoveError(`Could not remove ${removing.name}: ${why(source, error, 'try again')}`);
      }
    } finally {
      setPending(false);
    }
  };

  const data = list.data;
  const atLimit = data !== undefined && data.endpoints.length >= data.maxEndpoints;
  const add = atLimit ? null : (
    <Link to={source.hrefs.add} className={outlinedButton}>
      Add endpoint
    </Link>
  );

  let body;
  if (list.isPending) {
    body = (
      <section className={boxClass}>
        <LoadingState rows={3} label="Loading endpoints" />
      </section>
    );
  } else if (list.isError) {
    body = (
      <section className={boxClass}>
        <ErrorState
          error={list.error}
          size="pane"
          title="Could not load the endpoints"
          detail={source.describe(list.error)}
          onRetry={() => void list.refetch()}
          retrying={list.isFetching}
        />
      </section>
    );
  } else if (data && data.endpoints.length === 0) {
    body = (
      <section className={boxClass}>
        <EmptyState size="pane" title="No scrape endpoints" action={add} />
      </section>
    );
  } else if (data) {
    body = (
      <section aria-label="Scrape endpoints">
        {!data.scraping && data.endpoints.some((endpoint) => endpoint.enabled) ? (
          <p role="status" className="text-ink-mid m-0 pb-2.5 text-[11px]">
            No endpoint was scraped lately: scrapes run where the evaluator runs.
          </p>
        ) : null}
        <div className={boxClass}>
          <table aria-label="Endpoints" className="w-full table-fixed border-collapse text-[12px]">
            <thead>
              <tr className="text-ink-mid text-left text-[11px]">
                <th scope="col" className="py-[9px] pl-4 pr-2 font-normal">
                  Service
                </th>
                <th scope="col" className="hidden px-2 py-[9px] font-normal xl:table-cell">
                  URL
                </th>
                <th
                  scope="col"
                  className="hidden w-[150px] px-2 py-[9px] font-normal lg:table-cell"
                >
                  Preset
                </th>
                <th
                  scope="col"
                  className="hidden w-[110px] px-2 py-[9px] font-normal md:table-cell"
                >
                  Last scrape
                </th>
                <th scope="col" className="w-[150px] px-2 py-[9px] font-normal sm:w-[220px]">
                  State
                </th>
                <th scope="col" className="w-12 py-[9px] pl-2 pr-4">
                  <span className="sr-only">Actions</span>
                </th>
              </tr>
            </thead>
            <tbody>
              {data.endpoints.map((endpoint) => {
                const state = endpointState(endpoint);
                return (
                  <tr key={endpoint.id} className="border-hair border-t">
                    <td className="py-[13px] pl-4 pr-2 align-baseline">
                      <Link
                        to={source.hrefs.service(endpoint.name)}
                        title={`Open the service ${endpoint.name}`}
                        className="text-ink block min-w-0 truncate font-medium hover:underline"
                      >
                        {endpoint.name}
                      </Link>
                      <span
                        title={endpoint.url}
                        className="text-ink-mid block min-w-0 truncate font-mono text-[11px] xl:hidden"
                      >
                        {endpoint.url}
                      </span>
                    </td>
                    <td className="hidden px-2 py-[13px] align-baseline xl:table-cell">
                      <span
                        title={endpoint.url}
                        className="text-ink-sec block min-w-0 truncate font-mono text-[11px]"
                      >
                        {endpoint.url}
                      </span>
                    </td>
                    <td className="text-ink-sec hidden truncate px-2 py-[13px] align-baseline lg:table-cell">
                      {label(endpoint.preset)}
                    </td>
                    <td
                      title={endpoint.lastScrapeAt ?? undefined}
                      className="text-ink hidden whitespace-nowrap px-2 py-[13px] align-baseline tabular-nums md:table-cell"
                    >
                      {lastScrapeText(endpoint, now)}
                    </td>
                    <td className="min-w-0 px-2 py-[13px] align-baseline">
                      <StateWord state={state.look} word={state.word} note={state.note} />
                    </td>
                    <td className="py-[9px] pl-2 pr-4 text-right align-middle">
                      <MoreMenu variant="row" label={`More for ${endpoint.name}`}>
                        <MoreMenuItem onSelect={() => void toggle(endpoint)}>
                          {endpoint.enabled ? 'Turn off' : 'Turn on'}
                        </MoreMenuItem>
                        <MoreMenuItem
                          destructive
                          onSelect={() => {
                            setRemoveError(undefined);
                            setRemoving(endpoint);
                          }}
                        >
                          Remove
                        </MoreMenuItem>
                      </MoreMenu>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </section>
    );
  }

  return (
    <SettingsCard
      title="Scrape endpoints"
      description={`Struct scrapes each endpoint every ${data ? Math.round(data.scrapeIntervalSeconds) : 60} seconds and stores what it reads as metrics, with the scrape's own up, under a service named for the endpoint.`}
      action={add}
    >
      {body}
      <ConfirmDialog
        open={removing !== null}
        onOpenChange={(open) => {
          if (!open && !pending) setRemoving(null);
        }}
        title="Remove this endpoint"
        subject={removing?.name}
        facts={[
          { label: 'Stops', value: 'Its scrapes, and deletes its stored sign-in' },
          { label: 'Kept', value: 'The metrics it already stored, until they expire' },
        ]}
        confirmLabel="Remove endpoint"
        destructive
        onConfirm={() => void remove()}
        pending={pending}
        error={removeError}
      />
    </SettingsCard>
  );
}
