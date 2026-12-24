import { useState } from 'react';
import { loginServer } from '../loginServer';
import { monitorHref } from 'struct-web-ui/monitors';
import { copyText } from 'struct-web-ui/redesign/copyText';
import { useParams } from 'react-router-dom';
import {
  ServicesContext,
  ServicesList,
  CliQuickstartLink,
  CliSetupButton,
  CliSetupDialog,
  describeMonitorReadFailure,
  describeServiceFailure,
  ServiceView,
  type ServiceSource,
} from 'struct-web-ui/services';
import { serviceExploreLink } from 'struct-web-ui/explore';
import { RangeChart } from './RangeChart';
import { useInventory, useServiceMonitors, useServiceRead, useSentMetrics } from './reads';

const source: ServiceSource = {
  copyText,
  monitorLink: monitorHref,
  useRead: useServiceRead,
  useInventory,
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
  return [
    INSTALL_CLI,
    `struct login --profile local --mode self-hosted --server ${server} --device`,
    'struct --profile local profile show',
    'struct --profile local docs list',
    'struct --profile local observations guide',
  ].join('\n');
}

/** What to hand a coding agent: the same steps, with this server's address. */
function setupPrompt(server: string) {
  return `Set up Struct for our services. Use ${QUICKSTART}.md (or run \`struct --profile local docs list\`). Inspect our codebase, runtime, existing telemetry and deploy templates first, then propose a concrete plan tailored to our stack from what Struct supports and ask me which alert channels we want. Target our Struct server \`${server}\` with CLI 7 (\`${INSTALL_CLI}\`) via \`struct login --profile local --mode self-hosted --server ${server} --device\`, and pass \`--profile local\` to every command, including help and guides: without it, the CLI uses Struct Cloud. Verify \`struct --profile local profile show\` reports that server before making changes. If it does not, sign in under another profile name and pass that name instead. Ensure telemetry arrives, publish targeted Observations on key code paths and confirm they deliver, create and backtest low-noise monitors, and prove alert delivery with a test notification. Keep credentials out of chat and source control. Verify each stage independently and report what remains.`;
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
          commandNote={
            <>
              If <code>profile show</code> does not report {loginServer()}, replace{' '}
              <code>local</code> with another name in every command here, sign-in included.
            </>
          }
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
