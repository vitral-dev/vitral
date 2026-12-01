// `queueWhileDisconnected`: mutations requested while the socket is down. A fake server that can
// be shut down and started again on the same port.
import { afterEach, expect, test } from "bun:test";
import { VitralClient, VitralMutationError, type VitralMutationErrorCode } from "./vitral";

type Msg = { type: string; id: string; fn?: string; args?: any; token?: string | null };

function server(opts: { swallowMutations?: boolean } = {}) {
  let commit = 1;
  const applied: unknown[] = [];
  const subs = new Map<string, { ws: any; id: string }>();
  let srv: ReturnType<typeof Bun.serve> | null = null;
  let port = 0;
  const state = { swallow: opts.swallowMutations ?? false };
  let subscribes = 0;
  const push = () => {
    for (const s of subs.values()) s.ws.send(JSON.stringify({ type: "result", id: s.id, commit, result: applied }));
  };
  const start = () => {
    srv = Bun.serve({
      port,
      fetch(req, s) {
        if (s.upgrade(req)) return;
        return new Response("no", { status: 400 });
      },
      websocket: {
        message(ws, raw) {
          const m = JSON.parse(String(raw)) as Msg;
          if (m.type === "authenticate") {
            for (const [k, s] of subs) if (s.ws === ws) subs.delete(k);
            ws.send(JSON.stringify({ type: "authenticated", id: m.id, identity: null }));
          } else if (m.type === "subscribe") {
            subscribes += 1;
            subs.set(m.id, { ws, id: m.id });
            ws.send(JSON.stringify({ type: "result", id: m.id, commit, result: applied }));
          } else if (m.type === "unsubscribe") {
            subs.delete(m.id);
          } else if (m.type === "mutation") {
            // Simulates the engine applying it while the response never arrives (it drops first).
            applied.push(m.args.n);
            commit += 1;
            if (state.swallow) return;
            ws.send(JSON.stringify({ type: "mutation_ok", id: m.id, commit, result: m.args.n }));
            push();
          }
        },
        close(ws) {
          for (const [k, s] of subs) if (s.ws === ws) subs.delete(k);
        },
      },
    });
    port = srv.port;
  };
  start();
  return {
    get url() {
      return `ws://127.0.0.1:${port}/`;
    },
    applied,
    state,
    get subscribes() {
      return subscribes;
    },
    stop: () => {
      srv?.stop(true);
      srv = null;
      subs.clear();
    },
    start,
  };
}

const until = async (pred: () => boolean, ms = 5000) => {
  const t = Date.now();
  while (!pred()) {
    if (Date.now() - t > ms) throw new Error("timeout");
    await Bun.sleep(10);
  }
};

/** After seeing the reconnect's `subscribe`, a margin for a mutation that would have gone out. */
const QUEUE_MARGIN_MS = 100;

function expectMutationError(err: unknown, code: VitralMutationErrorCode, maybeApplied: boolean, message: string) {
  expect(err).toBeInstanceOf(VitralMutationError);
  const error = err as VitralMutationError;
  expect(error.code).toBe(code);
  expect(error.maybeApplied).toBe(maybeApplied);
  expect(error.message).toBe(message);
}

/** Starts the server and waits for the client to subscribe again. */
async function reconnected(s: { subscribes: number; start: () => void }) {
  const mark = s.subscribes;
  s.start();
  await until(() => s.subscribes > mark);
}

// Pending unsubscribes: a client with a live subscription reconnects forever against a dead
// port and adds sockets to the process-wide WebSocket (vitral.test.ts counts them).
const pendingUnsubs: (() => void)[] = [];

afterEach(() => {
  for (const unsub of pendingUnsubs.splice(0)) unsub();
});

function client(url: string, opts?: ConstructorParameters<typeof VitralClient>[1]) {
  const c = new VitralClient(url, opts);
  c.setAuth(() => "tok");
  const seen: unknown[][] = [];
  pendingUnsubs.push(c.subscribe("list", {}, (r) => seen.push(r as unknown[])));
  return { c, seen };
}

