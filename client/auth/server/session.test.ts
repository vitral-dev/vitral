// getSession(): local ES256 verification against the JWKS, never refreshing.
import { expect, test } from "bun:test";
import { b64urlBytes, es256Key, jwksOf, signJwt, type TestKey } from "../test/es256";
import { VitralSessionRequired, createVitralAuthServer } from "./index";

const ENGINE = "http://engine.test";
const ISSUER = "3f1c2a4e-0000-4000-8000-000000000001";
const AUD = "my-app";
const RT = "rt_test_1";

async function setup(o: { issuer?: string | null; keys?: TestKey[] } = {}) {
  let now = Date.now() + 365 * 86_400_000;
  const k1 = await es256Key("k1");
  let published: TestKey[] = o.keys ?? [k1];
  let jwksStatus = 200;
  let sessionsStatus = 200;
  const calls = { jwks: 0, sessions: 0, other: 0 };
  const fetchImpl = (async (input: RequestInfo | URL) => {
    const url = String(input);
    if (url === `${ENGINE}/auth/.well-known/jwks.json`) {
      calls.jwks += 1;
      if (jwksStatus !== 200) return new Response("internal error", { status: jwksStatus });
      return new Response(JSON.stringify(jwksOf(...published)), { status: 200, headers: { "content-type": "application/json" } });
    }
    if (url === `${ENGINE}/auth/sessions`) {
      calls.sessions += 1;
      return new Response(JSON.stringify(sessionsStatus === 200 ? { sessions: [] } : { error: "NOT_LOGGED_IN" }), {
        status: sessionsStatus,
      });
    }
    calls.other += 1;
    return new Response("{}", { status: 404 });
  }) as typeof fetch;
  const server = createVitralAuthServer({
    engineUrl: ENGINE,
    audience: AUD,
    ...(o.issuer === null ? {} : { issuer: o.issuer ?? ISSUER }),
    appOrigins: ["https://app.test"],
    basePath: "/api/vitral-auth",
    clientIp: "none",
    fetch: fetchImpl,
    now: () => now,
  });
  const nowSec = () => Math.floor(now / 1000);
  const claims = (extra: Record<string, unknown> = {}) => ({
    iss: ISSUER,
    aud: AUD,
    sub: "u1",
    sid: "s1",
    iat: nowSec(),
    exp: nowSec() + 300,
    ...extra,
  });
  const cookieHeader = (access: string | null, sid = "s1") =>
    [`__Host-vitral-refresh=v1.${sid}.${RT}`, access === null ? null : `__Host-vitral-access=${access}`].filter(Boolean).join("; ");
  return {
    server,
    k1,
    calls,
    claims,
    cookieHeader,
    advance(ms: number) {
      now += ms;
    },
    publish(keys: TestKey[]) {
      published = keys;
    },
    setJwksStatus(s: number) {
      jwksStatus = s;
    },
    setSessionsStatus(s: number) {
      sessionsStatus = s;
    },
    nowMs: () => now,
  };
}

test("a valid token gives signedIn with its fields", async () => {
  const s = await setup();
  const token = await signJwt(s.k1, s.claims({ amr: ["pwd", "totp"], auth_time: 1234, email: "a@x.test" }));
  const st = await s.server.getSessionStatus(s.cookieHeader(token));
  expect(st.status).toBe("signedIn");
  if (st.status !== "signedIn") throw new Error("no session");
  expect(st.session.userId).toBe("u1");
  expect(st.session.sessionId).toBe("s1");
  expect(st.session.issuer).toBe(ISSUER);
  expect(st.session.amr).toEqual(["pwd", "totp"]);
  expect(st.session.authTime).toBe(1234);
  expect(st.session.claims.email).toBe("a@x.test");
  expect(st.session.accessToken).toBe(token);
  expect(st.session.expiresAt).toBe((Math.floor(s.nowMs() / 1000) + 300) * 1000);
  expect(s.calls.jwks).toBe(1);
  // The cache: another read does not fetch the JWKS.
  expect((await s.server.getSessionStatus(s.cookieHeader(token))).status).toBe("signedIn");
  expect(s.calls.jwks).toBe(1);
  expect(s.calls.sessions).toBe(0);
  // An array `aud` works too.
  const arr = await signJwt(s.k1, s.claims({ aud: ["other", AUD] }));
  expect((await s.server.getSessionStatus(s.cookieHeader(arr))).status).toBe("signedIn");
});

