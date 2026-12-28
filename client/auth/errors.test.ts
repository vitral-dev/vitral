import { expect, test } from "bun:test";
import { resolve } from "node:path";
import { createVitralAuth } from "./auth";
import { ENGINE_ERRORS, VitralAuthError, errorFromResponse, parseRetryAfter } from "./errors";
import { directTransport } from "./transport";
import { URL_BASE, manualEnv, unsignedJwt } from "./test/fakes";

test("each engine text maps to its code", () => {
  for (const [text, code] of Object.entries(ENGINE_ERRORS)) {
    const err = errorFromResponse(text === "internal error" ? 500 : 400, { error: text });
    expect(err).toBeInstanceOf(VitralAuthError);
    expect(err.code).toBe(code);
    expect(err.message).toBe(text);
    expect(err.serverMessage).toBeUndefined();
  }
  expect(Object.isFrozen(ENGINE_ERRORS)).toBe(true);
});

test("unmapped: 400 is rejected with serverMessage; 5xx is internal; no body reports the status", () => {
  const rejected = errorFromResponse(400, { error: "sign-up rejected" });
  expect(rejected.code).toBe("rejected");
  expect(rejected.serverMessage).toBe("sign-up rejected");
  expect(rejected.status).toBe(400);
  const internal = errorFromResponse(502, { error: "upstream with details" });
  expect(internal.code).toBe("internal");
  expect(internal.message).toBe("internal error");
  expect(errorFromResponse(418, null).message).toBe("HTTP 418");
  // An Object.prototype key is not an engine text.
  expect(errorFromResponse(400, { error: "toString" }).code).toBe("rejected");
});

test("Retry-After is read in seconds", () => {
  expect(parseRetryAfter("12")).toBe(12);
  expect(parseRetryAfter(" 3 ")).toBe(3);
  expect(parseRetryAfter("Wed, 21 Oct 2015 07:28:00 GMT")).toBeUndefined();
  expect(parseRetryAfter(null)).toBeUndefined();
  const err = errorFromResponse(429, { error: "too many attempts" }, 30);
  expect(err.code).toBe("rate_limited");
  expect(err.retryAfterSeconds).toBe(30);
});

test("the transport reads Retry-After, and a network failure or timeout reveals nothing about the request", async () => {
  const limited = directTransport({
    url: "wss://x.test/path?q=1",
    fetch: (async (input: RequestInfo | URL) => {
      expect(String(input)).toBe("https://x.test/auth/password/sign-in");
      return new Response(JSON.stringify({ error: "too many attempts" }), { status: 429, headers: { "retry-after": "9" } });
    }) as typeof fetch,
  });
  const res = await limited.send({ method: "POST", path: "/auth/password/sign-in", body: { email: "a@x.test" } });
  expect(res).toEqual({ status: 429, body: { error: "too many attempts" }, retryAfter: 9 });

  const down = directTransport({
    url: URL_BASE,
    fetch: (async () => {
      throw new TypeError("fetch failed: secret");
    }) as unknown as typeof fetch,
  });
  const err = await down.send({ method: "POST", path: "/auth/sign-out" }).catch((e: unknown) => e as VitralAuthError);
  expect(err.code).toBe("network");
  expect(err.message).not.toContain("secret");

  const slow = directTransport({
    url: URL_BASE,
    timeoutMs: 30,
    fetch: ((_input: RequestInfo | URL, init?: RequestInit) =>
      new Promise((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")));
      })) as typeof fetch,
  });
  const late = await slow.send({ method: "GET", path: "/auth/sessions" }).catch((e: unknown) => e as VitralAuthError);
  expect(late.code).toBe("timeout");
});

test("error messages never include the password, token, code, or browserSecret", async () => {
  const env = manualEnv();
  const access = unsignedJwt({ iss: "i", sub: "u1", sid: "s1", iat: Math.floor(env.now() / 1000), exp: Math.floor(env.now() / 1000) + 300 });
  let echo = true;
  // A server that echoes back everything it received in the error.
  const fetchImpl = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    if (url.endsWith("/auth/password/sign-in") && !echo) {
      return new Response(JSON.stringify({ accessToken: access, refreshToken: "rt_secret_1234" }), { status: 200 });
    }
    const auth = new Headers(init?.headers).get("authorization") ?? "";
    return new Response(JSON.stringify({ error: `received ${String(init?.body ?? "")} ${auth}` }), { status: 400 });
  }) as typeof fetch;
  const auth = createVitralAuth({ url: URL_BASE, storage: "memory", sync: false, locks: null, fetch: fetchImpl, env, autoRefresh: false });
  const secrets = ["Secret-Password-9", "87654321", "browser-secret-value", "New-Long-Password-1", "mfa-token-xyz", "445566", "bot-token-value"];
  const calls: (() => Promise<unknown>)[] = [
    () => auth.signIn.password({ email: "a@x.test", password: secrets[0] }),
    () => auth.signUp.password({ email: "a@x.test", password: secrets[0], botToken: secrets[6] }),
    () => auth.recovery.start({ email: "a@x.test", botToken: secrets[6] }),
    () => auth.signUp.verify({ id: "c1", browserSecret: secrets[2], code: secrets[1] }),
    () => auth.recovery.complete({ id: "c1", browserSecret: secrets[2], code: secrets[1], newPassword: secrets[3] }),
    () => auth.mfa.verify({ id: "m1", mfaToken: secrets[4], code: secrets[5] }),
  ];
  for (const call of calls) {
    const err = (await call().catch((e: unknown) => e)) as VitralAuthError;
    expect(err).toBeInstanceOf(VitralAuthError);
    for (const secret of secrets) {
      expect(err.message).not.toContain(secret);
      expect(err.serverMessage ?? "").not.toContain(secret);
      expect(err.stack ?? "").not.toContain(secret);
    }
  }
  // With a session: the bearer token does not appear in the error either.
  echo = false;
  await auth.signIn.password({ email: "a@x.test", password: "x" });
  const err = (await auth.changePassword({ currentPassword: secrets[0], newPassword: secrets[3] }).catch((e: unknown) => e)) as VitralAuthError;
  for (const secret of [...secrets, access]) expect(err.message).not.toContain(secret);
  auth.dispose();
});

test("drift guard: every mapped text still appears in the engine sources", async () => {
  const root = resolve(import.meta.dir, "../../src");
  // `auth_password.rs` holds the password-length error texts (not in the client map).
  // `auth_oauth.rs` and `auth_passkey.rs` hold the OAuth and passkey texts.
  const files = ["auth_flow.rs", "auth_session.rs", "auth_http.rs", "auth_totp.rs", "auth_password.rs", "auth_oauth.rs", "auth_passkey.rs", "auth_bot.rs"];
  const sources = (await Promise.all(files.map((f) => Bun.file(resolve(root, f)).text()))).join("\n");
  const missing = Object.keys(ENGINE_ERRORS).filter((text) => !sources.includes(`"${text}"`));
  expect(missing).toEqual([]);
});
