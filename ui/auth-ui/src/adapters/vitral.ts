// `@vitral-dev/auth-ui/vitral`: the forms over the Vitral auth client, through the auth proxy
// or direct. The only entry that loads the auth client.
import { PROVIDERS, type AuthCapabilities, type Provider } from "../core/capabilities";
import {
  fail,
  mfaChallenge,
  ok,
  opaqueHandle,
  pendingCode,
  pendingLink,
  type AuthClient,
  type AuthResult,
  type MfaChallenge,
  type SignInOutcome,
} from "../core/client";
import { VitralAuthError, type SignInResult, type VitralAuthClient } from "../vitral/auth-client";
import { browserPendingStore, type PendingStore } from "./pending";
import { VITRAL_MIN_PASSWORD_CHARS } from "./vitral-account";
import { attempt } from "./vitral-errors";

export { browserPendingStore, memoryPendingStore, type PendingStore } from "./pending";
export { createVitralAccountAdapter, type VitralAccountAdapterOptions } from "./vitral-account";
export { fromVitralError } from "./vitral-errors";
export type { CredentialsLike } from "./webauthn";

/**
 * Same names as `native.methods` in `auth.config.json`. `passkey` only matters to the account adapter:
 * there is no form that signs in with a passkey.
 */
export type VitralMethod = "password" | "magic" | "otp" | "google" | "github" | "claude" | "totp" | "passkey";

export interface VitralAdapterOptions {
  /** `createVitralProxyAuth(...)` (recommended: apps with a server) or `createVitralAuth(...)` (static SPAs). */
  auth: VitralAuthClient;
  /** Same as `native.methods` in `auth.config.json` (there is no discovery route). Default `["password"]`. */
  methods?: readonly VitralMethod[];
  /** Browser state across a redirect or an email click. Default `browserPendingStore()`. */
  pending?: PendingStore;
}

export { VITRAL_MIN_PASSWORD_CHARS };
/** Codes sent by email are 8 digits (`src/auth_flow.rs`, `src/auth_email.rs`). */
export const VITRAL_EMAIL_CODE_LENGTH = 8;

type Flow = "signup" | "recovery" | "otp";
type CodeSecret = { flow: Flow; id: string; browserSecret: string };
type MfaSecret = { id: string; mfaToken: string };

// Keyed on the opaque handle: the object the app holds carries nothing secret, and a new
// adapter instance (a re-render) still finds it.
const codeSecrets = new WeakMap<object, CodeSecret>();
const mfaSecrets = new WeakMap<object, MfaSecret>();

const MFA_METHODS = Object.freeze(["totp", "backup_code"] as const);

function codeHandle(secret: CodeSecret) {
  const handle = opaqueHandle();
  codeSecrets.set(handle, secret);
  return pendingCode(handle);
}

function codeSecretOf(pending: unknown, flow: Flow): CodeSecret | null {
  const handle = (pending as { kind?: unknown; handle?: unknown } | null)?.handle;
  if (!handle || typeof handle !== "object") return null;
  const secret = codeSecrets.get(handle);
  return secret && secret.flow === flow ? secret : null;
}

function outcome(result: SignInResult): SignInOutcome {
  if (result.status === "signedIn") return { status: "signedIn" };
  const handle = opaqueHandle();
  mfaSecrets.set(handle, { id: result.challenge.id, mfaToken: result.challenge.mfaToken });
  return { status: "mfaRequired", challenge: mfaChallenge(MFA_METHODS, handle) };
}

function mfaSecretOf(challenge: MfaChallenge | null | undefined): MfaSecret | null {
  const handle = challenge?.handle;
  if (!handle || typeof handle !== "object") return null;
  return mfaSecrets.get(handle) ?? null;
}

function isProvider(value: unknown): value is Provider {
  return (PROVIDERS as readonly unknown[]).includes(value);
}

export function vitralCapabilities(methods: readonly VitralMethod[]): AuthCapabilities {
  const has = (m: VitralMethod) => methods.includes(m);
  return Object.freeze({
    password: has("password"),
    signUp: Object.freeze({ name: "hidden" as const }),
    emailVerification: "code" as const,
    resendVerification: false,
    recovery: has("password") ? ("code" as const) : (false as const),
    magicLink: has("magic") ? ("app" as const) : (false as const),
    emailOtp: has("otp"),
    emailCodeLength: VITRAL_EMAIL_CODE_LENGTH,
    oauth: Object.freeze(PROVIDERS.filter((p) => has(p))),
    oauthCallback: "app" as const,
    // `/auth/totp/verify` does not check `methods`: a user with an active factor still gets a challenge.
    mfa: Object.freeze({ totp: true, backupCode: true }),
    passwordPolicy: Object.freeze({ minLength: VITRAL_MIN_PASSWORD_CHARS }),
  });
}

