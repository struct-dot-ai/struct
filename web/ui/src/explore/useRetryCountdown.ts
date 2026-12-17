import { useEffect, useState } from 'react';

/**
 * Whole seconds left until `failedAt + seconds`, counted from the failure itself, so a remount or a
 * late subscriber doesn't restart the delay. It stops scheduling once the deadline passes.
 */
export function useRetryCountdown(failedAt: number, seconds: number): number {
  const deadline = failedAt + seconds * 1000;
  const [now, setNow] = useState(() => Date.now());
  const remaining = deadline - Math.max(now, failedAt);
  const left = Math.max(0, Math.ceil(remaining / 1000));
  useEffect(() => {
    if (left <= 0) {
      return undefined;
    }
    const timer = window.setTimeout(() => setNow(Date.now()), Math.min(1000, remaining));
    return () => window.clearTimeout(timer);
  }, [left, remaining]);
  return left;
}
