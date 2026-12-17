import { LogOut, Radar } from 'lucide-react';
import { Outlet } from 'react-router-dom';
import { cn } from 'struct-web-ui';
import {
  Shell as Frame,
  footMark,
  footRow,
  FootRow,
  Mark,
  initial,
  SidebarProvider,
  Sidebar,
  MobileMenuButton,
  observabilityItems,
  useSidebar,
} from 'struct-web-ui/shell';
import { mayLeave } from 'struct-web-ui/redesign/useLeaveGuard';
import { Search } from './search';
import { useSession } from './session';
/** Who is signed in when the key's user has no name or address: what the key may do. */
const PERMISSION_WORDS = { member: 'Member key', configure: 'Configure key', admin: 'Admin key' };

const observability = {
  label: 'Observability',
  hideLabel: true,
  items: observabilityItems({
    services: { to: '/services' },
    dashboards: { to: '/dashboards' },
    explore: { to: '/explore/spans' },
    monitors: { to: '/monitors' },
    observations: { to: '/observations' },
  }),
};
/** What only the administrator key may change: the endpoints Struct scrapes. */
const setup = {
  label: 'Setup',
  items: [{ to: '/scrape-endpoints', icon: Radar, label: 'Scrape endpoints' }],
};
const memberGroups = [observability];
const adminGroups = [observability, setup];
function SignedInShell() {
  const state = useSidebar();
  const { me, signOut } = useSession();
  const groups = me.permission === 'admin' ? adminGroups : memberGroups;
  const name = me.user.name || me.user.email || PERMISSION_WORDS[me.permission];
  return (
    <Frame
      menuButton={<MobileMenuButton state={state} />}
      navigation={
        <Sidebar
          state={state}
          label="Pages"
          groups={groups}
          search={<Search groups={groups} />}
          footer={
            <FootRow isCollapsed={state.isCollapsed} className="mt-auto">
              <span
                title={name}
                className={cn(
                  footRow,
                  'min-w-0 flex-1 hover:bg-transparent',
                  state.isCollapsed && 'md:w-full md:flex-none'
                )}
              >
                <Mark round>{initial(name, 'A')}</Mark>
                <span className={cn('truncate', state.isCollapsed && 'md:hidden')}>{name}</span>
              </span>
              <button
                type="button"
                aria-label="Sign out"
                title="Sign out"
                onClick={() => {
                  if (mayLeave({ run: signOut })) signOut();
                }}
                className={cn(
                  footRow,
                  'w-[26px] shrink-0 justify-center px-0',
                  footMark(state.isCollapsed)
                )}
              >
                <LogOut size={16} aria-hidden />
              </button>
            </FootRow>
          }
        />
      }
    >
      <Outlet />
    </Frame>
  );
}
export function Shell() {
  return (
    <SidebarProvider>
      <SignedInShell />
    </SidebarProvider>
  );
}
