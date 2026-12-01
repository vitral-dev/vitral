// (b) Sign-out reaches every tab.
import { afterEach, expect, test } from "bun:test";
import { setupTabs, signInAll, until, type TabsSetup } from "./test/fakes";

const open: TabsSetup[] = [];
afterEach(() => {
  for (const s of open.splice(0)) s.dispose();
});

function track(setup: TabsSetup): TabsSetup {
  open.push(setup);
  return setup;
}

async function signOutPropagates(setup: TabsSetup) {
  const { sid } = await signInAll(setup);
  const [a, b, c] = setup.tabs;
  const result = await a.signOut();
  expect(result).toEqual({ serverRevoked: true });
  expect(a.getState()).toEqual({ status: "signedOut" });
  expect(setup.hub.record()).toBeNull();
  await until(() => b.getState().status === "signedOut" && c.getState().status === "signedOut", 2000, "B and C without a session");
  expect(setup.engine.isRevoked(sid)).toBe(true);
  expect(await b.fetchAccessToken()).toBeNull();
  expect(setup.engine.stats.revocations).toBe(0);
}

test("sign-out in A leaves B and C without a session (channel and storage event)", async () => {
  await signOutPropagates(track(setupTabs(3)));
});

test("sign-out with sync: false (storage event only)", async () => {
  await signOutPropagates(track(setupTabs(3, { tab: { sync: false } })));
});

test("sign-out without storage events (channel only)", async () => {
  await signOutPropagates(track(setupTabs(3, { tab: { events: false } })));
});

test("sign-out while B refreshes under the lock: waits, uses the new tokens, and there is no reuse", async () => {
  const setup = track(setupTabs(3, { engine: { latencyMs: 80 } }));
  const signed = await signInAll(setup);
  const [a, b] = setup.tabs;
  setup.env.advance(260_000);
  const refreshing = b.fetchAccessToken({ forceRefreshToken: true });
  await until(() => setup.engine.stats.refreshCalls === 1, 2000, "B refreshing");
  const out = await a.signOut();
  const rotated = await refreshing;
  expect(out).toEqual({ serverRevoked: true });
  expect(setup.engine.stats.refreshCalls).toBe(1);
  expect(setup.engine.stats.revocations).toBe(0);
  expect(setup.engine.stats.signOutTokens).toEqual([rotated as string]);
  expect(rotated).not.toBe(signed.accessToken);
  expect(setup.hub.record()).toBeNull();
  await until(() => setup.tabs.every((t) => t.getState().status === "signedOut"), 2000, "all without a session");
});

test("sign-out without a network: signs out locally and reports serverRevoked: false", async () => {
  const setup = track(setupTabs(2));
  const signed = await signInAll(setup);
  setup.engine.setOffline(true);
  const out = await setup.tabs[0].signOut();
  expect(out).toEqual({ serverRevoked: false });
  expect(setup.tabs[0].getState()).toEqual({ status: "signedOut" });
  expect(setup.hub.record()).toBeNull();
  await until(() => setup.tabs[1].getState().status === "signedOut");
  expect(setup.engine.isRevoked(signed.sid)).toBe(false);
});

test("sign-out with an almost-expired token refreshes before closing", async () => {
  const setup = track(setupTabs(1));
  await signInAll(setup);
  setup.env.advance(288_000);
  const out = await setup.tabs[0].signOut();
  expect(out).toEqual({ serverRevoked: true });
  expect(setup.engine.stats.refreshCalls).toBe(1);
  expect(setup.engine.stats.signOuts).toBe(1);
});

test("sign-in in A while B has no session gives B the session", async () => {
  const setup = track(setupTabs(2));
  const [a, b] = setup.tabs;
  expect(b.getState()).toEqual({ status: "signedOut" });
  const { sid } = await signInAll(setup, "ana@x.test", a);
  const state = b.getState();
  expect(state.status === "signedIn" && state.sessionId).toBe(sid);
  expect(await b.fetchAccessToken()).toBe(setup.hub.record()!.accessToken as string);
  expect(setup.engine.stats.refreshCalls).toBe(0);
});

test("a second sign-out does nothing and does not fail", async () => {
  const setup = track(setupTabs(1));
  await signInAll(setup);
  expect(await setup.tabs[0].signOut()).toEqual({ serverRevoked: true });
  expect(await setup.tabs[0].signOut()).toEqual({ serverRevoked: false });
  expect(setup.engine.stats.signOuts).toBe(1);
});
