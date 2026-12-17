import { describe, expect, it } from 'vitest';
import { formatUpdated, ownerName, type DashboardRowSource } from './format';

const person = (userId: string, name: string) => ({ name, actor: { userId } });

const team: DashboardRowSource = {
  id: 'd1',
  title: 'Checkout',
  visibility: 'team',
  owner: person('chani', 'Chani'),
  updatedAt: '2026-12-08T23:30:00Z',
};

describe('formatUpdated', () => {
  const now = new Date('2026-12-08T23:59:00Z');

  it('shows the UTC time for a change today, whatever the browser time zone', () => {
    expect(formatUpdated('2026-12-08T23:30:00Z', now)).toEqual({
      label: '23:30',
      title: '2026-12-08 23:30 UTC',
    });
  });

  it('shows the day this year and the date before that', () => {
    expect(formatUpdated('2026-11-28T08:00:00Z', now).label).toBe('Nov 28');
    expect(formatUpdated('2025-11-28T08:00:00Z', now).label).toBe('Nov 28, 2025');
    expect(formatUpdated('not a time', now)).toEqual({ label: '', title: '' });
  });
});

describe('ownerName', () => {
  it('names the owner, "You" for the person looking, and nobody for an API key', () => {
    expect(ownerName(team, 'me')).toBe('Chani');
    expect(ownerName({ ...team, owner: person('me', 'Ada') }, 'me')).toBe('You');
    expect(ownerName({ ...team, owner: null }, 'me')).toBe('');
  });
});
