import { getIntegrationsState, peekGlobalState, type StructIntegrationsGlobalState } from "../global-state.js";

export interface OwnershipBox<T> {
  current: T | undefined;
}

export interface OwnershipSlot<T> {
  get(): T | undefined;
  set(value: T | undefined): void;
  clearIfOwner(owner: unknown, getOwner: (value: T) => unknown): void;
}

type IntegrationSlotKey = "openai" | "anthropic";

/**
 * Typed process-shared ownership slot stored as a mutable `{ current }` box
 * under `globalThis[STRUCT_STATE_KEY].integrations[key]`.
 *
 * Clearing or updating `box.current` succeeds even if the containing `integrations`
 * namespace or slot property is frozen/non-writable after installation, while
 * keeping each stored value immutable for calls already in flight.
 */
export function createOwnershipSlot<T extends object>(key: IntegrationSlotKey): OwnershipSlot<T> {
  const get = (): T | undefined => {
    try {
      const slot = peekGlobalState()?.integrations?.[key] as OwnershipBox<T> | T | undefined;
      if (slot === undefined || slot === null) return undefined;
      return "current" in slot ? slot.current : slot;
    } catch {
      return undefined;
    }
  };

  const set = (value: T | undefined): void => {
    try {
      const ints: StructIntegrationsGlobalState = getIntegrationsState();
      const existing = ints[key] as OwnershipBox<T> | undefined;
      if (existing !== undefined && existing !== null && typeof existing === "object" && "current" in existing) {
        try {
          existing.current = value;
        } catch {
          /* frozen box */
        }
        if (value === undefined) {
          try {
            ints[key] = undefined;
          } catch {
            /* non-writable slot — existing.current is already cleared */
          }
        }
        return;
      }
      ints[key] = value === undefined ? undefined : ({ current: value } satisfies OwnershipBox<T>);
    } catch {
      /* ignore frozen/hostile integration slot */
    }
  };

  const clearIfOwner = (owner: unknown, getOwner: (value: T) => unknown): void => {
    const current = get();
    if (current !== undefined && (owner === undefined || getOwner(current) === owner)) {
      set(undefined);
    }
  };

  return { get, set, clearIfOwner };
}