test("disabled (default): a mutation while the socket is down is rejected and not applied", async () => {
  const s = server();
  const { c, seen } = client(s.url);
  await until(() => seen.length > 0);
  s.stop();
  await Bun.sleep(50);
  const err = await c.mutation("add", { n: 1 }).catch((e) => e);
  expect(err).toBeInstanceOf(Error);
  expect(err).not.toBeInstanceOf(VitralMutationError);
  expect(err.message).toBe("disconnected");
  await reconnected(s);
  await Bun.sleep(QUEUE_MARGIN_MS);
  expect(s.applied).toEqual([]);
  s.stop();
});

test("enabled: it is queued, sent in order on reconnect, and resolves the original promise", async () => {
  const s = server();
  const { c, seen } = client(s.url, { queueWhileDisconnected: true });
  await until(() => seen.length > 0);
  s.stop();
  await Bun.sleep(50);
  const ps = [c.mutation("add", { n: 1 }), c.mutation("add", { n: 2 }), c.mutation("add", { n: 3 })];
  // The server is still down: nothing to apply. The sleep only covers one reconnect attempt.
  await Bun.sleep(600);
  expect(s.applied).toEqual([]);
  s.start();
  expect(await Promise.all(ps)).toEqual([1, 2, 3]);
  expect(s.applied).toEqual([1, 2, 3]);
  // A new one after reconnecting does not jump ahead, and nothing is duplicated.
  expect(await c.mutation("add", { n: 4 })).toBe(4);
  expect(s.applied).toEqual([1, 2, 3, 4]);
  await until(() => JSON.stringify(seen.at(-1)) === "[1,2,3,4]");
  s.stop();
});

test("enabled: a mutation that already left without a response is NOT retried (maybeApplied)", async () => {
  const s = server({ swallowMutations: true });
  const { c, seen } = client(s.url, { queueWhileDisconnected: true });
  await until(() => seen.length > 0);
  const p = c.mutation("add", { n: 7 });
  await until(() => s.applied.length === 1);
  s.stop();
  const err = await p.catch((e) => e);
  expectMutationError(err, "disconnected", true, "disconnected");
  s.state.swallow = false;
  await reconnected(s);
  await Bun.sleep(QUEUE_MARGIN_MS);
  expect(s.applied).toEqual([7]);
  s.stop();
});

test("enabled: queue limit", async () => {
  const s = server();
  const { c, seen } = client(s.url, { queueWhileDisconnected: true, maxQueued: 2 });
  await until(() => seen.length > 0);
  s.stop();
  await Bun.sleep(50);
  const a = c.mutation("add", { n: 1 });
  const b = c.mutation("add", { n: 2 });
  const overflow = await c.mutation("add", { n: 3 }).catch((e) => e);
  expectMutationError(overflow, "queue_full", false, "mutation queue full (2)");
  s.start();
  expect(await Promise.all([a, b])).toEqual([1, 2]);
  expect(s.applied).toEqual([1, 2]);
  s.stop();
});

test("enabled: the deadline expires and it is not sent afterwards", async () => {
  const s = server();
  const { c, seen } = client(s.url, { queueWhileDisconnected: true, queueTimeoutMs: 300 });
  await until(() => seen.length > 0);
  s.stop();
  await Bun.sleep(50);
  const err = await c.mutation("add", { n: 9 }).catch((e) => e);
  expectMutationError(err, "queue_timeout", false, "mutation not sent after 300 ms");
  await reconnected(s);
  await Bun.sleep(QUEUE_MARGIN_MS);
  expect(s.applied).toEqual([]);
  s.stop();
});

test("enabled: with no subscriptions, the queue reconnects on its own", async () => {
  const s = server();
  const c = new VitralClient(s.url, { queueWhileDisconnected: true });
  c.setAuth(() => "tok");
  expect(await c.mutation("add", { n: 1 })).toBe(1);
  s.stop();
  await Bun.sleep(50);
  const p = c.mutation("add", { n: 2 });
  await Bun.sleep(500);
  s.start();
  expect(await p).toBe(2);
  expect(s.applied).toEqual([1, 2]);
  s.stop();
});

