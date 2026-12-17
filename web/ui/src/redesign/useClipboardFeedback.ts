import { useCallback, useEffect, useRef, useState } from 'react';
import { toast } from 'sonner';

const COPY_FEEDBACK_MS = 2_000;

/**
 * Shared clipboard copy + 2-second confirmation feedback hook with unmount/reset guards.
 */
export function useClipboardFeedback() {
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const resetTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const mounted = useRef(false);
  const generation = useRef(0);

  const reset = useCallback(() => {
    generation.current += 1;
    if (resetTimer.current !== null) {
      clearTimeout(resetTimer.current);
      resetTimer.current = null;
    }
    setCopiedKey(null);
  }, []);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      generation.current += 1;
      if (resetTimer.current !== null) {
        clearTimeout(resetTimer.current);
        resetTimer.current = null;
      }
    };
  }, []);

  const copy = useCallback((key: string, text: string | null, label: string) => {
    if (!text) {
      return;
    }
    const copyId = ++generation.current;
    void navigator.clipboard
      .writeText(text)
      .then(() => {
        if (!mounted.current || generation.current !== copyId) {
          return;
        }
        if (resetTimer.current !== null) {
          clearTimeout(resetTimer.current);
        }
        setCopiedKey(key);
        toast.success(`${label} copied`);
        resetTimer.current = setTimeout(() => {
          resetTimer.current = null;
          if (mounted.current) {
            setCopiedKey(null);
          }
        }, COPY_FEEDBACK_MS);
      })
      .catch(() => {
        if (!mounted.current || generation.current !== copyId) {
          return;
        }
        toast.error(`Could not copy ${label.toLowerCase()}`);
      });
  }, []);

  return { copiedKey, copy, reset };
}
