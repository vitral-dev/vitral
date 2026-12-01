/** Clock, randomness, and timers. Read once from `globalThis` when the client is created; tests inject them. */
export interface AuthEnv {
  now(): number;
  random(): number;
  setTimeout: typeof setTimeout;
  clearTimeout: typeof clearTimeout;
  /** The network comes back (`online` event). Optional: without it, only the backoff remains. */
  onOnline?: (listener: () => void) => () => void;
}

interface OnlineTarget {
  addEventListener?: (type: "online", listener: () => void) => void;
  removeEventListener?: (type: "online", listener: () => void) => void;
}

export function defaultEnv(): AuthEnv {
  const g = globalThis as unknown as OnlineTarget;
  const env: AuthEnv = {
    now: Date.now.bind(Date),
    random: Math.random.bind(Math),
    setTimeout: globalThis.setTimeout.bind(globalThis) as typeof setTimeout,
    clearTimeout: globalThis.clearTimeout.bind(globalThis) as typeof clearTimeout,
  };
  if (typeof g.addEventListener === "function" && typeof g.removeEventListener === "function") {
    const add = g.addEventListener.bind(g);
    const remove = g.removeEventListener.bind(g);
    env.onOnline = (listener) => {
      add("online", listener);
      return () => remove("online", listener);
    };
  }
  return env;
}

export function sleep(env: AuthEnv, ms: number): Promise<void> {
  return new Promise((resolve) => {
    env.setTimeout(resolve, ms);
  });
}

/** Short random id (not a secret: it only tells tabs and lease owners apart). */
export function randomId(env: AuthEnv): string {
  let out = "";
  for (let i = 0; i < 4; i += 1) out += Math.floor(env.random() * 0x1_0000_0000).toString(36).padStart(7, "0");
  return out;
}
