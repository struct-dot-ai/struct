import type { DeploymentRecord } from './models';

/**
 * Records of one commit to one environment no further apart than this are one deploy. GitHub
 * records a deployment for every job that names an environment, and a deploy's jobs finish minutes
 * apart; the same commit sent there again later is a deploy of its own.
 */
export const DEPLOY_GAP_MS = 30 * 60_000;

/** One deploy: a commit reaching an environment, however many records it arrived as. */
export type Deploy = {
  /** Its first record's id. */
  id: string;
  repository: string;
  sha: string;
  environment: string;
  /** Its first record's time, in epoch milliseconds: where its line goes. */
  at: number;
  /** Its last record's time. */
  last: number;
  /** Whether any of its records failed. */
  failed: boolean;
};

/**
 * Each record's commit, by repository: its SHA, or the one longer SHA among `records` that it
 * abbreviates (a record may carry either). Worked out over all of them before any are joined, so
 * an abbreviation of two or more commits stays apart from all of them and never keeps a full SHA
 * from joining its own deploy.
 */
function commitsOf(records: readonly DeploymentRecord[]): Map<DeploymentRecord, string> {
  const shas = new Map<string, Set<string>>();
  for (const record of records) {
    const seen = shas.get(record.repository) ?? new Set<string>();
    shas.set(record.repository, seen.add(record.sha.toLowerCase()));
  }
  const commits = new Map<DeploymentRecord, string>();
  for (const record of records) {
    const sha = record.sha.toLowerCase();
    const all = [...(shas.get(record.repository) ?? [])];
    // The SHAs it is part of that are part of no longer one.
    const longest = all.filter(
      (other) =>
        other.startsWith(sha) && !all.some((longer) => longer !== other && longer.startsWith(other))
    );
    commits.set(record, longest.length === 1 ? longest[0] : sha);
  }
  return commits;
}

/** The deploys among `records`, oldest first: one for each commit reaching an environment. */
export function deploysOf(records: readonly DeploymentRecord[]): Deploy[] {
  const commits = commitsOf(records);
  const timed = records
    .map((record) => ({ record, at: Date.parse(record.deployedAt) }))
    .filter(({ at }) => Number.isFinite(at))
    .sort((a, b) => a.at - b.at);
  const latest = new Map<string, Deploy>();
  const deploys: Deploy[] = [];
  for (const { record, at } of timed) {
    const sha = commits.get(record) ?? record.sha;
    const same = `${record.repository}\n${sha}\n${record.environment}`;
    const failed = record.status !== 'success';
    const deploy = latest.get(same);
    if (deploy && at - deploy.last <= DEPLOY_GAP_MS) {
      deploy.last = at;
      deploy.failed ||= failed;
      continue;
    }
    const next: Deploy = {
      id: record.id,
      repository: record.repository,
      sha,
      environment: record.environment,
      at,
      last: at,
      failed,
    };
    latest.set(same, next);
    deploys.push(next);
  }
  return deploys;
}

/**
 * The read for a chart over `from` to `to` (epoch ms): `DEPLOY_GAP_MS` past either end. Enough
 * before it to tell a deploy that started there: its first record in the window then has one
 * within the gap before it. After it, a deploy's later jobs, for its time and whether it failed.
 */
export function deployReadWindow(from: number, to: number) {
  return {
    since: new Date(from - DEPLOY_GAP_MS).toISOString(),
    until: new Date(to + DEPLOY_GAP_MS).toISOString(),
  };
}

/**
 * The deploys a chart over `from` to `to` marks, from its read (`deployReadWindow`): those whose
 * first record is in the window. One that started before it is not marked: its start is not on the
 * chart, and a later job of it is not the deploy. When the read had more records than it returned
 * (`hasMore`: the older ones are missing), neither is one that started within `DEPLOY_GAP_MS` of
 * the oldest record read, which may have started earlier.
 */
export function deploysIn(
  records: readonly DeploymentRecord[],
  hasMore: boolean,
  from: number,
  to: number
): Deploy[] {
  const read = records.map((record) => Date.parse(record.deployedAt)).filter(Number.isFinite);
  const oldest = read.length ? Math.min(...read) : -Infinity;
  return deploysOf(records).filter(
    (deploy) =>
      deploy.at >= from && deploy.at <= to && !(hasMore && deploy.at - oldest <= DEPLOY_GAP_MS)
  );
}