test("enabled: changing the session rejects what the previous one queued", async () => {
  const s = server();
  const { c, seen } = client(s.url, { queueWhileDisconnected: true });
  await until(() => seen.length > 0);
  s.stop();
  await Bun.sleep(50);
  const p = c.mutation("add", { n: 5 });
  c.setAuth(() => "other");
  const err = await p.catch((e) => e);
  expectMutationError(err, "session_changed", false, "the session changed before sending the mutation");
  await reconnected(s);
  await Bun.sleep(QUEUE_MARGIN_MS);
  expect(s.applied).toEqual([]);
  s.stop();
});

test("enabled: unsubscribing the last query does not cancel the queue's reconnect", async () => {
  const RealWebSocket = globalThis.WebSocket;
  let closes = 0;
  class ClosingSocket extends RealWebSocket {
    constructor(url: string | URL, protocols?: string | string[]) {
      super(url, protocols);
      this.addEventListener("close", () => {
        closes += 1;
      });
    }
  }
  globalThis.WebSocket = ClosingSocket as typeof WebSocket;
  const s = server();
  try {
    const c = new VitralClient(s.url, { queueWhileDisconnected: true });
    c.setAuth(() => "tok");
    const seen: unknown[][] = [];
    const unsub = c.subscribe("list", {}, (r) => seen.push(r as unknown[]));
    pendingUnsubs.push(unsub);
    await until(() => seen.length > 0);
    const closedAtStop = closes;
    s.stop();
    // The close of the session's socket, then the close of the attempt the queued mutation opens.
    // By the second close, the reconnect timer is already scheduled.
    await until(() => closes > closedAtStop);
    const p = c.mutation("add", { n: 4 });
    await until(() => closes > closedAtStop + 1);
    unsub();
    s.start();
    expect(await p).toBe(4);
    expect(s.applied).toEqual([4]);
  } finally {
    globalThis.WebSocket = RealWebSocket;
    s.stop();
  }
});

test("enabled: what was already sent (maybeApplied) is not duplicated and the queued one goes out after it", async () => {
  const s = server({ swallowMutations: true });
  const { c, seen } = client(s.url, { queueWhileDisconnected: true });
  await until(() => seen.length > 0);
  const p1 = c.mutation("add", { n: 1 });
  // The rejection arrives on close, before this test awaits it: the catch goes first.
  const done1 = p1.catch((e) => e);
  await until(() => s.applied.length === 1);
  s.stop();
  await Bun.sleep(50);
  const p2 = c.mutation("add", { n: 2 });
  const err = await done1;
  expectMutationError(err, "disconnected", true, "disconnected");
  s.state.swallow = false;
  s.start();
  expect(await p2).toBe(2);
  expect(s.applied).toEqual([1, 2]);
  s.stop();
});

test("enabled: the optimistic layer shows while queued and is removed when the commit arrives", async () => {
  const s = server();
  const { c, seen } = client(s.url, { queueWhileDisconnected: true });
  await until(() => seen.length > 0);
  s.stop();
  await Bun.sleep(50);
  const p = c.mutation("add", { n: 1 }, {
    optimisticUpdate: (store) => store.setQuery("list", {}, [100]),
  });
  await until(() => JSON.stringify(seen.at(-1)) === "[100]");
  s.start();
  expect(await p).toBe(1);
  await until(() => JSON.stringify(seen.at(-1)) === "[1]");
  expect(s.applied).toEqual([1]);
  s.stop();
});

test("enabled: the optimistic layer is removed if the deadline expires", async () => {
  const s = server();
  const { c, seen } = client(s.url, { queueWhileDisconnected: true, queueTimeoutMs: 200 });
  await until(() => seen.length > 0);
  s.stop();
  await Bun.sleep(50);
  const p = c.mutation("add", { n: 9 }, {
    optimisticUpdate: (store) => store.setQuery("list", {}, [100]),
  });
  await until(() => JSON.stringify(seen.at(-1)) === "[100]");
  const err = await p.catch((e) => e);
  expectMutationError(err, "queue_timeout", false, "mutation not sent after 200 ms");
  await until(() => JSON.stringify(seen.at(-1)) === "[]");
  await reconnected(s);
  await Bun.sleep(QUEUE_MARGIN_MS);
  expect(s.applied).toEqual([]);
  s.stop();
});

