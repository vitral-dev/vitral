// The browser's active org: `localStorage` (if available), shared across tabs through the
// `storage` event, or in memory. It is only a preference: callers check it against `orgs:mine`.

export interface ActiveOrgStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

/** Where the `storage` event from other tabs arrives (by default, `window`). */
export interface StorageEvents {
  addEventListener(type: "storage", listener: (event: { key: string | null; newValue: string | null }) => void): void;
  removeEventListener(type: "storage", listener: (event: { key: string | null; newValue: string | null }) => void): void;
}

export interface ActiveOrgStore {
  get(): string | null;
  set(orgId: string | null): void;
  /** Changes from this tab and the others. Returns the function to stop listening. */
  subscribe(listener: (orgId: string | null) => void): () => void;
}

export const ACTIVE_ORG_KEY = "vitral-orgs:v1:active";

function defaultStorage(): ActiveOrgStorage | undefined {
  try {
    const ls = (globalThis as { localStorage?: ActiveOrgStorage }).localStorage;
    if (!ls) return undefined;
    const probe = `${ACTIVE_ORG_KEY}:probe`;
    ls.setItem(probe, "1");
    ls.removeItem(probe);
    return ls;
  } catch {
    return undefined;
  }
}

function defaultEvents(): StorageEvents | undefined {
  const target = globalThis as Partial<StorageEvents>;
  return typeof target.addEventListener === "function" && typeof target.removeEventListener === "function"
    ? (target as StorageEvents)
    : undefined;
}

function clean(value: string | null | undefined): string | null {
  return typeof value === "string" && value !== "" && value.length <= 256 ? value : null;
}

export function activeOrgStore(o: { storage?: ActiveOrgStorage | null; events?: StorageEvents | null; key?: string } = {}): ActiveOrgStore {
  const key = o.key ?? ACTIVE_ORG_KEY;
  const storage = o.storage === null ? undefined : (o.storage ?? defaultStorage());
  const events = o.events === null ? undefined : (o.events ?? defaultEvents());
  let memory: string | null = null;
  const listeners = new Set<(orgId: string | null) => void>();

  const read = (): string | null => {
    if (!storage) return memory;
    try {
      return clean(storage.getItem(key));
    } catch {
      return memory;
    }
  };
  const emit = (value: string | null) => {
    for (const listener of [...listeners]) listener(value);
  };
  const onStorage = (event: { key: string | null; newValue: string | null }) => {
    // `key: null` is a `localStorage.clear()` from another tab.
    if (event.key !== null && event.key !== key) return;
    emit(event.key === null ? null : clean(event.newValue));
  };

  return {
    get: read,
    set(orgId) {
      const value = clean(orgId);
      if (value === read()) return;
      memory = value;
      if (storage) {
        try {
          if (value === null) storage.removeItem(key);
          else storage.setItem(key, value);
        } catch {
          // Out of quota or blocked: it stays in memory.
        }
      }
      emit(value);
    },
    subscribe(listener) {
      listeners.add(listener);
      if (listeners.size === 1) events?.addEventListener("storage", onStorage);
      return () => {
        if (!listeners.delete(listener)) return;
        if (listeners.size === 0) events?.removeEventListener("storage", onStorage);
      };
    },
  };
}
