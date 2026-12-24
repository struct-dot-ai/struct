import { useEffect, type ReactNode } from 'react';
import { Check, Copy, ExternalLink, Terminal } from 'lucide-react';
import { cn } from '../cn';
import { outlinedButton } from '../redesign/classes';
import { useClipboardFeedback } from '../redesign/useClipboardFeedback';
import { Button } from '../redesign/button';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '../redesign/dialog';

/** How every command for a self-hosted server starts. The CLI refuses it if `local` is taken. */
export function selfHostedCli(server: string) {
  return `struct --profile local --mode self-hosted --server ${server}`;
}

/** The same rule for a coding agent, which also runs commands that no page lists. */
export function selfHostedCliPrompt(server: string) {
  return `Start every Struct command, including sign-in (\`login --device\`), help and guides, with \`${selfHostedCli(server)}\`: without it, the CLI uses Struct Cloud. If the CLI reports a conflict, \`local\` is taken: use another name in every command.`;
}

/** What to do after that refusal. */
export function CliConflictNote() {
  return (
    <>
      If the CLI reports a conflict, <code>local</code> is taken. Use another name in every command,
      sign-in included.
    </>
  );
}

export function CliSetupButton({ onClick }: { onClick: () => void }) {
  return (
    <button type="button" className={cn(outlinedButton, 'h-7 px-3')} onClick={onClick}>
      Set up with CLI
    </button>
  );
}

/** The footer link to the guide the prompt and commands follow. */
export function CliQuickstartLink({ href }: { href: string }) {
  return (
    <div className="flex flex-wrap items-center gap-4 text-[12px]">
      <a
        href={href}
        target="_blank"
        rel="noopener noreferrer"
        className="text-ink-mid hover:text-ink inline-flex items-center gap-1 underline-offset-2 hover:underline"
      >
        Quickstart docs
        <ExternalLink className="size-3" aria-hidden />
      </a>
    </div>
  );
}

export function CliSetupDialog({
  open,
  onOpenChange,
  setupPrompt,
  cliCommands,
  commandNote,
  alert,
  promptStatus,
  commandStatus,
  links,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  setupPrompt: string | null;
  cliCommands: string | null;
  commandNote?: ReactNode;
  alert?: ReactNode;
  promptStatus?: ReactNode;
  commandStatus?: ReactNode;
  links?: ReactNode;
}) {
  const { copiedKey, copy, reset } = useClipboardFeedback();
  useEffect(() => {
    if (!open) {
      reset();
    }
  }, [open, reset]);
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="bg-sheet border-edge text-ink max-h-[85dvh] max-w-[600px] gap-5 overflow-y-auto p-6">
        <DialogHeader className="space-y-1.5 text-left">
          <div className="flex items-center gap-2">
            <Terminal className="text-ink-mid size-4 shrink-0" aria-hidden />
            <DialogTitle className="text-ink text-[16px] font-medium leading-6">
              Set up telemetry with the Struct CLI
            </DialogTitle>
          </div>
          <DialogDescription className="text-ink-mid text-[13px] leading-5">
            Hand the prompt below to your coding agent, or run the Struct CLI in your terminal to
            instrument services, publish Observations, and create monitors.
          </DialogDescription>
        </DialogHeader>

        {alert}
        <div className="flex min-w-0 flex-col gap-4">
          <section aria-labelledby="cli-modal-agent-prompt" className="flex min-w-0 flex-col gap-2">
            <div className="flex items-center justify-between gap-2">
              <h3 id="cli-modal-agent-prompt" className="text-ink m-0 text-[12px] font-medium">
                Paste into your coding agent
              </h3>
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={!setupPrompt}
                onClick={() => copy('prompt', setupPrompt, 'Setup prompt')}
              >
                {copiedKey === 'prompt' ? (
                  <Check className="mr-1.5 size-3.5" aria-hidden />
                ) : (
                  <Copy className="mr-1.5 size-3.5" aria-hidden />
                )}
                {copiedKey === 'prompt' ? 'Copied' : 'Copy prompt'}
              </Button>
            </div>
            {setupPrompt ? (
              <pre className="bg-shell border-edge text-ink-mid m-0 max-h-[140px] overflow-y-auto whitespace-pre-wrap break-words rounded-[6px] border p-3 font-mono text-[11px] leading-relaxed">
                {setupPrompt}
              </pre>
            ) : (
              promptStatus
            )}
          </section>

          <section aria-labelledby="cli-modal-commands" className="flex min-w-0 flex-col gap-2">
            <div className="flex items-center justify-between gap-2">
              <h3 id="cli-modal-commands" className="text-ink m-0 text-[12px] font-medium">
                Or run the CLI directly
              </h3>
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={!cliCommands}
                onClick={() => copy('commands', cliCommands, 'CLI commands')}
              >
                {copiedKey === 'commands' ? (
                  <Check className="mr-1.5 size-3.5" aria-hidden />
                ) : (
                  <Copy className="mr-1.5 size-3.5" aria-hidden />
                )}
                {copiedKey === 'commands' ? 'Copied' : 'Copy commands'}
              </Button>
            </div>
            {commandNote ? <p className="text-ink-mid m-0 text-[12px]">{commandNote}</p> : null}
            {cliCommands ? (
              <pre className="bg-shell border-edge text-ink m-0 whitespace-pre-wrap break-words rounded-[6px] border p-3 font-mono text-[12px] leading-relaxed">
                <code>{cliCommands}</code>
              </pre>
            ) : (
              commandStatus
            )}
          </section>
        </div>

        <DialogFooter className="border-edge flex flex-wrap items-center justify-between gap-3 border-t pt-4 sm:justify-between">
          {links ?? <span />}
          <Button type="button" size="sm" onClick={() => onOpenChange(false)}>
            Done
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
