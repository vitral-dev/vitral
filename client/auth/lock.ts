import { randomId, sleep, type AuthEnv } from "./env";
import type { TokenStorage } from "./storage";

/** Mutual exclusion across tabs. NOT reentrant: `fn` must not request the same lock again. */
export interface RefreshLock {
  readonly kind?: LockKind;
  run<T>(fn: () => Promise<T>): Promise<T>;
}

/** The part of `navigator.locks` that is used. */
export interface LockManagerLike {
  request<T>(name: string, options: { mode: "exclusive" }, callback: () => Promise<T>): Promise<T>;
}

/** Web Locks: the browser releases the lock by itself if the tab closes. */
export function webLocks(locks: LockManagerLike, name: string): RefreshLock {
  return {
    kind: "webLocks",
    run: (fn) => locks.request(name, { mode: "exclusive" }, () => fn()),
  };
}

/** Promise chain: mutual exclusion within this process only. */
export function inProcessLock(): RefreshLock {
  let tail: Promise<unknown> = Promise.resolve();
  return {
    kind: "inProcess",
    run<T>(fn: () => Promise<T>): Promise<T> {
      const result = tail.then(() => fn());
      tail = result.then(
        () => undefined,
        () => undefined,
      );
      return result;
    },
  };
}

export interface StorageLeaseOptions {
  /** Lease lifetime. Renewed every third of it while held. */
  leaseMs?: number;
  /** Wait after writing, before re-reading to see whether we won. Plus random jitter of the same size. */
  settleMs?: number;
  /**
   * Only applies if storage will not let us write or re-read the lease: after this timeout, run anyway.
   * A live lease from another tab is never stolen by waiting; it is taken once its `until` passes
   * (its holder stopped renewing it).
   */
  acquireTimeoutMs?: number;
}

interface Lease {
  owner: string;
  until: number;
}

function readLease(storage: TokenStorage, key: string): Lease | null {
  let raw: string | null;
  try {
    raw = storage.get(key);
  } catch {
    return null;
  }
  if (raw === null) return null;
  try {
    const value = JSON.parse(raw) as Partial<Lease>;
    if (typeof value?.owner === "string" && typeof value.until === "number" && Number.isFinite(value.until)) {
      return { owner: value.owner, until: value.until };
    }
  } catch {
    // An unreadable lease counts as free.
  }
  return null;
}

/**
 * Lease in shared storage (localStorage), for when there are no Web Locks.
 * Writes `{owner, until}`, waits `settleMs` plus jitter, and re-reads: if it is still ours, we hold it.
 * It is not truly atomic across processes: it is best-effort, and the engine's 5 s grace period
 * covers the rest. Within this instance, calls are queued before touching storage.
 */
export function storageLease(storage: TokenStorage, key: string, env: AuthEnv, o: StorageLeaseOptions = {}): RefreshLock {
  const leaseMs = o.leaseMs ?? 10_000;
  const settleMs = o.settleMs ?? 40;
  const acquireTimeoutMs = o.acquireTimeoutMs ?? 15_000;
  const local = inProcessLock();
  const tab = randomId(env);
  let seq = 0;

  const write = (lease: Lease) => {
    try {
      storage.set(key, JSON.stringify(lease));
    } catch {
      // Without a write there is no lease: the loop continues until the timeout and then runs anyway.
    }
  };

  async function acquire(owner: string): Promise<void> {
    const started = env.now();
    for (;;) {
      const now = env.now();
      const current = readLease(storage, key);
      // Only an expired (or our own) lease is taken: its holder renews it while alive.
      const expired = current === null || current.until < now;
      if (expired || current?.owner === owner) {
        write({ owner, until: now + leaseMs });
        await sleep(env, settleMs + env.random() * settleMs);
        const again = readLease(storage, key);
        if (again?.owner === owner) return;
        // What we wrote does not read back (no quota, broken storage) and nobody holds a live
        // lease: after the timeout, run anyway. A live lease from another tab keeps us waiting.
        const unwritable = again === null || again.until < env.now();
        if (unwritable && env.now() - started >= acquireTimeoutMs) return;
      }
      await sleep(env, 50 + env.random() * 50);
    }
  }

  function release(owner: string): void {
    const current = readLease(storage, key);
    if (current?.owner !== owner) return;
    try {
      storage.remove(key);
    } catch {
      // It expires on its own.
    }
  }

  return {
    kind: "storageLease",
    run<T>(fn: () => Promise<T>): Promise<T> {
      return local.run(async () => {
        const owner = `${tab}.${++seq}`;
        await acquire(owner);
        // Renew the lease while running: retries inside the lock can exceed `leaseMs`.
        let renew: ReturnType<typeof setTimeout> | null = null;
        let held = true;
        const heartbeat = () => {
          renew = env.setTimeout(() => {
            if (!held) return;
            if (readLease(storage, key)?.owner === owner) write({ owner, until: env.now() + leaseMs });
            heartbeat();
          }, Math.max(1, Math.floor(leaseMs / 3)));
        };
        heartbeat();
        try {
          return await fn();
        } finally {
          held = false;
          if (renew) env.clearTimeout(renew);
          release(owner);
        }
      });
    },
  };
}

/** `navigator.locks` → Web Locks; otherwise shared storage → lease; otherwise in-process. */
export function pickLock(o: {
  locks?: LockManagerLike | null;
  storage: TokenStorage;
  name: string;
  env: AuthEnv;
  lease?: StorageLeaseOptions;
}): RefreshLock {
  if (o.locks && typeof o.locks.request === "function") return webLocks(o.locks, o.name);
  if (o.storage.shared) return storageLease(o.storage, `${o.name}:lock`, o.env, o.lease);
  return inProcessLock();
}

export type LockKind = "webLocks" | "storageLease" | "inProcess";
