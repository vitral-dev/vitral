// The account adapter over the real auth client and a fake engine, and the WebAuthn conversions.
import "./happy-dom";
import { afterEach, expect, test } from "bun:test";
import { TOTP_CODE, TOTP_SECRET, URL_BASE, fakeAuthEngine, manualEnv } from "../../../client/auth/test/fakes";
import { createVitralAccountAdapter } from "../src/adapters/vitral";
import {
  browserCredentials,
  creationOptions,
  createCredential,
  fromBase64Url,
  getCredential,
  requestOptions,
  toBase64Url,
  type CredentialsLike,
} from "../src/adapters/webauthn";
import type { AccountClient } from "../src/core/account";
import type { AuthResult } from "../src/core/client";
import { VitralAuthError, createVitralAuth, type VitralAuthClient, type VitralAuthErrorCode } from "../src/vitral/auth-client";

const EMAIL = "ana@x.test";
const ELEVEN_MINUTES = 11 * 60_000;
const disposers: (() => void)[] = [];
afterEach(() => {
  for (const d of disposers.splice(0)) d();
});

const bytes = (...values: number[]) => new Uint8Array(values).buffer;
const list = (buffer: unknown) => [...new Uint8Array(buffer as ArrayBuffer)];

/** An authenticator that answers fixed bytes, or fails like a browser does. */
function fakeCredentials(o: { fail?: string; none?: boolean } = {}) {
  const asked: { kind: "create" | "get"; options: Record<string, unknown> }[] = [];
  const answer = (kind: "create" | "get", options: unknown, response: object) => {
    asked.push({ kind, options: (options as { publicKey: Record<string, unknown> }).publicKey });
    if (o.fail) return Promise.reject(Object.assign(new Error("the site app.test refused"), { name: o.fail }));
    return Promise.resolve(o.none ? null : { id: "-_8", rawId: bytes(251, 255), type: "public-key", response });
  };
  const credentials = {
    create: (options: unknown) =>
      answer("create", options, { attestationObject: bytes(1), clientDataJSON: bytes(2), getTransports: () => ["internal", "hybrid"] }),
    get: (options: unknown) =>
      answer("get", options, { authenticatorData: bytes(3), clientDataJSON: bytes(4), signature: bytes(5), userHandle: null }),
  } as unknown as CredentialsLike;
  return { credentials, asked };
}

async function setup(credentials: CredentialsLike | null = fakeCredentials().credentials) {
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now });
  const auth = createVitralAuth({ url: URL_BASE, storage: "memory", sync: false, locks: null, fetch: engine.fetch, env, autoRefresh: false });
  disposers.push(() => auth.dispose());
  const body = engine.signInBody(EMAIL);
  await auth.acceptSignInResponse(body);
  return { env, engine, auth, sid: body.sid, account: createVitralAccountAdapter({ auth, credentials }) };
}

async function value<T>(p: Promise<AuthResult<T>>): Promise<T> {
  const r = await p;
  if (!r.ok) throw new Error(`failed: ${r.error.code} (${r.error.detail})`);
  return r.value;
}
async function code(p: Promise<AuthResult<unknown>>): Promise<string> {
  const r = await p;
  return r.ok ? "ok" : r.error.code;
}

test("summary, TOTP and passkeys, end to end", async () => {
  const { account, engine } = await setup();
  expect(await value(account.getAccount())).toMatchObject({ email: EMAIL, emailVerified: true, totpEnabled: false, passkeyCount: 0 });
  expect((await value(account.startTotp())).secret).toBe(TOTP_SECRET);
  expect(await code(account.confirmTotp({ code: "000000" }))).toBe("invalid_code");
  expect((await value(account.confirmTotp({ code: TOTP_CODE }))).backupCodes).toHaveLength(2);
  expect(await code(account.startTotp())).toBe("factor_active");
  expect((await value(account.regenerateBackupCodes({ code: TOTP_CODE }))).backupCodes).toHaveLength(2);

  const added = await value(account.addPasskey({ name: " Laptop " }));
  expect(added.name).toBe("Laptop");
  // Without a name the engine picks one, so the field is not sent.
  const unnamed = await value(account.addPasskey({ name: "  " }));
  expect(engine.stats.bodies.at(-1)!.body).not.toHaveProperty("name");
  await value(account.renamePasskey({ id: added.id, name: "Work" }));
  await value(account.removePasskey({ id: unnamed.id }));
  expect(await value(account.listPasskeys())).toEqual([{ id: added.id, name: "Work", createdAt: expect.any(String) }]);

  await value(account.removeTotp({ method: "backup_code", code: "backup-1" }));
  expect(engine.stats.bodies.at(-1)).toEqual({ path: "/auth/totp/remove", body: { backupCode: "backup-1" } });
  expect(await value(account.getAccount())).toMatchObject({ totpEnabled: false, passkeyCount: 1 });
});

