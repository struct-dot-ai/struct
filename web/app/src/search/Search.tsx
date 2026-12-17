import { ArrowRight, Boxes } from 'lucide-react';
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
  ...searchCategories,
  service: { label: 'Service', plural: 'Loaded services', icon: Boxes },
  page: { label: 'Page', plural: 'Jump to', icon: ArrowRight },
} satisfies Record<ResultType, SearchCategory>;

const labels = {
  search: 'Search',
  title: 'Search',
  description: 'Find pages, monitors, observations and loaded services.',
  placeholder: 'Search…',
  progress: 'Searching',
  options: 'Search options',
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
