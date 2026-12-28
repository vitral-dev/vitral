// `AccountClient` over the Vitral auth client. Exported from `./vitral`.
import type { AccountClient, FactorMethod } from "../core/account";
import { fail, ok, type AuthResult } from "../core/client";
import { VitralAuthError, type VitralAuthClient } from "../vitral/auth-client";
import type { VitralMethod } from "./vitral";
import { attempt } from "./vitral-errors";
import { browserCredentials, createCredential, getCredential, type CredentialsLike } from "./webauthn";

/** Engine password limits (`src/auth_password.rs`). */
export const VITRAL_MIN_PASSWORD_CHARS = 10;

export interface VitralAccountAdapterOptions {
  /** The same instance the sign-in adapter uses, in proxy or direct mode. */
  auth: VitralAuthClient;
  /** Same as `native.methods` in `auth.config.json`. Default: password, TOTP and passkeys. */
  methods?: readonly VitralMethod[];
  /** WebAuthn. Default: this browser's `navigator.credentials`; `null` when there is none. */
  credentials?: CredentialsLike | null;
}

function proof(i: { method: FactorMethod; code: string }): { code: string } | { backupCode: string } {
  return i.method === "backup_code" ? { backupCode: i.code } : { code: i.code };
}

export function createVitralAccountAdapter(o: VitralAccountAdapterOptions): AccountClient {
  const auth = o.auth;
  const methods = o.methods ?? ["password", "totp", "passkey"];
  // Looked up per call: creating the adapter during SSR must not touch the browser.
  const credentials = () => (o.credentials === undefined ? browserCredentials() : o.credentials);
  const call = <T>(fn: () => Promise<AuthResult<T>>) => attempt("bearer", fn);
  /** The passkey routes answer `invalid code`, but there is no code to type. */
  const passkeyCall = async <T>(fn: () => Promise<AuthResult<T>>): Promise<AuthResult<T>> => {
    const r = await call(fn);
    return !r.ok && r.error.code === "invalid_code" ? fail("passkey_failed", { detail: r.error.detail }) : r;
  };

  return {
    name: "vitral",
    capabilities: Object.freeze({
      password: methods.includes("password"),
      totp: methods.includes("totp"),
      passkeys: methods.includes("passkey"),
      passwordPolicy: Object.freeze({ minLength: VITRAL_MIN_PASSWORD_CHARS }),
    }),

    canUsePasskeys: () => credentials() !== null,

    getAccount: () => call(async () => ok(await auth.getAccount())),

    changePassword: (i) =>
      call(async () => ok(await auth.changePassword({ currentPassword: i.currentPassword, newPassword: i.newPassword }))),

    listSessions: () =>
      call(async () =>
        ok(
          (await auth.listSessions()).map((s) => ({
            id: s.id,
            device: s.device === "Unknown" ? null : s.device,
            createdAt: s.createdAt,
            lastSeenAt: s.lastSeenAt,
            current: s.current,
          })),
        ),
      ),

    revokeSession: (i) =>
      call(async () => {
        const state = auth.getState();
        const signedOut = state.status === "signedIn" && state.sessionId === i.id;
        try {
          await auth.revokeSession(i.id);
        } catch (error) {
          // It ended on its own in the meantime: that is what the user asked for.
          if (!(error instanceof VitralAuthError) || error.code !== "session_not_found") throw error;
        }
        return ok({ signedOut });
      }),

    revokeOtherSessions: () => call(async () => ok(await auth.revokeOtherSessions())),

    startTotp: () => call(async () => ok(await auth.totp.enroll())),
    confirmTotp: (i) => call(async () => ok(await auth.totp.completeEnrollment({ code: i.code }))),
    regenerateBackupCodes: (i) => call(async () => ok(await auth.totp.regenerateBackupCodes({ code: i.code }))),
    removeTotp: (i) => call(async () => ok(await auth.totp.remove(proof(i)))),

    listPasskeys: () =>
      passkeyCall(async () => ok((await auth.passkeys.list()).map((k) => ({ id: k.id, name: k.name, createdAt: k.createdAt })))),

    addPasskey: (i) =>
      passkeyCall(async () => {
        const browser = credentials();
        if (!browser) return fail("passkey_unsupported", { detail: "no WebAuthn" });
        const { id, publicKey } = await auth.passkeys.registerStart();
        const created = await createCredential(browser, publicKey);
        if (!created.ok) return created;
        const name = i.name?.trim();
        return ok(await auth.passkeys.registerComplete({ id, credential: created.value, ...(name ? { name } : {}) }));
      }),

    renamePasskey: (i) =>
      passkeyCall(async () => {
        await auth.passkeys.rename({ id: i.id, name: i.name });
        return ok(undefined);
      }),

    removePasskey: (i) => passkeyCall(async () => ok(await auth.passkeys.remove({ id: i.id }))),

    stepUpWithCode: (i) => call(async () => ok(await auth.totp.stepUp(proof(i)))),

    stepUpWithPasskey: () =>
      passkeyCall(async () => {
        const browser = credentials();
        if (!browser) return fail("passkey_unsupported", { detail: "no WebAuthn" });
        const { id, publicKey } = await auth.passkeys.stepUpStart();
        const got = await getCredential(browser, publicKey);
        if (!got.ok) return got;
        return ok(await auth.passkeys.stepUpComplete({ id, credential: got.value }));
      }),
  };
}
