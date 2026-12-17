import { createContext, useCallback, useContext, useState, type ReactNode } from 'react';
export type SidebarContextValue = {
  isCollapsed: boolean;
  toggleSidebar: () => void;
  setSidebarCollapsed: (collapsed: boolean) => void;
  isMobileMenuOpen: boolean;
  toggleMobileMenu: () => void;
  closeMobileMenu: () => void;
  /** Slot for pages to inject content into the right side of the mobile top bar */
  mobileTopBarRight: ReactNode;
  setMobileTopBarRight: (node: ReactNode) => void;
};

const SidebarContext = createContext<SidebarContextValue>({
  isCollapsed: false,
  toggleSidebar: () => undefined,
  setSidebarCollapsed: () => undefined,
  isMobileMenuOpen: false,
  toggleMobileMenu: () => undefined,
  closeMobileMenu: () => undefined,
  mobileTopBarRight: null,
  setMobileTopBarRight: () => undefined,
});

export function SidebarProvider({
  children,
  initialCollapsed = false,
  onCollapse,
}: {
  children: ReactNode;
  initialCollapsed?: boolean | (() => boolean);
  onCollapse?: (collapsed: boolean) => void;
}) {
  const [isCollapsed, setIsCollapsed] = useState(initialCollapsed);
  const [isMobileMenuOpen, setIsMobileMenuOpen] = useState(false);
  const [mobileTopBarRight, setMobileTopBarRight] = useState<ReactNode>(null);

  const setSidebarCollapsed = useCallback(
    (collapsed: boolean) => {
      setIsCollapsed(collapsed);

      onCollapse?.(collapsed);
    },
    [onCollapse]
  );
  const toggleSidebar = useCallback(() => {
    setSidebarCollapsed(!isCollapsed);
  }, [isCollapsed, setSidebarCollapsed]);

  const closeMobileMenu = useCallback(() => setIsMobileMenuOpen(false), []);
  const toggleMobileMenu = useCallback(() => setIsMobileMenuOpen((prev) => !prev), []);

  return (
    <SidebarContext.Provider
      value={{
        isCollapsed,
        toggleSidebar,
        setSidebarCollapsed,
        isMobileMenuOpen,
        toggleMobileMenu,
        closeMobileMenu,
        mobileTopBarRight,
        setMobileTopBarRight,
      }}
    >
      {children}
    </SidebarContext.Provider>
  );
}

export function useSidebar() {
  return useContext(SidebarContext);
}
