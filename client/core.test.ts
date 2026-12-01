// Client without the engine: an in-memory fake WebSocket server.
import { afterEach, expect, test } from "bun:test";
import { PaginatedQuery, VitralClient, VitralMutationError, jwtExpiryMs, makeApi, setKeyCryptoForTests, type Json } from "./vitral";

type Msg = { type: string; id: string; fn?: string; args?: any; token?: string | null };

function fakeServer(opts: { mutationDelay?: number; failMutations?: boolean; acceptToken?: (t: string) => boolean } = {}) {
  let commit = 1;
  let items: number[] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
  const subs = new Map<string, { ws: any; id: string; fn: string; args: any }>();
  const auths: (string | null)[] = [];
  const tokenOf = new Map<any, string | null>();
  const mutations: { token: string | null; n: unknown }[] = [];
  const subscribes: string[] = [];
  // Connections with an expired token and connections with no session (after expiring), as in `src/server.rs`.
  const expiredConns = new Set<any>();
  const unauthenticated = new Set<any>();
  const conns = new Set<any>();
  const view = (fn: string, args: any): Json => {
    if (fn === "list") return items;
    if (fn === "page") {
      const { numItems, cursor } = args.paginationOpts;
      const start = cursor === null ? 0 : items.indexOf(Number(cursor)) + 1;
      const page = items.slice(start, start + numItems);
      return { page, isDone: start + numItems >= items.length, continueCursor: String(page[page.length - 1] ?? cursor ?? "") };
    }
    return null;
  };
  const push = () => {
    for (const s of subs.values()) s.ws.send(JSON.stringify({ type: "result", id: s.id, commit, result: view(s.fn, s.args) }));
  };
  const server = Bun.serve({
    port: 0,
    fetch(req, srv) {
      if (srv.upgrade(req)) return;
      return new Response("no", { status: 400 });
    },
    websocket: {
      open(ws) {
        conns.add(ws);
      },
      close(ws) {
        conns.delete(ws);
      },
      message(ws, raw) {
        const m = JSON.parse(String(raw)) as Msg;
        if (m.type === "authenticate") {
          auths.push(m.token ?? null);
          tokenOf.set(ws, m.token ?? null);
          expiredConns.delete(ws);
          unauthenticated.delete(ws);
          // Like the engine: authenticate drops every subscription on that connection.
          for (const [key, sub] of subs) if (sub.ws === ws) subs.delete(key);
          const ok = m.token == null || (opts.acceptToken ? opts.acceptToken(m.token) : true);
          ws.send(JSON.stringify(ok ? { type: "authenticated", id: m.id, identity: m.token ? { subject: "u" } : null } : { type: "error", id: m.id, message: "invalid token" }));
          return;
        }
        if ((m.type === "subscribe" || m.type === "mutation") && unauthenticated.has(ws)) {
          ws.send(JSON.stringify({ type: "error", id: m.id, message: "not authenticated" }));
          return;
        }
        if ((m.type === "subscribe" || m.type === "mutation") && expiredConns.has(ws)) {
          // `src/server.rs`: the message does not run, and the connection is left with no session and no subscriptions.
          expiredConns.delete(ws);
          unauthenticated.add(ws);
          for (const [key, sub] of subs) if (sub.ws === ws) subs.delete(key);
          ws.send(JSON.stringify({ type: "error", id: m.id, message: "token expired" }));
          return;
        }
        if (m.type === "subscribe") {
          subscribes.push(m.id);
          subs.set(m.id, { ws, id: m.id, fn: m.fn!, args: m.args });
          ws.send(JSON.stringify({ type: "result", id: m.id, commit, result: view(m.fn!, m.args) }));
          return;
        }
        if (m.type === "unsubscribe") {
          subs.delete(m.id);
          return;
        }
        if (m.type === "mutation") {
          mutations.push({ token: tokenOf.get(ws) ?? null, n: m.args?.n });
          setTimeout(() => {
            if (opts.failMutations) {
              ws.send(JSON.stringify({ type: "error", id: m.id, message: "no" }));
              return;
            }
            items = [...items, m.args.n];
            commit += 1;
            ws.send(JSON.stringify({ type: "mutation_ok", id: m.id, commit, result: null }));
            push();
          }, opts.mutationDelay ?? 50);
        }
      },
    },
  });
  return {
    url: `ws://127.0.0.1:${server.port}/`,
    auths,
    mutations,
    subscribes,
    /** Live subscriptions on the server. */
    live: () => subs.size,
    insertFront(n: number) {
      items = [n, ...items];
      commit += 1;
      push();
    },
    /** Like the engine's `expire_subscriptions`: one `token expired` per subscription, and they are dropped. */
    expireSubs() {
      for (const [key, sub] of [...subs]) {
        subs.delete(key);
        sub.ws.send(JSON.stringify({ type: "error", id: sub.id, message: "token expired" }));
      }
    },
    /** Every connection's token expired: the next `subscribe` or `mutation` gets `token expired`. */
    expireConns() {
      for (const ws of conns) expiredConns.add(ws);
    },
    stop: () => server.stop(true),
  };
}