test("expired beyond the leeway is stale; within the leeway, signedIn; iat in the future is stale", async () => {
  const s = await setup();
  const token = await signJwt(s.k1, s.claims());
  s.advance(320_000); // exp − 20 s: within the 30 s leeway
  expect((await s.server.getSessionStatus(s.cookieHeader(token))).status).toBe("signedIn");
  s.advance(15_000); // exp + 35 s
  expect((await s.server.getSessionStatus(s.cookieHeader(token))).status).toBe("stale");
  const future = await signJwt(s.k1, s.claims({ iat: Math.floor(s.nowMs() / 1000) + 120, exp: Math.floor(s.nowMs() / 1000) + 400 }));
  expect((await s.server.getSessionStatus(s.cookieHeader(future))).status).toBe("stale");
});

test("nbf in the future beyond the leeway is stale; within the leeway or in the past, signedIn", async () => {
  const s = await setup();
  const at = (nbf: unknown) => signJwt(s.k1, s.claims({ nbf }));
  const status = async (nbf: unknown) => (await s.server.getSessionStatus(s.cookieHeader(await at(nbf)))).status;
  expect(await status(s.claims().iat - 10)).toBe("signedIn");
  expect(await status(s.claims().iat + 20)).toBe("signedIn"); // within the 30 s
  expect(await status(s.claims().iat + 45)).toBe("stale");
  expect(await status("now")).toBe("stale");
});

test("wrong iss (when configured) and wrong aud are stale; without a configured issuer it is not compared", async () => {
  const s = await setup();
  expect((await s.server.getSessionStatus(s.cookieHeader(await signJwt(s.k1, s.claims({ iss: "other" })))))).toEqual({ status: "stale" });
  expect((await s.server.getSessionStatus(s.cookieHeader(await signJwt(s.k1, s.claims({ aud: "other" })))))).toEqual({ status: "stale" });
  const open = await setup({ issuer: null, keys: [s.k1] });
  expect((await open.server.getSessionStatus(s.cookieHeader(await signJwt(s.k1, s.claims({ iss: "other" }))))).status).toBe("signedIn");
});

test("tampered payload or signature, alg none, HS256, crit, no kid, invalid sub or sid: stale", async () => {
  const s = await setup();
  const good = await signJwt(s.k1, s.claims());
  const [h, p, sig] = good.split(".");
  const enc = (v: unknown) => b64urlBytes(new TextEncoder().encode(JSON.stringify(v)));
  const tamperedPayload = `${h}.${enc({ ...s.claims(), sub: "admin" })}.${sig}`;
  const sigBytes = Uint8Array.from(atob(sig.replace(/-/g, "+").replace(/_/g, "/") + "==".slice(0, (4 - (sig.length % 4)) % 4)), (c) =>
    c.charCodeAt(0),
  );
  sigBytes[10] ^= 1;
  const tamperedSig = `${h}.${p}.${b64urlBytes(sigBytes)}`;
  const none = `${enc({ alg: "none", kid: "k1" })}.${p}.`;
  const hs = `${enc({ alg: "HS256", kid: "k1" })}.${p}.${sig}`;
  const crit = await signJwt(s.k1, s.claims(), { header: { crit: ["exp"] } });
  const noKid = await signJwt(s.k1, s.claims(), { header: { kid: undefined } });
  const badSub = await signJwt(s.k1, s.claims({ sub: "" }));
  const badSid = await signJwt(s.k1, s.claims({ sid: "s 1" }));
  const noIat = await signJwt(s.k1, s.claims({ iat: undefined }));
  for (const token of [tamperedPayload, tamperedSig, none, hs, crit, noKid, badSub, badSid, noIat, "not.a.jwt", "x"]) {
    expect(await s.server.getSessionStatus(s.cookieHeader(token))).toEqual({ status: "stale" });
  }
  expect((await s.server.getSessionStatus(s.cookieHeader(good))).status).toBe("signedIn");
});

test("an unknown kid re-fetches the JWKS once; another within 30 s does not; a rotated key verifies", async () => {
  const s = await setup();
  const k2 = await es256Key("k2");
  const k3 = await es256Key("k3");
  expect((await s.server.getSessionStatus(s.cookieHeader(await signJwt(s.k1, s.claims())))).status).toBe("signedIn");
  expect(s.calls.jwks).toBe(1);
  // k2 is not published yet.
  expect((await s.server.getSessionStatus(s.cookieHeader(await signJwt(k2, s.claims())))).status).toBe("stale");
  expect(s.calls.jwks).toBe(2);
  expect((await s.server.getSessionStatus(s.cookieHeader(await signJwt(k3, s.claims())))).status).toBe("stale");
  expect(s.calls.jwks).toBe(2);
  // Rotation: k2 comes in and k1 stays published (the engine keeps it during the overlap).
  s.publish([k2, s.k1]);
  s.advance(31_000);
  expect((await s.server.getSessionStatus(s.cookieHeader(await signJwt(k2, s.claims())))).status).toBe("signedIn");
  expect(s.calls.jwks).toBe(3);
  expect((await s.server.getSessionStatus(s.cookieHeader(await signJwt(s.k1, s.claims())))).status).toBe("signedIn");
  expect(s.calls.jwks).toBe(3);
});

