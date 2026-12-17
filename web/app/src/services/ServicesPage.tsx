import { useState } from 'react';
import { loginServer } from '../loginServer';
import { monitorHref } from 'struct-web-ui/monitors';
import { copyText } from 'struct-web-ui/redesign/copyText';
import { useParams } from 'react-router-dom';
import {
  ServicesContext,
  ServicesList,
  CliSetupButton,
  CliSetupDialog,
  ServiceView,
  type ServiceSource,
} from 'struct-web-ui/services';
import { serviceExploreLink } from 'struct-web-ui/explore';
import { RangeChart } from './RangeChart';
import { useInventory, useServiceMonitors, useServiceRead, useSentMetrics } from './reads';

function message(error: unknown) {
  return error instanceof Error ? error.message : '';
}
const source: ServiceSource = {
  copyText,
  monitorLink: monitorHref,
  useRead: useServiceRead,
  useInventory,
  useMonitors: useServiceMonitors,
  useSentMetrics,
  RangeChart,
  describeFailure: message,
  describeMonitorFailure: message,
  exploreLink: serviceExploreLink,
  monitorsLink: (service: string) => `/monitors?${new URLSearchParams({ q: service })}`,
};
export function ServicesPage() {
  const [setup, setSetup] = useState(false);
  return (
    <ServicesContext value={source}>
      <ServicesList setup={<CliSetupButton onClick={() => setSetup(true)} />} />
      {setup ? (
        <CliSetupDialog
          open
          onOpenChange={setSetup}
          setupPrompt="Set up Struct for our services. Use the installed Struct CLI and its offline guides (struct docs list). Identify the right SDK, show me the changes and ask before sending telemetry. Never put a key in chat or source code."
          cliCommands={`struct docs list\nstruct login --server ${loginServer()}\nstruct docs search telemetry\nstruct observations guide`}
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
