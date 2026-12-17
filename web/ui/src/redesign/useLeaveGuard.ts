import { useCallback, useEffect, useRef } from 'react';
import { useNavigate } from 'react-router-dom';

/**
 * Where a person was going when leaving was stopped: a path in the app, a step in history, or
 * something else that leaves the page (signing out, another site).
 */
export type LeaveTarget = { to: string } | { delta: number } | { run: () => void };

type RouterEntry = { idx?: unknown } | null;

function entryIndex(state: unknown): number | undefined {
  const idx = (state as RouterEntry)?.idx;
  return typeof idx === 'number' ? idx : undefined;
}

/** The page whose draft is guarded now: its router entry, and what to call when leaving starts. */
type ActiveGuard = { home: number | undefined; ask: (target: LeaveTarget) => void };

let active: ActiveGuard | null = null;
// The step back to the guarded page fires a popstate too, which the router must not hear either.
let returning = false;

function onPopState(event: PopStateEvent) {
  if (returning) {
    returning = false;
    event.stopImmediatePropagation();
    return;
  }
  const guard = active;
  const at = entryIndex(event.state);
  // Only a step between the router's own entries can be undone; anything else goes ahead.
  if (guard?.home === undefined || at === undefined || at === guard.home) {
    return;
  }
  event.stopImmediatePropagation();
  returning = true;
  window.history.go(guard.home - at);
  guard.ask({ delta: at - guard.home });
}

/**
 * For a way of leaving the app starts itself, not a link or a history step: Search's results, the
 * signing out. True when no page holds a draft, so the caller goes on; false
 * when the page with one has been asked, and it goes to `target` only if the person discards.
 */
export function mayLeave(target: LeaveTarget): boolean {
  if (!active) {
    return true;
  }
  active.ask(target);
  return false;
}

/** `navigate` to a path in the app for those ways of leaving: a page with a draft asks first. */
export function useGuardedNavigate(): (to: string) => void {
  const navigate = useNavigate();
  return useCallback(
    (to: string) => {
      if (mayLeave({ to })) {
        void navigate(to);
      }
    },
    [navigate]
  );
}

/**
 * Listens for Back and Forward before `BrowserRouter` does. Listeners on the window run in the
 * order they were added (capturing ones too, in Chromium), so this must run before the router
 * mounts: `main.tsx` calls it first. Returns its removal.
 */
export function installLeaveGuard(): () => void {
  window.addEventListener('popstate', onPopState);
  return () => window.removeEventListener('popstate', onPopState);
}

/**
 * While `isActive`, leaving the page asks first. A link in the app (the sidebar, a breadcrumb), the
 * browser's Back or Forward, and the ways of leaving that go through `mayLeave` (Search, the
 * signing out) call `ask` with where the person was going, and the page stays;
 * closing or reloading the window gets the browser's own question. The returned `leave` goes to
 * a target without asking again; a page also leaves through it after a save, so nothing asks.
 *
 * The app's `BrowserRouter` has no blocker (that needs a data router), so a history step is caught
 * by the listener `installLeaveGuard` adds ahead of the router's: it keeps the router from hearing
 * the step and steps straight back.
 */
export function useLeaveGuard(isActive: boolean, ask: (target: LeaveTarget) => void) {
  const navigate = useNavigate();
  const askRef = useRef(ask);
  const released = useRef(false);
  useEffect(() => {
    askRef.current = ask;
  }, [ask]);

  useEffect(() => {
    if (!isActive) {
      return undefined;
    }
    released.current = false;
    const guard: ActiveGuard = {
      home: entryIndex(window.history.state),
      ask: (target) => askRef.current(target),
    };
    active = guard;

    const unload = (event: BeforeUnloadEvent) => {
      if (!released.current) {
        event.preventDefault();
      }
    };
    const click = (event: MouseEvent) => {
      if (released.current || event.defaultPrevented || event.button !== 0) {
        return;
      }
      if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) {
        return;
      }
      const anchor = (event.target as Element | null)?.closest?.('a[href]');
      if (!(anchor instanceof HTMLAnchorElement) || (anchor.target && anchor.target !== '_self')) {
        return;
      }
      if (anchor.hasAttribute('download')) {
        return;
      }
      const url = new URL(anchor.href, window.location.href);
      if (url.origin !== window.location.origin) {
        return;
      }
      event.preventDefault();
      event.stopPropagation();
      askRef.current({ to: url.pathname + url.search + url.hash });
    };

    window.addEventListener('beforeunload', unload);
    window.document.addEventListener('click', click, true);
    return () => {
      if (active === guard) {
        active = null;
      }
      window.removeEventListener('beforeunload', unload);
      window.document.removeEventListener('click', click, true);
    };
  }, [isActive]);

  return useCallback(
    (target: LeaveTarget) => {
      released.current = true;
      // Nothing asks from here on: the history listener lets a step through to the router.
      active = null;
      if ('delta' in target) {
        void navigate(target.delta);
      } else if ('run' in target) {
        target.run();
      } else {
        void navigate(target.to);
      }
    },
    [navigate]
  );
}