async function until(pred: () => boolean, ms = 3000) {
  const start = Date.now();
  while (!pred()) {
    if (Date.now() - start > ms) throw new Error("timeout");
    await Bun.sleep(5);
  }
}

// Pending unsubscribes: a client with a live subscription reconnects forever against a dead
// port and adds sockets to the process-wide WebSocket (vitral.test.ts counts them).
const pendingUnsubs: (() => void)[] = [];

afterEach(() => {
  for (const unsub of pendingUnsubs.splice(0)) unsub();
});

test("makeApi returns named refs", () => {
  const api = makeApi<{ "crm:add": unknown; list: unknown }>();
  expect(api["crm:add"].name).toBe("crm:add");
  expect(api.list.name).toBe("list");
});

test("optimistic: shows immediately and the server value stays", async () => {
  const srv = fakeServer({ mutationDelay: 80 });
  const c = new VitralClient(srv.url);
  const seen: Json[] = [];
  pendingUnsubs.push(c.subscribe("list", {}, (v) => seen.push(v)));
  await until(() => seen.length === 1);
  const done = c.mutation("add", { n: 11 }, {
    optimisticUpdate: (store, args) => {
      const cur = store.getQuery("list", {}) as number[];
      store.setQuery("list", {}, [...cur, args.n as number]);
    },
  });
  await until(() => seen.length === 2);
  expect((seen[1] as number[]).at(-1)).toBe(11);
  await done;
  await Bun.sleep(100);
  // The server result equals the optimistic one, so it is not delivered again.
  expect(seen.length).toBe(2);
  expect((seen.at(-1) as number[]).length).toBe(11);
  srv.stop();
});

test("optimistic: if the mutation fails, it rolls back", async () => {
  const srv = fakeServer({ failMutations: true });
  const c = new VitralClient(srv.url);
  const seen: Json[] = [];
  pendingUnsubs.push(c.subscribe("list", {}, (v) => seen.push(v)));
  await until(() => seen.length === 1);
  const done = c.mutation("add", { n: 99 }, {
    optimisticUpdate: (store) => store.setQuery("list", {}, [99]),
  });
  await until(() => seen.length === 2);
  expect(seen[1]).toEqual([99]);
  await expect(done).rejects.toThrow("no");
  await until(() => seen.length === 3);
  expect((seen[2] as number[]).length).toBe(10);
  srv.stop();
});

