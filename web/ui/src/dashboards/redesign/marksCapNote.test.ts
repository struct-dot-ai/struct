import { describe, expect, it } from 'vitest';
import { marksCapNote } from './useDashboardMarks';

describe('marksCapNote', () => {
  it('names the kinds cut, deploys without a count and firings with theirs, or says nothing', () => {
    expect(marksCapNote({ deploys: true, firings: false })).toBe(
      'Only the newest deploys in this range are marked.'
    );
    expect(marksCapNote({ deploys: false, firings: true })).toBe(
      'Only the newest 50 firings in this range are marked.'
    );
    expect(marksCapNote({ deploys: true, firings: true })).toBe(
      'Only the newest deploys and 50 firings in this range are marked.'
    );
    expect(marksCapNote({ deploys: false, firings: false })).toBe('');
  });
});
