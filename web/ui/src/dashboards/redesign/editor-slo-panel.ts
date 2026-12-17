import type { SloPanel } from '../dashboard-v1';
import type { SloSummary } from '../models';

/** The longest panel title a dashboard keeps (the dashboard document's `title`). */
const TITLE_MAX = 160;
const SERVICE_TITLE = ' SLOs';

/** One way an SLO panel can be made: a service's SLOs, or one SLO. */
export type SloPanelChoice = {
  key: string;
  label: string;
  sub: string;
  /** The name the panel gets unless one is typed. */
  title: string;
  panel: SloPanel;
};

/**
 * "Shows": "Every SLO of <service>" for each service with an SLO, by name, then each
 * SLO by name with its service beside it.
 */
export function sloPanelChoices(
  slos: ReadonlyArray<Pick<SloSummary, 'id' | 'name' | 'service'>>
): SloPanelChoice[] {
  const services = [...new Set(slos.map((slo) => slo.service))].sort((a, b) => a.localeCompare(b));
  const byName = [...slos].sort((a, b) => a.name.localeCompare(b.name));
  return [
    ...services.map((service) => ({
      key: `service:${service}`,
      label: `Every SLO of ${service}`,
      sub: '',
      // A service name may be longer than a title can be: only the title is cut, never the service.
      title: `${service.slice(0, TITLE_MAX - SERVICE_TITLE.length)}${SERVICE_TITLE}`,
      panel: { type: 'slo', service } satisfies SloPanel,
    })),
    ...byName.map((slo) => ({
      key: `slo:${slo.id}`,
      label: slo.name,
      sub: slo.service,
      title: slo.name,
      panel: { type: 'slo', slo: slo.id } satisfies SloPanel,
    })),
  ];
}
