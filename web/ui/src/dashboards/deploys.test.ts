import { describe, expect, it } from 'vitest';
import { deploysIn, deploysOf, deployReadWindow } from './deploys';
import type { DeploymentRecord } from './models';

const record = (over: Partial<DeploymentRecord>): DeploymentRecord => ({
  id: 'r',
  source: 'github',
  repository: 'acme/checkout-api',
  environment: 'staging',
  sha: '1a2b3c4d5e6f',
  status: 'success',
  deployedAt: '2026-12-10T17:17:41Z',
  ...over,
});

describe('deploysOf', () => {
  it('makes one deploy of a commit’s records to one environment, at the first, failed if any failed', () => {
    expect(
      deploysOf([
        record({ id: 'c', deployedAt: '2026-12-10T17:31:00Z' }),
        record({ id: 'a', deployedAt: '2026-12-10T17:17:41Z' }),
        record({ id: 'b', deployedAt: '2026-12-10T17:18:12Z', status: 'failure' }),
      ])
    ).toEqual([
      {
        id: 'a',
        repository: 'acme/checkout-api',
        sha: '1a2b3c4d5e6f',
        environment: 'staging',
        at: Date.parse('2026-12-10T17:17:41Z'),
        last: Date.parse('2026-12-10T17:31:00Z'),
        failed: true,
      },
    ]);
  });

  it('keeps another commit, another environment and a later send of the same commit apart', () => {
    const deploys = deploysOf([
      record({ id: 'a' }),
      record({ id: 'b', sha: '9f8e7d6c5b4a', deployedAt: '2026-12-10T17:18:00Z' }),
      record({ id: 'c', environment: 'production', deployedAt: '2026-12-10T17:19:00Z' }),
      record({ id: 'd', deployedAt: '2026-12-10T18:30:00Z' }),
      record({ id: 'e', deployedAt: 'not a time' }),
    ]);
    expect(deploys.map((deploy) => deploy.id)).toEqual(['a', 'b', 'c', 'd']);
  });

  it('joins a commit’s abbreviated and full SHA, and an abbreviation of two commits to neither', () => {
    const one = deploysOf([
      record({ id: 'a', sha: '1A2B3C4' }),
      record({ id: 'b', sha: '1a2b3c4d5e6f', deployedAt: '2026-12-10T17:18:00Z' }),
    ]);
    expect(one).toHaveLength(1);
    expect(one[0]).toMatchObject({ id: 'a', sha: '1a2b3c4d5e6f' });
    // Two commits sharing a prefix, and that prefix failed: after them, or before them.
    const [a, b, short] = ['1a2b3c4aaaaa', '1a2b3c4bbbbb', '1a2b3c4'];
    const at = (minute: number) => `2026-12-10T17:${minute}:00Z`;
    const after = deploysOf([
      record({ id: 'a1', sha: a, deployedAt: at(17) }),
      record({ id: 'b1', sha: b, deployedAt: at(18) }),
      record({ id: 's1', sha: short, deployedAt: at(19), status: 'failure' }),
      record({ id: 'a2', sha: a, deployedAt: at(20) }),
    ]);
    const before = deploysOf([
      record({ id: 's1', sha: short, deployedAt: at(17), status: 'failure' }),
      record({ id: 'a1', sha: a, deployedAt: at(18) }),
      record({ id: 'b1', sha: b, deployedAt: at(19) }),
      record({ id: 'a2', sha: a, deployedAt: at(20) }),
    ]);
    for (const deploys of [after, before]) {
      const of = (sha: string) => deploys.filter((deploy) => deploy.sha === sha);
      expect(deploys).toHaveLength(3);
      expect(of(a)).toMatchObject([{ id: 'a1', last: Date.parse(at(20)), failed: false }]);
      expect(of(b)).toMatchObject([{ id: 'b1', failed: false }]);
      expect(of(short)).toMatchObject([{ id: 's1', failed: true }]);
    }
  });
});

describe('deploysIn', () => {
  // One deploy as three job records: 17:17 failed, 17:18 and 17:31 succeeded.
  const jobs = [
    record({ id: 'j1', deployedAt: '2026-12-10T17:17:00Z', status: 'failure' }),
    record({ id: 'j2', deployedAt: '2026-12-10T17:18:00Z' }),
    record({ id: 'j3', deployedAt: '2026-12-10T17:31:00Z' }),
  ];
  const at = (time: string) => Date.parse(`2026-12-10T${time}:00Z`);

  it('reads 30 minutes past either end of the window', () => {
    expect(deployReadWindow(at('17:20'), at('17:40'))).toEqual({
      since: '2026-12-10T16:50:00.000Z',
      until: '2026-12-10T18:10:00.000Z',
    });
  });

  it('marks a deploy that started in the window whole, and not one that started before it', () => {
    expect(deploysIn(jobs, false, at('17:00'), at('18:00'))).toMatchObject([
      { id: 'j1', at: at('17:17'), last: at('17:31'), failed: true },
    ]);
    // Zoomed to 17:20-17:40: the deploy started at 17:17, so its 17:31 job is no deploy of its own.
    expect(deploysIn(jobs, false, at('17:20'), at('17:40'))).toEqual([]);
  });

  it('does not mark a deploy that may have started before the oldest record of a cut read', () => {
    // The read held the newest records only: the 17:17 job is missing.
    expect(deploysIn(jobs.slice(1), true, at('17:00'), at('18:00'))).toEqual([]);
    const later = record({ id: 'k', sha: '9f8e7d6c5b4a', deployedAt: '2026-12-10T17:50:00Z' });
    expect(deploysIn([...jobs.slice(1), later], true, at('17:00'), at('18:00'))).toMatchObject([
      { id: 'k' },
    ]);
  });
});