test("pagination: loadMore and re-chaining without duplicates or gaps", async () => {
  const srv = fakeServer();
  const c = new VitralClient(srv.url);
  let state = { results: [] as number[], status: "" };
  const q = new PaginatedQuery<number>(c, "page", {}, 3, (s) => (state = s as any));
  pendingUnsubs.push(() => q.dispose());
  await until(() => state.status === "CanLoadMore");
  expect(state.results).toEqual([1, 2, 3]);
  q.loadMore(3);
  await until(() => state.results.length === 6);
  expect(state.results).toEqual([1, 2, 3, 4, 5, 6]);
  srv.insertFront(0);
  await until(() => state.status === "CanLoadMore" && state.results[0] === 0 && state.results.length === 6);
  expect(state.results).toEqual([0, 1, 2, 3, 4, 5]);
  q.loadMore(10);
  await until(() => state.status === "Exhausted");
  expect(state.results).toEqual([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
  q.dispose();
  srv.stop();
});

function jwt(expSec: number): string {
  const b = (o: object) => btoa(JSON.stringify(o)).replace(/=+$/, "").replace(/\+/g, "-").replace(/\//g, "_");
  return `${b({ alg: "none" })}.${b({ sub: "u", exp: expSec })}.x`;
}

test("auth: state, refresh before expiry, and rejected token", async () => {
  expect(jwtExpiryMs(jwt(100))).toBe(100_000);
  const srv = fakeServer({ acceptToken: (t) => t !== "bad" });
  const c = new VitralClient(srv.url);
  const states: string[] = [];
  c.onAuthChange((s) => states.push(`${s.isLoading}/${s.isAuthenticated}`));
  let calls = 0;
  const forced: boolean[] = [];
  // Short-lived token: renewed at half its lifetime (minimum 1 s).
  c.setAuth((o) => {
    calls += 1;
    forced.push(o?.forceRefresh ?? false);
    return jwt(Math.floor(Date.now() / 1000) + 2);
  });
  let last: Json = null;
  pendingUnsubs.push(
    c.subscribe("list", {}, (v) => {
      last = v;
    }),
  );
  await until(() => c.getAuthState().isAuthenticated);
  await until(() => calls >= 2, 3000);
  expect(forced[0]).toBe(false);
  expect(forced[1]).toBe(true);
  // After the refresh the subscription is still live: a server change arrives.
  await Bun.sleep(100);
  srv.insertFront(0);
  await until(() => Array.isArray(last) && (last as number[])[0] === 0, 3000);
  c.setAuth(() => "bad");
  await until(() => !c.getAuthState().isLoading && !c.getAuthState().isAuthenticated);
  expect(states).toContain("true/false");
  expect(states).toContain("false/true");
  srv.stop();
});

test("token expired during delivery: re-authenticates and resubscribes, only once", async () => {
  const srv = fakeServer();
  const c = new VitralClient(srv.url);
  const forced: boolean[] = [];
  c.setAuth((o) => {
    forced.push(o?.forceRefresh ?? false);
    return `tok${forced.length}`;
  });
  let a: Json = null;
  let b: Json = null;
  const errors: string[] = [];
  pendingUnsubs.push(c.subscribe("list", {}, (v) => (a = v), (m) => errors.push(m)));
  pendingUnsubs.push(c.subscribe("list", { other: 1 }, (v) => (b = v), (m) => errors.push(m)));
  await until(() => Array.isArray(a) && Array.isArray(b) && srv.live() === 2);
  expect(srv.subscribes.length).toBe(2);
  // The engine drops both and sends one notice for each.
  srv.expireSubs();
  expect(srv.live()).toBe(0);
  await until(() => srv.live() === 2);
  // Previously: only `authenticate`, no live subscription, and a frozen screen.
  srv.insertFront(0);
  await until(() => (a as number[])[0] === 0 && (b as number[])[0] === 0);
  await Bun.sleep(100);
  // Two notices, a single forced `authenticate`; each query is requested again once.
  expect(forced).toEqual([false, true]);
  expect(srv.auths).toEqual(["tok1", "tok2"]);
  expect(srv.subscribes.length).toBe(4);
  expect(srv.live()).toBe(2);
  // Expiring is not a query failure: `onError` is not told.
  expect(errors).toEqual([]);
  srv.stop();
});

test("token expired before the refresh timer: a single new token and a single authenticate", async () => {
  const srv = fakeServer();
  const c = new VitralClient(srv.url);
  // The forced token is slow: the refresh timer (at half-life, 1 s) fires while it is being requested.
  const waiting: (() => void)[] = [];
  let forcedCalls = 0;
  c.setAuth((o) => {
    if (!o?.forceRefresh) return jwt(Math.floor(Date.now() / 1000) + 2);
    forcedCalls += 1;
    return new Promise<string>((resolve) => waiting.push(() => resolve(jwt(Math.floor(Date.now() / 1000) + 600))));
  });
  let last: Json = null;
  const errors: string[] = [];
  pendingUnsubs.push(c.subscribe("list", {}, (v) => (last = v), (m) => errors.push(m)));
  await until(() => Array.isArray(last) && srv.live() === 1);
  // Like a tab waking up: the engine's notice arrives before the delayed timer.
  srv.expireSubs();
  await until(() => forcedCalls === 1);
  await Bun.sleep(1500);
  // Previously: the timer started another authentication on top of the one already requesting the token.
  expect(forcedCalls).toBe(1);
  for (const release of waiting.splice(0)) release();
  await until(() => srv.live() === 1);
  srv.insertFront(0);
  await until(() => (last as number[])[0] === 0);
  await Bun.sleep(100);
  expect(srv.auths.length).toBe(2);
  expect(srv.subscribes.length).toBe(2);
  expect(errors).toEqual([]);
  srv.stop();
});

test("token expired on send: the mutation is rejected, subscriptions come back, and the next one goes out with the new token", async () => {
  const srv = fakeServer();
  const c = new VitralClient(srv.url);
  let calls = 0;
  c.setAuth(() => `tok${++calls}`);
  let last: Json = null;
  const errors: string[] = [];
  pendingUnsubs.push(c.subscribe("list", {}, (v) => (last = v), (m) => errors.push(m)));
  await until(() => Array.isArray(last) && srv.live() === 1);
  srv.expireConns();
  // The engine rejects it before running it: the usual error.
  await expect(c.mutation("add", { n: 50 })).rejects.toThrow("token expired");
  // Requested right away, while re-authenticating: it goes out with the new token, without `not authenticated`.
  await c.mutation("add", { n: 51 });
  await until(() => srv.live() === 1 && (last as number[]).at(-1) === 51);
  expect(srv.mutations).toEqual([{ token: "tok2", n: 51 }]);
  expect(srv.auths).toEqual(["tok1", "tok2"]);
  expect(srv.subscribes.length).toBe(2);
  expect(errors).toEqual([]);
  srv.stop();
});

test("fetchToken that throws on connect: does not close the session, reports, and retries", async () => {
  const srv = fakeServer();
  const c = new VitralClient(srv.url);
  const heard: string[] = [];
  c.onAuthError((m) => heard.push(m));
  let calls = 0;
  c.setAuth(() => {
    calls += 1;
    if (calls <= 2) throw new Error("network down");
    return "tok";
  });
  const states: string[] = [];
  c.onAuthChange((s) => states.push(`${s.isLoading}/${s.isAuthenticated}`));
  let last: Json = null;
  pendingUnsubs.push(c.subscribe("list", {}, (v) => (last = v)));
  await until(() => c.getAuthState().isAuthenticated && Array.isArray(last), 4000);
  // Previously: `token: null` (sign out) and the query ran without a user.
  expect(srv.auths).toEqual(["tok"]);
  expect(calls).toBe(3);
  expect(heard).toEqual(["could not get the token: network down", "could not get the token: network down"]);
  // It kept loading until it had the token: it never went through "no session".
  expect(states).toEqual(["true/false", "false/true"]);
  srv.stop();
});

test("fetchToken that throws on renewal: the session and subscriptions continue with the previous token", async () => {
  const srv = fakeServer();
  const c = new VitralClient(srv.url);
  const heard: string[] = [];
  c.onAuthError((m) => heard.push(m));
  let failing = true;
  let issued = 0;
  // Short-lived token: the forced refresh happens at half-life (1 s).
  c.setAuth((o) => {
    if (o?.forceRefresh && failing) throw new Error("network down");
    issued += 1;
    return jwt(Math.floor(Date.now() / 1000) + 2 + issued);
  });
  let last: Json = null;
  pendingUnsubs.push(c.subscribe("list", {}, (v) => (last = v)));
  await until(() => c.getAuthState().isAuthenticated && Array.isArray(last));
  await until(() => heard.length >= 1, 3000);
  // While retrying, the subscription is still live: a server change arrives.
  srv.insertFront(0);
  await until(() => (last as number[])[0] === 0);
  expect(srv.auths.length).toBe(1);
  expect(srv.auths).not.toContain(null);
  expect(c.getAuthState()).toEqual({ isLoading: false, isAuthenticated: true });
  failing = false;
  await until(() => srv.auths.length === 2, 3000);
  // With the new token, it resubscribes and stays up to date.
  await until(() => srv.live() === 1);
  srv.insertFront(-1);
  await until(() => (last as number[])[0] === -1);
  expect(srv.auths).not.toContain(null);
  expect(c.getAuthState()).toEqual({ isLoading: false, isAuthenticated: true });
  srv.stop();
});

test("a queued mutation is not sent with another user's session", async () => {
  const srv = fakeServer();
  const c = new VitralClient(srv.url);
  // A is slow to provide its token: the mutation stays queued.
  c.setAuth(async () => {
    await Bun.sleep(200);
    return "token-a";
  });
  pendingUnsubs.push(c.subscribe("list", {}, () => {}));
  const fromA = c.mutation("add", { n: 99 });
  const rejected = fromA.then(
    () => "ok",
    (e: Error) => e.message,
  );
  await Bun.sleep(20);
  c.setAuth(() => "token-b");
  expect(await rejected).toContain("session changed");
  await until(() => c.getAuthState().isAuthenticated);
  // B does send its own, with its credential.
  await c.mutation("add", { n: 7 });
  expect(srv.mutations).toEqual([{ token: "token-b", n: 7 }]);
  srv.stop();
});

/** Server that announces idempotency (or not). The first mutation gets no response. */
function idemServer(opts: { idempotency: boolean; closeOnMutation: boolean }) {
  const mutations: { key?: string }[] = [];
  const open: { close: () => void }[] = [];
  const server = Bun.serve({
    port: 0,
    fetch(req, srv) {
      if (srv.upgrade(req)) return;
      return new Response("no", { status: 400 });
    },
    websocket: {
      open(ws) {
        open.push(ws);
      },
      close(ws) {
        const index = open.indexOf(ws);
        if (index >= 0) open.splice(index, 1);
      },
      message(ws, raw) {
        const m = JSON.parse(String(raw)) as {
          type: string;
          id: string;
          idempotencyKey?: string;
        };
        if (m.type === "authenticate") {
          const body: Record<string, unknown> = {
            type: "authenticated",
            id: m.id,
            identity: { subject: "u" },
          };
          if (opts.idempotency) body.idempotency = true;
          ws.send(JSON.stringify(body));
          return;
        }
        if (m.type === "subscribe") {
          ws.send(JSON.stringify({ type: "result", id: m.id, commit: 1, result: [] }));
          return;
        }
        if (m.type === "mutation") {
          mutations.push({ key: m.idempotencyKey });
          if (opts.closeOnMutation && mutations.length === 1) {
            ws.close();
            return;
          }
          if (!opts.closeOnMutation) return;
          ws.send(JSON.stringify({ type: "mutation_ok", id: m.id, commit: 2, result: { ok: true } }));
        }
      },
    },
  });
  return {
    url: `ws://127.0.0.1:${server.port}/`,
    mutations,
    closeAll() {
      for (const ws of [...open]) ws.close();
    },
    stop: () => server.stop(true),
  };
}

async function ready(c: VitralClient) {
  let n = 0;
  const unsub = c.subscribe("list", {}, () => {
    n += 1;
  });
  pendingUnsubs.push(unsub);
  await until(() => n > 0, 4000);
  return unsub;
}

test("resends the same idempotencyKey and the promise resolves once", async () => {
  const s = idemServer({ idempotency: true, closeOnMutation: true });
  const c = new VitralClient(s.url, { queueWhileDisconnected: true });
  c.setAuth(() => "tok");
  const unsub = await ready(c);
  let resolved = 0;
  const value = await c.mutation("add", { n: 1 }).then((result) => {
    resolved += 1;
    return result;
  });
  expect(value).toEqual({ ok: true });
  expect(s.mutations.length).toBe(2);
  expect(s.mutations[0].key).toBeTruthy();
  expect(s.mutations[1].key).toBe(s.mutations[0].key);
  await Bun.sleep(200);
  expect(resolved).toBe(1);
  unsub();
  s.stop();
});

test("without the idempotency flag, what was already sent is rejected with maybeApplied", async () => {
  const s = idemServer({ idempotency: false, closeOnMutation: true });
  const c = new VitralClient(s.url, { queueWhileDisconnected: true });
  c.setAuth(() => "tok");
  const unsub = await ready(c);
  const err = await c.mutation("add", { n: 1 }).catch((error: unknown) => error);
  expect(err).toBeInstanceOf(VitralMutationError);
  const mut = err as VitralMutationError;
  expect(mut.maybeApplied).toBe(true);
  expect(mut.code).toBe("disconnected");
  await Bun.sleep(900);
  expect(s.mutations.length).toBe(1);
  unsub();
  s.stop();
});

test("changing the session before the close rejects with maybeApplied and does not resend", async () => {
  const s = idemServer({ idempotency: true, closeOnMutation: false });
  const c = new VitralClient(s.url, { queueWhileDisconnected: true });
  c.setAuth(() => "tok");
  const unsub = await ready(c);
  const pending = c.mutation("add", { n: 1 });
  await until(() => s.mutations.length === 1, 4000);
  c.setAuth(() => "other");
  s.closeAll();
  const err = await pending.catch((error: unknown) => error);
  expect(err).toBeInstanceOf(VitralMutationError);
  expect((err as VitralMutationError).maybeApplied).toBe(true);
  await Bun.sleep(900);
  expect(s.mutations.length).toBe(1);
  unsub();
  s.stop();
});

test("changing the session after the close rejects with maybeApplied and does not resend", async () => {
  const s = idemServer({ idempotency: true, closeOnMutation: false });
  const c = new VitralClient(s.url, { queueWhileDisconnected: true });
  c.setAuth(() => "tok");
  const unsub = await ready(c);
  const pending = c.mutation("add", { n: 1 });
  await until(() => s.mutations.length === 1, 4000);
  s.closeAll();
  await Bun.sleep(50);
  c.setAuth(() => "other");
  const err = await pending.catch((error: unknown) => error);
  expect(err).toBeInstanceOf(VitralMutationError);
  expect((err as VitralMutationError).maybeApplied).toBe(true);
  await Bun.sleep(900);
  expect(s.mutations.length).toBe(1);
  unsub();
  s.stop();
});

/** Replaces only the key's crypto. The global one stays for the WebSocket. */
async function withKeyCrypto<T>(value: Crypto | undefined, run: () => Promise<T>): Promise<T> {
  setKeyCryptoForTests(() => value);
  try {
    return await run();
  } finally {
    setKeyCryptoForTests(undefined);
  }
}

test("without randomUUID the option still works and resends the same key", async () => {
  const saved = globalThis.crypto;
  await withKeyCrypto({ getRandomValues: saved.getRandomValues.bind(saved) } as Crypto, async () => {
    const s = idemServer({ idempotency: true, closeOnMutation: true });
    const c = new VitralClient(s.url, { queueWhileDisconnected: true });
    c.setAuth(() => "tok");
    const unsub = await ready(c);
    const value = await c.mutation("add", { n: 1 });
    expect(value).toEqual({ ok: true });
    expect(s.mutations.length).toBe(2);
    expect(s.mutations[0].key).toMatch(/^[0-9a-f]{32}$/);
    expect(s.mutations[1].key).toBe(s.mutations[0].key);
    unsub();
    s.stop();
  });
});

test("without randomUUID or getRandomValues no key is sent and nothing is resent", async () => {
  await withKeyCrypto({} as Crypto, async () => {
    const s = idemServer({ idempotency: true, closeOnMutation: true });
    const c = new VitralClient(s.url, { queueWhileDisconnected: true });
    c.setAuth(() => "tok");
    const unsub = await ready(c);
    const err = await c.mutation("add", { n: 1 }).catch((error: unknown) => error);
    expect(err).toBeInstanceOf(VitralMutationError);
    const mut = err as VitralMutationError;
    expect(mut.code).toBe("disconnected");
    expect(mut.maybeApplied).toBe(true);
    expect(s.mutations.length).toBe(1);
    expect(s.mutations[0].key).toBeUndefined();
    await Bun.sleep(900);
    expect(s.mutations.length).toBe(1);
    unsub();
    s.stop();
  });
});

test("the resend expires with maybeApplied and the layer is removed if the server stays down", async () => {
  const s = idemServer({ idempotency: true, closeOnMutation: true });
  const c = new VitralClient(s.url, { queueWhileDisconnected: true, queueTimeoutMs: 250 });
  c.setAuth(() => "tok");
  const seen: unknown[] = [];
  const unsub = c.subscribe("list", {}, (result) => seen.push(result));
  pendingUnsubs.push(unsub);
  await until(() => seen.length > 0, 4000);
  const pending = c.mutation("add", { n: 1 }, {
    optimisticUpdate: (store) => store.setQuery("list", {}, [100]),
  });
  expect(seen.at(-1)).toEqual([100]);
  await until(() => s.mutations.length === 1, 4000);
  const closedAt = Date.now();
  s.stop();
  const err = await pending.catch((error: unknown) => error);
  expect(Date.now() - closedAt).toBeGreaterThanOrEqual(150);
  expect(err).toBeInstanceOf(VitralMutationError);
  const mut = err as VitralMutationError;
  expect(mut.code).toBe("disconnected");
  expect(mut.maybeApplied).toBe(true);
  expect(mut.message).toBe("disconnected");
  await until(() => JSON.stringify(seen.at(-1)) === "[]", 1000);
  expect(s.mutations.length).toBe(1);
  unsub();
});

test("onAuthError: reports the authenticate error and a NOT_LOGGED_IN from a subscription or mutation", async () => {
  // Its own server: rejects the "bad" token, and with "signed-out" answers NOT_LOGGED_IN to everything.
  const tokenOf = new Map<unknown, string | null>();
  const server = Bun.serve({
    port: 0,
    fetch(req, srv) {
      if (srv.upgrade(req)) return;
      return new Response("no", { status: 400 });
    },
    websocket: {
      message(ws, raw) {
        const m = JSON.parse(String(raw)) as Msg;
        if (m.type === "authenticate") {
          tokenOf.set(ws, m.token ?? null);
          const ok = m.token !== "bad";
          ws.send(
            JSON.stringify(
              ok ? { type: "authenticated", id: m.id, identity: null } : { type: "error", id: m.id, message: "invalid token" },
            ),
          );
          return;
        }
        const closed = tokenOf.get(ws) === "signed-out";
        if (m.type === "subscribe") {
          ws.send(
            JSON.stringify(
              closed ? { type: "error", id: m.id, message: "NOT_LOGGED_IN" } : { type: "result", id: m.id, commit: 1, result: [] },
            ),
          );
          return;
        }
        if (m.type === "mutation") {
          ws.send(JSON.stringify({ type: "error", id: m.id, message: closed ? "NOT_LOGGED_IN" : "other" }));
        }
      },
    },
  });
  try {
    const c = new VitralClient(`ws://127.0.0.1:${server.port}/`);
    const heard: string[] = [];
    const subErrors: string[] = [];
    const stop = c.onAuthError((message) => heard.push(message));
    // A listener that throws does not stop the others.
    const stopBad = c.onAuthError(() => {
      throw new Error("broken listener");
    });
    c.setAuth(() => "bad");
    pendingUnsubs.push(c.subscribe("list", {}, () => {}, (message) => subErrors.push(message)));
    await until(() => heard.length === 1);
    expect(heard).toEqual(["invalid token"]);
    expect(c.getAuthState()).toEqual({ isLoading: false, isAuthenticated: false });

    c.setAuth(() => "signed-out");
    await until(() => subErrors.length === 1);
    // The subscription's `onError` still receives the error, as before.
    expect(subErrors).toEqual(["NOT_LOGGED_IN"]);
    expect(heard).toEqual(["invalid token", "NOT_LOGGED_IN"]);
    await expect(c.mutation("add", { n: 1 })).rejects.toThrow("NOT_LOGGED_IN");
    expect(heard).toEqual(["invalid token", "NOT_LOGGED_IN", "NOT_LOGGED_IN"]);

    // Any other mutation error is not reported.
    c.setAuth(() => "good");
    await until(() => c.getAuthState().isAuthenticated);
    await expect(c.mutation("add", { n: 2 })).rejects.toThrow("other");
    expect(heard.length).toBe(3);

    stop();
    stopBad();
    c.setAuth(() => "bad");
    await until(() => !c.getAuthState().isLoading);
    expect(heard.length).toBe(3);
  } finally {
    for (const unsub of pendingUnsubs.splice(0)) unsub();
    server.stop(true);
  }
});

/**
 * Like the engine with `VITRAL_WS_AUTH_TIMEOUT_SECS`: a socket without an `authenticate` carrying a token
 * `deadlineMs` after opening is closed with 1008 `not authenticated`. Without a session, `subscribe` and
 * `mutation` get `not authenticated`.
 */
function authDeadlineServer(deadlineMs = 300) {
  const opened: number[] = [];
  const auths: (string | null)[] = [];
  /** `subscribe` calls that ran (with a session). */
  const served: string[] = [];
  const authed = new Set<any>();
  const conns = new Set<any>();
  const server = Bun.serve({
    port: 0,
    fetch(req, srv) {
      if (srv.upgrade(req)) return;
      return new Response("no", { status: 400 });
    },
    websocket: {
      open(ws) {
        opened.push(Date.now());
        conns.add(ws);
        setTimeout(() => {
          if (!authed.has(ws) && conns.has(ws)) ws.close(1008, "not authenticated");
        }, deadlineMs);
      },
      close(ws) {
        conns.delete(ws);
      },
      message(ws, raw) {
        const m = JSON.parse(String(raw)) as Msg;
        if (m.type === "authenticate") {
          auths.push(m.token ?? null);
          if (m.token) authed.add(ws);
          ws.send(JSON.stringify({ type: "authenticated", id: m.id, identity: m.token ? { subject: "u" } : null }));
          return;
        }
        if (m.type === "subscribe" || m.type === "mutation") {
          if (!authed.has(ws)) {
            ws.send(JSON.stringify({ type: "error", id: m.id, message: "not authenticated" }));
            return;
          }
          if (m.type === "subscribe") {
            served.push(m.id);
            ws.send(JSON.stringify({ type: "result", id: m.id, commit: 1, result: [1] }));
          }
          else ws.send(JSON.stringify({ type: "mutation_ok", id: m.id, commit: 2, result: null }));
        }
      },
    },
  });
  return {
    url: `ws://127.0.0.1:${server.port}/`,
    opened,
    auths,
    served,
    /** A network drop: the server drops every socket without the deadline reason. */
    drop() {
      for (const ws of conns) ws.close(1011, "restart");
    },
    stop: () => server.stop(true),
  };
}

test("without a credential, a 1008 close without authenticate does not reconnect; setAuth connects and resubscribes", async () => {
  const srv = authDeadlineServer();
  const c = new VitralClient(srv.url);
  let last: Json = null;
  const errors: string[] = [];
  pendingUnsubs.push(c.subscribe("list", {}, (v) => (last = v), (m) => errors.push(m)));
  await until(() => errors.length === 1 && srv.opened.length === 1);
  expect(errors).toEqual(["not authenticated"]);
  // Previously: the client opened a new socket after every close (0.4 s, 0.8 s, …), forever.
  await Bun.sleep(1500);
  expect(srv.opened.length).toBe(1);
  // Without a credential the engine would not run it: it is rejected without opening another socket.
  await expect(c.mutation("add", { n: 1 })).rejects.toThrow("not authenticated");
  expect(srv.opened.length).toBe(1);
  c.setAuth(() => "tok");
  await until(() => Array.isArray(last));
  expect(srv.opened.length).toBe(2);
  expect(srv.auths).toEqual(["tok"]);
  expect(c.getAuthState()).toEqual({ isLoading: false, isAuthenticated: true });
  await c.mutation("add", { n: 2 });
  srv.stop();
});

test("a fetchToken that returns null does not reconnect; once it returns a token, it connects", async () => {
  const srv = authDeadlineServer();
  const c = new VitralClient(srv.url);
  let signedIn = false;
  let calls = 0;
  c.setAuth(() => {
    calls += 1;
    return signedIn ? "tok" : null;
  });
  let last: Json = null;
  pendingUnsubs.push(c.subscribe("list", {}, (v) => (last = v)));
  await until(() => srv.auths.length === 1);
  expect(srv.auths).toEqual([null]);
  await Bun.sleep(1500);
  // fetchToken is asked without opening sockets.
  expect(srv.opened.length).toBe(1);
  expect(calls).toBeGreaterThan(1);
  signedIn = true;
  await until(() => Array.isArray(last), 5000);
  expect(srv.opened.length).toBe(2);
  expect(srv.auths).toEqual([null, "tok"]);
  srv.stop();
});

test("with a credential, a network drop reconnects, and so does a slow fetchToken that missed the deadline", async () => {
  const srv = authDeadlineServer();
  const c = new VitralClient(srv.url);
  let calls = 0;
  c.setAuth(async () => {
    calls += 1;
    // The first one takes longer than the server deadline: the 1008 close arrives with a credential.
    if (calls === 1) await Bun.sleep(600);
    return `tok${calls}`;
  });
  let last: Json = null;
  const errors: string[] = [];
  pendingUnsubs.push(c.subscribe("list", {}, (v) => (last = v), (m) => errors.push(m)));
  await until(() => Array.isArray(last), 4000);
  expect(srv.opened.length).toBe(2);
  expect(srv.auths).toEqual(["tok2"]);
  expect(srv.served.length).toBe(1);
  srv.drop();
  // The same result is not delivered again: what matters is that the server runs it again.
  await until(() => srv.served.length === 2, 4000);
  expect(srv.opened.length).toBe(3);
  expect(srv.auths).toEqual(["tok2", "tok3"]);
  expect(errors).toEqual([]);
  srv.stop();
});
