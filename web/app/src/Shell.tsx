import { LogOut, Palette, Radar, Users } from 'lucide-react';
import { useState } from 'react';
import { Link, Outlet, useLocation } from 'react-router-dom';
import { cn } from 'struct-web-ui';
import {
  Shell as Frame,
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
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from 'struct-web-ui/redesign/dropdown-menu';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from 'struct-web-ui/redesign/dialog';
import { ErrorBoundary } from 'struct-web-ui/redesign/ErrorBoundary';
import { ThemePicker } from 'struct-web-ui/settings/ThemePicker';
import { mayLeave } from 'struct-web-ui/redesign/useLeaveGuard';
import { Search } from './search';
import { useSession } from './session';
/** A person's role as the account menu says it. */
const ROLE_WORDS: Record<string, string> = { admin: 'Admin', member: 'Member' };

const observability = {
  label: 'Observability',
  hideLabel: true,
  items: observabilityItems({
    services: { to: '/services' },
    dashboards: { to: '/dashboards' },
    explore: { to: '/explore' },
    monitors: { to: '/monitors' },
    observations: { to: '/observations' },
  }),
};
/** What only an admin may change: the endpoints Struct scrapes. */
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
  const name = me.user.name || me.user.email || 'Signed in';
  const leave = () => {
    if (mayLeave({ run: signOut })) signOut();
  };
  const [appearance, setAppearance] = useState(false);
  const { pathname } = useLocation();
  return (
    <>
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
                <DropdownMenu modal={false}>
                  <DropdownMenuTrigger
                    aria-label="Account"
                    title={name}
                    className={cn(
                      footRow,
                      'min-w-0 flex-1 cursor-pointer border-0 bg-transparent',
                      state.isCollapsed && 'md:w-full md:flex-none'
                    )}
                  >
                    <Mark round>{initial(name, 'A')}</Mark>
                    <span className={cn('truncate', state.isCollapsed && 'md:hidden')}>{name}</span>
                  </DropdownMenuTrigger>
                  <DropdownMenuContent side="top" align="start" className="min-w-[220px]">
                    <DropdownMenuLabel className="flex flex-col gap-0.5">
                      <span className="text-ink truncate">{name}</span>
                      {me.user.email && me.user.email !== name ? (
                        <span className="text-ink-mid truncate font-normal">{me.user.email}</span>
                      ) : null}
                      <span className="text-ink-mid font-normal">
                        {ROLE_WORDS[me.role ?? ''] ?? me.role}
                      </span>
                    </DropdownMenuLabel>
                    <DropdownMenuSeparator />
                    <DropdownMenuItem asChild>
                      <Link to="/members">
                        <Users size={14} aria-hidden />
                        Members
                      </Link>
                    </DropdownMenuItem>
                    <DropdownMenuItem onSelect={() => setAppearance(true)}>
                      <Palette size={14} aria-hidden />
                      Appearance
                    </DropdownMenuItem>
                    <DropdownMenuItem onSelect={leave}>
                      <LogOut size={14} aria-hidden />
                      Sign out
                    </DropdownMenuItem>
                  </DropdownMenuContent>
                </DropdownMenu>
              </FootRow>
            }
          />
        }
      >
        <ErrorBoundary level="page" key={pathname}>
          <Outlet />
        </ErrorBoundary>
      </Frame>
      <Dialog open={appearance} onOpenChange={setAppearance}>
        <DialogContent className="sm:max-w-[420px]">
          <DialogHeader>
            <DialogTitle>Appearance</DialogTitle>
            <DialogDescription>The theme this browser shows Struct in.</DialogDescription>
          </DialogHeader>
          <ThemePicker />
        </DialogContent>
      </Dialog>
    </>
  );
}
export function Shell() {
  return (
    <SidebarProvider>
      <SignedInShell />
    </SidebarProvider>
  );
}
