import type { ReactNode } from 'react';
import { cn } from '../cn';
import { outlinedButton, raisedSurface } from '../redesign/classes';
import { copyText } from '../redesign/copyText';
import { Popover, PopoverContent, PopoverTrigger } from '../redesign/popover';
import { agentPrompt } from './listFilters';
import { useObservations } from './source';
import type { CodePick } from './listFilters';

/** Naming the server in every command makes the CLI refuse a profile saved for another one. */
function selfHostedCli(server: string) {
  return `struct --profile local --mode self-hosted --server ${server}`;
}

function cliSteps(cli: string) {
  return [
    `${cli} observations guide`,
    `${cli} observations draft --file draft.json --document observations.json`,
    `${cli} observations preview <draft-id> --for 5m`,
    `${cli} observations publish <draft-id>`,
  ].join('\n');
}

/** What an agent must know first: a command that names no profile goes to Struct Cloud. */
function agentTarget(server: string) {
  return `Target our Struct server \`${server}\` with CLI 7 and pass \`--profile local\` to every command, including help and guides: without it, the CLI uses Struct Cloud. Verify \`struct --profile local profile show\` reports that server before making changes. If it does not, sign in under another profile name with \`struct login --profile <name> --mode self-hosted --server ${server} --device\` and pass that name instead.`;
}

function Way({ title, text, code }: { title: string; text?: ReactNode; code: string }) {
  return (
    <div className="border-hair mt-3.5 border-t pt-3.5">
      <div className="flex items-center justify-between gap-3">
        <span className="min-w-0">
          <span className="text-ink block font-medium">{title}</span>
          {text ? <span className="text-ink-mid mt-0.5 block text-[11px]">{text}</span> : null}
        </span>
        <button
          type="button"
          className={cn(outlinedButton, 'h-7 px-2.5')}
          onClick={() => void copyText(code)}
        >
          Copy
          <span className="sr-only"> {title === 'The CLI' ? 'the commands' : 'the prompt'}</span>
        </button>
      </div>
      <pre className="border-hair bg-fill-code text-ink mt-2 select-all whitespace-pre-wrap break-words rounded-[6px] border px-2.5 py-2 font-mono text-[11px] leading-[17px]">
        {code}
      </pre>
    </div>
  );
}

/**
 * Add observation: one panel with an agent prompt filled from picks and fixed CLI steps. An
 * observation is drafted, previewed on live traffic, then published; nothing here writes.
 */
export function AddObservationPanel({
  services,
  code,
}: {
  services: readonly string[];
  code: CodePick | null;
}) {
  const { useAddSetup } = useObservations();
  const setup = useAddSetup();
  if (!setup) return null;
  const prompt = agentPrompt(services, code);

  return (
    <Popover>
      <PopoverTrigger className={outlinedButton}>Add observation</PopoverTrigger>
      <PopoverContent
        align="end"
        aria-label="Add an observation"
        className={cn(
          raisedSurface,
          'max-h-[var(--radix-popover-content-available-height)] w-[460px] max-w-[calc(100vw-48px)] overflow-y-auto rounded-[8px] px-[18px] pb-[18px] pt-4 text-[12px]'
        )}
      >
        <div className="text-ink text-[13px] font-semibold">Add an observation</div>
        <div className="text-ink-mid mt-1 text-[11px]">
          It is drafted, previewed on live traffic, then published. Your code does not change.
        </div>
        <Way
          title="Your coding agent"
          text={
            setup === 'connected'
              ? 'With Struct connected to it. Paste this and finish the sentence.'
              : 'Use an agent with access to the signed-in Struct CLI. Paste this and finish the sentence.'
          }
          code={setup === 'connected' ? prompt : `${agentTarget(setup.server)} ${prompt}`}
        />
        <Way
          title="The CLI"
          text={
            setup === 'connected' ? undefined : (
              <>
                {`Use CLI 7. If needed, sign in first with a key that can publish observations: struct login --profile local --mode self-hosted --server ${setup.server}`}
                <span className="mt-1 block">
                  If the CLI reports a conflict, <code>local</code> is taken. Use another name in
                  every command, sign-in included.
                </span>
              </>
            )
          }
          code={cliSteps(setup === 'connected' ? 'struct' : selfHostedCli(setup.server))}
        />
      </PopoverContent>
    </Popover>
  );
}