test("an old sign-in answers reauth_required until a step-up, by code or by passkey", async () => {
  const { account, env, engine } = await setup();
  await value(account.startTotp());
  await value(account.confirmTotp({ code: TOTP_CODE }));
  await value(account.addPasskey({}));
  for (const step of [() => account.stepUpWithCode({ method: "totp", code: TOTP_CODE }), () => account.stepUpWithPasskey()]) {
    env.advance(ELEVEN_MINUTES);
    expect(await code(account.addPasskey({}))).toBe("reauth_required");
    await value(step());
    await value(account.addPasskey({}));
  }
  expect(engine.stats.revocations).toBe(0);
});

test("sessions: shape, unknown device, this one, another one, one that is already gone", async () => {
  const { account, engine, sid } = await setup();
  const other = engine.signInBody(EMAIL).sid;
  const rows = await value(account.listSessions());
  expect(rows.map((r) => r.id).sort()).toEqual([sid, other].sort());
  expect(rows.find((r) => r.current)!.id).toBe(sid);
  for (const row of rows) expect(Object.keys(row).sort()).toEqual(["createdAt", "current", "device", "id", "lastSeenAt"]);
  expect(await value(account.revokeSession({ id: other }))).toEqual({ signedOut: false });
  engine.signInBody(EMAIL);
  expect(await value(account.revokeOtherSessions())).toEqual({ revoked: 1 });
  expect(await value(account.revokeSession({ id: sid }))).toEqual({ signedOut: true });
});

/** A client whose calls all fail with one auth-client error. */
function failing(error: unknown): AccountClient {
  const reject = () => Promise.reject(error);
  const auth = {
    getState: () => ({ status: "signedIn", sessionId: "s1" }),
    getAccount: reject,
    changePassword: reject,
    listSessions: reject,
    revokeSession: reject,
    revokeOtherSessions: reject,
    totp: { enroll: reject, completeEnrollment: reject, stepUp: reject, regenerateBackupCodes: reject, remove: reject },
    passkeys: { registerStart: reject, registerComplete: reject, stepUpStart: reject, stepUpComplete: reject, list: reject, rename: reject, remove: reject },
  } as unknown as VitralAuthClient;
  return createVitralAccountAdapter({ auth, credentials: fakeCredentials().credentials });
}

function every(account: AccountClient): Promise<AuthResult<unknown>>[] {
  return [
    account.getAccount(),
    account.changePassword({ currentPassword: "a", newPassword: "b" }),
    account.listSessions(),
    account.revokeSession({ id: "a" }),
    account.revokeOtherSessions(),
    account.startTotp(),
    account.confirmTotp({ code: "1" }),
    account.regenerateBackupCodes({ code: "1" }),
    account.removeTotp({ method: "totp", code: "1" }),
    account.listPasskeys(),
    account.addPasskey({}),
    account.renamePasskey({ id: "a", name: "b" }),
    account.removePasskey({ id: "a" }),
    account.stepUpWithCode({ method: "totp", code: "1" }),
    account.stepUpWithPasskey(),
  ];
}

test("errors: every method resolves, with the UI code of each client code", async () => {
  const table: [VitralAuthErrorCode, string][] = [
    ["reauth_required", "reauth_required"],
    ["factor_active", "factor_active"],
    ["too_many_passkeys", "too_many_passkeys"],
    ["invalid_password", "invalid_password"],
    ["rate_limited", "rate_limited"],
    ["not_logged_in", "not_signed_in"],
    ["session_inactive", "not_signed_in"],
    ["method_unavailable", "method_unavailable"],
    ["network", "network"],
  ];
  for (const [from, to] of table) {
    const results = await Promise.all(every(failing(new VitralAuthError(from))));
    expect(results.map((r) => (r.ok ? "ok" : r.error.code))).toEqual(results.map(() => to));
  }
  const odd = await Promise.all(every(failing(new Error("secret text"))));
  expect(odd.every((r) => !r.ok && r.error.code === "unknown" && r.error.detail === "unexpected")).toBe(true);
});

test("errors: a refused passkey is not a wrong code, and a session that is gone counts as signed out", async () => {
  const refused = failing(new VitralAuthError("invalid_code"));
  expect(await code(refused.confirmTotp({ code: "1" }))).toBe("invalid_code");
  expect(await code(refused.stepUpWithCode({ method: "totp", code: "1" }))).toBe("invalid_code");
  for (const call of [refused.addPasskey({}), refused.stepUpWithPasskey(), refused.removePasskey({ id: "a" })]) {
    expect(await code(call)).toBe("passkey_failed");
  }
  expect(await value(failing(new VitralAuthError("session_not_found")).revokeSession({ id: "s2" }))).toEqual({ signedOut: false });
});

test("a ceremony that fails sends nothing to the engine and tells nothing about the browser's text", async () => {
  const table = { NotAllowedError: "passkey_cancelled", AbortError: "passkey_cancelled", InvalidStateError: "passkey_exists", NotSupportedError: "passkey_unsupported", SecurityError: "misconfigured", Weird: "passkey_failed" };
  for (const [name, expected] of Object.entries(table)) {
    const { account, engine } = await setup(fakeCredentials({ fail: name }).credentials);
    const r = await account.addPasskey({});
    expect(r).toMatchObject({ ok: false, error: { code: expected, detail: name } });
    expect(JSON.stringify(r)).not.toContain("app.test");
    expect(engine.stats.requests.some((q) => q.includes("register/complete"))).toBe(false);
  }
  const none = await setup(fakeCredentials({ none: true }).credentials);
  expect(await code(none.account.addPasskey({}))).toBe("passkey_cancelled");
});

