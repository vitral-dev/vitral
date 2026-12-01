import type { Provider } from "../core/capabilities";

/**
 * Browser state the Vitral adapter keeps across a redirect or an email click.
 * Never the code from the email and never anything from a URL.
 *
 * - OAuth (`state → provider, nonce, codeVerifier`): sessionStorage, because
 *   the provider redirects back to the same tab. 10 minutes, like the engine.
 * - Magic link (`id → browserSecret`): localStorage, because the email click
 *   opens a new tab. 1 hour, like the engine. XSS can read it, the same
 *   trade-off as the SPA refresh token.
 *
 * Expired entries are swept on every save, and at most `MAX_ENTRIES` of each
 * kind are kept (the oldest go first). If storage throws, memory is used.
 */
export interface OAuthEntry {
  provider: Provider;
  nonce: string;
  codeVerifier: string;
}

export interface PendingStore {
  saveOAuth(state: string, entry: OAuthEntry): void;
  /** Reads and deletes (one shot). Null if missing or expired. */
  takeOAuth(state: string): OAuthEntry | null;
  saveMagic(id: string, browserSecret: string): void;
  readMagic(id: string): string | null;
  deleteMagic(id: string): void;
}

export const OAUTH_TTL_MS = 10 * 60_000;
export const MAGIC_TTL_MS = 60 * 60_000;
export const MAX_ENTRIES = 5;
export const PENDING_PREFIX = "vitral-auth-ui:v1:";

/** The part of `Storage` the store uses. */
export interface StorageLike {
  readonly length: number;
  key(index: number): string | null;
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

export function memoryStorageLike(): StorageLike {
  const map = new Map<string, string>();
  return {
    get length() {
      return map.size;
    },
    key: (index) => [...map.keys()][index] ?? null,
    getItem: (key) => map.get(key) ?? null,
    setItem: (key, value) => {
      map.set(key, String(value));
    },
    removeItem: (key) => {
      map.delete(key);
    },
  };
}

/** Uses `primary` until it throws once; from then on memory. */
function fallbackStorage(primary: StorageLike | null): StorageLike {
  const memory = memoryStorageLike();
  let current: StorageLike = primary ?? memory;
  const guard = <T>(fn: (s: StorageLike) => T): T => {
    try {
      return fn(current);
    } catch {
      current = memory;
      return fn(current);
    }
  };
  return {
    get length() {
      return guard((s) => s.length);
    },
    key: (index) => guard((s) => s.key(index)),
    getItem: (key) => guard((s) => s.getItem(key)),
    setItem: (key, value) => guard((s) => s.setItem(key, value)),
    removeItem: (key) => guard((s) => s.removeItem(key)),
  };
}

function globalStorage(name: "localStorage" | "sessionStorage"): StorageLike | null {
  try {
    const value = (globalThis as Record<string, unknown>)[name] as StorageLike | undefined;
    return value && typeof value.getItem === "function" ? value : null;
  } catch {
    return null;
  }
}

type Stored<T> = { exp: number; at: number; value: T };

function parse<T>(raw: string | null): Stored<T> | null {
  if (raw === null) return null;
  try {
    const parsed = JSON.parse(raw) as Stored<T>;
    if (!parsed || typeof parsed !== "object" || typeof parsed.exp !== "number" || typeof parsed.at !== "number") return null;
    return parsed;
  } catch {
    return null;
  }
}

function isOAuthEntry(value: unknown): value is OAuthEntry {
  const v = value as OAuthEntry | null;
  return (
    !!v &&
    (v.provider === "google" || v.provider === "github") &&
    typeof v.nonce === "string" &&
    typeof v.codeVerifier === "string"
  );
}

function bucket<T>(storage: StorageLike, prefix: string, ttlMs: number, now: () => number, valid: (v: unknown) => v is T) {
  const keys = (): string[] => {
    const out: string[] = [];
    for (let i = 0; i < storage.length; i += 1) {
      const key = storage.key(i);
      if (key !== null && key.startsWith(prefix)) out.push(key);
    }
    return out;
  };
  const sweep = () => {
    const t = now();
    const alive: { key: string; at: number }[] = [];
    for (const key of keys()) {
      const entry = parse<T>(storage.getItem(key));
      if (!entry || entry.exp <= t || !valid(entry.value)) storage.removeItem(key);
      else alive.push({ key, at: entry.at });
    }
    return alive;
  };
  return {
    save(id: string, value: T) {
      const alive = sweep().filter((e) => e.key !== prefix + id);
      alive.sort((a, b) => a.at - b.at);
      while (alive.length >= MAX_ENTRIES) storage.removeItem(alive.shift()!.key);
      const t = now();
      storage.setItem(prefix + id, JSON.stringify({ exp: t + ttlMs, at: t, value } satisfies Stored<T>));
    },
    read(id: string): T | null {
      const entry = parse<T>(storage.getItem(prefix + id));
      if (!entry) return null;
      if (entry.exp <= now() || !valid(entry.value)) {
        storage.removeItem(prefix + id);
        return null;
      }
      return entry.value;
    },
    remove(id: string) {
      storage.removeItem(prefix + id);
    },
  };
}

export interface PendingStoreOptions {
  /** OAuth. Default `globalThis.sessionStorage`, else memory. */
  session?: StorageLike | null;
  /** Magic link. Default `globalThis.localStorage`, else memory. */
  local?: StorageLike | null;
  now?: () => number;
}

export function browserPendingStore(o: PendingStoreOptions = {}): PendingStore {
  const now = o.now ?? (() => globalThis.Date.now());
  const session = fallbackStorage(o.session === undefined ? globalStorage("sessionStorage") : o.session);
  const local = fallbackStorage(o.local === undefined ? globalStorage("localStorage") : o.local);
  const oauth = bucket<OAuthEntry>(session, `${PENDING_PREFIX}oauth:`, OAUTH_TTL_MS, now, isOAuthEntry);
  const magic = bucket<string>(local, `${PENDING_PREFIX}magic:`, MAGIC_TTL_MS, now, (v): v is string => typeof v === "string");
  return {
    saveOAuth(state, entry) {
      oauth.save(state, { provider: entry.provider, nonce: entry.nonce, codeVerifier: entry.codeVerifier });
    },
    takeOAuth(state) {
      const entry = oauth.read(state);
      oauth.remove(state);
      return entry;
    },
    saveMagic(id, browserSecret) {
      magic.save(id, browserSecret);
    },
    readMagic(id) {
      return magic.read(id);
    },
    deleteMagic(id) {
      magic.remove(id);
    },
  };
}

/** Everything in memory (tests, SSR, or an app that opts out of storage). */
export function memoryPendingStore(now?: () => number): PendingStore {
  return browserPendingStore({ session: memoryStorageLike(), local: memoryStorageLike(), now });
}
