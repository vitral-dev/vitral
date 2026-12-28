// Against the real engine with `native.botProtection`, and a local verifier in place of Turnstile:
// sign-up and recovery with `botToken`, through the direct client and through the cookie proxy.
import { afterAll, beforeAll, expect, test } from "bun:test";
import { cpSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createVitralAuth, type VitralAuthClient } from "./auth";
import { VitralAuthError } from "./errors";
import { createVitralProxyAuth } from "./proxy";
import { createVitralAuthServer, type VitralAuthServer } from "./server/index";
import { memoryStorage } from "./storage";
import { cookieJar } from "./test/cookies";
import { startServer, type TestServer } from "./test/server";

const APP = "https://app.test";
const BASE = "/api/vitral-auth";
const CLIENT_IP = "203.0.113.20";
const PASSWORD = "secure-test-password-3";
const SECRET = "bot-secret-for-client-tests";

let engine: TestServer | null = null;
let proxy: VitralAuthServer | null = null;
let scenes = "";
const forms: Record<string, string>[] = [];
let down = false;
const clients: VitralAuthClient[] = [];

/** `siteverify`: a token that starts with `good-` passes once. */
const verifier = Bun.serve({
  hostname: "127.0.0.1",
  port: 0,
  async fetch(req) {
    const form = Object.fromEntries(new URLSearchParams(await req.text()));
    const spent = forms.some((f) => f.response === form.response);
    forms.push(form);
    if (down) return new Response("down", { status: 502 });
    if (form.secret !== SECRET) return Response.json({ success: false, "error-codes": ["invalid-input-secret"] });
    if (!form.response?.startsWith("good-")) return Response.json({ success: false, "error-codes": ["invalid-input-response"] });
    return Response.json(spent ? { success: false, "error-codes": ["timeout-or-duplicate"] } : { success: true });
  },
});

beforeAll(async () => {
  scenes = mkdtempSync(join(tmpdir(), "vitral-bot-scenes-"));
  cpSync(resolve(import.meta.dir, "test/scenes"), scenes, { recursive: true });
  const file = join(scenes, "auth.config.json");
  const config = JSON.parse(readFileSync(file, "utf8")) as { native: Record<string, unknown> };
  config.native.botProtection = { verifyUrl: `http://127.0.0.1:${verifier.port}/siteverify` };
  writeFileSync(file, JSON.stringify(config));
  engine = await startServer({
    dbPrefix: "vitral_bot_",
    env: {
      SCENES_DIR: scenes,
      VITRAL_BOT_PROTECTION_SECRET: SECRET,
      VITRAL_TRUSTED_PROXIES: "127.0.0.1",
      VITRAL_TRUSTED_PROXY_HEADER: "x-vitral-client-ip",
    },
  });
  proxy = createVitralAuthServer({
    engineUrl: engine.httpUrl,
    audience: "vitral-auth-c1",
    appOrigins: [APP],
    basePath: BASE,
    clientIp: () => CLIENT_IP,
  });
}, 150_000);

afterAll(async () => {
  for (const c of clients) c.dispose();
  await verifier.stop(true);
  await engine?.stop();
  if (scenes) rmSync(scenes, { recursive: true, force: true });
}, 30_000);

function direct(): VitralAuthClient {
  const auth = createVitralAuth({ url: engine!.wsUrl, storage: memoryStorage(), sync: false, locks: null, autoRefresh: false });
  clients.push(auth);
  return auth;
}

function throughProxy(): VitralAuthClient {
  const jar = cookieJar();
  const auth = createVitralProxyAuth({
    url: engine!.wsUrl,
    basePath: BASE,
    origin: APP,
    browser: true,
    sync: false,
    locks: null,
    autoRefresh: false,
    fetch: (async (input: RequestInfo | URL, init?: RequestInit) => {
      const headers = new Headers(init?.headers);
      headers.set("origin", APP);
      headers.set("sec-fetch-site", "same-origin");
      const cookie = jar.header();
      if (cookie) headers.set("cookie", cookie);
      const req = new Request(new URL(String(input)), { method: init?.method ?? "GET", headers, body: init?.body ?? undefined });
      const res = await (req.method === "GET" ? proxy!.GET(req) : proxy!.POST(req));
      jar.apply(res);
      return res;
    }) as typeof fetch,
  });
  clients.push(auth);
  return auth;
}

async function codeOf(call: Promise<unknown>): Promise<string> {
  const err = await call.then(
    () => new Error("it went through"),
    (e: unknown) => e,
  );
  if (!(err instanceof VitralAuthError)) throw err;
  return err.code;
}

for (const [name, make, ip] of [
  ["direct", direct, undefined],
  ["proxy", throughProxy, CLIENT_IP],
] as const) {
  test(`${name}: sign-up and recovery need a good botToken and work with one`, async () => {
    const auth = make();
    await auth.ready();
    const email = `bot-${name}-${crypto.randomUUID()}@x.test`;
    forms.length = 0;
    expect(await codeOf(auth.signUp.password({ email, password: PASSWORD }))).toBe("bot_check_required");
    expect(await codeOf(auth.recovery.start({ email }))).toBe("bot_check_required");
    expect(forms).toEqual([]);
    expect(await codeOf(auth.signUp.password({ email, password: PASSWORD, botToken: "forged" }))).toBe("bot_check_failed");

    const up = `good-${name}-up`;
    const challenge = await auth.signUp.password({ email, password: PASSWORD, botToken: up });
    expect(Object.keys(challenge).sort()).toEqual(["browserSecret", "id"]);
    const result = await auth.signUp.verify({ ...challenge, code: await engine!.verificationCode(email) });
    expect(result.status).toBe("signedIn");

    expect(await codeOf(auth.recovery.start({ email, botToken: up }))).toBe("bot_check_failed");
    const recovery = await auth.recovery.start({ email, botToken: `good-${name}-recovery` });
    expect(Object.keys(recovery).sort()).toEqual(["browserSecret", "id"]);

    // The verifier gets the browser's address only from the proxy the engine trusts.
    expect(forms.map((f) => f.remoteip)).toEqual(forms.map(() => ip));
    expect(forms.every((f) => f.secret === SECRET)).toBe(true);
  }, 60_000);
}

test("a verifier that is down closes sign-up, not sign-in", async () => {
  down = true;
  try {
    const auth = throughProxy();
    await auth.ready();
    expect(await codeOf(auth.signUp.password({ email: "down@x.test", password: PASSWORD, botToken: "good-down" }))).toBe(
      "bot_check_unavailable",
    );
    expect(await codeOf(auth.signIn.password({ email: "down@x.test", password: PASSWORD }))).toBe("invalid_credentials");
  } finally {
    down = false;
  }
}, 60_000);
