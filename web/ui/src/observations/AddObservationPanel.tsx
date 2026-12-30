import type { ReactNode } from 'react';
import { cn } from '../cn';
import { outlinedButton, raisedSurface } from '../redesign/classes';
import { copyText } from '../redesign/copyText';
import { Popover, PopoverContent, PopoverTrigger } from '../redesign/popover';
import { CliConflictNote, selfHostedCli, selfHostedCliPrompt } from '../services/CliSetup';
import { agentPrompt } from './listFilters';
import { useObservations } from './source';
import type { CodePick } from './listFilters';

function cliSteps(cli: string) {
  return [
    `${cli} observations guide`,
    `${cli} observations draft --file draft.json --document observations.json`,
    `${cli} observations preview <draft-id> --for 5m`,
    `${cli} observations publish <draft-id>`,
  ].join('\n');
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
          code={
            setup === 'connected'
              ? prompt
              : `Use CLI 7. ${selfHostedCliPrompt(setup.server)} ${prompt}`
          }
        />
        <Way
          title="The CLI"
          text={
            setup === 'connected' ? undefined : (
              <>
                {`Use CLI 7. If needed, sign in first with a key that can publish observations: ${selfHostedCli(setup.server)} login`}
                <span className="mt-1 block">
                  <CliConflictNote />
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
