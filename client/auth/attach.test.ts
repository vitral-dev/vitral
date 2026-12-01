// `attach`: the WebSocket follows the session, and a revocation over the socket closes the local session.
import { afterEach, expect, test } from "bun:test";
import { VitralClient, type TokenFetcher } from "../vitral";
import { setupTabs, signInAll, until, type TabsSetup } from "./test/fakes";

type Msg = { type: string; id: string; fn?: string; token?: string | null };

function fakeSocketServer() {
  const auths: (string | null)[] = [];
  const subs = new Map<string, { ws: { send(data: string): void } }>();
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
          auths.push(m.token ?? null);
          for (const [id, sub] of subs) if (sub.ws === ws) subs.delete(id);
          ws.send(JSON.stringify({ type: "authenticated", id: m.id, identity: m.token ? { subject: "u" } : null }));
          return;
        }
        if (m.type === "subscribe") {
          subs.set(m.id, { ws });
          ws.send(JSON.stringify({ type: "result", id: m.id, commit: 1, result: [] }));
          return;
        }
        if (m.type === "unsubscribe") subs.delete(m.id);
      },
    },
  });
  return {
    url: `ws://127.0.0.1:${server.port}/`,
    auths,
    subs,
    /** Like the engine on revocation: `NOT_LOGGED_IN` to every subscription, which is then dropped. */
    revokeAll() {
      for (const [id, sub] of [...subs]) {
        sub.ws.send(JSON.stringify({ type: "error", id, message: "NOT_LOGGED_IN" }));
        subs.delete(id);
      }
    },
    stop: () => server.stop(true),
  };
}

const cleanups: (() => void)[] = [];
afterEach(() => {
  for (const c of cleanups.splice(0)) c();
});

function setup(): { s: TabsSetup; srv: ReturnType<typeof fakeSocketServer>; client: VitralClient; setAuthCalls: (TokenFetcher | null)[] } {
  const s = setupTabs(2, { engine: { latencyMs: 20 } });
  const srv = fakeSocketServer();
  const client = new VitralClient(srv.url);
  const setAuthCalls: (TokenFetcher | null)[] = [];
  const original = client.setAuth.bind(client);
  // Spy on the instance (not on a global).
  client.setAuth = (f) => {
    setAuthCalls.push(f);
    original(f);
  };
  cleanups.push(() => {
    s.dispose();
    srv.stop();
  });
  return { s, srv, client, setAuthCalls };
}

test("NOT_LOGGED_IN on N subscriptions: one notice each, a single check, all tabs sign out", async () => {
  const { s, srv, client, setAuthCalls } = setup();
  const signed = await signInAll(s);
  const auth = s.tabs[0];
  const detach = auth.attach(client);
  const errors: string[] = [];
  const heard: string[] = [];
  cleanups.push(client.onAuthError((m) => heard.push(m)));
  const unsubs = [0, 1, 2].map((n) => client.subscribe(`q${n}`, {}, () => {}, (m) => errors.push(m)));
  cleanups.push(() => {
    for (const u of unsubs) u();
    detach();
  });
  await until(() => srv.subs.size === 3 && client.getAuthState().isAuthenticated, 3000, "socket authenticated");
  expect(srv.auths).toEqual([signed.accessToken]);
  expect(setAuthCalls.length).toBe(1);

  // Count the checks and the locks taken: three notices, one check.
  let checks = 0;
  const check = auth.checkSession.bind(auth);
  auth.checkSession = () => {
    checks += 1;
    return check();
  };
  const grantsBefore = s.locks.grants;

  // Another device revoked the session: the refresh answers `invalid refresh`.
  s.engine.revoke(signed.sid);
  srv.revokeAll();
  await until(() => auth.getState().status === "signedOut", 3000, "no session");
  expect(errors).toEqual(["NOT_LOGGED_IN", "NOT_LOGGED_IN", "NOT_LOGGED_IN"]);
  expect(heard.length).toBe(3);
  expect(checks).toBe(3);
  // Without `checking`, each notice would request the lock: three grants instead of one.
  expect(s.locks.grants - grantsBefore).toBe(1);
  expect(s.engine.stats.refreshCalls).toBe(1);
  expect(s.hub.record()).toBeNull();
  await until(() => s.tabs[1].getState().status === "signedOut", 2000, "the other tab");
  // The socket re-authenticates without a token.
  await until(() => srv.auths.at(-1) === null, 3000, "authenticate with a null token");
  expect(setAuthCalls.length).toBe(2);
  await until(() => !client.getAuthState().isLoading);
  expect(client.getAuthState().isAuthenticated).toBe(false);
  expect(s.engine.stats.refreshCalls).toBe(1);
});

test("rotating the token does not call setAuth again; changing the session does; detaching leaves setAuth(null)", async () => {
  const { s, srv, client, setAuthCalls } = setup();
  await signInAll(s);
  const auth = s.tabs[0];
  const detach = auth.attach(client);
  const unsub = client.subscribe("q", {}, () => {});
  cleanups.push(unsub);
  await until(() => client.getAuthState().isAuthenticated, 3000);
  expect(setAuthCalls.length).toBe(1);

  s.env.advance(260_000);
  await auth.fetchAccessToken({ forceRefreshToken: true });
  await s.tabs[1].fetchAccessToken();
  await Bun.sleep(50);
  expect(s.engine.stats.refreshCalls).toBe(1);
  expect(setAuthCalls.length).toBe(1);

  // Another session signs in (in the other tab): this tab adopts it and the socket re-authenticates.
  const next = s.engine.signInBody("bea@x.test");
  await s.tabs[1].acceptSignInResponse({ accessToken: next.accessToken, refreshToken: next.refreshToken });
  await until(() => setAuthCalls.length === 2, 3000, "setAuth for the session change");
  await until(() => srv.auths.at(-1) === next.accessToken, 3000, "authenticate with the new session");

  detach();
  detach();
  expect(setAuthCalls.length).toBe(3);
  expect(setAuthCalls[2]).toBeNull();
});

test("attach during loading does not re-authenticate when loading finishes", async () => {
  const { s, srv, client, setAuthCalls } = setup();
  await signInAll(s);
  s.env.advance(260_000);
  // A new tab with an old token starts in loading.
  const late = s.add();
  expect(late.getState().status).toBe("loading");
  const detach = late.attach(client);
  const unsub = client.subscribe("q", {}, () => {});
  cleanups.push(unsub, detach);
  await until(() => late.getState().status === "signedIn" && client.getAuthState().isAuthenticated, 3000);
  expect(setAuthCalls.length).toBe(1);
  expect(srv.auths.length).toBe(1);
  expect(srv.auths[0]).toBe(s.hub.record()!.accessToken as string);
});
