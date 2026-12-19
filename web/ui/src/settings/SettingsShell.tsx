import type { ReactNode } from 'react';
import { useSearchParams } from 'react-router-dom';
import { Tabs, TabsContent, TabsList, TabsTrigger } from '../redesign/tabs';

/** One tab of Settings: its id in the link's `?tab=`, its name and what it shows. */
export type SettingsTab<Id extends string = string> = { id: Id; label: string; content: ReactNode };

/**
 * The open tab of Settings, kept in the link's `?tab=`. A link naming no tab, or one this person
 * is not offered, opens the first. Changing tab replaces the address, so Back leaves Settings.
 */
export function useSettingsTab<Id extends string>(ids: readonly Id[]) {
  const [searchParams, setSearchParams] = useSearchParams();
  const asked = searchParams.get('tab');
  const value = ids.find((id) => id === asked) ?? ids[0];
  const onChange = (next: string) => {
    setSearchParams({ tab: next }, { replace: true });
  };
  return [value, onChange] as const;
}

/**
 * Settings: a reading column at most 760 px wide, its tabs on top, the open tab's content below.
 * Each tab's content renders only while it is open.
 */
export function SettingsShell<Id extends string>({
  tabs,
  value,
  onValueChange,
}: {
  tabs: ReadonlyArray<SettingsTab<Id>>;
  value: Id;
  onValueChange: (value: string) => void;
}) {
  return (
    <div className="w-full max-w-[760px] space-y-6">
      <Tabs value={value} onValueChange={onValueChange}>
        <TabsList className="h-auto max-w-full flex-wrap justify-start">
          {tabs.map((tab) => (
            <TabsTrigger key={tab.id} value={tab.id}>
              {tab.label}
            </TabsTrigger>
          ))}
        </TabsList>
        {tabs.map((tab) => (
          <TabsContent key={tab.id} value={tab.id}>
            {tab.content}
          </TabsContent>
        ))}
      </Tabs>
    </div>
  );
}