test("enabled: the layer of the one that does not fit is removed and the queued one stays until the commit", async () => {
  const s = server();
  const { c, seen } = client(s.url, { queueWhileDisconnected: true, maxQueued: 1 });
  await until(() => seen.length > 0);
  s.stop();
  await Bun.sleep(50);
  const p = c.mutation("add", { n: 1 }, {
    optimisticUpdate: (store) => store.setQuery("list", {}, [100]),
  });
  await until(() => JSON.stringify(seen.at(-1)) === "[100]");
  const err = await c
    .mutation("add", { n: 2 }, {
      optimisticUpdate: (store) => store.setQuery("list", {}, [200]),
    })
    .catch((e) => e);
  expectMutationError(err, "queue_full", false, "mutation queue full (1)");
  expect(seen.at(-1)).toEqual([100]);
  s.start();
  expect(await p).toBe(1);
  await until(() => JSON.stringify(seen.at(-1)) === "[1]");
  expect(s.applied).toEqual([1]);
  s.stop();
});

test("enabled: during authentication a new mutation does not jump ahead of the queue", async () => {
  const s = server();
  const c = new VitralClient(s.url, { queueWhileDisconnected: true });
  let fetches = 0;
  let release: () => void = () => {};
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  c.setAuth(async () => {
    fetches += 1;
    if (fetches > 1) await gate;
    return "tok";
  });
  const seen: unknown[][] = [];
  pendingUnsubs.push(c.subscribe("list", {}, (r) => seen.push(r as unknown[])));
  await until(() => seen.length > 0);
  expect(fetches).toBe(1);
  s.stop();
  await Bun.sleep(50);
  const p1 = c.mutation("add", { n: 1 });
  const p2 = c.mutation("add", { n: 2 });
  // The attempt against the closed port finishes before the server starts again.
  await Bun.sleep(200);
  s.start();
  await until(() => fetches >= 2);
  const p3 = c.mutation("add", { n: 3 });
  await Bun.sleep(50);
  expect(s.applied).toEqual([]);
  release();
  expect(await Promise.all([p1, p2, p3])).toEqual([1, 2, 3]);
  expect(s.applied).toEqual([1, 2, 3]);
  s.stop();
});

test("non-finite options: default cap and bounded deadline", async () => {
  const s = server();
  s.stop();

  const fillWith = async (maxQueued: number) => {
    const c = new VitralClient(s.url, { queueWhileDisconnected: true, maxQueued });
    c.setAuth(() => "tok");
    const queued: Promise<unknown>[] = [];
    for (let n = 0; n < 100; n++) queued.push(c.mutation("add", { n }).catch((e) => e));
    const full = await c.mutation("add", { n: 100 }).catch((e) => e);
    expectMutationError(full, "queue_full", false, "mutation queue full (100)");
    c.setAuth(() => "other");
    const results = await Promise.all(queued);
    for (const result of results) {
      expectMutationError(result, "session_changed", false, "the session changed before sending the mutation");
    }
  };
  await fillWith(Number.NaN);
  await fillWith(Number.POSITIVE_INFINITY);

  const neverFires = async (queueTimeoutMs: number) => {
    const c = new VitralClient(s.url, { queueWhileDisconnected: true, queueTimeoutMs });
    c.setAuth(() => "tok");
    let settled = false;
    const p = c.mutation("add", { n: 1 }).then(
      () => {
        settled = true;
      },
      () => {
        settled = true;
      },
    );
    await Bun.sleep(80);
    expect(settled).toBe(false);
    c.setAuth(() => "other");
    await p;
  };
  await neverFires(Number.NaN);
  await neverFires(Number.POSITIVE_INFINITY);
  await neverFires(2_147_483_648);

  const c = new VitralClient(s.url, { queueWhileDisconnected: true, queueTimeoutMs: 0 });
  c.setAuth(() => "tok");
  const err = await c.mutation("add", { n: 1 }).catch((e) => e);
  expectMutationError(err, "queue_timeout", false, "mutation not sent after 1 ms");
});

