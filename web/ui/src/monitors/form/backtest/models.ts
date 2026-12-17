import type { Monitor, MonitorThreshold } from '../../models';

export type MonitorPreviewRequest = Pick<
  Monitor,
  'sourceType' | 'sourceConfig' | 'forSeconds' | 'groupByKeys'
> & {
  threshold: MonitorThreshold;
  cadenceSeconds?: number;
  evaluationWindowSeconds?: number;
  backtestWindowDays: number;
};

export type MonitorPreviewBucket = {
  at: string;
  value?: number | null;
  breached?: boolean;
  wouldHaveFired?: boolean;
};

type Summary = {
  wouldHaveFiredCount?: number;
  longestFiringSeconds?: number;
  mostRecentFiringAt?: string | null;
  groupsThatFired?: number;
  totalGroups?: number;
  groupsTruncated?: number;
};

export type MonitorPreviewGroupResult = {
  groupDimensions: Record<string, string>;
  buckets: MonitorPreviewBucket[];
  summary: Summary;
};

export type MonitorPreviewResult = {
  buckets: MonitorPreviewBucket[];
  summary: Summary;
  query: { error?: string | null };
  unitLabel?: string | null;
  groups?: MonitorPreviewGroupResult[];
  windowSeconds?: number;
};