test("a JWKS 500 gives stale (never throws); concurrent reads share one fetch", async () => {
  const s = await setup();
  s.setJwksStatus(500);
  const token = await signJwt(s.k1, s.claims());
  expect(await s.server.getSessionStatus(s.cookieHeader(token))).toEqual({ status: "stale" });
  expect(await s.server.getSession(s.cookieHeader(token))).toBeNull();
  s.setJwksStatus(200);
  s.advance(6000);
  const all = await Promise.all(Array.from({ length: 5 }, () => s.server.getSessionStatus(s.cookieHeader(token))));
  expect(all.every((st) => st.status === "signedIn")).toBe(true);
  expect(s.calls.jwks).toBe(2);
});

test("no cookies is signedOut; refresh only is stale; different sid is stale; access only is signedOut; broken refresh is signedOut", async () => {
  const s = await setup();
  const token = await signJwt(s.k1, s.claims());
  expect(await s.server.getSessionStatus("")).toEqual({ status: "signedOut" });
  expect(await s.server.getSessionStatus(s.cookieHeader(null))).toEqual({ status: "stale" });
  expect(await s.server.getSessionStatus(s.cookieHeader(token, "s2"))).toEqual({ status: "stale" });
  expect(await s.server.getSessionStatus(`__Host-vitral-access=${token}`)).toEqual({ status: "signedOut" });
  expect(await s.server.getSessionStatus(`__Host-vitral-refresh=garbage; __Host-vitral-access=${token}`)).toEqual({ status: "signedOut" });
  // Names without __Host- do not count with secure: true.
  expect(await s.server.getSessionStatus(`vitral-refresh=v1.s1.${RT}; vitral-access=${token}`)).toEqual({ status: "signedOut" });
  expect(s.calls.sessions).toBe(0);
});

test("the four CookieSource shapes", async () => {
  const s = await setup();
  const token = await signJwt(s.k1, s.claims());
  const header = s.cookieHeader(token);
  const fromRequest = new Request("https://app.test/x", { headers: { cookie: header } });
  const fromHeaders = new Headers({ cookie: header });
  const jar = new Map([
    ["__Host-vitral-refresh", { name: "__Host-vitral-refresh", value: `v1.s1.${RT}` }],
    ["__Host-vitral-access", { name: "__Host-vitral-access", value: token }],
  ]);
  const nextCookies = { get: (name: string) => jar.get(name) };
  for (const source of [fromRequest, fromHeaders, header, nextCookies]) {
    const st = await s.server.getSessionStatus(source);
    expect(st.status).toBe("signedIn");
  }
  expect(await s.server.getSessionStatus({ get: () => undefined })).toEqual({ status: "signedOut" });
  expect(await s.server.getSessionStatus(new Request("https://app.test/x"))).toEqual({ status: "signedOut" });
});

test("live: true asks the engine; a 401 gives stale, a network error keeps the local result", async () => {
  const s = await setup();
  const token = await signJwt(s.k1, s.claims());
  expect((await s.server.getSessionStatus(s.cookieHeader(token), { live: true })).status).toBe("signedIn");
  expect(s.calls.sessions).toBe(1);
  s.setSessionsStatus(401);
  expect(await s.server.getSessionStatus(s.cookieHeader(token), { live: true })).toEqual({ status: "stale" });
  expect(await s.server.getSession(s.cookieHeader(token), { live: true })).toBeNull();
  // Without live, it stays local.
  expect((await s.server.getSessionStatus(s.cookieHeader(token))).status).toBe("signedIn");
  s.setSessionsStatus(503);
  expect((await s.server.getSessionStatus(s.cookieHeader(token), { live: true })).status).toBe("signedIn");
});

test("requireSession throws VitralSessionRequired (401) without a session", async () => {
  const s = await setup();
  const err = await s.server.requireSession("").catch((e: unknown) => e);
  expect(err).toBeInstanceOf(VitralSessionRequired);
  expect((err as VitralSessionRequired).status).toBe(401);
  const token = await signJwt(s.k1, s.claims());
  expect((await s.server.requireSession(s.cookieHeader(token))).userId).toBe("u1");
  expect(await s.server.getSession(s.cookieHeader(token))).not.toBeNull();
});
