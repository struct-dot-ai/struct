import { Link } from 'react-router-dom';
import { focusRing } from '../../redesign/classes';
import { cn } from '../../cn';
import { monitorHref } from '../shared/monitor-facts';
import { StateWord } from '../shared/StateWord';
import type { MonitorView } from './monitors-tab-view';

export type NotCheckingEntry = { view: MonitorView; note: string | null; why: string | null };

export function NotCheckingCard({ entries }: { entries: readonly NotCheckingEntry[] }) {
  return (
    <section
      aria-label="Not checking"
      className="border-edge flex min-w-0 flex-[1_1_280px] flex-col rounded-[8px] border px-4 pb-1.5 pt-3.5"
    >
      <h2 className="text-ink m-0 pb-2 text-[12px] font-medium">Not checking</h2>
      {entries.map(({ view, note, why }) => (
        <div key={view.monitor.id} className="border-hair flex flex-col gap-1 border-t py-2.5">
          <div className="flex items-baseline justify-between gap-3">
            <Link
              to={monitorHref(view.monitor.id)}
              className={cn(
                'text-ink min-w-0 truncate rounded-[4px] font-medium hover:underline',
                focusRing
              )}
            >
              {view.monitor.name}
            </Link>
            <StateWord state={view.state} note={note} className="flex-none" />
          </div>
          {why ? <span className="text-ink-mid text-[11px]">{why}</span> : null}
        </div>
      ))}
    </section>
  );
}
