// (a) Several tabs, a single refresh: no refresh token is presented twice.
import { afterEach, expect, test } from "bun:test";
import type { TokenStorage } from "./storage";
import { NAMESPACE, rotationRounds, setupTabs, signInAll, until, type TabsSetup } from "./test/fakes";

const open: TabsSetup[] = [];
afterEach(() => {
  for (const s of open.splice(0)) s.dispose();
});

test("five tabs forcing at once make a single refresh per round", async () => {
  const setup = await rotationRounds(open);
  // Web Locks: never two holding the lock.
  expect(setup.locks.maxHeld).toBe(1);
});

test("a tab with stale in-memory state adopts the stored token without the network", async () => {
  const setup = setupTabs(2);
  open.push(setup);
  await signInAll(setup);
  // The third tab loads the record and then hears nothing: no storage event and no channel.
  const deaf = setup.add({ events: false, sync: false });
  const before = deaf.getState();
  expect(before.status).toBe("signedIn");
  setup.env.advance(260_000);
  await setup.tabs[0].fetchAccessToken();
  expect(setup.engine.stats.refreshCalls).toBe(1);
  // Its state keeps the old expiry until it asks for a token.
  expect(deaf.getState()).toEqual(before);
  const token = await deaf.fetchAccessToken();
  expect(token).toBe(setup.hub.record()!.accessToken as string);
  expect(setup.engine.stats.refreshCalls).toBe(1);
  const after = deaf.getState();
  expect(after.status === "signedIn" && before.status === "signedIn" && after.expiresAt > before.expiresAt).toBe(true);
});

test("proactive timers in five tabs produce a single rotation", async () => {
  const setup = setupTabs(1);
  open.push(setup);
  await signInAll(setup);
  // 61 s left: on load, each tab schedules the timer at the 1 s minimum.
  setup.env.advance(234_000);
  const tabs = Array.from({ length: 5 }, () => setup.add({ autoRefresh: true }));
  expect(tabs.every((t) => t.getState().status === "signedIn")).toBe(true);
  await until(() => setup.engine.stats.refreshCalls >= 1, 4000, "proactive rotation");
  await Bun.sleep(1500);
  expect(setup.engine.stats.refreshCalls).toBe(1);
  expect(setup.engine.stats.revocations).toBe(0);
  const tokens = new Set(await Promise.all(tabs.map((t) => t.fetchAccessToken())));
  expect(tokens.size).toBe(1);
  expect(setup.engine.stats.refreshCalls).toBe(1);
});

test("negative control: without a lock and without grace, the engine sees reuse and revokes", async () => {
  const setup = setupTabs(5, { engine: { graceMs: 0 }, tab: { lock: { run: (f) => f() } } });
  open.push(setup);
  await signInAll(setup);
  setup.env.advance(260_000);
  await Promise.all(setup.tabs.map((t) => t.fetchAccessToken({ forceRefreshToken: true }).catch(() => null)));
  expect(setup.engine.stats.refreshCalls).toBeGreaterThan(1);
  expect(setup.engine.stats.revocations).toBeGreaterThanOrEqual(1);
});

test("dispose() with a refresh in flight: the result is stored and broadcast; nobody presents the redeemed token", async () => {
  const setup = setupTabs(1, { engine: { latencyMs: 100 } });
  open.push(setup);
  // B does not hear the storage event: it adopts only through the channel, which A must keep using.
  const b = setup.add({ events: false });
  const signed = await signInAll(setup);
  const a = setup.tabs[0];
  const first = setup.hub.record()!;
  setup.env.advance(260_000);
  const pending = a.fetchAccessToken({ forceRefreshToken: true }).catch(() => null);
  // The request is already out (in the engine's latency) when the tab is disposed.
  await Bun.sleep(20);
  a.dispose();
  await pending;
  expect(setup.engine.stats.refreshCalls).toBe(1);
  const stored = setup.hub.record()!;
  expect(stored.refreshToken).not.toBe(first.refreshToken);
  expect(setup.engine.issuedFor(signed.sid)).toEqual([stored.refreshToken as string]);
  await until(
    () => {
      const s = b.getState();
      return s.status === "signedIn" && s.expiresAt === stored.expiresAt;
    },
    2000,
    "B adopts the new token",
  );
  // After the 5 s grace period, B refreshes with the successor, not the redeemed token.
  setup.env.advance(260_000);
  const token = await b.fetchAccessToken({ forceRefreshToken: true });
  expect(token).not.toBeNull();
  expect(setup.engine.stats.refreshCalls).toBe(2);
  expect(setup.engine.stats.presented[1]).toBe(stored.refreshToken as string);
  expect(setup.engine.stats.revocations).toBe(0);
  expect(setup.engine.stats.presentedSpent).toBe(0);
  expect(b.getState().status).toBe("signedIn");
});

test("retries: after a timeout, only those that go out within the grace period", async () => {
  const setup = setupTabs(1);
  open.push(setup);
  await signInAll(setup);
  setup.env.advance(260_000);
  // Each attempt takes 3 s (the refresh timeout) and fails.
  const slow = () => {
    setup.env.advance(3000);
    return "network" as const;
  };
  setup.engine.faults.push(slow, slow, slow);
  await setup.tabs[0].fetchAccessToken({ forceRefreshToken: true }).catch(() => null);
  // Attempt at 0 s, retry at 3.3 s; the one at 7.3 s would fall outside the grace period and is not sent.
  expect(setup.engine.stats.refreshCalls).toBe(2);
});

test("storage.set that throws: the tab keeps the new tokens and does not present the redeemed one", async () => {
  const setup = setupTabs(0);
  open.push(setup);
  const inner = setup.hub.tab();
  let failWrites = false;
  const storage: TokenStorage = {
    shared: true,
    get: (k) => inner.get(k),
    set: (k, value) => {
      if (failWrites && k === NAMESPACE) throw new Error("quota");
      inner.set(k, value);
    },
    remove: (k) => inner.remove(k),
    subscribe: inner.subscribe,
  };
  const tab = setup.add({ storage });
  const signed = await signInAll(setup);
  failWrites = true;
  setup.env.advance(260_000);
  const second = await tab.fetchAccessToken({ forceRefreshToken: true });
  expect(second).not.toBeNull();
  expect(second).not.toBe(signed.accessToken);
  // Storage still has the old record; this tab uses the in-memory one.
  expect(setup.hub.record()!.accessToken).toBe(signed.accessToken);
  expect(await tab.fetchAccessToken()).toBe(second);
  setup.env.advance(260_000);
  const third = await tab.fetchAccessToken({ forceRefreshToken: true });
  expect(third).not.toBeNull();
  expect(setup.engine.stats.refreshCalls).toBe(2);
  expect(setup.engine.stats.presented[1]).not.toBe(setup.engine.stats.presented[0]);
  expect(setup.engine.stats.revocations).toBe(0);
  expect(tab.getState().status).toBe("signedIn");
  // Another tab closes the session (clears storage): storage wins.
  failWrites = false;
  inner.remove(NAMESPACE);
  expect(await tab.fetchAccessToken()).toBeNull();
  expect(tab.getState().status).toBe("signedOut");
});
