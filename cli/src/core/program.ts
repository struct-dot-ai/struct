import { registerDashboardCommands } from '../commands/dashboards.js';
import { registerScrapeEndpointCommands } from '../commands/metric-pulling.js';
import { registerSyntheticMonitorCommands } from '../commands/synthetic-monitors.js';
import coreDocs from '../generated/core-docs.js';
import { type Edition, useEdition } from '../observability/edition.js';
import { createProgram, runProgram } from '../observability/program.js';
import {
  registerDocsCommands,
  registerKeyCommands,
  registerMonitorCommands,
  registerNotificationGroupCommands,
  registerObservationCommands,
  registerTelemetryCommands,
} from '../observability/register.js';
import { registerLoginCommands } from './login.js';
import { registerMemberCommands } from './members.js';
import { callWithKey, resolveKey, serverOrigin } from './session.js';
import { CORE_GROUPS } from './slack-token.js';
import { CORE_TEXT } from './text.js';

const CORE_EDITION: Edition = {
  credential: resolveKey,
  call: callWithKey,
  docs: coreDocs,
  text: CORE_TEXT,
};

useEdition(CORE_EDITION);

const program = createProgram({
  description:
    'Struct: query telemetry, run monitors and Observations, route alerts and manage keys',
  helpAfter: `
Save a key with \`struct login --profile local --mode self-hosted --server <origin>\`.
Select it with --profile local or STRUCT_PROFILE=local.
Offline docs: \`struct docs [topic]\` (\`struct docs list\`, \`struct docs search <query>\`).
Language guides: \`struct telemetry guide [topic]\` (queries & monitors) and \`struct observations guide [topic]\` (SIL).
For product help, visit https://docs.struct.ai.
Run \`struct --version\` (or -V) to print the version.
Exit codes: 0 success, 1 error, 2 usage error, 4 authentication required (auth_required).
Progress goes to stderr and command data to stdout. With --json, the last
stdout line is the result or {"error":{...}}. Prompts are disabled without a
terminal or when STRUCT_PROMPT_DISABLED is set.`,
  // The offline docs need no server; login and logout handle the address themselves.
  offline: new Set(['docs', 'docs list', 'docs search', 'observations guide']),
  checkServer: () => {
    serverOrigin();
  },
});

registerLoginCommands(program);
registerDocsCommands(program);
registerTelemetryCommands(program);
registerMonitorCommands(program);
registerDashboardCommands(program);
registerSyntheticMonitorCommands(program);
registerScrapeEndpointCommands(program);
registerNotificationGroupCommands(program, CORE_GROUPS);
registerKeyCommands(program);
registerMemberCommands(program);
registerObservationCommands(program);

runProgram(program);
