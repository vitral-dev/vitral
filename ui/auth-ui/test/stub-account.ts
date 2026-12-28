// A controllable `AccountClient` with one account behind it. Not a test file.
import type { AccountCapabilities, AccountClient, AccountPasskey, AccountSession, AccountSummary } from "../src/core/account";
import { fail, ok, type AuthResult } from "../src/core/client";

type Method = Exclude<keyof AccountClient, "name" | "capabilities" | "canUsePasskeys">;

export const SETUP = { secret: "JBSWY3DPEHPK3PXP", otpauthUri: "otpauth://totp/App:ana%40example.test?secret=JBSWY3DPEHPK3PXP" };
export const CODES = ["aaaa-bbbb-cccc", "dddd-eeee-ffff"];

export function stubAccount(
  o: {
    account?: Partial<AccountSummary>;
    caps?: Partial<AccountCapabilities>;
    sessions?: AccountSession[];
    passkeys?: AccountPasskey[];
    webauthn?: boolean;
    impl?: Partial<AccountClient>;
  } = {},
) {
  const calls: { method: Method; input: unknown }[] = [];
  const queued = new Map<Method, AuthResult<never>[]>();
  const gates: (() => void)[] = [];
  let hold = false;
  const account: AccountSummary = {
    userId: "user-1",
    email: "ana@example.test",
    emailVerified: true,
    hasPassword: true,
    totpEnabled: false,
    passkeyCount: o.passkeys?.length ?? 0,
    providers: [],
    ...o.account,
  };
  let sessions = o.sessions ?? [];
  let passkeys = o.passkeys ?? [];

  const method =
    <I, T>(name: Method, answer: (i: I) => T) =>
    async (i: I): Promise<AuthResult<T>> => {
      calls.push({ method: name, input: i });
      if (hold) await new Promise<void>((resolve) => gates.push(resolve));
      const failure = queued.get(name)?.shift();
      if (failure) return failure;
      const custom = o.impl?.[name] as ((i: I) => Promise<AuthResult<T>>) | undefined;
      return custom ? custom(i) : ok(answer(i));
    };

  const client: AccountClient = {
    name: "stub",
    capabilities: { password: true, totp: true, passkeys: true, passwordPolicy: { minLength: 10 }, ...o.caps },
    canUsePasskeys: () => o.webauthn !== false,
    getAccount: method("getAccount", () => ({ ...account })) as AccountClient["getAccount"],
    changePassword: method("changePassword", () => undefined),
    listSessions: method("listSessions", () => sessions) as AccountClient["listSessions"],
    revokeSession: method("revokeSession", (i: { id: string }) => {
      const signedOut = sessions.find((s) => s.id === i.id)?.current === true;
      sessions = sessions.filter((s) => s.id !== i.id);
      return { signedOut };
    }),
    revokeOtherSessions: method("revokeOtherSessions", () => {
      const revoked = sessions.filter((s) => !s.current).length;
      sessions = sessions.filter((s) => s.current);
      return { revoked };
    }) as AccountClient["revokeOtherSessions"],
    startTotp: method("startTotp", () => SETUP) as AccountClient["startTotp"],
    confirmTotp: method("confirmTotp", () => {
      account.totpEnabled = true;
      return { backupCodes: CODES };
    }),
    regenerateBackupCodes: method("regenerateBackupCodes", () => ({ backupCodes: CODES })),
    removeTotp: method("removeTotp", () => {
      account.totpEnabled = false;
    }),
    listPasskeys: method("listPasskeys", () => passkeys) as AccountClient["listPasskeys"],
    addPasskey: method("addPasskey", (i: { name?: string }) => {
      const added = { id: `pk-${passkeys.length + 1}`, name: i.name ?? "Passkey", createdAt: "2026-05-04T10:00:00.000Z" };
      passkeys = [...passkeys, added];
      account.passkeyCount = passkeys.length;
      return { id: added.id, name: added.name };
    }),
    renamePasskey: method("renamePasskey", (i: { id: string; name: string }) => {
      passkeys = passkeys.map((k) => (k.id === i.id ? { ...k, name: i.name } : k));
    }),
    removePasskey: method("removePasskey", (i: { id: string }) => {
      passkeys = passkeys.filter((k) => k.id !== i.id);
      account.passkeyCount = passkeys.length;
    }),
    stepUpWithCode: method("stepUpWithCode", () => undefined),
    stepUpWithPasskey: method("stepUpWithPasskey", () => undefined) as AccountClient["stepUpWithPasskey"],
  };
  return {
    client,
    calls,
    account,
    /** Inputs `name` was called with. */
    inputs: (name: Method) => calls.filter((c) => c.method === name).map((c) => c.input),
    /** The next answers of `name`, one per call; then it works again. */
    failNext(name: Method, ...codes: Parameters<typeof fail>[0][]) {
      queued.set(name, codes.map((code) => fail(code)));
    },
    /** Calls wait until `release()`. */
    hold() {
      hold = true;
    },
    release() {
      hold = false;
      for (const g of gates.splice(0)) g();
    },
  };
}
