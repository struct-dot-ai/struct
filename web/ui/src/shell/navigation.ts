import { clsx } from 'clsx';
import {
  BellRing,
  Boxes,
  LayoutDashboard,
  ScanSearch,
  SearchCode,
  type LucideIcon,
} from 'lucide-react';
/** One destination in the sidebar. */
export type SidebarNavItem = {
  to: string;
  icon: LucideIcon;
  label: string;
  isActive?: boolean;
};

export type SidebarNavGroup = { label: string; hideLabel?: boolean; items: SidebarNavItem[] };
type Destination = Pick<SidebarNavItem, 'to' | 'isActive'>;

export function observabilityItems({
  services,
  dashboards,
  explore,
  monitors,
  observations,
}: {
  services: Destination;
  dashboards?: Destination;
  explore: Destination;
  monitors?: Destination;
  observations?: Destination;
}): SidebarNavItem[] {
  return [
    { ...services, icon: Boxes, label: 'Services' },
    ...(dashboards ? [{ ...dashboards, icon: LayoutDashboard, label: 'Dashboards' }] : []),
    { ...explore, icon: SearchCode, label: 'Explore' },
    ...(monitors ? [{ ...monitors, icon: BellRing, label: 'Monitors' }] : []),
    ...(observations ? [{ ...observations, icon: ScanSearch, label: 'Observations' }] : []),
  ];
}

export function sidebarSearchClass(isCollapsed: boolean) {
  return clsx(
    'border-edge text-ink-mid hover:text-ink text-small focus-visible:ring-ring ml-auto h-5 shrink-0 rounded-[4px] border px-[5px] leading-none outline-none transition-colors focus-visible:ring-2',
    isCollapsed && 'md:hidden'
  );
}
