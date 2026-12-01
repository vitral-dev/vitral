// A fake `OrgsTransport`: answers subscriptions synchronously and lets a test push new results or
// errors to every live subscription of a function. No network, no timers. Not a test file.
import type { Args, Json } from "../../../../client/vitral";
import type { OrgsTransport } from "../../src/vitral/orgs";

interface Sub {
  fn: string;
  args: Args;
  onResult: (result: Json, commit: number) => void;
  onError?: (message: string) => void;
}

export function fakeOrgs(initial: Record<string, Json | ((args: Args) => Json)> = {}) {
  const values = new Map<string, Json | ((args: Args) => Json)>(Object.entries(initial));
  const failures = new Map<string, string>();
  const subs = new Set<Sub>();
  const mutations: { fn: string; args: Args }[] = [];
  const replies = new Map<string, (args: Args) => Promise<Json>>();
  let commit = 0;

  const valueOf = (fn: string, args: Args): Json | undefined => {
    const v = values.get(fn);
    return typeof v === "function" ? v(args) : v;
  };

  const transport: OrgsTransport = {
    subscribe(fn, args, onResult, onError) {
      const sub: Sub = { fn, args, onResult, onError };
      subs.add(sub);
      const failure = failures.get(fn);
      if (failure !== undefined) onError?.(failure);
      else {
        const value = valueOf(fn, args);
        if (value !== undefined) onResult(value, ++commit);
      }
      return () => {
        subs.delete(sub);
      };
    },
    async mutation(fn, args) {
      mutations.push({ fn, args });
      const reply = replies.get(fn);
      if (!reply) return null;
      return await reply(args);
    },
  };

  return {
    transport,
    mutations,
    /** Live subscriptions of `fn` (their args). */
    live: (fn: string) => [...subs].filter((s) => s.fn === fn).map((s) => s.args),
    /** New result for every subscription of `fn` (and the next ones). */
    push(fn: string, value: Json | ((args: Args) => Json)) {
      failures.delete(fn);
      values.set(fn, value);
      for (const s of [...subs]) if (s.fn === fn) s.onResult(valueOf(fn, s.args)!, ++commit);
    },
    fail(fn: string, message: string) {
      failures.set(fn, message);
      for (const s of [...subs]) if (s.fn === fn) s.onError?.(message);
    },
    /** What a mutation answers: a value, or a thrown engine message. */
    reply(fn: string, handler: (args: Args) => Promise<Json> | Json) {
      replies.set(fn, async (args) => await handler(args));
    },
  };
}

export function memoryStore() {
  let value: string | null = null;
  const listeners = new Set<(v: string | null) => void>();
  return {
    get: () => value,
    set(v: string | null) {
      if (v === value) return;
      value = v;
      for (const l of [...listeners]) l(v);
    },
    subscribe(l: (v: string | null) => void) {
      listeners.add(l);
      return () => {
        listeners.delete(l);
      };
    },
  };
}
