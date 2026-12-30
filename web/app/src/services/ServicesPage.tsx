import { useState } from 'react';
import { loginServer } from '../loginServer';
import { monitorHref } from 'struct-web-ui/monitors';
import { copyText } from 'struct-web-ui/redesign/copyText';
import { useParams } from 'react-router-dom';
import {
  ServicesContext,
  ServicesList,
  CliConflictNote,
  CliQuickstartLink,
  CliSetupButton,
  CliSetupDialog,
  describeMonitorReadFailure,
  describeServiceFailure,
  selfHostedCli,
  selfHostedCliPrompt,
  ServiceView,
  type ServiceSource,
} from 'struct-web-ui/services';
import { serviceExploreLink } from 'struct-web-ui/explore';
import { RangeChart } from './RangeChart';
import {
  useInventory,
  useServiceMonitors,
  useServiceRead,
  useServiceSignals,
  useSentMetrics,
} from './reads';

const source: ServiceSource = {
  copyText,
  monitorLink: monitorHref,
  useRead: useServiceRead,
  useInventory,
  useSignals: useServiceSignals,
  useMonitors: useServiceMonitors,
  useSentMetrics,
  RangeChart,
  describeFailure: describeServiceFailure,
  describeMonitorFailure: describeMonitorReadFailure,
  exploreLink: serviceExploreLink,
  monitorsLink: (service: string) => `/monitors?${new URLSearchParams({ q: service })}`,
};
const QUICKSTART = 'https://docs.struct.ai/self-hosting/quick-start';
/** These steps need CLI 7. Naming the major keeps a server installing the CLI that fits it. */
const INSTALL_CLI = 'npm install -g @struct-ai/cli@7';

/** The commands that install the CLI and save this server under the `local` profile. */
function cliCommands(server: string) {
  const cli = selfHostedCli(server);
  return [
    INSTALL_CLI,
    `${cli} login --device`,
    `${cli} docs list`,
    `${cli} observations guide`,
  ].join('\n');
}

/** What to hand a coding agent: the same steps, with this server's address. */
function setupPrompt(server: string) {
  return `Set up Struct for our services with CLI 7 (\`${INSTALL_CLI}\`). ${selfHostedCliPrompt(server)} Use ${QUICKSTART}.md or the CLI's \`docs list\`. Inspect our codebase, runtime, existing telemetry and deploy templates first, then propose a concrete plan tailored to our stack from what Struct supports and ask me which alert channels we want. Ensure telemetry arrives, publish targeted Observations on key code paths and confirm they deliver, create and backtest low-noise monitors, and prove alert delivery with a test notification. Keep credentials out of chat and source control. Verify each stage independently and report what remains.`;
}

export function ServicesPage() {
  const [setup, setSetup] = useState(false);
  return (
    <ServicesContext value={source}>
      <ServicesList setup={<CliSetupButton onClick={() => setSetup(true)} />} />
      {setup ? (
        <CliSetupDialog
          open
          onOpenChange={setSetup}
          setupPrompt={setupPrompt(loginServer())}
          cliCommands={cliCommands(loginServer())}
          commandNote={<CliConflictNote />}
          links={<CliQuickstartLink href={QUICKSTART} />}
        />
      ) : null}
    </ServicesContext>
  );
}
export function ServicePage() {
  const { serviceName = '' } = useParams();
  return (
    <ServicesContext value={source}>
      <ServiceView key={serviceName} service={serviceName} />
    </ServicesContext>
  );
}