export function createVitralAdapter(o: VitralAdapterOptions): AuthClient {
  const auth = o.auth;
  const methods = o.methods ?? ["password"];
  let store: PendingStore | null = o.pending ?? null;
  // Created on first use: SSR of a `"use client"` module must not touch storage.
  const pending = (): PendingStore => (store ??= browserPendingStore());

  return {
    name: "vitral",
    capabilities: vitralCapabilities(methods),

    signInWithPassword: (i) => attempt("first", async () => ok(outcome(await auth.signIn.password({ email: i.email, password: i.password })))),

    // `name` is ignored: `createUser` receives `{ email }` only.
    signUpWithPassword: (i) =>
      attempt("first", async () => {
        const challenge = await auth.signUp.password({ email: i.email, password: i.password });
        return ok({ status: "verificationRequired" as const, pending: codeHandle({ flow: "signup", ...challenge }) });
      }),

    verifyEmail: (i) =>
      attempt("first", async () => {
        const secret = codeSecretOf(i.pending, "signup");
        if (!secret) return fail("expired", { detail: "unknown pending" });
        return ok(outcome(await auth.signUp.verify({ id: secret.id, browserSecret: secret.browserSecret, code: i.code })));
      }),

    resendVerification: async () => fail("method_unavailable", { detail: "no resend route" }),

    requestPasswordReset: (i) =>
      attempt("first", async () => {
        const challenge = await auth.recovery.start({ email: i.email });
        return ok(codeHandle({ flow: "recovery", ...challenge }));
      }),

    resetPassword: (i) =>
      attempt("first", async () => {
        if (!("pending" in i)) return fail("method_unavailable", { detail: "reset by link" });
        const secret = codeSecretOf(i.pending, "recovery");
        if (!secret) return fail("expired", { detail: "unknown pending" });
        await auth.recovery.complete({ id: secret.id, browserSecret: secret.browserSecret, code: i.code, newPassword: i.newPassword });
        return ok(undefined);
      }),

    sendEmailSignIn: (i) =>
      attempt("first", async () => {
        if (i.kind !== "magic" && i.kind !== "otp") return fail("method_unavailable", { detail: "kind" });
        const challenge = await auth.email.start({ email: i.email, kind: i.kind });
        if (i.kind === "otp") return ok(codeHandle({ flow: "otp", ...challenge }));
        pending().saveMagic(challenge.id, challenge.browserSecret);
        return ok(pendingLink());
      }),

    completeEmailSignIn: (i) =>
      attempt("first", async () => {
        if ("pending" in i) {
          const secret = codeSecretOf(i.pending, "otp");
          if (!secret) return fail("expired", { detail: "unknown pending" });
          return ok(outcome(await auth.email.complete({ id: secret.id, browserSecret: secret.browserSecret, code: i.code, kind: "otp" })));
        }
        const id = typeof i.link?.id === "string" ? i.link.id : "";
        const code = typeof i.link?.code === "string" ? i.link.code : "";
        if (id === "" || code === "") return fail("invalid_code", { detail: "link without id or code" });
        const browserSecret = pending().readMagic(id);
        if (browserSecret === null) return fail("wrong_browser");
        try {
          const result = await auth.email.complete({ id, browserSecret, code, kind: "magic" });
          pending().deleteMagic(id);
          return ok(outcome(result));
        } catch (error) {
          // The engine keeps a live row on a wrong code; a disabled user consumed it.
          if (error instanceof VitralAuthError && error.code === "not_logged_in") pending().deleteMagic(id);
          throw error;
        }
      }),

    verifyMfa: (i) =>
      attempt("first", async () => {
        const secret = mfaSecretOf(i.challenge);
        if (!secret) return fail("expired", { detail: "unknown challenge" });
        const proof = i.method === "backup_code" ? { backupCode: i.code } : { code: i.code };
        await auth.mfa.verify({ id: secret.id, mfaToken: secret.mfaToken, ...proof });
        return ok({ status: "signedIn" as const });
      }),

    startOAuth: (i) =>
      attempt("first", async () => {
        if (!isProvider(i.provider)) return fail("method_unavailable", { detail: "provider" });
        const start = await auth.oauth.start({ provider: i.provider });
        pending().saveOAuth(start.state, { provider: i.provider, nonce: start.nonce, codeVerifier: start.codeVerifier });
        return ok({ redirectTo: start.authorizationUrl });
      }),

    completeOAuth: (i) =>
      attempt("first", async () => {
        const params = i.params ?? {};
        const state = typeof params.state === "string" ? params.state : "";
        // One shot: the entry goes before the call, like the engine row.
        const entry = state === "" ? null : pending().takeOAuth(state);
        if (typeof params.error === "string" && params.error !== "") return fail("oauth_failed", { detail: "provider error" });
        const code = typeof params.code === "string" ? params.code : "";
        if (!entry || code === "") return fail("oauth_failed", { detail: "unknown state" });
        if (entry.provider !== i.provider) return fail("oauth_failed", { detail: "provider mismatch" });
        // Claude's redirect names its issuer and the engine requires it. The others get the body they always got.
        const iss = i.provider === "claude" && typeof params.iss === "string" ? { iss: params.iss } : {};
        return ok(
          outcome(await auth.oauth.callback({ provider: i.provider, code, state, codeVerifier: entry.codeVerifier, nonce: entry.nonce, ...iss })),
        );
      }),

    // The auth client always signs out locally, whatever the server said.
    signOut: () =>
      attempt("bearer", async () => {
        await auth.signOut();
        return ok(undefined);
      }),
  };
}