test("without WebAuthn: no request at all, and the screens can ask first", async () => {
  const { account, engine } = await setup(null);
  const before = engine.stats.requests.length;
  expect(account.canUsePasskeys()).toBe(false);
  expect(await code(account.addPasskey({}))).toBe("passkey_unsupported");
  expect(await code(account.stepUpWithPasskey())).toBe("passkey_unsupported");
  expect(engine.stats.requests.length).toBe(before);
});

test("capabilities follow the methods; password, TOTP and passkeys by default", async () => {
  const { auth, account } = await setup();
  expect(account.capabilities).toEqual({ password: true, totp: true, passkeys: true, passwordPolicy: { minLength: 10 } });
  expect(createVitralAccountAdapter({ auth, methods: ["otp", "totp"] }).capabilities).toMatchObject({ password: false, totp: true, passkeys: false });
});

test("browserCredentials: needs PublicKeyCredential and a secure context", () => {
  const scope = globalThis as unknown as Record<string, unknown>;
  const saved = { key: scope.PublicKeyCredential, secure: Object.getOwnPropertyDescriptor(scope, "isSecureContext"), nav: Object.getOwnPropertyDescriptor(scope, "navigator") };
  const { credentials } = fakeCredentials();
  const set = (name: string, v: unknown) => Object.defineProperty(scope, name, { value: v, configurable: true, writable: true });
  try {
    set("navigator", { credentials });
    set("isSecureContext", true);
    set("PublicKeyCredential", undefined);
    expect(browserCredentials()).toBeNull();
    set("PublicKeyCredential", class {});
    expect(browserCredentials()).toBe(credentials);
    set("isSecureContext", false);
    expect(browserCredentials()).toBeNull();
  } finally {
    if (saved.key === undefined) delete scope.PublicKeyCredential;
    else scope.PublicKeyCredential = saved.key;
    if (saved.secure) Object.defineProperty(scope, "isSecureContext", saved.secure);
    else delete scope.isSecureContext;
    if (saved.nav) Object.defineProperty(scope, "navigator", saved.nav);
  }
});

test("base64url: both ways, without padding, and only that alphabet", () => {
  expect(toBase64Url(bytes(251, 255, 254))).toBe("-__-");
  expect(toBase64Url(bytes(1))).toBe("AQ");
  expect(list(fromBase64Url("-__-"))).toEqual([251, 255, 254]);
  expect(list(fromBase64Url("AQ=="))).toEqual([1]);
  expect(list(fromBase64Url(""))).toEqual([]);
  for (const bad of ["a b", "a+b/", 5, null, undefined]) expect(() => fromBase64Url(bad)).toThrow();
});

test("options: binary fields become buffers, the rest is passed on as it came", async () => {
  const creation = {
    challenge: "AQI",
    rp: { id: "app.test", name: "App" },
    user: { id: "Aw", name: "ana", displayName: "Ana" },
    excludeCredentials: [{ type: "public-key", id: "BA", transports: ["internal"] }],
    authenticatorSelection: { residentKey: "required" },
  };
  const made = creationOptions(creation) as unknown as Record<string, any>;
  expect([list(made.challenge), list(made.user.id), list(made.excludeCredentials[0].id)]).toEqual([[1, 2], [3], [4]]);
  expect(made.rp).toEqual(creation.rp);
  expect(made.user.name).toBe("ana");
  expect(made.excludeCredentials[0].transports).toEqual(["internal"]);
  expect(made.authenticatorSelection).toEqual({ residentKey: "required" });
  const asked = requestOptions({ challenge: "AQ", rpId: "app.test", userVerification: "required" }) as unknown as Record<string, any>;
  expect(list(asked.challenge)).toEqual([1]);
  expect(asked).toMatchObject({ rpId: "app.test", userVerification: "required", allowCredentials: [] });
  // Options nobody can read are a failed ceremony, not a throw.
  expect(await code(createCredential(fakeCredentials().credentials, { challenge: "***", user: { id: "Aw" } }))).toBe("passkey_failed");
});

test("credentials: the JSON the engine reads", async () => {
  const { credentials, asked } = fakeCredentials();
  expect(await value(createCredential(credentials, { challenge: "AQ", user: { id: "Aw" } }))).toEqual({
    id: "-_8",
    rawId: "-_8",
    type: "public-key",
    response: { attestationObject: "AQ", clientDataJSON: "Ag", transports: ["internal", "hybrid"] },
    extensions: {},
  });
  expect(await value(getCredential(credentials, { challenge: "AQ" }))).toEqual({
    id: "-_8",
    rawId: "-_8",
    type: "public-key",
    response: { authenticatorData: "Aw", clientDataJSON: "BA", signature: "BQ" },
    extensions: {},
  });
  expect(asked.map((a) => a.kind)).toEqual(["create", "get"]);
});
