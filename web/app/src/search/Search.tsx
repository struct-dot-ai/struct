import { ArrowRight, Boxes, LayoutDashboard } from 'lucide-react';
import {
  SearchPalette,
  searchCategories,
  type SearchCategory,
  type SearchDataProps,
  type SearchTriggerProps,
} from 'struct-web-ui/search';
import { sidebarSearchClass, useSidebar, type SidebarNavGroup } from 'struct-web-ui/shell';
import { useSearch, type ResultType } from './useSearch';

const categories = {
  dashboard: { label: 'Dashboard', plural: 'Dashboards', icon: LayoutDashboard },
  ...searchCategories,
  service: { label: 'Service', plural: 'Loaded services', icon: Boxes },
  page: { label: 'Page', plural: 'Jump to', icon: ArrowRight },
} satisfies Record<ResultType, SearchCategory>;

const labels = {
  search: 'Search workspace',
  title: 'Workspace search',
  description: 'Find pages, dashboards, monitors, observations and loaded services.',
  placeholder: 'Search this workspace…',
  progress: 'Searching workspace',
  options: 'Workspace search options',
};

function Results({
  context,
  request,
  children,
}: SearchDataProps<ResultType, SearchTriggerProps['jumps']>) {
  const state = useSearch(context, request);
  return children(state);
}

export function Search({ groups }: { groups: SidebarNavGroup[] }) {
  const { isCollapsed, closeMobileMenu } = useSidebar();
  const jumps = groups.flatMap(({ items }) =>
    items.map(({ label, to }) => ({ title: label, url: to }))
  );
  return (
    <SearchPalette
      compact
      isCollapsed={isCollapsed}
      className={sidebarSearchClass(isCollapsed)}
      onNavigate={closeMobileMenu}
      jumps={jumps}
      context={jumps}
      categories={categories}
      labels={labels}
      data={Results}
    />
  );
}
