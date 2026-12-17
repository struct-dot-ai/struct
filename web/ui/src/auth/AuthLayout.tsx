import { type ReactNode } from 'react';
import AuthObservabilityShowcase from './AuthObservabilityShowcase';
import { StructWordmark } from './StructLogo';
import { useWideLayout } from './useWideLayout';

/**
 * The sign-in pages' frame, as Struct Cloud's: the headline and the observability showcase on the
 * left from 1024 px wide, the form centred on the right.
 */
export function AuthLayout({ children }: { children: ReactNode }) {
  // The panel is hidden below lg; mounting the showcase only when wide keeps its animation
  // loop off narrow screens and replays it from the start when the window widens.
  const wide = useWideLayout();
  return (
    <div className="flex min-h-screen">
      <div className="bg-shell hidden w-1/2 flex-col overflow-hidden p-10 lg:flex">
        <StructWordmark className="text-ink h-7 w-auto self-start" />

        <div className="mt-12 space-y-4">
          <h1 className="text-ink text-4xl font-medium leading-[1.1] tracking-[-0.02em] xl:text-5xl">
            Stop waiting on deploys
            <br />
            to debug prod
          </h1>
          <p className="text-ink-mid max-w-md text-base leading-relaxed">
            Agents add live telemetry to running services and query it seconds later. No deploy.
          </p>
        </div>

        <div className="mt-auto pt-10">{wide ? <AuthObservabilityShowcase /> : null}</div>
      </div>

      <div className="bg-sheet flex w-full flex-col items-center justify-center px-6 py-12 lg:w-1/2">
        <div className="w-full max-w-[440px]">{children}</div>
      </div>
    </div>
  );
}
