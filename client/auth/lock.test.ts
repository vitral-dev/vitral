// (c) Locks: Web Locks, storage lease, and in-process.
import { afterEach, expect, test } from "bun:test";
import { inProcessLock, pickLock, storageLease, webLocks } from "./lock";
import { memoryStorage } from "./storage";
import { fakeLockManager, manualEnv, rotationRounds, storageHub, type TabsSetup } from "./test/fakes";

const open: TabsSetup[] = [];
afterEach(() => {
  for (const s of open.splice(0)) s.dispose();
});

async function contend(run: (fn: () => Promise<void>) => Promise<void>, n: number) {
  let held = 0;
  let maxHeld = 0;
  const order: number[] = [];
  await Promise.all(
    Array.from({ length: n }, (_, i) =>
      run(async () => {
        held += 1;
        maxHeld = Math.max(maxHeld, held);
        await Bun.sleep(15);
        order.push(i);
        held -= 1;
      }),
    ),
  );
  return { maxHeld, order };
}

test("pickLock: locks → webLocks; shared storage → lease; otherwise in-process", () => {
  const env = manualEnv();
  const hub = storageHub();
  expect(pickLock({ locks: fakeLockManager(), storage: hub.tab(), name: "n", env }).kind).toBe("webLocks");
  expect(pickLock({ locks: undefined, storage: hub.tab(), name: "n", env }).kind).toBe("storageLease");
  expect(pickLock({ locks: null, storage: memoryStorage(), name: "n", env }).kind).toBe("inProcess");
});

test("webLocks and inProcessLock: one at a time", async () => {
  const lm = fakeLockManager();
  const web = webLocks(lm, "x");
  expect((await contend((fn) => web.run(fn), 5)).maxHeld).toBe(1);
  const local = inProcessLock();
  const r = await contend((fn) => local.run(fn), 5);
  expect(r.maxHeld).toBe(1);
  expect(r.order).toEqual([0, 1, 2, 3, 4]);
  // A failure does not block the queue.
  await expect(local.run(async () => Promise.reject(new Error("x")))).rejects.toThrow("x");
  expect(await local.run(async () => 7)).toBe(7);
});

test("lease: five contenders in different tabs, one at a time", async () => {
  const env = manualEnv();
  const hub = storageHub();
  const leases = Array.from({ length: 5 }, () => storageLease(hub.tab(), "k:lock", env, { settleMs: 5 }));
  let held = 0;
  let maxHeld = 0;
  let done = 0;
  await Promise.all(
    leases.map((lease) =>
      lease.run(async () => {
        held += 1;
        maxHeld = Math.max(maxHeld, held);
        await Bun.sleep(10);
        held -= 1;
        done += 1;
      }),
    ),
  );
  expect(done).toBe(5);
  expect(maxHeld).toBe(1);
  expect(hub.map.has("k:lock")).toBe(false);
});

test("lease: a dead owner's lease is taken once `until` passes", async () => {
  const env = manualEnv();
  const hub = storageHub();
  const storage = hub.tab();
  storage.set("k:lock", JSON.stringify({ owner: "dead", until: env.now() + 10_000 }));
  const lease = storageLease(hub.tab(), "k:lock", env, { settleMs: 5 });
  let ran = false;
  const p = lease.run(async () => {
    ran = true;
  });
  await Bun.sleep(150);
  expect(ran).toBe(false);
  env.advance(10_001);
  await p;
  expect(ran).toBe(true);
});

test("lease: a live lease is not stolen by waiting longer than acquireTimeoutMs", async () => {
  const env = manualEnv();
  const hub = storageHub();
  hub.map.set("k:lock", JSON.stringify({ owner: "alive", until: env.now() + 10_000 }));
  const lease = storageLease(hub.tab(), "k:lock", env, { settleMs: 5, acquireTimeoutMs: 1000 });
  let ran = false;
  const p = lease.run(async () => {
    ran = true;
  });
  await Bun.sleep(50);
  // It has waited 5 s (longer than the timeout) and the lease is still valid: it does not take it.
  env.advance(5000);
  await Bun.sleep(300);
  expect(ran).toBe(false);
  // The owner renews it: keep waiting.
  hub.map.set("k:lock", JSON.stringify({ owner: "alive", until: env.now() + 10_000 }));
  env.advance(9000);
  await Bun.sleep(300);
  expect(ran).toBe(false);
  // The owner stops renewing it: once it expires, it is taken.
  env.advance(1001);
  await p;
  expect(ran).toBe(true);
});

test("lease: with storage that rejects writes, it runs anyway after the timeout", async () => {
  const env = manualEnv();
  const broken = {
    shared: true,
    get: () => null,
    set: () => {
      throw new Error("quota");
    },
    remove: () => {},
  };
  const lease = storageLease(broken, "k:lock", env, { settleMs: 5, acquireTimeoutMs: 1000 });
  let ran = false;
  const p = lease.run(async () => {
    ran = true;
  });
  await Bun.sleep(100);
  expect(ran).toBe(false);
  env.advance(1001);
  await p;
  expect(ran).toBe(true);
});

test("lease: releasing does not delete another tab's lease", async () => {
  const env = manualEnv();
  const hub = storageHub();
  const lease = storageLease(hub.tab(), "k:lock", env, { settleMs: 5 });
  const other = JSON.stringify({ owner: "other", until: env.now() + 10_000 });
  await lease.run(async () => {
    hub.map.set("k:lock", other);
  });
  expect(hub.map.get("k:lock")).toBe(other);
});

test("(a) with locks: undefined (storage lease): one refresh per round", async () => {
  await rotationRounds(open, { locks: undefined });
});
