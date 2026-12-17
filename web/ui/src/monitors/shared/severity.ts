import type { MonitorSeverity } from '../models';

export const SEVERITY_WORDS: Record<MonitorSeverity, string> = {
  critical: 'Critical',
  warning: 'Warning',
  info: 'Info',
};

/** Most severe first. */
export const SEVERITY_RANK: Record<MonitorSeverity, number> = { critical: 0, warning: 1, info: 2 };

export const SEVERITY_SQUARES: Record<MonitorSeverity, number> = {
  critical: 4,
  warning: 2,
  info: 1,
};
