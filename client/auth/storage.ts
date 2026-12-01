import { looksLikeJwt } from "./jwt";

/**
 * Where the session record lives. `shared` says whether other tabs can see it (localStorage):
 * if so, it can back the lease lock and it reports changes through the `storage` event.
 */
export interface TokenStorage {
  readonly shared: boolean;
  get(key: string): string | null;
  set(key: string, value: string): void;
  remove(key: string): void;
  /** Changes made by another tab. `localStorage`: the `storage` event on `window`. */
  subscribe?(key: string, onChange: () => void): () => void;
}

/** In memory, this instance only. Lost on reload. */
export function memoryStorage(): TokenStorage {
  const map = new Map<string, string>();
  return {
    shared: false,
    get: (key) => map.get(key) ?? null,
    set: (key, value) => {
      map.set(key, value);
    },
    remove: (key) => {
      map.delete(key);
    },
  };
}

interface StorageWindow {
  localStorage?: Storage;
  addEventListener?: (type: "storage", listener: (event: StorageEvent) => void) => void;
  removeEventListener?: (type: "storage", listener: (event: StorageEvent) => void) => void;
}

const PROBE_KEY = "vitral-auth:probe";

/**
 * `localStorage` if it is writable (old Safari private mode, a full quota, or blocked
 * storage prevent that); otherwise null.
 */
export function localStorageStorage(w?: StorageWindow): TokenStorage | null {
  const win = w ?? (globalThis as unknown as StorageWindow);
  let ls: Storage | undefined;
  try {
    ls = win.localStorage;
    if (!ls) return null;
    ls.setItem(PROBE_KEY, "1");
    ls.removeItem(PROBE_KEY);
  } catch {
    return null;
  }
  const store = ls;
  return {
    shared: true,
    get: (key) => store.getItem(key),
    set: (key, value) => store.setItem(key, value),
    remove: (key) => store.removeItem(key),
    subscribe(key, onChange) {
      if (typeof win.addEventListener !== "function") return () => {};
      const listener = (event: StorageEvent) => {
        if (event.storageArea && event.storageArea !== store) return;
        // `null` means `clear()`.
        if (event.key === key || event.key === null) onChange();
      };
      win.addEventListener("storage", listener);
      return () => win.removeEventListener?.("storage", listener);
    },
  };
}

/** Session record v1. Times are in local clock time. */
export interface StoredRecord {
  v: 1;
  /** null in proxy mode: the refresh token lives in an httpOnly cookie. */
  refreshToken: string | null;
  accessToken: string | null;
  expiresAt: number | null;
  userId: string;
  sessionId: string;
  issuer: string;
  updatedAt: number;
}

export type ParsedRecord =
  | { kind: "none" }
  | { kind: "ok"; record: StoredRecord }
  /** Malformed: it is removed and the tab ends up without a session. */
  | { kind: "corrupt" }
  /** `v` greater than 1: written by a newer version. No session, but it is not removed. */
  | { kind: "future" };

function nonEmpty(value: unknown, max = 1024): value is string {
  return typeof value === "string" && value.length > 0 && value.length <= max;
}

function finiteNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

/** Validates the stored text. Never logs the value. */
export function parseRecord(raw: string | null): ParsedRecord {
  if (raw === null) return { kind: "none" };
  let value: unknown;
  try {
    value = JSON.parse(raw);
  } catch {
    return { kind: "corrupt" };
  }
  if (!value || typeof value !== "object" || Array.isArray(value)) return { kind: "corrupt" };
  const rec = value as Record<string, unknown>;
  if (typeof rec.v === "number" && Number.isInteger(rec.v) && rec.v > 1) return { kind: "future" };
  if (rec.v !== 1) return { kind: "corrupt" };
  const refresh = rec.refreshToken;
  if (refresh !== null && !(typeof refresh === "string" && /^\S{1,512}$/.test(refresh))) return { kind: "corrupt" };
  const access = rec.accessToken;
  if (access !== null && !looksLikeJwt(access)) return { kind: "corrupt" };
  if (refresh === null && access === null) return { kind: "corrupt" };
  const expiresAt = rec.expiresAt;
  if (access !== null ? !finiteNumber(expiresAt) : expiresAt !== null) return { kind: "corrupt" };
  if (!nonEmpty(rec.userId, 256) || !nonEmpty(rec.sessionId, 128)) return { kind: "corrupt" };
  if (typeof rec.issuer !== "string" || !finiteNumber(rec.updatedAt)) return { kind: "corrupt" };
  return {
    kind: "ok",
    record: {
      v: 1,
      refreshToken: refresh as string | null,
      accessToken: access as string | null,
      expiresAt: expiresAt as number | null,
      userId: rec.userId,
      sessionId: rec.sessionId,
      issuer: rec.issuer,
      updatedAt: rec.updatedAt,
    },
  };
}

export function serializeRecord(record: StoredRecord): string {
  return JSON.stringify({
    v: 1,
    refreshToken: record.refreshToken,
    accessToken: record.accessToken,
    expiresAt: record.expiresAt,
    userId: record.userId,
    sessionId: record.sessionId,
    issuer: record.issuer,
    updatedAt: record.updatedAt,
  });
}

/** `vitral-auth:v1:<origin>`. The lease uses the same key plus `:lock`; the channel uses the same text. */
export function storageKey(origin: string): string {
  return `vitral-auth:v1:${origin}`;
}
